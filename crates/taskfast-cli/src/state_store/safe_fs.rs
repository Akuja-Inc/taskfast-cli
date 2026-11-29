// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use rustix::fd::OwnedFd;
use rustix::fs::{
    fchmod, fstat, mkdirat, openat, readlinkat, renameat, renameat_with, statat, unlinkat, AtFlags,
    FileType, Mode, OFlags, RawMode, RenameFlags, Stat,
};
use rustix::io::Errno;

const TASKFAST_DIR: &str = ".taskfast";
const MAX_LINKS: usize = 40;
const NO_CHILD: u32 = u32::MAX;

pub(super) struct VerifiedDir(OwnedFd);

pub(super) struct Staged {
    dir: VerifiedDir,
    shown: PathBuf,
    dest: OsString,
    tmp: OsString,
    file: Option<File>,
    ident: Stat,
    done: bool,
}

struct Who {
    euid: u32,
    egid: u32,
    overflow: Option<u32>,
}

impl Who {
    fn trusted_owner(&self, uid: u32) -> bool {
        uid == 0 || uid == self.euid || self.overflow == Some(uid)
    }

    fn root_or_self(&self, uid: u32) -> bool {
        uid == 0 || uid == self.euid
    }

    fn private_group(&self, gid: u32) -> bool {
        gid == self.euid && gid == self.egid
    }
}

fn who() -> &'static Who {
    static WHO: OnceLock<Who> = OnceLock::new();
    WHO.get_or_init(|| Who {
        euid: rustix::process::geteuid().as_raw(),
        egid: rustix::process::getegid().as_raw(),
        overflow: std::fs::read_to_string("/proc/sys/kernel/overflowuid")
            .ok()
            .and_then(|raw| raw.trim().parse().ok()),
    })
}

#[derive(Clone, Copy)]
struct Meta {
    uid: u32,
    gid: u32,
    mode: Mode,
}

impl Meta {
    fn of(st: &Stat) -> Self {
        Self {
            uid: st.st_uid,
            gid: st.st_gid,
            mode: Mode::from_raw_mode(st.st_mode),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Why {
    Owner(u32),
    Group { gid: u32, mode: RawMode, owner: u32 },
    Other { mode: RawMode, sticky: bool },
}

impl Why {
    fn about_edge(&self, dir: &Path, child: &OsStr) -> String {
        let (dir, child) = (dir.display(), child.to_string_lossy());
        match self {
            Why::Owner(uid) => format!(
                "{dir} is owned by uid {uid}, so that user could replace {child}; keep the state in a directory you own"
            ),
            Why::Group { gid, mode, owner } => format!(
                "{dir} is writable by group {gid} (mode {mode:04o}, owner {owner}), so another user could replace {child}; remove group write from {dir}, or keep the state in a directory only you can write"
            ),
            Why::Other { mode, sticky: false } => format!(
                "{dir} is writable by others and not sticky (mode {mode:04o}), so another user could replace {child}; remove other write from {dir}, or keep the state in a directory only you can write"
            ),
            Why::Other { mode, sticky: true } => format!(
                "{dir} is writable by others (mode {mode:04o}) and {child} belongs to another user, so that user could replace it; keep the state in a directory only you can write"
            ),
        }
    }
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::Owner(uid) => write!(f, "owned by uid {uid}, not by you"),
            Why::Group { gid, mode, .. } => write!(f, "writable by group {gid} (mode {mode:04o})"),
            Why::Other { mode, .. } => write!(f, "writable by others (mode {mode:04o})"),
        }
    }
}

fn replaceable(
    dir: Meta,
    child_uid: u32,
    who: &Who,
    has_acl: impl FnOnce() -> bool,
) -> Option<Why> {
    if !who.trusted_owner(dir.uid) {
        return Some(Why::Owner(dir.uid));
    }
    let mode = dir.mode.bits();
    let sticky = dir.mode.contains(Mode::SVTX);
    let child_safe = sticky && who.root_or_self(child_uid);
    if dir.mode.contains(Mode::WOTH) && !child_safe {
        return Some(Why::Other { mode, sticky });
    }
    if dir.mode.contains(Mode::WGRP) && !child_safe {
        let own_group = who.private_group(dir.gid) && !has_acl();
        if !own_group {
            return Some(Why::Group {
                gid: dir.gid,
                mode,
                owner: dir.uid,
            });
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn dir_has_acl(dir: &OwnedFd) -> bool {
    let Ok(readable) = openat(dir, ".", dir_flags(), Mode::empty()) else {
        return true;
    };
    !matches!(
        rustix::fs::fgetxattr_query(&readable, "system.posix_acl_access"),
        Err(Errno::NODATA | Errno::NOTSUP)
    )
}

#[cfg(not(target_os = "linux"))]
fn dir_has_acl(_dir: &OwnedFd) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn leaf_has_acl(dir: &OwnedFd, name: &OsStr) -> bool {
    let Ok(fd) = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return true;
    };
    !matches!(
        rustix::fs::fgetxattr_query(&fd, "system.posix_acl_access"),
        Err(Errno::NODATA | Errno::NOTSUP)
    )
}

#[cfg(not(target_os = "linux"))]
fn leaf_has_acl(_dir: &OwnedFd, _name: &OsStr) -> bool {
    false
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(target_os = "linux")]
fn search_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(not(target_os = "linux"))]
fn search_flags() -> OFlags {
    dir_flags()
}

fn file_mode() -> Mode {
    Mode::RUSR | Mode::WUSR
}

fn refuse(dir: &Path, what: &str) -> io::Result<()> {
    Err(refusal(dir, what))
}

fn refusal(dir: &Path, what: &str) -> io::Error {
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
        refuse(what, "not a regular file")
    }
}

fn others_can_write(st: &Stat) -> bool {
    Mode::from_raw_mode(st.st_mode).intersects(Mode::WGRP | Mode::WOTH)
}

fn trusted_state_dir(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    let st = fstat(dir).map_err(|e| os_err(shown, e))?;
    let me = who();
    let why = if st.st_uid == me.euid {
        replaceable(Meta::of(&st), NO_CHILD, me, || dir_has_acl(dir))
    } else {
        Some(Why::Owner(st.st_uid))
    };
    match why {
        Some(why) => refuse(
            shown,
            &format!("directory is {why}; keep the state in a directory only you can write"),
        ),
        None => Ok(()),
    }
}

fn owned_single_regular(st: &Stat, what: &Path) -> io::Result<()> {
    require_regular(st, what)?;
    if st.st_nlink > 1 {
        return refuse(what, "file has more than one hard link");
    }
    if st.st_uid != who().euid {
        return refuse(what, "file is owned by another user");
    }
    Ok(())
}

fn trusted_leaf(dir: &OwnedFd, name: &OsStr, st: &Stat, what: &Path) -> io::Result<()> {
    owned_single_regular(st, what)?;
    match replaceable(Meta::of(st), NO_CHILD, who(), || leaf_has_acl(dir, name)) {
        Some(why) => refuse(
            what,
            &format!("file is {why}; remove group and other write from the file"),
        ),
        None => Ok(()),
    }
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
    open_dir(dir, true)?.ok_or_else(|| refusal(dir, "directory vanished"))
}

struct Held {
    fd: OwnedFd,
    shown: PathBuf,
    search_only: bool,
}

struct Item {
    comp: Piece,
    in_state: bool,
}

enum Piece {
    Root,
    Cur,
    Parent,
    Name(OsString),
}

fn pieces(path: &Path, in_state: bool, into: &mut Vec<Item>) {
    for comp in path.components() {
        let comp = match comp {
            Component::RootDir | Component::Prefix(_) => Piece::Root,
            Component::CurDir => Piece::Cur,
            Component::ParentDir => Piece::Parent,
            Component::Normal(seg) => Piece::Name(seg.to_os_string()),
        };
        into.push(Item { comp, in_state });
    }
}

fn check_edge(parent: &Held, child_uid: u32, dir: &Path, child: &OsStr) -> io::Result<()> {
    let st = fstat(&parent.fd).map_err(|e| os_err(&parent.shown, e))?;
    match replaceable(Meta::of(&st), child_uid, who(), || dir_has_acl(&parent.fd)) {
        Some(why) => refuse(dir, &why.about_edge(&parent.shown, child)),
        None => Ok(()),
    }
}

fn not_a_dir(dir: &Path, seg: &OsStr, e: Errno) -> io::Error {
    refusal(
        dir,
        &format!(
            "{} is a symlink or not a directory ({})",
            seg.to_string_lossy(),
            io::Error::from(e)
        ),
    )
}

pub(super) fn open_dir(dir: &Path, create: bool) -> io::Result<Option<VerifiedDir>> {
    let mut items: Vec<Item> = Vec::new();
    if dir.is_relative() {
        pieces(&std::env::current_dir()?, false, &mut items);
    }
    let mut in_state = false;
    for comp in dir.components() {
        match comp {
            Component::Normal(seg) if in_state || seg == TASKFAST_DIR => {
                in_state = true;
                items.push(Item {
                    comp: Piece::Name(seg.to_os_string()),
                    in_state: true,
                });
            }
            Component::ParentDir if in_state => {
                return refuse(dir, "`..` inside a .taskfast path").map(|()| None);
            }
            other => pieces(Path::new(other.as_os_str()), false, &mut items),
        }
    }
    let custom = !in_state;
    let me = who();

    let root = rustix::fs::open("/", search_flags(), Mode::empty()).map_err(|e| os_err(dir, e))?;
    let mut stack = vec![Held {
        fd: root,
        shown: PathBuf::from("/"),
        search_only: true,
    }];
    let mut state_at: Vec<usize> = Vec::new();
    let mut first_state = true;
    let mut queue: VecDeque<Item> = items.into();
    let mut links = 0usize;

    while let Some(item) = queue.pop_front() {
        let last = queue.is_empty();
        let seg = match item.comp {
            Piece::Root => {
                stack.truncate(1);
                continue;
            }
            Piece::Cur => continue,
            Piece::Parent => {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            Piece::Name(seg) => seg,
        };
        let parent = stack.last().expect("root is never popped");
        let shown = parent.shown.join(&seg);

        if item.in_state {
            let fd = match openat(&parent.fd, &seg, dir_flags(), Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if !create => return Ok(None),
                Err(Errno::NOENT) => {
                    if first_state {
                        check_edge(parent, me.euid, dir, &seg)?;
                    }
                    match mkdirat(&parent.fd, &seg, Mode::RWXU) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(os_err(dir, e)),
                    }
                    openat(&parent.fd, &seg, dir_flags(), Mode::empty())
                        .map_err(|e| not_a_dir(dir, &seg, e))?
                }
                Err(e @ (Errno::LOOP | Errno::NOTDIR)) => return Err(not_a_dir(dir, &seg, e)),
                Err(e) => return Err(os_err(dir, e)),
            };
            if first_state {
                let st = fstat(&fd).map_err(|e| os_err(&shown, e))?;
                check_edge(parent, st.st_uid, dir, &seg)?;
                first_state = false;
            }
            trusted_state_dir(&fd, &shown)?;
            if seg == TASKFAST_DIR {
                state_at.push(stack.len());
            }
            stack.push(Held {
                fd,
                shown,
                search_only: false,
            });
            continue;
        }

        let mut st = match statat(&parent.fd, &seg, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                check_edge(parent, me.euid, dir, &seg)?;
                let mode = if custom && last {
                    Mode::RWXU
                } else {
                    Mode::RWXU | Mode::RWXG | Mode::RWXO
                };
                match mkdirat(&parent.fd, &seg, mode) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(os_err(dir, e)),
                }
                statat(&parent.fd, &seg, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|e| os_err(&shown, e))?
            }
            Err(e) => return Err(os_err(&shown, e)),
        };
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                let flags = if custom && last {
                    dir_flags()
                } else {
                    search_flags()
                };
                let fd = openat(&parent.fd, &seg, flags, Mode::empty())
                    .map_err(|e| not_a_dir(dir, &seg, e))?;
                st = fstat(&fd).map_err(|e| os_err(&shown, e))?;
                check_edge(parent, st.st_uid, dir, &seg)?;
                stack.push(Held {
                    fd,
                    shown,
                    search_only: !(custom && last),
                });
            }
            FileType::Symlink => {
                check_edge(parent, st.st_uid, dir, &seg)?;
                links += 1;
                if links > MAX_LINKS {
                    return refuse(dir, "too many levels of symbolic links").map(|()| None);
                }
                let target =
                    readlinkat(&parent.fd, &seg, Vec::new()).map_err(|e| os_err(&shown, e))?;
                let mut spliced = Vec::new();
                pieces(
                    Path::new(&OsString::from_vec(target.into_bytes())),
                    false,
                    &mut spliced,
                );
                for item in spliced.into_iter().rev() {
                    queue.push_front(item);
                }
            }
            _ => {
                return refuse(dir, &format!("{} is not a directory", shown.display()))
                    .map(|()| None)
            }
        }
    }

    let mut top = stack.pop().expect("root is never popped");
    if custom {
        if top.search_only {
            top.fd = openat(&top.fd, ".", dir_flags(), Mode::empty())
                .map_err(|e| os_err(&top.shown, e))?;
        }
        trusted_state_dir(&top.fd, &top.shown)?;
    }
    stack.push(top);
    for &at in &state_at {
        let held = &stack[at];
        if create {
            fchmod(&held.fd, Mode::RWXU).map_err(|e| os_err(&held.shown, e))?;
            provision_gitignore(&held.fd, &held.shown)?;
        } else {
            verify_gitignore(&held.fd, &held.shown)?;
        }
    }
    let top = stack.pop().expect("root is never popped");
    Ok(Some(VerifiedDir(top.fd)))
}

fn rename_unsupported(e: Errno) -> bool {
    [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::NOTSUP].contains(&e)
}

enum Published {
    Done,
    Exists,
    Unsupported,
}

fn publish_gitignore(dir: &OwnedFd, tmp: &str) -> io::Result<Published> {
    let fd = openat(
        dir,
        tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        file_mode(),
    )?;
    File::from(fd).write_all(b"*\n")?;
    match renameat_with(dir, tmp, dir, ".gitignore", RenameFlags::NOREPLACE) {
        Ok(()) => Ok(Published::Done),
        Err(Errno::EXIST) => Ok(Published::Exists),
        Err(e) if rename_unsupported(e) => Ok(Published::Unsupported),
        Err(e) => Err(e.into()),
    }
}

fn provision_gitignore(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    let gitignore = shown.join(".gitignore");
    let tmp = format!(".gitignore.tmp.{}", uuid::Uuid::new_v4().simple());
    let published = publish_gitignore(dir, &tmp);
    if !matches!(published, Ok(Published::Done)) {
        let _ = unlinkat(dir, &tmp, AtFlags::empty());
    }
    match published
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", gitignore.display())))?
    {
        Published::Done => {}
        Published::Exists => tighten_gitignore(dir, &gitignore)?,
        Published::Unsupported => create_gitignore_in_place(dir, &gitignore)?,
    }
    let st =
        statat(dir, ".gitignore", AtFlags::SYMLINK_NOFOLLOW).map_err(|e| os_err(&gitignore, e))?;
    trusted_leaf(dir, OsStr::new(".gitignore"), &st, &gitignore)
}

fn create_gitignore_in_place(dir: &OwnedFd, gitignore: &Path) -> io::Result<()> {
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
            Ok(())
        }
        Err(Errno::EXIST) => tighten_gitignore(dir, gitignore),
        Err(e) => Err(os_err(gitignore, e)),
    }
}

fn tighten_gitignore(dir: &OwnedFd, gitignore: &Path) -> io::Result<()> {
    let fd = match openat(
        dir,
        ".gitignore",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => return refuse(gitignore, "not a regular file"),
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
        Ok(st) => trusted_leaf(&dir_fd.0, OsStr::new(leaf), &st, &dir.join(leaf)),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(os_err(&dir.join(leaf), e)),
    }
}

fn leaf_of(path: &Path) -> io::Result<&OsStr> {
    let bytes = path.as_os_str().as_bytes();
    let leaf = bytes.rsplit(|b| *b == b'/').next().unwrap_or(bytes);
    if leaf.is_empty() || leaf == b"." || leaf == b".." {
        return Err(refusal(path, "destination is not a file name"));
    }
    Ok(OsStr::from_bytes(leaf))
}

pub(super) fn stage(path: &Path) -> io::Result<Staged> {
    let leaf = leaf_of(path)?;
    let dir = open_dir_creating(path.parent().unwrap_or(Path::new("")))?;
    match statat(&dir.0, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => trusted_leaf(&dir.0, leaf, &st, path)?,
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
        shown: path.to_path_buf(),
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
        match statat(&self.dir.0, &self.dest, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => trusted_leaf(&self.dir.0, &self.dest, &st, &self.shown)?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(os_err(&self.shown, e)),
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
        Err(Errno::LOOP) => return refuse(&path, "not a regular file").map(|()| None),
        Err(e) => return Err(os_err(&path, e)),
    };
    trusted_leaf(
        &dir_fd.0,
        OsStr::new(leaf),
        &fstat(&fd).map_err(|e| os_err(&path, e))?,
        &path,
    )?;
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
    .map_err(|e| match e {
        Errno::LOOP => refusal(path, "not a regular file"),
        e => os_err(path, e),
    })
}

pub(super) fn append_line(dir: &Path, leaf: &str, line: &str) -> io::Result<()> {
    let dir_fd = open_dir_creating(dir)?;
    let path = dir.join(leaf);
    let fd = open_append(&dir_fd.0, leaf, &path)?;
    trusted_leaf(
        &dir_fd.0,
        OsStr::new(leaf),
        &fstat(&fd).map_err(|e| os_err(&path, e))?,
        &path,
    )?;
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
        .map_err(|_| refusal(&traces, "traces is a symlink or not a directory"))?;
    trusted_state_dir(&traces_fd, &traces)?;
    let path = traces.join(leaf);
    let fd = open_append(&traces_fd, leaf, &path)?;
    trusted_leaf(
        &traces_fd,
        OsStr::new(leaf),
        &fstat(&fd).map_err(|e| os_err(&path, e))?,
        &path,
    )?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn me(euid: u32, egid: u32) -> Who {
        Who {
            euid,
            egid,
            overflow: Some(65534),
        }
    }

    fn dir(uid: u32, gid: u32, mode: RawMode) -> Meta {
        Meta {
            uid,
            gid,
            mode: Mode::from_bits_truncate(mode),
        }
    }

    #[test]
    fn replaceable_predicate_table() {
        let user = me(1000, 1000);
        let other_egid = me(1000, 20);
        let root = me(0, 0);
        let rows = vec![
            ("root 0755", dir(0, 0, 0o755), 1000, &user, false, None),
            ("own 0700", dir(1000, 1000, 0o700), 1000, &user, false, None),
            (
                "other user 0755",
                dir(1001, 1001, 0o755),
                1000,
                &user,
                false,
                Some(Why::Owner(1001)),
            ),
            (
                "overflow uid owner",
                dir(65534, 65534, 0o755),
                1000,
                &user,
                false,
                None,
            ),
            (
                "world writable",
                dir(0, 0, 0o777),
                1000,
                &user,
                false,
                Some(Why::Other {
                    mode: 0o777,
                    sticky: false,
                }),
            ),
            (
                "sticky, own child",
                dir(0, 0, 0o1777),
                1000,
                &user,
                false,
                None,
            ),
            (
                "sticky, root child",
                dir(0, 0, 0o1777),
                0,
                &user,
                false,
                None,
            ),
            (
                "sticky, overflow uid child",
                dir(0, 0, 0o1777),
                65534,
                &user,
                false,
                Some(Why::Other {
                    mode: 0o1777,
                    sticky: true,
                }),
            ),
            (
                "sticky, foreign child",
                dir(0, 0, 0o1777),
                1001,
                &user,
                false,
                Some(Why::Other {
                    mode: 0o1777,
                    sticky: true,
                }),
            ),
            (
                "shared group",
                dir(1000, 1002, 0o2775),
                1000,
                &user,
                false,
                Some(Why::Group {
                    gid: 1002,
                    mode: 0o2775,
                    owner: 1000,
                }),
            ),
            (
                "private group",
                dir(1000, 1000, 0o775),
                1000,
                &user,
                false,
                None,
            ),
            (
                "private group with acl",
                dir(1000, 1000, 0o775),
                1000,
                &user,
                true,
                Some(Why::Group {
                    gid: 1000,
                    mode: 0o775,
                    owner: 1000,
                }),
            ),
            (
                "gid equals uid but egid differs",
                dir(1000, 1000, 0o775),
                1000,
                &other_egid,
                false,
                Some(Why::Group {
                    gid: 1000,
                    mode: 0o775,
                    owner: 1000,
                }),
            ),
            (
                "root-owned group writable, gid 0",
                dir(0, 0, 0o775),
                1000,
                &user,
                false,
                Some(Why::Group {
                    gid: 0,
                    mode: 0o775,
                    owner: 0,
                }),
            ),
            (
                "sticky group writable, own child",
                dir(1000, 1002, 0o1775),
                1000,
                &user,
                false,
                None,
            ),
            (
                "euid 0 under uid 1000 dir",
                dir(1000, 1000, 0o755),
                0,
                &root,
                false,
                Some(Why::Owner(1000)),
            ),
            ("euid 0, all root", dir(0, 0, 0o755), 0, &root, false, None),
            (
                "state dir probe: sticky never exempts",
                dir(1000, 1000, 0o1777),
                NO_CHILD,
                &user,
                false,
                Some(Why::Other {
                    mode: 0o1777,
                    sticky: true,
                }),
            ),
        ];
        for (label, meta, child, who, acl, want) in rows {
            assert_eq!(replaceable(meta, child, who, || acl), want, "{label}");
        }
    }
}
