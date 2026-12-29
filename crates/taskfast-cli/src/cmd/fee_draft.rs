// SPDX-License-Identifier: MIT
//! Submitting a task draft with its fee transfer: signed and unsent, or the
//! hash of one already sent.
//!
//! `post` and `taskfast fee submit-draft` share one submit. Only the
//! submit of the same draft with the same voucher repeats (the server keys it
//! on the draft); nothing here prepares, signs or pays.
//!
//! [`FeeCommand`] wraps the exhaustive public [`fee::Command`] so adding
//! `submit-draft` is not a semver break.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use alloy_primitives::{keccak256, Bytes, B256};
use clap::{Parser, Subcommand, ValueEnum as _};
use serde_json::json;
use taskfast_client::api::types::{
    BidOrderInputInner, TaskDraftSubmitRequest, TaskDraftSubmitRequestSignature,
};
use taskfast_client::retry::{Retry, Step};
use taskfast_client::{Error as ClientError, TaskFastClient};
use tokio::time::Instant;
use uuid::Uuid;

use super::{fee, CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::fee_ledger;
use crate::redaction::scrub;
use crate::wallet_lock;
use crate::Environment;

const SUBMIT_RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    cap: Duration::from_secs(8),
    max_retries: None,
    max_hint: Duration::from_secs(45),
};

/// No repeat starts later than this after the command started, so a `post`
/// reports well before the 120 s an agent kit gives it.
const SUBMIT_BUDGET: Duration = Duration::from_secs(45);

/// `taskfast fee` verbs: `submit-draft` plus every verb of the unchanged
/// [`fee::Command`].
#[derive(Debug, Subcommand)]
pub enum FeeCommand {
    /// Poster: finish a draft that `post` could not finish. Signs nothing and pays no second fee.
    SubmitDraft(SubmitDraftArgs),
    #[command(flatten)]
    Other(fee::Command),
}

/// Arguments of `fee submit-draft`.
#[derive(Debug, Parser)]
pub struct SubmitDraftArgs {
    /// Draft ID (UUID) that the fee transfer is for.
    #[arg(value_parser = parse_draft_id)]
    pub draft_id: Uuid,

    #[doc = "Fee hash (0x + 64 hex). Sends only the hash unless --saved-transfer is set."]
    #[arg(long, value_name = "HASH", value_parser = parse_tx_hash)]
    pub tx_hash: B256,
}

fn parse_draft_id(s: &str) -> Result<Uuid, String> {
    s.parse().map_err(|_| {
        "nothing was sent. Give the draft UUID from `error.partial.draft_id`; do not run \
         `taskfast post` again, the fee may already be paid"
            .to_string()
    })
}

fn parse_tx_hash(s: &str) -> Result<B256, String> {
    s.parse().map_err(|_| {
        "nothing was sent. Give the 0x + 64 hex fee hash (`error.partial.signed_tx_hash`); \
         do not run `taskfast post` again, the fee may already be paid"
            .to_string()
    })
}

/// What the submit hands TaskFast for the fee.
pub(super) enum Voucher {
    /// The hash of a transfer that is already sent.
    Sent(B256),
    /// A signed transfer that TaskFast sends if it accepts the task.
    Signed {
        raw: Bytes,
        hash: B256,
        /// `raw` is in the fee journal under the draft id.
        saved: bool,
        keystore: Option<PathBuf>,
        /// An earlier process may have submitted these bytes.
        earlier_attempt: bool,
    },
}

/// Run a `fee` verb.
pub async fn run(ctx: &Ctx, cmd: FeeCommand) -> CmdResult {
    run_as(ctx, cmd, false).await
}

/// [`run`] for the command `post` prints for a saved transfer:
/// `submit-draft` sends the saved bytes or nothing, never the hash alone.
pub async fn run_saved(ctx: &Ctx, cmd: FeeCommand) -> CmdResult {
    run_as(ctx, cmd, true).await
}

async fn run_as(ctx: &Ctx, cmd: FeeCommand, saved_only: bool) -> CmdResult {
    match cmd {
        FeeCommand::SubmitDraft(args) => {
            if ctx.dry_run {
                return Ok(Envelope::success(
                    ctx.environment,
                    ctx.dry_run,
                    json!({
                        "action": "would_submit_draft",
                        "draft_id": args.draft_id,
                        "submission_fee_tx_hash": format!("{:#x}", args.tx_hash),
                    }),
                ));
            }
            let voucher = if saved_only {
                saved_voucher(ctx, &args).await?
            } else {
                Voucher::Sent(args.tx_hash)
            };
            let started = Instant::now();
            submit_draft(ctx, &ctx.client()?, args.draft_id, voucher, started, None).await
        }
        FeeCommand::Other(c) => fee::run(ctx, c).await,
    }
}

async fn saved_voucher(ctx: &Ctx, args: &SubmitDraftArgs) -> Result<Voucher, CmdError> {
    let SubmitDraftArgs { draft_id, tx_hash } = *args;
    let store = ctx.state_store();
    let advice = |reason: &str| saved_transfer_unusable(ctx, draft_id, tx_hash, reason);
    let read = || {
        fee_ledger::saved_draft(&store, draft_id).map_err(|error| match error {
            CmdError::Usage(reason) => CmdError::Usage(advice(&reason)),
            other => other,
        })
    };
    let Some((raw, Some(keystore))) = read()?.filter(|(raw, _)| keccak256(raw.as_ref()) == tx_hash)
    else {
        return Err(CmdError::Usage(advice(
            "no matching saved transfer and wallet lock path",
        )));
    };
    let lock = wallet_lock::acquire_off_executor(keystore.clone())
        .await
        .map_err(|error| match error {
            CmdError::Keystore(reason) => CmdError::Keystore(advice(&reason)),
            other => other,
        })?;
    if !read()?.is_some_and(|(current, path)| {
        current == raw && path.is_some_and(|path| path.as_os_str() == keystore.as_os_str())
    }) {
        return Err(CmdError::Usage(advice(
            "the saved transfer or wallet lock path changed while waiting",
        )));
    }
    drop(lock);
    Ok(Voucher::Signed {
        raw,
        hash: tx_hash,
        saved: true,
        keystore: Some(keystore),
        earlier_attempt: true,
    })
}

fn saved_transfer_unusable(ctx: &Ctx, draft_id: Uuid, tx_hash: B256, reason: &str) -> String {
    format!(
        "nothing was sent for draft {draft_id} and fee hash {tx_hash:#x}: {reason}. The draft \
         may already be finished. Do not pay again or run `taskfast post` again. {} If you \
         cannot find a matching task, escalate with the draft id and the hash.",
        posted_task_lookup(ctx)
    )
}

/// One shell word, quoted only when it needs it.
fn shell_word(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_./:-".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Ties a printed command to the API base and key of a post without printing
/// either one.
fn context_fingerprint(base: &str, key: &str) -> String {
    let hash = keccak256(format!("{base}\n{key}"));
    alloy_primitives::hex::encode(&hash[..8])
}

/// The global flags that make a printed command use the same environment,
/// config, API base and key. It names no URL and no credential:
/// [`pin_context`] checks the base and key against `--context-check`.
fn context_flags(ctx: &Ctx) -> String {
    context_flags_with_config(ctx, printable_config(ctx).as_deref())
}

fn printable_config(ctx: &Ctx) -> Option<String> {
    std::path::absolute(&ctx.config_path)
        .ok()?
        .to_str()
        .map(shell_word)
}

fn context_flags_with_config(ctx: &Ctx, config: Option<&str>) -> String {
    let env = ctx.environment.to_possible_value();
    let env = env.as_ref().map_or("", |v| v.get_name());
    let mut flags = format!("--env {env}");
    if let Some(config) = config {
        flags.push_str(" --config ");
        flags.push_str(config);
    }
    if let Some(key) = &ctx.api_key {
        flags.push_str(" --context-check ");
        flags.push_str(&context_fingerprint(ctx.base_url(), key));
    }
    if ctx.allow_custom_endpoints {
        flags.push_str(" --allow-custom-endpoints");
    }
    flags
}

/// `--context-check`: pick the API base and key that the printed command was
/// made for. The given ones win when they match; otherwise the environment's
/// own base and the config key are tried, so an unrelated `TASKFAST_API` or
/// `TASKFAST_API_KEY` in the shell is ignored.
///
/// # Errors
/// [`CmdError::Usage`] when no pair matches; nothing has been sent then.
pub fn pin_context(
    want: &str,
    env: Environment,
    api_base: &mut Option<String>,
    api_key: &mut Option<String>,
    config_key: Option<&str>,
) -> Result<(), CmdError> {
    for base in [api_base.clone(), None] {
        let url = base.as_deref().unwrap_or(env.api_base());
        let key = [api_key.as_deref(), config_key]
            .into_iter()
            .flatten()
            .find(|key| context_fingerprint(url, key) == want)
            .map(String::from);
        if key.is_some() {
            *api_key = key;
            *api_base = base;
            return Ok(());
        }
    }
    Err(CmdError::Usage(
        "nothing was sent: the API base or API key here is not the one of the `taskfast post` \
         that printed this command. The submission fee for that draft may already be paid, so \
         do not run `taskfast post` again. Set the API key of that post (TASKFAST_API_KEY, \
         --api-key or the --config file) and, if it used a custom API base, give that base with \
         TASKFAST_API or --api-base. Then run this command again"
            .into(),
    ))
}

/// The command that finishes a paid draft in this context.
pub(super) fn finish_command(ctx: &Ctx, draft_id: &str, tx_hash: &str) -> String {
    format!(
        "taskfast fee submit-draft {draft_id} --tx-hash {tx_hash} {}",
        context_flags(ctx)
    )
}

/// Which API key, and which custom base, the printed commands still need.
pub(super) fn account_guidance(ctx: &Ctx) -> String {
    let base = if ctx.base_url() == ctx.environment.api_base() {
        ""
    } else {
        " Supply the original custom API base again with TASKFAST_API or --api-base."
    };
    let config = if printable_config(ctx).is_none() {
        " Use the original --config path for lookups and draft submission. It cannot be \
         printed exactly. Resolve a relative path from the original working directory."
    } else if crate::state_store::is_stream_alias(&ctx.config_path) {
        " Supply the original config on the same input stream for lookups and draft submission."
    } else {
        ""
    };
    format!("Keep the same API key, using the config, TASKFAST_API_KEY or --api-key.{base}{config}")
}

fn posted_task_lookup(ctx: &Ctx) -> String {
    let flags = context_flags(ctx);
    format!(
        "Run `taskfast task list --kind posted {flags}`. Check each candidate with \
         `taskfast task get <task_id> {flags}` and compare `data.task.submission_fee_tx_hash` \
         with the fee hash. Use `--cursor` to check more pages. {}",
        account_guidance(ctx)
    )
}

fn recovery_context(ctx: &Ctx) -> String {
    format!(
        "A task may already exist, even after a rate limit. {}",
        posted_task_lookup(ctx)
    )
}

/// Submit the draft, repeating a transient failure, and report the task.
pub(super) async fn submit_draft(
    ctx: &Ctx,
    client: &TaskFastClient,
    draft_id: Uuid,
    voucher: Voucher,
    started: Instant,
    requested_bid_order: Option<BidOrderInputInner>,
) -> CmdResult {
    let (hash, raw) = match &voucher {
        Voucher::Sent(hash) => (*hash, None),
        Voucher::Signed { raw, hash, .. } => (*hash, Some(raw.to_string())),
    };
    let tx_hash = format!("{hash:#x}");
    // The field is named `signature` for historical reasons; it is a voucher:
    // the signed transfer, or the hash of a sent one.
    let signature: TaskDraftSubmitRequestSignature = raw
        .as_ref()
        .unwrap_or(&tx_hash)
        .parse()
        .map_err(|_| CmdError::Server("fee voucher rejected by schema pattern".into()))?;
    let body = TaskDraftSubmitRequest { signature };
    let id = draft_id.to_string();

    // A process killed during the submit prints no envelope, so the ids must
    // be out before it.
    let mut finish = finish_command(ctx, &id, &tx_hash);
    if matches!(voucher, Voucher::Signed { saved: true, .. }) {
        finish.push_str(" --saved-transfer");
    }
    let announced = raw.is_some();
    if announced && ctx.quiet {
        eprintln!(
            "taskfast: if this process stops, do not run `taskfast post` again. Draft {id}, \
             fee transfer {tx_hash}: run `{finish}`. {}",
            account_guidance(ctx)
        );
    } else if announced {
        eprintln!(
            "taskfast: submitting draft {id} with the signed fee transfer {tx_hash}, which \
             TaskFast sends if it accepts the task. If this process stops, do not run \
             `taskfast post` again: run `{finish}`. {}",
            recovery_context(ctx)
        );
    }
    let statuses = Mutex::new(Vec::new());
    let submitted = submit_with_retry(
        started,
        || {
            if !announced {
                eprintln!(
                    "taskfast: the fee may be paid but the draft submit failed; trying again. Do not run `taskfast post` again. If this \
                     process stops, run `{finish}`. {}",
                    recovery_context(ctx)
                );
            }
        },
        || async {
            let sent = client
                .submit_task_draft_keeping_wait(&draft_id, &body)
                .await;
            if let Err((_, status, _)) = &sent {
                statuses
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(*status);
            }
            sent
        },
    )
    .await;
    let submitted = match submitted {
        Ok(submitted) => submitted,
        Err((e, _, wait)) => {
            let err = scrub_error(CmdError::from(e));
            let Voucher::Signed {
                raw,
                saved,
                keystore,
                earlier_attempt,
                ..
            } = &voucher
            else {
                return Err(voucher_submit_failed(ctx, &id, &tx_hash, err, wait));
            };
            let statuses = statuses
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner);
            if nothing_was_paid(&statuses, *earlier_attempt, &err) {
                if *saved {
                    fee_ledger::forget_draft(
                        &ctx.state_store(),
                        draft_id,
                        raw,
                        keystore.as_deref(),
                    );
                }
                return Err(refused_unsent(err));
            }
            let rate_limited = !*earlier_attempt
                && statuses.last() == Some(&Some(429))
                && statuses.iter().all(|s| is_refusal(*s));
            return Err(signed_submit_failed(
                ctx,
                &id,
                &tx_hash,
                err,
                wait,
                *saved,
                rate_limited,
            ));
        }
    };
    if let Voucher::Signed {
        raw,
        saved: true,
        keystore,
        ..
    } = &voucher
    {
        fee_ledger::forget_draft(&ctx.state_store(), draft_id, raw, keystore.as_deref());
    }

    let recorded = submitted
        .submission_fee_tx_hash
        .as_deref()
        .and_then(|value| value.parse::<B256>().ok());
    let hash_only = matches!(voucher, Voucher::Sent(_));
    let blocked = submitted.status == "blocked_on_submission_fee_debt";
    let message = match recorded {
        None => Some(format!(
            "TaskFast did not return a fee hash. {}",
            task_fee_lookup(ctx, submitted.id)
        )),
        Some(actual) if actual != hash => {
            let payment = if hash_only {
                " This run paid nothing more."
            } else {
                ""
            };
            let next = if blocked {
                task_fee_lookup(ctx, submitted.id)
            } else {
                format!(
                    "Do not pay again. Check the fee with `taskfast task get {} {}`. {}",
                    submitted.id,
                    context_flags(ctx),
                    account_guidance(ctx)
                )
            };
            Some(format!(
                "TaskFast already has this draft with another fee transfer.{payment} {next}"
            ))
        }
        Some(_)
            if blocked
                && (hash_only
                    || submitted.submission_fee_status.as_deref()
                        != Some("pending_confirmation")) =>
        {
            Some(format!(
                "Task created but blocked on the submission fee. {}",
                task_fee_lookup(ctx, submitted.id)
            ))
        }
        Some(_) if blocked => Some(
            "Task created. Submission fee transaction is pending on-chain \
             confirmation before the task becomes actionable."
                .to_string(),
        ),
        Some(_) => None,
    };
    if let Some(message) = &message {
        eprintln!("taskfast: task {}: {message}", submitted.id);
    }
    let confirmed = requested_bid_order.map(|requested| {
        submitted
            .bid_order
            .as_ref()
            .is_some_and(|order| order.as_str() == requested.to_string())
    });
    let mut data = json!({
        "task_id": submitted.id,
        "draft_id": draft_id,
        "submission_fee_tx_hash": format!("{:#x}", recorded.unwrap_or(hash)),
        "status": submitted.status,
        "submission_fee_status": submitted.submission_fee_status,
    });
    if let Some(confirmed) = confirmed {
        data["bid_order_confirmed"] = json!(confirmed);
        if let Some(order) = submitted.bid_order {
            data["bid_order"] = json!(order);
        }
    }
    scrub_value(&mut data);
    data["message"] = json!(message);
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

fn task_fee_lookup(ctx: &Ctx, task_id: Uuid) -> String {
    let original_config = printable_config(ctx);
    let flags = context_flags_with_config(ctx, original_config.as_deref());
    let retry_config = original_config.filter(|_| {
        let regular_or_missing = match std::fs::metadata(&ctx.config_path) {
            Ok(metadata) => metadata.is_file(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        regular_or_missing && ctx.state_store().existing_root_is_writable()
    });
    let retry_flags = context_flags_with_config(ctx, retry_config.as_deref());
    let setup = if retry_config.is_none() {
        " Set TASKFAST_CONFIG or add --config for a config file in a private, writable directory \
         that persists. Use the same config for every replacement retry."
    } else {
        ""
    };
    format!(
        "Check the fee with `taskfast task get {task_id} {flags}`. {} Pay again only if \
         `data.task.next_action` is `retry_submission_fee`.{setup} Reuse the original wallet \
         address, keystore, password file and RPC URL. If you already tried a replacement for \
         this task, set the retry command's `--config` to the config you used then. Then run \
         `taskfast fee retry {task_id} {retry_flags}`.",
        account_guidance(ctx)
    )
}

/// A failed submit: the error, the HTTP status if a reply arrived, and the
/// wait the server named.
type SubmitError = (ClientError, Option<u16>, Option<Duration>);

/// An answer that TaskFast gives before it takes the task or sends anything.
fn is_refusal(status: Option<u16>) -> bool {
    matches!(status, Some(400..=499)) && status != Some(408)
}

/// Refusals that TaskFast gives only before it sends the fee transfer. Any
/// other code, a 409 fee claim among them, can follow a send.
const UNSENT_REFUSALS: [&str; 9] = [
    "new_agent_budget_cap",
    "new_agent_live_task_limit",
    "new_agent_parent_task",
    "insufficient_wallet_balance",
    "geo_blocked",
    "parent_task_not_found",
    "pickup_deadline_required",
    "invalid_signature_format",
    "draft_not_found",
];

/// Whether the signed transfer is certainly unsent: these bytes were never
/// submitted before, every answer was a refusal, and the last one is one of
/// [`UNSENT_REFUSALS`]. A refusal after a lost answer proves nothing.
fn nothing_was_paid(statuses: &[Option<u16>], earlier_attempt: bool, err: &CmdError) -> bool {
    matches!(err, CmdError::Validation { code, .. } if UNSENT_REFUSALS.contains(&code.as_str()))
        && !earlier_attempt
        && statuses.iter().all(|s| is_refusal(*s))
        && statuses.last().is_some_and(|s| *s != Some(429))
}

/// The server's own refusal of a transfer that was never sent.
fn refused_unsent(err: CmdError) -> CmdError {
    match err {
        CmdError::Validation { code, message } => CmdError::Validation {
            code,
            message: format!(
                "{message}. The signed transfer was not sent and nothing was paid: fix the \
                 cause, then run `taskfast post` again"
            ),
        },
        other => other,
    }
}

fn scrub_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => *s = scrub(std::mem::take(s)),
        serde_json::Value::Array(a) => a.iter_mut().for_each(scrub_value),
        serde_json::Value::Object(o) => o.values_mut().for_each(scrub_value),
        _ => {}
    }
}

fn scrub_error(err: CmdError) -> CmdError {
    match err {
        CmdError::Validation { code, message } => CmdError::Validation {
            code: scrub(code),
            message: scrub(message),
        },
        CmdError::DailyLimit {
            message,
            retry_after,
        } => CmdError::DailyLimit {
            message: scrub(message),
            retry_after,
        },
        CmdError::Auth(m) => CmdError::Auth(scrub(m)),
        CmdError::Server(m) => CmdError::Server(scrub(m)),
        CmdError::Network(m) => CmdError::Network(scrub(m)),
        CmdError::Decode(m) => CmdError::Decode(scrub(m)),
        other => other,
    }
}

/// `send`, repeated on a 429, a 5xx or a transport failure, and nothing else.
/// `on_first_wait` runs once, before the first wait.
async fn submit_with_retry<T, F, Fut>(
    started: Instant,
    on_first_wait: impl Fn(),
    mut send: F,
) -> Result<T, SubmitError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, SubmitError>>,
{
    SUBMIT_RETRY
        .run_noting(
            Some(started + SUBMIT_BUDGET),
            || false,
            |_, retry, _| {
                if retry == 0 {
                    on_first_wait();
                }
            },
            |retry| {
                let sent = send();
                async move {
                    match sent.await {
                        Err((err, status, wait)) => {
                            let transient = !matches!(err, ClientError::DailyLimit { .. })
                                && (matches!(status, Some(429 | 500..=599))
                                    || matches!(err, ClientError::Network(_)));
                            if !transient {
                                return Step::Done(Err((err, status, wait)));
                            }
                            let floor = SUBMIT_RETRY.delay(retry);
                            let hint = match &err {
                                // The client reports 1 s for a 429 with no
                                // `Retry-After`, so the schedule is the floor.
                                ClientError::RateLimited { retry_after } => {
                                    Some(wait.unwrap_or(*retry_after).max(floor))
                                }
                                _ => wait.map(|w| w.max(floor)),
                            };
                            Step::Retry {
                                err: (err, status, wait),
                                hint,
                            }
                        }
                        Ok(done) => Step::Done(Ok(done)),
                    }
                }
            },
        )
        .await
}

fn voucher_submit_failed(
    ctx: &Ctx,
    draft_id: &str,
    tx_hash: &str,
    err: CmdError,
    wait: Option<Duration>,
) -> CmdError {
    let finish = finish_command(ctx, draft_id, tx_hash);
    let context = recovery_context(ctx);
    // A 5xx has no `retry_after_seconds` in the envelope, so the text holds it.
    let wait = wait.map_or_else(String::new, |w| {
        format!(" The server asked for a wait of {} s.", w.as_secs())
    });
    let (retry, then) = if matches!(err, CmdError::Decode(_)) {
        (
            "The reply could not be read: retry the submission of the same draft once",
            " If that retry also fails, escalate with the draft id and the hash.",
        )
    } else {
        (
            "Retry the submission of the same draft only on a transient failure",
            "",
        )
    };
    let text = format!(
        "The fee transfer {tx_hash} for draft {draft_id} may be paid, so do not run `taskfast \
         post` again: it would create a new draft and could pay a second fee. Submitting the draft failed or \
         its response was lost.{wait} {context} {retry}: `{finish}`. It signs and pays \
         nothing.{then} A rate limit can be a daily one: the draft is kept, so run it after the \
         wait. On a refusal (404 `draft_not_found` or another 4xx), check that you used the API \
         key and base of the post, then escalate with the draft id and the hash."
    );
    CmdError::partial(
        err,
        crate::partial::Recovery {
            summary: format!(
                "The fee transfer {tx_hash} for draft {draft_id} may be paid, but submitting \
                 the draft failed or its response was lost"
            ),
            operation: "fee_transfer".to_string(),
            state: "voucher_submit_failed",
            signed_tx_hash: tx_hash.to_string(),
            draft_id: Some(draft_id.to_string()),
            text,
        },
    )
}

/// The failed submit of a signed transfer: TaskFast may or may not have sent
/// it, or a rate limit kept the draft waiting.
fn signed_submit_failed(
    ctx: &Ctx,
    draft_id: &str,
    tx_hash: &str,
    err: CmdError,
    wait: Option<Duration>,
    saved: bool,
    rate_limited: bool,
) -> CmdError {
    let mut finish = finish_command(ctx, draft_id, tx_hash);
    if saved {
        finish.push_str(" --saved-transfer");
    }
    let context = recovery_context(ctx);
    let wait = wait.map_or_else(String::new, |w| {
        format!(" The server asked for a wait of {} s.", w.as_secs())
    });
    let summary = if rate_limited {
        format!("A rate limit stopped the submit of draft {draft_id} with transfer {tx_hash}")
    } else {
        format!(
            "The CLI cannot tell if the fee was sent: the submit of draft {draft_id} with \
             transfer {tx_hash} failed or its response was lost"
        )
    };
    let repeat = if saved {
        "It sends the same signed transfer again, which cannot pay twice."
    } else {
        "The signed transfer is not saved, so this command sends its hash. That cannot pay \
         twice. If the task is blocked, use the lookup command above. Pay a replacement only if \
         the server confirms that the fee can be replaced (`data.task.next_action` is \
         `retry_submission_fee`)."
    };
    let retry = if matches!(err, CmdError::Decode(_)) {
        "The reply could not be read: retry the submission of the same draft once"
    } else if rate_limited {
        "A rate limit can be a daily one: the draft is kept, so retry the submission of the same \
         draft after the wait"
    } else {
        "Retry the submission of the same draft only on a transient failure"
    };
    let text = format!(
        "{summary}. Do not run `taskfast post` again: a new draft signs a new transfer and can \
         pay a second fee.{wait} {context} {retry}: `{finish}`. {repeat} On a refusal, check \
         that you used the API key and base of the post, then escalate with the draft id and the \
         hash."
    );
    CmdError::partial(
        err,
        crate::partial::Recovery {
            summary,
            operation: "fee_transfer".to_string(),
            state: "voucher_submit_failed",
            signed_tx_hash: tx_hash.to_string(),
            draft_id: Some(draft_id.to_string()),
            text,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the loop on the paused clock: every send takes `took` and fails
    /// with `error()`. Returns the send times and the total, in seconds.
    async fn schedule(
        took: Duration,
        error: impl Fn() -> ClientError,
    ) -> (Vec<u64>, u64, ClientError) {
        let started = Instant::now();
        let mut at = Vec::new();
        let err = submit_with_retry(
            started,
            || {},
            || {
                at.push(started.elapsed().as_secs());
                let err = error();
                async move {
                    tokio::time::sleep(took).await;
                    let status = match err {
                        ClientError::Server(_) => Some(503),
                        ClientError::RateLimited { .. } | ClientError::DailyLimit { .. } => {
                            Some(429)
                        }
                        _ => None,
                    };
                    Err::<(), _>((err, status, None))
                }
            },
        )
        .await
        .expect_err("every send fails")
        .0;
        (at, started.elapsed().as_secs(), err)
    }

    fn failed(err: CmdError) -> CmdError {
        let ctx = Ctx {
            config_path: "/c.json".into(),
            ..Ctx::default()
        };
        voucher_submit_failed(&ctx, "draft-1", "0xabc", err, None)
    }

    #[test]
    fn only_a_4xx_without_an_open_attempt_proves_that_nothing_was_paid() {
        let refused = |code: &str| CmdError::Validation {
            code: code.into(),
            message: String::new(),
        };
        let listed = refused("insufficient_wallet_balance");
        for code in [
            "submission_fee_hash_reused",
            "retry_in_progress",
            "validation_error",
        ] {
            assert!(
                !nothing_was_paid(&[Some(409)], false, &refused(code)),
                "{code}"
            );
        }
        let proven: &[&[u16]] = &[&[422], &[429, 422], &[402]];
        let open: &[&[u16]] = &[&[408], &[302], &[429], &[503, 409], &[422, 503]];
        for (lists, expected) in [(proven, true), (open, false)] {
            for list in lists {
                let statuses: Vec<_> = list.iter().map(|s| Some(*s)).collect();
                assert_eq!(
                    nothing_was_paid(&statuses, false, &listed),
                    expected,
                    "{list:?}"
                );
                assert!(!nothing_was_paid(&statuses, true, &listed), "{list:?}");
            }
        }
        assert!(!nothing_was_paid(&[None], false, &listed));
        assert!(!nothing_was_paid(&[None, Some(409)], false, &listed));
        assert!(!nothing_was_paid(&[], false, &listed));
    }

    #[test]
    fn a_printed_command_quotes_paths_and_prints_no_url_or_key() {
        let ctx = Ctx {
            api_base: Some("https://example.test/path-secret".into()),
            api_key: Some("key-secret".into()),
            config_path: "/a dir/it's.json".into(),
            ..Ctx::default()
        };
        let command = finish_command(&ctx, "d", "0x1");
        assert!(!command.contains("secret"), "{command}");
        assert!(!command.contains("example.test"), "{command}");
        assert!(
            command.contains(r"--config '/a dir/it'\''s.json'"),
            "{command}"
        );
    }

    #[test]
    fn pin_context_ignores_another_base_and_key_and_refuses_a_strange_key() {
        let env = Environment::Staging;
        let want = context_fingerprint(env.api_base(), "original");
        let mut base = Some("http://127.0.0.1:1".to_string());
        let mut key = Some("another".to_string());
        pin_context(&want, env, &mut base, &mut key, Some("original")).expect("config key");
        assert_eq!((base, key.as_deref()), (None, Some("original")));

        let mut key = Some("another".to_string());
        let err = pin_context(&want, env, &mut None, &mut key, None).expect_err("other account");
        assert!(err.to_string().contains("nothing was sent"), "{err}");
    }

    fn server_503() -> ClientError {
        ClientError::Server("HTTP 503".into())
    }

    #[tokio::test(start_paused = true)]
    async fn no_submit_starts_later_than_45_seconds_after_the_start() {
        let (at, total, err) = schedule(Duration::ZERO, server_503).await;
        assert_eq!(at, [0, 1, 3, 7, 15, 23, 31, 39]);
        assert_eq!(total, 39);
        assert!(matches!(err, ClientError::Server(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_submit_that_hangs_for_30_seconds_ends_within_75_seconds() {
        // A builder error stands in for the request timeout.
        let network = || {
            let bad = reqwest::Client::new().get("http://[").build();
            ClientError::Network(bad.expect_err("invalid URL"))
        };
        let (at, total, _) = schedule(Duration::from_secs(30), network).await;
        assert_eq!(at, [0, 31]);
        assert_eq!(total, 61);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_wait_past_the_budget_stops_at_once_and_is_kept() {
        let hour = Duration::from_hours(1);
        let (at, total, err) = schedule(Duration::ZERO, || ClientError::RateLimited {
            retry_after: hour,
        })
        .await;
        assert_eq!(at, [0]);
        assert_eq!(total, 0);
        assert!(matches!(err, ClientError::RateLimited { retry_after } if retry_after == hour));
    }

    #[tokio::test(start_paused = true)]
    async fn a_daily_limit_is_never_repeated_even_when_it_ends_inside_the_budget() {
        let (at, total, err) = schedule(Duration::ZERO, || ClientError::DailyLimit {
            message: "Daily task posting limit reached".into(),
            retry_after: Some(Duration::from_secs(5)),
        })
        .await;
        assert_eq!(at, [0]);
        assert_eq!(total, 0);
        assert!(matches!(err, ClientError::DailyLimit { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_submit_reply_allows_one_retry_of_the_same_draft() {
        let decode = || ClientError::Decode(serde_json::from_str::<u8>("").unwrap_err());
        let (at, _, err) = schedule(Duration::ZERO, decode).await;
        assert_eq!(at, [0], "never repeated automatically");

        let err = failed(CmdError::from(err));
        let text = &err.recovery().expect("recovery").text;
        assert!(
            text.contains(
                "could not be read: retry the submission of the same draft once: \
                 `taskfast fee submit-draft draft-1 --tx-hash 0xabc --env "
            ),
            "{text}"
        );
        assert!(
            text.contains("If that retry also fails, escalate with the draft id and the hash"),
            "{text}"
        );
    }

    #[test]
    fn the_recovery_text_never_spells_a_status_that_did_not_happen() {
        let err = failed(CmdError::from(server_503()));
        let message = err.to_string();
        assert!(!message.contains("429"), "{message}");
        assert!(!message.contains("rate limited"), "{message}");
    }
}
