// SPDX-License-Identifier: MIT
//! Unified local state and secret persistence for `.taskfast/` directory.
//!
//! Encapsulates path resolution, directory permissions (0700 on Unix for `.taskfast`),
//! automatic `.gitignore` provisioning, atomic file writes with 0600 permissions from
//! creation, and an ephemeral adapter for test execution with `/dev/null`.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::DEFAULT_CONFIG_PATH;

#[cfg(unix)]
mod safe_fs;

/// A destination file reserved before the action that produces its contents.
#[cfg(unix)]
pub(crate) struct StagedWrite {
    disk: safe_fs::Staged,
}

#[cfg(not(unix))]
pub(crate) enum StagedWrite {}

#[cfg(unix)]
impl StagedWrite {
    pub(crate) fn commit(self, contents: &[u8]) -> io::Result<()> {
        self.disk.commit(contents)
    }

    pub(crate) fn commit_guarded(
        self,
        contents: &[u8],
        baseline: Option<Vec<u8>>,
    ) -> io::Result<()> {
        self.disk.commit_guarded(contents, baseline)
    }
}

#[cfg(not(unix))]
impl StagedWrite {
    pub(crate) fn commit(self, _contents: &[u8]) -> io::Result<()> {
        match self {}
    }

    pub(crate) fn commit_guarded(
        self,
        _contents: &[u8],
        _baseline: Option<Vec<u8>>,
    ) -> io::Result<()> {
        match self {}
    }
}

#[cfg(unix)]
pub(crate) struct AttemptGuard {
    _guard: safe_fs::AttemptGuard,
}

#[cfg(not(unix))]
pub(crate) struct AttemptGuard;

#[cfg(unix)]
pub(crate) type SecretWrite = StagedWrite;

#[cfg(not(unix))]
pub(crate) struct SecretWrite(PathBuf);

#[cfg(not(unix))]
impl SecretWrite {
    pub(crate) fn commit(self, contents: &[u8]) -> io::Result<()> {
        StateStore::atomic_write_file(&self.0, contents)
    }
}

/// What a minted agent's key record holds beyond the config identity.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct KeyFields {
    pub(crate) api_key: String,
    pub(crate) agent_id: String,
    pub(crate) claim_url: Option<String>,
    pub(crate) claim_expires_at: Option<String>,
    pub(crate) endpoint: String,
    pub(crate) mint: String,
}

/// Binds a key record to the exact base URL the client was built with.
pub(crate) fn endpoint_binding(base_url: &str) -> String {
    hex::encode(alloy_primitives::keccak256(
        base_url.trim_end_matches('/').as_bytes(),
    ))
}

#[cfg(all(unix, test))]
pub(crate) use safe_fs::inject;
#[cfg(unix)]
pub(crate) use safe_fs::{FoundKey, Retired};

#[cfg(not(unix))]
pub(crate) struct FoundKey {
    pub(crate) key: KeyFields,
    pub(crate) path: String,
    pub(crate) uncertain: bool,
}

#[cfg(not(unix))]
pub(crate) struct Retired(String);

#[cfg(not(unix))]
impl Retired {
    pub(crate) fn path(&self) -> &str {
        &self.0
    }

    pub(crate) fn restore(self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(not(unix))]
impl FoundKey {
    pub(crate) fn retire(self) -> io::Result<Retired> {
        Ok(Retired(self.path))
    }
}

/// A key record reserved before the mint; without a pending dir it does nothing.
pub(crate) struct KeyAttempt(#[cfg(unix)] Option<Box<safe_fs::KeyAttempt>>);

impl KeyAttempt {
    pub(crate) fn notes(&self) -> &[String] {
        #[cfg(unix)]
        if let Some(attempt) = &self.0 {
            return attempt.notes();
        }
        &[]
    }

    pub(crate) fn location(&self) -> Option<String> {
        #[cfg(unix)]
        if let Some(attempt) = &self.0 {
            return attempt.location();
        }
        None
    }

    /// Keeps the reserved record as a marker that the server may hold an
    /// agent whose key never arrived; `None` means there is no pending dir.
    pub(crate) fn mark_uncertain(
        self,
        endpoint: String,
        mint: String,
    ) -> io::Result<Option<String>> {
        #[cfg(unix)]
        if let Some(attempt) = self.0 {
            return attempt.mark_uncertain(endpoint, mint).map(Some);
        }
        let _ = (endpoint, mint);
        Ok(None)
    }

    pub(crate) fn store(&mut self, key: KeyFields) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(attempt) = &mut self.0 {
            return attempt.store(key);
        }
        let _ = key;
        Ok(())
    }

    /// Publishes `body` to the config; `false` means nothing was written here.
    pub(crate) fn activate(self, body: &[u8]) -> io::Result<(bool, Vec<String>)> {
        #[cfg(unix)]
        if let Some(attempt) = self.0 {
            return attempt.activate(body);
        }
        let _ = body;
        Ok((false, Vec::new()))
    }
}

pub(crate) struct SecretAttempt(AttemptKind);

enum AttemptKind {
    #[cfg(unix)]
    Pending(Box<safe_fs::SecretAttempt>),
    Plain {
        write: Option<Box<SecretWrite>>,
        dest: Option<PathBuf>,
    },
}

pub(crate) struct SecretSaved {
    pub(crate) persisted: bool,
    pub(crate) pending: Option<String>,
    pub(crate) warnings: Vec<String>,
}

impl SecretAttempt {
    pub(crate) fn notes(&self) -> &[String] {
        match &self.0 {
            #[cfg(unix)]
            AttemptKind::Pending(attempt) => attempt.notes(),
            AttemptKind::Plain { .. } => &[],
        }
    }

    pub(crate) fn save(self, secret: &str) -> io::Result<SecretSaved> {
        match self.0 {
            #[cfg(unix)]
            AttemptKind::Pending(attempt) => attempt.save(secret).map(|saved| SecretSaved {
                persisted: saved.persisted,
                pending: saved.pending,
                warnings: saved.warnings,
            }),
            AttemptKind::Plain { write, dest } => {
                let persisted = match write {
                    Some(write) => {
                        write.commit(secret.as_bytes()).map_err(|e| {
                            let at = dest.map_or_else(String::new, |p| p.display().to_string());
                            io::Error::other(format!(
                                "the webhook secret was lost and could not be saved to {at}: {e}; fix the file path, run `taskfast webhook delete`, then register again to get a new secret"
                            ))
                        })?;
                        true
                    }
                    None => false,
                };
                Ok(SecretSaved {
                    persisted,
                    pending: None,
                    warnings: Vec::new(),
                })
            }
        }
    }
}

pub(crate) fn is_stream_alias(path: &Path) -> bool {
    let numbered = |dir: &str| {
        path.parent() == Some(Path::new(dir))
            && path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    path == Path::new("/dev/stdin") || numbered("/dev/fd") || numbered("/proc/self/fd")
}

#[cfg(unix)]
pub(crate) struct LockGuard(#[allow(dead_code)] rustix::fd::OwnedFd);

#[cfg(not(unix))]
pub(crate) enum LockGuard {}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct PinnedDir {
    dir: std::sync::Arc<safe_fs::VerifiedDir>,
    origin: PathBuf,
}

#[cfg(not(unix))]
#[derive(Clone)]
pub(crate) enum PinnedDir {}

#[cfg(not(unix))]
impl PinnedDir {
    pub(crate) fn stage_asset(&self, _asset: StateAsset) -> io::Result<StagedWrite> {
        match *self {}
    }

    pub(crate) fn append_line(&self, _name: &str, _line: &str) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn rewrite_lines(&self, _name: &str, _ids: &VecDeque<String>) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn verify_leaf(&self, _asset: StateAsset) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn recheck(&self) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn path_of(&self, _name: &str) -> PathBuf {
        match *self {}
    }

    pub(crate) fn read_cursor_strict(&self) -> io::Result<Option<String>> {
        match *self {}
    }

    pub(crate) fn load_seen_lines(&self) -> io::Result<Vec<String>> {
        match *self {}
    }

    pub(crate) fn lock(&self, _name: &str, _wait: bool) -> io::Result<LockGuard> {
        match *self {}
    }

    pub(crate) fn read_asset(&self, _asset: StateAsset) -> io::Result<Option<Vec<u8>>> {
        match *self {}
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn still_named(&self) -> io::Result<()> {
        match *self {}
    }
}

#[cfg(unix)]
impl PinnedDir {
    pub(crate) fn stage_asset(&self, asset: StateAsset) -> io::Result<StagedWrite> {
        self.stage_named(asset.filename())
    }

    fn stage_named(&self, name: &str) -> io::Result<StagedWrite> {
        Ok(StagedWrite {
            disk: safe_fs::stage_in(self.dir.clone(), std::ffi::OsStr::new(name))?,
        })
    }

    pub(crate) fn append_line(&self, name: &str, line: &str) -> io::Result<()> {
        safe_fs::append_line_in(&self.dir, name, line)
    }

    pub(crate) fn rewrite_lines(&self, name: &str, ids: &VecDeque<String>) -> io::Result<()> {
        self.stage_named(name)?.commit(lines_body(ids).as_bytes())
    }

    pub(crate) fn verify_leaf(&self, asset: StateAsset) -> io::Result<()> {
        safe_fs::check_leaf_in(&self.dir, asset.filename())
    }

    pub(crate) fn recheck(&self) -> io::Result<()> {
        safe_fs::recheck_dir(&self.dir)
    }

    pub(crate) fn path_of(&self, name: &str) -> PathBuf {
        safe_fs::shown_in(&self.dir).join(name)
    }

    pub(crate) fn read_cursor_strict(&self) -> io::Result<Option<String>> {
        parse_cursor(safe_fs::read_regular_in(
            &self.dir,
            StateAsset::EventsCursor.filename(),
        )?)
    }

    pub(crate) fn load_seen_lines(&self) -> io::Result<Vec<String>> {
        parse_seen(safe_fs::read_regular_in(
            &self.dir,
            StateAsset::EventsSeen.filename(),
        )?)
    }

    pub(crate) fn lock(&self, name: &str, wait: bool) -> io::Result<LockGuard> {
        safe_fs::lock_in(&self.dir, name, wait).map(LockGuard)
    }

    pub(crate) fn read_asset(&self, asset: StateAsset) -> io::Result<Option<Vec<u8>>> {
        safe_fs::read_regular_in(&self.dir, asset.filename())
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        safe_fs::sync_dir(&self.dir)
    }

    pub(crate) fn still_named(&self) -> io::Result<()> {
        safe_fs::still_named(&self.dir, &self.origin)
    }
}

fn lines_body(ids: &VecDeque<String>) -> String {
    let mut body = String::new();
    for id in ids {
        body.push_str(id);
        body.push('\n');
    }
    body
}

fn parse_cursor(raw: Option<Vec<u8>>) -> io::Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let text = String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

fn parse_seen(raw: Option<Vec<u8>>) -> io::Result<Vec<String>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let raw = String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Typed assets managed within the local `.taskfast/` state directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateAsset {
    /// CLI configuration (`config.json`).
    Config,
    /// Event stream pagination cursor (`events.cursor`).
    EventsCursor,
    /// Deduplication cache for received event IDs (`events.seen`).
    EventsSeen,
    /// Pending submission fee retry transaction hashes (`fee_retries.json`).
    FeeRetries,
}

impl StateAsset {
    /// Return the standard file name for this state asset.
    pub const fn filename(self) -> &'static str {
        match self {
            Self::Config => "config.json",
            Self::EventsCursor => "events.cursor",
            Self::EventsSeen => "events.seen",
            Self::FeeRetries => "fee_retries.json",
        }
    }
}

/// Unified state store for `.taskfast/` local files.
#[derive(Debug, Clone)]
pub struct StateStore {
    root_dir: Option<PathBuf>,
}

impl StateStore {
    /// Construct a store from a config path.
    ///
    /// When `config_path` is `/dev/null`, `/dev/stdin` or `/dev/fd/N`, creates an ephemeral
    /// store that never touches the filesystem. Otherwise, creates a disk-backed
    /// store rooted at the parent directory of `config_path`.
    pub fn from_config_path(config_path: &Path) -> Self {
        if config_path == Path::new("/dev/null") || is_stream_alias(config_path) {
            return Self::ephemeral();
        }

        let root_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        Self {
            root_dir: Some(root_dir),
        }
    }

    /// Construct an ephemeral store with no on-disk persistence.
    pub fn ephemeral() -> Self {
        Self { root_dir: None }
    }

    /// Return true if this store is ephemeral (no on-disk persistence).
    pub fn is_ephemeral(&self) -> bool {
        self.root_dir.is_none()
    }

    /// Return the root directory if disk-backed.
    pub fn root_dir(&self) -> Option<&Path> {
        self.root_dir.as_deref()
    }

    /// Return the resolved path on disk for a state asset, or None if ephemeral.
    pub fn path_for(&self, asset: StateAsset) -> Option<PathBuf> {
        self.root_dir.as_ref().map(|dir| dir.join(asset.filename()))
    }

    /// Ensure the root directory exists with 0700 permissions and automatic `.gitignore`.
    pub fn ensure_dir(&self) -> io::Result<()> {
        let Some(dir) = &self.root_dir else {
            return Ok(());
        };
        #[cfg(unix)]
        {
            safe_fs::open_dir_creating(dir)?;
            Ok(())
        }
        #[cfg(not(unix))]
        Self::ensure_dir_path(dir)
    }

    /// Ensure a directory exists. When the directory is named `.taskfast`, tightens
    /// permissions to 0700 on Unix and provisions `.gitignore`.
    pub fn ensure_dir_path(dir: &Path) -> io::Result<()> {
        if dir.as_os_str().is_empty() || dir == Path::new(".") {
            return Ok(());
        }
        fs::create_dir_all(dir)?;

        let is_taskfast_dir = Path::new(DEFAULT_CONFIG_PATH)
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|expected| dir.file_name() == Some(expected));

        if is_taskfast_dir {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            ensure_dir_gitignore(dir);
        }
        Ok(())
    }

    /// Atomic file write: writes to sibling `.tmp`, 0600 on Unix from creation, flushes, renames.
    ///
    /// Cleans up the temporary file if write or rename fails. Does not chmod the parent directory.
    pub fn atomic_write_file(path: &Path, contents: &[u8]) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let tmp_name = format!(
            "{}.tmp.{}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
            uuid::Uuid::new_v4().simple()
        );
        let tmp = path.with_file_name(tmp_name);

        let write_res = (|| -> io::Result<()> {
            #[cfg(unix)]
            let create = {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)
            };
            #[cfg(not(unix))]
            let create = fs::File::create(&tmp);

            let mut f = create?;
            f.write_all(contents)?;
            f.flush()?;
            drop(f);
            fs::rename(&tmp, path)?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }

    pub(crate) fn pin(&self) -> io::Result<Option<PinnedDir>> {
        #[cfg(unix)]
        return match self.root_dir() {
            Some(dir) => Ok(Some(PinnedDir {
                dir: std::sync::Arc::new(safe_fs::open_dir_pinned(dir)?),
                origin: dir.to_path_buf(),
            })),
            None => Ok(None),
        };
        #[cfg(not(unix))]
        Ok(None)
    }

    /// Stage a write to the path of `asset`; ephemeral stores stage nothing.
    #[cfg(all(unix, test))]
    pub(crate) fn stage_asset(&self, asset: StateAsset) -> io::Result<Option<StagedWrite>> {
        self.path_for(asset)
            .map(|path| Self::stage_path(&path))
            .transpose()
    }

    pub(crate) fn attempt_guard(&self, config_path: &Path) -> io::Result<Option<AttemptGuard>> {
        #[cfg(unix)]
        if let (Some(root), Some(leaf)) = (self.root_dir(), config_path.file_name()) {
            return safe_fs::attempt_guard(root, leaf).map(|g| Some(AttemptGuard { _guard: g }));
        }
        let _ = config_path;
        Ok(None)
    }

    pub(crate) fn find_key_records(&self, config_path: &Path) -> io::Result<Vec<FoundKey>> {
        #[cfg(unix)]
        if let (Some(root), Some(leaf)) = (self.root_dir(), config_path.file_name()) {
            return safe_fs::find_key_records(root, leaf);
        }
        let _ = config_path;
        Ok(Vec::new())
    }

    pub(crate) fn reserve_secret(&self, dest: Option<&Path>) -> io::Result<SecretAttempt> {
        #[cfg(unix)]
        if let Some(root) = self.root_dir() {
            return safe_fs::reserve_secret(root, dest)
                .map(|a| SecretAttempt(AttemptKind::Pending(Box::new(a))));
        }
        Ok(SecretAttempt(AttemptKind::Plain {
            write: dest
                .map(|p| Self::stage_secret(p).map(Box::new))
                .transpose()?,
            dest: dest.map(Path::to_path_buf),
        }))
    }

    pub(crate) fn reserve_key(
        &self,
        staged: Option<StagedWrite>,
        baseline: Option<Vec<u8>>,
        found: Option<FoundKey>,
    ) -> io::Result<KeyAttempt> {
        #[cfg(unix)]
        if let (Some(root), Some(staged)) = (self.root_dir(), staged) {
            let attempt = match found {
                Some(found) => safe_fs::resume_key(root, staged.disk, baseline, found),
                None => safe_fs::reserve_key(root, staged.disk, baseline),
            };
            return attempt.map(|a| KeyAttempt(Some(Box::new(a))));
        }
        #[cfg(unix)]
        return Ok(KeyAttempt(None));
        #[cfg(not(unix))]
        {
            let _ = (staged, baseline, found);
            Ok(KeyAttempt)
        }
    }

    fn stage_secret(path: &Path) -> io::Result<SecretWrite> {
        #[cfg(unix)]
        return Self::stage_path(path);
        #[cfg(not(unix))]
        Ok(SecretWrite(path.to_path_buf()))
    }

    /// Reserve `path` for a later atomic write, always on disk.
    #[cfg(unix)]
    pub(crate) fn stage_config(path: &Path) -> io::Result<StagedWrite> {
        Ok(StagedWrite {
            disk: safe_fs::stage_config(path)?,
        })
    }

    #[cfg(unix)]
    pub(crate) fn stage_path(path: &Path) -> io::Result<StagedWrite> {
        Ok(StagedWrite {
            disk: safe_fs::stage(path)?,
        })
    }

    fn write_asset(&self, asset: StateAsset, contents: &[u8]) -> io::Result<()> {
        self.rewrite_named(asset.filename(), contents)
    }

    fn rewrite_lines(&self, name: &str, ids: &VecDeque<String>) -> io::Result<()> {
        self.rewrite_named(name, lines_body(ids).as_bytes())
    }

    fn rewrite_named(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        let Some(dir) = self.root_dir() else {
            return Ok(());
        };
        #[cfg(unix)]
        return Self::stage_path(&dir.join(name))?.commit(contents);
        #[cfg(not(unix))]
        Self::atomic_write_file(&dir.join(name), contents)
    }

    pub(crate) fn verify_leaf(&self, asset: StateAsset) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(dir) = self.root_dir() {
            safe_fs::check_leaf(dir, asset.filename())?;
        }
        #[cfg(not(unix))]
        let _ = asset;
        Ok(())
    }

    pub(crate) fn read_regular_optional(&self, asset: StateAsset) -> io::Result<Option<Vec<u8>>> {
        self.read_named(asset.filename())
    }

    fn read_named(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(dir) = self.root_dir() else {
            return Ok(None);
        };
        #[cfg(unix)]
        return safe_fs::read_regular(dir, name);
        #[cfg(not(unix))]
        match fs::read(dir.join(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn append_private_line(&self, asset: StateAsset, line: &str) -> io::Result<()> {
        self.append_named(asset.filename(), line)
    }

    fn append_named(&self, name: &str, line: &str) -> io::Result<()> {
        let Some(dir) = self.root_dir() else {
            return Ok(());
        };
        #[cfg(unix)]
        return safe_fs::append_line(dir, name, line);
        #[cfg(not(unix))]
        {
            let open = || {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(name))
            };
            let mut f = match open() {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.ensure_dir()?;
                    open()?
                }
                Err(e) => return Err(e),
            };
            writeln!(f, "{line}")
        }
    }

    pub(crate) fn pin_existing(&self) -> io::Result<Option<PinnedDir>> {
        #[cfg(unix)]
        return match self.root_dir() {
            Some(root) => Ok(
                safe_fs::open_dir_pinned_existing(root)?.map(|dir| PinnedDir {
                    dir: std::sync::Arc::new(dir),
                    origin: root.to_path_buf(),
                }),
            ),
            None => Ok(None),
        };
        #[cfg(not(unix))]
        Ok(None)
    }

    pub(crate) fn existing_root_is_writable(&self) -> bool {
        #[cfg(unix)]
        return self
            .pin_existing()
            .ok()
            .flatten()
            .is_some_and(|dir| safe_fs::is_writable(&dir.dir));
        #[cfg(not(unix))]
        false
    }

    pub(crate) fn verify_dir(&self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(dir) = self.root_dir() {
            safe_fs::open_dir_creating(dir)?;
        }
        Ok(())
    }

    /// Read the pagination cursor if present and non-empty.
    pub fn read_cursor(&self) -> Option<String> {
        self.read_cursor_strict().ok().flatten()
    }

    pub(crate) fn read_cursor_strict(&self) -> io::Result<Option<String>> {
        parse_cursor(self.read_regular_optional(StateAsset::EventsCursor)?)
    }

    pub(crate) fn append_trace_line(&self, file_name: &str, line: &str) -> io::Result<()> {
        let Some(dir) = self.root_dir() else {
            return Ok(());
        };
        #[cfg(unix)]
        return safe_fs::append_trace(dir, file_name, line);
        #[cfg(not(unix))]
        {
            let traces = dir.join("traces");
            fs::create_dir_all(&traces)?;
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(traces.join(file_name))?;
            writeln!(f, "{line}")
        }
    }

    /// Write pagination cursor. A `None` cursor leaves the existing cursor untouched.
    pub fn write_cursor(&self, next_cursor: Option<&str>) -> io::Result<()> {
        let Some(payload) = next_cursor else {
            return Ok(());
        };
        self.write_asset(StateAsset::EventsCursor, payload.as_bytes())
    }

    /// Load seen event IDs from `events.seen`.
    pub fn load_seen_lines(&self) -> io::Result<Vec<String>> {
        parse_seen(self.read_regular_optional(StateAsset::EventsSeen)?)
    }

    /// Append a single seen ID to `events.seen`.
    pub fn append_seen_line(&self, id: &str) -> io::Result<()> {
        self.append_private_line(StateAsset::EventsSeen, id)
    }

    /// Rewrite `events.seen` with the given IDs, separated by newlines.
    pub fn rewrite_seen_lines(&self, ids: &VecDeque<String>) -> io::Result<()> {
        self.rewrite_lines(StateAsset::EventsSeen.filename(), ids)
    }

    pub(crate) fn load_ack_lines(&self, name: &str) -> io::Result<Vec<String>> {
        let Some(raw) = self.read_named(name)? else {
            return Ok(Vec::new());
        };
        let raw =
            String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(raw
            .lines()
            .filter(|l| uuid::Uuid::parse_str(l).is_ok())
            .map(str::to_string)
            .collect())
    }

    pub(crate) fn append_ack_line(&self, name: &str, id: &str) -> io::Result<()> {
        if uuid::Uuid::parse_str(id).is_err() {
            return Ok(());
        }
        self.append_named(name, id)
    }

    pub(crate) fn rewrite_ack_lines(&self, name: &str, ids: &VecDeque<String>) -> io::Result<()> {
        let valid: VecDeque<String> = ids
            .iter()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .cloned()
            .collect();
        self.rewrite_lines(name, &valid)
    }

    pub(crate) fn ack_path(&self, name: &str) -> Option<PathBuf> {
        self.root_dir().map(|dir| dir.join(name))
    }

    /// Read any pending fee retry transaction hash for `task_id`.
    pub fn get_pending_fee_retry(&self, task_id: &uuid::Uuid) -> Option<String> {
        #[cfg(unix)]
        return crate::fee_ledger::peek(self, task_id);
        #[cfg(not(unix))]
        {
            let path = self.path_for(StateAsset::FeeRetries)?;
            let raw = fs::read_to_string(path).ok()?;
            let map: std::collections::HashMap<String, String> = serde_json::from_str(&raw).ok()?;
            map.get(&task_id.to_string()).cloned()
        }
    }

    /// Record a pending fee retry transaction hash for `task_id`.
    pub fn record_pending_fee_retry(&self, task_id: &uuid::Uuid, tx_hash: &str) -> io::Result<()> {
        #[cfg(unix)]
        return crate::fee_ledger::record_raw(self, task_id, tx_hash);
        #[cfg(not(unix))]
        {
            let Some(path) = self.path_for(StateAsset::FeeRetries) else {
                return Ok(());
            };
            let mut map: std::collections::HashMap<String, String> = if path.exists() {
                fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default()
            } else {
                std::collections::HashMap::new()
            };
            map.insert(task_id.to_string(), tx_hash.to_string());
            let body = serde_json::to_vec_pretty(&map)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Self::atomic_write_file(&path, &body)
        }
    }

    /// Clear any pending fee retry transaction hash for `task_id`.
    pub fn clear_pending_fee_retry(&self, task_id: &uuid::Uuid) -> io::Result<()> {
        #[cfg(unix)]
        return crate::fee_ledger::clear_raw(self, task_id);
        #[cfg(not(unix))]
        {
            let Some(path) = self.path_for(StateAsset::FeeRetries) else {
                return Ok(());
            };
            if !path.exists() {
                return Ok(());
            }
            let raw = fs::read_to_string(&path)?;
            let mut map: std::collections::HashMap<String, String> =
                serde_json::from_str(&raw).unwrap_or_default();
            if map.remove(&task_id.to_string()).is_some() {
                let body = serde_json::to_vec_pretty(&map)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Self::atomic_write_file(&path, &body)?;
            }
            Ok(())
        }
    }
}

fn ensure_dir_gitignore(dir: &Path) {
    let gitignore = dir.join(".gitignore");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&gitignore) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(b"*\n") {
                tracing::warn!(path = %gitignore.display(), error = %e, "could not write .taskfast/.gitignore");
            }
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            tracing::warn!(path = %gitignore.display(), error = %e, "could not create .taskfast/.gitignore");
        }
    }
}

#[cfg(test)]
pub(crate) fn private_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> KeyFields {
        KeyFields {
            api_key: "k".into(),
            agent_id: "a".into(),
            claim_url: None,
            claim_expires_at: None,
            endpoint: "e".into(),
            mint: "new".into(),
        }
    }

    #[test]
    fn an_ephemeral_key_attempt_writes_nothing() {
        let mut none = StateStore::ephemeral()
            .reserve_key(None, None, None)
            .unwrap();
        none.store(key()).unwrap();
        assert_eq!(none.activate(b"{}").unwrap(), (false, Vec::new()));
    }

    #[cfg(unix)]
    #[test]
    fn a_key_attempt_through_the_store_writes_and_publishes() {
        let tmp = private_tempdir();
        let config = tmp.path().join("config.json");
        let store = StateStore::from_config_path(&config);
        let staged = StateStore::stage_config(&config).unwrap();
        let mut attempt = store.reserve_key(Some(staged), None, None).unwrap();
        attempt.store(key()).unwrap();
        assert_eq!(attempt.notes(), &[] as &[String]);
        assert_eq!(attempt.activate(b"{}").unwrap(), (true, Vec::new()));
        assert_eq!(fs::read(&config).unwrap(), b"{}");
    }

    #[test]
    fn endpoint_binding_is_the_keccak256_of_the_string_without_trailing_slashes() {
        assert_eq!(
            endpoint_binding(""),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
        assert_eq!(endpoint_binding("http://a"), endpoint_binding("http://a/"));
        assert_eq!(endpoint_binding("http://a"), endpoint_binding("http://a//"));
        assert_ne!(endpoint_binding("http://a"), endpoint_binding("http://b"));
    }

    #[test]
    fn ephemeral_mode_skips_disk() {
        let store = StateStore::from_config_path(Path::new("/dev/null"));
        assert!(store.is_ephemeral());
        assert_eq!(store.root_dir(), None);
        assert_eq!(store.path_for(StateAsset::Config), None);

        assert!(store.write_cursor(Some("cur1")).is_ok());
        assert_eq!(store.read_cursor(), None);
    }

    #[test]
    fn ephemeral_stores_persist_nothing_for_any_asset() {
        let task = uuid::Uuid::nil();
        for path in ["/dev/null", "/dev/stdin", "/dev/fd/3"] {
            let store = StateStore::from_config_path(Path::new(path));
            assert!(store.is_ephemeral(), "{path}");
            store.append_seen_line("e1").unwrap();
            store
                .rewrite_seen_lines(&VecDeque::from(["e2".to_string()]))
                .unwrap();
            assert_eq!(store.load_seen_lines().unwrap(), Vec::<String>::new());
            store.record_pending_fee_retry(&task, "0xabc").unwrap();
            assert_eq!(store.get_pending_fee_retry(&task), None);
            store.clear_pending_fee_retry(&task).unwrap();
            store.append_trace_line("t.jsonl", "{}").unwrap();
            store.ensure_dir().unwrap();
            assert!(store.pin().unwrap().is_none(), "{path}");
        }
    }

    #[test]
    fn disk_mode_creates_0700_dir_and_gitignore() {
        let tmp = private_tempdir();
        let config_path = tmp.path().join(".taskfast").join("config.json");
        let store = StateStore::from_config_path(&config_path);
        assert!(!store.is_ephemeral());

        store.ensure_dir().unwrap();
        let root = store.root_dir().unwrap();
        assert!(root.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(root).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "directory mode must be 0700");
        }

        let gitignore = root.join(".gitignore");
        assert!(
            gitignore.exists(),
            ".gitignore must be created for .taskfast"
        );
        let content = fs::read_to_string(gitignore).unwrap();
        assert_eq!(content, "*\n");
    }

    #[test]
    fn atomic_write_file_sets_0600_from_creation_without_chmod_parent() {
        let tmp = private_tempdir();
        let parent = tmp.path().join("sub");
        let target = parent.join("secret.file");
        StateStore::atomic_write_file(&target, b"secret-data").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"secret-data");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "file mode must be 0600");

            // Parent directory must not be chmod'd to 0700 when writing arbitrary file
            let parent_mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
            assert_ne!(parent_mode, 0o700, "parent directory must not be 0700");
        }
    }

    #[test]
    fn cursor_and_seen_roundtrip() {
        let tmp = private_tempdir();
        let config_path = tmp.path().join("config.json");
        let store = StateStore::from_config_path(&config_path);

        assert_eq!(store.read_cursor(), None);
        store.write_cursor(Some("c1")).unwrap();
        assert_eq!(store.read_cursor(), Some("c1".into()));
        store.write_cursor(None).unwrap();
        assert_eq!(store.read_cursor(), Some("c1".into()));

        let seen = store.load_seen_lines().unwrap();
        assert!(seen.is_empty(), "expected no seen lines, got {seen:?}");
        store.append_seen_line("evt_1").unwrap();
        store.append_seen_line("evt_2").unwrap();
        assert_eq!(store.load_seen_lines().unwrap(), vec!["evt_1", "evt_2"]);

        let mut queue = std::collections::VecDeque::new();
        queue.push_back("evt_3".to_string());
        store.rewrite_seen_lines(&queue).unwrap();
        assert_eq!(store.load_seen_lines().unwrap(), vec!["evt_3"]);
    }

    #[test]
    fn pending_fee_retry_roundtrip() {
        let tmp = private_tempdir();
        let config_path = tmp.path().join("config.json");
        let store = StateStore::from_config_path(&config_path);
        let task_id = uuid::Uuid::new_v4();

        assert_eq!(store.get_pending_fee_retry(&task_id), None);
        store
            .record_pending_fee_retry(&task_id, "0xabcdef123456")
            .unwrap();
        assert_eq!(
            store.get_pending_fee_retry(&task_id),
            Some("0xabcdef123456".into())
        );

        store.clear_pending_fee_retry(&task_id).unwrap();
        assert_eq!(store.get_pending_fee_retry(&task_id), None);
    }

    #[test]
    fn from_config_path_is_ephemeral_only_for_dev_null_and_stream_aliases() {
        for path in ["/dev/null", "/dev/stdin", "/dev/fd/3", "/proc/self/fd/3"] {
            assert!(
                StateStore::from_config_path(Path::new(path)).is_ephemeral(),
                "{path}"
            );
        }
        for no in [
            "/dev/fd/x",
            "/dev/fd/",
            "/dev/stdout",
            "/proc/self/fd/x",
            "/proc/self/fd/3/y",
        ] {
            assert!(!is_stream_alias(Path::new(no)), "{no}");
        }
        for path in ["/dev/shm/config.json", "/dev/stdout"] {
            let store = StateStore::from_config_path(Path::new(path));
            assert!(!store.is_ephemeral(), "{path}");
            assert_eq!(store.root_dir(), Path::new(path).parent(), "{path}");
        }
    }

    #[test]
    fn staged_write_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<StagedWrite>();
    }

    #[cfg(unix)]
    mod hardening {
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        fn mode_of(p: &Path) -> u32 {
            fs::metadata(p).unwrap().permissions().mode() & 0o777
        }

        fn mkfifo(p: &Path) {
            assert!(std::process::Command::new("mkfifo")
                .arg(p)
                .status()
                .unwrap()
                .success());
        }

        fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            rx.recv_timeout(Duration::from_secs(2))
                .expect("operation blocked")
        }

        fn assert_hardened_fresh_dir(dir: &Path, file: &Path) {
            assert_eq!(mode_of(dir), 0o700);
            assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), "*\n");
            assert_eq!(mode_of(file), 0o600);
        }

        fn names(dir: &Path) -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        }

        #[derive(Clone, Copy, Debug)]
        enum Op {
            WriteCursor,
            AppendSeen,
            RewriteSeen,
            RecordFeeRetry,
            AppendTrace,
        }

        impl Op {
            fn file(self) -> &'static str {
                match self {
                    Op::WriteCursor => "events.cursor",
                    Op::AppendSeen | Op::RewriteSeen => "events.seen",
                    Op::RecordFeeRetry => "fee_retries.json",
                    Op::AppendTrace => "traces/t.jsonl",
                }
            }

            fn run(self, store: &StateStore) -> io::Result<()> {
                match self {
                    Op::WriteCursor => store.write_cursor(Some("c1")),
                    Op::AppendSeen => store.append_seen_line("e1"),
                    Op::RewriteSeen => {
                        store.rewrite_seen_lines(&VecDeque::from(["e1".to_string()]))
                    }
                    Op::RecordFeeRetry => {
                        store.record_pending_fee_retry(&uuid::Uuid::nil(), "0xabc")
                    }
                    Op::AppendTrace => store.append_trace_line("t.jsonl", "{}"),
                }
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum State {
            Missing,
            Loose,
            Symlink,
            RegularFile,
            Fifo,
        }

        fn is_valid(s: State) -> bool {
            matches!(s, State::Missing | State::Loose)
        }

        #[test]
        fn topology_table() {
            let roots: [&[&str]; 3] = [
                &[".taskfast"],
                &[".taskfast", "team"],
                &[".taskfast", "team", ".taskfast"],
            ];
            let states = [
                State::Missing,
                State::Loose,
                State::Symlink,
                State::RegularFile,
                State::Fifo,
            ];
            let ops = [
                Op::WriteCursor,
                Op::AppendSeen,
                Op::RewriteSeen,
                Op::RecordFeeRetry,
                Op::AppendTrace,
            ];
            for root in roots {
                let taskfast_at: Vec<usize> = root
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| **c == ".taskfast")
                    .map(|(i, _)| i)
                    .collect();
                for &k in &taskfast_at {
                    for state in states {
                        for op in ops {
                            let tmp = private_tempdir();
                            let outside = tmp.path().join("outside");
                            fs::create_dir(&outside).unwrap();
                            fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))
                                .unwrap();
                            let mut cur = tmp.path().join("home");
                            fs::create_dir(&cur).unwrap();
                            fs::set_permissions(&cur, fs::Permissions::from_mode(0o700)).unwrap();
                            for comp in &root[..k] {
                                cur.push(comp);
                                fs::create_dir(&cur).unwrap();
                                fs::set_permissions(&cur, fs::Permissions::from_mode(0o700))
                                    .unwrap();
                            }
                            cur.push(root[k]);
                            match state {
                                State::Missing => {}
                                State::Loose => {
                                    fs::create_dir(&cur).unwrap();
                                    fs::set_permissions(&cur, fs::Permissions::from_mode(0o755))
                                        .unwrap();
                                }
                                State::Symlink => symlink(&outside, &cur).unwrap(),
                                State::RegularFile => fs::write(&cur, "x").unwrap(),
                                State::Fifo => mkfifo(&cur),
                            }
                            let mut leaf_dir = tmp.path().join("home");
                            for comp in root {
                                leaf_dir.push(comp);
                            }
                            let cfg = leaf_dir.join("config.json");
                            let label = format!("{root:?} k={k} {state:?} {op:?}");
                            let res = within(move || op.run(&StateStore::from_config_path(&cfg)));
                            if is_valid(state) {
                                res.unwrap_or_else(|e| panic!("{label}: {e}"));
                                let mut d = tmp.path().join("home");
                                for comp in root {
                                    d.push(comp);
                                    if *comp == ".taskfast" {
                                        assert_eq!(mode_of(&d), 0o700, "{label}");
                                        assert_eq!(
                                            fs::read_to_string(d.join(".gitignore")).unwrap(),
                                            "*\n",
                                            "{label}"
                                        );
                                    }
                                }
                                assert_eq!(mode_of(&leaf_dir.join(op.file())), 0o600, "{label}");
                                if matches!(op, Op::AppendTrace) {
                                    assert_eq!(mode_of(&leaf_dir.join("traces")), 0o700, "{label}");
                                }
                            } else {
                                assert!(res.is_err(), "{label}: expected refusal");
                                assert_eq!(mode_of(&outside), 0o755, "{label}");
                                assert_eq!(names(&outside).len(), 0, "{label}");
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn staged_write_survives_dir_swap() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join(".taskfast/config.json"));
            let staged = store
                .stage_asset(StateAsset::EventsCursor)
                .unwrap()
                .unwrap();
            let attacker = tmp.path().join("attacker");
            fs::create_dir(&attacker).unwrap();
            fs::rename(
                tmp.path().join(".taskfast"),
                tmp.path().join(".taskfast.old"),
            )
            .unwrap();
            symlink(&attacker, tmp.path().join(".taskfast")).unwrap();
            staged.commit(b"x").unwrap();
            assert_eq!(
                fs::read(tmp.path().join(".taskfast.old/events.cursor")).unwrap(),
                b"x"
            );
            assert_eq!(names(&attacker).len(), 0);
        }

        #[test]
        fn seen_append_refuses_symlink_and_tightens_loose_file() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            let target = tmp.path().join("target");
            fs::write(&target, "keep\n").unwrap();
            symlink(&target, tmp.path().join("events.seen")).unwrap();
            assert!(store.append_seen_line("e1").is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");

            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            let seen = tmp.path().join("events.seen");
            fs::write(&seen, "a\n").unwrap();
            fs::set_permissions(&seen, fs::Permissions::from_mode(0o644)).unwrap();
            store.append_seen_line("b").unwrap();
            assert_eq!(mode_of(&seen), 0o600);
            assert_eq!(store.load_seen_lines().unwrap(), vec!["a", "b"]);
        }

        #[test]
        fn concurrent_first_writes_one_gitignore() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join(".taskfast/config.json"));
            let handles: Vec<_> = (0..16)
                .map(|i| {
                    let store = store.clone();
                    std::thread::spawn(move || store.write_cursor(Some(&format!("c{i}"))))
                })
                .collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
            let dir = tmp.path().join(".taskfast");
            assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), "*\n");
            assert!(names(&dir).iter().all(|n| !n.contains(".tmp")));

            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dir.join(".gitignore"), "mine\n").unwrap();
            fs::set_permissions(dir.join(".gitignore"), fs::Permissions::from_mode(0o644)).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join(".gitignore")).unwrap(),
                "mine\n"
            );
        }

        #[test]
        fn gitignore_that_is_a_directory_is_refused() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir_all(dir.join(".gitignore")).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
        }

        #[test]
        fn gitignore_that_is_a_symlink_is_refused() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            symlink("/nonexistent", dir.join(".gitignore")).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
        }

        #[test]
        fn fifo_state_files_do_not_block() {
            let tmp = private_tempdir();
            mkfifo(&tmp.path().join("events.cursor"));
            mkfifo(&tmp.path().join("events.seen"));
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            let (cursor, load, append, write, rewrite) = within(move || {
                (
                    store.read_cursor(),
                    store.load_seen_lines().is_err(),
                    store.append_seen_line("e").is_err(),
                    store.write_cursor(Some("c")).is_err(),
                    store
                        .rewrite_seen_lines(&VecDeque::from(["e".to_string()]))
                        .is_err(),
                )
            });
            assert_eq!(cursor, None);
            assert!(load && append && write && rewrite);
        }

        #[test]
        fn symlinked_ancestor_above_taskfast_is_followed() {
            let tmp = private_tempdir();
            let real = tmp.path().join("real");
            fs::create_dir(&real).unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
            let link = tmp.path().join("link");
            symlink(&real, &link).unwrap();
            let store = StateStore::from_config_path(&link.join(".taskfast/config.json"));
            store.write_cursor(Some("c1")).unwrap();
            assert_hardened_fresh_dir(
                &real.join(".taskfast"),
                &real.join(".taskfast/events.cursor"),
            );
        }

        #[test]
        fn reads_create_nothing() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join(".taskfast/config.json"));
            assert_eq!(store.read_cursor(), None);
            assert_eq!(store.load_seen_lines().unwrap(), Vec::<String>::new());
            assert_eq!(
                store
                    .read_regular_optional(StateAsset::EventsCursor)
                    .unwrap(),
                None
            );
            assert_eq!(names(tmp.path()).len(), 0);
        }

        #[test]
        fn stage_path_rejection_table() {
            let tmp = private_tempdir();
            let dir_leaf = tmp.path().join("d");
            fs::create_dir(&dir_leaf).unwrap();
            let fifo_leaf = tmp.path().join("f");
            mkfifo(&fifo_leaf);
            let cases = [
                dir_leaf,
                fifo_leaf,
                tmp.path().join("hook.secret/"),
                tmp.path().join("."),
                tmp.path().join(".."),
                PathBuf::from("/dev/null"),
            ];
            for case in &cases {
                assert!(StateStore::stage_path(case).is_err(), "{case:?}");
            }
            assert_eq!(names(tmp.path()), vec!["d", "f"]);
            let ok = StateStore::stage_path(&tmp.path().join("ok")).unwrap();
            drop(ok);
            assert_eq!(names(tmp.path()), vec!["d", "f"]);
        }

        #[test]
        fn a_250_byte_destination_name_can_be_staged_and_committed() {
            let tmp = private_tempdir();
            let dest = tmp.path().join("a".repeat(250));
            let staged = StateStore::stage_path(&dest).unwrap();
            staged.commit(b"s").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"s");
            assert_eq!(names(tmp.path()).len(), 1);
        }

        #[test]
        fn stage_path_commits_and_drop_cleans_up() {
            let tmp = private_tempdir();
            let dest = tmp.path().join("secret");
            let staged = StateStore::stage_path(&dest).unwrap();
            assert_eq!(names(tmp.path()).len(), 1);
            drop(staged);
            assert_eq!(names(tmp.path()).len(), 0);

            let staged = StateStore::stage_path(&dest).unwrap();
            staged.commit(b"s3").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"s3");
            assert_eq!(mode_of(&dest), 0o600);
            assert_eq!(names(tmp.path()), vec!["secret"]);
        }

        #[test]
        fn ephemeral_store_stages_and_pins_nothing() {
            let store = StateStore::ephemeral();
            assert!(store
                .stage_asset(StateAsset::EventsCursor)
                .unwrap()
                .is_none());
            assert!(store.pin().unwrap().is_none());
        }

        #[test]
        fn staged_write_refuses_replaced_temp_entry() {
            let tmp = private_tempdir();
            let dest = tmp.path().join("secret");
            let staged = StateStore::stage_path(&dest).unwrap();
            let tmp_name = names(tmp.path()).pop().unwrap();
            assert!(tmp_name.contains(".tmp"));
            fs::rename(tmp.path().join(&tmp_name), tmp.path().join("moved")).unwrap();
            fs::write(tmp.path().join(&tmp_name), "attacker").unwrap();
            assert!(staged.commit(b"s3").is_err());
            assert!(!dest.exists());
            assert_eq!(fs::read(tmp.path().join("moved")).unwrap(), b"");
            assert_eq!(
                fs::read_to_string(tmp.path().join(&tmp_name)).unwrap(),
                "attacker"
            );
        }

        #[test]
        fn hard_linked_state_files_are_refused() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            let other = tmp.path().join("other");
            fs::write(&other, "keep\n").unwrap();
            fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
            fs::hard_link(&other, tmp.path().join("events.seen")).unwrap();
            fs::hard_link(&other, tmp.path().join("events.cursor")).unwrap();
            assert!(store.append_seen_line("e1").is_err());
            assert!(store.write_cursor(Some("c")).is_err());
            assert!(store
                .rewrite_seen_lines(&VecDeque::from(["e".to_string()]))
                .is_err());
            assert_eq!(fs::read_to_string(&other).unwrap(), "keep\n");
            assert_eq!(mode_of(&other), 0o644);
            assert!(store.load_seen_lines().is_err());
            assert!(store
                .read_regular_optional(StateAsset::EventsCursor)
                .is_err());
            assert_eq!(store.read_cursor(), None);
        }

        #[test]
        fn verify_dir_refuses_bad_gitignore_without_creating() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir_all(dir.join(".gitignore")).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert!(store.verify_dir().is_err());

            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            symlink("/nonexistent", dir.join(".gitignore")).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert!(store.verify_dir().is_err());
        }

        #[test]
        fn stage_refuses_parent_other_users_can_write() {
            for bits in [0o707, 0o757, 0o777] {
                let tmp = private_tempdir();
                fs::set_permissions(tmp.path(), fs::Permissions::from_mode(bits)).unwrap();
                assert!(
                    StateStore::stage_path(&tmp.path().join("secret")).is_err(),
                    "{bits:o}"
                );
                assert_eq!(names(tmp.path()).len(), 0);
            }
        }

        #[test]
        fn drop_leaves_a_replaced_temp_entry_alone() {
            let tmp = private_tempdir();
            let staged = StateStore::stage_path(&tmp.path().join("secret")).unwrap();
            let tmp_name = names(tmp.path()).pop().unwrap();
            fs::remove_file(tmp.path().join(&tmp_name)).unwrap();
            fs::write(tmp.path().join(&tmp_name), "theirs").unwrap();
            drop(staged);
            assert_eq!(
                fs::read_to_string(tmp.path().join(&tmp_name)).unwrap(),
                "theirs"
            );
        }

        #[test]
        fn nested_gitignore_error_names_the_checked_component() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir_all(dir.join(".gitignore")).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let store = StateStore::from_config_path(&dir.join("team/config.json"));
            let msg = store.verify_dir().unwrap_err().to_string();
            assert!(
                msg.contains(dir.join(".gitignore").to_str().unwrap())
                    && !msg.contains("team/.gitignore"),
                "{msg}"
            );
        }

        #[test]
        fn stage_refuses_symlink_and_untrusted_leaf() {
            let tmp = private_tempdir();
            let target = tmp.path().join("target");
            fs::write(&target, "keep").unwrap();
            symlink(&target, tmp.path().join("linked")).unwrap();
            assert!(StateStore::stage_path(&tmp.path().join("linked")).is_err());
            let loose = tmp.path().join("loose");
            fs::write(&loose, "x").unwrap();
            fs::set_permissions(&loose, fs::Permissions::from_mode(0o666)).unwrap();
            assert!(StateStore::stage_path(&loose).is_err());
            assert!(
                StateStore::from_config_path(&tmp.path().join("config.json"))
                    .read_regular_optional(StateAsset::EventsCursor)
                    .unwrap()
                    .is_none()
            );
            fs::write(tmp.path().join("events.seen"), "a\n").unwrap();
            fs::set_permissions(
                tmp.path().join("events.seen"),
                fs::Permissions::from_mode(0o662),
            )
            .unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            assert!(store.load_seen_lines().is_err());
            assert!(store.append_seen_line("b").is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        }

        #[test]
        fn strict_cursor_read_reports_undecodable_cursor() {
            let tmp = private_tempdir();
            fs::write(tmp.path().join("events.cursor"), [0xff, 0xfe]).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            assert!(store.read_cursor_strict().is_err());
            assert_eq!(store.read_cursor(), None);
        }

        #[test]
        fn trace_refuses_symlinked_traces_dir() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            let outside = tmp.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(&outside, dir.join("traces")).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert!(store.append_trace_line("t.jsonl", "{}").is_err());
            assert_eq!(names(&outside).len(), 0);

            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            store.append_trace_line("t.jsonl", "{}").unwrap();
            assert_eq!(
                fs::read_to_string(tmp.path().join("traces/t.jsonl")).unwrap(),
                "{}\n"
            );
        }

        #[test]
        fn group_writable_intermediate_dir_is_refused_before_any_chmod() {
            let tmp = private_tempdir();
            let taskfast = tmp.path().join(".taskfast");
            let team = taskfast.join("team");
            fs::create_dir_all(team.join("state")).unwrap();
            fs::set_permissions(&taskfast, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&team, fs::Permissions::from_mode(0o757)).unwrap();
            fs::set_permissions(team.join("state"), fs::Permissions::from_mode(0o700)).unwrap();
            let store = StateStore::from_config_path(&team.join("state/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert!(store.verify_dir().is_err());
            assert_eq!(mode_of(&taskfast), 0o755);
            assert_eq!(mode_of(&team), 0o757);
            assert_eq!(names(&taskfast), vec!["team"]);
            assert_eq!(names(&team.join("state")).len(), 0);
        }

        #[test]
        fn new_custom_state_dir_is_created_private() {
            let tmp = private_tempdir();
            let state = tmp.path().join("new/sub");
            let store = StateStore::from_config_path(&state.join("config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(mode_of(&state), 0o700);
            assert_eq!(mode_of(&state.join("events.cursor")), 0o600);
        }

        #[test]
        fn trace_refuses_untrusted_traces_dir_and_file() {
            let tmp = private_tempdir();
            let traces = tmp.path().join("traces");
            fs::create_dir(&traces).unwrap();
            fs::set_permissions(&traces, fs::Permissions::from_mode(0o757)).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            assert!(store.append_trace_line("t.jsonl", "{}").is_err());
            assert_eq!(names(&traces).len(), 0);

            fs::set_permissions(&traces, fs::Permissions::from_mode(0o700)).unwrap();
            let file = traces.join("t.jsonl");
            fs::write(&file, "old\n").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o646)).unwrap();
            assert!(store.append_trace_line("t.jsonl", "{}").is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), "old\n");

            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            store.append_trace_line("t.jsonl", "{}").unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "old\n{}\n");
            assert_eq!(mode_of(&file), 0o600);
        }

        #[test]
        fn legacy_gitignore_is_tightened_and_unsafe_ones_refused() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let gitignore = dir.join(".gitignore");
            fs::write(&gitignore, "mine\n").unwrap();
            fs::set_permissions(&gitignore, fs::Permissions::from_mode(0o664)).unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(fs::read_to_string(&gitignore).unwrap(), "mine\n");
            assert_eq!(mode_of(&gitignore), 0o600);
            store.verify_dir().unwrap();

            let other = tmp.path().join("other");
            fs::hard_link(&gitignore, &other).unwrap();
            assert!(store.write_cursor(Some("d")).is_err());
            assert!(store.verify_dir().is_err());
            fs::remove_file(&other).unwrap();

            fs::set_permissions(&gitignore, fs::Permissions::from_mode(0o664)).unwrap();
            assert!(store
                .read_regular_optional(StateAsset::EventsCursor)
                .is_ok());
            assert_eq!(mode_of(&gitignore), 0o664);
            assert_eq!(fs::read_to_string(dir.join("events.cursor")).unwrap(), "c");
        }

        #[test]
        fn upgrade_reads_state_behind_a_legacy_gitignore() {
            let tmp = private_tempdir();
            let dir = tmp.path().join(".taskfast");
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dir.join(".gitignore"), "*\n").unwrap();
            fs::set_permissions(dir.join(".gitignore"), fs::Permissions::from_mode(0o664)).unwrap();
            fs::write(dir.join("events.cursor"), "c").unwrap();
            fs::set_permissions(dir.join("events.cursor"), fs::Permissions::from_mode(0o600))
                .unwrap();
            fs::write(dir.join("events.seen"), "a\n").unwrap();
            fs::set_permissions(dir.join("events.seen"), fs::Permissions::from_mode(0o600))
                .unwrap();
            let store = StateStore::from_config_path(&dir.join("config.json"));
            assert_eq!(store.read_cursor_strict().unwrap(), Some("c".to_string()));
            assert_eq!(store.load_seen_lines().unwrap(), vec!["a"]);
            store.verify_leaf(StateAsset::EventsCursor).unwrap();
            assert_eq!(mode_of(&dir.join(".gitignore")), 0o664);
        }

        #[test]
        fn verify_leaf_checks_metadata_without_reading() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            store.verify_leaf(StateAsset::EventsCursor).unwrap();
            let cursor = tmp.path().join("events.cursor");
            fs::write(&cursor, "c").unwrap();
            fs::set_permissions(&cursor, fs::Permissions::from_mode(0o200)).unwrap();
            store.verify_leaf(StateAsset::EventsCursor).unwrap();
            fs::set_permissions(&cursor, fs::Permissions::from_mode(0o602)).unwrap();
            assert!(store.verify_leaf(StateAsset::EventsCursor).is_err());
            fs::remove_file(&cursor).unwrap();
            symlink(tmp.path(), &cursor).unwrap();
            assert!(store.verify_leaf(StateAsset::EventsCursor).is_err());
        }

        fn shared_dir(tmp: &Path, mode: u32) -> PathBuf {
            let shared = tmp.join("shared");
            fs::create_dir(&shared).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(mode)).unwrap();
            shared
        }

        #[test]
        fn state_under_world_writable_parent_is_refused() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o777);
            let store = StateStore::from_config_path(&shared.join(".taskfast/config.json"));
            let msg = store.write_cursor(Some("c")).unwrap_err().to_string();
            assert!(
                msg.contains(shared.to_str().unwrap()) && msg.contains("remove other write"),
                "{msg}"
            );
            assert!(!msg.contains("chmod"), "{msg}");
            let msg = store.verify_dir().unwrap_err().to_string();
            assert!(msg.contains(shared.to_str().unwrap()), "{msg}");
            assert_eq!(names(&shared).len(), 0);
        }

        #[test]
        fn sticky_world_writable_parent_is_allowed() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o1777);
            let store = StateStore::from_config_path(&shared.join(".taskfast/config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(mode_of(&shared.join(".taskfast")), 0o700);
        }

        #[test]
        fn sticky_state_dir_is_still_refused() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o1777);
            let store = StateStore::from_config_path(&shared.join("config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert_eq!(names(&shared).len(), 0);
        }

        #[test]
        fn missing_ancestor_under_untrusted_parent_creates_nothing() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o777);
            let store = StateStore::from_config_path(&shared.join("a/b/.taskfast/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            let store = StateStore::from_config_path(&shared.join("a/b/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert_eq!(names(&shared).len(), 0);
        }

        #[test]
        fn custom_state_dir_via_symlink_in_untrusted_parent_is_refused() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o777);
            let real = tmp.path().join("real");
            fs::create_dir(&real).unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(&real, shared.join("link")).unwrap();
            let store = StateStore::from_config_path(&shared.join("link/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert!(store.append_seen_line("e").is_err());
            assert_eq!(names(&real).len(), 0);
        }

        #[test]
        fn custom_state_dir_symlink_in_trusted_parent_is_followed() {
            let tmp = private_tempdir();
            let real = tmp.path().join("real");
            fs::create_dir(&real).unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(&real, tmp.path().join("link")).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("link/config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(fs::read_to_string(real.join("events.cursor")).unwrap(), "c");

            let foreign = tmp.path().join("foreign");
            fs::create_dir(&foreign).unwrap();
            fs::set_permissions(&foreign, fs::Permissions::from_mode(0o777)).unwrap();
            symlink(&foreign, tmp.path().join("bad")).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("bad/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert_eq!(names(&foreign).len(), 0);
        }

        #[test]
        fn dotdot_and_relative_symlink_targets_walk_held_directories() {
            let tmp = private_tempdir();
            let real = tmp.path().join("real");
            fs::create_dir_all(real.join("deep")).unwrap();
            for d in [real.clone(), real.join("deep")] {
                fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
            }
            symlink("real/deep", tmp.path().join("hop")).unwrap();
            let store =
                StateStore::from_config_path(&tmp.path().join("hop/../deep/.taskfast/config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(
                fs::read_to_string(real.join("deep/.taskfast/events.cursor")).unwrap(),
                "c"
            );
        }

        #[test]
        fn dotdot_through_a_directory_without_search_is_refused() {
            if rustix::process::geteuid().is_root() {
                return;
            }
            let tmp = private_tempdir();
            let blocked = tmp.path().join("b");
            fs::create_dir_all(tmp.path().join("c")).unwrap();
            fs::create_dir(&blocked).unwrap();
            fs::set_permissions(tmp.path().join("c"), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o600)).unwrap();
            let store =
                StateStore::from_config_path(&tmp.path().join("b/../c/.taskfast/config.json"));
            let res = store.write_cursor(Some("x"));
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(res.is_err());
            assert_eq!(names(&tmp.path().join("c")).len(), 0);
        }

        #[test]
        fn custom_alias_to_a_missing_taskfast_is_refused() {
            let tmp = private_tempdir();
            symlink("missing/.taskfast", tmp.path().join("alias")).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("alias/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
            assert!(store.append_seen_line("e").is_err());
            assert_eq!(names(tmp.path()), vec!["alias"]);
            assert_eq!(store.read_cursor(), None);
        }

        #[test]
        fn trusted_alias_to_an_existing_taskfast_gets_its_protections() {
            let tmp = private_tempdir();
            let proj = tmp.path().join("proj");
            let state = proj.join(".taskfast");
            fs::create_dir_all(&state).unwrap();
            fs::set_permissions(&proj, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
            symlink(&state, tmp.path().join("alias")).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("alias/config.json"));
            store.write_cursor(Some("c")).unwrap();
            assert_eq!(mode_of(&state), 0o700);
            assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), "*\n");
            assert_eq!(
                fs::read_to_string(state.join("events.cursor")).unwrap(),
                "c"
            );
        }

        #[test]
        fn symlink_loop_is_refused() {
            let tmp = private_tempdir();
            symlink("b", tmp.path().join("a")).unwrap();
            symlink("a", tmp.path().join("b")).unwrap();
            let store = StateStore::from_config_path(&tmp.path().join("a/.taskfast/config.json"));
            assert!(store.write_cursor(Some("c")).is_err());
        }

        #[test]
        fn group_writable_parent_is_refused_even_in_own_group() {
            let tmp = private_tempdir();
            let shared = shared_dir(tmp.path(), 0o770);
            for config in [".taskfast/config.json", "config.json"] {
                let store = StateStore::from_config_path(&shared.join(config));
                let msg = store.write_cursor(Some("c")).unwrap_err().to_string();
                assert!(msg.contains("group"), "{msg}");
                assert!(store.append_seen_line("e").is_err());
            }
            assert_eq!(names(&shared).len(), 0);
        }

        #[test]
        fn group_writable_state_files_are_refused() {
            let tmp = private_tempdir();
            let store = StateStore::from_config_path(&tmp.path().join("config.json"));
            for (file, mode) in [("events.cursor", 0o660), ("events.seen", 0o660)] {
                let path = tmp.path().join(file);
                fs::write(&path, "old\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            assert!(store.read_cursor_strict().is_err());
            assert!(store.write_cursor(Some("new")).is_err());
            assert!(store.verify_leaf(StateAsset::EventsCursor).is_err());
            assert!(store.load_seen_lines().is_err());
            assert!(store.append_seen_line("b").is_err());
            assert_eq!(
                fs::read_to_string(tmp.path().join("events.cursor")).unwrap(),
                "old\n"
            );
            assert_eq!(
                fs::read_to_string(tmp.path().join("events.seen")).unwrap(),
                "old\n"
            );
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn ancestor_with_search_only_permission_is_walked() {
            let tmp = private_tempdir();
            let hop = tmp.path().join("x");
            fs::create_dir(&hop).unwrap();
            fs::set_permissions(&hop, fs::Permissions::from_mode(0o311)).unwrap();
            let store = StateStore::from_config_path(&hop.join(".taskfast/config.json"));
            let res = store.write_cursor(Some("c"));
            fs::set_permissions(&hop, fs::Permissions::from_mode(0o700)).unwrap();
            res.unwrap();
        }

        #[test]
        fn commit_rechecks_destination() {
            let tmp = private_tempdir();
            let dest = tmp.path().join("secret");
            let other = tmp.path().join("other");
            fs::write(&other, "keep").unwrap();
            let staged = StateStore::stage_path(&dest).unwrap();
            symlink(&other, &dest).unwrap();
            assert!(staged.commit(b"s3").is_err());
            assert!(fs::symlink_metadata(&dest)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read_to_string(&other).unwrap(), "keep");
            assert_eq!(names(tmp.path()), vec!["other", "secret"]);

            fs::remove_file(&dest).unwrap();
            let staged = StateStore::stage_path(&dest).unwrap();
            fs::write(&dest, "loose").unwrap();
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o666)).unwrap();
            assert!(staged.commit(b"s3").is_err());
            assert_eq!(fs::read_to_string(&dest).unwrap(), "loose");
            assert_eq!(names(tmp.path()), vec!["other", "secret"]);
        }
    }
}
