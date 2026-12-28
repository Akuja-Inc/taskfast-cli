// SPDX-License-Identifier: MIT
//! Submitting a task draft whose fee transfer is already sent.
//!
//! `post` and `taskfast fee submit-draft` share one submit. Only the
//! submit of the same draft with the same hash repeats (the server keys it on
//! the draft); nothing here prepares, signs or pays.
//!
//! [`FeeCommand`] wraps the exhaustive public [`fee::Command`] so adding
//! `submit-draft` is not a semver break.

use std::future::Future;
use std::time::Duration;

use alloy_primitives::{keccak256, B256};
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
use crate::config::Config;
use crate::envelope::Envelope;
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
    /// Poster: submit a draft whose fee is already paid. Signs and pays nothing.
    SubmitDraft(SubmitDraftArgs),
    #[command(flatten)]
    Other(fee::Command),
}

/// Arguments of `fee submit-draft`.
#[derive(Debug, Parser)]
pub struct SubmitDraftArgs {
    /// Draft ID (UUID) that the fee transfer paid for.
    #[arg(value_parser = parse_draft_id)]
    pub draft_id: Uuid,

    /// Hash of the fee transfer already sent (0x + 64 hex).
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
        "nothing was sent. Give the 0x + 64 hex hash of the fee transfer already sent \
         (`error.partial.signed_tx_hash`); do not run `taskfast post` again, the fee may \
         already be paid"
            .to_string()
    })
}

/// Run a `fee` verb.
pub async fn run(ctx: &Ctx, cmd: FeeCommand) -> CmdResult {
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
            let started = Instant::now();
            submit_draft(
                ctx,
                &ctx.client()?,
                args.draft_id,
                args.tx_hash,
                started,
                None,
            )
            .await
        }
        FeeCommand::Other(c) => fee::run(ctx, c).await,
    }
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
    let env = ctx.environment.to_possible_value();
    let env = env.as_ref().map_or("", |v| v.get_name());
    let config = std::path::absolute(&ctx.config_path);
    let config = config.as_deref().unwrap_or(&ctx.config_path);
    let mut flags = format!(
        "--env {env} --config {}",
        shell_word(&config.display().to_string())
    );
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

/// Where the API key came from, by name, so the caller can keep it.
fn key_source(ctx: &Ctx) -> &'static str {
    let key = ctx.api_key.as_deref();
    if key.is_some() && std::env::var("TASKFAST_API_KEY").ok().as_deref() == key {
        "the TASKFAST_API_KEY variable"
    } else if key.is_some()
        && Config::load(&ctx.config_path)
            .ok()
            .and_then(|c| c.api_key)
            .as_deref()
            == key
    {
        "the api_key in that --config file"
    } else {
        "the value you gave to --api-key"
    }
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
        " The post used a custom API base, which is not printed: give that base again with \
         TASKFAST_API or --api-base."
    };
    format!("Keep the same API key ({}).{base}", key_source(ctx))
}

/// What a caller needs next to [`finish_command`] once a submit was sent: the
/// posted-task lookup in the same context, then [`account_guidance`].
fn recovery_context(ctx: &Ctx) -> String {
    format!(
        "A task may already exist, even after a rate limit: check \
         `taskfast task list --kind posted {}` first. {}",
        context_flags(ctx),
        account_guidance(ctx)
    )
}

/// Submit the draft, repeating a transient failure, and report the task.
pub(super) async fn submit_draft(
    ctx: &Ctx,
    client: &TaskFastClient,
    draft_id: Uuid,
    tx_hash: B256,
    started: Instant,
    requested_bid_order: Option<BidOrderInputInner>,
) -> CmdResult {
    let tx_hash = format!("{tx_hash:#x}");
    // The field is named `signature` for historical reasons; it is a voucher
    // (the tx hash, in our path).
    let signature: TaskDraftSubmitRequestSignature = tx_hash
        .parse()
        .map_err(|e| CmdError::Server(format!("tx hash rejected by schema pattern: {e}")))?;
    let body = TaskDraftSubmitRequest { signature };
    let id = draft_id.to_string();

    let submitted = submit_with_retry(
        started,
        // A process killed during a wait prints no envelope, so the ids must
        // be out before the first one.
        || {
            eprintln!(
                "taskfast: the fee was sent but the draft submit failed; trying again. Do not \
                 run `taskfast post` again. If this process stops, run `{}`. {}",
                finish_command(ctx, &id, &tx_hash),
                recovery_context(ctx)
            );
        },
        || client.submit_task_draft_keeping_wait(&draft_id, &body),
    )
    .await
    .map_err(|(e, _, wait)| voucher_submit_failed(ctx, &id, &tx_hash, CmdError::from(e), wait))?;

    // gh#156: a task created at `blocked_on_submission_fee_debt` looks like a
    // stalled post unless the envelope says otherwise. The draft-submit
    // response carries no server `message` (the server's message exists only
    // on the direct `POST /tasks` create view), so when the task lands
    // blocked we mirror the server's canonical create message.
    let blocked = submitted.status == "blocked_on_submission_fee_debt";
    if blocked {
        // stderr audit line: a CI log must show WHY the task is not `open`
        // yet and how to watch it.
        eprintln!(
            "taskfast: task {} parked at blocked_on_submission_fee_debt — \
             submission-fee transfer confirming on-chain; it opens automatically \
             once confirmed. Poll `taskfast task get {}`.",
            submitted.id, submitted.id
        );
    }
    let mut message = blocked.then(|| {
        "Task created. Submission fee transaction is pending on-chain \
         confirmation before the task becomes actionable."
            .to_string()
    });
    let confirmed = requested_bid_order.map(|requested| {
        submitted
            .bid_order
            .as_ref()
            .is_some_and(|order| order.as_str() == requested.to_string())
    });
    if confirmed == Some(false) {
        let message = message.get_or_insert_default();
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str("The server did not confirm the requested bid order.");
    }
    let mut data = json!({
        "task_id": submitted.id,
        "draft_id": draft_id,
        "submission_fee_tx_hash": tx_hash,
        "status": submitted.status,
        "submission_fee_status": submitted.submission_fee_status,
        "message": message,
    });
    if let Some(confirmed) = confirmed {
        data["bid_order_confirmed"] = json!(confirmed);
        if let Some(order) = submitted.bid_order {
            data["bid_order"] = json!(order);
        }
    }
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

/// A failed submit: the error, the HTTP status if a reply arrived, and the
/// wait the server named.
type SubmitError = (ClientError, Option<u16>, Option<Duration>);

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
        "The fee transfer {tx_hash} for draft {draft_id} was sent, so do not run `taskfast post` \
         again: it would create a new draft and pay a second fee. Submitting the draft failed or \
         its response was lost.{wait} {context} {retry}: `{finish}`. It signs and pays \
         nothing.{then} A rate limit can be a daily one: the draft is kept, so run it after the \
         wait. On a refusal (404 `draft_not_found` or another 4xx), check that you used the API \
         key and base of the post, then escalate with the draft id and the hash. Only if the \
         transfer is confirmed reverted on chain and the API created no task is a fresh \
         `taskfast post` safe"
    );
    CmdError::partial(
        err,
        crate::partial::Recovery {
            summary: format!(
                "The fee transfer {tx_hash} for draft {draft_id} was sent, but submitting the \
                 draft failed or its response was lost"
            ),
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
