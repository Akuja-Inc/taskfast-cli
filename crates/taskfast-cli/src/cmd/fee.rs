// SPDX-License-Identifier: MIT
//! `taskfast fee retry` — re-attempt a failed submission-fee charge.
//!
//! Wraps `GET /tasks/{id}/retry-fee` and `POST /tasks/{id}/retry-fee`.
//! Since 2026-11-01 the server requires the poster's freshly signed fee transfer
//! (a 0x-hex signed ERC-20 transfer, or the hash of one the poster already broadcast)
//! in the request body; the original voucher cannot be reused.
//!
//! When `--submission-fee-voucher` is omitted, the CLI fetches the payment parameters
//! (`GET /tasks/{id}/retry-fee`), validates the network allowlists, verifies that
//! the calldata matches the payment parameters, signs and broadcasts the payment
//! using the poster's keystore wallet under the per-wallet lock (all through the
//! chain-session seam: endpoint guards, node chain id, wallet unlock), and submits
//! the transaction hash to the server.
//!
//! When `--submission-fee-voucher` is passed, the CLI passes the value through unchanged.
//! 409 `retry_not_needed` / `retry_in_progress` / `fee_executed_unmatched` surface with
//! their stable codes.

use std::path::PathBuf;

use alloy_primitives::Address;
use clap::Parser;
use serde_json::json;
use uuid::Uuid;

use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::fee_ledger::{self, AutoPlan, FeeVoucher, Persist};
use crate::tempo_session::{ChainConnection, ChainTarget, WalletOpts};

use taskfast_client::api::types::RetrySubmissionFeeRequest;

alloy_sol_types::sol! {
    function transfer(address to, uint256 amount);
    function transferWithMemo(address to, uint256 amount, bytes32 memo_hash);
}

/// Verify that the calldata in `payload_to_sign` encodes an ERC-20 `transfer`
/// or TIP-20 `transferWithMemo` call with recipient, amount, and memo matching
/// the server's payment parameters.
pub fn validate_fee_calldata(
    calldata: &[u8],
    expected_recipient: &str,
    expected_amount: &str,
    expected_memo_hash: Option<&str>,
) -> Result<(), CmdError> {
    use alloy_sol_types::SolCall;

    let expected_to: Address = expected_recipient.parse().map_err(|e| {
        CmdError::Server(format!(
            "server returned invalid recipient `{expected_recipient}`: {e}"
        ))
    })?;
    let expected_amt: alloy_primitives::U256 = expected_amount.parse().map_err(|e| {
        CmdError::Server(format!(
            "server returned invalid amount `{expected_amount}`: {e}"
        ))
    })?;

    if let Ok(call) = transferWithMemoCall::abi_decode(calldata) {
        if call.to != expected_to {
            return Err(CmdError::Validation {
                code: "calldata_mismatch".into(),
                message: format!(
                    "calldata recipient ({:#x}) does not match server recipient ({:#x})",
                    call.to, expected_to
                ),
            });
        }
        if call.amount != expected_amt {
            return Err(CmdError::Validation {
                code: "calldata_mismatch".into(),
                message: format!(
                    "calldata amount ({}) does not match server amount ({})",
                    call.amount, expected_amt
                ),
            });
        }
        if let Some(expected_memo) = expected_memo_hash {
            let expected_memo_b256: alloy_primitives::B256 =
                expected_memo.parse().map_err(|e| {
                    CmdError::Server(format!(
                        "server returned invalid memo_hash `{expected_memo}`: {e}"
                    ))
                })?;
            if call.memo_hash != expected_memo_b256 {
                return Err(CmdError::Validation {
                    code: "calldata_mismatch".into(),
                    message: format!(
                        "calldata memo_hash ({:#x}) does not match server memo_hash ({:#x})",
                        call.memo_hash, expected_memo_b256
                    ),
                });
            }
        }
        return Ok(());
    }

    if let Ok(call) = transferCall::abi_decode(calldata) {
        if call.to != expected_to {
            return Err(CmdError::Validation {
                code: "calldata_mismatch".into(),
                message: format!(
                    "calldata recipient ({:#x}) does not match server recipient ({:#x})",
                    call.to, expected_to
                ),
            });
        }
        if call.amount != expected_amt {
            return Err(CmdError::Validation {
                code: "calldata_mismatch".into(),
                message: format!(
                    "calldata amount ({}) does not match server amount ({})",
                    call.amount, expected_amt
                ),
            });
        }
        return Ok(());
    }

    Err(CmdError::Validation {
        code: "invalid_calldata".into(),
        message: "payload_to_sign is not a valid ERC-20 transfer or TIP-20 transferWithMemo call"
            .into(),
    })
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Poster: re-attempt the submission-fee charge with a freshly signed fee transfer.
    Retry(RetryArgs),
}

#[derive(Debug, Parser)]
pub struct RetryArgs {
    /// Task UUID (parked at `blocked_on_submission_fee_debt`).
    pub task_id: String,

    /// The poster's freshly signed submission-fee transfer (0x-hex), or the
    /// hash of one already broadcast. The original voucher cannot be reused.
    /// When omitted, the CLI builds, signs and sends the replacement fee
    /// payment with the poster's wallet.
    #[arg(long)]
    pub submission_fee_voucher: Option<String>,

    #[arg(
        long,
        value_name = "HASH",
        conflicts_with = "submission_fee_voucher",
        help = "Forget the saved fee voucher for this task and send nothing. Pass the hash you checked is not on chain; it is refused if the saved hash differs"
    )]
    pub discard_saved_voucher: Option<String>,

    /// Poster wallet address (0x-prefixed). Matches `TEMPO_WALLET_ADDRESS`.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Keystore reference. Accepts a bare path or `file:/path`.
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to a file holding the keystore password.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Tempo RPC endpoint override.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::Retry(a) => retry(ctx, a).await,
    }
}

async fn retry(ctx: &Ctx, args: RetryArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.task_id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let state_store = ctx.state_store();

    if let Some(checked) = &args.discard_saved_voucher {
        let checked: FeeVoucher = checked.parse().map_err(|e| {
            CmdError::Usage(format!(
                "--discard-saved-voucher takes the 0x-hex hash you checked: {e}"
            ))
        })?;
        let removed = fee_ledger::discard(&state_store, task_id, &checked, ctx.dry_run)?;
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": if ctx.dry_run {
                    "would_discard_saved_voucher"
                } else {
                    "discarded_saved_voucher"
                },
                "task_id": task_id.to_string(),
                "submission_fee_voucher": removed,
            }),
        ));
    }

    if let Some(voucher) = args.submission_fee_voucher {
        if voucher.trim().is_empty() {
            return Err(CmdError::Usage(
                "--submission-fee-voucher is empty; the server requires the poster's freshly signed \
                 fee transfer (or the hash of one the poster broadcast). The original voucher \
                 cannot be reused."
                    .into(),
            ));
        }
        if ctx.dry_run {
            return Ok(Envelope::success(
                ctx.environment,
                ctx.dry_run,
                json!({
                    "action": "would_retry_fee",
                    "task_id": task_id.to_string(),
                    "submission_fee_voucher": voucher,
                }),
            ));
        }
        let _run_lock = fee_ledger::hold_for_explicit(&state_store)?;
        let client = ctx.client()?;
        let body = RetrySubmissionFeeRequest {
            submission_fee_voucher: voucher.parse().map_err(|e| {
                CmdError::Usage(format!(
                    "--submission-fee-voucher is not 0x-prefixed hex (the server would answer \
                     400 invalid_submission_fee_voucher): {e}"
                ))
            })?,
        };
        let result = client
            .call(|c| c.retry_submission_fee(&task_id, &body))
            .await
            .map_err(CmdError::from);
        if let Ok(submitted) = voucher.parse::<FeeVoucher>() {
            fee_ledger::finish_explicit(&state_store, task_id, &submitted, &result);
        }
        let resp = result?;
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "task_id": resp.task_id,
                "status": resp.status,
                "message": resp.message,
            }),
        ));
    }

    let plan = fee_ledger::begin_auto(&state_store, task_id, ctx.dry_run)?;

    let (client, lease, voucher, persist) = match plan {
        AutoPlan::DryRunSaved(saved) => {
            return Ok(Envelope::success(
                ctx.environment,
                ctx.dry_run,
                json!({
                    "action": "would_retry_fee",
                    "task_id": task_id.to_string(),
                    "submission_fee_voucher": saved.to_string(),
                }),
            ));
        }
        AutoPlan::ReuseSaved { lease, voucher } => {
            let client = ctx.client()?;
            fee_ledger::verify_saved(ctx, &client, args.rpc_url.as_deref(), task_id, &voucher)
                .await?;
            eprintln!(
                "taskfast: found pending broadcast transaction {voucher} for task {task_id}; \
                 reusing to avoid double-payment"
            );
            (client, lease, voucher, Persist::Saved)
        }
        AutoPlan::Fresh(lease) => {
            let client = ctx.client()?;
            let payment = client
                .call(|c| c.get_submission_fee_retry_payment(&task_id))
                .await
                .map_err(CmdError::from)?;

            let token_address_str = payment
                .token_address
                .as_deref()
                .ok_or_else(|| CmdError::Server("server returned no token_address".into()))?;

            let payload_str = payment
                .payload_to_sign
                .as_deref()
                .ok_or_else(|| CmdError::Server("server returned no payload_to_sign".into()))?;
            let calldata = super::wallet_args::decode_0x_bytes(payload_str).map_err(|e| {
                CmdError::Server(format!("server returned invalid payload_to_sign: {e}"))
            })?;

            let recipient_str = payment
                .recipient
                .as_deref()
                .ok_or_else(|| CmdError::Server("server returned no recipient".into()))?;
            let amount_str = payment
                .amount
                .as_deref()
                .ok_or_else(|| CmdError::Server("server returned no amount".into()))?;

            validate_fee_calldata(
                &calldata,
                recipient_str,
                amount_str,
                payment.memo_hash.as_ref().map(|s| s.as_str()),
            )?;

            let wallet = WalletOpts {
                keystore: args.keystore.as_deref(),
                password_file: args.wallet_password_file.as_deref(),
                wallet_address: args.wallet_address.as_deref(),
                rpc_url: args.rpc_url.as_deref(),
                receipt_timeout: None,
            };
            // One order for every signing command (gh#459): the payment read and
            // the calldata check above, then the node, then the wallet. A dry run
            // rehearses all of it and stops before the broadcast.
            let session = ChainConnection::connect(ctx, &client, wallet.rpc_url, ChainTarget::Node)
                .await?
                .unlock(ctx, &wallet, "submission fee")?;

            let Some(mut lease) = lease else {
                return Ok(Envelope::success(
                    ctx.environment,
                    ctx.dry_run,
                    json!({
                        "action": "would_retry_fee",
                        "task_id": task_id.to_string(),
                        "token_address": payment.token_address,
                        "recipient": payment.recipient,
                        "amount": payment.amount,
                        "memo_text": payment.memo_text,
                        "memo_hash": payment.memo_hash,
                    }),
                ));
            };

            let mut record_signed = |hash| lease.record_signed(&FeeVoucher::from(hash));
            let tx_hash = match session
                .send_fee_transfer_recorded(
                    ctx,
                    token_address_str,
                    alloy_primitives::Bytes::from(calldata),
                    &mut record_signed,
                )
                .await
            {
                Ok(hash) => hash,
                Err(error) => return Err(lease.record_unconfirmed(error)),
            };
            let voucher = FeeVoucher::from(tx_hash);
            let persist = lease.confirmed(&voucher);
            (client, lease, voucher, persist)
        }
    };

    let body = RetrySubmissionFeeRequest {
        submission_fee_voucher: voucher
            .to_string()
            .parse()
            .map_err(|e| CmdError::Server(format!("tx hash rejected by schema pattern: {e}")))?,
    };

    let post = client
        .call(|c| c.retry_submission_fee(&task_id, &body))
        .await
        .map_err(CmdError::from);
    let resp = lease.finish(&voucher, &persist, post)?;

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": resp.task_id,
            "status": resp.status,
            "message": resp.message,
            "submission_fee_voucher": voucher.to_string(),
        }),
    ))
}
