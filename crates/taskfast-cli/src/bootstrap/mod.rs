// SPDX-License-Identifier: MIT
mod identity;

use crate::cmd::init_tui::Prompter;
use crate::cmd::{CmdError, Ctx};

pub struct Bootstrap<'a, P: Prompter> {
    pub ctx: &'a Ctx,
    pub prompter: &'a P,
    pub interactive: bool,
    pub prompt_blocked: bool,
}

pub struct Plan {
    pub key: KeyIntent,
}

pub struct KeyIntent {
    pub human_api_key: Option<String>,
    pub name: String,
    pub description: String,
    pub capabilities: Vec<String>,
}

#[derive(Default)]
pub struct Session {
    pub(crate) staged: Option<crate::config::ConfigStage>,
    pub(crate) attempt: Option<crate::state_store::KeyAttempt>,
}

impl Session {
    pub fn staged(cfg_path: &std::path::Path) -> Result<Self, CmdError> {
        let (_, baseline) = crate::config::Config::load_baselined(cfg_path)?;
        Ok(Self {
            staged: Some(crate::config::Config::stage(cfg_path)?.with_baseline(baseline)),
            attempt: None,
        })
    }
}

pub trait WalletGate {
    fn prompt(&mut self) -> Result<(), CmdError>;
    fn preflight(&self) -> Result<(), CmdError>;
}

pub enum Identity {
    Preview(serde_json::Value),
    Ready {
        api_key: String,
        outcome: AgentOutcome,
    },
}

pub enum AgentOutcome {
    PreExisting,
    Minted(MintedAgent),
}

#[cfg_attr(test, derive(Debug))]
pub struct MintedAgent {
    pub api_key: String,
    pub id: Option<String>,
    pub name: Option<String>,
    pub unclaimed: Option<Unclaimed>,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug))]
pub struct Unclaimed {
    pub claim_url: Option<String>,
    pub expires_at: Option<jiff::Timestamp>,
    pub terms_url: Option<String>,
    pub terms_version: Option<String>,
    pub terms_notice: Option<String>,
    pub terms_accepted: Option<bool>,
}

pub(crate) const WALLET_FLAG_HINT: &str =
    "pass --wallet-address <0x...> or --generate-wallet (or --skip-wallet to defer)";

pub(crate) fn wallet_preflight(
    has_signal: bool,
    generate: bool,
    password: impl FnOnce() -> Result<(), CmdError>,
) -> Result<(), CmdError> {
    if !has_signal {
        return Err(CmdError::Usage(WALLET_FLAG_HINT.into()));
    }
    if generate {
        password()?;
    }
    Ok(())
}
