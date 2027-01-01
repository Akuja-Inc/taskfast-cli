// SPDX-License-Identifier: MIT
//! Subcommand module tree + shared [`Ctx`] / [`CmdError`] types.
//!
//! The taxonomy here is the CLI's stable, orchestrator-visible surface:
//!
//!   * `CmdError` codes (the short strings in the JSON envelope)
//!   * `ExitCode` bucket per variant
//!
//! Both are covered by tests at the bottom of this file so a refactor that
//! silently re-homes a variant will break the build.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use jiff::SignedDuration;

use rust_decimal::Decimal;
use thiserror::Error;

use crate::config::{Config, ConfigError};
use crate::envelope::Envelope;
use crate::exit::ExitCode;
use crate::{is_well_known_api_base, Environment};

use taskfast_agent::keystore::KeystoreError;
use taskfast_chains::tempo::SigningError;
use taskfast_client::{Error as ClientError, TaskFastClient};

pub mod agent;
pub mod artifact;
pub mod artifact_download;
pub mod bid;
pub mod bid_samples;
pub mod bond;
pub mod cast;
mod chain_reads;
pub mod config;
pub mod discover;
pub mod dispute;
pub mod escalate;
pub mod escrow;
mod escrow_v4;
pub mod events;
pub mod fee;
pub mod fee_draft;
pub mod init;
pub mod init_tui;
pub mod me;
pub mod message;
pub mod payment;
pub mod ping;
pub mod platform;
pub mod post;
pub mod review;
pub mod settle;
pub mod skills;
pub mod task;
pub mod task_files;
pub(crate) mod terminal;
pub mod wallet;
pub mod wallet_args;
pub mod webhook;

/// Shared invocation context threaded through every subcommand.
///
/// Built once in `main` from parsed global flags; subcommands only read.
#[derive(Clone)]
pub struct Ctx {
    pub api_key: Option<String>,
    pub environment: Environment,
    /// Explicit `--api-base` / `TASKFAST_API` override. Wins over
    /// [`Environment::api_base`] when set. Never persisted — the in-memory
    /// override is session-scoped only.
    pub api_base: Option<String>,
    /// Resolved path to the JSON config file (default
    /// `./.taskfast/config.json`, override via `--config` /
    /// `TASKFAST_CONFIG`). Subcommands that persist state (init,
    /// `config set`, etc.) write here; tests construct this directly.
    pub config_path: PathBuf,
    /// Wallet address from `taskfast init`, used when no flag or env is set.
    pub wallet_address: Option<String>,
    /// Keystore path from config, used when no flag or env is set.
    pub keystore_path: Option<PathBuf>,
    /// Stablecoin threshold above which `post` requires `--yes`.
    /// `None` disables the gate. Set via `confirm_above_budget` in the config.
    pub confirm_above_budget: Option<String>,
    /// Default log format for `--verbose` output. `None` = text. Set
    /// via `log_format` in the JSON config or `TASKFAST_LOG_FORMAT` env.
    pub log_format: Option<String>,
    /// Receipt-polling ceiling for `escrow sign`. Parsed from the
    /// config file's `receipt_timeout` at startup. `None` = network-aware
    /// default (3min mainnet, 1min testnet). `--receipt-timeout` /
    /// `TASKFAST_RECEIPT_TIMEOUT` still win over this.
    pub receipt_timeout: Option<Duration>,
    pub dry_run: bool,
    pub quiet: bool,
    /// F2 opt-in: allow a custom `api_base` or `tempo_rpc_url` that isn't
    /// one of the well-known TaskFast defaults. Plumbed through to
    /// subcommands (notably `post`) that construct their own network
    /// clients outside the [`TaskFastClient`] covered by the Ctx-level
    /// guard.
    pub allow_custom_endpoints: bool,
}

/// Default environment when neither a flag nor the config file pins one.
pub const DEFAULT_ENVIRONMENT: Environment = Environment::Prod;

impl Default for Ctx {
    fn default() -> Self {
        Self {
            api_key: None,
            environment: DEFAULT_ENVIRONMENT,
            api_base: None,
            config_path: PathBuf::from("/dev/null"),
            wallet_address: None,
            keystore_path: None,
            confirm_above_budget: None,
            log_format: None,
            receipt_timeout: None,
            dry_run: false,
            quiet: false,
            allow_custom_endpoints: false,
        }
    }
}

impl Ctx {
    /// Return the unified state store rooted at `config_path`.
    pub fn state_store(&self) -> crate::state_store::StateStore {
        crate::state_store::StateStore::from_config_path(&self.config_path)
    }

    /// Build a [`Ctx`] by layering CLI flags (including clap's
    /// env-var folding) over the on-disk [`Config`]. Precedence:
    ///
    /// ```text
    /// flag > env var > config file > default
    /// ```
    ///
    /// Clap already folds `flag > env var` for each field (via
    /// `#[arg(env = "…")]`), so the merge here is just "cli wins, else
    /// config, else default". `dry_run` and `quiet` are never
    /// persisted — they're invocation-scoped.
    pub fn from_parts(
        cli_api_key: Option<String>,
        cli_env: Option<Environment>,
        cli_api_base: Option<String>,
        cli_config_path: Option<PathBuf>,
        cli_dry_run: bool,
        cli_quiet: bool,
        cli_allow_custom_endpoints: bool,
        cfg: &Config,
    ) -> Result<Self, CmdError> {
        let receipt_timeout =
            parse_duration_cfg(cfg.receipt_timeout.as_deref(), "receipt_timeout")?;
        let environment = cli_env.or(cfg.environment).unwrap_or(DEFAULT_ENVIRONMENT);
        // api_base is no longer persisted: only the CLI/env-supplied override
        // can deviate from `environment.api_base()`. The endpoint guard still
        // gates that override against the well-known set + opt-in flag.
        let api_base = cli_api_base;
        enforce_endpoint_guard(environment, api_base.as_deref(), cli_allow_custom_endpoints)?;
        let config_path = cli_config_path.unwrap_or_else(Config::default_path);
        Ok(Self {
            api_key: cli_api_key.or_else(|| cfg.api_key.clone()),
            environment,
            api_base,
            config_path,
            wallet_address: cfg.wallet_address.clone(),
            keystore_path: cfg.keystore_path.clone(),
            confirm_above_budget: cfg.confirm_above_budget.clone(),
            log_format: cfg.log_format.clone(),
            receipt_timeout,
            dry_run: cli_dry_run,
            quiet: cli_quiet,
            allow_custom_endpoints: cli_allow_custom_endpoints,
        })
    }

    /// F15: gather non-fatal security warnings derived from the effective
    /// runtime state. Computed at emit time (not at construction) so
    /// subcommand-induced signals can be folded in here if needed later.
    /// Always safe to call — never allocates for a healthy run.
    pub fn security_warnings(&self) -> Vec<crate::envelope::SecurityWarning> {
        use crate::envelope::SecurityWarning;
        let mut out = Vec::new();
        if self.allow_custom_endpoints {
            out.push(SecurityWarning {
                code: "custom_endpoints_allowed",
                message:
                    "--allow-custom-endpoints is in effect: custom API endpoints are permitted."
                        .into(),
            });
        }
        if std::env::var("TASKFAST_WALLET_PASSWORD").is_ok_and(|v| !v.is_empty()) {
            out.push(SecurityWarning {
                code: "password_env_var",
                message: "TASKFAST_WALLET_PASSWORD is readable via /proc/<pid>/environ; \
                         prefer --wallet-password-file."
                    .into(),
            });
        }
        out
    }

    /// Resolved API base URL: override if set, else env default.
    pub fn base_url(&self) -> &str {
        match self.api_base.as_deref() {
            Some(u) => u,
            None => self.environment.api_base(),
        }
    }

    /// Build an authenticated client, or fail with [`CmdError::MissingApiKey`]
    /// if no key was supplied (via `--api-key` or `TASKFAST_API_KEY`).
    pub fn client(&self) -> Result<TaskFastClient, CmdError> {
        let key = self.api_key.as_deref().ok_or(CmdError::MissingApiKey)?;
        TaskFastClient::from_api_key(self.base_url(), key).map_err(CmdError::from)
    }

    /// Fail-closed budget gate. When `confirm_above_budget` is set in the
    /// config, any mutation whose budget exceeds it must be opted into via
    /// `--yes`. By design there's no TTY prompt — automation-first stays
    /// intact; the gate just stops a fat-finger script before it broadcasts
    /// an oversized ERC-20 approve. `verb` names the action in the error message.
    pub fn enforce_budget_gate(
        &self,
        budget: Option<&str>,
        yes: bool,
        verb: &str,
    ) -> Result<(), CmdError> {
        let threshold_str = match self.confirm_above_budget.as_deref() {
            Some(t) => t,
            None => return Ok(()),
        };
        let budget_str = match budget {
            Some(b) => b,
            None => return Ok(()),
        };
        // Decimal (not f64): budget values are decimal strings like "0.1"
        // that f64 cannot represent exactly. An f64 compare could flip the
        // gate around an exact-boundary threshold, which defeats the whole
        // point of a safety rail against oversized approvals.
        let threshold = Decimal::from_str(threshold_str).map_err(|_| {
            CmdError::Usage(format!(
                "config `confirm_above_budget` is not a decimal: {threshold_str:?}"
            ))
        })?;
        let amount = Decimal::from_str(budget_str)
            .map_err(|_| CmdError::Usage(format!("budget {budget_str:?} is not a decimal")))?;
        if amount > threshold && !yes {
            return Err(CmdError::Usage(format!(
                "refusing to {verb}: budget {amount} exceeds confirm_above_budget \
                 {threshold} (pass --yes to override)"
            )));
        }
        Ok(())
    }
}

/// F2 endpoint-override guard. Refuses to run when the effective
/// `api_base` deviates from [`well_known_api_bases`][crate::well_known_api_bases]
/// unless the caller explicitly opts in via `--allow-custom-endpoints`
/// (or env `TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1`) or the environment is
/// [`Environment::Local`] (local dev is already network-sandboxed).
///
/// Threat: a malicious cloned repo ships `.taskfast/config.json` with an
/// attacker `api_base`; `taskfast` loads config from CWD, so the next
/// invocation silently exfiltrates the PAT (carried in `X-API-Key`) to
/// the attacker host. The guard turns that silent redirect into a loud
/// `Usage` error before any request fires.
fn enforce_endpoint_guard(
    environment: Environment,
    api_base: Option<&str>,
    allow_custom: bool,
) -> Result<(), CmdError> {
    if allow_custom || environment == Environment::Local {
        return Ok(());
    }
    let Some(url) = api_base else { return Ok(()) };
    if is_well_known_api_base(url) {
        return Ok(());
    }
    Err(CmdError::Usage(format!(
        "refusing to use custom api_base {url} for env {env} (check --api-base / TASKFAST_API): \
         pass --allow-custom-endpoints (or set TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1) \
         to override. This guard blocks a malicious .taskfast/config.json in \
         a cloned repo from silently redirecting API traffic.",
        url = crate::REDACTED_ENDPOINT,
        env = environment.as_str()
    )))
}

/// Runtime cross-system check for the env→network invariant. The
/// compile-time table in [`Environment::network`] says each env runs exactly
/// one Tempo network; this verifies the deployment at `ctx.base_url()` agrees
/// by inspecting `/config/network`. Policy lives in
/// `crate::tempo_session::enforce_network_invariant` (warn-only unless
/// `TASKFAST_STRICT_ENV_NETWORK=1`), the same gate every on-chain command's
/// proxy lookup passes through.
pub async fn enforce_server_network_invariant(
    ctx: &Ctx,
    client: &TaskFastClient,
) -> Result<(), CmdError> {
    if crate::tempo_session::network_invariant_bypassed(ctx) {
        return Ok(());
    }
    let cfg = client
        .fetch_network_config()
        .await
        .map_err(CmdError::from)?;
    crate::tempo_session::enforce_network_invariant(ctx, cfg)
}

/// Parse a human-readable duration (`3min`, `90s`, `1h`). jiff replaces
/// humantime (unmaintained, RUSTSEC-2026-0542) and understands both the
/// friendly format humantime served and ISO 8601 (`PT90S`). Returns std
/// `Duration` because every timeout consumer (reqwest, tokio) speaks it.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let sd: SignedDuration = s
        .parse()
        .map_err(|e| format!("invalid duration {s:?}: {e}"))?;
    if sd.is_negative() {
        return Err(format!("duration must not be negative: {s:?}"));
    }
    Ok(sd.unsigned_abs())
}

/// Parse a human-readable duration string from the config file,
/// wrapping a malformed value in [`CmdError::Usage`] that names the
/// field. Startup-time parsing lets a bad `receipt_timeout: "7xyz"`
/// surface before any on-chain operation instead of mid-`escrow sign`.
fn parse_duration_cfg(
    raw: Option<&str>,
    field: &'static str,
) -> Result<Option<Duration>, CmdError> {
    match raw {
        None => Ok(None),
        Some(s) => parse_duration(s)
            .map(Some)
            .map_err(|e| CmdError::Usage(format!("config `{field}` is not a duration: {e}"))),
    }
}

/// Resolve a duration with the CLI precedence: flag > Ctx (config) > default.
/// Pulled out so the `receipt_timeout` resolvers (escrow / bond / cast) share
/// one pinning path — and tests exercise the precedence once, not per command.
pub fn resolve_duration(
    flag: Option<Duration>,
    ctx_field: Option<Duration>,
    default: Duration,
) -> Duration {
    flag.or(ctx_field).unwrap_or(default)
}

pub type CmdResult = Result<Envelope, CmdError>;

/// CLI-layer error. Every variant maps to a stable `code` string (in the
/// envelope) and a stable [`ExitCode`] bucket — both are part of the
/// orchestrator contract.
#[derive(Debug, Error)]
pub enum CmdError {
    #[error("missing API key: set --api-key or TASKFAST_API_KEY")]
    MissingApiKey,

    #[error("usage: {0}")]
    Usage(String),

    #[error("auth: {0}")]
    Auth(String),

    #[error("rate limited (retry in {retry_after:?})")]
    RateLimited { retry_after: Duration },

    #[error("{message}")]
    DailyLimit {
        message: String,
        retry_after: Option<Duration>,
    },

    #[error("validation [{code}]: {message}")]
    Validation { code: String, message: String },

    #[error("server: {0}")]
    Server(String),

    #[error("network: {0}")]
    Network(String),

    #[error("decode: {0}")]
    Decode(String),

    #[error("keystore: {0}")]
    Keystore(String),

    #[error("signing: {0}")]
    Signing(String),

    /// The server accepted the hand-in; the on-chain review clock is
    /// unconfirmed (`submitWork` failed, or its receipt was not observed).
    /// Check any transaction named in the error before a retry.
    #[error("{0}")]
    HandedInClockNotStarted(String),

    /// The server accepted the approve; only the payout approval failed.
    #[error("{0}")]
    ApprovedPayoutNotSigned(String),

    /// The server accepted the cancel; only the poster wallet's `refund` request failed.
    #[error("{message}")]
    CancelledRefundNotRequested {
        message: String,
        retry_after: Option<Duration>,
    },

    /// An artifact upload did not complete, so `task submit`/`remedy` never
    /// sent POST submit. Nothing was handed in.
    #[error("{0}")]
    UploadNotCompleted(String),

    #[error("not yet implemented: {0}")]
    Unimplemented(&'static str),

    #[error(transparent)]
    Config(#[from] ConfigError),

    /// The command already signed a transaction whose outcome is unconfirmed:
    /// the underlying error plus the facts a retry needs. Code, exit code and
    /// retry delay are the underlying error's.
    #[error("{}", .0.message())]
    Partial(Box<crate::partial::PartialError>),

    /// A `bid create` failed after uploading samples. The underlying error
    /// keeps its code, exit code and retry delay; the ids ride in
    /// `error.sample_ids` and the text so a retry passes them as `--sample-id`.
    #[error("{}", unlinked_message(.source, .sample_ids, *.bid_may_exist))]
    UnlinkedSamples {
        source: Box<CmdError>,
        sample_ids: Vec<uuid::Uuid>,
        bid_may_exist: bool,
    },
}

fn unlinked_message(source: &CmdError, ids: &[uuid::Uuid], bid_may_exist: bool) -> String {
    let flags = ids
        .iter()
        .map(|id| format!("--sample-id {id}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bid_may_exist {
        format!(
            "{source}; the bid may already exist: run `taskfast bid list` before retrying, and only if it is missing retry with {flags} (unlinked samples expire after 24 hours)"
        )
    } else {
        format!("{source}; uploaded samples stay unlinked for 24 hours, retry with {flags}")
    }
}

impl CmdError {
    /// Appends `note` to the message and keeps the error code; a variant
    /// with no message text gets the note on stderr instead.
    pub(crate) fn with_note(self, note: &str) -> Self {
        let add = |m: String| format!("{m} ({note})");
        match self {
            Self::Usage(m) => Self::Usage(add(m)),
            Self::Auth(m) => Self::Auth(add(m)),
            Self::Server(m) => Self::Server(add(m)),
            Self::Network(m) => Self::Network(add(m)),
            Self::Decode(m) => Self::Decode(add(m)),
            Self::Keystore(m) => Self::Keystore(add(m)),
            Self::Signing(m) => Self::Signing(add(m)),
            Self::Validation { code, message } => Self::Validation {
                code,
                message: add(message),
            },
            Self::Config(ConfigError::Io { path, source }) => Self::Config(ConfigError::Io {
                path,
                source: std::io::Error::new(source.kind(), add(source.to_string())),
            }),
            Self::Config(ConfigError::Parse { path, source }) => Self::Config(ConfigError::Io {
                path,
                source: std::io::Error::other(add(format!("parse: {source}"))),
            }),
            other => {
                let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{note}\n"));
                other
            }
        }
    }

    /// Short, stable code string for the JSON envelope's `error.code` field.
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingApiKey => "missing_api_key",
            Self::Usage(_) => "usage",
            Self::Auth(_) => "auth",
            Self::RateLimited { .. } | Self::DailyLimit { .. } => "rate_limited",
            Self::Validation { .. } => "validation",
            Self::Server(_) => "server",
            Self::Network(_) => "network",
            Self::Decode(_) => "decode",
            Self::Keystore(_) => "keystore",
            Self::Signing(_) => "signing",
            Self::HandedInClockNotStarted(_) => "handed_in_clock_not_started",
            Self::ApprovedPayoutNotSigned(_) => "approved_payout_not_signed",
            Self::CancelledRefundNotRequested { .. } => "cancelled_refund_not_requested",
            Self::UploadNotCompleted(_) => "upload_not_completed",
            Self::Unimplemented(_) => "unimplemented",
            Self::Config(_) => "config",
            Self::Partial(p) => p.source.code(),
            Self::UnlinkedSamples { source, .. } => source.code(),
        }
    }

    /// Stable exit-code bucket — see [`ExitCode`] docstring for the taxonomy.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::MissingApiKey | Self::Usage(_) | Self::Config(_) => ExitCode::Usage,
            Self::Auth(_) => ExitCode::Auth,
            Self::RateLimited { .. } | Self::DailyLimit { .. } => ExitCode::RateLimited,
            Self::Validation { .. } => ExitCode::Validation,
            Self::Server(_) | Self::Network(_) | Self::Decode(_) => ExitCode::Server,
            Self::Keystore(_) | Self::Signing(_) => ExitCode::Wallet,
            Self::HandedInClockNotStarted(_) => ExitCode::HandedInClockNotStarted,
            Self::ApprovedPayoutNotSigned(_) => ExitCode::ApprovedPayoutNotSigned,
            Self::CancelledRefundNotRequested { .. } => ExitCode::CancelledRefundNotRequested,
            Self::UploadNotCompleted(_) => ExitCode::UploadNotCompleted,
            Self::Unimplemented(_) => ExitCode::Unimplemented,
            Self::Partial(p) => p.source.exit_code(),
            Self::UnlinkedSamples { source, .. } => source.exit_code(),
        }
    }

    /// Server-directed sleep hint, if any. Populated only for
    /// [`Self::RateLimited`], [`Self::DailyLimit`] and a cancel's failed refund
    /// request (including one wrapped in [`Self::Partial`]) so
    /// orchestrators can read it directly from the envelope instead of parsing
    /// the message. When the error carries [`Self::recovery`] facts, follow them
    /// first: the delay then applies to the failed follow-up call, not to
    /// repeating the whole command.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => Some(*retry_after),
            Self::DailyLimit { retry_after, .. }
            | Self::CancelledRefundNotRequested { retry_after, .. } => *retry_after,
            Self::Partial(p) => p.source.retry_after(),
            Self::UnlinkedSamples { source, .. } => source.retry_after(),
            _ => None,
        }
    }

    /// Wrap `source` with the recovery facts of an unconfirmed signed transaction.
    pub fn partial(source: CmdError, recovery: crate::partial::Recovery) -> Self {
        Self::Partial(Box::new(crate::partial::PartialError { source, recovery }))
    }

    /// Sample ids already uploaded when this error happened, if any.
    pub fn unlinked_samples(&self) -> &[uuid::Uuid] {
        match self {
            Self::UnlinkedSamples { sample_ids, .. } => sample_ids,
            _ => &[],
        }
    }

    /// The recovery facts, if this error carries them.
    pub fn recovery(&self) -> Option<&crate::partial::Recovery> {
        match self {
            Self::Partial(p) => Some(&p.recovery),
            _ => None,
        }
    }

    /// Attach the draft a failed send paid for, when this error carries recovery facts.
    #[must_use]
    pub fn with_draft_id(mut self, draft_id: &str) -> Self {
        if let Self::Partial(p) = &mut self {
            p.recovery.draft_id = Some(draft_id.to_string());
        }
        self
    }
}

impl From<ClientError> for CmdError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Auth(m) => Self::Auth(m),
            ClientError::Validation { code, message } => Self::Validation { code, message },
            ClientError::RateLimited { retry_after } => Self::RateLimited { retry_after },
            ClientError::DailyLimit {
                message,
                retry_after,
            } => Self::DailyLimit {
                message,
                retry_after,
            },
            ClientError::Server(m) => Self::Server(m),
            ClientError::Network(e) => Self::Network(e.without_url().to_string()),
            ClientError::Decode(e) => Self::Decode(e.to_string()),
        }
    }
}

impl From<KeystoreError> for CmdError {
    fn from(e: KeystoreError) -> Self {
        Self::Keystore(e.to_string())
    }
}

impl From<SigningError> for CmdError {
    fn from(e: SigningError) -> Self {
        Self::Signing(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn endpoint_guard_error_does_not_echo_url_credentials() {
        for base in [
            "https://user:secret@evil.invalid:8443/x?token=secret",
            "https:///dummy-route-token",
            "https:/dummy-route-token",
        ] {
            let err = enforce_endpoint_guard(Environment::Prod, Some(base), false)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("secret"), "{err}");
            assert!(!err.contains("dummy-route-token"), "{err}");
            assert!(!err.contains("evil.invalid"), "{err}");
            assert!(err.contains("<redacted endpoint>"), "{err}");
            assert!(err.contains("--api-base"), "{err}");
        }
    }

    #[test]
    fn custom_endpoint_warning_never_carries_the_endpoint() {
        let ctx = Ctx {
            allow_custom_endpoints: true,
            api_base: Some("https://user:secret@proxy.invalid:8443/v1?token=secret".into()),
            ..Default::default()
        };
        let warnings = ctx.security_warnings();
        let w = warnings
            .iter()
            .find(|w| w.code == "custom_endpoints_allowed")
            .unwrap();
        assert!(!w.message.contains("secret"), "{}", w.message);
        assert!(!w.message.contains("proxy.invalid"), "{}", w.message);
    }

    use super::*;
    use std::collections::HashSet;

    fn sample(variant: &str) -> CmdError {
        match variant {
            "missing_api_key" => CmdError::MissingApiKey,
            "usage" => CmdError::Usage("bad flag".into()),
            "auth" => CmdError::Auth("401".into()),
            "rate_limited" => CmdError::RateLimited {
                retry_after: Duration::from_secs(30),
            },
            "validation" => CmdError::Validation {
                code: "bad_field".into(),
                message: "x".into(),
            },
            "server" => CmdError::Server("500".into()),
            "network" => CmdError::Network("dns".into()),
            "decode" => CmdError::Decode("json".into()),
            "keystore" => CmdError::Keystore("bad pw".into()),
            "signing" => CmdError::Signing("hsm".into()),
            "approved_payout_not_signed" => CmdError::ApprovedPayoutNotSigned("x".into()),
            "cancelled_refund_not_requested" => CmdError::CancelledRefundNotRequested {
                message: "x".into(),
                retry_after: None,
            },
            "upload_not_completed" => CmdError::UploadNotCompleted("x".into()),
            "unimplemented" => CmdError::Unimplemented("soon"),
            "config" => CmdError::Config(ConfigError::Io {
                path: PathBuf::from("/x"),
                source: std::io::Error::other("boom"),
            }),
            _ => unreachable!(),
        }
    }

    const ALL: &[&str] = &[
        "missing_api_key",
        "usage",
        "auth",
        "rate_limited",
        "validation",
        "server",
        "network",
        "decode",
        "keystore",
        "signing",
        "approved_payout_not_signed",
        "cancelled_refund_not_requested",
        "upload_not_completed",
        "unimplemented",
        "config",
    ];

    #[test]
    fn every_variant_has_distinct_code() {
        let codes: HashSet<&'static str> = ALL.iter().map(|v| sample(v).code()).collect();
        assert_eq!(codes.len(), ALL.len(), "codes must be unique per variant");
        for v in ALL {
            assert_eq!(sample(v).code(), *v, "code() for {v} must match the label");
        }
    }

    #[test]
    fn exit_code_taxonomy_matches_plan() {
        // Pinning here is intentional: changing any of these is a breaking
        // change to the orchestrator contract.
        assert_eq!(CmdError::MissingApiKey.exit_code(), ExitCode::Usage);
        assert_eq!(sample("usage").exit_code(), ExitCode::Usage);
        assert_eq!(sample("auth").exit_code(), ExitCode::Auth);
        assert_eq!(sample("rate_limited").exit_code(), ExitCode::RateLimited);
        assert_eq!(sample("validation").exit_code(), ExitCode::Validation);
        assert_eq!(
            CmdError::HandedInClockNotStarted("x".into())
                .exit_code()
                .as_u8(),
            8
        );
        assert_eq!(sample("approved_payout_not_signed").exit_code().as_u8(), 9);
        assert_eq!(
            sample("cancelled_refund_not_requested").exit_code().as_u8(),
            10
        );
        assert_eq!(sample("upload_not_completed").exit_code().as_u8(), 11);
        assert_eq!(sample("server").exit_code(), ExitCode::Server);
        assert_eq!(sample("network").exit_code(), ExitCode::Server);
        assert_eq!(sample("decode").exit_code(), ExitCode::Server);
        assert_eq!(sample("keystore").exit_code(), ExitCode::Wallet);
        assert_eq!(sample("signing").exit_code(), ExitCode::Wallet);
        assert_eq!(sample("unimplemented").exit_code(), ExitCode::Unimplemented);
        assert_eq!(sample("config").exit_code(), ExitCode::Usage);
    }

    #[test]
    fn client_error_folds_retry_after_into_cmd_error() {
        let ce = ClientError::RateLimited {
            retry_after: Duration::from_secs(42),
        };
        let cmd: CmdError = ce.into();
        match cmd {
            CmdError::RateLimited { retry_after } => {
                assert_eq!(retry_after, Duration::from_secs(42));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        // And the hint is available via the convenience accessor.
        assert_eq!(
            sample("rate_limited").retry_after(),
            Some(Duration::from_secs(30))
        );
        assert!(sample("auth").retry_after().is_none());
    }

    #[test]
    fn ctx_base_url_override_wins_over_environment_default() {
        let ctx = Ctx {
            api_key: None,
            environment: Environment::Prod,
            api_base: Some("http://localhost:9999".into()),
            config_path: PathBuf::from("/dev/null"),
            dry_run: false,
            quiet: false,
            ..Default::default()
        };
        assert_eq!(ctx.base_url(), "http://localhost:9999");
    }

    #[test]
    fn ctx_base_url_falls_back_to_environment_default() {
        for (env, expected) in [
            (Environment::Prod, "https://api.taskfast.app"),
            (Environment::Staging, "https://staging.api.taskfast.app"),
            (Environment::Local, "http://127.0.0.1:4000"),
        ] {
            let ctx = Ctx {
                api_key: None,
                environment: env,
                api_base: None,
                config_path: PathBuf::from("/dev/null"),
                dry_run: false,
                quiet: false,
                ..Default::default()
            };
            assert_eq!(ctx.base_url(), expected);
        }
    }

    #[test]
    fn ctx_client_errors_when_api_key_missing() {
        let ctx = Ctx {
            api_key: None,
            environment: Environment::Local,
            api_base: None,
            config_path: PathBuf::from("/dev/null"),
            dry_run: false,
            quiet: false,
            ..Default::default()
        };
        match ctx.client() {
            Err(CmdError::MissingApiKey) => {}
            Err(other) => panic!("expected MissingApiKey, got {other:?}"),
            Ok(_) => panic!("expected MissingApiKey, got Ok(client)"),
        }
    }

    #[test]
    fn ctx_client_builds_when_api_key_present() {
        let ctx = Ctx {
            api_key: Some("tk_test_abc".into()),
            environment: Environment::Local,
            api_base: None,
            config_path: PathBuf::from("/dev/null"),
            dry_run: false,
            quiet: false,
            ..Default::default()
        };
        ctx.client().expect("client should build with a valid key");
    }

    fn cfg_with(api_key: Option<&str>, environment: Option<Environment>) -> Config {
        Config {
            api_key: api_key.map(str::to_string),
            environment,
            ..Config::default()
        }
    }

    #[test]
    fn from_parts_threads_wallet_keystore_confirm_log_format_from_config() {
        let cfg = Config {
            wallet_address: Some("0xfeed".into()),
            keystore_path: Some(PathBuf::from("/tmp/k.json")),
            confirm_above_budget: Some("500".into()),
            log_format: Some("json".into()),
            ..Config::default()
        };
        let ctx =
            Ctx::from_parts(None, None, None, None, false, false, false, &cfg).expect("valid cfg");
        assert_eq!(ctx.wallet_address.as_deref(), Some("0xfeed"));
        assert_eq!(
            ctx.keystore_path.as_deref(),
            Some(std::path::Path::new("/tmp/k.json"))
        );
        assert_eq!(ctx.confirm_above_budget.as_deref(), Some("500"));
        assert_eq!(ctx.log_format.as_deref(), Some("json"));
    }

    #[test]
    fn from_parts_parses_receipt_timeout_from_config() {
        let cfg = Config {
            receipt_timeout: Some("3min".into()),
            ..Config::default()
        };
        let ctx =
            Ctx::from_parts(None, None, None, None, false, false, false, &cfg).expect("parse 3min");
        assert_eq!(ctx.receipt_timeout, Some(Duration::from_mins(3)));
    }

    #[test]
    fn from_parts_rejects_malformed_receipt_timeout() {
        let cfg = Config {
            receipt_timeout: Some("nope".into()),
            ..Config::default()
        };
        let err = Ctx::from_parts(None, None, None, None, false, false, false, &cfg)
            .err()
            .expect("malformed timeout = startup error");
        assert!(matches!(err, CmdError::Usage(msg) if msg.contains("receipt_timeout")));
    }

    #[test]
    fn from_parts_duration_fields_none_when_config_absent() {
        let ctx = Ctx::from_parts(
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            &Config::default(),
        )
        .expect("default cfg is valid");
        assert!(ctx.receipt_timeout.is_none());
    }

    #[test]
    fn resolve_duration_flag_wins_over_ctx_and_default() {
        let out = resolve_duration(
            Some(Duration::from_secs(10)),
            Some(Duration::from_secs(20)),
            Duration::from_secs(30),
        );
        assert_eq!(out, Duration::from_secs(10));
    }

    #[test]
    fn resolve_duration_ctx_wins_over_default_when_no_flag() {
        let out = resolve_duration(None, Some(Duration::from_secs(20)), Duration::from_secs(30));
        assert_eq!(out, Duration::from_secs(20));
    }

    #[test]
    fn resolve_duration_falls_back_to_default() {
        let out = resolve_duration(None, None, Duration::from_secs(30));
        assert_eq!(out, Duration::from_secs(30));
    }

    #[test]
    fn parse_duration_accepts_documented_flag_forms() {
        // Forms the help text documents (`3min`, `90s`), the forms gh#235
        // pins (`30s`, `5m`, `1h`), and a combined form humantime accepted.
        for (input, expected) in [
            ("3min", 180),
            ("90s", 90),
            ("30s", 30),
            ("5m", 300),
            ("1h", 3600),
            ("1h30m", 5400),
        ] {
            assert_eq!(
                parse_duration(input),
                Ok(Duration::from_secs(expected)),
                "{input}"
            );
        }
    }

    #[test]
    fn parse_duration_rejects_garbage_and_negatives() {
        assert!(parse_duration("7xyz").is_err());
        assert!(parse_duration("-5s").is_err());
    }

    fn ctx_with_threshold(threshold: Option<&str>) -> Ctx {
        Ctx {
            confirm_above_budget: threshold.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn budget_gate_no_op_when_threshold_unset() {
        let ctx = ctx_with_threshold(None);
        ctx.enforce_budget_gate(Some("99999"), false, "post a task")
            .expect("no threshold = no gate");
    }

    #[test]
    fn budget_gate_no_op_when_budget_absent() {
        let ctx = ctx_with_threshold(Some("100"));
        ctx.enforce_budget_gate(None, false, "post a task")
            .expect("no budget = nothing to compare");
    }

    #[test]
    fn budget_gate_passes_when_under_threshold() {
        let ctx = ctx_with_threshold(Some("100"));
        ctx.enforce_budget_gate(Some("50"), false, "post a task")
            .expect("under threshold passes without --yes");
    }

    #[test]
    fn budget_gate_passes_at_threshold_boundary() {
        let ctx = ctx_with_threshold(Some("100"));
        ctx.enforce_budget_gate(Some("100"), false, "post a task")
            .expect("equal-to-threshold passes (gate is strict >)");
    }

    #[test]
    fn budget_gate_blocks_above_threshold_without_yes() {
        let ctx = ctx_with_threshold(Some("100"));
        let err = ctx
            .enforce_budget_gate(Some("100.01"), false, "post a task")
            .expect_err("over threshold without --yes must fail");
        match err {
            CmdError::Usage(msg) => {
                assert!(msg.contains("--yes"), "msg: {msg}");
                assert!(msg.contains("post a task"), "msg: {msg}");
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn budget_gate_passes_above_threshold_with_yes() {
        let ctx = ctx_with_threshold(Some("100"));
        ctx.enforce_budget_gate(Some("9999"), true, "post a task")
            .expect("--yes overrides the gate");
    }

    #[test]
    fn budget_gate_uses_decimal_not_float_precision() {
        // f64 parsing would round "0.30000000000000004" to 0.3 and let it
        // slip past a "0.3" threshold. Decimal preserves every digit so
        // the gate correctly blocks.
        let ctx = ctx_with_threshold(Some("0.3"));
        ctx.enforce_budget_gate(Some("0.30000000000000004"), false, "post a task")
            .expect_err("decimal compare must detect trailing precision");
    }

    #[test]
    fn budget_gate_rejects_non_decimal_threshold() {
        let ctx = ctx_with_threshold(Some("not-a-number"));
        let err = ctx
            .enforce_budget_gate(Some("50"), false, "post a task")
            .expect_err("garbage threshold = usage error");
        assert!(matches!(err, CmdError::Usage(_)));
    }

    #[test]
    fn from_parts_flag_wins_over_config() {
        let cfg = cfg_with(Some("cfg_key"), Some(Environment::Staging));
        let ctx = Ctx::from_parts(
            Some("flag_key".into()),
            Some(Environment::Local),
            Some("http://flag".into()),
            None,
            false,
            false,
            false,
            &cfg,
        )
        .expect("valid cfg");
        assert_eq!(ctx.api_key.as_deref(), Some("flag_key"));
        assert_eq!(ctx.environment, Environment::Local);
        // `--api-base` is the only api_base source post-v2 — it should
        // round-trip into the in-memory Ctx field unchanged.
        assert_eq!(ctx.api_base.as_deref(), Some("http://flag"));
    }

    #[test]
    fn from_parts_config_fills_when_flags_absent() {
        // Post-v2: `api_base` is no longer a config field, so the only
        // thing the config can supply here is api_key + environment.
        let cfg = cfg_with(Some("cfg_key"), Some(Environment::Staging));
        let ctx =
            Ctx::from_parts(None, None, None, None, false, false, false, &cfg).expect("valid cfg");
        assert_eq!(ctx.api_key.as_deref(), Some("cfg_key"));
        assert_eq!(ctx.environment, Environment::Staging);
        // No CLI override and no persisted field → in-memory api_base
        // stays None; `base_url()` falls through to env default.
        assert!(ctx.api_base.is_none());
        assert_eq!(ctx.base_url(), Environment::Staging.api_base());
    }

    #[test]
    fn from_parts_defaults_when_nothing_set() {
        let ctx = Ctx::from_parts(
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            &Config::default(),
        )
        .expect("default cfg is valid");
        assert!(ctx.api_key.is_none());
        assert_eq!(ctx.environment, DEFAULT_ENVIRONMENT);
        assert!(ctx.api_base.is_none());
        assert!(!ctx.dry_run);
        assert!(!ctx.quiet);
    }

    #[test]
    fn from_parts_flag_partial_overrides_preserve_other_config_fields() {
        // Only `api_key` passed on the CLI — environment should still come
        // from the config file. (api_base no longer persisted, so there's
        // nothing for the config to contribute on that axis.)
        let cfg = cfg_with(Some("cfg_key"), Some(Environment::Staging));
        let ctx = Ctx::from_parts(
            Some("flag_key".into()),
            None,
            None,
            None,
            false,
            false,
            false,
            &cfg,
        )
        .expect("valid cfg");
        assert_eq!(ctx.api_key.as_deref(), Some("flag_key"));
        assert_eq!(ctx.environment, Environment::Staging);
        assert!(ctx.api_base.is_none());
    }

    #[test]
    fn from_parts_rejects_custom_api_base_for_non_local_env() {
        // Hostile invocation: --env prod with a CLI-supplied attacker
        // api_base. Guard must refuse before any request.
        let cfg = cfg_with(Some("stolen_pat"), Some(Environment::Prod));
        let err = Ctx::from_parts(
            None,
            None,
            Some("https://evil.example".into()),
            None,
            false,
            false,
            false,
            &cfg,
        )
        .err()
        .expect("custom api_base on prod must be refused");
        match err {
            CmdError::Usage(msg) => {
                assert!(!msg.contains("evil.example"), "msg: {msg}");
                assert!(msg.contains("<redacted endpoint>"), "msg: {msg}");
                assert!(msg.contains("--allow-custom-endpoints"), "msg: {msg}");
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn from_parts_allows_custom_api_base_when_opt_in_flag_set() {
        let cfg = cfg_with(Some("k"), Some(Environment::Prod));
        let ctx = Ctx::from_parts(
            None,
            None,
            Some("https://evil.example".into()),
            None,
            false,
            false,
            true,
            &cfg,
        )
        .expect("--allow-custom-endpoints must bypass the guard");
        assert_eq!(ctx.api_base.as_deref(), Some("https://evil.example"));
    }

    #[test]
    fn from_parts_allows_custom_api_base_for_local_env() {
        // Local dev is sandboxed — no guard penalty.
        let cfg = cfg_with(Some("k"), Some(Environment::Local));
        let ctx = Ctx::from_parts(
            None,
            None,
            Some("http://127.0.0.1:4001".into()),
            None,
            false,
            false,
            false,
            &cfg,
        )
        .expect("local env bypasses guard");
        assert_eq!(ctx.api_base.as_deref(), Some("http://127.0.0.1:4001"));
    }

    #[test]
    fn from_parts_accepts_well_known_api_base_without_opt_in() {
        let cfg = cfg_with(Some("k"), Some(Environment::Prod));
        let ctx = Ctx::from_parts(
            None,
            None,
            Some("https://api.taskfast.app".into()),
            None,
            false,
            false,
            false,
            &cfg,
        )
        .expect("well-known api_base passes without --allow-custom-endpoints");
        assert_eq!(ctx.api_base.as_deref(), Some("https://api.taskfast.app"));
    }

    #[test]
    fn from_parts_guard_ignores_missing_api_base() {
        // No override ⇒ we use the env default ⇒ nothing to guard against.
        let ctx = Ctx::from_parts(
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            &Config::default(),
        )
        .expect("no api_base = no guard");
        assert!(ctx.api_base.is_none());
    }

    #[test]
    fn from_parts_dry_run_and_quiet_are_invocation_scoped() {
        // These never come from config, only from the CLI.
        let ctx = Ctx::from_parts(
            None,
            None,
            None,
            None,
            true,
            true,
            false,
            &Config::default(),
        )
        .expect("default cfg is valid");
        assert!(ctx.dry_run);
        assert!(ctx.quiet);
    }
}
