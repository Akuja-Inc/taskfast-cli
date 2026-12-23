// SPDX-License-Identifier: MIT
use alloy_primitives::U256;
use taskfast_agent::faucet::{request_testnet_funds_from, FaucetDrop};
use taskfast_agent::wallet;
use taskfast_client::api::types::AgentReadiness;
use taskfast_client::TaskFastClient;

use super::WalletOutcome;
use crate::cmd::init::Args;
use crate::cmd::Ctx;

/// Envelope-friendly description of the faucet step. `Skipped` covers the
/// common cases where no request was warranted (mainnet, BYOW, wallet
/// already present, dry-run) — the reason is echoed so the caller can tell
/// *why* we didn't hit the faucet.
pub(crate) enum FaucetOutcome {
    Skipped { reason: &'static str },
    Requested { drops: Vec<FaucetDrop> },
    Failed { error: String },
}

pub(crate) async fn maybe_request_faucet(
    args: &Args,
    network: crate::Network,
    wallet: &WalletOutcome,
    dry_run: bool,
    faucet_url: &str,
) -> FaucetOutcome {
    if dry_run {
        return FaucetOutcome::Skipped { reason: "dry_run" };
    }
    if !args.fund {
        return FaucetOutcome::Skipped {
            reason: "fund_flag_not_set",
        };
    }
    if !matches!(network, crate::Network::Testnet) {
        return FaucetOutcome::Skipped { reason: "mainnet" };
    }
    let address = match wallet {
        WalletOutcome::Generated { address, .. } => address.clone(),
        WalletOutcome::ByoRegistered { address } => address.clone(),
        _ => {
            return FaucetOutcome::Skipped {
                reason: "no_fresh_wallet",
            };
        }
    };
    match request_testnet_funds_from(faucet_url, &address).await {
        Ok(drops) => FaucetOutcome::Requested { drops },
        Err(e) => FaucetOutcome::Failed {
            error: e.to_string(),
        },
    }
}

/// Build the end-of-init funding warning (gh#142). Fires when the faucet
/// step failed or the wallet balance is zero — a funding gap must not sit
/// quietly next to a successful init, because the next on-chain command
/// (such as `post` or `escrow sign`) would fail. Returns `None` on healthy or
/// unknown states so the warning never becomes noise.
pub(crate) fn build_funding_warning(
    faucet_error: Option<&str>,
    balance_wei: Option<U256>,
    address: &str,
    funding_hint: Option<&str>,
) -> Option<String> {
    let zero_balance = balance_wei.is_some_and(|b| b.is_zero());
    if faucet_error.is_none() && !zero_balance {
        return None;
    }
    let mut lines = Vec::new();
    match (faucet_error, zero_balance) {
        (Some(err), _) => lines.push(format!(
            "WARNING: testnet faucet funding failed (--fund): {err}"
        )),
        (None, true) => lines.push(format!(
            "WARNING: wallet {address} balance is zero at the end of init"
        )),
        (None, false) => return None,
    }
    lines.push(
        "  the next on-chain command will fail until the wallet is funded. \
         manual fallback:"
            .to_string(),
    );
    lines.push("  or fund at https://wallet.tempo.xyz".to_string());
    if let Some(hint) = funding_hint {
        lines.push(format!("  server funding hint: {hint}"));
    }
    Some(lines.join("\n"))
}

/// End-of-init funding sanity check (gh#142). Consults the server's
/// balance proxy once and, when the wallet looks unfunded, prints the
/// stderr warning with the web-wallet fallback. Best-effort: any balance
/// lookup failure stays silent — the faucet step's own error (if any) still warns, and the
/// envelope keeps carrying the server's `readiness.checks.funded` gate
/// for machine consumers. Testnet only; mainnet wallets are the owning
/// human's to fund and the envelope already points at wallet.tempo.xyz.
pub(crate) async fn warn_if_unfunded(
    client: &TaskFastClient,
    ctx: &Ctx,
    wallet_address: Option<&str>,
    faucet: &FaucetOutcome,
    readiness: &AgentReadiness,
) {
    if ctx.dry_run {
        return;
    }
    if !matches!(ctx.environment.network(), crate::Network::Testnet) {
        return;
    }
    let Some(address) = wallet_address else {
        return;
    };
    let faucet_error = match faucet {
        FaucetOutcome::Failed { error } => Some(error.as_str()),
        _ => None,
    };
    let balance_wei = match client.call_ok(|c| c.get_wallet_balance()).await {
        Some(resp) => resp
            .available_balance
            .as_deref()
            .and_then(|s| wallet::decode_wei(s.trim()).ok()),
        None => {
            tracing::warn!("init: balance check unavailable; skipping zero-balance warning");
            None
        }
    };
    if let Some(warning) = build_funding_warning(
        faucet_error,
        balance_wei,
        address,
        readiness.checks.funded.funding_hint.as_deref(),
    ) {
        eprintln!("{warning}");
    }
}
