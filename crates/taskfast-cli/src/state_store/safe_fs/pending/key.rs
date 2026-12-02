// SPDX-License-Identifier: MIT
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use rustix::fs::{flock, fstat, fsync, openat, statat, AtFlags, FlockOperation, Mode, OFlags};
use rustix::io::Errno;

use super::PENDING_DIR;
use super::{
    create_pending, is_reservation_name, listed, located, named, open_dir, open_pending,
    open_pending_existing, os_err, publish, refusal, remove_own, rename_new, same_entry, scan,
    store, sync_dirs, sync_plan, trusted_leaf, unverified, wait_for_lock, Destination, Pending,
    Point, Staged, Stored, SyncDirs, VerifiedDir, ATTEMPTS_DIR, CONFIG_LOCK, KEY_PREFIX,
};
use crate::state_store::KeyFields;

const UNCERTAIN: &str = "uncertain";

#[derive(serde::Serialize, serde::Deserialize)]
struct Body {
    kind: String,
    config: String,
    config_hex: String,
    created: u64,
    #[serde(flatten)]
    key: KeyFields,
}

pub(in crate::state_store) struct KeyAttempt {
    pending: Pending,
    pending_sync: SyncDirs,
    destination: Destination,
    config: OsString,
    notes: Vec<String>,
}

pub(crate) struct FoundKey {
    pub(crate) key: KeyFields,
    pub(crate) path: String,
    pub(crate) uncertain: bool,
    pending: Pending,
}

fn sync_dir(dir: &VerifiedDir) -> io::Result<()> {
    #[cfg(test)]
    super::injected(Point::PendingDirs)?;
    fsync(&dir.0).map_err(|e| os_err(&dir.1, e))
}

fn move_new(dir: &VerifiedDir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    rename_new(&dir.0, from, to).map_err(|e| {
        if statat(&dir.0, to, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            io::Error::other(format!(
                "{} already exists, so {} was left in place; both files are kept",
                dir.1.join(to).display(),
                dir.1.join(from).display()
            ))
        } else {
            e
        }
    })
}

pub(crate) struct Retired {
    dir: Arc<VerifiedDir>,
    from: OsString,
    to: OsString,
    shown: String,
}

impl Retired {
    pub(crate) fn path(&self) -> &str {
        &self.shown
    }

    pub(crate) fn restore(self) -> io::Result<()> {
        move_new(&self.dir, &self.to, &self.from)?;
        sync_dir(&self.dir)
    }
}

impl FoundKey {
    pub(crate) fn retire(self) -> io::Result<Retired> {
        let dir = self.pending.dir.clone();
        let from = self.pending.name.clone();
        let held = fstat(&dir.0).map_err(|e| os_err(&dir.1, e))?;
        let current = open_dir(&dir.1, false)
            .ok()
            .flatten()
            .and_then(|d| fstat(&d.0).ok());
        if !current.is_some_and(|now| same_entry(&now, &held)) {
            return Err(io::Error::other(format!(
                "the pending directory {} was moved; the key record {} was not retired",
                dir.1.display(),
                self.path
            )));
        }
        let source = statat(&dir.0, &from, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| same_entry(&now, &self.pending.ident));
        if !source {
            return Err(io::Error::other(format!(
                "the key record {} changed; it was not retired",
                self.path
            )));
        }
        let to = OsString::from(format!("retired-{}", from.to_string_lossy()));
        move_new(&dir, &from, &to)?;
        let shown = named(&dir, &to, Some(&self.pending.ident));
        if let Err(synced) = sync_dir(&dir) {
            return Err(match move_new(&dir, &to, &from) {
                Ok(()) => io::Error::other(format!(
                    "the key record {} could not be synced after it was renamed ({synced}); it was put back",
                    self.path
                )),
                Err(back) => io::Error::other(format!(
                    "the key record was renamed to {shown} but the directory could not be synced ({synced}) and the record could not be put back ({back})"
                )),
            });
        }
        Ok(Retired {
            dir,
            from,
            to,
            shown,
        })
    }
}

struct Prepared {
    pending_dir: Arc<VerifiedDir>,
    sync: SyncDirs,
    pending_sync: SyncDirs,
}

fn prepare(root: &Path, staged: &Staged) -> io::Result<Prepared> {
    let pending_dir = open_pending(root)?;
    let sync = sync_plan(&staged.dir)?;
    let pending_sync = sync_plan(&pending_dir)?;
    let held = pending_dir
        .2
        .as_ref()
        .and_then(|c| c.held.last())
        .ok_or_else(|| refusal(&pending_dir.1, "state directory is not pinned"))?;
    let same = |a: &OwnedFd, b: &OwnedFd| match (fstat(a), fstat(b)) {
        (Ok(a), Ok(b)) => same_entry(&a, &b),
        _ => false,
    };
    if !same(&held.0, &staged.dir.0) {
        return Err(refusal(
            &pending_dir.1,
            "the state directory was moved or replaced since the config was staged",
        ));
    }
    Ok(Prepared {
        pending_dir,
        sync,
        pending_sync,
    })
}

fn assemble(
    prepared: Prepared,
    pending: Pending,
    staged: Staged,
    baseline: Option<Vec<u8>>,
) -> KeyAttempt {
    let notes = scan(&prepared.pending_dir, &pending.name);
    KeyAttempt {
        pending,
        pending_sync: prepared.pending_sync,
        config: staged.dest.clone(),
        destination: Destination {
            staged,
            baseline,
            sync: prepared.sync,
        },
        notes,
    }
}

pub(in crate::state_store) fn reserve_key(
    root: &Path,
    staged: Staged,
    baseline: Option<Vec<u8>>,
) -> io::Result<KeyAttempt> {
    let prepared = prepare(root, &staged)?;
    let pending = create_pending(&prepared.pending_dir, KEY_PREFIX)?;
    Ok(assemble(prepared, pending, staged, baseline))
}

pub(in crate::state_store) fn resume_key(
    root: &Path,
    staged: Staged,
    baseline: Option<Vec<u8>>,
    found: FoundKey,
) -> io::Result<KeyAttempt> {
    let held = found.pending;
    let prepared = prepare(root, &staged).map_err(|e| {
        kept(
            &held,
            &format!("it could not be prepared for publishing ({e})"),
        )
    })?;
    Ok(assemble(prepared, held, staged, baseline))
}

fn same_file(dir: &VerifiedDir, a: &OsStr, b: &OsStr) -> bool {
    let Ok(locks) = openat(
        &dir.0,
        ATTEMPTS_DIR,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    let open = |n: &OsStr| {
        let fd = openat(
            &locks,
            n,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        fstat(&fd).ok()
    };
    matches!((open(a), open(b)), (Some(a), Some(b)) if same_entry(&a, &b))
}

fn at_its_path(dir: &VerifiedDir) -> bool {
    let held = fstat(&dir.0).ok();
    let now = open_dir(&dir.1, false)
        .ok()
        .flatten()
        .and_then(|d| fstat(&d.0).ok());
    matches!((held, now), (Some(held), Some(now)) if same_entry(&held, &now))
}

fn kept(pending: &Pending, reason: &str) -> io::Error {
    let at = named(&pending.dir, &pending.name, Some(&pending.ident));
    io::Error::other(format!("the new agent's key is kept at {at}: {reason}"))
}

impl KeyAttempt {
    pub(in crate::state_store) fn location(&self) -> Option<String> {
        (self.pending.holds && !self.pending.lost).then(|| {
            named(
                &self.pending.dir,
                &self.pending.name,
                Some(&self.pending.ident),
            )
        })
    }

    pub(in crate::state_store) fn notes(&self) -> &[String] {
        &self.notes
    }

    fn record(&self, kind: &str, key: KeyFields) -> io::Result<Vec<u8>> {
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        serde_json::to_vec(&Body {
            kind: kind.into(),
            config: self.config.to_string_lossy().into_owned(),
            config_hex: hex::encode(self.config.as_bytes()),
            created,
            key,
        })
        .map_err(io::Error::other)
    }

    pub(in crate::state_store) fn mark_uncertain(
        mut self,
        endpoint: String,
        mint: String,
    ) -> io::Result<String> {
        let body = self.record(
            UNCERTAIN,
            KeyFields {
                api_key: String::new(),
                agent_id: String::new(),
                claim_url: None,
                claim_expires_at: None,
                endpoint,
                mint,
            },
        )?;
        match store(&mut self.pending, &self.pending_sync, &body) {
            Ok(()) => match located(
                &self.pending.dir,
                &self.pending.name,
                Some(&self.pending.ident),
            ) {
                Ok(Some(at)) => Ok(at),
                Ok(None) => Err(io::Error::other(format!(
                    "the uncertain record was saved at {}, which is not where the next run looks",
                    unverified(&self.pending.dir, &self.pending.name)
                ))),
                Err(e) => Err(io::Error::other(format!(
                    "the uncertain record is kept at {} but its location could not be checked ({e})",
                    unverified(&self.pending.dir, &self.pending.name)
                ))),
            },
            Err(Stored::Lost(reason)) => Err(io::Error::other(format!(
                "the uncertain record could not be saved: {reason}"
            ))),
            Err(Stored::Unverified(reason)) => Err(io::Error::other(format!(
                "the uncertain record is at {} but could not be verified ({reason})",
                named(
                    &self.pending.dir,
                    &self.pending.name,
                    Some(&self.pending.ident)
                )
            ))),
            Err(Stored::Unsynced(reason)) => Err(io::Error::other(format!(
                "the uncertain record is kept at {} but was not synced ({reason})",
                named(
                    &self.pending.dir,
                    &self.pending.name,
                    Some(&self.pending.ident)
                )
            ))),
        }
    }

    pub(in crate::state_store) fn store(&mut self, key: KeyFields) -> io::Result<()> {
        let body = self.record("key", key)?;
        match store(&mut self.pending, &self.pending_sync, &body) {
            Ok(()) => Ok(()),
            Err(Stored::Lost(reason)) => Err(io::Error::other(format!(
                "the new agent's key was lost and could not be saved: {reason}"
            ))),
            Err(Stored::Unverified(reason)) => Err(kept(
                &self.pending,
                &format!("it could not be verified ({reason})"),
            )),
            Err(Stored::Unsynced(reason)) => Err(kept(
                &self.pending,
                &format!("it was written but not synced ({reason})"),
            )),
        }
    }

    pub(in crate::state_store) fn activate(self, body: &[u8]) -> io::Result<(bool, Vec<String>)> {
        let Destination {
            staged,
            baseline,
            sync,
        } = self.destination;
        if !at_its_path(&staged.dir) {
            return Err(kept(
                &self.pending,
                &format!(
                    "the state directory {} moved while the command ran, so the config was not written",
                    staged.dir.1.display()
                ),
            ));
        }
        publish(staged, baseline, body, Some(CONFIG_LOCK))
            .map_err(|e| kept(&self.pending, &format!("it could not be published ({e})")))?;
        sync_dirs(&sync, Point::DestinationDirs).map_err(|e| {
            kept(
                &self.pending,
                &format!("it was published but the final copy may not be durable ({e})"),
            )
        })?;
        let mut warnings = Vec::new();
        if let Err(e) = remove_own(&self.pending.dir, &self.pending.name, &self.pending.ident) {
            warnings.push(format!(
                "the key is saved, but the pending copy at {} could not be removed ({e}); delete it by hand",
                named(&self.pending.dir, &self.pending.name, Some(&self.pending.ident))
            ));
        }
        Ok((true, warnings))
    }
}

fn read_whole(file: &File, path: &Path) -> io::Result<Vec<u8>> {
    let mut file = file;
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes))
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    Ok(bytes)
}

fn single_component(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

pub(in crate::state_store) fn find_key_records(
    root: &Path,
    config: &OsStr,
) -> io::Result<Vec<FoundKey>> {
    match std::fs::symlink_metadata(root.join(PENDING_DIR)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let dir = open_pending_existing(root)?;
    let mut found = Vec::new();
    for name in listed(&dir)? {
        if !is_reservation_name(&name) || !name.as_bytes().starts_with(KEY_PREFIX.as_bytes()) {
            continue;
        }
        let shown = dir.1.join(&name);
        let fd = match openat(
            &dir.0,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(os_err(&shown, e)),
        };
        trusted_leaf(&fstat(&fd).map_err(|e| os_err(&shown, e))?, &shown)?;
        let file = File::from(fd);
        let bytes = read_whole(&file, &shown)?;
        let record = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v["config_hex"].as_str().and_then(|h| hex::decode(h).ok()));
        let Some(theirs) = record else {
            if !bytes.is_empty()
                && !matches!(
                    flock(&file, FlockOperation::NonBlockingLockExclusive),
                    Err(Errno::WOULDBLOCK)
                )
            {
                return Err(io::Error::other(format!(
                    "the key record {} cannot be read; it is kept",
                    named(&dir, &name, None)
                )));
            }
            continue;
        };
        let path = named(&dir, &name, None);
        if theirs != config.as_bytes() {
            if single_component(&theirs)
                && single_component(config.as_bytes())
                && same_file(&dir, OsStr::from_bytes(&theirs), config)
            {
                return Err(io::Error::other(format!(
                    "the key record {path} belongs to a config whose name is another spelling of this one; it is kept"
                )));
            }
            continue;
        }
        #[cfg(test)]
        super::run_found_hook();
        let fd = OwnedFd::from(file);
        wait_for_lock(&fd, &shown)?;
        let ident = fstat(&fd).map_err(|e| os_err(&shown, e))?;
        let file = File::from(fd);
        let still_named = statat(&dir.0, &name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| same_entry(&now, &ident));
        if !still_named {
            return Err(io::Error::other(format!(
                "the key record {path} changed while it was being locked; it is kept"
            )));
        }
        let verified = serde_json::from_slice::<serde_json::Value>(&read_whole(&file, &shown)?)
            .ok()
            .filter(|v| {
                (v["kind"] == "key" || v["kind"] == UNCERTAIN)
                    && v["config_hex"]
                        .as_str()
                        .and_then(|h| hex::decode(h).ok())
                        .is_some_and(|h| h == config.as_bytes())
            })
            .and_then(|v| serde_json::from_value::<Body>(v).ok());
        let Some(body) = verified else {
            return Err(io::Error::other(format!(
                "the key record {path} is malformed; it is kept"
            )));
        };
        found.push(FoundKey {
            uncertain: body.kind == UNCERTAIN,
            key: body.key,
            path,
            pending: Pending {
                dir: dir.clone(),
                name,
                file,
                ident,
                holds: true,
                lost: false,
                prefix: KEY_PREFIX,
            },
        });
    }
    Ok(found)
}
