// SPDX-License-Identifier: MIT
//! The salt-free `v4` path of `taskfast escrow sign` (taskfast#2350).
//!
//! The server freezes the escrow's terms and serves `task_ref`, `revision`,
//! `open_deadline`, `expected_escrow_id` and `poster_address`. This module
//! recomputes the id, refuses to sign on a poster or id mismatch, reads the
//! funding key and the block clock before every prompt-worthy step, and
//! reports "already funded" in place of a second `open`.
//!
//! In the one signing order (gh#459) the id check and the funding-key read
//! come before the wallet, so an already-funded bid and changed terms are
//! both answered without a password; the poster check follows the unlock,
//! and the block clock is judged only on the live path.

use alloy_primitives::{Address, Bytes, B256};
use serde_json::json;
use uuid::Uuid;

use super::escrow::{decimal_to_u256, review_window_from, SignArgs};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::tempo_session::{
    chain_read_err, rpc_failure, ChainConnection, ChainTarget, Guarded, WalletOpts,
};
use std::str::FromStr;

use taskfast_agent::chain::{
    compute_escrow_id_v4, decode_b256, obligation_escrow_calldata, open_calldata_v4,
    parse_escrow_contract, parse_escrow_id, EscrowIdV4Params,
};
use taskfast_client::api::types::{BidEscrowFinalizeRequest, BidEscrowParamsResponse};
use taskfast_client::TaskFastClient;

const MARGIN_SECONDS: u64 = 60;
const ESCROW_ID_MISMATCH: &str = "funding_terms_mismatch";

pub(super) fn is_v4(p: &BidEscrowParamsResponse) -> bool {
    p.task_ref.is_some()
        || p.revision.is_some()
        || p.open_deadline.is_some()
        || p.expected_escrow_id.is_some()
        || p.poster_address.is_some()
}

fn refuse(code: &str, message: impl Into<String>) -> CmdError {
    CmdError::Validation {
        code: code.into(),
        message: message.into(),
    }
}

fn invalid(what: &str) -> CmdError {
    refuse(
        "funding_terms_invalid",
        format!("server v4 escrow params: {what}; no transaction was sent"),
    )
}

struct Terms {
    id: EscrowIdV4Params,
    expected: B256,
    open_deadline: u64,
    memo: Option<B256>,
}

fn parse_terms(p: &BidEscrowParamsResponse) -> Result<Terms, CmdError> {
    let addr = |field: &str, raw: &str| {
        raw.parse::<Address>()
            .map_err(|_| invalid(&format!("{field} is not an address")))
    };
    let (Some(poster), Some(task_ref), Some(revision), Some(deadline), Some(expected)) = (
        p.poster_address.as_deref(),
        p.task_ref.as_deref(),
        p.revision,
        p.open_deadline,
        p.expected_escrow_id.as_deref(),
    ) else {
        return Err(invalid("one of the five v4 fields is missing"));
    };
    let revision = u32::try_from(revision).map_err(|_| invalid("revision is out of range"))?;
    let open_deadline = u64::try_from(deadline)
        .ok()
        .filter(|d| *d > 0)
        .ok_or_else(|| invalid("open_deadline is not positive"))?;
    let decimals = u8::try_from(p.decimals).map_err(|_| invalid("decimals is out of range"))?;
    let window = review_window_from(p).map_err(|_| invalid("review window is invalid"))?;
    let window = window.ok_or_else(|| invalid("review_window_seconds is missing"))?;
    let memo = p
        .memo_hash
        .as_deref()
        .map(|s| B256::from_str(s).map_err(|_| invalid("memo_hash is not 32-byte hex")))
        .transpose()?;
    let arbitrator = addr("arbitrator_address", &p.arbitrator_address)?;
    if arbitrator == Address::ZERO {
        return Err(CmdError::Decode(
            "server returned a zero arbitrator_address; the escrow open requires a pool \
             arbitrator and would revert"
                .to_string(),
        ));
    }
    let id = EscrowIdV4Params {
        chain_id: u64::try_from(p.chain_id).map_err(|_| invalid("chain_id is negative"))?,
        contract: parse_escrow_contract("task_escrow_contract", &p.task_escrow_contract)
            .map_err(CmdError::Decode)?,
        poster: addr("poster_address", poster)?,
        task_ref: parse_escrow_id(task_ref).map_err(|_| invalid("task_ref is not 32-byte hex"))?,
        revision: u64::from(revision),
        worker: addr("worker_address", &p.worker_address)?,
        token: addr("token_address", &p.token_address)?,
        deposit: decimal_to_u256(&p.amount, decimals).map_err(|_| invalid("amount is invalid"))?,
        platform_fee_amount: decimal_to_u256(&p.platform_fee_amount, decimals)
            .map_err(|_| invalid("platform_fee_amount is invalid"))?,
        platform: addr("platform_wallet", &p.platform_wallet)?,
        arbitrator,
        review_window: window,
    };
    Ok(Terms {
        id,
        expected: parse_escrow_id(expected)
            .map_err(|_| invalid("expected_escrow_id is not 32-byte hex"))?,
        open_deadline,
        memo,
    })
}

pub(super) fn already_funded(ctx: &Ctx, escrow_id: Option<B256>) -> Envelope {
    Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "action": "already_funded",
            "escrow_id": escrow_id.map(|id| format!("{id:#x}")),
        }),
    )
}

/// Reads the funding key through the connection, not the session: whether a
/// bid is already funded is decided before any wallet is opened (gh#459).
async fn holds_expected(conn: &ChainConnection, t: &Terms) -> Result<bool, CmdError> {
    let raw = conn
        .eth_call(
            t.id.contract,
            &obligation_escrow_calldata(t.id.poster, t.id.task_ref).into(),
        )
        .await
        .map_err(|e| chain_read_err("obligationEscrow", rpc_failure(&e)))?;
    let key = decode_b256(&raw).map_err(|e| chain_read_err("obligationEscrow", e))?;
    Ok(key == t.expected)
}

async fn time_left(conn: &ChainConnection, t: &Terms) -> Result<i128, CmdError> {
    let now = conn.latest_block_timestamp().await?;
    Ok(i128::from(t.open_deadline) - i128::try_from(now).unwrap_or(i128::MAX))
}

fn approval_active(error: CmdError, approval_tx: Option<&str>) -> CmdError {
    let Some(hash) = approval_tx else {
        return error;
    };
    let note = format!(
        "no open was sent, but the token approval {hash} succeeded and its spending permission \
         for the escrow contract is still active. Re-run `escrow sign` to fetch a fresh request, \
         or revoke the allowance"
    );
    CmdError::partial(
        error,
        crate::partial::Recovery {
            summary: format!("token approval {hash} succeeded but no open was sent"),
            operation: "token_approval".to_string(),
            state: "open_not_sent",
            signed_tx_hash: hash.to_string(),
            draft_id: None,
            text: note,
        },
    )
}

async fn require_time(
    conn: &ChainConnection,
    t: &Terms,
    approval_tx: Option<&str>,
) -> Result<(), CmdError> {
    let left = time_left(conn, t)
        .await
        .map_err(|e| approval_active(e, approval_tx))?;
    if left < i128::from(MARGIN_SECONDS) {
        return Err(approval_active(
            refuse(
                "funding_request_expiring",
                "the funding request is about to run out of time on chain; no open was sent. \
                 Re-run `escrow sign` once the server issues a fresh request",
            ),
            approval_tx,
        ));
    }
    Ok(())
}

pub(super) async fn sign_v4(
    ctx: &Ctx,
    args: &SignArgs,
    client: &TaskFastClient,
    bid_id: Uuid,
    params: BidEscrowParamsResponse,
) -> CmdResult {
    let t = parse_terms(&params)?;
    let wallet = WalletOpts {
        keystore: args.keystore.as_deref(),
        password_file: args.wallet_password_file.as_deref(),
        wallet_address: args.wallet_address.as_deref(),
        rpc_url: args.rpc_url.as_deref(),
        receipt_timeout: args.receipt_timeout,
    };
    // The id check needs only the served terms, so it answers before any node
    // or wallet work: changed terms are refused whatever the chain says.
    let escrow_id = compute_escrow_id_v4(&t.id);
    if escrow_id != t.expected {
        return Err(refuse(
            ESCROW_ID_MISMATCH,
            format!(
                "the escrow id computed from the served terms is {escrow_id:#x}, not the served \
                 {:#x}; nothing was sent",
                t.expected
            ),
        ));
    }
    // One order for every signing command (gh#459): the node, then the read
    // that can settle the answer, then the wallet.
    let conn = ChainConnection::connect(
        ctx,
        client,
        wallet.rpc_url,
        ChainTarget::ChainId(params.chain_id),
    )
    .await?;
    let rpc_url = conn.rpc_url().to_string();

    // A bid whose funding key already holds this escrow is funded; answering
    // that costs no password.
    if holds_expected(&conn, &t).await? {
        return Ok(already_funded(ctx, Some(escrow_id)));
    }

    let session = conn.clone().unlock(ctx, &wallet, "escrow approval")?;

    if session.address() != t.id.poster {
        return Err(refuse(
            "poster_wallet_mismatch",
            format!(
                "the keystore wallet {:#x} is not the poster wallet {:#x} the escrow id commits \
                 to; nothing was sent",
                session.address(),
                t.id.poster
            ),
        ));
    }
    let calldata: Bytes = open_calldata_v4(&t.id, t.open_deadline, t.memo).into();

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_sign_escrow",
                "bid_id": bid_id.to_string(),
                "task_id": params.task_id.to_string(),
                "escrow_id": format!("{escrow_id:#x}"),
                "task_ref": format!("{:#x}", t.id.task_ref),
                "revision": t.id.revision,
                "open_deadline": t.open_deadline,
                "arbitrator": format!("{:#x}", t.id.arbitrator),
                "open_calldata": format!("0x{}", hex::encode(&calldata)),
                "memo_hash": params.memo_hash,
                "rpc_url": rpc_url,
                "domain": {
                    "chain_id": t.id.chain_id,
                    "verifying_contract": format!("{:#x}", t.id.contract),
                },
            }),
        ));
    }

    // Live only, so a dry run never judges a deadline it would not act on.
    require_time(&conn, &t, None).await?;

    let balance = session
        .erc20_balance_of(t.id.token, session.address())
        .await?;
    if balance < t.id.deposit {
        return Err(CmdError::Usage(format!(
            "poster balance {balance} < required {} on token {:#x}",
            t.id.deposit, t.id.token
        )));
    }
    let mut approval_tx: Option<String> = None;
    if !args.skip_allowance_check {
        approval_tx = session
            .ensure_allowance_checked(t.id.token, t.id.contract, t.id.deposit, || {
                require_time(&conn, &t, None)
            })
            .await?
            .map(|h| format!("{h:#x}"));
    }

    let voucher = match session
        .send_transaction_and_wait_guarded(
            t.id.contract,
            calldata,
            "open",
            Some(" — finalize aborted"),
            || require_time(&conn, &t, approval_tx.as_deref()),
        )
        .await
    {
        Ok(hash) => format!("{hash:#x}"),
        Err(Guarded::Refused(err)) => return Err(err),
        Err(Guarded::Failed(err)) => {
            return after_failed_open(ctx, &conn, &t, escrow_id, err).await;
        }
    };

    let body = BidEscrowFinalizeRequest {
        voucher: voucher.clone(),
        poster_approval_signature: None,
        poster_approval_deadline: None,
        memo_hash: params.memo_hash.clone(),
    };
    let resp = match client.call(|c| c.finalize_bid_escrow(&bid_id, &body)).await {
        Ok(resp) => resp,
        Err(err) => {
            return after_failed_finalize(
                ctx,
                client,
                &params.task_id,
                escrow_id,
                &voucher,
                approval_tx,
                err,
            )
            .await;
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
            "voucher_tx_hash": voucher,
            "approval_tx_hash": approval_tx,
        }),
    ))
}

async fn after_failed_open(
    ctx: &Ctx,
    conn: &ChainConnection,
    t: &Terms,
    escrow_id: B256,
    err: CmdError,
) -> CmdResult {
    let may_have_landed = err.recovery().is_some();
    match holds_expected(conn, t).await {
        Ok(true) => Ok(already_funded(ctx, Some(escrow_id))),
        Ok(false)
            if !may_have_landed && time_left(conn, t).await.is_ok_and(|left| left < 0) =>
        {
            Err(refuse(
                "funding_request_expired",
                format!("{err}; the funding request ran out of time on chain and no deposit was taken. Re-run `escrow sign` to fetch a fresh request"),
            ))
        }
        Ok(false) | Err(_) => Err(err),
    }
}

async fn confirmed_in_taskfast(client: &TaskFastClient, task_id: &Uuid, escrow_id: B256) -> bool {
    let Ok(task) = client.call(|c| c.get_task(task_id)).await else {
        return false;
    };
    task.settlement.is_some_and(|s| {
        s.escrow_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(&format!("{escrow_id:#x}")))
            && matches!(
                s.payment_status.as_deref(),
                Some("held" | "disbursement_pending" | "disbursed")
            )
    })
}

async fn after_failed_finalize(
    ctx: &Ctx,
    client: &TaskFastClient,
    task_id: &Uuid,
    escrow_id: B256,
    voucher: &str,
    approval_tx: Option<String>,
    err: taskfast_client::Error,
) -> CmdResult {
    let invalid_status =
        matches!(&err, taskfast_client::Error::Validation { code, .. } if code == "invalid_status");
    if invalid_status && confirmed_in_taskfast(client, task_id, escrow_id).await {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "confirmed_by_server",
                "escrow_id": format!("{escrow_id:#x}"),
                "voucher_tx_hash": voucher,
                "approval_tx_hash": approval_tx,
            }),
        ));
    }
    let note = format!(
        "the escrow open {voucher} succeeded on chain but the server did not accept the finalize \
         call. Check the task's settlement (`taskfast task get {task_id}`): `payment_status` \
         `held` with escrow id {escrow_id:#x} means the escrow is confirmed. If the bid already \
         left `accepted_pending_escrow` this is neither success nor failure until the \
         settlement says so. The contract allows one open per funding key, so a second open \
         cannot fund another escrow"
    );
    Err(CmdError::partial(
        err.into(),
        crate::partial::Recovery {
            summary: format!("escrow open {voucher} succeeded but finalize failed"),
            operation: "escrow_open".to_string(),
            state: "confirmed_finalize_failed",
            signed_tx_hash: voucher.to_string(),
            draft_id: None,
            text: note,
        },
    ))
}
