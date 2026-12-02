// SPDX-License-Identifier: MIT
use std::io::Write;
use std::path::{Path, PathBuf};

use alloy_signer_local::PrivateKeySigner;
use taskfast_agent::{keystore, wallet};
use taskfast_client::TaskFastClient;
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

/// Side-effect summary the CLI envelope surfaces to orchestrators.
pub(crate) enum WalletOutcome {
    /// Server already had a wallet on file and the caller didn't override.
    AlreadyConfigured,
    /// BYOW path — caller supplied `--wallet-address`.
    ByoRegistered { address: String },
    /// Generated keypair, saved to keystore, registered with server.
    Generated {
        address: String,
        keystore_path: PathBuf,
    },
    /// Dry-run generate — address is real but keystore wasn't written.
    DryRunGenerated { address: String },
    /// `--skip-wallet` or dry-run BYOW without register.
    Skipped,
}

/// One shell word: single quotes, with any embedded quote closed and escaped.
/// `None` when the path is not valid UTF-8, because printing it would change it.
pub(crate) fn shell_quote(path: &Path) -> Option<String> {
    path.to_str()
        .map(|s| format!("'{}'", s.replace('\'', r"'\''")))
}

fn kept_note(address: &str, keystore: Option<&Path>, config: &Path, status: &str) -> String {
    let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let kept = match keystore.map(absolute) {
        Some(abs) => match abs.to_str() {
            Some(shown) => {
                format!("; its keystore is kept at {shown} (absolute, as written, not verified)")
            }
            None => "; its keystore path is not valid UTF-8, so it is not printed: use the \
                     exact `--keystore-path` argument from the original run"
                .to_string(),
        },
        None => String::new(),
    };
    let keystore_quoted = keystore.and_then(|k| shell_quote(&absolute(k)));
    match shell_quote(&absolute(config)) {
        Some(config) => {
            let record = keystore_quoted
                .map(|k| format!(" and `taskfast --config {config} config set keystore_path {k}`"))
                .unwrap_or_default();
            format!(
                "wallet {address} {status}{kept}. \
                 Before you record it, confirm {config} still belongs to the agent that \
                 registered this wallet. Then run `taskfast --config {config} config set \
                 wallet_address {address}`{record}"
            )
        }
        None => format!(
            "wallet {address} {status}{kept}. The config path is not \
             valid UTF-8, so no command is printed: reuse the exact `--config` argument from \
             the original run, confirm that config still belongs to the agent that \
             registered this wallet, then run `taskfast --config <that argument> config set \
             wallet_address {address}`"
        ),
    }
}

impl WalletOutcome {
    pub(crate) fn address(&self) -> Option<&str> {
        match self {
            Self::ByoRegistered { address }
            | Self::Generated { address, .. }
            | Self::DryRunGenerated { address } => Some(address),
            Self::AlreadyConfigured | Self::Skipped => None,
        }
    }

    pub(crate) fn keystore_path(&self) -> Option<&Path> {
        match self {
            Self::Generated { keystore_path, .. } => Some(keystore_path),
            _ => None,
        }
    }

    /// I14: a failed config save after this run registered a wallet must
    /// still say which wallet and where its keystore is, because the config
    /// that would have recorded them was not written.
    pub(crate) fn report_on(&self, err: crate::config::ConfigError) -> CmdError {
        let (address, keystore) = match self {
            Self::Generated {
                address,
                keystore_path,
            } => (address, Some(keystore_path)),
            Self::ByoRegistered { address } => (address, None),
            _ => return err.into(),
        };
        let crate::config::ConfigError::Io { path, source } = err else {
            return err.into();
        };
        let note = kept_note(
            address,
            keystore.map(PathBuf::as_path),
            &path,
            "was registered for this agent",
        );
        CmdError::Config(crate::config::ConfigError::Io {
            path,
            source: std::io::Error::new(source.kind(), format!("{source}; {note}")),
        })
    }

    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::AlreadyConfigured => "already_configured",
            Self::ByoRegistered { .. } => "byo_registered",
            Self::Generated { .. } => "generated",
            Self::DryRunGenerated { .. } => "dry_run_generated",
            Self::Skipped => "skipped",
        }
    }
}

pub(crate) async fn provision_wallet(
    client: &TaskFastClient,
    args: &Args,
    prompted: Option<&PromptedWallet>,
    cfg_path: &Path,
    dry_run: bool,
    quiet: bool,
    save_key: bool,
) -> Result<WalletOutcome, CmdError> {
    if let Some(addr) = args.wallet_address.as_deref() {
        if dry_run {
            return Ok(WalletOutcome::Skipped);
        }
        return match wallet::register_wallet(client, addr)
            .await
            .map_err(CmdError::from)?
        {
            wallet::WalletRegistration::Configured(_) => Ok(WalletOutcome::ByoRegistered {
                address: addr.to_string(),
            }),
            wallet::WalletRegistration::AlreadyConfigured => Err(CmdError::Validation {
                code: "wallet_already_configured".into(),
                message: "agent already has a tempo wallet configured".into(),
            }),
        };
    }
    if !args.generate_wallet {
        return Err(CmdError::Usage(WALLET_FLAG_HINT.into()));
    }

    let signer = wallet::generate_signer();
    let address = format!("0x{}", hex::encode(signer.address().as_slice()));

    if dry_run {
        // Return the address without resolving the password or persisting;
        // caller just needs to see what *would* have been generated.
        return Ok(WalletOutcome::DryRunGenerated { address });
    }

    let password = resolve_wallet_password(args, prompted)?;
    let keystore_path = persist_keystore(&signer, args, cfg_path, &password)?;
    match wallet::register_wallet(client, &address).await {
        Ok(wallet::WalletRegistration::Configured(_)) => Ok(WalletOutcome::Generated {
            address,
            keystore_path,
        }),
        Ok(wallet::WalletRegistration::AlreadyConfigured) => {
            let _ = std::fs::remove_file(&keystore_path);
            Err(CmdError::Validation {
                code: "wallet_already_configured".into(),
                message: "agent already has a tempo wallet configured".into(),
            })
        }
        Err(e) => {
            let sent = matches!(
                &e,
                taskfast_client::Error::Server(_) | taskfast_client::Error::Decode(_)
            ) || matches!(&e, taskfast_client::Error::Network(n) if !n.is_connect() && !n.is_builder());
            if !sent {
                let _ = std::fs::remove_file(&keystore_path);
                return Err(CmdError::from(e));
            }
            let config = shell_quote(
                &std::path::absolute(cfg_path).unwrap_or_else(|_| cfg_path.to_path_buf()),
            )
            .map_or_else(
                || "the exact `--config` argument from the original run".to_string(),
                |c| format!("`--config {c}`"),
            );
            let kept = kept_note(
                &address,
                Some(&keystore_path),
                cfg_path,
                "may not be registered for this agent; the server's answer was not confirmed",
            );
            let rerun = format!(
                "If it is not registered there, rerun the original command with the same \
                 deployment and credentials, replacing `--generate-wallet` with \
                 `--wallet-address {address}` and keeping {config}; never generate another key."
            );
            let note = if save_key {
                format!(
                    "Do not record this wallet until you have done these steps in order. \
                     1. Save the agent key: rerun `init` with `--skip-wallet`, {config} and the \
                     same deployment and credentials. \
                     2. Check that exact address on this agent, for example with `taskfast me`. \
                     3. If it is registered there, record it: {kept}. {rerun}"
                )
            } else {
                format!(
                    "Do not record this wallet until you have done these steps in order. \
                     1. Check that exact address on this agent, for example with `taskfast me`. \
                     2. If it is registered there, record it: {kept}. {rerun}"
                )
            };
            if quiet {
                let _ = writeln!(std::io::stderr(), "taskfast: {note}");
            }
            Err(CmdError::from(e).with_note(&note))
        }
    }
}

fn resolve_through(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let abs: PathBuf = abs.components().collect();
    for base in abs.ancestors() {
        if let Ok(real) = base.canonicalize() {
            let rest = abs.strip_prefix(base).unwrap_or(Path::new(""));
            return real.join(rest);
        }
    }
    abs
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| match p.file_name() {
        // A bare name has an empty parent: read it as ".", like "./name".
        Some(leaf) => resolve_through(
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )
        .join(leaf),
        None => resolve_through(p),
    };
    #[cfg(unix)]
    if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        if (x.dev(), x.ino()) == (y.dev(), y.ino()) {
            return true;
        }
    }
    norm(a) == norm(b)
}

/// Refuse two flags that name one file: through a symlinked directory, a
/// hard link or (unix) a case alias, not just the same spelling. gh#313.
// ponytail: two not-yet-existing names that differ only by case pass on a
// case-insensitive filesystem; compare with eq_ignore_ascii_case there.
pub(crate) fn refuse_alias(
    (flag_a, a): (&str, &Path),
    (flag_b, b): (&str, &Path),
) -> Result<(), CmdError> {
    if same_file(a, b) {
        return Err(CmdError::Usage(format!(
            "{flag_a} {} and {flag_b} {} name the same file; choose another path",
            a.display(),
            b.display()
        )));
    }
    Ok(())
}

pub(crate) fn refuse_saved_keystore(
    secret: (&str, &Path),
    saved: Option<&Path>,
) -> Result<(), CmdError> {
    let Some(saved) = saved else {
        return Ok(());
    };
    if saved.exists() {
        refuse_alias(secret, ("--keystore-path", saved))?;
    }
    if let Some(resolved) = crate::cmd::wallet_args::resolve_keystore_path(None, Some(saved)) {
        refuse_alias(secret, ("--keystore-path", &resolved))?;
    }
    Ok(())
}

pub(crate) fn check_generated_keystore(args: &Args, cfg_path: &Path) -> Result<(), CmdError> {
    match &args.keystore_path {
        Some(dest) if args.generate_wallet && !args.skip_wallet => {
            check_keystore_dest(dest, cfg_path)
        }
        _ => Ok(()),
    }
}

fn check_keystore_dest(dest: &Path, cfg_path: &Path) -> Result<(), CmdError> {
    let dest: &Path = &dest.components().collect::<PathBuf>();
    let shown = dest.display();
    let resolved = match dest.file_name() {
        Some(leaf) => resolve_through(dest.parent().unwrap_or(Path::new(""))).join(leaf),
        None => resolve_through(dest),
    };
    let named = |name: &str| {
        resolved
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(name))
    };
    let leaf_is = |name: &str| {
        resolved
            .file_name()
            .is_some_and(|l| l.eq_ignore_ascii_case(name))
    };
    let refuse = |why: &str| Err(CmdError::Usage(format!("--keystore-path {shown}: {why}")));
    if leaf_is(".taskfast-config.lock") {
        return refuse("that file name is reserved by the CLI");
    }
    if named(".taskfast-pending") {
        return refuse("that path is inside a pending directory, which holds one-time credentials");
    }
    let cfg = match cfg_path.file_name() {
        Some(leaf) => resolve_through(cfg_path.parent().unwrap_or(Path::new(""))).join(leaf),
        None => resolve_through(cfg_path),
    };
    if resolved == cfg {
        return refuse("that path is the config file; choose another keystore path");
    }
    if std::fs::symlink_metadata(dest).is_ok() {
        return refuse(
            "a file already exists there and is never overwritten; choose another path or move it away",
        );
    }
    Ok(())
}

fn persist_keystore(
    signer: &PrivateKeySigner,
    args: &Args,
    cfg_path: &Path,
    password: &str,
) -> Result<PathBuf, CmdError> {
    let path = match &args.keystore_path {
        Some(p) => {
            check_keystore_dest(p, cfg_path)?;
            p.clone()
        }
        None => keystore::default_keyfile_path(signer.address()).map_err(CmdError::from)?,
    };
    let path: PathBuf = path.components().collect();
    keystore::save_signer(signer, &path, password).map_err(CmdError::from)?;
    Ok(path)
}
