// SPDX-License-Identifier: MIT
//! `taskfast` binary entry point.
//!
//! Global flag parsing + dispatch to [`cmd`] modules. Every subcommand
//! returns `Result<Envelope, CmdError>`; we print the envelope (unless
//! `--quiet`) and exit with the matching code from [`exit::ExitCode`].

// TODO: tighten doc coverage on public items + remove this allow.
#![allow(missing_docs)]

use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use taskfast_cli::{
    cmd,
    config::{Config, ProtectedSettingsRefused},
    exit, trace, Envelope, Environment,
};

const EXPECTED_SETTINGS_ENV: &str = "TASKFAST_EXPECTED_SETTINGS";

/// `--log-format` selector. `Text` is the human-friendly default for
/// interactive use; `Json` emits `tracing_subscriber::fmt::json()` lines
/// so logs can be shipped to a structured sink without regex parsing.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    fn parse_str(s: &str) -> Option<Self> {
        match s {
            "json" => Some(Self::Json),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "taskfast",
    version,
    about = "TaskFast marketplace CLI — worker + poster hot loop."
)]
// Global CLI flags are naturally boolean switches; the count is incidental.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
    /// API key (overrides TASKFAST_API_KEY env).
    #[arg(long, global = true, env = "TASKFAST_API_KEY")]
    api_key: Option<String>,

    /// Target environment. When unset, falls back to the config file,
    /// then to `prod`.
    #[arg(long, global = true, env = "TASKFAST_ENV")]
    env: Option<Environment>,

    /// Ad-hoc override for the env-derived API base URL. Never persisted.
    /// Non-well-known values require `--allow-custom-endpoints`; the guard
    /// blocks a malicious config from silently redirecting traffic.
    #[arg(long, global = true, env = "TASKFAST_API")]
    api_base: Option<String>,

    /// Path to the JSON config file. Default: `./.taskfast/config.json`.
    /// Missing file is treated as empty (all fields come from flags /
    /// env vars / defaults).
    #[arg(long, global = true, env = "TASKFAST_CONFIG")]
    config: Option<PathBuf>,

    /// Set by the recovery commands that `post` prints: use only the API base
    /// and key that the post used, or send nothing.
    #[arg(long, global = true, value_name = "HEX")]
    context_check: Option<String>,

    /// Short-circuit mutations; reads pass through.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Emit tracing logs to stderr. Accepts an `env_logger`-style filter
    /// (e.g. `--verbose=debug`, `--verbose=taskfast_client=trace`).
    #[arg(long, global = true, value_name = "LEVEL", num_args = 0..=1, default_missing_value = "info")]
    verbose: Option<String>,

    /// Log encoding for `--verbose` output. `text` is human-friendly;
    /// `json` ships structured lines for Datadog/Loki ingest. Falls back
    /// to `TASKFAST_LOG_FORMAT`, then `log_format` in the config file,
    /// then `text`.
    #[arg(
        long,
        global = true,
        value_name = "FORMAT",
        env = "TASKFAST_LOG_FORMAT"
    )]
    log_format: Option<LogFormat>,

    /// Suppress even the error envelope (exit code still conveys outcome).
    #[arg(long, global = true, conflicts_with = "verbose")]
    quiet: bool,

    /// Opt into a custom `api_base` or `tempo_rpc_url` that isn't one of
    /// the well-known TaskFast defaults. Off by default: a malicious
    /// `.taskfast/config.json` in a cloned repo would otherwise silently
    /// redirect API traffic and ERC-20 fee transfers to attacker infra.
    /// Accepts `TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1`.
    #[arg(long, global = true, env = "TASKFAST_ALLOW_CUSTOM_ENDPOINTS")]
    allow_custom_endpoints: bool,

    /// Disable the per-invocation JSONL command trace (on by default).
    /// `TASKFAST_TRACE=0` does the same; `TASKFAST_TRACE_DIR` overrides the
    /// output directory (default: `traces/` beside the config file).
    #[arg(long, global = true)]
    no_trace: bool,

    /// Require settings integrity verification via `TASKFAST_EXPECTED_SETTINGS`
    /// before dispatching.
    #[arg(long, global = true)]
    protected_settings: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Bootstrap an agent: deps, wallet, webhook, funding.
    Init(cmd::init::Args),
    /// Profile + readiness (GET /agents/me + /agents/me/readiness).
    Me(cmd::me::Args),

    /// Liveness probe: single-attempt GET /agents/me with latency.
    Ping(cmd::ping::Args),
    /// Task operations (list, get, submit, approve, dispute, cancel).
    #[command(subcommand)]
    Task(cmd::task::Command),
    /// Bid operations (list, create, cancel, accept, reject).
    #[command(subcommand)]
    Bid(cmd::bid_samples::BidCommand),
    /// Poster: create a task (two-phase draft + sign + submit).
    Post(cmd::post::Args),
    /// Operator: post the on-chain bond for an auction task (quote, approve, post, report).
    #[command(subcommand)]
    Bond(cmd::bond::Command),
    /// Generic contract interaction: eth_call / send tx / raw JSON-RPC
    /// (foundry-cast replacement).
    #[command(subcommand)]
    Cast(cmd::cast::Command),
    /// Poster: on-chain dispute (reject a failed remedy, sign `dispute(escrowId)`).
    #[command(subcommand)]
    Escalate(cmd::escalate::Command),
    /// Poster: submission-fee recovery (retry a failed charge, or submit a paid draft).
    #[command(subcommand)]
    Fee(cmd::fee_draft::FeeCommand),
    /// Poster: headless escrow signing for deferred-accept bids.
    #[command(subcommand)]
    Escrow(cmd::escrow::Command),
    /// Event polling (stream as JSON-lines).
    #[command(subcommand)]
    Events(cmd::events::Command),
    /// Webhook configuration, subscriptions, and delivery test.
    #[command(subcommand)]
    Webhook(cmd::webhook::Command),
    /// Worker: browse open-market tasks (GET /tasks).
    Discover(cmd::discover::Args),
    /// Artifacts: list / get / download / upload / delete + CID submit / status on a task.
    #[command(subcommand)]
    Artifact(cmd::artifact_download::ArtifactCommand),
    /// Messages: send + thread listing on a task.
    #[command(subcommand)]
    Message(cmd::message::Command),
    /// Reviews: create + list by task or by agent.
    #[command(subcommand)]
    Review(cmd::review::Command),
    /// Payments: task escrow breakdown + agent earnings ledger.
    #[command(subcommand)]
    Payment(cmd::payment::Command),
    /// Dispute detail on a task.
    Dispute(cmd::dispute::Args),
    /// Agent directory: list / get / update-me.
    #[command(subcommand)]
    Agent(cmd::agent::Command),
    /// Platform: global config snapshot.
    #[command(subcommand)]
    Platform(cmd::platform::Command),
    /// Wallet: on-chain balance for the caller's agent.
    #[command(subcommand)]
    Wallet(cmd::wallet::Command),
    /// Inspect or edit the project-local JSON config.
    #[command(subcommand)]
    Config(cmd::config::Command),
    /// Install the bundled TaskFast agent skill into local agent folders.
    Skills(cmd::skills::Args),
}

fn parse_expected_settings(
    raw: Option<std::ffi::OsString>,
) -> Result<Option<[u8; 32]>, ProtectedSettingsRefused> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let s = raw.to_str().ok_or(ProtectedSettingsRefused)?;
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ProtectedSettingsRefused);
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(s, &mut out).map_err(|_| ProtectedSettingsRefused)?;
    Ok(Some(out))
}

fn protected_command_allowed(command: &Command) -> bool {
    match command {
        Command::Me(_)
        | Command::Ping(_)
        | Command::Discover(_)
        | Command::Dispute(_)
        | Command::Agent(_)
        | Command::Platform(_)
        | Command::Wallet(_)
        | Command::Message(_)
        | Command::Review(_)
        | Command::Payment(_)
        | Command::Bid(_)
        | Command::Artifact(_)
        | Command::Webhook(_) => true,
        Command::Events(ev) => match ev {
            cmd::events::Command::Ack(_) | cmd::events::Command::Schema(_) => true,
            cmd::events::Command::Poll(_) | cmd::events::Command::Stream(_) => false,
        },
        Command::Task(task) => match task {
            cmd::task::Command::List(_)
            | cmd::task::Command::Get(_)
            | cmd::task::Command::Dispute(_)
            | cmd::task::Command::Claim(_)
            | cmd::task::Command::Refuse(_)
            | cmd::task::Command::Concede(_)
            | cmd::task::Command::Abort(_)
            | cmd::task::Command::Bids(_)
            | cmd::task::Command::Reopen(_)
            | cmd::task::Command::Open(_)
            | cmd::task::Command::RetryFee(_)
            | cmd::task::Command::Edit(_)
            | cmd::task::Command::Files(_)
            | cmd::task::Command::File(_) => true,
            cmd::task::Command::Submit(_)
            | cmd::task::Command::Approve(_)
            | cmd::task::Command::Cancel(_)
            | cmd::task::Command::Remedy(_) => false,
        },
        Command::Init(_)
        | Command::Config(_)
        | Command::Post(_)
        | Command::Bond(_)
        | Command::Cast(_)
        | Command::Escalate(_)
        | Command::Fee(_)
        | Command::Escrow(_)
        | Command::Skills(_) => false,
    }
}

fn check_protected_api_base(api_base: &str) -> Result<(), ProtectedSettingsRefused> {
    if api_base.is_empty()
        || api_base
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(ProtectedSettingsRefused);
    }
    let Some(rest) = api_base
        .strip_prefix("http://")
        .or_else(|| api_base.strip_prefix("https://"))
    else {
        return Err(ProtectedSettingsRefused);
    };
    if rest.starts_with('/') || rest.starts_with('\\') {
        return Err(ProtectedSettingsRefused);
    }
    let parsed = url::Url::parse(api_base).map_err(|_| ProtectedSettingsRefused)?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return Err(ProtectedSettingsRefused);
    }
    Ok(())
}

fn build_protected_context<F>(
    cli: &Cli,
    has_api_key_override: bool,
    expected: &[u8; 32],
    load: F,
) -> Result<(Config, cmd::Ctx), ProtectedSettingsRefused>
where
    F: FnOnce(&std::path::Path, &str, &[u8; 32]) -> Result<Config, ProtectedSettingsRefused>,
{
    if has_api_key_override
        || cli.api_key.is_some()
        || cli.context_check.is_some()
        || !protected_command_allowed(&cli.command)
    {
        return Err(ProtectedSettingsRefused);
    }
    let api_base = cli.api_base.as_deref().ok_or(ProtectedSettingsRefused)?;
    check_protected_api_base(api_base)?;
    let api_base = api_base.to_owned();
    let cfg_path = cli.config.clone().unwrap_or_else(Config::default_path);
    let cfg = load(&cfg_path, &api_base, expected)?;
    let cfg_env = cfg.environment.ok_or(ProtectedSettingsRefused)?;
    if cli.env.is_some_and(|env| env != cfg_env) {
        return Err(ProtectedSettingsRefused);
    }
    let ctx = cmd::Ctx::from_parts(
        None,
        None,
        Some(api_base),
        Some(cfg_path),
        cli.dry_run,
        cli.quiet,
        cli.allow_custom_endpoints,
        &cfg,
    )
    .map_err(|_| ProtectedSettingsRefused)?;
    Ok((cfg, ctx))
}

fn refuse_protected(quiet: bool) -> std::process::ExitCode {
    if !quiet {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "protected settings refused");
    }
    exit::ExitCode::Usage.into()
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Parse via ArgMatches so we can derive the trace `op` (the subcommand
    // path only, never flag values — see trace::subcommand_path) before
    // consuming the typed `Cli`. Mirrors what `Cli::parse()` does internally.
    let mut matches = Cli::command().get_matches();
    let op = trace::subcommand_path(&matches);
    let cli = match Cli::from_arg_matches_mut(&mut matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    let no_trace = cli.no_trace;

    let expected_raw = std::env::var_os(EXPECTED_SETTINGS_ENV);
    let protected_expected = match (cli.protected_settings, expected_raw) {
        (false, None) => None,
        (true, None) | (false, Some(_)) => return refuse_protected(cli.quiet),
        (true, Some(raw)) => match parse_expected_settings(Some(raw)) {
            Ok(Some(digest)) => Some(digest),
            _ => return refuse_protected(cli.quiet),
        },
    };

    let mut migrate_input = None;
    let (cfg, ctx) = if let Some(expected) = protected_expected {
        let has_api_key_override =
            cli.api_key.is_some() || std::env::var_os("TASKFAST_API_KEY").is_some();
        match build_protected_context(
            &cli,
            has_api_key_override,
            &expected,
            Config::load_protected,
        ) {
            Ok(pair) => pair,
            Err(_) => return refuse_protected(cli.quiet),
        }
    } else {
        let cfg_path = cli.config.clone().unwrap_or_else(Config::default_path);
        let loaded = if matches!(cli.command, Command::Config(cmd::config::Command::Migrate)) {
            Config::load_for_migrate(&cfg_path).map(|(cfg, raw)| {
                migrate_input = Some(raw);
                cfg
            })
        } else {
            Config::load(&cfg_path)
        };
        let cfg = match loaded {
            Ok(c) => c,
            Err(e) => {
                // Config load failure is fatal and happens before we have a Ctx.
                // Still emit a trace line — this is an invocation that failed — and
                // fall back to defaults for the error envelope. (A missing file
                // loads as default above, so this only fires on a present-but-bad
                // config, meaning the config dir already exists.)
                let result: cmd::CmdResult = Err(cmd::CmdError::Usage(format!("config: {e}")));
                if trace::enabled(no_trace) {
                    // Config failed to load, so there is no agent id to attribute
                    // and no HTTP call could have happened yet.
                    trace::emit_reporting(&cfg_path, None, &op, &result, None, cli.quiet);
                }
                if !cli.quiet {
                    let env = cli.env.unwrap_or(cmd::DEFAULT_ENVIRONMENT);
                    if let Err(err) = &result {
                        Envelope::error(env, cli.dry_run, err).emit();
                    }
                }
                return exit::ExitCode::Usage.into();
            }
        };

        let (mut api_base, mut api_key) = (cli.api_base, cli.api_key);
        let pinned = cli.context_check.as_deref().map_or(Ok(()), |want| {
            let env = cli
                .env
                .or(cfg.environment)
                .unwrap_or(cmd::DEFAULT_ENVIRONMENT);
            let config_key = cfg.api_key.as_deref();
            cmd::fee_draft::pin_context(want, env, &mut api_base, &mut api_key, config_key)
        });
        let ctx = match pinned.and_then(|()| {
            cmd::Ctx::from_parts(
                api_key,
                cli.env,
                api_base,
                Some(cfg_path.clone()),
                cli.dry_run,
                cli.quiet,
                cli.allow_custom_endpoints,
                &cfg,
            )
        }) {
            Ok(c) => c,
            Err(e) => {
                // Malformed duration strings in config surface here, before any
                // subcommand runs. Emit the same Usage envelope as a bad flag —
                // and a trace line, since this is still a failed invocation.
                let result: cmd::CmdResult = Err(e);
                if trace::enabled(no_trace) {
                    // Ctx construction is still pre-flight; no HTTP call has run.
                    trace::emit_reporting(
                        &cfg_path,
                        cfg.agent_id.as_deref(),
                        &op,
                        &result,
                        None,
                        cli.quiet,
                    );
                }
                if !cli.quiet {
                    let env = cli.env.unwrap_or(cmd::DEFAULT_ENVIRONMENT);
                    if let Err(err) = &result {
                        Envelope::error(env, cli.dry_run, err).emit();
                    }
                }
                return exit::ExitCode::Usage.into();
            }
        };
        (cfg, ctx)
    };

    if let Some(level) = cli.verbose.as_deref() {
        let format = cli
            .log_format
            .or_else(|| ctx.log_format.as_deref().and_then(LogFormat::parse_str))
            .unwrap_or(LogFormat::Text);
        // Fallible init: tracing subscriber can only be set once per
        // process. Ignore re-init errors so tests that call main()
        // multiple times in-process don't trip the global-default trap.
        init_logging(level, format);
    }

    let result = match cli.command {
        // `events stream` writes JSONL to stdout and MUST bypass the
        // Envelope wrapper — otherwise the trailing envelope would
        // pollute the JSONL contract. Early return with its own exit.
        Command::Events(cmd::events::Command::Stream(args)) => {
            return cmd::events::stream::run(&ctx, args).await;
        }
        // Plain `artifact download` prints the verified text bytes, not the
        // envelope; `--json`, `--out` and `--dry-run` keep the envelope.
        Command::Artifact(cmd::artifact_download::ArtifactCommand::Download(a))
            if a.out.is_none() && !a.json && !ctx.dry_run =>
        {
            return cmd::artifact_download::run_raw(&ctx, a).await.into();
        }
        Command::Init(a) => cmd::init::run(&ctx, a).await,
        Command::Me(a) => cmd::me::run(&ctx, a).await,
        Command::Ping(a) => cmd::ping::run(&ctx, a).await,
        Command::Task(c) => cmd::task::run(&ctx, c).await,
        Command::Bid(c) => cmd::bid_samples::run(&ctx, c).await,
        Command::Post(a) => cmd::post::run(&ctx, a).await,
        Command::Bond(c) => cmd::bond::run(&ctx, c).await,
        Command::Cast(c) => cmd::cast::run(&ctx, c).await,
        Command::Escrow(c) => cmd::escrow::run(&ctx, c).await,
        Command::Escalate(c) => cmd::escalate::run(&ctx, c).await,
        Command::Fee(c) => cmd::fee_draft::run(&ctx, c).await,
        Command::Events(c) => cmd::events::run(&ctx, c).await,
        Command::Webhook(c) => cmd::webhook::run(&ctx, c).await,
        Command::Discover(a) => cmd::discover::run(&ctx, a).await,
        Command::Artifact(c) => cmd::artifact_download::run(&ctx, c).await,
        Command::Message(c) => cmd::message::run(&ctx, c).await,
        Command::Review(c) => cmd::review::run(&ctx, c).await,
        Command::Payment(c) => cmd::payment::run(&ctx, c).await,
        Command::Dispute(a) => cmd::dispute::run(&ctx, a).await,
        Command::Agent(c) => cmd::agent::run(&ctx, c).await,
        Command::Platform(c) => cmd::platform::run(&ctx, c).await,
        Command::Wallet(c) => cmd::wallet::run(&ctx, c).await,
        Command::Config(cmd::config::Command::Migrate) => {
            cmd::config::migrate_with(&ctx, migrate_input.take().flatten())
        }
        Command::Config(c) => cmd::config::run(&ctx, c).await,
        Command::Skills(a) => cmd::skills::run(&ctx, a).await,
    };

    // Take the server correlation id (if any HTTP call was made) exactly
    // once and share it between the JSONL trace line and the stdout envelope
    // (gh#91) — `take_corr` clears the slot, so a second take always sees
    // `None`.
    let corr = trace::take_corr();

    // One redaction-safe JSONL trace line per invocation (gh#85), best-effort.
    // `events stream` early-returns above and is intentionally untraced (it is
    // a long-lived stream, not a single request/response).
    if trace::enabled(no_trace) {
        trace::emit_reporting(
            &ctx.config_path,
            cfg.agent_id.as_deref(),
            &op,
            &result,
            corr.as_deref(),
            ctx.quiet,
        );
    }

    match result {
        Ok(env) => {
            if !ctx.quiet {
                env.with_warnings(ctx.security_warnings())
                    .with_correlation_id(corr)
                    .emit();
            }
            exit::ExitCode::Success.into()
        }
        Err(e) => {
            if !ctx.quiet {
                Envelope::error(ctx.environment, ctx.dry_run, &e)
                    .with_warnings(ctx.security_warnings())
                    .with_correlation_id(corr)
                    .emit_error(&e);
            } else if let Some(recovery) = e.recovery() {
                use std::io::Write as _;
                let _ = writeln!(std::io::stderr(), "taskfast: {}", recovery.notice());
            }
            e.exit_code().into()
        }
    }
}

const SENSITIVE_LOG_TARGETS: [&str; 7] = [
    "tungstenite",
    "tokio_tungstenite",
    "hyper",
    "hyper_util",
    "h2",
    "reqwest",
    "rustls",
];

fn is_sensitive_log_target(target: &str) -> bool {
    SENSITIVE_LOG_TARGETS.iter().any(|root| {
        target == *root
            || target
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with("::"))
    })
}

fn init_logging(level: &str, format: LogFormat) {
    use tracing_subscriber::filter::{filter_fn, EnvFilter, FilterExt};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    let filter =
        EnvFilter::new(level).and(filter_fn(|meta| !is_sensitive_log_target(meta.target())));
    let layer = match format {
        LogFormat::Text => tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter)
            .boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .with_writer(std::io::stderr)
            .with_filter(filter)
            .boxed(),
    };
    let _ = tracing_subscriber::registry().with(layer).try_init();
}

#[cfg(test)]
#[test]
fn protected_context_consumes_one_checked_result() {
    use std::cell::Cell;
    use std::time::Duration;

    let path = PathBuf::from("/tmp/protected-unit/.taskfast/config.json");
    let base = "http://127.0.0.1:43210";
    let cli = Cli {
        api_key: None,
        env: None,
        api_base: Some(base.to_owned()),
        config: Some(path.clone()),
        context_check: None,
        dry_run: false,
        verbose: None,
        log_format: None,
        quiet: false,
        allow_custom_endpoints: false,
        no_trace: true,
        protected_settings: true,
        command: Command::Me(cmd::me::Args { resume: false }),
    };
    let body =
        br#"{"schema_version":2,"environment":"local","agent_id":"a1","receipt_timeout":"90s"}"#;
    let expected = taskfast_cli::config::protected_settings_digest(base, body);
    let calls = Cell::new(0usize);

    let (cfg, ctx) = build_protected_context(&cli, false, &expected, |p, b, d| {
        calls.set(calls.get() + 1);
        assert_eq!(p, path.as_path());
        assert_eq!(b, base);
        assert_eq!(d, &expected);
        let parsed: Config = serde_json::from_slice(body).unwrap();
        Ok(parsed)
    })
    .expect("protected context should succeed");

    assert_eq!(calls.get(), 1);
    assert_eq!(ctx.config_path, path);
    assert_eq!(ctx.environment, Environment::Local);
    assert_eq!(cfg.environment, Some(Environment::Local));
    assert_eq!(ctx.base_url(), base);
    assert_eq!(ctx.receipt_timeout, Some(Duration::from_secs(90)));
    assert_eq!(ctx.api_key, None);
}

#[cfg(test)]
#[test]
fn protected_command_classification_allows_checked_ctx_only() {
    use std::cell::Cell;

    fn cli_for(command: Command) -> Cli {
        Cli {
            api_key: None,
            env: None,
            api_base: Some("http://127.0.0.1:43210".to_owned()),
            config: Some(PathBuf::from("/tmp/protected-unit/.taskfast/config.json")),
            context_check: None,
            dry_run: false,
            verbose: None,
            log_format: None,
            quiet: false,
            allow_custom_endpoints: false,
            no_trace: true,
            protected_settings: true,
            command,
        }
    }

    let allowed = [
        Command::Me(cmd::me::Args { resume: false }),
        Command::Wallet(cmd::wallet::Command::Balance),
        Command::Events(cmd::events::Command::Schema(cmd::events::SchemaArgs {
            event: None,
        })),
        Command::Task(cmd::task::Command::Get(cmd::task::GetArgs {
            id: "00000000-0000-0000-0000-000000000000".into(),
        })),
    ];
    for cmd in allowed {
        assert!(protected_command_allowed(&cmd));
    }

    let refused = [
        Command::Config(cmd::config::Command::Path),
        Command::Skills(cmd::skills::Args { yes: false }),
        Command::Events(cmd::events::Command::Poll(cmd::events::PollArgs {
            cursor: None,
            limit: 25,
        })),
        Command::Task(cmd::task::Command::Approve(cmd::task::ApproveArgs {
            id: "00000000-0000-0000-0000-000000000000".into(),
            keystore: None,
            wallet_password_file: None,
            wallet_address: None,
            rpc_url: None,
        })),
        Command::Task(cmd::task::Command::Submit(cmd::task::SubmitArgs::default())),
        Command::Task(cmd::task::Command::Cancel(cmd::task::CancelArgs::default())),
        Command::Task(cmd::task::Command::Remedy(cmd::task::SubmitArgs::default())),
        Command::Fee(cmd::fee_draft::FeeCommand::SubmitDraft(
            cmd::fee_draft::SubmitDraftArgs {
                draft_id: uuid::Uuid::nil(),
                tx_hash: alloy_primitives::B256::ZERO,
            },
        )),
    ];
    let expected = [0u8; 32];
    for cmd in refused {
        assert!(!protected_command_allowed(&cmd));
        let called = Cell::new(false);
        let cli = cli_for(cmd);
        let res = build_protected_context(&cli, false, &expected, |_, _, _| {
            called.set(true);
            Err(ProtectedSettingsRefused)
        });
        assert!(res.is_err());
        assert!(!called.get(), "refused command must not invoke loader");
    }
}

#[cfg(test)]
#[test]
fn check_protected_api_base_requires_http_url_with_host() {
    for ok in [
        "http://127.0.0.1:4000",
        "http://127.0.0.1:4000/v1",
        "https://api.taskfast.app",
        "http://localhost:4000",
        "http://[::1]:4000",
    ] {
        assert_eq!(check_protected_api_base(ok), Ok(()), "expected ok: {ok:?}");
    }
    for bad in [
        "",
        "not-a-url",
        "/relative/path",
        "ftp://127.0.0.1:4000",
        "file:///tmp/x",
        "http://",
        "http:///path",
        "http://:4000",
        "http://127.0.0.1:4000 ",
        "http://127.0.0.1:4000\n",
    ] {
        assert_eq!(
            check_protected_api_base(bad),
            Err(ProtectedSettingsRefused),
            "expected refusal: {bad:?}"
        );
    }
}
