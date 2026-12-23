// SPDX-License-Identifier: MIT
//! JSON config file for the `taskfast` CLI.
//!
//! Persistent state written by `taskfast init` (and edited via
//! `taskfast config set`) so subsequent subcommands work in a fresh
//! shell without sourcing anything.
//!
//! # Layout
//!
//! Default path: `./.taskfast/config.json` (project-local). Override via
//! the global `--config <path>` flag or `TASKFAST_CONFIG` env var.
//!
//! # Precedence
//!
//! `Ctx::from_cli_and_config` (see `cmd/mod.rs`) layers values as:
//!
//! ```text
//! clap flag > env var > config file > default
//! ```
//!
//! Clap already folds flag > env via `env = "..."`. The config file sits
//! one rung under that, so omitting a field in JSON never surprises a
//! caller who passed the flag.
//!
//! # Forward-compat
//!
//! `schema_version` is a `u32` that starts at `CURRENT_SCHEMA_VERSION`.
//! Unknown fields are tolerated (default serde behaviour). A file with a
//! newer `schema_version` logs a warning and loads what it recognises —
//! it does not fail, so an older CLI doesn't brick a newer config dir.
//!
//! # Secrets
//!
//! `api_key` lives in this file, and so does `claim_url` for an agent
//! created without an account (gh#238) — opening that link and signing in
//! makes the opener the agent's owner, so it is a bearer credential like
//! the key. The file is written mode `0600` on unix (atomic temp + rename)
//! and the containing `.taskfast/` directory is intended to be git-ignored.
//! `taskfast config show` masks both unless `--reveal` is passed.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::Environment;

/// Default project-local path, relative to the CWD.
pub const DEFAULT_CONFIG_PATH: &str = ".taskfast/config.json";

/// Current on-disk schema version. Bump when a field changes shape in a
/// way a reader needs to special-case; additive fields don't need a bump
/// because serde `#[serde(default)]` already handles missing keys.
///
/// v2: dropped `api_base` and `network` — both derived from `environment`
/// at runtime via [`crate::Environment::api_base`] and
/// [`crate::Environment::network`]. Files at v1 with either key present
/// hard-error in [`Config::load`] with a migration hint.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// Keys removed at schema v2. Loading a file that still carries any of
/// these triggers [`ConfigError::LegacyFields`] so a stale config never
/// silently misroutes traffic post-migration.
const LEGACY_REMOVED_KEYS: &[&str] = &["api_base", "network"];

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "config {path} carries removed key(s) {fields:?} — derived from `environment` since \
         schema v2. Run `taskfast config migrate` (or remove the keys + bump `schema_version` \
         to 2 manually) and re-run."
    )]
    LegacyFields { path: PathBuf, fields: Vec<String> },
}

pub(crate) type ConfigBaseline = Option<Vec<u8>>;

/// A config file as parsed JSON plus the exact bytes it was read from.
pub type RawConfig = (serde_json::Value, Vec<u8>);

pub(crate) struct ConfigStage {
    path: PathBuf,
    staged: Option<crate::state_store::StagedWrite>,
    baseline: Option<ConfigBaseline>,
}

impl ConfigStage {
    pub(crate) fn into_parts(self) -> (Option<crate::state_store::StagedWrite>, ConfigBaseline) {
        (self.staged, self.baseline.flatten())
    }

    pub(crate) fn with_baseline(mut self, baseline: ConfigBaseline) -> Self {
        self.baseline = Some(baseline);
        self
    }
}

/// Maximum byte size accepted when loading a protected config file (1 MiB).
pub const PROTECTED_CONFIG_MAX_BYTES: usize = 1024 * 1024;

/// Opaque error returned when protected settings validation fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("protected settings refused")]
pub struct ProtectedSettingsRefused;

/// Compute the 32-byte integrity digest binding `api_base` and exact config bytes.
pub fn protected_settings_digest(api_base: &str, config_bytes: &[u8]) -> [u8; 32] {
    let mut hasher = alloy_primitives::Keccak256::new();
    hasher.update((api_base.len() as u64).to_be_bytes());
    hasher.update(api_base.as_bytes());
    hasher.update(config_bytes);
    hasher.finalize().0
}

fn digests_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_bounded<R: std::io::Read>(reader: R) -> Result<Vec<u8>, ProtectedSettingsRefused> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(PROTECTED_CONFIG_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProtectedSettingsRefused)?;
    if bytes.len() > PROTECTED_CONFIG_MAX_BYTES {
        return Err(ProtectedSettingsRefused);
    }
    Ok(bytes)
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct ProtectedFileMeta {
    file_type: rustix::fs::FileType,
    single_link: bool,
    uid: u32,
    mode: rustix::fs::Mode,
}

#[cfg(unix)]
impl ProtectedFileMeta {
    fn from_stat(st: &rustix::fs::Stat) -> Self {
        Self {
            file_type: rustix::fs::FileType::from_raw_mode(st.st_mode),
            single_link: st.st_nlink == 1,
            uid: st.st_uid,
            mode: rustix::fs::Mode::from_raw_mode(st.st_mode),
        }
    }
}

#[cfg(unix)]
fn check_protected_file_meta(
    meta: ProtectedFileMeta,
    euid: u32,
) -> Result<(), ProtectedSettingsRefused> {
    use rustix::fs::{FileType, Mode};
    let forbidden = Mode::RGRP | Mode::WGRP | Mode::XGRP | Mode::ROTH | Mode::WOTH | Mode::XOTH;
    if meta.file_type != FileType::RegularFile
        || !meta.single_link
        || meta.uid != euid
        || meta.mode.intersects(forbidden)
    {
        return Err(ProtectedSettingsRefused);
    }
    Ok(())
}

#[cfg(unix)]
fn check_protected_config_path(path: &Path) -> Result<(), ProtectedSettingsRefused> {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let raw_bytes = path.as_os_str().as_bytes();
    if raw_bytes.is_empty()
        || raw_bytes.ends_with(b"/")
        || raw_bytes.ends_with(b"/.")
        || raw_bytes.ends_with(b"/..")
        || crate::state_store::is_stream_alias(path)
        || crate::state_store::StateStore::from_config_path(path).is_ephemeral()
    {
        return Err(ProtectedSettingsRefused);
    }

    let comps: Vec<Component<'_>> = path.components().collect();
    let Some((last, parents)) = comps.split_last() else {
        return Err(ProtectedSettingsRefused);
    };
    if !matches!(last, Component::Normal(_)) {
        return Err(ProtectedSettingsRefused);
    }
    for comp in parents {
        if matches!(comp, Component::ParentDir | Component::Prefix(_)) {
            return Err(ProtectedSettingsRefused);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_protected_config_file(path: &Path) -> Result<std::fs::File, ProtectedSettingsRefused> {
    use rustix::fs::{fstat, open, openat, statat, AtFlags, Mode, OFlags};
    use std::path::Component;

    check_protected_config_path(path)?;

    let comps: Vec<Component<'_>> = path.components().collect();
    let Some((last, parents)) = comps.split_last() else {
        return Err(ProtectedSettingsRefused);
    };
    let Component::Normal(leaf) = last else {
        return Err(ProtectedSettingsRefused);
    };

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let is_abs = matches!(parents.first(), Some(Component::RootDir));
    let root = if is_abs { "/" } else { "." };
    let mut dir = open(root, dir_flags, Mode::empty()).map_err(|_| ProtectedSettingsRefused)?;

    for comp in parents {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => return Err(ProtectedSettingsRefused),
            Component::Normal(seg) => {
                dir = openat(&dir, *seg, dir_flags, Mode::empty())
                    .map_err(|_| ProtectedSettingsRefused)?;
            }
        }
    }

    let euid = rustix::process::geteuid().as_raw();
    let pre =
        statat(&dir, *leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ProtectedSettingsRefused)?;
    check_protected_file_meta(ProtectedFileMeta::from_stat(&pre), euid)?;

    let fd = openat(
        &dir,
        *leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| ProtectedSettingsRefused)?;
    let st = fstat(&fd).map_err(|_| ProtectedSettingsRefused)?;
    check_protected_file_meta(ProtectedFileMeta::from_stat(&st), euid)?;
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_protected_config_file(_path: &Path) -> Result<std::fs::File, ProtectedSettingsRefused> {
    Err(ProtectedSettingsRefused)
}

#[cfg(unix)]
fn read_config_text(path: &Path) -> std::io::Result<String> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, fstat, open, FileType, Mode, OFlags};
    use std::io::Read;
    if crate::state_store::is_stream_alias(path) {
        return std::fs::read_to_string(path);
    }
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let st = fstat(&fd).map_err(std::io::Error::from)?;
    if FileType::from_raw_mode(st.st_mode) == FileType::Fifo {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path is a FIFO; point --config at a regular file",
        ));
    }
    let flags = fcntl_getfl(&fd).map_err(std::io::Error::from)?;
    fcntl_setfl(&fd, flags - OFlags::NONBLOCK).map_err(std::io::Error::from)?;
    let mut text = String::new();
    std::fs::File::from(fd).read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(not(unix))]
fn read_config_text(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// On-disk config. Every runtime field is `Option` so the file stays
/// small and a partially-configured project can still round-trip.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// On-disk schema version (`CURRENT_SCHEMA_VERSION` for fresh
    /// writes). A `0` value means "not set" and is normalized to
    /// `CURRENT_SCHEMA_VERSION` on save.
    #[serde(skip_serializing_if = "is_zero")]
    pub schema_version: u32,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<Environment>,

    /// Agent API key. Secret — the file is written `0600`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_address: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub keystore_path: Option<PathBuf>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,

    /// Where a person claims an agent that `taskfast init` created without
    /// an account (`POST /new`, gh#238). `None` for every other agent:
    /// one minted from a PAT is claimed from the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_url: Option<String>,

    /// ISO 8601 time the unclaimed agent's key stops working, as the
    /// server reported it next to [`Self::claim_url`] (72 hours after
    /// creation at the time of writing). A person must claim before then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_secret_path: Option<PathBuf>,

    /// Require `--yes` when the requested `post` budget exceeds this threshold.
    /// Decimal string in the same units as `--budget` (e.g. `"1000"` = 1000 USDC).
    /// `None` disables the gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm_above_budget: Option<String>,

    /// Default `--verbose` log encoding. Accepts `"json"` or `"text"`.
    /// `None` = `"text"`. CLI flag and env var (`TASKFAST_LOG_FORMAT`)
    /// still win over this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_format: Option<String>,

    /// Receipt-polling ceiling for `escrow sign`. Human-readable
    /// duration. `None` = network-aware default (3min mainnet,
    /// 1min testnet). Flag `--receipt-timeout` and env var
    /// `TASKFAST_RECEIPT_TIMEOUT` still win over this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_timeout: Option<String>,
}

// `skip_serializing_if` is required by serde to take `&T`, so clippy's
// pass-by-value lint is a false positive here.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(v: &u32) -> bool {
    *v == 0
}

impl Config {
    /// Parse the JSON at `path`. Missing file → `Config::default()`
    /// (callers treat absence the same as an empty config). Newer
    /// `schema_version` values log a warning via `tracing::warn!` and
    /// load what they recognise.
    ///
    /// Hard-errors with [`ConfigError::LegacyFields`] when the on-disk
    /// JSON still carries any key removed at the current schema version
    /// (currently `api_base` and `network`). Stale values would otherwise
    /// silently outrank the `Environment`-derived defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::load_baselined(path).map(|(cfg, _)| cfg)
    }

    pub(crate) fn load_baselined(path: &Path) -> Result<(Self, ConfigBaseline), ConfigError> {
        let Some((raw, src)) = Self::load_raw(path)? else {
            return Ok((Self::default(), None));
        };
        let cfg = Self::from_raw_checked(path, raw)?;
        Ok((cfg, Some(src)))
    }

    fn from_raw_checked(path: &Path, raw: serde_json::Value) -> Result<Self, ConfigError> {
        if let Some(obj) = raw.as_object() {
            let legacy: Vec<String> = LEGACY_REMOVED_KEYS
                .iter()
                .filter(|k| obj.contains_key(**k))
                .map(|k| (*k).to_string())
                .collect();
            if !legacy.is_empty() {
                return Err(ConfigError::LegacyFields {
                    path: path.to_path_buf(),
                    fields: legacy,
                });
            }
        }
        let cfg: Config = serde_json::from_value(raw).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        if cfg.schema_version > CURRENT_SCHEMA_VERSION {
            tracing::warn!(
                file = %path.display(),
                file_version = cfg.schema_version,
                current_version = CURRENT_SCHEMA_VERSION,
                "config schema_version is newer than this CLI — loading recognised fields only"
            );
        }
        Ok(cfg)
    }

    fn parse_checked_bytes(path: &Path, src: &[u8]) -> Result<Self, ConfigError> {
        let raw: serde_json::Value =
            serde_json::from_slice(src).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        Self::from_raw_checked(path, raw)
    }

    /// Read a private regular config file once within [`PROTECTED_CONFIG_MAX_BYTES`],
    /// verify [`protected_settings_digest`] against `expected_digest`, and parse the
    /// verified buffer with the shared v2 schema rules and a required `environment`.
    pub fn load_protected(
        path: &Path,
        api_base: &str,
        expected_digest: &[u8; 32],
    ) -> Result<Self, ProtectedSettingsRefused> {
        if api_base.is_empty() {
            return Err(ProtectedSettingsRefused);
        }
        let file = open_protected_config_file(path)?;
        Self::load_protected_from_reader(path, api_base, expected_digest, file)
    }

    fn load_protected_from_reader<R: std::io::Read>(
        path: &Path,
        api_base: &str,
        expected_digest: &[u8; 32],
        reader: R,
    ) -> Result<Self, ProtectedSettingsRefused> {
        let bytes = read_bounded(reader)?;
        let actual = protected_settings_digest(api_base, &bytes);
        if !digests_equal(&actual, expected_digest) {
            return Err(ProtectedSettingsRefused);
        }
        let cfg = Self::parse_checked_bytes(path, &bytes).map_err(|_| ProtectedSettingsRefused)?;
        if cfg.environment.is_none() {
            return Err(ProtectedSettingsRefused);
        }
        Ok(cfg)
    }

    /// Read and parse the config file once, without any schema checks, and
    /// return the bytes read as the baseline for a later save. `None` when the
    /// file does not exist.
    pub fn load_raw(path: &Path) -> Result<Option<RawConfig>, ConfigError> {
        let src = match read_config_text(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let raw = serde_json::from_str(&src).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Some((raw, src.into_bytes())))
    }

    /// Like [`Self::load`] for `config migrate`: the removed keys are dropped
    /// from the in-memory copy instead of refused, and the parsed file is
    /// returned so the migration does not read the path a second time.
    pub fn load_for_migrate(path: &Path) -> Result<(Self, Option<RawConfig>), ConfigError> {
        let Some((raw, bytes)) = Self::load_raw(path)? else {
            return Ok((Self::default(), None));
        };
        let mut stripped = raw.clone();
        if let Some(obj) = stripped.as_object_mut() {
            for k in LEGACY_REMOVED_KEYS {
                obj.remove(*k);
            }
        }
        let cfg = serde_json::from_value(stripped).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok((cfg, Some((raw, bytes))))
    }

    /// Atomic write: JSON-serialize into a private temp file, then rename it into place.
    ///
    /// On Unix the path is walked from `/` and refused when any directory on it can be
    /// replaced by another user, when a `.taskfast` component is a symlink, or when an
    /// existing file at `path` is a symlink, not regular, hard-linked, not yours or
    /// writable by group or others; every `.taskfast` level is hardened (`0700`,
    /// `.gitignore`). A path of exactly `/dev/null` is ephemeral and nothing is written.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.commit_staged(Self::stage(path)?).map(drop)
    }

    pub(crate) fn save_reporting(
        &self,
        path: &Path,
        baseline: ConfigBaseline,
    ) -> Result<bool, ConfigError> {
        self.commit_staged(Self::stage(path)?.with_baseline(baseline))
    }

    pub(crate) fn ensure_writable(&self, path: &Path) -> Result<(), ConfigError> {
        if self.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "config {} has schema_version {}, newer than this CLI's {}; refusing \
                         to save because it would drop fields this CLI does not know. Upgrade \
                         taskfast-cli and re-run.",
                        path.display(),
                        self.schema_version,
                        CURRENT_SCHEMA_VERSION
                    ),
                ),
            });
        }
        Ok(())
    }

    pub(crate) fn body(&self, path: &Path) -> Result<Vec<u8>, ConfigError> {
        self.ensure_writable(path)?;
        let mut to_write = self.clone();
        if to_write.schema_version == 0 {
            to_write.schema_version = CURRENT_SCHEMA_VERSION;
        }
        serde_json::to_vec_pretty(&to_write).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    pub(crate) fn stage(path: &Path) -> Result<ConfigStage, ConfigError> {
        let io = |source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        };
        if crate::state_store::StateStore::from_config_path(path).is_ephemeral() {
            return Ok(ConfigStage {
                path: path.to_path_buf(),
                staged: None,
                baseline: None,
            });
        }
        #[cfg(unix)]
        let staged = Some(crate::state_store::StateStore::stage_config(path).map_err(io)?);
        #[cfg(not(unix))]
        let staged = {
            let _ = io;
            None
        };
        Ok(ConfigStage {
            path: path.to_path_buf(),
            staged,
            baseline: None,
        })
    }

    pub(crate) fn commit_staged(&self, stage: ConfigStage) -> Result<bool, ConfigError> {
        self.commit_with(stage)
    }

    fn commit_with(&self, stage: ConfigStage) -> Result<bool, ConfigError> {
        let body = self.body(&stage.path)?;
        Self::commit_body(stage, &body)
    }

    /// Save `body` as the file's exact JSON text through the same guarded
    /// write as [`Self::save_reporting`].
    pub(crate) fn save_body_reporting(
        body: &[u8],
        path: &Path,
        baseline: ConfigBaseline,
    ) -> Result<bool, ConfigError> {
        Self::commit_body(Self::stage(path)?.with_baseline(baseline), body)
    }

    fn commit_body(stage: ConfigStage, body: &[u8]) -> Result<bool, ConfigError> {
        let ConfigStage {
            path,
            staged,
            baseline,
        } = stage;
        if crate::state_store::StateStore::from_config_path(&path).is_ephemeral() {
            return Ok(false);
        }
        let io = |source: std::io::Error| ConfigError::Io {
            path: path.clone(),
            source,
        };
        match staged {
            Some(staged) => match baseline {
                Some(baseline) => staged.commit_guarded(body, baseline),
                None => staged.commit(body),
            }
            .map(|()| true)
            .map_err(io),
            None => {
                #[cfg(not(unix))]
                {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        crate::state_store::StateStore::ensure_dir_path(parent).map_err(io)?;
                    }
                    crate::state_store::StateStore::atomic_write_file(&path, &body)
                        .map(|()| true)
                        .map_err(io)
                }
                #[cfg(unix)]
                Ok(false)
            }
        }
    }

    /// Default file path, rooted in the caller's current working
    /// directory. Used when neither `--config` nor `TASKFAST_CONFIG`
    /// is supplied.
    pub fn default_path() -> PathBuf {
        PathBuf::from(DEFAULT_CONFIG_PATH)
    }
}

// Serde support for `Environment` — declared here (not in lib.rs) so the
// config module owns its serialization contract. If the enum ever grows
// a runtime variant that shouldn't be persisted, the mapping stays
// local.
impl Serialize for Environment {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(match self {
            Self::Prod => "prod",
            Self::Staging => "staging",
            Self::Local => "local",
        })
    }
}

impl<'de> Deserialize<'de> for Environment {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let s = String::deserialize(de)?;
        match s.as_str() {
            "prod" | "production" => Ok(Self::Prod),
            "staging" => Ok(Self::Staging),
            "local" => Ok(Self::Local),
            other => Err(serde::de::Error::custom(format!(
                "unknown environment {other:?}; expected prod | staging | local"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample() -> Config {
        Config {
            schema_version: CURRENT_SCHEMA_VERSION,
            environment: Some(Environment::Local),
            api_key: Some("am_live_secret".into()),
            wallet_address: Some("0xabc".into()),
            keystore_path: Some(PathBuf::from("/tmp/keystore.json")),
            agent_id: Some("agent_123".into()),
            claim_url: Some("https://taskfast.app/new/claim?claim_token=tok".into()),
            claim_expires_at: Some("2026-11-26T17:48:51Z".into()),
            webhook_url: Some("https://example.com/hook".into()),
            webhook_secret_path: Some(PathBuf::from("/tmp/hook.secret")),
            confirm_above_budget: Some("1000".into()),
            log_format: Some("json".into()),
            receipt_timeout: Some("3min".into()),
        }
    }

    #[test]
    fn save_refuses_newer_schema_and_leaves_file_untouched() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let src = format!(
            "{{\"schema_version\":{},\"wallet_address\":\"0xabc\",\"future_field\":{{\"a\":1}}}}",
            CURRENT_SCHEMA_VERSION + 1
        );
        fs::write(&path, &src).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut cfg = Config::load(&path).expect("newer schema still loads");
        cfg.wallet_address = Some("0xdef".into());
        let err = cfg.save(&path).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Io { source, .. } if source.kind() == std::io::ErrorKind::InvalidInput),
            "{err}"
        );
        let msg = err.to_string();
        assert!(msg.contains(&path.display().to_string()), "{msg}");
        assert!(
            msg.contains(&(CURRENT_SCHEMA_VERSION + 1).to_string()),
            "{msg}"
        );
        assert!(msg.contains("Upgrade"), "{msg}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }

    #[test]
    fn save_current_schema_still_overwrites() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        sample().save(&path).unwrap();
        let mut cfg = Config::load(&path).unwrap();
        cfg.wallet_address = Some("0xdef".into());
        cfg.save(&path).unwrap();
        assert_eq!(
            Config::load(&path).unwrap().wallet_address.as_deref(),
            Some("0xdef")
        );
    }

    #[test]
    fn load_missing_file_returns_default() {
        let tmp = crate::state_store::private_tempdir();
        let missing = tmp.path().join("nope.json");
        let cfg = Config::load(&missing).expect("missing file is default, not error");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn roundtrip_preserves_every_field() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("sub").join("config.json");
        let original = sample();
        original.save(&path).expect("save");
        let loaded = Config::load(&path).expect("load");
        assert_eq!(loaded, original);
    }

    #[test]
    fn save_zero_schema_version_is_normalized_to_current() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let cfg = Config {
            wallet_address: Some("0xabc".into()),
            ..Config::default()
        };
        assert_eq!(cfg.schema_version, 0);
        cfg.save(&path).expect("save");
        let loaded = Config::load(&path).expect("load");
        assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn save_creates_missing_parent_dir() {
        let tmp = crate::state_store::private_tempdir();
        let nested = tmp.path().join("a").join("b").join("config.json");
        sample().save(&nested).expect("save into nested path");
        assert!(nested.exists());
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_parent_directory_to_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::state_store::private_tempdir();
        let cfg_dir = tmp.path().join(".taskfast");
        let path = cfg_dir.join("config.json");
        sample().save(&path).expect("save");
        let mode = fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            ".taskfast/ must be 0700 so other users on the host can't \
             list the keystore + webhook secret + API key"
        );
    }

    #[test]
    fn save_writes_gitignore_star_in_config_dir() {
        // gh#78: the dir holding the plaintext api_key must be git-ignored
        // by default so a `taskfast init` inside a repo can't leak it.
        let tmp = crate::state_store::private_tempdir();
        let cfg_dir = tmp.path().join(".taskfast");
        let path = cfg_dir.join("config.json");
        sample().save(&path).expect("save");
        let gi = fs::read_to_string(cfg_dir.join(".gitignore")).expect(".gitignore written");
        assert_eq!(gi.trim(), "*");
    }

    #[test]
    fn save_to_overridden_path_does_not_write_gitignore() {
        // gh#78 review: `--config ./config.json` must NOT drop a `.gitignore`
        // of `*` into an arbitrary dir (e.g. the repo root, which would
        // ignore the whole tree). Only the conventional `.taskfast/` dir is
        // auto-ignored.
        let tmp = crate::state_store::private_tempdir();
        let dir = tmp.path().join("some-project");
        let path = dir.join("config.json");
        sample().save(&path).expect("save");
        assert!(path.exists(), "config still written");
        assert!(
            !dir.join(".gitignore").exists(),
            "no .gitignore in a non-.taskfast dir"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_nested_hardens_every_taskfast_ancestor() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join(".taskfast/team/config.json");
        sample().save(&path).expect("save");
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&tmp.path().join(".taskfast")), 0o700);
        assert_eq!(mode(&tmp.path().join(".taskfast/team")), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(
            fs::read_to_string(tmp.path().join(".taskfast/.gitignore")).unwrap(),
            "*\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_does_not_block_on_a_fifo() {
        let tmp = crate::state_store::private_tempdir();
        let fifo = tmp.path().join("config.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Config::load(&fifo).is_err());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn load_does_not_block_on_a_fifo_with_an_open_writer() {
        let tmp = crate::state_store::private_tempdir();
        let fifo = tmp.path().join("config.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let _writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Config::load(&path).is_err());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_save_from_a_stale_baseline_is_refused_and_a_fresh_one_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"agent_id":"one"}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (mut cfg, baseline) = Config::load_baselined(&path).unwrap();
        assert_eq!(
            baseline.as_deref(),
            Some(br#"{"agent_id":"one"}"#.as_slice())
        );
        std::fs::write(&path, r#"{"agent_id":"two"}"#).unwrap();
        cfg.agent_id = Some("mine".into());
        let err = cfg.save_reporting(&path, baseline).unwrap_err().to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"agent_id":"two"}"#
        );

        let (mut cfg, baseline) = Config::load_baselined(&path).unwrap();
        cfg.agent_id = Some("mine".into());
        assert!(cfg.save_reporting(&path, baseline).unwrap());
        assert_eq!(
            Config::load(&path).unwrap().agent_id.as_deref(),
            Some("mine")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_config_missing_at_load_that_appears_before_the_save_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = tmp.path().join("config.json");

        let (mut cfg, baseline) = Config::load_baselined(&path).unwrap();
        assert_eq!(baseline, None);
        std::fs::write(&path, r#"{"agent_id":"theirs"}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        cfg.agent_id = Some("mine".into());

        let err = cfg.save_reporting(&path, baseline).unwrap_err().to_string();

        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"agent_id":"theirs"}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_config_over_the_webhook_secret_limit_still_saves() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = tmp.path().join("config.json");
        let big = format!(r#"{{"agent_id":"one","pad":"{}"}}"#, "x".repeat(100 * 1024));
        std::fs::write(&path, &big).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (mut cfg, baseline) = Config::load_baselined(&path).unwrap();
        cfg.api_key = None;
        cfg.agent_id = Some("two".into());

        assert!(cfg.save_reporting(&path, baseline).unwrap());
        assert_eq!(
            Config::load(&path).unwrap().agent_id.as_deref(),
            Some("two")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn load_waits_for_a_terminal_that_supplies_input_after_the_open() {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
        use std::io::Write;
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = PathBuf::from(std::ffi::OsString::from(
            String::from_utf8(ptsname(&master, Vec::new()).unwrap().into_bytes()).unwrap(),
        ));
        let keep = open(&slave, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = slave.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Config::load(&reader));
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut master = std::fs::File::from(master);
        master
            .write_all(b"{\"agent_id\": \"from-tty\"}\n\x04")
            .unwrap();
        let loaded = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        drop(keep);
        assert_eq!(loaded.unwrap().agent_id.as_deref(), Some("from-tty"));
    }

    #[test]
    fn save_to_dev_null_writes_nothing() {
        sample()
            .save(Path::new("/dev/null"))
            .expect("ephemeral save");
    }

    #[test]
    fn save_does_not_clobber_existing_gitignore() {
        // A user who customized .gitignore keeps it — we only create when absent.
        let tmp = crate::state_store::private_tempdir();
        let cfg_dir = tmp.path().join(".taskfast");
        fs::create_dir_all(&cfg_dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            &cfg_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        fs::write(cfg_dir.join(".gitignore"), "# mine\nconfig.json\n").unwrap();
        sample().save(&cfg_dir.join("config.json")).expect("save");
        let gi = fs::read_to_string(cfg_dir.join(".gitignore")).unwrap();
        assert_eq!(gi, "# mine\nconfig.json\n", "existing .gitignore preserved");
    }

    #[test]
    fn unknown_fields_are_tolerated() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let body = r#"{
            "schema_version": 2,
            "wallet_address": "0xabc",
            "future_field": "ignored",
            "another": {"nested": true}
        }"#;
        fs::write(&path, body).unwrap();
        let cfg = Config::load(&path).expect("unknown fields should not fail load");
        assert_eq!(cfg.wallet_address.as_deref(), Some("0xabc"));
    }

    #[test]
    fn newer_schema_version_loads_with_warning() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let body = format!(
            r#"{{ "schema_version": {}, "wallet_address": "0xabc" }}"#,
            CURRENT_SCHEMA_VERSION + 5
        );
        fs::write(&path, body).unwrap();
        let cfg = Config::load(&path).expect("newer version still loads");
        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION + 5);
        assert_eq!(cfg.wallet_address.as_deref(), Some("0xabc"));
    }

    #[test]
    fn legacy_api_base_field_hard_errors() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let body = r#"{ "schema_version": 1, "api_base": "https://attacker.example" }"#;
        fs::write(&path, body).unwrap();
        let err = Config::load(&path).expect_err("legacy api_base must be rejected");
        let ConfigError::LegacyFields { fields, .. } = err else {
            panic!("expected LegacyFields, got {err:?}");
        };
        assert_eq!(fields, vec!["api_base".to_string()]);
    }

    #[test]
    fn legacy_network_field_hard_errors() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let body = r#"{ "schema_version": 1, "network": "mainnet" }"#;
        fs::write(&path, body).unwrap();
        let err = Config::load(&path).expect_err("legacy network must be rejected");
        let ConfigError::LegacyFields { fields, .. } = err else {
            panic!("expected LegacyFields, got {err:?}");
        };
        assert_eq!(fields, vec!["network".to_string()]);
    }

    #[test]
    fn legacy_error_lists_both_fields_when_present() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let body = r#"{ "api_base": "https://x", "network": "testnet" }"#;
        fs::write(&path, body).unwrap();
        let err = Config::load(&path).expect_err("both legacy fields must be flagged");
        let ConfigError::LegacyFields { fields, .. } = err else {
            panic!("expected LegacyFields, got {err:?}");
        };
        assert!(fields.contains(&"api_base".to_string()));
        assert!(fields.contains(&"network".to_string()));
    }

    #[test]
    fn legacy_error_message_names_migration_command() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{ "api_base": "https://x" }"#).unwrap();
        let msg = Config::load(&path).unwrap_err().to_string();
        assert!(
            msg.contains("taskfast config migrate"),
            "remediation hint must name the migrate command: {msg}"
        );
    }

    #[test]
    fn empty_config_serializes_compactly() {
        // A default config has no runtime fields set — the JSON should
        // be close to `{}` (just an empty object after skip_if).
        let body = serde_json::to_string(&Config::default()).unwrap();
        assert_eq!(body, "{}", "default config should serialize to {{}}");
    }

    #[test]
    fn environment_roundtrip() {
        for env in [Environment::Prod, Environment::Staging, Environment::Local] {
            let cfg = Config {
                environment: Some(env),
                ..Config::default()
            };
            let body = serde_json::to_string(&cfg).unwrap();
            let back: Config = serde_json::from_str(&body).unwrap();
            assert_eq!(back.environment.map(|e| e.as_str()), Some(env.as_str()));
        }
    }

    #[test]
    fn environment_accepts_production_alias() {
        let body = r#"{ "environment": "production" }"#;
        let cfg: Config = serde_json::from_str(body).unwrap();
        assert!(matches!(cfg.environment, Some(Environment::Prod)));
    }

    #[test]
    fn environment_rejects_unknown() {
        let body = r#"{ "environment": "moon" }"#;
        let err = serde_json::from_str::<Config>(body).unwrap_err();
        assert!(err.to_string().contains("moon"));
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_mode_0600_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        sample().save(&path).expect("save");
        let meta = fs::metadata(&path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected mode 0600, got {mode:o}");
    }

    #[test]
    fn parse_error_includes_path() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("bad.json");
        fs::write(&path, "{ not json").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("bad.json"), "error mentions path: {msg}");
    }

    #[cfg(unix)]
    #[test]
    fn protected_file_requires_owner() {
        use rustix::fs::{FileType, Mode};
        let owner = 1000;
        let meta = ProtectedFileMeta {
            file_type: FileType::RegularFile,
            single_link: true,
            uid: owner,
            mode: Mode::RUSR | Mode::WUSR,
        };
        assert_eq!(check_protected_file_meta(meta, owner), Ok(()));
        let other = ProtectedFileMeta {
            uid: owner + 1,
            ..meta
        };
        assert_eq!(
            check_protected_file_meta(other, owner),
            Err(ProtectedSettingsRefused)
        );
    }

    #[cfg(unix)]
    #[test]
    fn protected_path_rejects_parent_segments_and_accepts_plain_paths() {
        for ok in [
            ".taskfast/config.json",
            "./.taskfast/config.json",
            "/tmp/fixture/.taskfast/config.json",
        ] {
            assert_eq!(
                check_protected_config_path(Path::new(ok)),
                Ok(()),
                "expected allowed path: {ok}"
            );
        }
        for bad in [
            "",
            "/",
            ".",
            "..",
            "/tmp/fixture/",
            "/tmp/fixture/.",
            "/tmp/fixture/..",
            "../config.json",
            "a/../config.json",
            "/tmp/a/../b/config.json",
            "/dev/null",
            "/dev/stdin",
        ] {
            assert_eq!(
                check_protected_config_path(Path::new(bad)),
                Err(ProtectedSettingsRefused),
                "expected refused path: {bad}"
            );
        }
    }

    #[test]
    fn read_bounded_stops_at_max_plus_one() {
        struct CountingReader {
            read: usize,
            limit: usize,
        }
        impl std::io::Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let remaining = self.limit.saturating_sub(self.read);
                let n = buf.len().min(remaining);
                buf[..n].fill(b' ');
                self.read += n;
                Ok(n)
            }
        }
        let mut reader = CountingReader {
            read: 0,
            limit: PROTECTED_CONFIG_MAX_BYTES + 1024,
        };
        let err = read_bounded(&mut reader).unwrap_err();
        assert_eq!(err, ProtectedSettingsRefused);
        assert_eq!(reader.read, PROTECTED_CONFIG_MAX_BYTES + 1);
    }
}
