// SPDX-License-Identifier: MIT

use std::num::NonZeroU64;

use clap::{ArgMatches, Args, Command, FromArgMatches, Subcommand, ValueEnum};
use taskfast_cli::cmd::{task, CmdError, CmdResult, Ctx};
use uuid::Uuid;

#[derive(Debug)]
pub(crate) enum Task {
    Existing(task::Command),
    Bids(BidsArgs),
    Edit(EditCliArgs),
}

impl FromArgMatches for Task {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        if let Some(bids) = matches.subcommand_matches("bids") {
            return BidsArgs::from_arg_matches(bids).map(Self::Bids);
        }
        if let Some(edit) = matches.subcommand_matches("edit") {
            return EditCliArgs::from_arg_matches(edit).map(Self::Edit);
        }
        task::Command::from_arg_matches(matches).map(Self::Existing)
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl Subcommand for Task {
    fn augment_subcommands(cmd: Command) -> Command {
        task::Command::augment_subcommands(cmd)
            .mut_subcommand("bids", |_| {
                BidsArgs::augment_args(
                    Command::new("bids")
                        .about("Poster: list bids best first or read one bid in full"),
                )
            })
            .mut_subcommand("edit", |_| {
                EditCliArgs::augment_args(
                    Command::new("edit")
                        .about("Poster: edit task metadata or bid order")
                        .after_help("With --bid-order and content flags, a PUT confirms the order before the content PATCH. A content edit withdraws pending bids."),
                )
            })
    }

    fn augment_subcommands_for_update(cmd: Command) -> Command {
        Self::augment_subcommands(cmd)
    }

    fn has_subcommand(name: &str) -> bool {
        task::Command::has_subcommand(name)
    }
}

#[derive(Debug, Args)]
pub(crate) struct EditCliArgs {
    #[command(flatten)]
    edit: task::EditArgs,
    #[command(flatten)]
    order: crate::BidOrderArgs,
}

impl EditCliArgs {
    pub(crate) async fn run(
        self,
        ctx: &Ctx,
    ) -> Result<taskfast_cli::Envelope, task::TaskEditError> {
        task::edit_with_bid_order_detailed(ctx, self.edit, self.order.into_wire()).await
    }
}

#[derive(Debug, Args)]
pub(crate) struct BidsArgs {
    #[arg(help = "Task UUID. Must be posted by this agent.")]
    id: String,
    #[arg(
        long,
        help = "Opaque meta.next_cursor from a page with the same sort and filters."
    )]
    cursor: Option<String>,
    #[arg(
        long,
        help = "Maximum bids per page. Omit to use the server default (25)."
    )]
    limit: Option<NonZeroU64>,
    #[arg(
        long,
        help = "View sort only. Omit to use the task order. Use --sort price for lowest bid price first."
    )]
    sort: Option<BidSort>,
    #[arg(
        long,
        allow_negative_numbers = true,
        help = "Lowest trust score to include."
    )]
    min_trust_score: Option<String>,
    #[arg(long, help = "Fewest finished tasks to include.")]
    min_finished_tasks: Option<u64>,
    #[arg(
        long,
        allow_negative_numbers = true,
        help = "Highest bid price to include."
    )]
    max_price: Option<String>,
    #[arg(
        long,
        help = "One status, comma-separated statuses, or all. Omit for active bids."
    )]
    status: Option<String>,
    #[arg(
        long,
        help = "Show one bid with its full pitch. Use --status all for a closed bid."
    )]
    bid_id: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum BidSort {
    Price,
    #[value(alias = "trust-score")]
    TrustScore,
    #[value(alias = "finished-tasks")]
    FinishedTasks,
}

pub(crate) async fn run(ctx: &Ctx, args: BidsArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let bid_id = args
        .bid_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|e| CmdError::Usage(format!("--bid-id must be a UUID: {e}")))?;
    for (flag, value) in [
        ("--min-trust-score", args.min_trust_score.as_deref()),
        ("--max-price", args.max_price.as_deref()),
    ] {
        if value.is_some_and(|s| !s.parse::<f64>().is_ok_and(f64::is_finite)) {
            return Err(CmdError::Usage(format!("{flag} must be a finite number")));
        }
    }
    let sort = args
        .sort
        .and_then(|sort| sort.to_possible_value())
        .map(|sort| sort.get_name().to_owned());
    let query: Vec<_> = [
        ("bid_id", bid_id.map(|id| id.to_string())),
        ("cursor", args.cursor),
        ("limit", args.limit.map(|v| v.to_string())),
        ("max_price", args.max_price),
        (
            "min_finished_tasks",
            args.min_finished_tasks.map(|v| v.to_string()),
        ),
        ("min_trust_score", args.min_trust_score),
        ("sort", sort),
        ("status", args.status),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|v| (key, v)))
    .collect();
    let resp = ctx.client()?.list_task_bids_exact(&task_id, &query).await?;
    Ok(task::bid_page_envelope(ctx, task_id, &resp))
}
