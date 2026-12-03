// SPDX-License-Identifier: MIT
mod funding;
mod identity;
mod run;
mod uncertain;
mod wallet;
mod webhook;

#[cfg(test)]
pub(crate) use funding::build_funding_warning;
pub(crate) use funding::{maybe_request_faucet, warn_if_unfunded, FaucetOutcome};
pub(crate) use identity::{
    build_dry_run_mint_envelope, build_dry_run_resume_envelope, create_unclaimed, mint_agent,
    pending_key, reserve_key_attempt, resolve_api_key, resolve_pat, resumed_agent, MintError,
};
pub(crate) use run::run_inner;
#[cfg(test)]
pub(crate) use run::{build_envelope_data, unclaimed_announcement};
#[cfg(test)]
pub(crate) use wallet::WALLET_FLAG_HINT;
pub(crate) use wallet::{
    apply_wallet_mode_prompt, check_generated_keystore, preflight_wallet_args, provision_wallet,
    refuse_alias, refuse_saved_keystore, shell_quote, PromptedWallet, WalletOutcome,
};
#[cfg(test)]
pub(crate) use webhook::resolve_webhook_events;
pub(crate) use webhook::{maybe_configure_webhook, WebhookOutcome};

pub(crate) struct KeyIntent<'a> {
    pub(crate) human_api_key: Option<&'a str>,
    pub(crate) name: &'a str,
    pub(crate) description: &'a str,
    pub(crate) capabilities: &'a [String],
}

/// Result of the agent-key resolution step. When the caller already had
/// a key (flag / env var / config file), this is `PreExisting` and the
/// envelope stays quiet about it. When a key was minted without one —
/// from `--human-api-key` or through `POST /new` — the envelope surfaces
/// the new agent's id and name.
pub(crate) enum AgentOutcome {
    PreExisting,
    Minted(MintedAgent),
}

/// Live vs dry-run distinction for minting. Live carries the full
/// response; dry-run carries just the would-have-called payload so the
/// envelope can echo it back without touching the network.
#[cfg_attr(test, derive(Debug))]
pub(crate) enum MintedAgent {
    Live {
        api_key: String,
        id: Option<String>,
        name: Option<String>,
        /// Set when the agent came from `POST /new` (gh#238): nobody owns
        /// it until a person opens the claim link.
        unclaimed: Option<Unclaimed>,
    },
    DryRun {
        intent: MintIntent,
    },
}

/// The claim half of a `POST /new` response. Every field is optional
/// because the generated response type is (the spec marks them required
/// and the server sends them all); each consumer omits what is absent
/// rather than failing a run whose key already works.
#[derive(Clone)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Unclaimed {
    /// Link a person opens to take the agent over.
    pub(crate) claim_url: Option<String>,
    /// When the agent's key stops working unless it is claimed first.
    pub(crate) expires_at: Option<jiff::Timestamp>,
    pub(crate) terms_url: Option<String>,
    pub(crate) terms_version: Option<String>,
    /// The server's own sentence stating that the request accepted the
    /// Terms — printed verbatim, never reworded here.
    pub(crate) terms_notice: Option<String>,
    pub(crate) terms_accepted: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MintKind {
    /// `POST /agents` with a user PAT: the agent belongs to that user now.
    FromPat,
    /// `POST /new` with no login: the agent waits to be claimed.
    Unclaimed,
}

impl MintKind {
    /// `data.agent.action` of the `--dry-run` envelope.
    pub(crate) fn dry_run_action(self) -> &'static str {
        match self {
            Self::FromPat => "would_mint",
            Self::Unclaimed => "would_mint_unclaimed",
        }
    }
}

#[cfg_attr(test, derive(Debug))]
pub(crate) struct MintIntent {
    pub(crate) kind: MintKind,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) capabilities: Vec<String>,
}
