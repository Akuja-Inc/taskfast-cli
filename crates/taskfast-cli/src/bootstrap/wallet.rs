// SPDX-License-Identifier: MIT
use zeroize::Zeroizing;

use crate::cmd::init::Args;
use crate::cmd::CmdError;

/// Drive the interactive wallet-mode prompt and fold the result back
/// into `args` so the existing `provision_wallet` branches see the same
/// state they would have after flag parsing.
pub(crate) fn apply_wallet_mode_prompt<P: crate::cmd::init_tui::Prompter>(
    args: &mut Args,
    prompter: &P,
) -> Result<Option<PromptedWallet>, CmdError> {
    use crate::cmd::init_tui::WalletMode;
    let mode = prompter
        .wallet_mode()
        .map_err(|e| CmdError::Usage(format!("wallet-mode prompt failed: {e}")))?;
    match mode {
        WalletMode::Byow => {
            let addr = prompter
                .wallet_address()
                .map_err(|e| CmdError::Usage(format!("wallet-address prompt failed: {e}")))?;
            args.wallet_address = Some(addr.trim().to_string());
            Ok(None)
        }
        WalletMode::Generate => {
            args.generate_wallet = true;
            let pw = prompter
                .wallet_password()
                .map_err(|e| CmdError::Usage(format!("password prompt failed: {e}")))?;
            Ok(Some(PromptedWallet { password: pw }))
        }
        WalletMode::Skip => {
            args.skip_wallet = true;
            Ok(None)
        }
    }
}

pub(crate) struct PromptedWallet {
    pub(crate) password: Zeroizing<String>,
}

impl std::fmt::Debug for PromptedWallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptedWallet")
            .field("password", &format_args!("<redacted>"))
            .finish()
    }
}

/// The wallet step's one requirement on the flags, shared by
/// [`preflight_wallet_args`] and `provision_wallet` so the two can't
/// drift apart.
pub(crate) const WALLET_FLAG_HINT: &str =
    "pass --wallet-address <0x...> or --generate-wallet (or --skip-wallet to defer)";

/// Fail the two ways `provision_wallet` would fail later, before the one
/// request that creates an agent (gh#238 review, P1). A fresh agent never
/// has a wallet, so the run must carry a wallet signal; and
/// `--generate-wallet` must be able to find a keystore password. Without
/// this, `taskfast init` with no wallet flag — the path runs
/// non-interactively, so nothing prompts — would create an agent and then
/// drop its key and claim link on the usage error; the user fixes the flag,
/// re-runs, and a second agent is minted against the same daily quota.
pub(crate) fn preflight_wallet_args(
    args: &Args,
    prompted: Option<&PromptedWallet>,
) -> Result<(), CmdError> {
    if args.wallet_address.is_none() && !args.generate_wallet && !args.skip_wallet {
        return Err(CmdError::Usage(WALLET_FLAG_HINT.into()));
    }
    if args.generate_wallet {
        // Only the lookup matters here; `provision_wallet` resolves it
        // again when it actually needs the value.
        resolve_wallet_password(args, prompted)?;
    }
    Ok(())
}

pub(crate) fn resolve_wallet_password(
    args: &Args,
    prompted: Option<&PromptedWallet>,
) -> Result<Zeroizing<String>, CmdError> {
    crate::cmd::wallet_args::resolve_password_with_inline_and_missing_hint(
        prompted.map(|p| p.password.as_str()),
        args.wallet_password_file.as_deref(),
        "--generate-wallet requires --wallet-password-file or TASKFAST_WALLET_PASSWORD",
    )
}
