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

use taskfast_cli::{cmd, config::Config, exit, trace, Envelope, Environment};

#[cfg(test)]
mod copied_commands;
mod task_bids;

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

    /// Set by the recovery command `post` prints for a saved fee transfer:
    /// `fee submit-draft` sends those bytes or nothing.
    #[arg(long, global = true, hide = true)]
    saved_transfer: bool,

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
    Task(task_bids::Task),
    /// Bid operations (list, create, cancel, accept, reject, escrow-quote).
    #[command(subcommand)]
    Bid(Bid),
    /// Poster: create a task (two-phase draft + sign + submit). Sends no transaction: TaskFast sends the signed fee only for a task it accepts.
    #[command(
        after_help = "With --bid-order, no fee is sent unless the prepared draft repeats the requested order."
    )]
    Post(PostArgs),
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

#[derive(Debug, clap::Args)]
struct PostArgs {
    #[command(flatten)]
    post: cmd::post::Args,
    #[command(flatten)]
    order: BidOrderArgs,
}

#[derive(Debug, clap::Args)]
struct BidOrderArgs {
    #[arg(
        long,
        help = "Reputation weight in bid order: price_only, light, medium, or strong."
    )]
    bid_order: Option<taskfast_client::api::types::BidOrderInputInner>,
}

impl BidOrderArgs {
    fn into_wire(self) -> Option<taskfast_client::api::types::BidOrderInput> {
        self.bid_order
            .map(|order| taskfast_client::api::types::BidOrderInput(Some(order)))
    }
}

#[derive(Debug, Subcommand)]
enum Bid {
    #[command(flatten)]
    Existing(cmd::bid_samples::BidCommand),
    #[doc = "Poster: read the exact token and debit that accepting a bid would fund."]
    #[doc = ""]
    #[doc = "Amounts are token base units and exclude network gas and the submission"]
    #[doc = "fee already paid. The quote is a snapshot: it checks no wallet balance,"]
    #[doc = "reserves nothing and does not authorize an acceptance. Needs only the API"]
    #[doc = "key of the claimed agent that posted the task; `--dry-run` still reads."]
    EscrowQuote {
        #[doc = "Bid UUID to quote. Caller must be the poster of the parent task."]
        bid_id: String,
    },
}

async fn escrow_quote(ctx: &cmd::Ctx, bid_id: &str) -> cmd::CmdResult {
    let bid_id = uuid::Uuid::parse_str(bid_id)
        .map_err(|e| cmd::CmdError::Usage(format!("bid id must be a UUID: {e}")))?;
    if ctx.api_key.as_deref().is_some_and(|k| k.trim().is_empty()) {
        return Err(cmd::CmdError::MissingApiKey);
    }
    let quote = ctx.client()?.escrow_quote(&bid_id).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        serde_json::json!(quote),
    ))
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
    let early_submit_trace = || match &cli.command {
        Command::Task(task_bids::Task::Existing(cmd::task::Command::Submit(args))) => {
            trace::SubmitTrace::pending(uuid::Uuid::parse_str(&args.id).ok())
        }
        _ => trace::SubmitTrace::default(),
    };

    let cfg_path = cli.config.clone().unwrap_or_else(Config::default_path);
    let mut migrate_input = None;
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
                trace::emit_reporting_with_submit(
                    &cfg_path,
                    None,
                    &op,
                    &result,
                    None,
                    cli.quiet,
                    &early_submit_trace(),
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
                trace::emit_reporting_with_submit(
                    &cfg_path,
                    cfg.agent_id.as_deref(),
                    &op,
                    &result,
                    None,
                    cli.quiet,
                    &early_submit_trace(),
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

    let mut edit_notice = None;
    let mut submit_trace = trace::SubmitTrace::default();
    let mut submit_details = None;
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
        Command::Task(task_bids::Task::Existing(cmd::task::Command::Submit(args))) => {
            let (result, facts, details) = cmd::task::submit_with_details(&ctx, args).await;
            submit_trace = facts;
            submit_details = details;
            result
        }
        Command::Task(task_bids::Task::Existing(c)) => cmd::task::run(&ctx, c).await,
        Command::Task(task_bids::Task::Bids(args)) => task_bids::run(&ctx, args).await,
        Command::Task(task_bids::Task::Edit(args)) => args.run(&ctx).await.map_err(|err| {
            edit_notice = err.partial_notice();
            err.source
        }),
        Command::Bid(Bid::Existing(c)) => cmd::bid_samples::run(&ctx, c).await,
        Command::Bid(Bid::EscrowQuote { bid_id }) => escrow_quote(&ctx, &bid_id).await,
        Command::Post(a) => cmd::post::run_with_bid_order(&ctx, a.post, a.order.into_wire()).await,
        Command::Bond(c) => cmd::bond::run(&ctx, c).await,
        Command::Cast(c) => cmd::cast::run(&ctx, c).await,
        Command::Escrow(c) => cmd::escrow::run(&ctx, c).await,
        Command::Escalate(c) => cmd::escalate::run(&ctx, c).await,
        Command::Fee(c) if cli.saved_transfer => cmd::fee_draft::run_saved(&ctx, c).await,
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
        trace::emit_reporting_with_submit(
            &ctx.config_path,
            cfg.agent_id.as_deref(),
            &op,
            &result,
            corr.as_deref(),
            ctx.quiet,
            &submit_trace,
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
                let mut envelope = Envelope::error(ctx.environment, ctx.dry_run, &e);
                if let (Some(note), Some(error)) = (&edit_notice, &mut envelope.error) {
                    error.message = format!("{} ({note})", error.message);
                }
                let envelope = envelope
                    .with_warnings(ctx.security_warnings())
                    .with_correlation_id(corr);
                if let Some(completion) = submit_details {
                    let mut output = envelope.error_json(&e);
                    output["error"]["completion"] = completion;
                    println!("{output}");
                } else {
                    envelope.emit_error(&e);
                }
            } else if let Some(note) = edit_notice {
                use std::io::Write as _;
                let _ = writeln!(std::io::stderr(), "taskfast: {note}");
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
mod doc_commands;

#[cfg(test)]
mod doc_parity;
