// SPDX-License-Identifier: MIT
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};

use rustix::fd::OwnedFd;
use rustix::fs::{
    fchmod, fstat, mkdirat, openat, renameat, statat, unlinkat, AtFlags, FileType, Mode, OFlags,
    Stat,
};
use rustix::io::Errno;

const TASKFAST_DIR: &str = ".taskfast";

pub(super) struct VerifiedDir(OwnedFd);

pub(super) struct Staged {
    dir: VerifiedDir,
    dest: OsString,
    tmp: OsString,
    file: Option<File>,
    ident: Stat,
    done: bool,
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn file_mode() -> Mode {
    Mode::RUSR | Mode::WUSR
}

fn refuse(dir: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing {}: {what}", dir.display()),
    )
}

fn os_err(dir: &Path, e: Errno) -> io::Error {
    let e = io::Error::from(e);
    io::Error::new(e.kind(), format!("{}: {e}", dir.display()))
}

fn is_regular(st: &Stat) -> bool {
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
}

fn require_regular(st: &Stat, what: &Path) -> io::Result<()> {
    if is_regular(st) {
        Ok(())
    } else {
        Err(refuse(what, "not a regular file"))
    }
}

fn others_can_write(st: &Stat) -> bool {
    Mode::from_raw_mode(st.st_mode).intersects(Mode::WGRP | Mode::WOTH)
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn trusted_state_dir(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    let st = fstat(dir).map_err(|e| os_err(shown, e))?;
    if st.st_uid != euid() || others_can_write(&st) {
        return Err(refuse(
            shown,
            "directory is owned by another user or writable by group or others",
        ));
    }
    Ok(())
}

fn owned_single_regular(st: &Stat, what: &Path) -> io::Result<()> {
    require_regular(st, what)?;
    if st.st_nlink > 1 {
        return Err(refuse(what, "file has more than one hard link"));
    }
    if st.st_uid != euid() {
        return Err(refuse(what, "file is owned by another user"));
    }
    Ok(())
}

fn trusted_leaf(st: &Stat, what: &Path) -> io::Result<()> {
    owned_single_regular(st, what)?;
    if others_can_write(st) {
        return Err(refuse(what, "file is writable by group or others"));
    }
    Ok(())
}

fn same_entry(a: &Stat, b: &Stat) -> bool {
    (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

fn verify_gitignore(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    let gitignore = shown.join(".gitignore");
    match statat(dir, ".gitignore", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => owned_single_regular(&st, &gitignore),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(os_err(&gitignore, e)),
    }
}

pub(super) fn open_dir_creating(dir: &Path) -> io::Result<VerifiedDir> {
    open_dir(dir, true)?.ok_or_else(|| refuse(dir, "directory vanished"))
}

pub(super) fn open_dir(dir: &Path, create: bool) -> io::Result<Option<VerifiedDir>> {
    let mut anchor = PathBuf::new();
    let mut below: Vec<&OsStr> = Vec::new();
    let mut in_state = false;
    for comp in dir.components() {
        match comp {
            Component::Normal(seg) if in_state || seg == TASKFAST_DIR => {
                in_state = true;
                below.push(seg);
            }
            Component::ParentDir if in_state => {
                return Err(refuse(dir, "`..` inside a .taskfast path"));
            }
            other => anchor.push(other.as_os_str()),
        }
    }
    if anchor.as_os_str().is_empty() {
        anchor.push(".");
    }
    if create {
        if below.is_empty() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&anchor)?;
        } else {
            fs::create_dir_all(&anchor)?;
        }
    }
    let anchor_fd = match openat(
        rustix::fs::CWD,
        &anchor,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(e) => return Err(os_err(dir, e)),
    };
    let mut shown = anchor.clone();
    let mut chain: Vec<(OwnedFd, PathBuf, bool)> = Vec::new();
    for seg in below {
        shown.push(seg);
        let fd = chain.last().map_or(&anchor_fd, |(handle, _, _)| handle);
        let next = match openat(fd, seg, dir_flags(), Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                match mkdirat(fd, seg, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(os_err(dir, e)),
                }
                openat(fd, seg, dir_flags(), Mode::empty()).map_err(|e| os_err(dir, e))?
            }
            Err(e @ (Errno::LOOP | Errno::NOTDIR)) => {
                return Err(refuse(
                    dir,
                    &format!(
                        "{} is a symlink or not a directory ({})",
                        seg.to_string_lossy(),
                        io::Error::from(e)
                    ),
                ))
            }
            Err(e) => return Err(os_err(dir, e)),
        };
        trusted_state_dir(&next, &shown)?;
        chain.push((next, shown.clone(), seg == TASKFAST_DIR));
    }
    for (handle, at, is_state) in &chain {
        if !is_state {
            continue;
        }
        if create {
            fchmod(handle, Mode::RWXU).map_err(|e| os_err(at, e))?;
            provision_gitignore(handle, at)?;
        } else {
            verify_gitignore(handle, at)?;
        }
    }
    match chain.pop() {
        Some((handle, _, _)) => Ok(Some(VerifiedDir(handle))),
        None => {
            trusted_state_dir(&anchor_fd, &shown)?;
            Ok(Some(VerifiedDir(anchor_fd)))
        }
    }
}

fn provision_gitignore(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    let gitignore = shown.join(".gitignore");
    match openat(
        dir,
        ".gitignore",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        file_mode(),
    ) {
        Ok(fd) => {
            if let Err(e) = File::from(fd).write_all(b"*\n") {
                let _ = unlinkat(dir, ".gitignore", AtFlags::empty());
                return Err(e);
            }
        }
        Err(Errno::EXIST) => tighten_gitignore(dir, &gitignore)?,
        Err(e) => return Err(os_err(&gitignore, e)),
    }
    let st =
        statat(dir, ".gitignore", AtFlags::SYMLINK_NOFOLLOW).map_err(|e| os_err(&gitignore, e))?;
    trusted_leaf(&st, &gitignore)
}

fn tighten_gitignore(dir: &OwnedFd, gitignore: &Path) -> io::Result<()> {
    let fd = match openat(
        dir,
        ".gitignore",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => return Err(refuse(gitignore, "not a regular file")),
        Err(e) => return Err(os_err(gitignore, e)),
    };
    let st = fstat(&fd).map_err(|e| os_err(gitignore, e))?;
    owned_single_regular(&st, gitignore)?;
    if others_can_write(&st) {
        fchmod(&fd, file_mode()).map_err(|e| os_err(gitignore, e))?;
    }
    Ok(())
}

pub(super) fn check_leaf(dir: &Path, leaf: &str) -> io::Result<()> {
    let Some(dir_fd) = open_dir(dir, false)? else {
        return Ok(());
    };
    match statat(&dir_fd.0, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => trusted_leaf(&st, &dir.join(leaf)),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(os_err(&dir.join(leaf), e)),
    }
}

fn leaf_of(path: &Path) -> io::Result<&OsStr> {
    let bytes = path.as_os_str().as_bytes();
    let leaf = bytes.rsplit(|b| *b == b'/').next().unwrap_or(bytes);
    if leaf.is_empty() || leaf == b"." || leaf == b".." {
        return Err(refuse(path, "destination is not a file name"));
    }
    Ok(OsStr::from_bytes(leaf))
}

pub(super) fn stage(path: &Path) -> io::Result<Staged> {
    let leaf = leaf_of(path)?;
    let dir = open_dir_creating(path.parent().unwrap_or(Path::new("")))?;
    match statat(&dir.0, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => trusted_leaf(&st, path)?,
        Err(Errno::NOENT) => {}
        Err(e) => return Err(os_err(path, e)),
    }
    let mut tmp = leaf.to_os_string();
    tmp.push(format!(".tmp.{}", uuid::Uuid::new_v4().simple()));
    let fd = openat(
        &dir.0,
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        file_mode(),
    )
    .map_err(|e| os_err(path, e))?;
    fchmod(&fd, file_mode()).map_err(|e| os_err(path, e))?;
    let staged = fstat(&fd).map_err(|e| os_err(path, e))?;
    Ok(Staged {
        dir,
        dest: leaf.to_os_string(),
        tmp,
        file: Some(File::from(fd)),
        ident: staged,
        done: false,
    })
}

impl Staged {
    pub(super) fn commit(mut self, contents: &[u8]) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            f.write_all(contents)?;
            f.sync_all()?;
            let mine = fstat(&f).map_err(io::Error::from)?;
            let named = statat(&self.dir.0, &self.tmp, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io::Error::from)?;
            if !same_entry(&mine, &named) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "staged file was replaced before commit",
                ));
            }
        }
        renameat(&self.dir.0, &self.tmp, &self.dir.0, &self.dest).map_err(io::Error::from)?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let ours = statat(&self.dir.0, &self.tmp, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| same_entry(&now, &self.ident));
        if ours {
            let _ = unlinkat(&self.dir.0, &self.tmp, AtFlags::empty());
        }
    }
}

pub(super) fn read_regular(dir: &Path, leaf: &str) -> io::Result<Option<Vec<u8>>> {
    let Some(dir_fd) = open_dir(dir, false)? else {
        return Ok(None);
    };
    let path = dir.join(leaf);
    let fd = match openat(
        &dir_fd.0,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(os_err(&path, e)),
    };
    trusted_leaf(&fstat(&fd).map_err(|e| os_err(&path, e))?, &path)?;
    let mut buf = Vec::new();
    File::from(fd).read_to_end(&mut buf)?;
    Ok(Some(buf))
}

fn open_append(dir: &OwnedFd, leaf: &str, path: &Path) -> io::Result<OwnedFd> {
    openat(
        dir,
        leaf,
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        file_mode(),
    )
    .map_err(|e| os_err(path, e))
}

pub(super) fn append_line(dir: &Path, leaf: &str, line: &str) -> io::Result<()> {
    let dir_fd = open_dir_creating(dir)?;
    let path = dir.join(leaf);
    let fd = open_append(&dir_fd.0, leaf, &path)?;
    trusted_leaf(&fstat(&fd).map_err(|e| os_err(&path, e))?, &path)?;
    fchmod(&fd, file_mode()).map_err(|e| os_err(&path, e))?;
    File::from(fd).write_all(format!("{line}\n").as_bytes())
}

pub(super) fn append_trace(dir: &Path, leaf: &str, line: &str) -> io::Result<()> {
    let root = open_dir_creating(dir)?;
    let traces = dir.join("traces");
    match mkdirat(&root.0, "traces", Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(os_err(&traces, e)),
    }
    let traces_fd = openat(&root.0, "traces", dir_flags(), Mode::empty())
        .map_err(|_| refuse(&traces, "traces is a symlink or not a directory"))?;
    trusted_state_dir(&traces_fd, &traces)?;
    let path = traces.join(leaf);
    let fd = open_append(&traces_fd, leaf, &path)?;
    trusted_leaf(&fstat(&fd).map_err(|e| os_err(&path, e))?, &path)?;
    fchmod(&fd, file_mode()).map_err(|e| os_err(&path, e))?;
    let written = File::from(fd).write(format!("{line}\n").as_bytes())?;
    if written != line.len() + 1 {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short trace append; dropped to preserve line atomicity",
        ));
    }
    Ok(())
}
