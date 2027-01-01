// SPDX-License-Identifier: MIT
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fd::OwnedFd;
use rustix::fs::{
    fchmod, flock, fstat, mkdirat, openat, renameat, statat, unlinkat, AtFlags, Dir,
    FlockOperation, Mode, OFlags, Stat,
};
use rustix::fs::{renameat_with, RenameFlags};
use rustix::io::Errno;

use super::{
    dir_flags, file_mode, leaf_of, open_dir, open_dir_pinned, open_dir_pinned_existing, os_err,
    owned_single_regular, provision_gitignore, recheck_dir, recheck_origin, refusal, same_entry,
    stage_in, sync_plan, trusted_leaf, trusted_state_dir, Staged, SyncDirs, VerifiedDir,
};

const PENDING_DIR: &str = ".taskfast-pending";
const LOCK_FILE: &str = ".taskfast-config.lock";
const CONFIG_LOCK: &str = LOCK_FILE;
const SECRET_PREFIX: &str = "secret-";
const KEY_PREFIX: &str = "key-";

mod key;
pub(in crate::state_store) use key::{find_key_records, reserve_key, resume_key, KeyAttempt};
pub(crate) use key::{FoundKey, Retired};
const ATTEMPTS_DIR: &str = "attempts";
const MAX_BASELINE: u64 = 64 * 1024;
const LOCK_POLL: Duration = Duration::from_millis(20);

const LOCK_WAIT_MS: u64 = 5000;

#[cfg(test)]
thread_local! {
    static LOCK_WAIT_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn lock_wait_ms() -> u64 {
    #[cfg(test)]
    if let Some(ms) = LOCK_WAIT_OVERRIDE.with(std::cell::Cell::get) {
        return ms;
    }
    LOCK_WAIT_MS
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<Point>> = const { std::cell::Cell::new(None) };
    static FAIL_DIR: std::cell::RefCell<Option<OsString>> = const { std::cell::RefCell::new(None) };
    static FAIL_LIST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VANISH_AFTER_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Try index (0-based) whose path check fails with a transient error while the file stays.
    static CHECK_ERR_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// How many lookups on that try still fail.
    static CHECK_ERRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STAT_ERR_AFTER_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STAT_ERR_LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum Point {
    PendingFile,
    PendingDirs,
    DestinationDirs,
    IgnoreFile,
}

#[cfg(test)]
fn injected(point: Point) -> io::Result<()> {
    if FAIL_AT.with(std::cell::Cell::get) == Some(point) {
        return Err(io::Error::other("injected sync failure"));
    }
    Ok(())
}

#[cfg(test)]
fn injected_dir(shown: &Path) -> io::Result<()> {
    let hit = FAIL_DIR.with(|f| {
        f.borrow()
            .as_deref()
            .is_some_and(|name| shown.file_name() == Some(name))
    });
    if hit {
        return Err(io::Error::other("injected sync failure"));
    }
    Ok(())
}

fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(test)]
    injected(Point::PendingFile)?;
    file.sync_all()
}

fn sync_dirs(plan: &SyncDirs, point: Point) -> io::Result<()> {
    plan.run(|shown| {
        #[cfg(test)]
        {
            injected(point)?;
            injected_dir(shown)?;
        }
        let _ = (shown, point);
        Ok(())
    })
}

fn sync_ignore_file(dir: &VerifiedDir) -> io::Result<()> {
    #[cfg(test)]
    injected(Point::IgnoreFile)?;
    let path = dir.1.join(".gitignore");
    let fd = openat(
        &dir.0,
        ".gitignore",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| os_err(&path, e))?;
    rustix::fs::fsync(&fd).map_err(|e| os_err(&path, e))
}

pub(super) fn is_inside_pending(dir: &VerifiedDir) -> bool {
    dir.1.components().any(|c| {
        c.as_os_str()
            .as_bytes()
            .eq_ignore_ascii_case(PENDING_DIR.as_bytes())
    })
}

fn is_reservation_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    let Some(rest) = [SECRET_PREFIX, KEY_PREFIX]
        .iter()
        .find_map(|p| bytes.strip_prefix(p.as_bytes()))
    else {
        return false;
    };
    let Some(id) = rest.strip_suffix(b".json") else {
        return false;
    };
    id.len() == 32 && id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

struct Pending {
    dir: Arc<VerifiedDir>,
    name: OsString,
    file: File,
    ident: Stat,
    holds: bool,
    /// The writer gave up on this key; the file may remain, but no resume note is owed.
    lost: bool,
    prefix: &'static str,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.holds {
            let _ = remove_own(&self.dir, &self.name, &self.ident);
        }
    }
}

struct Destination {
    staged: Staged,
    baseline: Option<Vec<u8>>,
    sync: SyncDirs,
}

pub(in crate::state_store) struct SecretAttempt {
    pending: Pending,
    pending_sync: SyncDirs,
    destination: Option<Destination>,
    notes: Vec<String>,
}

#[cfg_attr(test, derive(Debug))]
pub(in crate::state_store) struct Saved {
    pub(in crate::state_store) persisted: bool,
    pub(in crate::state_store) pending: Option<String>,
    pub(in crate::state_store) warnings: Vec<String>,
}

struct Locked<'a>(&'a OwnedFd);

fn wait_for_lock(fd: &OwnedFd, shown: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(lock_wait_ms());
    loop {
        match flock(fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(Errno::WOULDBLOCK) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(Errno::WOULDBLOCK) => {
                return Err(io::Error::other(format!(
                    "another command holds the lock on {}",
                    shown.display()
                )))
            }
            Err(e) => return Err(os_err(shown, e)),
        }
    }
}

impl<'a> Locked<'a> {
    fn acquire(fd: &'a OwnedFd, shown: &Path) -> io::Result<Self> {
        wait_for_lock(fd, shown)?;
        Ok(Self(fd))
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let _ = flock(self.0, FlockOperation::Unlock);
    }
}

pub(super) fn open_config_lock(dir: &VerifiedDir) -> io::Result<OwnedFd> {
    open_lock_fd(dir, OsStr::new(CONFIG_LOCK))
}

fn open_lock_fd(dir: &VerifiedDir, name: &OsStr) -> io::Result<OwnedFd> {
    let path = dir.1.join(name);
    let fd = openat(
        &dir.0,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        file_mode(),
    )
    .map_err(|e| match e {
        Errno::LOOP => refusal(&path, "not a regular file"),
        e => os_err(&path, e),
    })?;
    owned_single_regular(&fstat(&fd).map_err(|e| os_err(&path, e))?, &path)?;
    fchmod(&fd, file_mode()).map_err(|e| os_err(&path, e))?;
    Ok(fd)
}

fn open_lock_file(dir: &VerifiedDir, name: &OsStr, wait: bool) -> io::Result<OwnedFd> {
    let path = dir.1.join(name);
    let fd = open_lock_fd(dir, name)?;
    if wait {
        wait_for_lock(&fd, &path)?;
    } else {
        flock(&fd, FlockOperation::NonBlockingLockExclusive).map_err(|e| match e {
            Errno::WOULDBLOCK => io::Error::new(
                io::ErrorKind::WouldBlock,
                "another `taskfast` command is already minting for this config; wait for it to finish",
            ),
            e => os_err(&path, e),
        })?;
    }
    Ok(fd)
}

pub(in crate::state_store) struct AttemptGuard {
    fd: OwnedFd,
}

// Closing alone is not enough: a forked child shares the lock until it execs.
impl Drop for AttemptGuard {
    fn drop(&mut self) {
        let _ = flock(&self.fd, FlockOperation::Unlock);
    }
}

pub(in crate::state_store) fn attempt_guard(
    root: &Path,
    config: &OsStr,
) -> io::Result<AttemptGuard> {
    if is_reserved_name(config) {
        return Err(refusal(
            Path::new(config),
            "that file name is reserved by the CLI",
        ));
    }
    let pending = open_pending(root)?;
    let shown = pending.1.join(ATTEMPTS_DIR);
    match mkdirat(&pending.0, ATTEMPTS_DIR, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(os_err(&shown, e)),
    }
    let fd = openat(&pending.0, ATTEMPTS_DIR, dir_flags(), Mode::empty())
        .map_err(|e| os_err(&shown, e))?;
    trusted_state_dir(&fd, &shown)?;
    let attempts = VerifiedDir(fd, shown, None);
    open_lock_file(&attempts, config, false).map(|fd| AttemptGuard { fd })
}

fn remove_own(dir: &VerifiedDir, name: &OsStr, ident: &Stat) -> io::Result<()> {
    match statat(&dir.0, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(now) if same_entry(&now, ident) => {
            unlinkat(&dir.0, name, AtFlags::empty()).map_err(io::Error::from)
        }
        Ok(_) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn located(dir: &VerifiedDir, name: &OsStr, ident: Option<&Stat>) -> io::Result<Option<String>> {
    let held = fstat(&dir.0)?;
    let Some(now) = open_dir(&dir.1, false)? else {
        return Ok(None);
    };
    let now = fstat(&now.0)?;
    let there = match statat(&dir.0, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(now) => ident.is_none_or(|ident| same_entry(&now, ident)),
        Err(Errno::NOENT) => false,
        Err(e) => return Err(e.into()),
    };
    Ok((there && same_entry(&held, &now)).then(|| dir.1.join(name).display().to_string()))
}

fn unverified(dir: &VerifiedDir, name: &OsStr) -> String {
    format!(
        "{} (its location could not be verified; last known directory {})",
        name.to_string_lossy(),
        dir.1.display()
    )
}

fn named(dir: &VerifiedDir, name: &OsStr, ident: Option<&Stat>) -> String {
    located(dir, name, ident)
        .ok()
        .flatten()
        .unwrap_or_else(|| unverified(dir, name))
}

fn ensure_ignore(dir: &VerifiedDir) -> io::Result<()> {
    provision_gitignore(&dir.0, &dir.1)?;
    let body = read_baseline(dir, OsStr::new(".gitignore"))?.unwrap_or_default();
    if body == b"*\n" || body == b"*" {
        Ok(())
    } else {
        Err(refusal(
            &dir.1.join(".gitignore"),
            "the pending directory's ignore file must hold exactly `*`",
        ))
    }
}

fn open_pending(root: &Path) -> io::Result<Arc<VerifiedDir>> {
    let dir = open_pending_dir(root, true)?;
    ensure_ignore(&dir)?;
    Ok(Arc::new(dir))
}

fn open_pending_existing(root: &Path) -> io::Result<Arc<VerifiedDir>> {
    open_pending_dir(root, false).map(Arc::new)
}

fn open_pending_dir(root: &Path, create: bool) -> io::Result<VerifiedDir> {
    let mut parent = if create {
        open_dir_pinned(root)?
    } else {
        open_dir_pinned_existing(root)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "state directory is missing"))?
    };
    let shown = parent.1.join(PENDING_DIR);
    let mut chain = parent
        .2
        .take()
        .ok_or_else(|| refusal(&parent.1, "state directory is not pinned"))?;
    if create {
        match mkdirat(&parent.0, PENDING_DIR, Mode::RWXU) {
            Ok(()) => chain.created.push(super::register_created(
                &parent.0,
                &parent.1,
                OsStr::new(PENDING_DIR),
            )?),
            Err(Errno::EXIST) => {}
            Err(e) => return Err(os_err(&shown, e)),
        }
    }
    let fd = openat(&parent.0, PENDING_DIR, dir_flags(), Mode::empty()).map_err(|e| match e {
        Errno::LOOP | Errno::NOTDIR => refusal(&shown, "not a directory (a link is not followed)"),
        e => os_err(&shown, e),
    })?;
    trusted_state_dir(&fd, &shown)?;
    let st = fstat(&fd).map_err(|e| os_err(&shown, e))?;
    if st.st_mode & 0o077 != 0 {
        return Err(refusal(&shown, "the pending directory must be owner-only"));
    }
    chain.held.push((parent.0, parent.1));
    Ok(VerifiedDir(fd, shown, Some(chain)))
}

fn read_baseline(dir: &VerifiedDir, leaf: &OsStr) -> io::Result<Option<Vec<u8>>> {
    let body = read_capped(dir, leaf, MAX_BASELINE + 1)?;
    if body.as_ref().is_some_and(|b| b.len() as u64 > MAX_BASELINE) {
        return Err(refusal(
            &dir.1.join(leaf),
            "file is too large to be a webhook secret",
        ));
    }
    Ok(body)
}

fn read_capped(dir: &VerifiedDir, leaf: &OsStr, cap: u64) -> io::Result<Option<Vec<u8>>> {
    let path = dir.1.join(leaf);
    let fd = match openat(
        &dir.0,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(refusal(&path, "not a regular file")),
        Err(e) => return Err(os_err(&path, e)),
    };
    trusted_leaf(&fstat(&fd).map_err(|e| os_err(&path, e))?, &path)?;
    let mut body = Vec::new();
    File::from(fd).take(cap).read_to_end(&mut body)?;
    Ok(Some(body))
}

pub(super) fn is_reserved_name(leaf: &OsStr) -> bool {
    [PENDING_DIR, LOCK_FILE]
        .iter()
        .any(|n| leaf.as_bytes().eq_ignore_ascii_case(n.as_bytes()))
}

fn within(dir: &VerifiedDir, other: &Stat) -> bool {
    let held = dir.2.iter().flat_map(|c| c.held.iter().map(|(f, _)| f));
    held.chain(std::iter::once(&dir.0))
        .any(|fd| fstat(fd).is_ok_and(|st| same_entry(&st, other)))
}

fn guard_destination(pending: &VerifiedDir, dest: &VerifiedDir, leaf: &OsStr) -> io::Result<()> {
    let shown = dest.1.join(leaf);
    let pending_st = fstat(&pending.0).map_err(|e| os_err(&pending.1, e))?;
    if is_inside_pending(dest) || within(dest, &pending_st) {
        return Err(refusal(
            &shown,
            "that path is inside the pending directory, which holds one-time credentials",
        ));
    }
    let root = pending
        .2
        .as_ref()
        .and_then(|c| c.held.last())
        .ok_or_else(|| refusal(&pending.1, "state directory is not pinned"))?;
    let root_st = fstat(&root.0).map_err(|e| os_err(&root.1, e))?;
    let dest_st = fstat(&dest.0).map_err(|e| os_err(&dest.1, e))?;
    let config_lock = leaf.as_bytes().eq_ignore_ascii_case(LOCK_FILE.as_bytes());
    if config_lock || (is_reserved_name(leaf) && same_entry(&dest_st, &root_st)) {
        return Err(refusal(&shown, "that file name is reserved by the CLI"));
    }
    Ok(())
}

fn create_pending(dir: &Arc<VerifiedDir>, prefix: &'static str) -> io::Result<Pending> {
    for _ in 0..4 {
        let id = uuid::Uuid::new_v4().simple();
        let name = OsString::from(format!("{prefix}{id}.json"));
        let temp = OsString::from(format!(".reserving-{id}"));
        let path = dir.1.join(&name);
        let fd = openat(
            &dir.0,
            &temp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            file_mode(),
        )
        .map_err(|e| os_err(&path, e))?;
        fchmod(&fd, file_mode()).map_err(|e| os_err(&path, e))?;
        flock(&fd, FlockOperation::NonBlockingLockExclusive).map_err(|e| os_err(&path, e))?;
        #[cfg(test)]
        run_reserve_hook();
        let ident = fstat(&fd).map_err(|e| os_err(&path, e))?;
        claim_name(&dir.0, &temp, &name).map_err(|e| {
            let _ = unlinkat(&dir.0, &temp, AtFlags::empty());
            io::Error::new(e.kind(), format!("{}: {e}", path.display()))
        })?;
        if statat(&dir.0, &name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| same_entry(&now, &ident))
        {
            return Ok(Pending {
                dir: dir.clone(),
                name,
                file: File::from(fd),
                ident,
                holds: false,
                lost: false,
                prefix,
            });
        }
    }
    Err(refusal(
        &dir.1,
        "pending file was removed while it was reserved",
    ))
}

fn unreadable(dir: &VerifiedDir, name: &OsStr) -> String {
    format!(
        "could not read the pending file {}; it is kept",
        named(dir, name, None)
    )
}

fn inspect(dir: &VerifiedDir, name: &OsStr) -> Option<String> {
    let path = dir.1.join(name);
    let fd = match openat(
        &dir.0,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return None,
        Err(_) => return Some(unreadable(dir, name)),
    };
    if !is_reservation_name(name) {
        return Some(unreadable(dir, name));
    }
    let Ok(first) = fstat(&fd) else {
        return Some(unreadable(dir, name));
    };
    if owned_single_regular(&first, &path).is_err() {
        return Some(unreadable(dir, name));
    }
    #[cfg(test)]
    run_scan_hook();
    match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return None,
        Err(_) => return Some(unreadable(dir, name)),
    }
    let Ok(st) = fstat(&fd) else {
        return Some(unreadable(dir, name));
    };
    let key = name.as_bytes().starts_with(KEY_PREFIX.as_bytes());
    if st.st_size == 0 {
        let _ = remove_own(dir, name, &st);
        return Some(
            if key {
                "an earlier `init` may have created an agent whose key was lost; check your agents and remove any you do not recognise"
            } else {
                "an earlier registration may have created a webhook whose secret was lost; run `taskfast webhook delete`, then register again to get a new secret"
            }
            .to_string(),
        );
    }
    let mut body = Vec::new();
    if File::from(fd)
        .take(MAX_BASELINE)
        .read_to_end(&mut body)
        .is_err()
    {
        return Some(unreadable(dir, name));
    }
    let record: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
    if key && record.as_ref().is_some_and(|v| v["kind"] == "uncertain") {
        return Some(format!(
            "an earlier `init` may have created an agent whose key was never received; its record is kept at {}",
            named(dir, name, Some(&st))
        ));
    }
    let (kind, field) = if key {
        ("key", "api_key")
    } else {
        ("secret", "secret")
    };
    let valid = record
        .as_ref()
        .is_some_and(|v| v["kind"] == kind && v[field].is_string());
    if valid && key {
        Some(format!(
            "a new agent's key from an earlier run is kept at {}",
            named(dir, name, Some(&st))
        ))
    } else if valid {
        Some(format!(
            "a webhook secret from an earlier run is kept at {}; its `secret` field is the value for your secret file, or run `taskfast webhook delete` and register again",
            named(dir, name, Some(&st))
        ))
    } else {
        Some(unreadable(dir, name))
    }
}

fn listed(dir: &VerifiedDir) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(&dir.0)? {
        #[cfg(test)]
        let entry = if FAIL_LIST.with(std::cell::Cell::get) && !names.is_empty() {
            Err(Errno::IO)
        } else {
            entry
        };
        names.push(OsStr::from_bytes(entry?.file_name().to_bytes()).to_os_string());
    }
    Ok(names)
}

fn scan(dir: &VerifiedDir, own: &OsStr) -> Vec<String> {
    let Ok(names) = listed(dir) else {
        return vec![format!(
            "could not list the pending directory {}",
            dir.1.display()
        )];
    };
    names
        .iter()
        .filter(|n| {
            *n != own
                && [SECRET_PREFIX, KEY_PREFIX]
                    .iter()
                    .any(|p| n.as_bytes().starts_with(p.as_bytes()))
        })
        .filter_map(|n| inspect(dir, n))
        .collect()
}

pub(in crate::state_store) fn reserve(
    root: &Path,
    dest: Option<&Path>,
) -> io::Result<SecretAttempt> {
    let pending_dir = open_pending(root)?;
    let destination = match dest {
        Some(path) => {
            let leaf = leaf_of(path)?;
            let dest_dir = open_dir_pinned(path.parent().unwrap_or(Path::new("")))?;
            guard_destination(&pending_dir, &dest_dir, leaf)?;
            let baseline = read_baseline(&dest_dir, leaf)?;
            let sync = sync_plan(&dest_dir)?;
            let staged = stage_in(Arc::new(dest_dir), leaf)?;
            Some(Destination {
                staged,
                baseline,
                sync,
            })
        }
        None => None,
    };
    let pending_sync = sync_plan(&pending_dir)?;
    let pending = create_pending(&pending_dir, SECRET_PREFIX)?;
    let notes = scan(&pending_dir, &pending.name);
    Ok(SecretAttempt {
        pending,
        pending_sync,
        destination,
        notes,
    })
}

fn claim_name(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
    rename_new(dir, from, to).or_else(|_| renameat(dir, from, dir, to).map_err(io::Error::from))
}

fn rename_new(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
    match renameat_with(dir, from, dir, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(io::Error::other(
            "a file appeared there while the command ran",
        )),
        Err(e) if [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::NOTSUP].contains(&e) => {
            Err(io::Error::other(
                "this directory cannot do a no-replace rename, so a new secret file cannot be created here safely",
            ))
        }
        Err(e) => Err(e.into()),
    }
}

pub(in crate::state_store) fn publish_config(
    staged: Staged,
    contents: &[u8],
    baseline: Option<Vec<u8>>,
) -> io::Result<()> {
    publish(staged, baseline, contents, Some(CONFIG_LOCK))
}

fn publish(
    mut staged: Staged,
    baseline: Option<Vec<u8>>,
    contents: &[u8],
    lock_file: Option<&str>,
) -> io::Result<()> {
    let dir = staged.dir.clone();
    let _file_lock = match (lock_file, staged.lock.take()) {
        (None, _) => None,
        (Some(_), Some(fd)) => {
            wait_for_lock(&fd, &dir.1.join(CONFIG_LOCK))?;
            Some(fd)
        }
        (Some(name), None) => Some(open_lock_file(&dir, OsStr::new(name), true)?),
    };
    let _dir_lock = match lock_file {
        Some(_) => None,
        None => Some(Locked::acquire(&dir.0, &dir.1)?),
    };
    recheck_dir(&dir)?;
    recheck_origin(&dir, staged.origin.as_deref())?;
    staged.write_contents(contents)?;
    #[cfg(test)]
    run_synced_hook();
    let cap = baseline.as_ref().map_or(0, Vec::len) as u64 + 1;
    if read_capped(&dir, &staged.dest, cap)? != baseline {
        return Err(io::Error::other(format!(
            "{} changed while the command ran",
            staged.shown.display()
        )));
    }
    recheck_dir(&dir)?;
    #[cfg(test)]
    run_checked_hook(&staged.shown);
    recheck_origin(&dir, staged.origin.as_deref())?;
    match baseline {
        None => rename_new(&dir.0, &staged.tmp, &staged.dest)?,
        Some(_) => {
            renameat(&dir.0, &staged.tmp, &dir.0, &staged.dest).map_err(io::Error::from)?;
        }
    }
    staged.done = true;
    Ok(())
}

enum Stored {
    Lost(String),
    /// The path check itself failed, so the copy may still be on disk.
    Unverified(String),
    Unsynced(String),
}

fn store(
    pending: &mut Pending,
    plan: &SyncDirs,
    body: &[u8],
    lost: impl Fn(String) -> String,
    unsure: impl Fn(String, String) -> String,
    unsynced: impl Fn(String, String) -> String,
) -> io::Result<()> {
    let stored = write_copies(pending, plan, body);
    pending.lost = matches!(stored, Err(Stored::Lost(_) | Stored::Unverified(_)));
    let (dir, name) = (&pending.dir, &pending.name);
    stored.map_err(|stored| {
        io::Error::other(match stored {
            Stored::Lost(e) => lost(e),
            Stored::Unverified(e) => unsure(unverified(dir, name), e),
            Stored::Unsynced(e) => unsynced(named(dir, name, Some(&pending.ident)), e),
        })
    })
}

/// Lookups of the pending name; the last one decides, so a lookup error on it is reported as unverified.
const LOOKUPS: usize = 4;

fn write_copies(pending: &mut Pending, plan: &SyncDirs, body: &[u8]) -> Result<(), Stored> {
    for try_no in 0..3 {
        let _ = try_no; // only the test hook reads it
        recheck_dir(&pending.dir).map_err(|e| {
            Stored::Lost(format!("the pending directory is no longer trusted ({e})"))
        })?;
        ensure_ignore(&pending.dir).map_err(|e| {
            Stored::Lost(format!(
                "the pending directory's ignore file is not usable ({e})"
            ))
        })?;
        sync_ignore_file(&pending.dir).map_err(|e| {
            Stored::Lost(format!(
                "the pending directory's ignore file could not be synced ({e})"
            ))
        })?;
        let named_now = statat(&pending.dir.0, &pending.name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| same_entry(&now, &pending.ident));
        if !named_now || !still_private_and_empty(&pending.file) {
            let dir = pending.dir.clone();
            *pending = create_pending(&dir, pending.prefix)
                .map_err(|e| Stored::Lost(format!("no pending file could be reserved ({e})")))?;
        }
        pending
            .file
            .write_all(body)
            .map_err(|e| Stored::Lost(format!("the pending file could not be written ({e})")))?;
        pending.holds = true;
        sync_file(&pending.file)
            .and_then(|()| sync_dirs(plan, Point::PendingDirs))
            .map_err(|e| Stored::Unsynced(e.to_string()))?;
        #[cfg(test)]
        STAT_ERR_LIVE.with(|c| c.set(STAT_ERR_AFTER_SYNC.with(std::cell::Cell::get)));
        #[cfg(test)]
        let transient = CHECK_ERR_AT.with(std::cell::Cell::get) == Some(try_no);
        #[cfg(test)]
        if VANISH_AFTER_SYNC.with(std::cell::Cell::get) && !transient {
            let _ = unlinkat(&pending.dir.0, &pending.name, AtFlags::empty());
        }
        let mut failed = None;
        for _ in 0..LOOKUPS {
            #[cfg(test)]
            let looked =
                if transient && CHECK_ERRS.with(|c| c.replace(c.get().saturating_sub(1))) > 0 {
                    Err(Errno::IO)
                } else {
                    statat(&pending.dir.0, &pending.name, AtFlags::SYMLINK_NOFOLLOW)
                };
            #[cfg(not(test))]
            let looked = statat(&pending.dir.0, &pending.name, AtFlags::SYMLINK_NOFOLLOW);
            match looked {
                Ok(now) if same_entry(&now, &pending.ident) => return Ok(()),
                // only a confirmed miss or replacement earns a fresh copy
                Ok(_) | Err(Errno::NOENT) => {
                    failed = None;
                    break;
                }
                Err(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            return Err(Stored::Unverified(e.to_string()));
        }
    }
    Err(Stored::Lost(
        "the pending file kept disappearing while it was written".into(),
    ))
}

fn pending_stat(file: &File) -> Result<Stat, Errno> {
    let st = fstat(file)?;
    #[cfg(test)]
    if STAT_ERR_LIVE.with(std::cell::Cell::get) {
        return Err(Errno::IO);
    }
    Ok(st)
}

fn still_private_and_empty(file: &File) -> bool {
    pending_stat(file).is_ok_and(|st| {
        st.st_nlink == 1
            && st.st_size == 0
            && st.st_uid == rustix::process::geteuid().as_raw()
            && Mode::from_raw_mode(st.st_mode) == file_mode()
    })
}

impl SecretAttempt {
    pub(in crate::state_store) fn notes(&self) -> &[String] {
        &self.notes
    }

    pub(in crate::state_store) fn save(mut self, secret: &str) -> io::Result<Saved> {
        let destination_shown: Option<PathBuf> =
            self.destination.as_ref().map(|d| d.staged.shown.clone());
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let record = serde_json::json!({
            "kind": "secret",
            "secret": secret,
            "destination": destination_shown.as_ref().map(|p| p.display().to_string()),
            "created": created,
        });
        let body = serde_json::to_vec(&record).map_err(io::Error::other)?;
        let use_it = destination_shown.as_ref().map_or_else(
            || "the value is its `secret` field".to_string(),
            |d| format!("put its `secret` field into {}", d.display()),
        );
        let advice = format!("; {use_it}, or run `taskfast webhook delete` and register again");
        let kept = |pending: &Pending, reason: String| {
            let at = named(&pending.dir, &pending.name, Some(&pending.ident));
            io::Error::other(format!(
                "the webhook secret is kept at {at}: {reason}{advice}"
            ))
        };
        store(
            &mut self.pending,
            &self.pending_sync,
            &body,
            |e| {
                format!("the webhook secret was lost and could not be saved: {e}; run `taskfast webhook delete`, then register again to get a new secret")
            },
            |at, e| {
                format!("the webhook secret may still be at {at}: it could not be verified ({e}){advice}")
            },
            |at, e| {
                format!("the webhook secret is kept at {at}: it was written but not synced ({e}){advice}")
            },
        )?;
        let Some(destination) = self.destination.take() else {
            return Ok(Saved {
                persisted: false,
                pending: Some(named(
                    &self.pending.dir,
                    &self.pending.name,
                    Some(&self.pending.ident),
                )),
                warnings: Vec::new(),
            });
        };
        let Destination {
            staged,
            baseline,
            sync,
        } = destination;
        publish(staged, baseline, secret.as_bytes(), None).map_err(|e| {
            kept(
                &self.pending,
                format!("it could not be moved into place ({e})"),
            )
        })?;
        sync_dirs(&sync, Point::DestinationDirs).map_err(|e| {
            kept(
                &self.pending,
                format!("it was moved into place but may not be durable ({e})"),
            )
        })?;
        let mut warnings = Vec::new();
        if let Err(e) = remove_own(&self.pending.dir, &self.pending.name, &self.pending.ident) {
            warnings.push(format!(
                "the secret is saved, but the pending copy at {} could not be removed ({e}); delete it by hand",
                named(&self.pending.dir, &self.pending.name, Some(&self.pending.ident))
            ));
        }
        Ok(Saved {
            persisted: true,
            pending: None,
            warnings,
        })
    }
}

#[cfg(test)]
thread_local! {
    static SCAN_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_scan_hook() {
    SCAN_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static FOUND_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_found_hook() {
    FOUND_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static RESERVE_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_reserve_hook() {
    RESERVE_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static SYNCED_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_synced_hook() {
    SYNCED_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static STAGED_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn run_staged_hook() {
    STAGED_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static PUBLISHED_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_published_hook() {
    PUBLISHED_HOOK.with(|h| {
        if let Some(hook) = h.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
type CheckedHook = Box<dyn Fn() + Send + Sync>;

#[cfg(test)]
static CHECKED_HOOKS: std::sync::Mutex<Vec<(PathBuf, CheckedHook)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_checked_hook(shown: &Path) {
    let hooks = CHECKED_HOOKS.lock().unwrap();
    if let Some((_, hook)) = hooks.iter().find(|(p, _)| p == shown) {
        hook();
    }
}

#[cfg(test)]
pub(super) fn on_checked(shown: PathBuf, hook: CheckedHook) {
    CHECKED_HOOKS.lock().unwrap().push((shown, hook));
}

/// Test hook for callers outside this module: every pending write vanishes
/// after its sync, or the pending directory sync fails.
#[cfg(test)]
pub(crate) fn inject(vanish_after_sync: bool, fail_dirs_sync: bool, stat_fault_after_sync: bool) {
    CHECK_ERR_AT.with(|c| c.set(None));
    STAT_ERR_AFTER_SYNC.with(|c| c.set(stat_fault_after_sync));
    STAT_ERR_LIVE.with(|c| c.set(false));
    VANISH_AFTER_SYNC.with(|v| v.set(vanish_after_sync));
    fail_next(fail_dirs_sync.then_some(Point::PendingDirs));
}

#[cfg(test)]
pub(super) fn fail_next(at: Option<Point>) {
    FAIL_AT.with(|f| f.set(at));
}

#[cfg(test)]
fn fail_list(on: bool) {
    FAIL_LIST.with(|f| f.set(on));
}

#[cfg(test)]
pub(super) fn fail_dir(name: Option<&OsStr>) {
    FAIL_DIR.with(|f| *f.borrow_mut() = name.map(OsStr::to_os_string));
}

#[cfg(test)]
pub(super) fn set_lock_wait_ms(ms: u64) {
    LOCK_WAIT_OVERRIDE.with(|w| w.set(Some(ms)));
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::super::dir_flags;
    use super::*;

    fn private() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn root_in(tmp: &Path, name: &str) -> PathBuf {
        let root = tmp.join(name);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn secret_files(root: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(root.join(PENDING_DIR))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.as_bytes().starts_with(SECRET_PREFIX.as_bytes()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }

    struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            fail_next(None);
            fail_dir(None);
            LOCK_WAIT_OVERRIDE.with(|w| w.set(None));
            VANISH_AFTER_SYNC.with(|v| v.set(false));
            CHECK_ERR_AT.with(|c| c.set(None));
            CHECK_ERRS.with(|c| c.set(0));
            STAT_ERR_AFTER_SYNC.with(|c| c.set(false));
            STAT_ERR_LIVE.with(|c| c.set(false));
            PUBLISHED_HOOK.with(|h| *h.borrow_mut() = None);
            STAGED_HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    #[test]
    fn one_failed_lookup_is_retried_and_the_save_finishes() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        CHECK_ERR_AT.with(|c| c.set(Some(0)));
        CHECK_ERRS.with(|c| c.set(1));

        attempt.store(fields("minted-key")).unwrap();

        assert_eq!(key_files(&root).len(), 1, "no replacement copy");
        assert!(attempt.location().is_some());
        attempt.activate(b"{\"k\":1}").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("config.json")).unwrap(),
            "{\"k\":1}"
        );
        assert_eq!(key_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn three_failed_lookups_then_a_matching_one_still_saves_the_secret() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        CHECK_ERR_AT.with(|c| c.set(Some(0)));
        CHECK_ERRS.with(|c| c.set(3));

        let saved = attempt.save("whsec_x").unwrap();

        assert!(saved.persisted);
        assert!(fs::read_to_string(&dest).unwrap().contains("whsec_x"));
    }

    #[test]
    fn a_failed_metadata_read_after_the_sync_does_not_lose_the_key() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        STAT_ERR_AFTER_SYNC.with(|c| c.set(true));

        attempt.store(fields("minted-key")).unwrap();

        assert!(attempt.location().is_some_and(|at| at.contains("key-")));
        assert_eq!(key_files(&root).len(), 1);
    }

    #[test]
    fn a_failed_path_check_after_two_vanished_copies_keeps_the_third() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        VANISH_AFTER_SYNC.with(|v| v.set(true));
        CHECK_ERR_AT.with(|c| c.set(Some(2)));
        CHECK_ERRS.with(|c| c.set(usize::MAX));

        let err = attempt.store(fields("minted-key")).unwrap_err().to_string();

        assert!(err.contains("could not be verified"), "{err}");
        assert!(err.contains("key-"), "{err}");
        assert!(err.contains("last known directory"), "{err}");
        assert!(err.contains(".taskfast-pending"), "{err}");
        assert!(!err.contains("rerun"), "{err}");
        assert!(!err.contains("was lost"), "{err}");
        assert!(
            attempt.location().is_none(),
            "a lost key gets no resume note"
        );
        drop(attempt);
        let kept = key_files(&root);
        assert_eq!(kept.len(), 1, "cleanup must not delete the last copy");
        assert!(fs::read_to_string(&kept[0]).unwrap().contains("minted-key"));
    }

    const LOST: &str =
        "the pending directory's ignore file could not be synced (injected sync failure)";

    fn each_failed_store(
        run: impl Fn(&Path) -> (String, Option<String>),
    ) -> [(String, Option<String>, PathBuf, usize); 3] {
        let _reset = Reset;
        [Some(Point::IgnoreFile), None, Some(Point::PendingDirs)].map(|point| {
            let tmp = private();
            let root = root_in(&tmp.path().canonicalize().unwrap(), "root");
            fail_next(point);
            CHECK_ERR_AT.with(|c| c.set(point.is_none().then_some(0)));
            CHECK_ERRS.with(|c| c.set(usize::MAX));
            let (said, location) = run(&root);
            let mut left = secret_files(&root);
            left.extend(key_files(&root));
            let count = left.len();
            (said, location, left.pop().unwrap_or_default(), count)
        })
    }

    fn unsure_at(file: &Path) -> String {
        format!(
            "{} (its location could not be verified; last known directory {})",
            file.file_name().unwrap().to_str().unwrap(),
            file.parent().unwrap().display()
        )
    }

    #[test]
    fn each_failed_secret_save_says_its_full_sentence() {
        for dest in [None, Some("hook.secret")] {
            let [lost, unsure, unsynced] = each_failed_store(|root| {
                let dest = dest.map(|name| root.join(name));
                let attempt = reserve(root, dest.as_deref()).unwrap();
                (attempt.save("whsec_minted").unwrap_err().to_string(), None)
            });
            let advice = |file: &Path| {
                let use_it = dest.map_or_else(
                    || "the value is its `secret` field".to_string(),
                    |name| {
                        let into = file.ancestors().nth(2).unwrap().join(name);
                        format!("put its `secret` field into {}", into.display())
                    },
                );
                format!("; {use_it}, or run `taskfast webhook delete` and register again")
            };

            assert_eq!(
                lost.0,
                format!("the webhook secret was lost and could not be saved: {LOST}; run `taskfast webhook delete`, then register again to get a new secret")
            );
            assert_eq!(
                unsure.0,
                format!(
                    "the webhook secret may still be at {}: it could not be verified (Input/output error (os error 5)){}",
                    unsure_at(&unsure.2),
                    advice(&unsure.2)
                )
            );
            assert_eq!(
                unsynced.0,
                format!(
                    "the webhook secret is kept at {}: it was written but not synced (injected sync failure){}",
                    unsynced.2.display(),
                    advice(&unsynced.2)
                )
            );
            assert_eq!([lost.3, unsure.3, unsynced.3], [0, 1, 1]);
        }
    }

    #[test]
    fn each_failed_key_save_says_its_full_sentence() {
        let [lost, unsure, unsynced] = each_failed_store(|root| {
            let mut attempt = key_attempt(root, "config.json");
            let said = attempt.store(fields("minted-key")).unwrap_err();
            (said.to_string(), attempt.location())
        });

        assert_eq!(
            lost.0,
            format!("the new agent's key was lost and could not be saved: {LOST}")
        );
        assert_eq!(
            unsure.0,
            format!(
                "the new agent's key may still be at {}: it could not be verified (Input/output error (os error 5))",
                unsure_at(&unsure.2)
            )
        );
        assert_eq!(
            unsynced.0,
            format!(
                "the new agent's key is kept at {}: it was written but not synced (injected sync failure)",
                unsynced.2.display()
            )
        );
        assert_eq!(
            [lost.1, unsure.1, unsynced.1],
            [None, None, Some(unsynced.2.display().to_string())]
        );
        assert_eq!([lost.3, unsure.3, unsynced.3], [0, 1, 1]);
    }

    #[test]
    fn each_failed_uncertain_mark_says_its_full_sentence() {
        let [lost, unsure, unsynced] = each_failed_store(|root| {
            let said = key_attempt(root, "config.json")
                .mark_uncertain("https://api.invalid".into(), "pat".into())
                .unwrap_err();
            (said.to_string(), None)
        });

        assert_eq!(
            lost.0,
            format!("the uncertain record could not be saved: {LOST}")
        );
        assert_eq!(
            unsure.0,
            format!(
                "the uncertain record may still be at {} but could not be verified (Input/output error (os error 5))",
                unsure_at(&unsure.2)
            )
        );
        assert_eq!(
            unsynced.0,
            format!(
                "the uncertain record is kept at {} but was not synced (injected sync failure)",
                unsynced.2.display()
            )
        );
        assert_eq!([lost.3, unsure.3, unsynced.3], [0, 1, 1]);
    }

    #[test]
    fn a_secret_moved_but_not_durable_says_its_full_sentence() {
        let _reset = Reset;
        let tmp = private();
        let base = tmp.path().canonicalize().unwrap();
        let root = root_in(&base, "root");
        let dest = base.join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        fail_next(Some(Point::DestinationDirs));

        let said = attempt.save("whsec_minted").unwrap_err().to_string();

        assert_eq!(
            said,
            format!(
                "the webhook secret is kept at {}: it was moved into place but may not be durable (injected sync failure); put its `secret` field into {}, or run `taskfast webhook delete` and register again",
                secret_files(&root)[0].display(),
                dest.display()
            )
        );
    }

    #[test]
    fn two_state_roots_writing_one_secret_file_never_overwrite_each_other() {
        let tmp = private();
        let (a, b) = (root_in(tmp.path(), "a"), root_in(tmp.path(), "b"));
        let dest = tmp.path().join("shared.secret");
        fs::write(&dest, "old").unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();

        let first = reserve(&a, Some(&dest)).unwrap();
        let second = reserve(&b, Some(&dest)).unwrap();
        assert!(first.save("secret-a").unwrap().persisted);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "secret-a");

        let err = second.save("secret-b").unwrap_err().to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert!(err.contains("is kept at"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "secret-a");
        let kept = secret_files(&b);
        assert_eq!(kept.len(), 1);
        assert!(fs::read_to_string(&kept[0]).unwrap().contains("secret-b"));
        assert_eq!(secret_files(&a), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_file_created_between_the_check_and_the_move_is_not_replaced() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("new.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        let shown = attempt.destination.as_ref().unwrap().staged.shown.clone();
        let create = dest.clone();
        on_checked(
            shown,
            Box::new(move || {
                fs::write(&create, "someone else").unwrap();
                fs::set_permissions(&create, fs::Permissions::from_mode(0o600)).unwrap();
            }),
        );

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("is kept at"), "{err}");
        assert!(err.contains("appeared there"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "someone else");
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn a_busy_lock_keeps_the_pending_copy_and_leaves_the_destination() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        let other = openat(rustix::fs::CWD, tmp.path(), dir_flags(), Mode::empty()).unwrap();
        flock(&other, FlockOperation::NonBlockingLockExclusive).unwrap();
        set_lock_wait_ms(40);

        let err = attempt.save("minted").unwrap_err().to_string();
        assert!(err.contains("holds the lock"), "{err}");
        assert!(!dest.exists());
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn sync_failures_keep_the_pending_copy_and_say_so() {
        let _reset = Reset;
        for (point, words) in [
            (Point::PendingFile, "written but not synced"),
            (Point::PendingDirs, "written but not synced"),
        ] {
            let tmp = private();
            let root = root_in(tmp.path(), "root");
            let dest = tmp.path().join("hook.secret");
            let attempt = reserve(&root, Some(&dest)).unwrap();
            fail_next(Some(point));
            let err = attempt.save("minted").unwrap_err().to_string();
            assert!(err.contains(words), "{point:?}: {err}");
            assert!(err.contains("is kept at"), "{point:?}: {err}");
            assert!(!dest.exists(), "{point:?}");
            let kept = secret_files(&root);
            assert_eq!(kept.len(), 1, "{point:?}");
            assert!(fs::read_to_string(&kept[0]).unwrap().contains("minted"));
        }
    }

    #[test]
    fn a_failed_destination_sync_keeps_the_pending_copy_after_the_rename() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("out/deep/hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        fail_next(Some(Point::DestinationDirs));

        let err = attempt.save("minted").unwrap_err().to_string();
        assert!(err.contains("may not be durable"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "minted");
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn a_destination_that_walks_back_out_of_directories_it_created_is_saved() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("scratch/deeper/../../hook.secret");
        let saved = reserve(&root, Some(&dest)).unwrap().save("minted").unwrap();
        assert!(saved.persisted);
        assert_eq!(
            fs::read_to_string(tmp.path().join("hook.secret")).unwrap(),
            "minted"
        );
        assert!(tmp.path().join("scratch/deeper").is_dir());
    }

    #[test]
    fn a_failed_sync_of_the_parent_of_a_directory_made_earlier_keeps_the_pending_copy() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let earlier = tmp.path().join("made-earlier");
        drop(open_dir_pinned(&earlier).unwrap());
        let dest = earlier.join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        fail_dir(tmp.path().file_name());

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("may not be durable"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "minted");
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn ancestors_that_this_process_did_not_create_are_not_synced() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let existing = tmp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
        let dest = existing.join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        fail_dir(tmp.path().file_name());

        let saved = attempt.save("minted").unwrap();

        assert!(saved.persisted);
    }

    #[test]
    fn a_failed_sync_of_the_pending_directory_parents_is_reported_as_not_synced() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        fail_dir(root.file_name());

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("written but not synced"), "{err}");
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn a_walk_that_backs_out_still_syncs_the_parents_of_the_entries_it_made() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("scratch/deeper/../../hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        fail_dir(Some(OsStr::new("scratch")));

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("may not be durable"), "{err}");
        assert_eq!(
            fs::read_to_string(tmp.path().join("hook.secret")).unwrap(),
            "minted"
        );
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn an_unreadable_ancestor_that_was_not_created_does_not_stop_a_save() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let walk = tmp.path().join("walk-through");
        fs::create_dir_all(walk.join("sub")).unwrap();
        fs::set_permissions(walk.join("sub"), fs::Permissions::from_mode(0o700)).unwrap();
        let _unlock = Unlock(walk.clone());
        fs::set_permissions(&walk, fs::Permissions::from_mode(0o100)).unwrap();

        let saved = reserve(&root, Some(&walk.join("sub/hook.secret")))
            .unwrap()
            .save("minted")
            .unwrap();

        assert!(saved.persisted);
    }

    #[test]
    fn a_destination_directory_that_cannot_be_opened_for_sync_stops_before_a_reservation() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let shared = tmp.path().join("write-and-search-only");
        fs::create_dir(&shared).unwrap();
        let _unlock = Unlock(shared.clone());
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o300)).unwrap();

        let err = reserve(&root, Some(&shared.join("child/hook.secret")))
            .err()
            .expect("refused")
            .to_string();

        assert!(err.contains("write-and-search-only"), "{err}");
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_symlinked_pending_directory_is_refused_and_nothing_behind_it_is_removed() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
        let notes = elsewhere.join("secret-notes");
        fs::write(&notes, "").unwrap();
        fs::set_permissions(&notes, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(PENDING_DIR)).unwrap();

        let err = match reserve(&root, None) {
            Ok(_) => panic!("accepted"),
            Err(e) => e.to_string(),
        };

        assert!(err.contains("not a directory"), "{err}");
        assert!(notes.exists());
    }

    #[test]
    fn a_pending_directory_open_to_others_is_refused() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(reserve(&root, None).unwrap());
        fs::set_permissions(root.join(PENDING_DIR), fs::Permissions::from_mode(0o750)).unwrap();

        let err = match reserve(&root, None) {
            Ok(_) => panic!("accepted"),
            Err(e) => e.to_string(),
        };

        assert!(
            err.contains("owner-only") || err.contains("writable"),
            "{err}"
        );
    }

    #[test]
    fn only_files_in_the_reservation_format_are_ever_removed_by_the_scan() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(reserve(&root, None).unwrap());
        let pending = root.join(PENDING_DIR);
        let unrelated = pending.join("secret-notes");
        fs::write(&unrelated, "").unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o600)).unwrap();
        let ours = pending.join(format!("secret-{}.json", "ab".repeat(16)));
        fs::write(&ours, "").unwrap();
        fs::set_permissions(&ours, fs::Permissions::from_mode(0o600)).unwrap();

        let attempt = reserve(&root, None).unwrap();

        assert!(unrelated.exists());
        assert!(!ours.exists());
        assert!(attempt.notes().iter().any(|n| n.contains("secret-notes")));
    }

    #[test]
    fn a_failed_sync_of_the_ignore_file_stops_the_write_before_the_secret_lands() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        fail_next(Some(Point::IgnoreFile));

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("was lost"), "{err}");
        assert!(err.contains("ignore file"), "{err}");
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn no_secret_bytes_reach_the_temp_file_while_the_lock_is_held_elsewhere() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("hook.secret");
        let attempt = reserve(&root, Some(&dest)).unwrap();
        let holder = openat(rustix::fs::CWD, tmp.path(), dir_flags(), Mode::empty()).unwrap();
        flock(&holder, FlockOperation::NonBlockingLockExclusive).unwrap();

        let worker = std::thread::spawn(move || attempt.save("minted-secret-bytes"));
        let mut leaked = false;
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(10));
            for entry in fs::read_dir(tmp.path()).unwrap().filter_map(Result::ok) {
                let name = entry.file_name();
                if name.as_bytes().starts_with(b".tmp.") {
                    leaked |= !fs::read(entry.path()).unwrap_or_default().is_empty();
                }
            }
        }
        drop(holder);
        let saved = worker.join().unwrap().unwrap();

        assert!(
            !leaked,
            "secret bytes were written before the lock was taken"
        );
        assert!(saved.persisted);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "minted-secret-bytes");
    }

    #[test]
    fn a_pending_file_removed_during_the_request_is_replaced_and_the_new_path_is_reported() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        let old = root.join(PENDING_DIR).join(&attempt.pending.name);
        fs::remove_file(&old).unwrap();
        fs::write(&old, "someone else's file").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o600)).unwrap();

        let saved = attempt.save("minted").unwrap();

        let at = PathBuf::from(saved.pending.unwrap());
        assert_ne!(
            fs::canonicalize(&at).unwrap(),
            fs::canonicalize(&old).unwrap()
        );
        assert!(fs::read_to_string(&at).unwrap().contains("minted"));
        assert_eq!(fs::read_to_string(&old).unwrap(), "someone else's file");
    }

    #[test]
    fn a_pending_file_that_vanishes_is_rewritten_before_the_path_is_reported() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        fs::remove_file(root.join(PENDING_DIR).join(&attempt.pending.name)).unwrap();

        let saved = attempt.save("minted").unwrap();

        let at = PathBuf::from(saved.pending.unwrap());
        assert!(fs::read_to_string(&at).unwrap().contains("minted"));
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn a_pending_directory_that_is_no_longer_trusted_reports_the_secret_lost() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        fs::set_permissions(root.join(PENDING_DIR), fs::Permissions::from_mode(0o770)).unwrap();

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("was lost"), "{err}");
        assert!(err.contains("taskfast webhook delete"), "{err}");
    }

    #[test]
    fn the_scan_rereads_the_size_after_it_holds_the_lock() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dir = open_pending(&root).unwrap();
        let writer = std::rc::Rc::new(std::cell::RefCell::new(Some(
            create_pending(&dir, SECRET_PREFIX).unwrap(),
        )));
        let name = writer.borrow().as_ref().unwrap().name.clone();
        let handle = writer.clone();
        SCAN_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                if let Some(mut w) = handle.borrow_mut().take() {
                    w.file
                        .write_all(br#"{"kind":"secret","secret":"s"}"#)
                        .unwrap();
                    w.holds = true;
                }
            }));
        });

        let note = inspect(&dir, &name);

        SCAN_HOOK.with(|h| *h.borrow_mut() = None);
        let note = note.expect("a full file is reported");
        assert!(note.contains("is kept at"), "{note}");
        assert!(root.join(PENDING_DIR).join(&name).exists());
        assert!(fs::read_to_string(root.join(PENDING_DIR).join(&name))
            .unwrap()
            .contains("\"secret\":\"s\""));
    }

    #[test]
    fn two_secret_writers_on_one_file_overlap_and_only_one_publishes() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;
        use std::sync::Mutex;

        let tmp = private();
        let (a, b) = (root_in(tmp.path(), "a"), root_in(tmp.path(), "b"));
        let dest = tmp.path().join("shared.secret");
        fs::write(&dest, "old").unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();
        let first = reserve(&a, Some(&dest)).unwrap();
        let second = reserve(&b, Some(&dest)).unwrap();
        let shown = first.destination.as_ref().unwrap().staged.shown.clone();

        let (checked_tx, checked_rx) = channel();
        let (go_tx, go_rx) = channel();
        let (checked_tx, go_rx) = (Mutex::new(checked_tx), Mutex::new(go_rx));
        let paused = AtomicBool::new(false);
        on_checked(
            shown,
            Box::new(move || {
                if !paused.swap(true, Ordering::SeqCst) {
                    checked_tx.lock().unwrap().send(()).unwrap();
                    go_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(20))
                        .unwrap();
                }
            }),
        );

        let one = std::thread::spawn(move || first.save("secret-a").map(|s| s.persisted));
        checked_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let two = std::thread::spawn(move || second.save("secret-b").map(|s| s.persisted));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !two.is_finished(),
            "the second writer must wait for the lock"
        );
        go_tx.send(()).unwrap();

        assert!(one.join().unwrap().unwrap());
        let err = two.join().unwrap().unwrap_err().to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "secret-a");
        let kept = secret_files(&b);
        assert_eq!(kept.len(), 1);
        assert!(fs::read_to_string(&kept[0]).unwrap().contains("secret-b"));
    }

    struct Unlock(PathBuf);

    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    #[test]
    fn a_pending_ignore_file_removed_during_the_request_is_restored_before_the_secret_is_written() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        let ignore = root.join(PENDING_DIR).join(".gitignore");
        fs::remove_file(&ignore).unwrap();

        attempt.save("minted").unwrap();

        assert_eq!(fs::read(&ignore).unwrap(), b"*\n");
        assert_eq!(secret_files(&root).len(), 1);
    }

    #[test]
    fn a_pending_ignore_file_that_no_longer_holds_a_star_stops_the_write() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        let ignore = root.join(PENDING_DIR).join(".gitignore");
        fs::write(&ignore, "*.json\n").unwrap();

        let err = attempt.save("minted").unwrap_err().to_string();

        assert!(err.contains("was lost"), "{err}");
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_pending_file_made_readable_during_the_request_is_replaced_by_a_private_one() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        let old = root.join(PENDING_DIR).join(&attempt.pending.name);
        fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();

        let saved = attempt.save("minted").unwrap();

        let at = PathBuf::from(saved.pending.unwrap());
        assert_ne!(at.file_name(), old.file_name());
        assert_eq!(
            fs::metadata(&at).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_to_string(&at).unwrap().contains("minted"));
        assert!(!old.exists());
    }

    #[test]
    fn a_pending_file_with_a_second_name_is_replaced_by_a_private_one() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let attempt = reserve(&root, None).unwrap();
        let old = root.join(PENDING_DIR).join(&attempt.pending.name);
        let alias = tmp.path().join("alias");
        fs::hard_link(&old, &alias).unwrap();

        let saved = attempt.save("minted").unwrap();

        assert!(fs::read_to_string(saved.pending.unwrap())
            .unwrap()
            .contains("minted"));
        assert_eq!(fs::read_to_string(&alias).unwrap(), "");
    }

    #[test]
    fn a_reservation_is_invisible_to_a_scan_until_it_is_locked_and_named() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dir = open_pending(&root).unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (probe_dir, probe_seen) = (dir.clone(), seen.clone());
        RESERVE_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let notes = scan(&probe_dir, OsStr::new("secret-another.json"));
                let hidden = fs::read_dir(probe_dir.1.clone())
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|e| e.file_name().as_bytes().starts_with(b".reserving-"));
                *probe_seen.borrow_mut() = Some((notes, hidden));
            }));
        });

        let pending = create_pending(&dir, SECRET_PREFIX).unwrap();

        RESERVE_HOOK.with(|h| *h.borrow_mut() = None);
        let (notes, hidden) = seen.borrow_mut().take().unwrap();
        assert_eq!(notes, Vec::<String>::new());
        assert!(hidden);
        assert!(root.join(PENDING_DIR).join(&pending.name).exists());
        assert!(pending
            .name
            .as_bytes()
            .starts_with(SECRET_PREFIX.as_bytes()));
    }

    #[test]
    fn a_success_removes_only_its_own_pending_file_and_reports_nothing() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("hook.secret");
        let saved = reserve(&root, Some(&dest)).unwrap().save("minted").unwrap();
        assert!(saved.persisted && saved.pending.is_none() && saved.warnings.is_empty());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "minted");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn no_destination_keeps_the_pending_file_and_reports_its_path() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let saved = reserve(&root, None).unwrap().save("minted").unwrap();
        assert!(!saved.persisted);
        let at = saved.pending.unwrap();
        assert!(at.contains(PENDING_DIR), "{at}");
        let kept = secret_files(&root);
        assert_eq!(kept.len(), 1);
        assert!(at.ends_with(kept[0].file_name().unwrap().to_str().unwrap()));
    }

    #[test]
    fn dropping_an_attempt_removes_its_empty_reservation() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let dest = tmp.path().join("hook.secret");
        drop(reserve(&root, Some(&dest)).unwrap());
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
        assert!(!dest.exists());
        let leftovers: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[test]
    fn the_next_run_handles_each_pending_file_by_what_it_holds() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let pending = root.join(PENDING_DIR);
        drop(reserve(&root, None).unwrap());
        let write = |name: &str, body: &str| {
            let path = pending.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            path
        };
        let empty = write("secret-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json", "");
        let full = write(
            "secret-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.json",
            r#"{"kind":"secret","secret":"s"}"#,
        );
        let bad = write("secret-cccccccccccccccccccccccccccccccc.json", "not json");
        let live = write("secret-dddddddddddddddddddddddddddddddd.json", "");
        let held = File::open(&live).unwrap();
        flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();

        let attempt = reserve(&root, None).unwrap();
        let notes = attempt.notes().join("\n");

        assert!(!empty.exists());
        assert!(notes.contains("webhook whose secret was lost"), "{notes}");
        assert!(notes.contains("taskfast webhook delete"), "{notes}");
        assert!(
            full.exists() && notes.contains(&full.display().to_string()),
            "{notes}"
        );
        assert!(
            bad.exists() && notes.contains("could not read the pending file"),
            "{notes}"
        );
        assert!(live.exists() && !notes.contains(&"d".repeat(32)), "{notes}");
        assert_eq!(notes.matches("secret-").count(), 2, "{notes}");
    }

    #[test]
    fn destinations_inside_the_pending_directory_or_on_reserved_names_are_refused() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let pending = root.join(PENDING_DIR);
        for dest in [
            pending.join(".gitignore"),
            pending.join("secret-x.json"),
            pending.join("sub/deep.secret"),
            root.join(PENDING_DIR),
            root.join(LOCK_FILE),
        ] {
            let err = match reserve(&root, Some(&dest)) {
                Ok(_) => panic!("{} was accepted", dest.display()),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("inside the pending directory") || err.contains("reserved"),
                "{}: {err}",
                dest.display()
            );
        }
        assert_eq!(fs::read(pending.join(".gitignore")).unwrap(), b"*\n");
        assert_eq!(secret_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_destination_below_another_roots_pending_directory_is_refused() {
        let tmp = private();
        let (a, b) = (root_in(tmp.path(), "a"), root_in(tmp.path(), "b"));
        drop(reserve(&b, None).unwrap());
        let theirs = b.join(PENDING_DIR).join(".gitignore");

        let err = match reserve(&a, Some(&theirs)) {
            Ok(_) => panic!("accepted"),
            Err(e) => e.to_string(),
        };

        assert!(err.contains("inside the pending directory"), "{err}");
        assert_eq!(fs::read(&theirs).unwrap(), b"*\n");
    }

    #[test]
    fn a_pending_ignore_file_that_is_not_exactly_a_star_is_refused() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(reserve(&root, None).unwrap());
        let ignore = root.join(PENDING_DIR).join(".gitignore");
        fs::write(&ignore, "").unwrap();
        fs::set_permissions(&ignore, fs::Permissions::from_mode(0o600)).unwrap();
        let err = reserve(&root, None).err().unwrap().to_string();
        assert!(err.contains("must hold exactly"), "{err}");
    }

    #[test]
    fn two_config_writers_never_publish_from_a_stale_baseline() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;
        use std::sync::Mutex;

        let tmp = private();
        let cfg = tmp.path().join("config.json");
        fs::write(&cfg, "{}").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let first = super::super::stage_config(&cfg).unwrap();
        let second = super::super::stage_config(&cfg).unwrap();
        let shown = first.shown.clone();

        let (checked_tx, checked_rx) = channel();
        let (go_tx, go_rx) = channel();
        let (checked_tx, go_rx) = (Mutex::new(checked_tx), Mutex::new(go_rx));
        let paused = AtomicBool::new(false);
        on_checked(
            shown,
            Box::new(move || {
                if !paused.swap(true, Ordering::SeqCst) {
                    checked_tx.lock().unwrap().send(()).unwrap();
                    go_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(20))
                        .unwrap();
                }
            }),
        );

        let a = std::thread::spawn(move || {
            publish_config(first, b"{\"from\":\"a\"}", Some(b"{}".to_vec()))
        });
        checked_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let probe = File::open(tmp.path().join(LOCK_FILE)).unwrap();
        assert_eq!(
            flock(&probe, FlockOperation::NonBlockingLockExclusive).unwrap_err(),
            Errno::WOULDBLOCK
        );
        let b = std::thread::spawn(move || {
            publish_config(second, b"{\"from\":\"b\"}", Some(b"{}".to_vec()))
        });
        go_tx.send(()).unwrap();

        a.join().unwrap().unwrap();
        let err = b.join().unwrap().unwrap_err().to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "{\"from\":\"a\"}");
    }

    #[test]
    fn a_directory_moved_during_the_temp_file_sync_is_refused_and_nothing_is_written() {
        let tmp = private();
        let (a, b) = (root_in(tmp.path(), "a"), root_in(tmp.path(), "b"));
        let state = root_in(&a, "state");
        let cfg = state.join("config.json");
        fs::write(&cfg, "{}").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let staged = super::super::stage_config(&cfg).unwrap();
        let (from, to) = (state.clone(), b.join("state"));
        SYNCED_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || fs::rename(&from, &to).unwrap()));
        });

        let err = publish_config(staged, b"{\"x\":1}", Some(b"{}".to_vec()));

        SYNCED_HOOK.with(|h| *h.borrow_mut() = None);
        let err = err.unwrap_err().to_string();
        assert!(err.contains("moved"), "{err}");
        assert_eq!(
            fs::read_to_string(b.join("state/config.json")).unwrap(),
            "{}"
        );
    }

    #[test]
    fn a_webhook_destination_named_like_the_config_lock_is_refused_under_any_root() {
        let tmp = private();
        let (mine, theirs) = (root_in(tmp.path(), "mine"), root_in(tmp.path(), "theirs"));
        for name in [LOCK_FILE, ".TASKFAST-CONFIG.LOCK"] {
            let dest = theirs.join(name);
            let err = match reserve(&mine, Some(&dest)) {
                Ok(_) => panic!("{name} was accepted"),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("reserved"), "{name}: {err}");
            assert!(!dest.exists(), "{name}");
        }
    }

    #[test]
    fn a_config_longer_than_a_webhook_secret_can_be_saved_and_a_longer_change_is_seen() {
        let tmp = private();
        let cfg = tmp.path().join("config.json");
        let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(200 * 1024));
        fs::write(&cfg, &big).unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let dir = Arc::new(open_dir_pinned(tmp.path()).unwrap());

        publish_config(
            stage_in(dir.clone(), OsStr::new("config.json")).unwrap(),
            b"{}",
            Some(big.clone().into_bytes()),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "{}");

        let stale = format!("{big}{big}");
        fs::write(&cfg, &stale).unwrap();
        let err = publish_config(
            stage_in(dir, OsStr::new("config.json")).unwrap(),
            b"{}",
            Some(big.into_bytes()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), stale);
    }

    #[test]
    fn a_config_that_appears_after_the_baseline_was_taken_is_not_replaced() {
        let tmp = private();
        let cfg = tmp.path().join("config.json");
        let dir = Arc::new(open_dir_pinned(tmp.path()).unwrap());
        let staged = stage_in(dir, OsStr::new("config.json")).unwrap();
        fs::write(&cfg, "someone else").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();

        let err = publish_config(staged, b"{}", None).unwrap_err().to_string();
        assert!(err.contains("changed while the command ran"), "{err}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "someone else");
    }

    #[test]
    fn config_staging_refuses_the_reserved_names_before_anything_is_created() {
        let tmp = private();
        for name in [LOCK_FILE, PENDING_DIR] {
            let err = match super::super::stage(&tmp.path().join(name)) {
                Ok(_) => panic!("{name} was accepted"),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("reserved"), "{err}");
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_config_lock_file_is_private_and_attempt_guards_are_per_config() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let cfg = root.join("config.json");
        let dir = Arc::new(open_dir_pinned(&root).unwrap());
        publish_config(
            stage_in(dir, OsStr::new("config.json")).unwrap(),
            b"{}",
            None,
        )
        .unwrap();
        let lock = root.join(LOCK_FILE);
        assert_eq!(
            fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "{}");

        let held = attempt_guard(&root, OsStr::new("a.json")).unwrap();
        let busy = attempt_guard(&root, OsStr::new("a.json")).err().unwrap();
        assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
        assert!(attempt_guard(&root, OsStr::new("b.json")).is_ok());
        drop(held);
        assert!(attempt_guard(&root, OsStr::new("a.json")).is_ok());
    }

    #[test]
    fn a_dropped_attempt_guard_frees_the_lock_while_a_copy_of_its_descriptor_is_open() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let held = attempt_guard(&root, OsStr::new("a.json")).unwrap();
        // A child holds such a copy between fork and exec.
        let _copy = held.fd.try_clone().unwrap();
        let again = || {
            attempt_guard(&root, OsStr::new("a.json"))
                .map(drop)
                .map_err(|e| e.kind())
        };
        assert_eq!(again(), Err(io::ErrorKind::WouldBlock));
        drop(held);
        assert_eq!(again(), Ok(()));
    }

    #[test]
    fn an_unusable_pending_directory_refuses_before_any_reservation() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        fs::write(root.join(PENDING_DIR), "in the way").unwrap();
        assert!(reserve(&root, None).is_err());
    }

    fn key_files(root: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(root.join(PENDING_DIR))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.as_bytes().starts_with(b"key-"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }

    fn fields(key: &str) -> crate::state_store::KeyFields {
        crate::state_store::KeyFields {
            api_key: key.into(),
            agent_id: "agent-1".into(),
            claim_url: Some("https://example.test/claim".into()),
            claim_expires_at: None,
            endpoint: "bound".into(),
            mint: "pat".into(),
        }
    }

    fn config_stage(root: &Path, leaf: &OsStr) -> Staged {
        stage_in(Arc::new(open_dir_pinned(root).unwrap()), leaf).unwrap()
    }

    fn key_attempt(root: &Path, leaf: &str) -> KeyAttempt {
        reserve_key(root, config_stage(root, OsStr::new(leaf)), None).unwrap()
    }

    fn seed_record(root: &Path, id: &str, body: &str) -> PathBuf {
        let path = root.join(PENDING_DIR).join(format!("key-{id}.json"));
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn record_for(leaf: &[u8], extra: &str) -> String {
        format!(
            r#"{{"kind":"key","api_key":"k","agent_id":"a","claim_url":null,"claim_expires_at":null,"config":"x","config_hex":"{}","endpoint":"e","mint":"pat","created":1{extra}}}"#,
            hex::encode(leaf)
        )
    }

    #[test]
    fn key_store_faults_report_lost_or_kept() {
        let _reset = Reset;
        for point in [Point::PendingFile, Point::PendingDirs] {
            let tmp = private();
            let root = root_in(tmp.path(), "root");
            let mut attempt = key_attempt(&root, "config.json");
            fail_next(Some(point));
            let err = attempt.store(fields("minted-key")).unwrap_err().to_string();
            assert!(err.contains("written but not synced"), "{point:?}: {err}");
            assert!(err.contains("is kept at"), "{point:?}: {err}");
            assert!(!err.contains("minted-key"), "{err}");
            let kept = key_files(&root);
            assert_eq!(kept.len(), 1, "{point:?}");
            assert!(fs::read_to_string(&kept[0]).unwrap().contains("minted-key"));
        }
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        fail_next(Some(Point::IgnoreFile));
        let err = attempt.store(fields("minted-key")).unwrap_err().to_string();
        drop(attempt);
        assert!(err.contains("was lost"), "{err}");
        assert_eq!(key_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_failed_config_dir_sync_keeps_the_key_record() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        attempt.store(fields("minted-key")).unwrap();
        fail_next(Some(Point::DestinationDirs));

        let err = attempt.activate(b"{}").unwrap_err().to_string();

        assert!(err.contains("final copy may not be durable"), "{err}");
        assert_eq!(fs::read_to_string(root.join("config.json")).unwrap(), "{}");
        assert_eq!(key_files(&root).len(), 1);
    }

    fn linked_attempt(tmp: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, KeyAttempt) {
        let a = root_in(tmp, "a");
        let b = root_in(tmp, "b");
        let cur = tmp.join("cur");
        std::os::unix::fs::symlink(&a, &cur).unwrap();
        let staged = super::super::stage_config(&cur.join("config.json")).unwrap();
        let shown = staged.shown.clone();
        let mut attempt = reserve_key(&cur, staged, None).unwrap();
        attempt.store(fields("minted-key")).unwrap();
        (a, b, cur, shown, attempt)
    }

    fn switch_link(cur: &Path, to: &Path) -> impl Fn() + Send + Sync + 'static {
        let (cur, to) = (cur.to_path_buf(), to.to_path_buf());
        move || {
            fs::remove_file(&cur).unwrap();
            std::os::unix::fs::symlink(&to, &cur).unwrap();
        }
    }

    #[test]
    fn a_config_link_switched_just_before_the_rename_keeps_the_key_record() {
        let tmp = private();
        let (a, b, cur, shown, attempt) = linked_attempt(tmp.path());
        let switch = switch_link(&cur, &b);
        on_checked(shown, Box::new(switch));

        let err = attempt.activate(b"{}").unwrap_err().to_string();

        assert!(err.contains("moved"), "{err}");
        assert!(err.contains("is kept at"), "{err}");
        assert_eq!(key_files(&a).len(), 1);
        assert!(!a.join("config.json").exists());
        assert!(!b.join("config.json").exists());
    }

    #[test]
    fn a_config_link_switched_after_the_publish_keeps_the_key_record() {
        let _reset = Reset;
        let tmp = private();
        let (a, b, cur, _, attempt) = linked_attempt(tmp.path());
        let switch = switch_link(&cur, &b);
        PUBLISHED_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(switch)));

        let err = attempt.activate(b"{}").unwrap_err().to_string();

        assert!(err.contains("published in"), "{err}");
        assert!(err.contains("not verified at the requested path"), "{err}");
        assert!(err.contains("is kept at"), "{err}");
        assert_eq!(key_files(&a).len(), 1);
        assert_eq!(fs::read_to_string(a.join("config.json")).unwrap(), "{}");
        assert!(!b.join("config.json").exists());
    }

    #[test]
    fn a_working_dir_renamed_while_a_relative_config_is_staged_is_refused_at_publish() {
        static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct Back(PathBuf);
        impl Drop for Back {
            fn drop(&mut self) {
                std::env::set_current_dir(&self.0).unwrap();
            }
        }
        let _reset = Reset;
        let _only = CWD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = private();
        let work = root_in(tmp.path(), "work");
        let moved = tmp.path().join("work.old");
        root_in(&work, "settings");
        let (from, to) = (work.clone(), moved.clone());
        STAGED_HOOK
            .with(|h| *h.borrow_mut() = Some(Box::new(move || fs::rename(&from, &to).unwrap())));
        let _back = Back(std::env::current_dir().unwrap());
        std::env::set_current_dir(&work).unwrap();
        let staged = super::super::stage_config(Path::new("settings/config.json")).unwrap();
        let root = moved.join("settings");
        let mut attempt = reserve_key(&root, staged, None).unwrap();
        attempt.store(fields("minted-key")).unwrap();

        let err = attempt.activate(b"{}").unwrap_err().to_string();

        assert!(err.contains("moved"), "{err}");
        assert!(err.contains("is kept at"), "{err}");
        assert_eq!(key_files(&root).len(), 1);
        assert!(!root.join("config.json").exists());
    }

    #[test]
    fn a_validated_key_is_published_and_its_record_removed() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        attempt.store(fields("minted-key")).unwrap();

        let (persisted, warnings) = attempt.activate(b"{\"k\":1}").unwrap();

        assert!(persisted);
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(root.join("config.json")).unwrap(),
            "{\"k\":1}"
        );
        assert_eq!(key_files(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn an_empty_key_reservation_is_removed_and_reported() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let empty = seed_record(&root, &"ab".repeat(16), "");

        let attempt = key_attempt(&root, "config.json");

        assert!(!empty.exists());
        assert!(attempt
            .notes()
            .iter()
            .any(|n| n.contains("may have created an agent whose key was lost")));
    }

    #[test]
    fn a_record_is_matched_by_config_name_bytes() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        assert_eq!(
            leaf_of(&root.join("./a.json")).unwrap(),
            leaf_of(&root.join("a.json")).unwrap()
        );
        let odd = OsStr::from_bytes(b"\xffodd.json");
        for (name, id) in [("a.json", "01"), ("a.json ", "02")] {
            let leaf = OsStr::new(name);
            seed_record(&root, &id.repeat(16), &record_for(leaf.as_bytes(), ""));
        }
        seed_record(&root, &"03".repeat(16), &record_for(odd.as_bytes(), ""));

        let found = find_key_records(&root, OsStr::new("a.json")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key.api_key, "k");
        assert!(found[0].path.contains("key-"));
        drop(found);
        assert_eq!(find_key_records(&root, odd).unwrap().len(), 1);
        assert!(find_key_records(&root, OsStr::new("b.json"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_record_locked_by_another_scan_stops_the_run_with_no_mint() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let path = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let scanner = openat(
            rustix::fs::CWD,
            &path,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        flock(&scanner, FlockOperation::NonBlockingLockExclusive).unwrap();
        set_lock_wait_ms(40);

        let err = find_key_records(&root, OsStr::new("a.json"))
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains("holds the lock"), "{err}");
        assert!(path.exists());
    }

    #[test]
    fn a_malformed_key_record_is_kept_and_printed() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let garbage = seed_record(&root, &"01".repeat(16), "not json");
        let ours = seed_record(
            &root,
            &"02".repeat(16),
            &format!(
                r#"{{"kind":"key","config_hex":"{}"}}"#,
                hex::encode(b"a.json")
            ),
        );

        let unreadable = find_key_records(&root, OsStr::new("b.json"))
            .err()
            .unwrap()
            .to_string();
        assert!(
            unreadable.contains(garbage.to_str().unwrap()),
            "{unreadable}"
        );
        let attempt = key_attempt(&root, "b.json");
        assert!(attempt
            .notes()
            .iter()
            .any(|n| n.contains(garbage.to_str().unwrap())));
        assert!(garbage.exists());
        fs::remove_file(&garbage).unwrap();
        let err = find_key_records(&root, OsStr::new("a.json"))
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains(ours.to_str().unwrap()), "{err}");
        assert!(err.contains("malformed"), "{err}");
        assert!(ours.exists());
    }

    #[test]
    fn a_reservation_refuses_when_the_state_root_was_replaced_after_staging() {
        let tmp = private();
        let root = root_in(tmp.path(), "work");
        let staged = config_stage(&root, OsStr::new("config.json"));
        fs::rename(&root, tmp.path().join("archive")).unwrap();
        let root = root_in(tmp.path(), "work");

        let err = reserve_key(&root, staged, None).err().unwrap().to_string();

        assert!(err.contains("moved or replaced"), "{err}");
        assert_eq!(key_files(&root), Vec::<PathBuf>::new());
        assert_eq!(
            key_files(&tmp.path().join("archive")),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn a_failed_directory_scan_is_an_error_not_no_match() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        fail_list(true);

        let err = find_key_records(&root, OsStr::new("a.json")).err();

        fail_list(false);
        assert!(err.is_some_and(|e| e.to_string().contains("Input/output")));
    }

    fn assert_merged_lock_names_are_refused(a: &str, b: &str) {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        seed_record(&root, &"01".repeat(16), &record_for(a.as_bytes(), ""));
        seed_record(&root, &"02".repeat(16), &record_for(b.as_bytes(), ""));
        drop(attempt_guard(&root, OsStr::new(a)).unwrap());
        drop(attempt_guard(&root, OsStr::new(b)).unwrap());
        let locks = root.join(PENDING_DIR).join(ATTEMPTS_DIR);
        let ino = |n: &str| fs::metadata(locks.join(n)).unwrap().ino();

        if ino(a) != ino(b) {
            assert_eq!(find_key_records(&root, OsStr::new(b)).unwrap().len(), 1);
            assert_eq!(find_key_records(&root, OsStr::new(a)).unwrap().len(), 1);
            fs::remove_file(locks.join(b)).unwrap();
            fs::hard_link(locks.join(a), locks.join(b)).unwrap();
        }

        assert_eq!(ino(a), ino(b));
        let err = find_key_records(&root, OsStr::new(b))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("another spelling"), "{err}");
    }

    #[test]
    fn a_case_only_name_is_refused_when_the_attempt_locks_are_one_file() {
        assert_merged_lock_names_are_refused("a.json", "A.json");
    }

    #[test]
    fn a_unicode_equivalent_name_is_refused_when_the_attempt_locks_are_one_file() {
        assert_merged_lock_names_are_refused("\u{e9}.json", "e\u{301}.json");
    }

    #[test]
    fn a_key_record_that_cannot_be_read_is_an_error_naming_its_path() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let unreadable = root
            .join(PENDING_DIR)
            .join(format!("key-{}.json", "01".repeat(16)));
        fs::create_dir(&unreadable).unwrap();

        let err = find_key_records(&root, OsStr::new("a.json"))
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains(unreadable.to_str().unwrap()), "{err}");
    }

    fn swap_between_read_and_lock(in_place: bool) -> io::Result<Vec<key::FoundKey>> {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let record = |key: &str| {
            record_for(b"a.json", "").replace(r#""api_key":"k""#, &format!(r#""api_key":"{key}""#))
        };
        let seeded = seed_record(&root, &"01".repeat(16), &record("old"));
        let target = seeded.clone();
        FOUND_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                if in_place {
                    fs::write(&target, record("new")).unwrap();
                } else {
                    fs::remove_file(&target).unwrap();
                    fs::write(&target, record("new")).unwrap();
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                }
            }));
        });
        let found = find_key_records(&root, OsStr::new("a.json"));
        FOUND_HOOK.with(|h| *h.borrow_mut() = None);
        found
    }

    #[test]
    fn a_record_replaced_between_read_and_lock_is_never_returned_from_the_old_file() {
        let err = swap_between_read_and_lock(false).err().unwrap().to_string();

        assert!(err.contains("changed while it was being locked"), "{err}");
    }

    #[test]
    fn a_record_rewritten_between_read_and_lock_is_read_again_from_the_locked_file() {
        let found = swap_between_read_and_lock(true).unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key.api_key, "new");
    }

    #[test]
    fn a_key_record_over_the_webhook_size_limit_is_saved_and_recovered() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let mut attempt = key_attempt(&root, "config.json");
        let mut key = fields("minted-key");
        key.claim_url = Some(format!("https://example.test/{}", "x".repeat(70 * 1024)));
        attempt.store(key).unwrap();
        drop(attempt);

        let found = find_key_records(&root, OsStr::new("config.json")).unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key.api_key, "minted-key");
        assert_eq!(
            found[0].key.claim_url.as_ref().unwrap().len(),
            70 * 1024 + 21
        );
    }

    #[test]
    fn a_matching_record_of_the_wrong_kind_is_malformed() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let path = seed_record(
            &root,
            &"01".repeat(16),
            &record_for(b"a.json", "").replace(r#""kind":"key""#, r#""kind":"secret""#),
        );

        let err = find_key_records(&root, OsStr::new("a.json"))
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains("malformed"), "{err}");
        assert!(path.exists());
    }

    #[test]
    fn a_config_changed_after_reservation_is_refused_and_the_key_stays_recoverable() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let config = root.join("config.json");
        fs::write(&config, "{\"mine\":1}").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let mut attempt = reserve_key(
            &root,
            config_stage(&root, OsStr::new("config.json")),
            Some(b"{\"mine\":1}".to_vec()),
        )
        .unwrap();
        attempt.store(fields("minted-key")).unwrap();
        fs::write(&config, "{\"theirs\":2}").unwrap();

        let err = attempt.activate(b"{\"mine\":3}").unwrap_err().to_string();

        assert!(err.contains("is kept at"), "{err}");
        assert_eq!(fs::read_to_string(&config).unwrap(), "{\"theirs\":2}");
        let found = find_key_records(&root, OsStr::new("config.json")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key.api_key, "minted-key");
    }

    #[test]
    fn a_truncated_record_held_by_another_run_is_skipped() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let path = seed_record(&root, &"01".repeat(16), r#"{"kind":"key","api_k"#);
        let writer = openat(
            rustix::fs::CWD,
            &path,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        flock(&writer, FlockOperation::NonBlockingLockExclusive).unwrap();

        let found = find_key_records(&root, OsStr::new("a.json")).unwrap();

        assert_eq!(found.len(), 0);
    }

    #[test]
    fn retiring_after_the_pending_directory_moved_is_refused() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let record = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();
        let moved = tmp.path().join("moved");
        fs::rename(root.join(PENDING_DIR), &moved).unwrap();
        fs::create_dir(root.join(PENDING_DIR)).unwrap();

        let err = found.remove(0).retire().err().unwrap().to_string();

        assert!(err.contains("moved"), "{err}");
        assert!(moved.join(record.file_name().unwrap()).exists());
        assert_eq!(
            fs::read_dir(&moved)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().as_bytes().starts_with(b"retired-"))
                .count(),
            0
        );
    }
    #[test]
    fn a_retired_record_can_be_restored() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let record = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();

        let retired = found.remove(0).retire().unwrap();
        assert!(!record.exists());
        assert!(Path::new(retired.path()).exists());
        retired.restore().unwrap();

        assert!(record.exists());
    }

    #[test]
    fn a_retire_whose_directory_sync_fails_puts_the_record_back() {
        let _reset = Reset;
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let record = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();
        fail_next(Some(Point::PendingDirs));

        let err = found.remove(0).retire().err().unwrap().to_string();

        fail_next(None);
        assert!(err.contains("could not be synced"), "{err}");
        assert!(record.exists());
        assert_eq!(
            fs::read_dir(root.join(PENDING_DIR))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().as_bytes().starts_with(b"retired-"))
                .count(),
            0
        );
    }

    #[test]
    fn retiring_never_replaces_an_existing_retired_copy() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let id = "01".repeat(16);
        let record = seed_record(&root, &id, &record_for(b"a.json", ""));
        let before = fs::read(&record).unwrap();
        let old = root
            .join(PENDING_DIR)
            .join(format!("retired-key-{id}.json"));
        fs::write(&old, "earlier copy").unwrap();
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();

        let err = found.remove(0).retire().err().unwrap().to_string();

        assert!(err.contains(record.to_str().unwrap()), "{err}");
        assert!(err.contains(old.to_str().unwrap()), "{err}");
        assert_eq!(fs::read(&record).unwrap(), before);
        assert_eq!(fs::read_to_string(&old).unwrap(), "earlier copy");
    }

    #[test]
    fn restoring_never_replaces_a_record_that_reappeared() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        drop(key_attempt(&root, "config.json"));
        let record = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();
        let retired = found.remove(0).retire().unwrap();
        fs::write(&record, "restored from backup").unwrap();

        let err = retired.restore().err().unwrap().to_string();

        assert!(err.contains(record.to_str().unwrap()), "{err}");
        assert_eq!(fs::read_to_string(&record).unwrap(), "restored from backup");
        assert_eq!(
            fs::read_dir(root.join(PENDING_DIR))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().as_bytes().starts_with(b"retired-"))
                .count(),
            1
        );
    }

    #[test]
    fn resuming_a_record_reserves_no_new_file() {
        let tmp = private();
        let root = root_in(tmp.path(), "root");
        let reserved = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = reserved.clone();
        RESERVE_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || counter.set(counter.get() + 1)));
        });
        drop(key_attempt(&root, "config.json"));
        let after_reserve = reserved.get();
        seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();

        let attempt = resume_key(
            &root,
            config_stage(&root, OsStr::new("a.json")),
            None,
            found.remove(0),
        )
        .unwrap();

        RESERVE_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(after_reserve, 1);
        assert_eq!(reserved.get(), after_reserve);
        assert!(attempt.location().is_some());
    }

    #[test]
    fn a_resume_whose_setup_fails_names_the_existing_record() {
        let tmp = private();
        let root = root_in(tmp.path(), "work");
        drop(key_attempt(&root, "config.json"));
        let record = seed_record(&root, &"01".repeat(16), &record_for(b"a.json", ""));
        let mut found = find_key_records(&root, OsStr::new("a.json")).unwrap();
        let staged = config_stage(&root, OsStr::new("a.json"));
        fs::rename(&root, tmp.path().join("archive")).unwrap();
        let root = root_in(tmp.path(), "work");

        let err = resume_key(&root, staged, None, found.remove(0))
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains("is kept at"), "{err}");
        assert!(
            err.contains(record.file_name().unwrap().to_str().unwrap()),
            "{err}"
        );
    }
}
