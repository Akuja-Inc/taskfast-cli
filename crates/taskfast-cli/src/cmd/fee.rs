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
//! If the broadcast succeeds but the server submission fails, the transaction hash
//! is persisted in `.taskfast/` via `StateStore`. Re-running the command reuses
//! the broadcast transaction hash rather than paying twice.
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
        let client = ctx.client()?;
        let body = RetrySubmissionFeeRequest {
            submission_fee_voucher: voucher.parse().map_err(|e| {
                CmdError::Usage(format!(
                    "--submission-fee-voucher is not 0x-prefixed hex (the server would answer \
                     400 invalid_submission_fee_voucher): {e}"
                ))
            })?,
        };
        let resp = client
            .call(|c| c.retry_submission_fee(&task_id, &body))
            .await
            .map_err(CmdError::from)?;
        let _ = state_store.clear_pending_fee_retry(&task_id);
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

    // Pass-through form was not provided. Check whether a previous broadcast
    // was recorded in local state, avoiding double-payment if server submit failed.
    let client = ctx.client()?;
    let _journal_lock = state_store
        .lock_fee_journal()
        .map_err(|e| CmdError::Validation {
            code: "fee_journal_unavailable".into(),
            message: format!("could not take the fee-retry lock, so nothing was signed: {e}"),
        })?;
    let pending_voucher = state_store
        .read_fee_journal()
        .map_err(|e| {
            let (code, what) = match e {
                crate::state_store::FeeJournalError::Unreadable(_) => {
                    ("fee_journal_unreadable", "unreadable")
                }
                crate::state_store::FeeJournalError::Malformed => {
                    ("fee_journal_malformed", "malformed")
                }
            };
            CmdError::Validation {
                code: code.into(),
                message: format!(
                    "the fee-retry journal `fee_retries.json` in the state directory is {what}, so \
                     nothing was signed: a lost earlier transfer could be recorded there. Repair or \
                     remove the file once you have checked for an earlier fee transfer for task \
                     {task_id}, then rerun"
                ),
            }
        })?
        .get(&task_id.to_string())
        .cloned();

    let mut journal_saved = true;
    let voucher_to_submit = if let Some(saved) = pending_voucher {
        if let Some(unconfirmed) = saved.strip_prefix(UNCONFIRMED_PREFIX) {
            return Err(CmdError::Validation {
                code: "unconfirmed_fee_transfer".into(),
                message: format!(
                    "an earlier fee transfer {unconfirmed} for task {task_id} was never confirmed, \
                     so it was not submitted. Check that transaction on chain. If it succeeded, run \
                     `taskfast fee retry {task_id} --submission-fee-voucher {unconfirmed}`. If it is \
                     known not to have landed, remove task {task_id}'s entry from \
                     `fee_retries.json` in the state directory (`.taskfast/`) and rerun"
                ),
            });
        }
        if ctx.dry_run {
            return Ok(Envelope::success(
                ctx.environment,
                ctx.dry_run,
                json!({
                    "action": "would_submit_saved_voucher",
                    "task_id": task_id.to_string(),
                    "submission_fee_voucher": saved,
                }),
            ));
        }
        eprintln!(
            "taskfast: found pending broadcast transaction {saved} for task {task_id}; \
             reusing to avoid double-payment"
        );
        saved
    } else {
        // Read payment data from server. Server's GET /retry-fee guards status
        // and returns 409 retry_not_needed / invalid_status when not retryable.
        let payment = client
            .call(|c| c.get_submission_fee_retry_payment(&task_id))
            .await
            .map_err(CmdError::from)?;

        if ctx.dry_run {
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
        }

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

        // Endpoint guards + node chain id + wallet unlock, behind the seam.
        // No server-issued chain id here, so the node's own chain id is what
        // the fee guards key on.
        let wallet = WalletOpts {
            keystore: args.keystore.as_deref(),
            password_file: args.wallet_password_file.as_deref(),
            wallet_address: args.wallet_address.as_deref(),
            rpc_url: args.rpc_url.as_deref(),
            receipt_timeout: None,
        };
        let session = ChainConnection::resolve(ctx, &client, wallet.rpc_url, ChainTarget::Node)
            .await?
            .into_session(ctx, &wallet, "submission fee")
            .await?;
        let tx_hash = session
            .send_fee_transfer(
                ctx,
                token_address_str,
                alloy_primitives::Bytes::from(calldata),
            )
            .await
            .map_err(|e| remember_unconfirmed(&state_store, &task_id, e))?;
        let tx_hash_hex = format!("{tx_hash:#x}");

        journal_saved = state_store
            .record_pending_fee_retry(&task_id, &tx_hash_hex)
            .is_ok();
        if !journal_saved {
            eprintln!(
                "taskfast: warning: failed to persist the fee transfer {tx_hash_hex} to the state store"
            );
        }

        tx_hash_hex
    };

    let body = RetrySubmissionFeeRequest {
        submission_fee_voucher: voucher_to_submit
            .parse()
            .map_err(|e| CmdError::Server(format!("tx hash rejected by schema pattern: {e}")))?,
    };

    let resp = match client
        .call(|c| c.retry_submission_fee(&task_id, &body))
        .await
    {
        Ok(v) => {
            let _ = state_store.clear_pending_fee_retry(&task_id);
            v
        }
        Err(server_err) => {
            if let taskfast_client::Error::Validation { code, .. } = &server_err {
                if code == "retry_not_needed" {
                    let _ = state_store.clear_pending_fee_retry(&task_id);
                }
            }
            let reuse = if journal_saved {
                format!(
                    "The pending transaction has been saved locally; re-running `taskfast fee \
                     retry {task_id}` will reuse it."
                )
            } else {
                "The hash could not be saved, so do not rerun `fee retry` without the voucher: a \
                 bare rerun could pay again."
                    .to_string()
            };
            let retry_cmd = format!(
                "taskfast fee retry {task_id} --submission-fee-voucher {voucher_to_submit}"
            );
            eprintln!(
                "taskfast: fee transfer was broadcast ({voucher_to_submit}) but server retry failed: {server_err}.\n\
                 {reuse}\nAlternatively, run:\n  {retry_cmd}"
            );
            let text = format!("{reuse} Retry only the voucher submission: {retry_cmd}");
            return Err(CmdError::partial(
                CmdError::from(server_err),
                crate::partial::Recovery {
                    operation: "fee_transfer".to_string(),
                    state: "voucher_submit_failed",
                    signed_tx_hash: voucher_to_submit.clone(),
                    draft_id: None,
                    summary: format!(
                        "fee transfer {voucher_to_submit} was sent but submitting its voucher failed"
                    ),
                    text,
                },
            ));
        }
    };

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": resp.task_id,
            "status": resp.status,
            "message": resp.message,
            "submission_fee_voucher": voucher_to_submit,
        }),
    ))
}

const UNCONFIRMED_PREFIX: &str = "unconfirmed:";

fn remember_unconfirmed(
    state_store: &crate::state_store::StateStore,
    task_id: &uuid::Uuid,
    e: CmdError,
) -> CmdError {
    let Some(recovery) = e.recovery() else {
        return e;
    };
    if recovery.state != "broadcast_unconfirmed" {
        return e;
    }
    let record = format!("{UNCONFIRMED_PREFIX}{}", recovery.signed_tx_hash);
    match state_store.record_pending_fee_retry(task_id, &record) {
        Ok(()) => e.with_recovery_note(
            "The hash is saved as unconfirmed: a rerun stops before paying again. Once you have \
             verified the transfer, use --submission-fee-voucher; if it is known not to have \
             landed, remove this task's entry from `fee_retries.json` in the state directory.",
        ),
        Err(_) => e.with_recovery_note(
            "The hash could not be saved, so do not rerun `fee retry`: a rerun could pay again. \
             Keep this hash and, once the transfer is verified, use --submission-fee-voucher.",
        ),
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    #[test]
    fn an_ephemeral_store_is_reported_as_not_saved() {
        let hash = format!("0x{}", "ab".repeat(32));
        let lost = CmdError::partial(
            CmdError::Server("lost".into()),
            crate::partial::Recovery {
                operation: "fee_transfer".into(),
                state: "broadcast_unconfirmed",
                signed_tx_hash: hash,
                draft_id: None,
                text: "Check it.".into(),
                summary: "lost".into(),
            },
        );

        let err = remember_unconfirmed(
            &crate::state_store::StateStore::ephemeral(),
            &uuid::Uuid::nil(),
            lost,
        );

        let message = err.to_string();
        assert!(message.contains("could not be saved"), "{message}");
        assert!(message.contains("do not rerun"), "{message}");
        assert!(!message.contains("stops before paying again"), "{message}");
    }
}
