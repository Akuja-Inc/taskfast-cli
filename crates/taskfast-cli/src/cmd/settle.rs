// SPDX-License-Identifier: MIT
//! Compatibility interface for Rust callers of the removed CLI command.

use std::path::PathBuf;

use clap::Parser;

use super::{CmdError, CmdResult, Ctx};

/// Legacy arguments. [`run`] no longer uses them.
#[derive(Debug, Parser)]
pub struct Args {
    /// Task UUID.
    pub task_id: String,

    /// Legacy deadline override in Unix seconds.
    #[arg(long)]
    pub deadline_unix: Option<u64>,

    /// Legacy keystore reference.
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Legacy keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Legacy poster wallet address.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Legacy budget confirmation.
    #[arg(long)]
    pub yes: bool,
}

/// Returns a usage error without loading a wallet or making a request.
#[expect(
    clippy::unused_async,
    reason = "preserve the published async signature"
)]
pub async fn run(_ctx: &Ctx, _args: Args) -> CmdResult {
    Err(CmdError::Usage(
        "taskfast settle has been removed. Use `taskfast task approve` to accept work or \
         `taskfast escrow payout-approval <task_id>` to retry a missing or expired payout approval."
            .into(),
    ))
}
