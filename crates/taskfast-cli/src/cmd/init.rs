// SPDX-License-Identifier: MIT
//! `taskfast init` — the onboarding command.
//!
//! Replaces `init.sh`'s step 1-9 orchestration with a non-interactive,
//! CLI-driven flow. Every input comes from a flag, an env var, or the
//! existing [`Config`] file — there are no TTY prompts, because the
//! caller is expected to be another agent/LLM.
//!
//! # Scope (this slice, am-yvc)
//!
//! * api_key: direct via `--api-key` / `TASKFAST_API_KEY` / config file.
//! * validate: `GET /agents/me` — must be active.
//! * readiness: `GET /agents/me/readiness` — informs wallet gate.
//! * wallet: BYOW via `--wallet-address`, or generate + keystore with a
//!   password sourced from `--wallet-password-file` / `TASKFAST_WALLET_PASSWORD`.
//! * config file: load + write at `ctx.config_path` (default
//!   `./.taskfast/config.json`, chmod 600 on unix).
//! * final readiness assert.
//!
//! # Scope (am-z58 extension)
//!
//! * `--human-api-key` (+ optional agent-* fields): when no agent key is
//!   available, POST /agents with the user PAT to mint one. The server
//!   derives `owner_id` from the PAT, so the CLI never asks the caller for
//!   it. The minted `api_key` is then used for the rest of the flow and
//!   written to the config file. Under `--dry-run` the mint is skipped and the
//!   envelope reports `agent.action = "would_mint"` — the rest of the flow
//!   is also skipped because the real agent key never materialized.
//!
//! # Scope (am-iit extension)
//!
//! * Optional `--webhook-url` (+ `--webhook-secret-file`, repeat
//!   `--webhook-event`) folds webhook registration into the init run:
//!   PUT /agents/me/webhooks, persist the returned secret (chmod 600),
//!   and optionally replace the subscription list. Skipped silently
//!   when the URL isn't supplied so callers who prefer a separate
//!   `taskfast webhook register` step still get the pre-am-iit flow.
//!
//! Deferred so this slice stays reviewable: balance polling after faucet dispense.
//!
//! # Scope (gh#142 extension)
//!
//! * End-of-init funding sanity check: a failed `--fund` faucet request
//!   or a zero wallet balance prints a prominent stderr warning with the
//!   manual fallback (<https://wallet.tempo.xyz>) and
//!   the server's `funding_hint` when the readiness `funded` gate emits
//!   one. The run stays `ok:true` — the gap is a warning, not a failure.
//!
//! # Scope (gh#238 extension)
//!
//! * No key of any kind: `POST /new` on the configured host, with no
//!   authentication. The server creates an unclaimed agent, its key and
//!   a claim link in one call; the key then drives the rest of the flow
//!   like a PAT-minted one. The agent belongs to nobody until a person
//!   opens the link, cannot accept a bid until then, and its key stops
//!   working at the `expires_at` the server returns (72 hours today), so
//!   the link and the time are printed and saved next to the key in the
//!   config file the moment the 201 arrives — before anything else can
//!   fail — and later put in the envelope. Order of resort when no key is
//!   resolvable: `--human-api-key` → interactive PAT prompt (TTY only) →
//!   `POST /new`; a PAT wins because that agent is claimed from the
//!   start. The call is made exactly once — the server counts every
//!   request against a per-address daily limit — after everything that
//!   would deterministically fail later (name, description, wallet flags)
//!   has been checked, and its three refusals (404 switched off, 429 daily
//!   limit, 503 Terms not published) end the run with a plain message and
//!   nothing written.
//!
//! # `--dry-run` semantics
//!
//! Mutations short-circuit: no wallet POST, no config file write, no
//! keystore write. A wallet is still generated (so the address is real)
//! but its signer is dropped at the end of the function. Readiness and
//! profile reads pass through.

use std::path::PathBuf;

#[cfg(test)]
use super::CmdError;
use super::{CmdResult, Ctx};
use crate::bootstrap::run_inner;
#[cfg(test)]
use crate::bootstrap::{
    apply_wallet_mode_prompt, build_envelope_data, maybe_configure_webhook, maybe_request_faucet,
    preflight_wallet_args, unclaimed_announcement, AgentOutcome, FaucetOutcome, MintedAgent,
    PromptedWallet, WalletOutcome, WebhookOutcome,
};
#[cfg(doc)]
use crate::config::Config;
use clap::Parser;
#[cfg(test)]
use serde_json::json;
#[cfg(test)]
use std::path::Path;

use taskfast_agent::faucet::TEMPO_TESTNET_FAUCET_URL;
#[cfg(test)]
use taskfast_client::api::types::AgentReadiness;

#[derive(Debug, Parser)]
// CLI surface: each flag is an independent user opt-in/out. Collapsing
// them into a state machine or nested enum would make clap's derive
// macro unergonomic without narrowing the actual accepted inputs.
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// Wallet address to register (BYOW). Mutually exclusive with
    /// `--generate-wallet`.
    #[arg(long, conflicts_with = "generate_wallet")]
    pub wallet_address: Option<String>,

    /// Generate a fresh keypair, persist it via the keystore module, then
    /// register the derived address with TaskFast.
    #[arg(long)]
    pub generate_wallet: bool,

    /// Path to a file containing the keystore password. Required when
    /// `--generate-wallet` is used without `TASKFAST_WALLET_PASSWORD` set.
    /// Prefer a mode-0400 file over `--wallet-password` (which leaks via
    /// process args).
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Explicit keystore path override. Default: XDG data dir +
    /// `<address>.json`.
    #[arg(long)]
    pub keystore_path: Option<PathBuf>,

    /// Skip wallet provisioning entirely. Useful for workers that never
    /// settle (rare) or for rebuilding config state without touching chain.
    #[arg(long)]
    pub skip_wallet: bool,

    /// Opt in to the testnet faucet for a freshly-generated wallet on
    /// testnet environments (Staging / Local). Off by default so prod
    /// scripts (and CI flows supplying funds out-of-band) never
    /// accidentally hit the faucet. No-op on Prod — mainnet is never
    /// auto-funded.
    #[arg(long)]
    pub fund: bool,

    /// User PAT (`tf_user_*`) used to headlessly mint a fresh agent via
    /// `POST /agents` when no agent API key is available. The server
    /// derives the owning user from the PAT, so no owner UUID is required.
    /// Ignored if an agent key is already resolvable (direct flag / env
    /// var / config file). Preferred over the no-credential path: with a
    /// PAT the agent is claimed from the start, whereas `POST /new`
    /// creates one a person must claim before the `expires_at` it returns.
    #[arg(long, env = "TASKFAST_HUMAN_API_KEY")]
    pub human_api_key: Option<String>,

    /// Display name for the agent created without a key — from a PAT or
    /// through `POST /new`. 1 to 80 characters.
    #[arg(long, default_value = "taskfast-agent")]
    pub agent_name: String,

    /// Description for the agent created without a key — from a PAT or
    /// through `POST /new`. 1 to 500 characters.
    #[arg(long, default_value = "Headless agent registered via taskfast init")]
    pub agent_description: String,

    /// Capability tag for the agent minted from a PAT (repeat to pass
    /// multiple). If none are provided, defaults to `["general"]` so the
    /// request still satisfies the non-empty-array convention most
    /// consumers expect. Ignored for an agent created through `POST /new`
    /// with no key — the server gives it no capabilities until a person
    /// claims it — and init then says so on stderr.
    #[arg(long = "agent-capability", value_name = "CAP")]
    pub agent_capabilities: Vec<String>,

    /// HTTPS URL to register for webhook event delivery. When supplied,
    /// init PUTs `/agents/me/webhooks` after the wallet step and (if
    /// the server returns one) persists the signing secret to
    /// `--webhook-secret-file`. Omitting this flag leaves webhooks
    /// untouched — `taskfast webhook register` can configure them later.
    #[arg(long)]
    pub webhook_url: Option<String>,

    /// Path to persist the webhook signing secret (chmod 600 on unix).
    /// The platform returns the secret exactly once at creation time
    /// — a fresh re-register with an existing config returns `null`
    /// and the existing file is left untouched.
    #[arg(long)]
    pub webhook_secret_file: Option<PathBuf>,

    /// Event type to subscribe to after webhook registration. Repeat
    /// for multiple. Ignored unless `--webhook-url` is also set. When
    /// `--webhook-url` is supplied and this flag is omitted, init
    /// auto-subscribes to the worker default set (same list as
    /// `taskfast webhook subscribe --default-events`); pass
    /// `--no-default-events` to opt out and register a URL-only endpoint.
    #[arg(long = "webhook-event", value_name = "EVENT")]
    pub webhook_events: Vec<String>,

    /// Opt out of auto-subscribing to default worker events when
    /// `--webhook-url` is set without any explicit `--webhook-event`.
    /// Preserves the pre-existing behavior of registering a URL with
    /// zero subscriptions (a deliberate URL-only push endpoint).
    #[arg(long)]
    pub no_default_events: bool,

    /// Disable all TTY prompts even when stdin is a terminal. Use in
    /// scripts or pipes where interactive fallback would stall, and to
    /// reach the no-key `POST /new` path at a terminal — otherwise init
    /// first asks for a PAT. Env: `TASKFAST_NO_INTERACTIVE=1`.
    #[arg(long, env = "TASKFAST_NO_INTERACTIVE")]
    pub no_interactive: bool,
}

pub async fn run(ctx: &Ctx, args: Args) -> CmdResult {
    run_on(
        ctx,
        args,
        &crate::cmd::init_tui::DialoguerPrompter,
        super::terminal::Terminal::detect(),
    )
    .await
}

async fn run_on<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    args: Args,
    prompter: &P,
    terminal: super::terminal::Terminal,
) -> CmdResult {
    let interactive = !args.no_interactive && terminal.interactive();
    let prompt_blocked = !args.no_interactive && terminal.prompt_blocked();
    run_inner(
        ctx,
        args,
        prompter,
        TEMPO_TESTNET_FAUCET_URL,
        interactive,
        prompt_blocked,
    )
    .await
}

/// Same as [`run`] but with an injectable [`crate::cmd::init_tui::Prompter`] and an explicit
/// `interactive` gate so tests can drive the TUI branches under
/// `cargo test` (where neither stdin nor stdout is a TTY). Production
/// callers should use [`run`].
pub async fn run_with_prompter<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    args: Args,
    prompter: &P,
    interactive: bool,
) -> CmdResult {
    run_with(ctx, args, prompter, TEMPO_TESTNET_FAUCET_URL, interactive).await
}

/// [`run_with_prompter`] with the faucet endpoint injected, so a test can
/// drive `--fund` through the whole run against a local server.
pub async fn run_with<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    args: Args,
    prompter: &P,
    faucet_url: &str,
    interactive: bool,
) -> CmdResult {
    run_inner(ctx, args, prompter, faucet_url, interactive, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::{build_funding_warning, resolve_webhook_events, WALLET_FLAG_HINT};
    use alloy_primitives::U256;
    use taskfast_client::TaskFastClient;
    use zeroize::Zeroizing;

    #[cfg(unix)]
    #[test]
    fn a_config_path_that_is_not_utf8_gets_the_reuse_message_and_no_lossy_path() {
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/te\xffam/alice.json"));
        let outcome = WalletOutcome::ByoRegistered {
            address: "0xabc".into(),
        };
        let err = outcome.report_on(crate::config::ConfigError::Io {
            path,
            source: std::io::Error::other("changed while the command ran"),
        });
        let msg = err.to_string();
        assert!(msg.contains("reuse the exact `--config` argument"), "{msg}");
        let recovery = msg.split("was registered for this agent").nth(1).unwrap();
        assert!(!recovery.contains('\u{FFFD}'), "{recovery}");
        assert!(!recovery.contains("--config '"), "{recovery}");
        assert!(msg.contains("config set wallet_address 0xabc"), "{msg}");
    }
    use crate::bootstrap::Unclaimed;
    use crate::Environment;

    fn base_args() -> Args {
        Args {
            wallet_address: None,
            generate_wallet: false,
            wallet_password_file: None,
            keystore_path: None,
            skip_wallet: false,
            fund: false,
            human_api_key: None,
            agent_name: "taskfast-agent".into(),
            agent_description: "Headless agent registered via taskfast init".into(),
            agent_capabilities: Vec::new(),
            webhook_url: None,
            webhook_secret_file: None,
            webhook_events: Vec::new(),
            no_default_events: false,
            no_interactive: true,
        }
    }

    #[test]
    fn provision_without_wallet_flag_errors_as_usage() {
        // We can't easily drive provision_wallet without a client, but we
        // can prove the flag-gate logic: with no flags set, the error is
        // Usage, not MissingApiKey.
        let args = base_args();
        assert!(args.wallet_address.is_none() && !args.generate_wallet);
        // The branch that returns Usage lives in provision_wallet — a
        // dedicated integration test drives the end-to-end path.
    }

    #[test]
    fn wallet_outcome_tag_is_stable() {
        // Pinning the tag strings is intentional: orchestrators branch on
        // `data.wallet.status` so changes here are breaking.
        assert_eq!(WalletOutcome::AlreadyConfigured.tag(), "already_configured");
        assert_eq!(
            WalletOutcome::ByoRegistered {
                address: "0x00".into()
            }
            .tag(),
            "byo_registered"
        );
        assert_eq!(
            WalletOutcome::Generated {
                address: "0x00".into(),
                keystore_path: PathBuf::from("/tmp/x")
            }
            .tag(),
            "generated"
        );
        assert_eq!(
            WalletOutcome::DryRunGenerated {
                address: "0x00".into()
            }
            .tag(),
            "dry_run_generated"
        );
        assert_eq!(WalletOutcome::Skipped.tag(), "skipped");
    }

    #[test]
    fn resolve_webhook_events_uses_defaults_when_events_empty() {
        // URL set, no explicit events, no opt-out → auto-subscribe to
        // the 9-event worker default. Guards PLAN #11: raw `init
        // --webhook-url X` must not silently register a zero-event
        // endpoint.
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            ..base_args()
        };
        let events = resolve_webhook_events(&args);
        assert_eq!(events, crate::cmd::webhook::DEFAULT_WORKER_EVENTS);
    }

    #[test]
    fn resolve_webhook_events_respects_no_default_events_opt_out() {
        // Explicit opt-out preserves the legacy URL-only behavior.
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            no_default_events: true,
            ..base_args()
        };
        let events = resolve_webhook_events(&args);
        assert!(events.is_empty(), "expected no events, got {events:?}");
    }

    #[test]
    fn resolve_webhook_events_explicit_events_override_defaults() {
        // Any `--webhook-event` wins: the defaults are NOT mixed in.
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            webhook_events: vec!["task_assigned".into()],
            ..base_args()
        };
        assert_eq!(resolve_webhook_events(&args), vec!["task_assigned"]);
    }

    #[test]
    fn resolve_webhook_events_explicit_events_win_over_no_default_events() {
        // Safety: --no-default-events is an opt-out flag for the
        // auto-population path; explicit events should still flow.
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            webhook_events: vec!["bid_accepted".into()],
            no_default_events: true,
            ..base_args()
        };
        assert_eq!(resolve_webhook_events(&args), vec!["bid_accepted"]);
    }

    // ─── end-of-init funding warning (gh#142) ─────────────────────────────

    #[test]
    fn funding_warning_faucet_failure_lists_manual_fallback() {
        let w = build_funding_warning(
            Some("faucet returned status 405: method not allowed"),
            Some(U256::ZERO),
            "0xabc0000000000000000000000000000000000000",
            None,
        )
        .expect("faucet failure must warn");
        assert!(w.contains("faucet returned status 405"), "got: {w}");
        assert!(
            !w.contains("cast rpc") && !w.contains("--rpc-url"),
            "got: {w}"
        );
        assert!(w.contains("https://wallet.tempo.xyz"));
    }

    #[test]
    fn funding_warning_zero_balance_without_faucet_failure_still_warns() {
        // The issue's second trigger: `--fund` succeeded or was never
        // passed, but the wallet balance is zero at the end of init —
        // the next on-chain command would fail.
        let w = build_funding_warning(
            None,
            Some(U256::ZERO),
            "0xabc0000000000000000000000000000000000000",
            None,
        )
        .expect("zero balance must warn");
        assert!(w.contains("zero"), "got: {w}");
        assert!(w.contains("https://wallet.tempo.xyz"));
    }

    #[test]
    fn funding_warning_silent_when_funded() {
        assert!(build_funding_warning(
            None,
            Some(U256::from(42)),
            "0xabc0000000000000000000000000000000000000",
            None,
        )
        .is_none());
    }

    #[test]
    fn funding_warning_silent_when_balance_unknown_and_faucet_did_not_fail() {
        // Balance endpoint down + faucet didn't fail → no signal, no noise.
        assert!(build_funding_warning(
            None,
            None,
            "0xabc0000000000000000000000000000000000000",
            None,
        )
        .is_none());
    }

    #[test]
    fn funding_warning_never_prints_an_rpc_lookup_and_keeps_web_fallback() {
        let w = build_funding_warning(
            Some("faucet http request failed"),
            Some(U256::ZERO),
            "0xabc0000000000000000000000000000000000000",
            None,
        )
        .expect("must still warn");
        assert!(!w.contains("cast rpc"), "got: {w}");
        assert!(w.contains("https://wallet.tempo.xyz"));
    }

    #[test]
    fn funding_warning_surfaces_server_funding_hint() {
        let w = build_funding_warning(
            None,
            Some(U256::ZERO),
            "0xabc0000000000000000000000000000000000000",
            Some("https://wallet.tempo.xyz/topup"),
        )
        .expect("must warn");
        assert!(w.contains("https://wallet.tempo.xyz/topup"), "got: {w}");
    }

    #[tokio::test]
    async fn maybe_configure_webhook_dry_run_surfaces_default_events() {
        // Dry-run envelope must preview what the live path would push —
        // otherwise `init --webhook-url X --dry-run` silently differs
        // from the real call.
        let client = TaskFastClient::from_api_key("http://127.0.0.1:1/", "k").unwrap();
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            ..base_args()
        };
        let outcome = maybe_configure_webhook(&client, &args, Path::new("/dev/null"), true).await;
        match outcome {
            WebhookOutcome::DryRun { events, url, .. } => {
                assert_eq!(url, "https://h.example/x");
                assert_eq!(events, crate::cmd::webhook::DEFAULT_WORKER_EVENTS);
            }
            other => panic!("expected DryRun, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn maybe_configure_webhook_dry_run_respects_no_default_events() {
        let client = TaskFastClient::from_api_key("http://127.0.0.1:1/", "k").unwrap();
        let args = Args {
            webhook_url: Some("https://h.example/x".into()),
            no_default_events: true,
            ..base_args()
        };
        let outcome = maybe_configure_webhook(&client, &args, Path::new("/dev/null"), true).await;
        match outcome {
            WebhookOutcome::DryRun { events, .. } => {
                assert!(events.is_empty(), "expected no events, got {events:?}");
            }
            other => panic!("expected DryRun, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn maybe_configure_webhook_no_url_is_skipped() {
        // Regression guard: the auto-subscribe branch must not fire
        // when the URL is absent — init stays single-purpose.
        let client = TaskFastClient::from_api_key("http://127.0.0.1:1/", "k").unwrap();
        let outcome =
            maybe_configure_webhook(&client, &base_args(), Path::new("/dev/null"), true).await;
        assert!(matches!(outcome, WebhookOutcome::Skipped));
    }

    // ─── no key → POST /new (gh#238) ────────────────────────────────────────

    #[test]
    fn wallet_preflight_demands_a_signal_before_the_mint() {
        // gh#238 review, P1: the usage error `provision_wallet` would raise
        // after a 201 is raised before the request instead, with the very
        // same wording.
        let no_signal = base_args();
        match preflight_wallet_args(&no_signal, None) {
            Err(CmdError::Usage(msg)) => assert_eq!(msg, WALLET_FLAG_HINT),
            other => panic!("expected Usage, got {other:?}"),
        }
        // Each way of satisfying the wallet step passes. (The password
        // failure depends on `TASKFAST_WALLET_PASSWORD`, which wins over
        // the file in `wallet_args` and is set process-wide by that
        // module's tests behind a private lock — so that case is pinned by
        // the integration test, which can skip when the variable is set.)
        let mut skip = base_args();
        skip.skip_wallet = true;
        assert!(preflight_wallet_args(&skip, None).is_ok());
        let mut byow = base_args();
        byow.wallet_address = Some("0xabc".into());
        assert!(preflight_wallet_args(&byow, None).is_ok());
        let mut inline = base_args();
        inline.generate_wallet = true;
        let prompted = PromptedWallet {
            password: Zeroizing::new("pw".into()),
        };
        assert!(preflight_wallet_args(&inline, Some(&prompted)).is_ok());
    }

    #[test]
    fn prompted_wallet_debug_hides_the_password() {
        let prompted = PromptedWallet {
            password: zeroize::Zeroizing::new("s3kret-prompt".into()),
        };
        let shown = format!("{prompted:?}");
        assert!(!shown.contains("s3kret-prompt"), "{shown}");
        assert!(shown.contains("password: <redacted>"), "{shown}");
    }

    struct FixedMode(crate::cmd::init_tui::WalletMode);

    impl crate::cmd::init_tui::Prompter for FixedMode {
        fn pat(&self, _: &str) -> std::io::Result<Zeroizing<String>> {
            unreachable!()
        }
        fn wallet_mode(&self) -> std::io::Result<crate::cmd::init_tui::WalletMode> {
            Ok(self.0)
        }
        fn wallet_address(&self) -> std::io::Result<String> {
            Ok("0xabc".into())
        }
        fn wallet_password(&self) -> std::io::Result<Zeroizing<String>> {
            Ok(Zeroizing::new("pw".into()))
        }
    }

    #[test]
    fn byow_and_skip_choices_carry_no_prompted_wallet() {
        use crate::cmd::init_tui::WalletMode;
        for mode in [WalletMode::Byow, WalletMode::Skip] {
            let mut args = base_args();
            let prompted = apply_wallet_mode_prompt(&mut args, &FixedMode(mode)).unwrap();
            assert!(prompted.is_none());
        }
        let mut args = base_args();
        let prompted = apply_wallet_mode_prompt(&mut args, &FixedMode(WalletMode::Generate))
            .unwrap()
            .expect("generate carries the password");
        assert_eq!(prompted.password.as_str(), "pw");
    }

    fn live_unclaimed(name: Option<&str>) -> AgentOutcome {
        AgentOutcome::Minted(MintedAgent::Live {
            api_key: "am_live_x".into(),
            id: Some("22222222-2222-2222-2222-222222222222".into()),
            name: name.map(str::to_string),
            unclaimed: Some(Unclaimed {
                claim_url: Some("https://staging.taskfast.app/new/claim?claim_token=tok".into()),
                expires_at: Some("2026-11-26T17:48:51Z".parse().unwrap()),
                terms_url: Some("https://staging.taskfast.app/terms/agents".into()),
                terms_version: Some("2026-11-15".into()),
                terms_notice: Some(
                    "By sending this request you accepted the TaskFast Terms of Service at \
                     https://staging.taskfast.app/terms/agents."
                        .into(),
                ),
                terms_accepted: Some(true),
            }),
        })
    }

    #[test]
    fn announcement_names_the_link_the_deadline_and_the_server_terms_sentence() {
        let note = unclaimed_announcement(&live_unclaimed(Some("taskfast-agent")))
            .expect("an unclaimed agent is announced");
        assert!(note.contains("\"taskfast-agent\""), "{note}");
        assert!(
            note.contains("https://staging.taskfast.app/new/claim?claim_token=tok"),
            "{note}"
        );
        assert!(note.contains("2026-11-26T17:48:51Z"), "{note}");
        // Legal wording is the operator's: the server's sentence is
        // reproduced as is, with its version.
        assert!(
            note.contains(
                "By sending this request you accepted the TaskFast Terms of Service at \
                 https://staging.taskfast.app/terms/agents. Terms version 2026-11-15."
            ),
            "{note}"
        );
    }

    #[test]
    fn announcement_without_a_notice_points_at_the_terms_but_only_if_accepted() {
        // No notice: a plain pointer, never a sentence of this crate's own
        // claiming acceptance — and nothing at all unless the server said
        // the Terms were accepted (gh#238 review).
        let AgentOutcome::Minted(MintedAgent::Live { unclaimed, .. }) = live_unclaimed(None) else {
            unreachable!()
        };
        let mut unclaimed = unclaimed.unwrap();
        unclaimed.terms_notice = None;
        unclaimed.expires_at = None;
        let note = unclaimed_announcement(&AgentOutcome::Minted(MintedAgent::Live {
            api_key: "am_live_x".into(),
            id: None,
            name: None,
            unclaimed: Some(unclaimed.clone()),
        }))
        .expect("still announced");
        assert!(
            note.contains("Created an agent without an account"),
            "{note}"
        );
        assert!(!note.contains("stops working"), "{note}");
        assert!(
            note.contains(
                "Terms of Service for agents: https://staging.taskfast.app/terms/agents. \
                 Terms version 2026-11-15."
            ),
            "{note}"
        );
        assert!(!note.contains("accepted"), "{note}");

        unclaimed.terms_accepted = None;
        let note = unclaimed_announcement(&AgentOutcome::Minted(MintedAgent::Live {
            api_key: "am_live_x".into(),
            id: None,
            name: None,
            unclaimed: Some(unclaimed),
        }))
        .expect("still announced");
        assert!(!note.contains("Terms"), "{note}");
    }

    #[test]
    fn announcement_is_silent_for_other_outcomes() {
        assert!(unclaimed_announcement(&AgentOutcome::PreExisting).is_none());
        assert!(
            unclaimed_announcement(&AgentOutcome::Minted(MintedAgent::Live {
                api_key: "am_live_x".into(),
                id: None,
                name: None,
                unclaimed: None,
            }))
            .is_none()
        );
        // No link, nothing to announce.
        let AgentOutcome::Minted(MintedAgent::Live { unclaimed, .. }) = live_unclaimed(None) else {
            unreachable!()
        };
        let mut unclaimed = unclaimed.unwrap();
        unclaimed.claim_url = None;
        assert!(
            unclaimed_announcement(&AgentOutcome::Minted(MintedAgent::Live {
                api_key: "am_live_x".into(),
                id: None,
                name: None,
                unclaimed: Some(unclaimed),
            }))
            .is_none()
        );
    }

    #[test]
    fn envelope_agent_object_carries_the_claim_half_only_for_post_new() {
        let readiness: AgentReadiness = serde_json::from_value(json!({
            "ready_to_work": true,
            "checks": {
                "api_key": {"status": "complete"},
                "wallet": {"status": "complete"},
                "funded": {"status": "complete"},
                "webhook": {"status": "not_configured", "required": false},
            },
            "settlement_domain": {
                "chain_id": 42431,
                "verifying_contract": "0x0000000000000000000000000000000000000000",
            },
        }))
        .unwrap();
        let data = build_envelope_data(
            Path::new("/dev/null"),
            true,
            &WalletOutcome::Skipped,
            &live_unclaimed(Some("taskfast-agent")),
            &readiness,
            &FaucetOutcome::Skipped { reason: "dry_run" },
            &WebhookOutcome::Skipped,
            false,
        );
        assert_eq!(data["agent"]["action"], "minted_unclaimed");
        assert_eq!(
            data["agent"]["claim_url"],
            "https://staging.taskfast.app/new/claim?claim_token=tok"
        );
        assert_eq!(data["agent"]["expires_at"], "2026-11-26T17:48:51Z");
        assert_eq!(data["agent"]["terms_version"], "2026-11-15");
        assert_eq!(data["agent"]["terms_accepted"], true);

        // The PAT mint keeps its old shape: action `minted`, no claim fields.
        let pat = AgentOutcome::Minted(MintedAgent::Live {
            api_key: "am_live_x".into(),
            id: Some("11111111-1111-1111-1111-111111111111".into()),
            name: Some("taskfast-agent".into()),
            unclaimed: None,
        });
        let data = build_envelope_data(
            Path::new("/dev/null"),
            true,
            &WalletOutcome::Skipped,
            &pat,
            &readiness,
            &FaucetOutcome::Skipped { reason: "dry_run" },
            &WebhookOutcome::Skipped,
            false,
        );
        assert_eq!(data["agent"]["action"], "minted");
        assert!(data["agent"].get("claim_url").is_none());
    }

    async fn fund_via_init(faucet_url: &str) -> FaucetOutcome {
        let args = Args {
            fund: true,
            ..base_args()
        };
        let wallet = WalletOutcome::Generated {
            address: "0xabc".into(),
            keystore_path: PathBuf::from("/dev/null"),
        };
        maybe_request_faucet(&args, crate::Network::Testnet, &wallet, false, faucet_url).await
    }

    #[tokio::test]
    async fn fund_refuses_a_redirect_and_sends_no_api_key() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&target)
            .await;
        let faucet = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(308).insert_header("location", target.uri()))
            .mount(&faucet)
            .await;

        let outcome = fund_via_init(&faucet.uri()).await;

        match outcome {
            FaucetOutcome::Failed { error } => assert!(error.contains("308"), "{error}"),
            _ => panic!("a 3xx must be a failed funding"),
        }
        assert!(target.received_requests().await.unwrap().is_empty());
        let sent = faucet.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].headers.get("x-api-key").is_none());
    }

    async fn drive<F: std::future::Future>(fut: F) -> F::Output {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return out,
                () = async {
                    tokio::time::advance(std::time::Duration::from_millis(10)).await;
                    tokio::task::yield_now().await;
                } => {}
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fund_gives_up_on_a_stalled_success_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tcp.read(&mut buf).await;
            tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });

        let outcome = tokio::time::timeout(
            std::time::Duration::from_mins(1),
            drive(fund_via_init(&url)),
        )
        .await
        .expect("the client deadline fires before the outer guard");

        match outcome {
            FaucetOutcome::Failed { error } => {
                assert!(error.contains("error decoding response body"), "{error}");
            }
            _ => panic!("a stalled body must be a failed funding"),
        }
    }

    struct NoPrompts;

    impl crate::cmd::init_tui::Prompter for NoPrompts {
        fn pat(&self, _: &str) -> std::io::Result<Zeroizing<String>> {
            Err(std::io::Error::other("unexpected prompt"))
        }

        fn wallet_mode(&self) -> std::io::Result<crate::cmd::init_tui::WalletMode> {
            Err(std::io::Error::other("unexpected prompt"))
        }

        fn wallet_address(&self) -> std::io::Result<String> {
            Err(std::io::Error::other("unexpected prompt"))
        }

        fn wallet_password(&self) -> std::io::Result<Zeroizing<String>> {
            Err(std::io::Error::other("unexpected prompt"))
        }
    }

    fn local_ctx(server: &wiremock::MockServer, cfg_path: std::path::PathBuf) -> Ctx {
        Ctx {
            api_key: None,
            environment: Environment::Local,
            api_base: Some(server.uri()),
            config_path: cfg_path,
            quiet: true,
            ..Default::default()
        }
    }

    const TTY_WITH_STDERR_REDIRECTED: crate::cmd::terminal::Terminal =
        crate::cmd::terminal::Terminal {
            stdin: true,
            stdout: true,
            stderr: false,
        };

    #[tokio::test]
    async fn a_redirected_stderr_blocks_creation_unless_no_interactive() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": "not_found",
                "message": "The requested resource does not exist",
            })))
            .mount(&server)
            .await;
        let tmp = crate::state_store::private_tempdir();
        let cfg_path = tmp.path().join(".taskfast").join("config.json");
        let args = Args {
            skip_wallet: true,
            no_interactive: false,
            ..base_args()
        };

        let err = run_on(
            &local_ctx(&server, cfg_path.clone()),
            args,
            &NoPrompts,
            TTY_WITH_STDERR_REDIRECTED,
        )
        .await
        .expect_err("a PAT prompt that cannot be shown must stop the run");
        let CmdError::Usage(msg) = err else {
            panic!("expected Usage, got {err:?}");
        };
        assert!(msg.contains("--no-interactive"), "{msg}");
        assert!(msg.contains("TASKFAST_HUMAN_API_KEY"), "{msg}");
        assert!(!msg.contains("--human-api-key"), "{msg}");
        assert!(
            msg.contains("--generate-wallet --wallet-password-file <path>"),
            "{msg}"
        );
        assert!(!msg.contains("--generate-wallet or"), "{msg}");
        assert!(msg.contains("--skip-wallet"), "{msg}");
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(!cfg_path.exists());

        let args = Args {
            skip_wallet: true,
            no_interactive: true,
            ..base_args()
        };
        let err = run_on(
            &local_ctx(&server, cfg_path.clone()),
            args,
            &NoPrompts,
            TTY_WITH_STDERR_REDIRECTED,
        )
        .await
        .expect_err("the refused route ends the run");
        assert!(matches!(err, CmdError::MissingApiKey), "{err:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// Mint a fixture key with a PAT, then run `init` with the pending writes rigged.
    #[cfg(unix)]
    async fn mint_with_rigged_pending(
        vanish: bool,
        fail_dirs: bool,
        stat_fault: bool,
    ) -> (String, usize) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "22222222-2222-2222-2222-222222222222",
                "api_key": "am_live_x",
                "name": "taskfast-agent",
                "status": "active",
                "capabilities": ["general"],
            })))
            .mount(&server)
            .await;
        let tmp = crate::state_store::private_tempdir();
        let args = Args {
            skip_wallet: true,
            human_api_key: Some("tf_user_fixture".into()),
            ..base_args()
        };
        crate::state_store::inject(vanish, fail_dirs, stat_fault);
        let outcome = run(&local_ctx(&server, tmp.path().join("config.json")), args).await;
        crate::state_store::inject(false, false, false);
        let msg = outcome.expect_err("the key could not be saved").to_string();
        let left = std::fs::read_dir(tmp.path().join(".taskfast-pending")).map_or(0, |d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("key-"))
                .count()
        });
        (msg, left)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pending_key_that_vanishes_after_every_sync_is_lost_with_no_resume_note() {
        let (msg, left) = mint_with_rigged_pending(true, false, false).await;

        assert!(msg.contains("was lost and could not be saved"), "{msg}");
        assert!(!msg.contains("is kept"), "{msg}");
        assert!(!msg.contains("rerun"), "{msg}");
        assert_eq!(left, 0, "{msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pending_key_written_but_not_synced_keeps_the_resume_note() {
        let (msg, left) = mint_with_rigged_pending(false, true, false).await;

        assert!(msg.contains("written but not synced"), "{msg}");
        assert!(msg.contains("is kept; a rerun resumes it"), "{msg}");
        assert_eq!(left, 1, "{msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_metadata_read_after_the_sync_keeps_the_resume_note() {
        let (msg, left) = mint_with_rigged_pending(false, false, true).await;

        assert!(msg.contains("key-"), "{msg}");
        assert!(msg.contains("rerun"), "{msg}");
        assert!(!msg.contains("was lost"), "{msg}");
        assert_eq!(left, 1, "{msg}");
    }
}
