// SPDX-License-Identifier: MIT
//! `taskfast escrow sign <bid_id>` — headless poster escrow signing.
//!
//! Replaces the web-UI-only wagmi + passkey path at `assets/js/escrow_sign.js`.
//! Picks up bids the server parked in `:accepted_pending_escrow` after
//! `taskfast bid accept` and drives them to `:accepted` without a browser:
//!
//!  1. `GET /bids/:id/escrow/params` → server-derived on-chain params.
//!  2. EIP-712 `DistributionDomain` from those params (chain_id +
//!     task_escrow_contract) — the venue's escrow for zone-bound tasks.
//!  3. ERC-20 `balance` preflight, then `allowance`; `approve` if short.
//!  4. Random 32-byte salt → `compute_escrow_id` (matches Solidity).
//!  5. EIP-712 `DistributionApproval(escrowId, deadline)` — `sign_distribution`;
//!     skipped when the params carry `review_window_seconds` (v3 venue).
//!  6. `TaskEscrow.open` / `openWithMemo` — or `openWithReview` when the params
//!     carry `review_window_seconds` (v3 venue) — broadcast + wait for receipt.
//!  7. `POST /bids/:id/escrow/finalize` with voucher (+ sig + deadline without a review window).
//!
//! The params request always sends `review_clock=2`: a v3 venue refuses it
//! otherwise (409 `review_clock_client_required`).
//!
//! Memo is server-driven: `memo_hash` in the params payload selects
//! `openWithMemo` vs `open`. No `--memo` flag.
//!
//! Error mapping delegates to `TaskFastClient::call` (401|403→Auth, 409|422→
//! Validation). Keystore / signing failures surface as `Wallet` (exit 5).
//!
//! Every chain touch goes through [`ChainConnection`]: the escrow params'
//! `chain_id` selects the deployment's entry (L1 or a Tempo Zone venue), the
//! proxy must be same-host, the node's `eth_chainId` must match, and the
//! keystore unlocks behind the same seam.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use alloy_primitives::{Address, Bytes, B256, U256};
use clap::Parser;
use serde_json::json;
use uuid::Uuid;

use super::{parse_duration, CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::tempo_session::{
    chain_read_err, chain_target, rpc_failure, ChainConnection, ChainTarget, Guarded, TempoSession,
    WalletOpts,
};

use taskfast_agent::chain::{
    compute_escrow_id, decode_escrow_poster, decode_escrow_state, decode_escrow_worker,
    decode_u256, execute_refund_calldata, get_escrow_calldata, open_calldata,
    parse_escrow_contract, refund_calldata, refund_requested_at_calldata,
    review_window_of_calldata, submit_work_calldata, submitted_at_of_calldata, EscrowIdParams,
    ESCROW_STATE_LEGEND, ESCROW_STATE_OPEN, ESCROW_STATE_PENDING_REFUND, ESCROW_STATE_REFUNDED,
};
use taskfast_chains::tempo::{sign_distribution, DistributionDomain};
use taskfast_client::api::types::{
    BidEscrowFinalizeRequest, BidEscrowFinalizeRequestPosterApprovalDeadline,
    BidEscrowParamsResponse, GetBidEscrowParamsReviewClock, RecordPayoutApprovalBody,
};
use taskfast_client::TaskFastClient;

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Sign + broadcast the on-chain escrow for a deferred bid; POST finalize.
    Sign(SignArgs),
    /// Worker: send `submitWork(escrowId)` from your wallet so the review clock
    /// starts on chain. `task submit` / `task remedy` already do this; run it
    /// to retry after one reports `handed_in_clock_not_started`, once you have
    /// checked any transaction hash that report names.
    SubmitWork(SubmitWorkArgs),
    /// Poster: sign and record a 24-48 h payout approval for an approved v3
    /// task. `task approve` already does this; run it to retry after exit 9,
    /// or when a task was approved without `task approve`. Safe to repeat.
    PayoutApproval(PayoutApprovalArgs),
    /// Poster: get the escrow of a cancelled task back. Sends `refund` when no
    /// request is on chain, nothing while the delay runs, `executeRefund` once
    /// it has passed. Safe to repeat.
    Refund(RefundArgs),
}

/// Wallet/RPC flags as for `escrow submit-work`; the task must be one you posted.
#[derive(Debug, Parser)]
pub struct RefundArgs {
    /// Task UUID. Its payment must be `refund_pending`; caller must be the poster.
    pub task_id: String,

    /// Keystore reference (same form as `taskfast escrow sign`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`).
    #[arg(
        long,
        env = "TASKFAST_RECEIPT_TIMEOUT",
        value_parser = super::parse_duration,
    )]
    pub receipt_timeout: Option<std::time::Duration>,
}

/// Wallet/RPC flags as for `escalate timeout-resolve`; the task must be one you work on.
#[derive(Debug, Parser)]
pub struct SubmitWorkArgs {
    /// Task UUID. Must be `under_review`; caller must be the escrow's worker.
    pub task_id: String,

    /// Keystore reference (same form as `taskfast escrow sign`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`).
    #[arg(
        long,
        env = "TASKFAST_RECEIPT_TIMEOUT",
        value_parser = super::parse_duration,
    )]
    pub receipt_timeout: Option<std::time::Duration>,
}

#[derive(Debug, Parser)]
pub struct SignArgs {
    /// Bid UUID. Bid must be in `:accepted_pending_escrow`; caller must be
    /// the parent task's poster.
    pub bid_id: String,

    /// Keystore reference (same form as `taskfast post` / `settle`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Poster wallet address preflight (0x-prefixed). When set, we fail
    /// before touching the chain if the keystore decrypts to a mismatch.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated
    /// proxy URL for `params.chain_id` (reverse-looked-up in the
    /// `GET /config/network` map returned by the backend).
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Skip the on-chain `allowance` preflight + `approve` tx. Only safe when
    /// the caller already granted a sufficient allowance out-of-band. The
    /// balance preflight still runs.
    #[arg(long)]
    pub skip_allowance_check: bool,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`). Falls
    /// back to `receipt_timeout` in config, then a chain-aware default
    /// (3min mainnet, 1min testnet).
    #[arg(
        long,
        env = "TASKFAST_RECEIPT_TIMEOUT",
        value_parser = parse_duration,
    )]
    pub receipt_timeout: Option<Duration>,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::Sign(a) => sign(ctx, a).await,
        Command::PayoutApproval(a) => payout_approval(ctx, a).await,
        Command::Refund(a) => {
            let opts = WalletOpts {
                keystore: a.keystore.as_deref(),
                password_file: a.wallet_password_file.as_deref(),
                wallet_address: a.wallet_address.as_deref(),
                rpc_url: a.rpc_url.as_deref(),
                receipt_timeout: a.receipt_timeout,
            };
            let task_id = Uuid::parse_str(&a.task_id)
                .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
            let data = refund(ctx, &task_id, &opts, false).await?;
            Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
        }
        Command::SubmitWork(a) => {
            let opts = WalletOpts {
                keystore: a.keystore.as_deref(),
                password_file: a.wallet_password_file.as_deref(),
                wallet_address: a.wallet_address.as_deref(),
                rpc_url: a.rpc_url.as_deref(),
                receipt_timeout: a.receipt_timeout,
            };
            let task_id = Uuid::parse_str(&a.task_id)
                .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
            let data = submit_work(ctx, &task_id, &opts, false).await?;
            Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
        }
    }
}

async fn sign(ctx: &Ctx, args: SignArgs) -> CmdResult {
    // 1. Validate bid UUID locally.
    let bid_id = Uuid::parse_str(&args.bid_id)
        .map_err(|e| CmdError::Usage(format!("bid id must be a UUID: {e}")))?;

    let client = ctx.client()?;

    // 2. Fetch escrow params — server enforces poster-auth + bid status.
    let params = match fetch_params(&client, &bid_id).await {
        Ok(v) => v,
        Err(taskfast_client::Error::Validation { code, .. }) if code == "already_funded" => {
            return Ok(super::escrow_v4::already_funded(ctx, None));
        }
        Err(mapped) => {
            // Version-skew hint: a server predating the v2 arbitrated-escrow
            // rollout omits `arbitrator_address`, which this CLI now requires,
            // so the 200 body fails to deserialize into a generic serde
            // "missing field" decode error. Surface something actionable.
            // ponytail: substring-match the stable serde message; revisit if
            // the generated field is ever renamed.
            if matches!(&mapped, taskfast_client::Error::Decode(_))
                && mapped.to_string().contains("arbitrator_address")
            {
                return Err(CmdError::Validation {
                    code: "server_missing_arbitrator".into(),
                    message: "server omitted `arbitrator_address`; this deployment predates \
                              v2 arbitrated escrow — upgrade the server or use a CLI version \
                              that matches it"
                        .into(),
                });
            }
            // Any other undecodable body (e.g. a non-integer or oversized
            // `review_window_seconds`): say plainly that nothing was sent.
            if let taskfast_client::Error::Decode(m) = &mapped {
                return Err(CmdError::Decode(format!(
                    "server escrow params response is malformed ({m}); no transaction was sent"
                )));
            }
            return Err(mapped.into());
        }
    };

    if super::escrow_v4::is_v4(&params) {
        return super::escrow_v4::sign_v4(ctx, &args, &client, bid_id, params).await;
    }

    // 3. The EIP-712 signing domain comes from the escrow params themselves
    //    (chain_id + task_escrow_contract), built below once task_escrow is
    //    parsed. For a zone-bound task that is the venue's escrow — the
    //    contract that verifies the DistributionApproval. Sourcing the domain
    //    from the global `GET /agents/me/readiness` settlement_domain instead
    //    hard-failed zone tasks whose escrow lives off the L1 contract (gh#111).

    // 4. Parse addresses + scale decimal amounts to U256 raw units.
    let token_address: Address = params.token_address.parse().map_err(|e| {
        CmdError::Decode(format!(
            "server token_address `{}` not a valid EVM address: {e}",
            params.token_address
        ))
    })?;
    let task_escrow = parse_escrow_contract("task_escrow_contract", &params.task_escrow_contract)
        .map_err(CmdError::Decode)?;
    let worker: Address = params.worker_address.parse().map_err(|e| {
        CmdError::Decode(format!(
            "server worker_address `{}` not a valid EVM address: {e}",
            params.worker_address
        ))
    })?;
    let platform_wallet: Address = params.platform_wallet.parse().map_err(|e| {
        CmdError::Decode(format!(
            "server platform_wallet `{}` not a valid EVM address: {e}",
            params.platform_wallet
        ))
    })?;
    // Canonical v2 ArbitratedEscrow binds the arbitrator into open/openWithMemo,
    // the escrow-id preimage, and EscrowOpened. Omitting it reverts the open on
    // the v2 contract and breaks server-side arbitrator validation (gh#674).
    let arbitrator: Address = params.arbitrator_address.parse().map_err(|e| {
        CmdError::Decode(format!(
            "server arbitrator_address `{}` not a valid EVM address: {e}",
            params.arbitrator_address
        ))
    })?;
    // A zero arbitrator is never valid on v2: `open` reverts with
    // arbitrator_not_in_pool. Reject it client-side before signing/broadcast
    // rather than burning the approve tx's gas on a doomed open (gh#674).
    if arbitrator == Address::ZERO {
        return Err(CmdError::Decode(
            "server returned a zero arbitrator_address; the v2 escrow open requires a \
             pool arbitrator and would revert (arbitrator_not_in_pool)"
                .to_string(),
        ));
    }

    // Signing domain: the escrow that will verify the DistributionApproval is
    // task_escrow_contract itself (the venue's escrow for a zone-bound task),
    // so it is the EIP-712 verifying contract. chain_id likewise comes from the
    // per-task params, not the global readiness domain (gh#111).
    let chain_id_u64 = u64::try_from(params.chain_id).map_err(|_| {
        CmdError::Decode(format!(
            "escrow params chain_id={} is negative",
            params.chain_id
        ))
    })?;
    let verifying_contract = task_escrow;
    let domain = DistributionDomain::new(chain_id_u64, verifying_contract);

    let decimals = u8::try_from(params.decimals).map_err(|_| {
        CmdError::Decode(format!(
            "escrow params decimals={} out of u8 range",
            params.decimals
        ))
    })?;
    let deposit = decimal_to_u256(&params.amount, decimals)?;
    let platform_fee = decimal_to_u256(&params.platform_fee_amount, decimals)?;

    // 5. Optional memo — pass through exactly; server re-derives authoritative
    //    memo on finalize, so a client mismatch is a Validation error there.
    let memo_hash_opt: Option<B256> = params
        .memo_hash
        .as_deref()
        .map(|s| {
            B256::from_str(s).map_err(|e| {
                CmdError::Decode(format!(
                    "server memo_hash `{s}` not a 0x-prefixed 32-byte hex: {e}"
                ))
            })
        })
        .transpose()?;

    // 5b. Review window (v3 venue). Validated here, before the keystore, any
    //     approve tx or the dry-run envelope: a bad window must send nothing.
    let review_window = review_window_from(&params)?;
    let open_deadline = open_approval_deadline(&params)?;

    // 6. Resolve the chain endpoint (override or the deployment's same-host
    //    proxy for `params.chain_id`) and unlock the wallet behind the seam.
    let wallet = WalletOpts {
        keystore: args.keystore.as_deref(),
        password_file: args.wallet_password_file.as_deref(),
        wallet_address: args.wallet_address.as_deref(),
        rpc_url: args.rpc_url.as_deref(),
        receipt_timeout: args.receipt_timeout,
    };
    let conn = ChainConnection::resolve(
        ctx,
        &client,
        wallet.rpc_url,
        ChainTarget::ChainId(params.chain_id),
    )
    .await?;
    let rpc_url = conn.rpc_url().to_string();
    // Unlocks the wallet, then verifies the node's chain id unless --dry-run.
    let session = conn.into_session(ctx, &wallet, "escrow approval").await?;
    let signer = session.signer();

    // 7. Derive random salt + predicted escrow_id. Must byte-match Solidity
    //    `TaskEscrow.computeEscrowId`. See
    //    `taskfast-agent::chain::compute_escrow_id` for the caveat on
    //    fee-on-transfer tokens.
    let salt = B256::from(rand::random::<[u8; 32]>());
    let escrow = EscrowIdParams {
        poster: signer.address(),
        worker,
        token: token_address,
        deposit,
        platform_fee_amount: platform_fee,
        platform: platform_wallet,
        arbitrator,
        salt,
    };
    let escrow_id = compute_escrow_id(&escrow);

    // 8. Sign DistributionApproval(escrowId, deadline). The deadline is the
    //    server-issued `poster_approval_deadline` (absolute Unix seconds), signed
    //    verbatim — the CLI is a dumb orchestrator and does not own this policy
    //    value. Defense-in-depth: if the just-fetched deadline already has less
    //    than `poster_approval_min_lifetime` remaining, abort *before* any tx so
    //    we never strand funds behind an approval the server would reject at
    //    finalize (gh#118 / taskfast#935).
    let mut approval = open_deadline
        .map(|d| sign_distribution(signer, &domain, escrow_id, U256::from(d)).map(|sig| (d, sig)))
        .transpose()?;

    // 9. Build open / openWithMemo calldata up front — we reuse it for the
    //    dry-run envelope and the live broadcast.
    let open_calldata: Bytes = open_calldata(&escrow, memo_hash_opt, review_window).into();

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_sign_escrow",
                "bid_id": bid_id.to_string(),
                "task_id": params.task_id.to_string(),
                "escrow_id": format!("{escrow_id:#x}"),
                "arbitrator": format!("{arbitrator:#x}"),
                "salt": format!("{salt:#x}"),
                "deadline": approval.as_ref().map(|(d, _)| *d),
                "signature": approval.as_ref().map(|(_, s)| s),
                "open_calldata": format!("0x{}", hex::encode(&open_calldata)),
                "memo_hash": params.memo_hash,
                "rpc_url": rpc_url,
                "domain": {
                    "chain_id": chain_id_u64,
                    "verifying_contract": format!("{verifying_contract:#x}"),
                },
            }),
        ));
    }

    // (Live only: the node's chain id was verified and pinned before the
    // keystore was unlocked.)

    // 10. Live RPC: balance preflight, then allowance preflight + optional
    //     approve. TaskEscrow.open calls transferFrom for `deposit +
    //     platformFeeAmount` in a single call, so balance/allowance/approve must
    //     cover the sum — not just deposit. The balance check always runs:
    //     `--skip-allowance-check` governs only the allowance + approve path.
    let total_required = deposit
        .checked_add(platform_fee)
        .ok_or_else(|| CmdError::Decode("deposit + platform_fee overflow U256".into()))?;

    let balance = session
        .erc20_balance_of(token_address, session.address())
        .await?;
    if balance < total_required {
        return Err(CmdError::Usage(format!(
            "poster balance {balance} < required {total_required} (deposit {deposit} + fee {platform_fee}) on token {token_address:#x}"
        )));
    }

    let mut approval_tx_hex: Option<String> = None;
    if !args.skip_allowance_check {
        approval_tx_hex = session
            .ensure_allowance(token_address, task_escrow, total_required)
            .await?
            .map(|h| format!("{h:#x}"));
    }

    // 11. Broadcast TaskEscrow.open / openWithMemo, wait for receipt.
    let voucher_tx = session
        .send_transaction_and_wait(
            task_escrow,
            open_calldata,
            "open",
            Some(" — finalize aborted"),
        )
        .await?;
    let voucher_hex = format!("{voucher_tx:#x}");

    // 12. POST finalize. The escrow is already funded on-chain, so the voucher
    //     (open tx hash / escrowId) and salt are fixed. If the server rejects the
    //     signed deadline as `deadline_below_minimum` (a fetch gone stale between
    //     params and finalize), re-fetch params and re-sign *the same voucher*
    //     with the fresh deadline — a cheap re-sign, no new tx, no orphaned
    //     escrow. Bounded to one retry; the pre-broadcast abort makes it rare.
    let mut attempts = 0u8;
    let resp = loop {
        // Checked back to i64 at the API boundary — `deadline_unix` originates as
        // the i64 `poster_approval_deadline`, so this always fits, but an explicit
        // conversion refuses to silently wrap if the generated type ever widens.
        let (poster_approval_signature, poster_approval_deadline) = match &approval {
            Some((d, sig)) => {
                let deadline_i64 = i64::try_from(*d)
                    .map_err(|_| CmdError::Decode(format!("deadline {d} exceeds i64 range")))?;
                (
                    Some(sig.clone()),
                    Some(BidEscrowFinalizeRequestPosterApprovalDeadline::Integer(
                        deadline_i64,
                    )),
                )
            }
            None => (None, None),
        };
        let body = BidEscrowFinalizeRequest {
            voucher: voucher_hex.clone(),
            poster_approval_signature,
            poster_approval_deadline,
            memo_hash: params.memo_hash.clone(),
        };
        match client.call(|c| c.finalize_bid_escrow(&bid_id, &body)).await {
            Ok(r) => break r,
            Err(mapped) => {
                if attempts == 0 && approval.is_some() && is_deadline_below_minimum(&mapped) {
                    attempts += 1;
                    let fresh = fetch_params(&client, &bid_id).await?;
                    let deadline = server_deadline_or_abort(&fresh)?;
                    let sig = sign_distribution(
                        session.signer(),
                        &domain,
                        escrow_id,
                        U256::from(deadline),
                    )?;
                    approval = Some((deadline, sig));
                    continue;
                }
                return Err(mapped.into());
            }
        }
    };

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "bid_id": resp.bid_id,
            "task_id": resp.task_id,
            "status": resp.status,
            "task_status": resp.task_status,
            "escrow_id": format!("{escrow_id:#x}"),
            "voucher_tx_hash": voucher_hex,
            "approval_tx_hash": approval_tx_hex,
            "deadline": approval.as_ref().map(|(d, _)| *d),
        }),
    ))
}

/// `GET /bids/:id/escrow/params`, always declaring the review clock. Every
/// fetch goes through here so none can forget the flag (a v3 venue answers 409
/// `review_clock_client_required` without it). A v4 intent accepts only `3`, so
/// that 409 on `2` is answered once with `3`.
async fn fetch_params(
    client: &TaskFastClient,
    bid_id: &Uuid,
) -> Result<BidEscrowParamsResponse, taskfast_client::Error> {
    match client
        .call(|c| c.get_bid_escrow_params(bid_id, Some(GetBidEscrowParamsReviewClock::X2)))
        .await
    {
        Err(taskfast_client::Error::Validation { code, .. })
            if code == "review_clock_client_required" =>
        {
            let params = client
                .call(|c| c.get_bid_escrow_params(bid_id, Some(GetBidEscrowParamsReviewClock::X3)))
                .await?;
            if super::escrow_v4::is_v4(&params) {
                Ok(params)
            } else {
                Err(taskfast_client::Error::Validation {
                    code: "funding_terms_invalid".into(),
                    message: "server answered review_clock=3 without the v4 funding terms; \
                              no transaction was sent"
                        .into(),
                })
            }
        }
        other => other,
    }
}

/// Largest window the browser accepts (`Number.isSafeInteger`). A client-side
/// sanity bound only; the 1 h–72 h policy bound is the server's and the contract's.
const MAX_REVIEW_WINDOW_SECONDS: i64 = (1 << 53) - 1;

/// `None` (absent or null) → legacy `open`. A present window must be a
/// positive safe integer or we abort before any transaction (browser parity).
pub(super) fn review_window_from(
    params: &BidEscrowParamsResponse,
) -> Result<Option<U256>, CmdError> {
    match params.review_window_seconds {
        None => Ok(None),
        Some(s) if (1..=MAX_REVIEW_WINDOW_SECONDS).contains(&s) => Ok(Some(U256::from(s))),
        Some(s) => Err(CmdError::Validation {
            code: "invalid_review_window".into(),
            message: format!(
                "server review_window_seconds={s} must be a positive integer \
                 (at most {MAX_REVIEW_WINDOW_SECONDS}); refusing to open the escrow"
            ),
        }),
    }
}

/// Return the server-issued `poster_approval_deadline` (Unix seconds) after the
/// defense-in-depth floor check: if it already carries less than
/// `poster_approval_min_lifetime` remaining, abort so no tx is ever broadcast
/// against an approval the server would reject at finalize (gh#118). This should
/// never fire when params are fetched immediately before signing — it catches a
/// stale fetch, clock skew, or a retry.
fn server_deadline_or_abort(params: &BidEscrowParamsResponse) -> Result<u64, CmdError> {
    let (Some(raw_deadline), Some(raw_min_lifetime)) = (
        params.poster_approval_deadline,
        params.poster_approval_min_lifetime,
    ) else {
        return Err(CmdError::Validation {
            code: "server_missing_approval_deadline".into(),
            message: "server omitted `poster_approval_deadline`; this deployment predates \
                      the server-issued escrow deadline — upgrade the server or use a CLI \
                      version that matches it"
                .into(),
        });
    };
    let deadline = u64::try_from(raw_deadline).map_err(|_| {
        CmdError::Decode(format!(
            "server poster_approval_deadline={raw_deadline} is negative"
        ))
    })?;
    let min_lifetime = u64::try_from(raw_min_lifetime).map_err(|_| {
        CmdError::Decode(format!(
            "server poster_approval_min_lifetime={raw_min_lifetime} is negative"
        ))
    })?;
    let now = u64::try_from(jiff::Timestamp::now().as_second())
        .map_err(|_| CmdError::Decode("system clock before epoch".into()))?;
    let remaining = deadline.saturating_sub(now);
    if remaining < min_lifetime {
        return Err(CmdError::Validation {
            code: "deadline_below_minimum".into(),
            message: format!(
                "server-issued deadline has {remaining}s remaining, below the \
                 {min_lifetime}s minimum — aborting rather than sign an approval the \
                 server will reject. Re-run once the server re-issues a deadline."
            ),
        });
    }
    Ok(deadline)
}

fn open_approval_deadline(params: &BidEscrowParamsResponse) -> Result<Option<u64>, CmdError> {
    if params.review_window_seconds.is_some() {
        return Ok(None);
    }
    server_deadline_or_abort(params).map(Some)
}

/// True when the API surfaced the server's `deadline_below_minimum` finalize
/// rejection, so the caller can re-fetch params + re-sign rather than fail hard.
fn is_deadline_below_minimum(err: &taskfast_client::Error) -> bool {
    matches!(
        err,
        taskfast_client::Error::Validation { code, .. } if code == "deadline_below_minimum"
    )
}

/// Scale a decimal string (`"75.00"`) to raw U256 token units given `decimals`.
/// Rejects negatives, exponential notation, and fractional digits that exceed
/// `decimals` (would silently truncate user intent).
pub(super) fn decimal_to_u256(s: &str, decimals: u8) -> Result<U256, CmdError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(CmdError::Decode("empty decimal amount".into()));
    }
    if trimmed.starts_with('-') {
        return Err(CmdError::Decode(format!(
            "negative amount `{s}` disallowed"
        )));
    }
    let (whole, frac) = match trimmed.split_once('.') {
        Some((w, f)) => (w, f),
        None => (trimmed, ""),
    };
    let frac_len = frac.len();
    if frac_len > decimals as usize {
        return Err(CmdError::Decode(format!(
            "amount `{s}` has {frac_len} fractional digits but token has only {decimals}"
        )));
    }
    let mut combined = String::with_capacity(whole.len() + decimals as usize);
    combined.push_str(whole);
    combined.push_str(frac);
    for _ in 0..(decimals as usize - frac_len) {
        combined.push('0');
    }
    // Strip leading zeros but keep at least one digit so "0" parses.
    let stripped = combined.trim_start_matches('0');
    let digits = if stripped.is_empty() { "0" } else { stripped };
    U256::from_str_radix(digits, 10)
        .map_err(|e| CmdError::Decode(format!("amount `{s}` not parseable as integer: {e}")))
}

// ─── worker `submitWork` (taskfast#2044) ──────────────────────────────────

/// True when the chain already holds this hand-in. The server sets
/// `review_deadline = hand-in time + window`, and the chain send follows the
/// hand-in, so a send for the current hand-in always lands at or after it;
/// an earlier hand-in's `submittedAt + window` is strictly below.
fn already_recorded(submitted_at: U256, window: U256, review_deadline: U256) -> bool {
    !submitted_at.is_zero() && submitted_at.saturating_add(window) >= review_deadline
}

/// A contract from before the review clock has no `reviewWindowOf`: the call
/// reverts (JSON-RPC execution error) or returns nothing. That is a legacy
/// escrow, not a failure; transport and decode errors still are.
async fn review_window(
    conn: &ChainConnection,
    contract: Address,
    escrow_id: B256,
) -> Result<U256, CmdError> {
    match conn
        .eth_call(contract, &review_window_of_calldata(escrow_id).into())
        .await
    {
        Ok(b) if b.is_empty() => Ok(U256::ZERO),
        Ok(b) => decode_u256(&b).map_err(|e| chain_read_err("reviewWindowOf", e)),
        Err(taskfast_agent::tempo_rpc::RpcError::Rpc { code, message })
            if code == 3 || message.to_lowercase().contains("revert") =>
        {
            Ok(U256::ZERO)
        }
        Err(e) => Err(chain_read_err("reviewWindowOf", rpc_failure(&e))),
    }
}

/// Send `submitWork` for the task's current hand-in. Returns the envelope data.
///
/// Order: window read (legacy escrow, window 0, returns before any wallet is
/// loaded) → task status → signer → escrow state + worker → duplicate check →
/// send. `auto` is the call after a server-accepted hand-in: a task with no
/// escrow yet, or already `complete` (auto-approve), has no clock to start.
pub(super) async fn submit_work(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
    auto: bool,
) -> Result<serde_json::Value, CmdError> {
    let client = ctx.client()?;
    let task = client.call(|c| c.get_task(task_id)).await?;
    let skipped = |reason: &str| json!({ "action": "skipped", "reason": reason });
    if auto && task.escrow_id.is_none() {
        return Ok(skipped("task has no escrow to start a review clock on"));
    }
    let target = chain_target(&task, "nothing to submit")?;
    let (contract, escrow_id) = (target.contract, target.escrow_id);
    // The task's venue chain selects the deployment's entry (L1 or a Tempo
    // Zone); the node must be on it.
    let conn = ChainConnection::connect(
        ctx,
        &client,
        opts.rpc_url,
        ChainTarget::ChainId(target.chain_id),
    )
    .await?;
    let read = |what: &'static str, data: Bytes| {
        let rpc = &conn;
        async move {
            rpc.eth_call(contract, &data)
                .await
                .map_err(|e| chain_read_err(what, rpc_failure(&e)))
        }
    };

    let window = review_window(&conn, contract, escrow_id).await?;
    if window.is_zero() {
        return Ok(json!({
            "action": "no_review_clock",
            "task_id": task_id.to_string(),
            "note": "this escrow has no review clock (legacy escrow); nothing to send",
        }));
    }
    let status = task.status.as_deref().unwrap_or("");
    if status != "under_review" {
        if auto && status == "complete" {
            return Ok(skipped("task is already complete; no review clock needed"));
        }
        return Err(CmdError::Validation {
            code: "task_not_under_review".into(),
            message: format!(
                "task status is `{status}`; the review clock starts only for a handed-in \
                 (`under_review`) task. Nothing sent"
            ),
        });
    }
    let review_deadline = task
        .review_deadline
        .and_then(|t| u64::try_from(t.as_second()).ok())
        .map(U256::from)
        .ok_or_else(|| CmdError::Validation {
            code: "review_deadline_missing".into(),
            message: "under_review task has no review_deadline; cannot tell whether this \
                      hand-in is already on chain. Nothing sent"
                .into(),
        })?;

    let state_raw = read("getEscrow", get_escrow_calldata(escrow_id).into()).await?;
    let state = decode_escrow_state(&state_raw).map_err(|e| chain_read_err("getEscrow", e))?;
    if state != ESCROW_STATE_OPEN {
        return Err(CmdError::Validation {
            code: "escrow_not_open".into(),
            message: format!(
                "escrow state on chain is {state} ({ESCROW_STATE_LEGEND}); submitWork needs an \
                 Open escrow. Nothing sent"
            ),
        });
    }
    let worker = decode_escrow_worker(&state_raw).map_err(|e| chain_read_err("getEscrow", e))?;

    let submitted_at =
        decode_u256(&read("submittedAtOf", submitted_at_of_calldata(escrow_id).into()).await?)
            .map_err(|e| chain_read_err("submittedAtOf", e))?;

    // Wallet unlock + address preflight, behind the same seam.
    let session = conn.into_session(ctx, opts, "escrow submit-work").await?;
    let signer_address = session.address();

    if worker != signer_address {
        return Err(CmdError::Validation {
            code: "not_escrow_worker".into(),
            message: format!(
                "wallet {signer_address:#x} is not the escrow's worker {worker:#x}; only the \
                 worker can submit work. Nothing sent"
            ),
        });
    }
    let common = |action: &str| {
        json!({
            "action": action,
            "task_id": task_id.to_string(),
            "escrow_id": format!("{escrow_id:#x}"),
            "to": format!("{contract:#x}"),
            "chain_id": target.chain_id,
            "from": format!("{signer_address:#x}"),
            "window": window.to_string(),
            "submitted_at": submitted_at.to_string(),
        })
    };
    if already_recorded(submitted_at, window, review_deadline) {
        return Ok(common("already_submitted"));
    }
    let calldata = Bytes::from(submit_work_calldata(escrow_id));
    let mut data = common(if ctx.dry_run {
        "would_submit_work"
    } else {
        "submit_work_submitted"
    });
    data["calldata"] = json!(format!("0x{}", hex::encode(&calldata)));
    if ctx.dry_run {
        return Ok(data);
    }

    let tx = session
        .send_transaction_and_wait(
            contract,
            calldata,
            "submit-work",
            Some(
                " (InvalidState: escrow not Open; Unauthorized: not the worker wallet; \
                 InvalidReviewWindow: no review clock; SubmissionLimitReached: 4 hand-ins already recorded)",
            ),
        )
        .await?;
    data["tx_hash"] = json!(format!("{tx:#x}"));
    data["note"] =
        json!("the review clock counts from the mined block; TaskFast reads it from chain");
    Ok(data)
}

/// Chain step after a server-accepted hand-in (`task submit` / `task remedy`).
/// Any failure here is NOT a failed hand-in: it becomes
/// [`CmdError::HandedInClockNotStarted`] naming the retry command.
pub(super) async fn submit_work_after_handin(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
) -> Result<serde_json::Value, CmdError> {
    submit_work(ctx, task_id, opts, true)
        .await
        .map_err(|e| clock_unconfirmed(task_id, e))
}

const CLOCK_SUMMARY: &str = "your work IS handed in (the server accepted it), but the \
     on-chain review clock was NOT confirmed started";

fn clock_rules(task_id: &Uuid) -> String {
    format!(
        "Do not submit again. If `error.partial.signed_tx_hash` (or the recovery notice under \
         --quiet) names a transaction hash, check only that transaction on chain, never a hash \
         in diagnostic text: if it is pending, wait; if it succeeded, stop. Retry only the chain \
         step, `taskfast escrow submit-work {task_id}`, after you confirm the original did not \
         take effect"
    )
}

fn clock_unconfirmed(task_id: &Uuid, e: CmdError) -> CmdError {
    match e.recovery() {
        Some(recovery) => {
            let mut recovery = recovery.clone();
            recovery.text = format!("{}. {}", recovery.notice(), clock_rules(task_id));
            recovery.summary = CLOCK_SUMMARY.to_string();
            CmdError::partial(
                CmdError::HandedInClockNotStarted(CLOCK_SUMMARY.to_string()),
                recovery,
            )
        }
        None => CmdError::HandedInClockNotStarted(format!(
            "{CLOCK_SUMMARY}: {e}. {}",
            clock_rules(task_id)
        )),
    }
}

// ─── poster `refund` / `executeRefund` (taskfast#3218, ADR 0030) ──────────

async fn refund_requested_at(
    conn: &ChainConnection,
    contract: Address,
    escrow_id: B256,
) -> Result<U256, CmdError> {
    let raw = conn
        .eth_call(contract, &refund_requested_at_calldata(escrow_id).into())
        .await
        .map_err(|e| chain_read_err("refundRequestedAt", rpc_failure(&e)))?;
    decode_u256(&raw).map_err(|e| chain_read_err("refundRequestedAt", e))
}

fn refund_plan_field<T>(field: &str, value: Option<T>) -> Result<T, CmdError> {
    value.ok_or_else(|| CmdError::Validation {
        code: "refund_plan_incomplete".into(),
        message: format!("server refund plan has no `{field}`. Nothing sent"),
    })
}

/// Drive the poster's refund one step from chain state; the server's
/// `next_step` is only a hint. Returns the envelope data.
pub(super) async fn refund(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
    request_only: bool,
) -> Result<serde_json::Value, CmdError> {
    let client = ctx.client()?;
    let plan = match client.call(|c| c.get_payment_refund(task_id)).await {
        Ok(plan) => plan,
        Err(taskfast_client::Error::Validation { code, .. }) if code == "refund_not_pending" => {
            return Ok(json!({
                "action": "refund_not_pending",
                "task_id": task_id.to_string(),
                "note": "the task's payment is not waiting for a refund; nothing to send",
            }));
        }
        Err(e) => return Err(e.into()),
    };
    let plan_task = refund_plan_field("task_id", plan.task_id)?;
    if plan_task != *task_id {
        return Err(CmdError::Validation {
            code: "refund_plan_invalid".into(),
            message: format!(
                "server refund plan is for task {plan_task}, not {task_id}. Nothing sent"
            ),
        });
    }
    let escrow_id_raw = refund_plan_field("escrow_id", plan.escrow_id.as_deref())?;
    let escrow_id: B256 = escrow_id_raw.parse().map_err(|e| CmdError::Validation {
        code: "refund_plan_invalid".into(),
        message: format!("server escrow_id `{escrow_id_raw}` is not a bytes32: {e}"),
    })?;
    let contract_raw =
        refund_plan_field("task_escrow_contract", plan.task_escrow_contract.as_deref())?;
    let contract =
        parse_escrow_contract("task_escrow_contract", contract_raw).map_err(|message| {
            CmdError::Validation {
                code: "refund_plan_invalid".into(),
                message,
            }
        })?;
    let chain_id = refund_plan_field("chain_id", plan.chain_id)?;
    let delay_seconds = refund_plan_field("refund_delay_seconds", plan.refund_delay_seconds)?;
    let delay = u64::try_from(delay_seconds)
        .map(U256::from)
        .map_err(|_| CmdError::Validation {
            code: "refund_plan_invalid".into(),
            message: format!(
                "server refund_delay_seconds {delay_seconds} is negative. Nothing sent"
            ),
        })?;

    let conn = ChainConnection::connect(ctx, &client, opts.rpc_url, ChainTarget::ChainId(chain_id))
        .await?;
    let state_raw = conn
        .eth_call(contract, &get_escrow_calldata(escrow_id).into())
        .await
        .map_err(|e| chain_read_err("getEscrow", rpc_failure(&e)))?;
    let state = decode_escrow_state(&state_raw).map_err(|e| chain_read_err("getEscrow", e))?;
    let poster = decode_escrow_poster(&state_raw).map_err(|e| chain_read_err("getEscrow", e))?;

    let common = |action: &str| {
        json!({
            "action": action,
            "task_id": task_id.to_string(),
            "escrow_id": format!("{escrow_id:#x}"),
            "to": format!("{contract:#x}"),
            "chain_id": chain_id,
        })
    };

    let mut planned_requested_at = None;
    let (request, calldata, action, done) = match state {
        ESCROW_STATE_REFUNDED => return Ok(common("already_refunded")),
        ESCROW_STATE_OPEN => (
            true,
            Bytes::from(refund_calldata(escrow_id)),
            "refund",
            "refund_submitted",
        ),
        ESCROW_STATE_PENDING_REFUND => {
            if request_only {
                let requested_at = refund_requested_at(&conn, contract, escrow_id).await.ok();
                let now = conn.latest_block_timestamp().await.ok();
                return Ok(already_requested(
                    common("refund_already_requested"),
                    requested_at,
                    now,
                    delay,
                ));
            }
            let requested_at = refund_requested_at(&conn, contract, escrow_id).await?;
            planned_requested_at = Some(requested_at);
            let executable_at = requested_at.saturating_add(delay);
            let now = conn.latest_block_timestamp().await?;
            if now < executable_at {
                let mut data = common("waiting");
                data["executable_at"] = json!(u64::try_from(executable_at).ok());
                data["seconds_left"] = json!(u64::try_from(executable_at - now).ok());
                return Ok(data);
            }
            (
                false,
                Bytes::from(execute_refund_calldata(escrow_id)),
                "execute-refund",
                "execute_refund_submitted",
            )
        }
        other => {
            return Err(CmdError::Validation {
                code: "escrow_not_refundable".into(),
                message: format!(
                    "escrow state on chain is {other} ({ESCROW_STATE_LEGEND}); only an Open or PendingRefund escrow can be refunded. Nothing sent"
                ),
            })
        }
    };

    let session = conn.into_session(ctx, opts, "escrow refund").await?;
    let signer_address = session.address();
    if request && poster != signer_address {
        return Err(CmdError::Validation {
            code: "not_escrow_poster".into(),
            message: format!(
                "wallet {signer_address:#x} is not the escrow's poster {poster:#x}; only the poster can request a refund. Nothing sent"
            ),
        });
    }
    let mut data = common(if ctx.dry_run { "would_refund" } else { done });
    data["from"] = json!(format!("{signer_address:#x}"));
    data["calldata"] = json!(format!("0x{}", hex::encode(&calldata)));
    if ctx.dry_run {
        return Ok(data);
    }

    let mut changed_to: Option<u8> = None;
    let seen = &mut changed_to;
    let checker = &session;
    let sent = session
        .send_transaction_and_wait_guarded(
            contract,
            calldata,
            action,
            Some(
                " (InvalidState: escrow not Open/PendingRefund; Unauthorized: not the poster wallet; RefundNotReady: the delay has not passed)",
            ),
            move || async move {
                let raw = checker
                    .eth_call(contract, &get_escrow_calldata(escrow_id).into())
                    .await
                    .map_err(|e| chain_read_err("getEscrow", rpc_failure(&e)))?;
                let now = decode_escrow_state(&raw).map_err(|e| chain_read_err("getEscrow", e))?;
                if now != state {
                    *seen = Some(now);
                    return Err(CmdError::Validation {
                        code: "escrow_state_changed".into(),
                        message: format!(
                            "escrow state on chain changed from {state} to {now} ({ESCROW_STATE_LEGEND}) \
                             before the send. Nothing sent; run `taskfast escrow refund {task_id}` again"
                        ),
                    });
                }
                let Some(planned) = planned_requested_at else {
                    return Ok(());
                };
                let raw = checker
                    .eth_call(contract, &refund_requested_at_calldata(escrow_id).into())
                    .await
                    .map_err(|e| chain_read_err("refundRequestedAt", rpc_failure(&e)))?;
                let current =
                    decode_u256(&raw).map_err(|e| chain_read_err("refundRequestedAt", e))?;
                if current == planned {
                    return Ok(());
                }
                Err(CmdError::Validation {
                    code: "escrow_state_changed".into(),
                    message: format!(
                        "the refund request on chain was replaced before the send. Nothing sent; \
                         run `taskfast escrow refund {task_id}` again"
                    ),
                })
            },
        )
        .await;
    let tx = match sent {
        Ok(tx) => tx,
        Err(Guarded::Refused(_)) if changed_to == Some(ESCROW_STATE_REFUNDED) => {
            return Ok(common("already_refunded"));
        }
        Err(Guarded::Refused(_)) if request && changed_to == Some(ESCROW_STATE_PENDING_REFUND) => {
            let requested_at = session
                .eth_call(contract, &refund_requested_at_calldata(escrow_id).into())
                .await
                .ok()
                .and_then(|raw| decode_u256(&raw).ok());
            let now = session.latest_block_timestamp().await.ok();
            return Ok(already_requested(
                common("refund_already_requested"),
                requested_at,
                now,
                delay,
            ));
        }
        Err(Guarded::Refused(e) | Guarded::Failed(e)) => return Err(e),
    };
    data["tx_hash"] = json!(format!("{tx:#x}"));
    if request {
        match requested_executable_at(&session, contract, escrow_id, delay).await {
            Some(executable_at) => {
                data["executable_at"] = json!(executable_at);
                data["note"] = json!(
                    "TaskFast sends executeRefund after executable_at; run `taskfast escrow refund` again then if it has not"
                );
            }
            None => {
                data["executable_at"] = serde_json::Value::Null;
                data["warning"] = json!(
                    "the refund request is confirmed (see tx_hash) but its time could not be read back; run `taskfast escrow refund` again to see when it can be executed"
                );
            }
        }
    }
    Ok(data)
}

async fn requested_executable_at(
    session: &TempoSession,
    contract: Address,
    escrow_id: B256,
    delay: U256,
) -> Option<u64> {
    let raw = session
        .eth_call(contract, &refund_requested_at_calldata(escrow_id).into())
        .await
        .ok()?;
    let requested_at = decode_u256(&raw).ok().filter(|t| !t.is_zero())?;
    u64::try_from(requested_at.saturating_add(delay)).ok()
}

/// `data` for a refund request that is already on chain. The times are best
/// effort: a failed or zero read leaves `executable_at` null with a warning.
fn already_requested(
    mut data: serde_json::Value,
    requested_at: Option<U256>,
    now: Option<U256>,
    delay: U256,
) -> serde_json::Value {
    let executable_at = requested_at
        .filter(|t| !t.is_zero())
        .map(|t| t.saturating_add(delay));
    data["executable_at"] = json!(executable_at.and_then(|t| u64::try_from(t).ok()));
    match (executable_at, now) {
        (Some(executable_at), Some(now)) => {
            data["seconds_left"] = json!(u64::try_from(executable_at.saturating_sub(now)).ok());
            if now >= executable_at {
                data["note"] = json!(
                    "the delay has passed; TaskFast sends executeRefund, or run `taskfast escrow refund` to send it"
                );
            }
        }
        _ => {
            data["warning"] = json!(
                "a refund request is on chain but its time could not be read; run `taskfast escrow refund` to see when it can be executed"
            );
        }
    }
    data
}

/// Refund request after a server-accepted cancel (`task cancel`). Request-only:
/// an existing request is reported, never executed. Any failure is NOT a failed
/// cancel and becomes [`CmdError::CancelledRefundNotRequested`].
pub(super) async fn refund_after_cancel(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
) -> Result<serde_json::Value, CmdError> {
    refund(ctx, task_id, opts, true)
        .await
        .map_err(|e| refund_not_requested(task_id, e))
}

fn refund_not_requested(task_id: &Uuid, e: CmdError) -> CmdError {
    let command = format!("`taskfast escrow refund {task_id}`");
    match e.recovery() {
        Some(recovery) => {
            let summary = format!(
                "task {task_id} IS cancelled (the server accepted it), but the refund request is \
                 UNCONFIRMED: a transaction was signed. Do not cancel again; check that \
                 transaction before any retry of {command}"
            );
            let mut recovery = recovery.clone();
            recovery.text = format!(
                "{}. Do not cancel again. If `error.partial.signed_tx_hash` names a transaction \
                 hash, check only that transaction on chain: if it is pending, wait; if it \
                 succeeded, stop. Retry {command} only after you confirm it did not take effect",
                recovery.notice()
            );
            recovery.summary.clone_from(&summary);
            CmdError::partial(
                CmdError::CancelledRefundNotRequested {
                    message: summary,
                    retry_after: None,
                },
                recovery,
            )
        }
        None => CmdError::CancelledRefundNotRequested {
            message: format!(
                "task {task_id} IS cancelled (the server accepted it), but the refund was NOT \
                 requested: {e}. Do not cancel again. Retry only this step: {command} (safe to \
                 run more than once)"
            ),
            retry_after: e.retry_after(),
        },
    }
}

#[derive(Debug, Parser)]
pub struct PayoutApprovalArgs {
    /// Task UUID. Must be approved (`complete` or `disbursement_pending`) and posted by this agent.
    pub task_id: String,

    /// Keystore reference (same form as `taskfast settle`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,
}

const PAYOUT_APPROVAL_LIFETIME_SECS: u64 = 36 * 3600;

const PAYOUT_FAILED_STATES: [&str; 5] = [
    "disbursement_failed_permanent",
    "refund_pending",
    "refunded",
    "failed",
    "failed_permanent",
];

async fn payout_approval(ctx: &Ctx, args: PayoutApprovalArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.task_id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let opts = WalletOpts {
        keystore: args.keystore.as_deref(),
        password_file: args.wallet_password_file.as_deref(),
        wallet_address: args.wallet_address.as_deref(),
        rpc_url: args.rpc_url.as_deref(),
        receipt_timeout: None,
    };
    let data = record_payout_approval(ctx, &task_id, &opts, false).await?;
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

pub(super) async fn payout_approval_after_approve(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
) -> Result<serde_json::Value, CmdError> {
    record_payout_approval(ctx, task_id, opts, true)
        .await
        .map_err(|e| {
            CmdError::ApprovedPayoutNotSigned(format!(
                "task {task_id} IS approved (the server accepted it), but the payout approval was \
                 NOT recorded: {e}. Do not approve again. Retry only this step: \
                 `taskfast escrow payout-approval {task_id}` (safe to run more than once)"
            ))
        })
}

fn payout_not_needed(task_id: &Uuid, note: &str) -> serde_json::Value {
    json!({ "action": "not_needed", "task_id": task_id.to_string(), "note": note })
}

async fn record_payout_approval(
    ctx: &Ctx,
    task_id: &Uuid,
    opts: &WalletOpts<'_>,
    auto: bool,
) -> Result<serde_json::Value, CmdError> {
    let client = ctx.client()?;
    let task = client.call(|c| c.get_task(task_id)).await?;
    if auto && task.escrow_id.is_none() {
        return Ok(json!({ "action": "skipped", "reason": "task has no escrow" }));
    }
    match task.status.as_deref().unwrap_or("") {
        "complete" | "disbursement_pending" => {}
        "settled" => return Ok(payout_not_needed(task_id, "already paid")),
        status => {
            return Err(CmdError::Validation {
                code: "task_not_approved".into(),
                message: format!(
                    "task status is `{status}`; a payout approval is recorded only for an \
                     approved task (`complete` or `disbursement_pending`). Nothing signed"
                ),
            })
        }
    }
    let target = chain_target(&task, "nothing to approve")?;
    // Same seam as `submit-work`: the task's chain selects the deployment's
    // entry and the node is verified before the read; no tx is sent.
    let conn = ChainConnection::connect(
        ctx,
        &client,
        opts.rpc_url,
        ChainTarget::ChainId(target.chain_id),
    )
    .await?;
    if review_window(&conn, target.contract, target.escrow_id)
        .await?
        .is_zero()
    {
        return Ok(json!({
            "action": "no_review_clock",
            "task_id": task_id.to_string(),
            "note": "this escrow has no review clock; no payout approval is needed",
        }));
    }

    // The node is already verified; this only unlocks the wallet (no lock,
    // nothing is broadcast).
    let session = conn.into_session(ctx, opts, "payout approval").await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| CmdError::Signing(format!("system clock is before the epoch: {e}")))?
        .as_secs();
    let deadline = now + PAYOUT_APPROVAL_LIFETIME_SECS;
    let domain = DistributionDomain::new(
        crate::tempo_session::chain_id_u64(target.chain_id, "server-issued")?,
        target.contract,
    );
    let signature = sign_distribution(
        session.signer(),
        &domain,
        target.escrow_id,
        U256::from(deadline),
    )?;
    let mut data = json!({
        "task_id": task_id.to_string(),
        "escrow_id": format!("{:#x}", target.escrow_id),
        "from": format!("{:#x}", session.address()),
        "deadline": deadline,
    });

    if ctx.dry_run {
        data["action"] = json!("would_record_payout_approval");
        data["domain"] = json!({
            "chain_id": target.chain_id,
            "verifying_contract": format!("{:#x}", target.contract),
        });
        data["signature"] = json!(signature);
        return Ok(data);
    }

    let body = RecordPayoutApprovalBody {
        signature,
        deadline: i64::try_from(deadline)
            .map_err(|_| CmdError::Signing("approval deadline overflows i64".into()))?,
    };
    match client
        .call(|c| c.record_payout_approval(task_id, &body))
        .await
    {
        Ok(_) => {
            data["action"] = json!("payout_approval_recorded");
            Ok(data)
        }
        Err(taskfast_client::Error::Validation { code, message })
            if code == "payout_not_awaiting_approval" =>
        {
            let current = client.call_ok(|c| c.get_task(task_id)).await;
            let payment = current
                .as_ref()
                .and_then(|t| t.settlement.as_ref())
                .and_then(|s| s.payment_status.as_deref());
            if payment.is_some_and(|p| PAYOUT_FAILED_STATES.contains(&p)) {
                return Err(CmdError::Validation { code, message });
            }
            let paid = payment == Some("disbursed")
                || current.and_then(|t| t.status).as_deref() == Some("settled");
            Ok(payout_not_needed(
                task_id,
                if paid {
                    "already paid"
                } else {
                    "the server needs no new approval now: one is stored or a payout is underway"
                },
            ))
        }
        Err(taskfast_client::Error::Validation { code, message })
            if code == "approval_lifetime_out_of_range" =>
        {
            Err(CmdError::Validation {
                code,
                message: format!(
                    "{message}; the server measures from its own clock, so check this \
                     machine's clock"
                ),
            })
        }
        Err(other) => Err(other.into()),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn already_recorded_boundaries() {
        let (w, d) = (U256::from(100u64), U256::from(1000u64));
        assert!(already_recorded(U256::from(900u64), w, d)); // equal: recorded
        assert!(!already_recorded(U256::from(899u64), w, d)); // earlier hand-in
        assert!(!already_recorded(U256::ZERO, w, U256::ZERO)); // never submitted, even at deadline 0
    }
    use super::*;
    use crate::tempo_session::default_receipt_timeout_for_chain_id;
    use taskfast_chains::tempo::TEMPO_MAINNET_CHAIN_ID;

    #[test]
    fn decimal_to_u256_scales_basic() {
        assert_eq!(
            decimal_to_u256("75.00", 6).unwrap(),
            U256::from(75_000_000u64)
        );
        assert_eq!(decimal_to_u256("75", 6).unwrap(), U256::from(75_000_000u64));
        assert_eq!(decimal_to_u256("0.5", 6).unwrap(), U256::from(500_000u64));
        assert_eq!(decimal_to_u256("0", 6).unwrap(), U256::ZERO);
    }

    #[test]
    fn decimal_to_u256_rejects_excess_fractional_digits() {
        let err = decimal_to_u256("1.1234567", 6).expect_err("7 > 6 must fail");
        assert!(matches!(err, CmdError::Decode(_)), "got {err:?}");
    }

    #[test]
    fn decimal_to_u256_rejects_negative() {
        let err = decimal_to_u256("-1.00", 6).expect_err("negative must fail");
        assert!(matches!(err, CmdError::Decode(_)), "got {err:?}");
    }

    #[test]
    fn chain_id_constants_match_tempo_protocol() {
        use taskfast_chains::tempo::TEMPO_TESTNET_CHAIN_ID;
        // Pinned against server truth (`lib/task_fast/payments/tempo_constants.ex`)
        // and the `DistributionDomain` domain-separator consumer. Drift here
        // would desync the EIP-712 signing domain from the on-chain verifier.
        assert_eq!(TEMPO_MAINNET_CHAIN_ID, 4_217);
        assert_eq!(TEMPO_TESTNET_CHAIN_ID, 42_431);
    }

    #[test]
    fn default_receipt_timeout_mainnet_is_three_minutes() {
        assert_eq!(
            default_receipt_timeout_for_chain_id(4_217),
            Duration::from_mins(3)
        );
    }

    #[test]
    fn default_receipt_timeout_testnet_is_one_minute() {
        assert_eq!(
            default_receipt_timeout_for_chain_id(42_431),
            Duration::from_mins(1)
        );
    }

    #[test]
    fn default_receipt_timeout_unknown_chain_falls_back_to_testnet_budget() {
        // Dev / anvil chains get the shorter budget — mirrors `default_rpc_for`.
        assert_eq!(
            default_receipt_timeout_for_chain_id(31_337),
            Duration::from_mins(1)
        );
    }

    #[test]
    fn deadline_below_minimum_detects_only_that_code() {
        assert!(is_deadline_below_minimum(
            &taskfast_client::Error::Validation {
                code: "deadline_below_minimum".into(),
                message: "x".into(),
            }
        ));
        assert!(!is_deadline_below_minimum(
            &taskfast_client::Error::Validation {
                code: "validation_error".into(),
                message: "x".into(),
            }
        ));
        assert!(!is_deadline_below_minimum(&taskfast_client::Error::Server(
            "deadline_below_minimum".into()
        )));
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn a_lost_chain_ack_after_a_hand_in_keeps_exit_8_and_the_quiet_instruction() {
        let task_id = Uuid::nil();
        let hash = "0x".to_string() + &"ab".repeat(32);
        let source = CmdError::partial(
            CmdError::Server("submit-work broadcast was not confirmed".into()),
            crate::partial::Recovery {
                operation: "submit_work".into(),
                state: "broadcast_unconfirmed",
                signed_tx_hash: hash.clone(),
                draft_id: None,
                text: "generic".into(),
                summary: "generic".into(),
            },
        );

        let err = clock_unconfirmed(&task_id, source);

        assert_eq!(err.exit_code().as_u8(), 8);
        assert_eq!(err.code(), "handed_in_clock_not_started");
        let recovery = err.recovery().expect("recovery facts survive the wrapper");
        assert_eq!(recovery.signed_tx_hash, hash);
        assert_eq!(recovery.operation, "submit_work");
        let message = err.to_string();
        assert!(message.contains("Do not submit again"), "{message}");
        assert!(
            message.contains(&format!("taskfast escrow submit-work {task_id}")),
            "{message}"
        );
    }
}
