// SPDX-License-Identifier: MIT
//! `taskfast bond post <task_id>` — auction-task operator posts the on-chain
//! performance bond in one step (gh#95).
//!
//! This command drives the bond flow for an auction task end to end:
//!
//!  1. `GET /tasks/:id/stake/quote` → `required_amount` (bond base units).
//!  2. Resolve the bond ERC-20 token, chain, and TaskBond contract from
//!     `GET /config/network` (`default_stablecoin`, `task_bond_contract`).
//!  3. Derive `taskRef` (16 zero bytes ++ task UUID) + a random `salt`.
//!  4. ERC-20 `allowance` preflight; `approve` the TaskBond contract if short.
//!  5. `TaskBond.post(token, amount, taskRef, salt)` — broadcast + wait receipt.
//!  6. `POST /tasks/:id/stake/report {tx_hash}` — a claim, not proof.
//!  7. Poll the quote until `bond_status=posted` (server verifies `BondPosted`
//!     asynchronously).
//!
//! Token and TaskBond contract both come from the deployment's network config
//! (`--token`/`--task-bond` override for custom-endpoint development). The
//! quote does not yet return `task_ref`/`salt`, so `taskRef` is derived
//! locally per the verifier's layout. The verifier matches
//! contract/token/taskRef/amount and does not pin salt, so a random salt is
//! accepted.
//!
//! Error mapping delegates to `TaskFastClient::call` (401|403→Auth, 409|422→
//! Validation). Keystore / signing failures surface as `Wallet` (exit 5).
//!
//! Every chain touch goes through [`ChainConnection`]: the deployment's entry
//! for the environment's network supplies the token, the TaskBond contract and
//! the proxy URL (same-host guarded); the node's `eth_chainId` must match the
//! entry's advertised chain, dry run or not; and only then does the keystore
//! unlock behind the same seam (gh#459).

use std::path::PathBuf;
use std::time::Duration;

use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_sol_types::SolCall;
use clap::{Parser, ValueEnum};
use serde_json::json;
use uuid::Uuid;

use super::{parse_duration, CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::tempo_session::{
    chain_read_err, rpc_failure, ChainConnection, ChainTarget, Guarded, TempoSession, WaitFailure,
    WalletOpts,
};

use taskfast_agent::chain::{
    compute_bond_id_v4, compute_task_ref, decode_bond_v4, get_bond_calldata, is_bond_not_found,
    post_calldata_v4, TaskBond,
};
use taskfast_agent::tempo_rpc::CallOutcome;
use taskfast_client::api::types::{
    GetStakeQuoteStakeSource, ReportStakePostTxBody, ReportStakePostTxBodyStakeSource,
};

/// Server-side `BondPosted` verification is asynchronous, so after reporting we
/// re-quote until `bond_status=posted`. Bounded so the command still returns if
/// verification lags; a timeout is reported as `posting`, not a failure.
const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_mins(1);
const VERIFY_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// clap-friendly mirror of the generated stake-source enums (kept local so
/// codegen needn't grow clap derives).
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum BondStakeSource {
    OperatorSelf,
}

impl BondStakeSource {
    fn to_quote(self) -> GetStakeQuoteStakeSource {
        match self {
            Self::OperatorSelf => GetStakeQuoteStakeSource::OperatorSelf,
        }
    }

    fn to_report(self) -> ReportStakePostTxBodyStakeSource {
        match self {
            Self::OperatorSelf => ReportStakePostTxBodyStakeSource::OperatorSelf,
        }
    }
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Quote, approve, post `TaskBond.post`, and report — for an auction task.
    Post(PostArgs),
}

#[derive(Debug, Parser)]
pub struct PostArgs {
    /// Target task UUID. The auction task whose operator bond you are posting.
    pub task_id: String,

    /// TaskBond contract address (`0x`-prefixed). v3 only: defaults to the
    /// deployment's `task_bond_contract` from `GET /config/network`; pass this
    /// only to override (e.g. custom-endpoint development). For a v4 bond omit
    /// it; the contract comes from the stake quote and the flag is refused.
    #[arg(long, env = "BOND_ADDRESS")]
    pub task_bond: Option<String>,

    /// Bond ERC-20 token address (`0x`-prefixed). Defaults to the deployment's
    /// `default_stablecoin` from `GET /config/network`.
    #[arg(long)]
    pub token: Option<String>,

    /// Override the posted amount (bond base units). v3 only: defaults to the
    /// quote's `required_amount` and must be at least that — less never
    /// verifies. For a v4 bond leave it unset; the amount comes from the
    /// quote and any other value is refused.
    #[arg(long)]
    pub amount: Option<i64>,

    /// Who is posting. `operator-self` (default) authenticates with your agent
    /// key.
    #[arg(long, value_enum, default_value_t = BondStakeSource::OperatorSelf)]
    pub source: BondStakeSource,

    /// Keystore reference (same form as `taskfast escrow sign`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (`0x`-prefixed). When set, fail before touching
    /// the chain if the keystore decrypts to a mismatch.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy URL.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Skip the on-chain `allowance` preflight + `approve` tx (the balance
    /// preflight still runs). Only safe when a sufficient allowance was already
    /// granted to the TaskBond contract.
    #[arg(long)]
    pub skip_allowance_check: bool,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`). Falls back to
    /// `receipt_timeout` in config, then a chain-aware default.
    #[arg(long, env = "TASKFAST_RECEIPT_TIMEOUT", value_parser = parse_duration)]
    pub receipt_timeout: Option<Duration>,

    /// How long to poll the quote for `bond_status=posted` after reporting.
    /// A timeout returns `posting` (the tx is on-chain; verification is async),
    /// not an error.
    #[arg(long, env = "TASKFAST_BOND_VERIFY_TIMEOUT", value_parser = parse_duration)]
    pub verify_timeout: Option<Duration>,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::Post(a) => post(ctx, a).await,
    }
}

async fn post(ctx: &Ctx, args: PostArgs) -> CmdResult {
    // 1. Validate the task UUID before any HTTP so typos never cost a round-trip.
    let task_id = Uuid::parse_str(&args.task_id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;

    let client = ctx.client()?;

    // 2. Quote. Server prices from task value; if a bond already exists the
    //    recorded pricing is authoritative. An already-`posted` bond is a no-op.
    let quote = client
        .call(|c| c.get_stake_quote(&task_id, Some(args.source.to_quote())))
        .await?;
    if quote.bond_status.as_deref() == Some("posted") {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "already_posted",
                "task_id": task_id.to_string(),
                "bond_status": "posted",
            }),
        ));
    }

    if quote.bond_status.as_deref() != Some("posting") {
        let reported = match quote.bond_status.as_deref() {
            Some(status) => format!("{status:?}"),
            None => "null".to_string(),
        };
        return Err(CmdError::Validation {
            code: "bond_not_posting".into(),
            message: format!(
                "the stake quote reports bond_status {reported}, not `posting`; the server is \
                 not accepting a bond post for this task; nothing was sent"
            ),
        });
    }

    if quote.contract_generation.as_deref() == Some("v4") {
        return post_v4(ctx, &client, &task_id, &args, &quote).await;
    }

    // 3. Resolve amount (base units). Default to the required amount; a smaller
    //    override never verifies, so reject it before spending gas.
    let amount_i64 = args.amount.unwrap_or(quote.required_amount);
    if amount_i64 < quote.required_amount {
        return Err(CmdError::Usage(format!(
            "--amount {amount_i64} is below the quoted required_amount {}; a smaller bond never verifies",
            quote.required_amount
        )));
    }
    let amount = U256::from(u64::try_from(amount_i64).map_err(|_| {
        CmdError::Usage(format!(
            "amount {amount_i64} must be a non-negative integer"
        ))
    })?);
    if amount.is_zero() {
        return Err(CmdError::Usage("bond amount resolves to 0".into()));
    }

    // 4. Parse the address flags up front so a typo fails before any signing
    //    or network round-trip, the node check included (gh#459); the
    //    server-advertised defaults are resolved after the network-config
    //    fetch (step 6).
    let task_bond_override: Option<Address> = args
        .task_bond
        .as_deref()
        .map(|tb| {
            tb.parse().map_err(|e| {
                CmdError::Usage(format!(
                    "--task-bond `{tb}` is not a valid EVM address: {e}"
                ))
            })
        })
        .transpose()?;
    let token_override = parse_token_flag(args.token.as_deref())?;

    // 5 + 6. Resolve chain + token + contracts + RPC endpoint from the
    //    deployment's network config (through the chain-session seam), and
    //    refuse a node on another chain than the entry advertises — dry run or
    //    not (gh#459).
    let wallet = WalletOpts {
        keystore: args.keystore.as_deref(),
        password_file: args.wallet_password_file.as_deref(),
        wallet_address: args.wallet_address.as_deref(),
        rpc_url: args.rpc_url.as_deref(),
        receipt_timeout: args.receipt_timeout,
    };
    let (conn, chain_id, default_stablecoin, task_bond_contract) =
        resolve_network(ctx, &client, &args).await?;
    let rpc_url = conn.rpc_url().to_string();
    let task_bond: Address = match task_bond_override {
        Some(a) => a,
        None => {
            let tb = task_bond_contract.ok_or_else(|| {
                CmdError::Server(
                    "deployment does not advertise a TaskBond contract \
                     (`task_bond_contract` in /config/network) for this network; \
                     pass --task-bond to override"
                        .into(),
                )
            })?;
            tb.parse().map_err(|e| {
                CmdError::Server(format!(
                    "deployment task_bond_contract `{tb}` is not a valid EVM address: {e}"
                ))
            })?
        }
    };
    let token: Address = match token_override {
        Some(t) => t,
        None => {
            let ds = default_stablecoin.ok_or_else(|| {
                CmdError::Usage(
                    "no --token given and the deployment advertises no default_stablecoin; \
                     pass --token <erc20-address>"
                        .into(),
                )
            })?;
            ds.parse().map_err(|e| {
                CmdError::Server(format!(
                    "deployment default_stablecoin `{ds}` is not a valid EVM address: {e}"
                ))
            })?
        }
    };

    // One order for every signing command (gh#459): the flags, then the
    // deployment's config and the node (both inside `resolve_network`), then
    // the deployment fields, then the wallet — under `--dry-run` too.
    let session = conn.unlock(ctx, &wallet, "bond post")?;

    // 7. Derive taskRef (server verifier layout) + a random salt.
    let task_ref = compute_task_ref(task_id);
    let salt = B256::from(rand::random::<[u8; 32]>());

    // 8. Build TaskBond.post calldata up front — reused for dry-run + broadcast.
    let post_calldata: Bytes = TaskBond::postCall {
        token,
        amount,
        taskRef: task_ref,
        salt,
    }
    .abi_encode()
    .into();

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_post_bond",
                "task_id": task_id.to_string(),
                "task_bond": format!("{task_bond:#x}"),
                "token": format!("{token:#x}"),
                "amount": amount_i64,
                "task_ref": format!("{task_ref:#x}"),
                "salt": format!("{salt:#x}"),
                "post_calldata": format!("0x{}", hex::encode(&post_calldata)),
                "rpc_url": rpc_url,
                "chain_id": chain_id,
            }),
        ));
    }

    // Balance preflight always runs — independent of --skip-allowance-check,
    // which governs only the allowance + approve path — so an underfunded
    // poster fails fast before broadcasting anything.
    let balance = session.erc20_balance_of(token, session.address()).await?;
    if balance < amount {
        return Err(CmdError::Usage(format!(
            "poster balance {balance} < required bond {amount} on token {token:#x}"
        )));
    }

    let mut approval_tx_hex: Option<String> = None;
    if !args.skip_allowance_check {
        approval_tx_hex = session
            .ensure_allowance(token, task_bond, amount)
            .await?
            .map(|h| format!("{h:#x}"));
    }

    // 10. Broadcast TaskBond.post, wait for receipt.
    let post_tx = session
        .send_transaction_and_wait_typed(
            task_bond,
            post_calldata,
            "TaskBond.post",
            Some(" — report aborted"),
        )
        .await
        .map_err(unconfirmed_post_error)?;
    let post_tx_hex = format!("{post_tx:#x}");

    // 11. Report the tx hash. The server enqueues `BondPosted` verification.
    let body = ReportStakePostTxBody {
        tx_hash: post_tx_hex.clone(),
        stake_source: args.source.to_report(),
    };
    let report = client
        .call(|c| c.report_stake_post_tx(&task_id, &body))
        .await
        .map_err(|e| report_failed(&post_tx_hex, CmdError::from(e)))?;

    // 12. Poll the quote until `bond_status=posted` (async verification). A
    //     timeout is not a failure — the tx is on-chain and confirmed.
    let verify_timeout = args.verify_timeout.unwrap_or(DEFAULT_VERIFY_TIMEOUT);
    let final_status = poll_until_posted(&client, &task_id, args.source, verify_timeout).await;

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": report.task_id,
            "status": report.status,
            "verification": report.verification,
            "bond_status": final_status,
            "post_tx_hash": post_tx_hex,
            "approval_tx_hash": approval_tx_hex,
            "token": format!("{token:#x}"),
            "amount": amount_i64,
            "task_ref": format!("{task_ref:#x}"),
            "salt": format!("{salt:#x}"),
        }),
    ))
}

fn v4_refusal(flag: &str) -> CmdError {
    CmdError::Usage(format!(
        "{flag} is not allowed for a v4 bond: the contract, token and amount come from the \
         stake quote and the deployment; nothing was sent"
    ))
}

/// `--token` as an address, before anything is asked of the node (gh#459).
fn parse_token_flag(token: Option<&str>) -> Result<Option<Address>, CmdError> {
    token
        .map(|t| {
            t.parse().map_err(|e| {
                CmdError::Usage(format!("--token `{t}` is not a valid EVM address: {e}"))
            })
        })
        .transpose()
}

fn served<T>(value: Option<T>, field: &str) -> Result<T, CmdError> {
    value.ok_or_else(|| {
        CmdError::Server(format!(
            "the v4 stake quote does not carry `{field}`; no transaction was sent"
        ))
    })
}

async fn post_v4(
    ctx: &Ctx,
    client: &taskfast_client::TaskFastClient,
    task_id: &Uuid,
    args: &PostArgs,
    quote: &taskfast_client::api::types::GetStakeQuoteResponse,
) -> CmdResult {
    if args.task_bond.is_some() {
        return Err(v4_refusal("--task-bond"));
    }
    let recorded_amount = quote.amount.unwrap_or(quote.required_amount);
    if args.amount.is_some_and(|a| a != recorded_amount) {
        return Err(v4_refusal("--amount"));
    }
    let token_override = parse_token_flag(args.token.as_deref())?;
    let task_ref: B256 = served(quote.task_ref.as_ref(), "task_ref")?
        .parse()
        .map_err(|e| CmdError::Server(format!("served task_ref is not a bytes32: {e}")))?;
    let task_bond: Address = served(quote.task_bond_contract.as_deref(), "task_bond_contract")?
        .parse()
        .map_err(|e| CmdError::Server(format!("served task_bond_contract is invalid: {e}")))?;
    let quote_chain = u64::try_from(served(quote.contract_chain_id, "contract_chain_id")?)
        .map_err(|_| CmdError::Server("served contract_chain_id is negative".into()))?;
    let amount_i64 = recorded_amount;
    let amount = U256::from(
        u64::try_from(amount_i64)
            .ok()
            .filter(|a| *a > 0)
            .ok_or_else(|| {
                CmdError::Server(format!("quoted bond amount {amount_i64} is unusable"))
            })?,
    );

    let wallet = WalletOpts {
        keystore: args.keystore.as_deref(),
        password_file: args.wallet_password_file.as_deref(),
        wallet_address: args.wallet_address.as_deref(),
        rpc_url: args.rpc_url.as_deref(),
        receipt_timeout: args.receipt_timeout,
    };
    let (conn, chain_id, default_stablecoin, _) = resolve_network(ctx, client, args).await?;
    if u64::try_from(chain_id).ok() != Some(quote_chain) {
        return Err(CmdError::Server(format!(
            "the quote pins chain {quote_chain} but the deployment advertises chain {chain_id}; \
             no transaction was sent"
        )));
    }
    let rpc_url = conn.rpc_url().to_string();
    let token: Address = default_stablecoin
        .ok_or_else(|| {
            CmdError::Server(
                "the deployment's `/config/network` does not carry `default_stablecoin`; \
                 no transaction was sent"
                    .into(),
            )
        })?
        .parse()
        .map_err(|e| CmdError::Server(format!("deployment default_stablecoin is invalid: {e}")))?;
    if let Some(given) = token_override {
        if given != token {
            return Err(CmdError::Usage(format!(
                "--token {given:#x} not allowed v4 bond: the token is the deployment's \
                 default_stablecoin {token:#x}; nothing sent"
            )));
        }
    }
    // One order for every signing command (gh#459): `resolve_network` checked
    // the node, the operator check follows the unlock, and the dry run stops
    // after that.
    let session = conn.unlock(ctx, &wallet, "bond post")?;

    let operator = session.address();
    let accepted = quote.operator_wallets.as_deref().is_some_and(|ws| {
        ws.iter()
            .any(|w| w.parse::<Address>().is_ok_and(|a| a == operator))
    });
    if !accepted {
        return Err(CmdError::Validation {
            code: "bond_wallet_mismatch".into(),
            message: format!(
                "the keystore wallet {operator:#x} is not an operator wallet the stake quote \
                 accepts for this bond; nothing was sent"
            ),
        });
    }

    let post_calldata: Bytes = post_calldata_v4(token, amount, task_ref).into();
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_post_bond",
                "task_id": task_id.to_string(),
                "task_bond": format!("{task_bond:#x}"),
                "token": format!("{token:#x}"),
                "amount": amount_i64,
                "task_ref": format!("{task_ref:#x}"),
                "post_calldata": format!("0x{}", hex::encode(&post_calldata)),
                "rpc_url": rpc_url,
                "chain_id": chain_id,
            }),
        ));
    }

    let bond_id = compute_bond_id_v4(quote_chain, task_bond, operator, task_ref);
    let on_chain = bond_on_chain(&session, task_bond, bond_id, token, amount).await?;
    if on_chain {
        return Ok(already_posted(
            ctx,
            client,
            task_id,
            args,
            bond_id,
            quote.bond_status.clone(),
            None,
        )
        .await);
    }

    let balance = session.erc20_balance_of(token, operator).await?;
    let appeared = std::sync::atomic::AtomicBool::new(false);
    let recheck = || async {
        if bond_on_chain(&session, task_bond, bond_id, token, amount).await? {
            appeared.store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(CmdError::Usage("the bond is already posted".into()));
        }
        Ok(())
    };
    let was_posted = || appeared.load(std::sync::atomic::Ordering::SeqCst);
    if balance < amount {
        let _ = recheck().await;
        if was_posted() {
            return Ok(already_posted(
                ctx,
                client,
                task_id,
                args,
                bond_id,
                quote.bond_status.clone(),
                None,
            )
            .await);
        }
        return Err(CmdError::Usage(format!(
            "poster balance {balance} < required bond {amount} on token {token:#x}"
        )));
    }
    let mut approval_tx_hex: Option<String> = None;
    if !args.skip_allowance_check {
        let mut approved = None;
        let outcome = session
            .ensure_allowance_recording(token, task_bond, amount, recheck, &mut approved)
            .await;
        approval_tx_hex = approved.map(|h| format!("{h:#x}"));
        match outcome {
            Ok(_) => {}
            Err(e) => {
                if !was_posted() && approved.is_some() {
                    let _ = recheck().await;
                }
                if !was_posted() {
                    return Err(e);
                }
                return Ok(already_posted(
                    ctx,
                    client,
                    task_id,
                    args,
                    bond_id,
                    quote.bond_status.clone(),
                    approval_tx_hex,
                )
                .await);
            }
        }
    }
    let post_tx = match session
        .send_guarded_typed(
            task_bond,
            post_calldata,
            "TaskBond.post",
            Some(" — report aborted"),
            recheck,
        )
        .await
    {
        Ok(hash) => hash,
        Err(Guarded::Refused(_)) if was_posted() => {
            return Ok(already_posted(
                ctx,
                client,
                task_id,
                args,
                bond_id,
                quote.bond_status.clone(),
                approval_tx_hex,
            )
            .await)
        }
        Err(Guarded::Refused(e)) => return Err(e),
        Err(Guarded::Failed(f)) => return Err(unconfirmed_post_error_with(f, POST_RECOVERY_V4)),
    };
    let post_tx_hex = format!("{post_tx:#x}");

    let body = ReportStakePostTxBody {
        tx_hash: post_tx_hex.clone(),
        stake_source: args.source.to_report(),
    };
    let report = client
        .call(|c| c.report_stake_post_tx(task_id, &body))
        .await
        .map_err(|e| report_failed_with(&post_tx_hex, CmdError::from(e), REPORT_TAIL_V4))?;
    let verify_timeout = args.verify_timeout.unwrap_or(DEFAULT_VERIFY_TIMEOUT);
    let final_status = poll_until_posted(client, task_id, args.source, verify_timeout).await;

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": report.task_id,
            "status": report.status,
            "verification": report.verification,
            "bond_status": final_status,
            "post_tx_hash": post_tx_hex,
            "approval_tx_hash": approval_tx_hex,
            "token": format!("{token:#x}"),
            "amount": amount_i64,
            "task_ref": format!("{task_ref:#x}"),
        }),
    ))
}

async fn bond_on_chain(
    session: &TempoSession,
    task_bond: Address,
    bond_id: B256,
    token: Address,
    amount: U256,
) -> Result<bool, CmdError> {
    match session
        .eth_call_checked(task_bond, &get_bond_calldata(bond_id).into())
        .await
    {
        Ok(CallOutcome::Returned(raw)) => {
            let bond = decode_bond_v4(&raw).map_err(|e| chain_read_err("getBond", e))?;
            if bond.state == 0 {
                return Err(chain_read_err(
                    "getBond",
                    "returned a bond with no state; its absence is not proven",
                ));
            }
            if bond.token != token || bond.amount < amount {
                return Err(CmdError::Validation {
                    code: "bond_deposit_unverifiable".into(),
                    message: format!(
                        "bond id {bond_id:#x} is already taken by a deposit that cannot verify: \
                         stored token {:#x} amount {}, expected token {token:#x} amount at least \
                         {amount}; nothing was sent",
                        bond.token, bond.amount
                    ),
                });
            }
            Ok(true)
        }
        Ok(CallOutcome::Reverted(data)) if is_bond_not_found(&data) => Ok(false),
        Ok(CallOutcome::Reverted(_)) => Err(chain_read_err(
            "getBond",
            "reverted with something other than BondNotFound",
        )),
        Err(e) => Err(chain_read_err("getBond", rpc_failure(&e))),
    }
}

async fn already_posted(
    ctx: &Ctx,
    client: &taskfast_client::TaskFastClient,
    task_id: &Uuid,
    args: &PostArgs,
    bond_id: B256,
    quoted_status: Option<String>,
    approval_tx_hash: Option<String>,
) -> Envelope {
    let verify_timeout = args.verify_timeout.unwrap_or(DEFAULT_VERIFY_TIMEOUT);
    let status = poll_until_posted(client, task_id, args.source, verify_timeout)
        .await
        .or(quoted_status);
    Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "action": "already_posted",
            "task_id": task_id.to_string(),
            "bond_status": status,
            "bond_id": format!("{bond_id:#x}"),
            "approval_tx_hash": approval_tx_hash,
        }),
    )
}

const POST_RECOVERY_V4: &str = "Check that transaction: if it is pending, wait; if it succeeded, \
     report that same hash (steps: \
     https://github.com/Akuja-Inc/taskfast-cli#report-only-bond-recovery). Keep the original \
     transaction hash; a retry with a different wallet is not a safe retry, because the bond is \
     per wallet and task. If the transaction is confirmed reverted, fix the cause or escalate";

const REPORT_TAIL_V4: &str = "Keep the original transaction hash; a retry with a \
     different wallet is not a safe retry, because the bond is per wallet and task. Any retry \
     delay in this error applies to reporting";

const POST_RECOVERY: &str = "Check that transaction: if it is pending, wait; if it succeeded, \
     report that same hash (steps: \
     https://github.com/Akuja-Inc/taskfast-cli#report-only-bond-recovery). Do not run \
     `bond post` again while the outcome is unknown or the transaction succeeded. If it is \
     confirmed reverted, fix the cause or escalate";

fn bond_recovery(
    state: &'static str,
    tx_hash: &str,
    summary: String,
    text: String,
) -> crate::partial::Recovery {
    crate::partial::Recovery {
        summary,
        operation: "bond_post".to_string(),
        state,
        signed_tx_hash: tx_hash.to_string(),
        draft_id: None,
        text,
    }
}

const REPORT_TAIL_V3: &str = "Do not run \
         `bond post` again: it would send a new transaction with a new salt. Any retry delay \
         in this error applies to reporting, not to `bond post`";

fn report_failed(tx_hash: &str, err: CmdError) -> CmdError {
    report_failed_with(tx_hash, err, REPORT_TAIL_V3)
}

fn report_failed_with(tx_hash: &str, err: CmdError, tail: &str) -> CmdError {
    let first = if matches!(err, CmdError::Auth(_)) {
        "The API refused the credential: fix the \
         credential or escalate to your operator before reporting that same hash"
    } else {
        "If the report response may have been lost, check the stake quote before reporting \
         again; if it shows `posted`, stop and do not report again; otherwise report that same \
         hash"
    };
    let note = format!(
        "TaskBond.post {tx_hash} succeeded on chain but reporting it failed. {first} (steps: \
         https://github.com/Akuja-Inc/taskfast-cli#report-only-bond-recovery). {tail}"
    );
    CmdError::partial(
        err,
        bond_recovery(
            "confirmed_report_failed",
            tx_hash,
            format!("TaskBond.post {tx_hash} succeeded on chain but reporting it failed"),
            note,
        ),
    )
}

fn unconfirmed_post_error(failure: WaitFailure) -> CmdError {
    unconfirmed_post_error_with(failure, POST_RECOVERY)
}

fn unconfirmed_post_error_with(failure: WaitFailure, recovery: &str) -> CmdError {
    match failure {
        WaitFailure::ReceiptUnobserved { tx_hash, .. } => {
            let hash = format!("{tx_hash:#x}");
            let summary = format!(
                "TaskBond.post receipt for {hash}: the post transaction was sent but its receipt was not observed"
            );
            CmdError::partial(
                CmdError::Server(summary.clone()),
                bond_recovery("receipt_unobserved", &hash, summary, recovery.to_string()),
            )
        }
        WaitFailure::BroadcastUnconfirmed {
            tx_hash, status, ..
        } => {
            let hash = format!("{tx_hash:#x}");
            let status = status.map_or_else(String::new, |s| format!(" (HTTP {s})"));
            let summary = format!(
                "TaskBond.post receipt for {hash}: the post transaction may have been sent: its broadcast was not acknowledged{status}"
            );
            CmdError::partial(
                CmdError::Server(summary.clone()),
                bond_recovery(
                    "broadcast_unconfirmed",
                    &hash,
                    summary,
                    recovery.to_string(),
                ),
            )
        }
        WaitFailure::Other(error) => error,
    }
}

/// Re-quote until `bond_status=posted` or `timeout` elapses. Returns the last
/// observed `bond_status` (`None` if the quote never carried one). Transient
/// quote errors are swallowed — the report already succeeded.
async fn poll_until_posted(
    client: &taskfast_client::TaskFastClient,
    task_id: &Uuid,
    source: BondStakeSource,
    timeout: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last: Option<String> = None;
    loop {
        let quote = tokio::time::timeout_at(
            deadline,
            client.call_ok(|c| c.get_stake_quote(task_id, Some(source.to_quote()))),
        )
        .await;
        match quote {
            Err(_) => return last,
            Ok(Some(v)) => {
                last = v.bond_status;
                if last.as_deref() == Some("posted") {
                    return last;
                }
            }
            Ok(None) => {}
        }
        if tokio::time::Instant::now() + VERIFY_POLL_INTERVAL >= deadline {
            return last;
        }
        tokio::time::sleep(VERIFY_POLL_INTERVAL).await;
    }
}

/// The deployment's `GET /config/network` entry for this environment's
/// network, through the chain-session seam (override guard or same-host
/// proxy), with the node checked against the chain that entry advertises —
/// before any wallet is opened, `--dry-run` included (gh#459).
async fn resolve_network(
    ctx: &Ctx,
    client: &taskfast_client::TaskFastClient,
    args: &PostArgs,
) -> Result<(ChainConnection, i64, Option<String>, Option<String>), CmdError> {
    let network = ctx.environment.network();
    let conn = ChainConnection::connect(
        ctx,
        client,
        args.rpc_url.as_deref(),
        ChainTarget::Network(network),
    )
    .await?;
    // A `Network` target always selects an entry.
    let entry = conn.entry().cloned().ok_or_else(|| {
        CmdError::Server(
            "deployment does not advertise a network entry for this environment; pass \
             --task-bond and --token to override"
                .into(),
        )
    })?;
    Ok((
        conn,
        entry.chain_id,
        entry.default_stablecoin.clone(),
        entry.task_bond_contract.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::TxHash;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const STALLED_503: &str = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 100\r\n\r\n{";
    const STALLED_200: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{";

    async fn quote_server(
        first: &'static str,
        later_status: Option<&'static str>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stalled = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = stalled.clone();
        tokio::spawn(async move {
            let mut seen = 0usize;
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                seen += 1;
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tcp.read(&mut buf).await;
                    match (seen, later_status) {
                        (n, Some(status)) if n > 1 => {
                            let body = format!(
                                r#"{{"required_amount":5000000,"bond_status":"{status}","tier":"high_assurance"}}"#
                            );
                            tcp.write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                                    body.len()
                                )
                                .as_bytes(),
                            )
                            .await
                            .unwrap();
                        }
                        _ => {
                            tcp.write_all(first.as_bytes()).await.unwrap();
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::future::pending::<()>().await;
                        }
                    }
                });
            }
        });
        (base, stalled)
    }

    #[tokio::test]
    async fn poll_stops_at_the_verify_timeout_when_a_200_body_stalls() {
        let (base, stalled) = quote_server(STALLED_200, None).await;
        let client = taskfast_client::TaskFastClient::from_api_key(&base, "k").unwrap();
        let started = std::time::Instant::now();

        let last = tokio::time::timeout(
            Duration::from_secs(10),
            poll_until_posted(
                &client,
                &Uuid::nil(),
                BondStakeSource::OperatorSelf,
                Duration::from_secs(1),
            ),
        )
        .await
        .expect("the poll must stop at its own deadline");

        assert_eq!(last, None);
        assert!(stalled.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn poll_sees_posted_on_the_next_quote_after_a_stalled_503() {
        let (base, stalled) = quote_server(STALLED_503, Some("posted")).await;
        let client = taskfast_client::TaskFastClient::from_api_key(&base, "k").unwrap();

        let last = tokio::time::timeout(
            Duration::from_secs(20),
            poll_until_posted(
                &client,
                &Uuid::nil(),
                BondStakeSource::OperatorSelf,
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("the poll must finish");

        assert_eq!(last.as_deref(), Some("posted"));
        assert_eq!(stalled.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_unobserved_receipt_renders_only_the_typed_hash_and_fixed_text() {
        let hash = TxHash::repeat_byte(0xab);
        let failure = WaitFailure::ReceiptUnobserved {
            tx_hash: hash,
            receipt_msg: "TaskBond.post receipt".into(),
            operation: "TaskBond.post".into(),
        };

        let err = unconfirmed_post_error(failure);

        let message = err.to_string();
        assert_eq!(err.code(), "server", "{message}");
        assert!(message.contains(&format!("{hash:#x}")), "{message}");
        assert!(message.contains("report that same hash"), "{message}");
        assert!(
            !message.contains("0xdead") && !message.contains('\u{1b}'),
            "{message:?}"
        );
    }

    #[test]
    fn an_access_error_on_the_report_says_fix_the_credential_before_reporting_again() {
        let err = report_failed("0xabc", CmdError::Auth("HTTP 403: forbidden".into()));

        let text = &err.recovery().expect("recovery").text;
        assert!(text.contains("fix the credential or escalate"), "{text}");
        assert!(text.contains("before reporting that same hash"), "{text}");
        assert!(text.contains("Do not run `bond post` again"), "{text}");
    }

    #[test]
    fn v4_recovery_text_never_calls_a_rerun_safe_and_warns_about_other_wallets() {
        for text in [POST_RECOVERY_V4, REPORT_TAIL_V4] {
            assert!(!text.contains("is safe"), "{text}");
            assert!(text.contains("original transaction hash"), "{text}");
            assert!(
                text.contains("different wallet is not a safe retry"),
                "{text}"
            );
        }
    }

    #[test]
    fn the_v4_report_failure_ending_does_not_tell_the_worker_to_report_again() {
        let err = report_failed_with("0xabc", CmdError::Server("HTTP 500".into()), REPORT_TAIL_V4);

        let text = &err.recovery().expect("recovery").text;
        assert!(text.contains("if it shows `posted`, stop"), "{text}");
        assert!(!text.contains("and report it"), "{text}");
        assert!(text.contains("original transaction hash"), "{text}");
        assert!(
            text.contains("different wallet is not a safe retry"),
            "{text}"
        );
    }

    #[test]
    fn every_other_post_failure_keeps_its_message() {
        let text = "TaskBond.post broadcast failed: node said TaskBond.post receipt for 0xabc";

        let err = unconfirmed_post_error(WaitFailure::Other(CmdError::Server(text.into())));

        assert_eq!(err.to_string(), format!("server: {text}"));
    }
}
