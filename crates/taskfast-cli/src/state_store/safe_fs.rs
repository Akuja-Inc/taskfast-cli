// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fd::OwnedFd;
use rustix::fs::{
    accessat, fchmod, fstat, mkdirat, openat, readlinkat, renameat, statat, unlinkat, Access,
    AtFlags, FileType, Mode, OFlags, RawMode, Stat,
};
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
use rustix::fs::{renameat_with, RenameFlags};
use rustix::io::Errno;

const TASKFAST_DIR: &str = ".taskfast";

fn is_taskfast(seg: &OsStr) -> bool {
    seg.as_bytes().eq_ignore_ascii_case(TASKFAST_DIR.as_bytes())
}
const MAX_LINKS: usize = 40;
const NO_CHILD: u32 = u32::MAX;

pub(super) struct VerifiedDir(OwnedFd, PathBuf, Option<Chain>);

struct Chain {
    held: Vec<(OwnedFd, PathBuf)>,
    state: Vec<usize>,
    first_state: Option<usize>,
}

pub(super) struct Staged {
    dir: Arc<VerifiedDir>,
    shown: PathBuf,
    requested: Option<PathBuf>,
    sync: fn(&File) -> io::Result<()>,
    unsynced: Option<io::Error>,
    dest_ident: Option<Stat>,
    lost: bool,
    dest: OsString,
    tmp: OsString,
    file: Option<File>,
    ident: Stat,
    done: bool,
}

struct Who {
    euid: u32,
}

impl Who {
    fn trusted_owner(&self, uid: u32) -> bool {
        uid == 0 || uid == self.euid
    }
}

fn who() -> Who {
    Who {
        euid: rustix::process::geteuid().as_raw(),
    }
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

fn replaceable(dir: Meta, child_uid: u32, who: &Who) -> Option<Why> {
    if !who.trusted_owner(dir.uid) {
        return Some(Why::Owner(dir.uid));
    }
    let mode = dir.mode.bits();
    let sticky = dir.mode.contains(Mode::SVTX);
    if sticky && who.trusted_owner(child_uid) {
        return None;
    }
    if dir.mode.contains(Mode::WOTH) {
        return Some(Why::Other { mode, sticky });
    }
    if dir.mode.contains(Mode::WGRP) {
        return Some(Why::Group {
            gid: dir.gid,
            mode,
            owner: dir.uid,
        });
    }
    None
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(target_os = "linux")]
fn search_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(target_os = "macos")]
fn search_flags() -> OFlags {
    OFlags::from_bits_retain(libc::O_SEARCH.cast_unsigned()) | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
        replaceable(Meta::of(&st), NO_CHILD, &me)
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

fn trusted_leaf(st: &Stat, what: &Path) -> io::Result<()> {
    owned_single_regular(st, what)?;
    match replaceable(Meta::of(st), NO_CHILD, &who()) {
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

pub(super) fn open_dir_pinned(dir: &Path) -> io::Result<VerifiedDir> {
    open_dir_with(dir, true, true)?.ok_or_else(|| refusal(dir, "directory vanished"))
}

struct Held {
    fd: OwnedFd,
    shown: PathBuf,
    search_only: bool,
}

struct Item {
    comp: Piece,
    in_state: bool,
    spliced: bool,
}

enum Piece {
    CheckCwd,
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
        into.push(Item {
            comp,
            in_state,
            spliced: false,
        });
    }
}

fn check_edge(parent: &Held, child_uid: u32, dir: &Path, child: &OsStr) -> io::Result<()> {
    let st = fstat(&parent.fd).map_err(|e| os_err(&parent.shown, e))?;
    match replaceable(Meta::of(&st), child_uid, &who()) {
        Some(why) => refuse(dir, &why.about_edge(&parent.shown, child)),
        None => Ok(()),
    }
}

fn same_link(a: &Stat, b: &Stat) -> bool {
    same_entry(a, b) && a.st_uid == b.st_uid
}

#[cfg(target_os = "linux")]
fn read_link_pinned(
    parent: &OwnedFd,
    seg: &OsStr,
    seen: &Stat,
    shown: &Path,
) -> io::Result<Vec<u8>> {
    let fd = openat(
        parent,
        seg,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| os_err(shown, e))?;
    let now = fstat(&fd).map_err(|e| os_err(shown, e))?;
    if !same_link(seen, &now) {
        return refuse(shown, "symlink changed while it was being read").map(|()| Vec::new());
    }
    let fs = rustix::fs::fstatfs(&fd).map_err(|e| os_err(shown, e))?;
    if i128::from(fs.f_type) == 0x9fa0 {
        return refuse(shown, "symlinks under procfs are not followed").map(|()| Vec::new());
    }
    readlinkat(&fd, "", Vec::new())
        .map(std::ffi::CString::into_bytes)
        .map_err(|e| os_err(shown, e))
}

#[cfg(not(target_os = "linux"))]
fn read_link_pinned(
    parent: &OwnedFd,
    seg: &OsStr,
    seen: &Stat,
    shown: &Path,
) -> io::Result<Vec<u8>> {
    let target = readlinkat(parent, seg, Vec::new()).map_err(|e| os_err(shown, e))?;
    let now = statat(parent, seg, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| os_err(shown, e))?;
    if !same_link(seen, &now) {
        return refuse(shown, "symlink changed while it was being read").map(|()| Vec::new());
    }
    Ok(target.into_bytes())
}

fn names_the_state_dir(entry: &Stat, taskfast: Result<Stat, Errno>) -> bool {
    taskfast.is_ok_and(|tf| same_entry(entry, &tf))
}

fn open_failed(dir: &Path, seg: &OsStr, e: Errno) -> io::Error {
    if matches!(e, Errno::ACCESS | Errno::PERM) {
        return refusal(
            dir,
            &format!(
                "cannot open {}: {}; the state path needs search permission on every directory above the state directory, and read permission on the state directory and every directory below `.taskfast`",
                seg.to_string_lossy(),
                io::Error::from(e)
            ),
        );
    }
    if matches!(e, Errno::LOOP | Errno::NOTDIR) {
        return refusal(
            dir,
            &format!(
                "{} is a symlink or not a directory ({})",
                seg.to_string_lossy(),
                io::Error::from(e)
            ),
        );
    }
    os_err(dir, e)
}

pub(super) fn open_dir(dir: &Path, create: bool) -> io::Result<Option<VerifiedDir>> {
    open_dir_with(dir, create, false)
}

fn open_dir_with(dir: &Path, create: bool, retain: bool) -> io::Result<Option<VerifiedDir>> {
    let anchor = if dir.is_relative() {
        let fd = rustix::fs::open(".", search_flags(), Mode::empty())
            .map_err(|e| os_err(Path::new("."), e))?;
        Some((fd, std::env::current_dir()?))
    } else {
        None
    };
    walk_dir(dir, create, retain, anchor)
}

fn walk_dir(
    dir: &Path,
    create: bool,
    retain: bool,
    anchor: Option<(OwnedFd, PathBuf)>,
) -> io::Result<Option<VerifiedDir>> {
    let absolute;
    let mut cwd_len = None;
    let mut cwd_st = None;
    let dir = match &anchor {
        Some((fd, cwd)) => {
            cwd_len = Some(cwd.components().count());
            cwd_st = Some(fstat(fd).map_err(|e| os_err(cwd, e))?);
            absolute = cwd.join(dir);
            absolute.as_path()
        }
        None => dir,
    };
    let mut items: Vec<Item> = Vec::new();
    let mut in_state = false;
    let total = dir.components().count();
    let check = || Item {
        comp: Piece::CheckCwd,
        in_state: false,
        spliced: false,
    };
    for (i, comp) in dir.components().enumerate() {
        if Some(i) == cwd_len {
            items.push(check());
        }
        match comp {
            Component::Normal(seg) if in_state || is_taskfast(seg) => {
                in_state = true;
                items.push(Item {
                    comp: Piece::Name(seg.to_os_string()),
                    in_state: true,
                    spliced: false,
                });
            }
            Component::ParentDir if in_state => {
                return refuse(dir, "`..` inside a .taskfast path").map(|()| None);
            }
            other => pieces(Path::new(other.as_os_str()), false, &mut items),
        }
    }
    if cwd_len == Some(total) {
        items.push(check());
    }
    let mut cwd_pending = cwd_st.is_some();
    let mut custom = !in_state;
    let mut state_mode = false;
    let me = who();

    let root = rustix::fs::open("/", search_flags(), Mode::empty()).map_err(|e| os_err(dir, e))?;
    let mut stack = vec![Held {
        fd: root,
        shown: PathBuf::from("/"),
        search_only: true,
    }];
    let mut state_at: Vec<usize> = Vec::new();
    let mut first_state_at: Option<usize> = None;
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
            Piece::CheckCwd => {
                let top = stack.last().expect("root is never popped");
                let now = fstat(&top.fd).map_err(|e| os_err(&top.shown, e))?;
                if cwd_st.as_ref().is_some_and(|held| !same_entry(held, &now)) {
                    return refuse(
                        dir,
                        "the working directory was replaced while its path was being resolved",
                    )
                    .map(|()| None);
                }
                cwd_pending = false;
                continue;
            }
            Piece::Parent if state_mode => {
                return refuse(dir, "`..` inside a .taskfast path").map(|()| None);
            }
            Piece::Parent => {
                if stack.len() > 1 {
                    let top = stack.last().expect("root is never popped");
                    accessat(&top.fd, ".", Access::EXEC_OK, AtFlags::EACCESS)
                        .map_err(|e| os_err(&top.shown, e))?;
                    stack.pop();
                }
                continue;
            }
            Piece::Name(seg) => seg,
        };
        let parent = stack.last().expect("root is never popped");
        let shown = parent.shown.join(&seg);

        let aliases_state = !is_taskfast(&seg)
            && statat(&parent.fd, &seg, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|entry| {
                names_the_state_dir(
                    &entry,
                    statat(&parent.fd, TASKFAST_DIR, AtFlags::SYMLINK_NOFOLLOW),
                )
            });
        if item.in_state || state_mode || aliases_state || (item.spliced && is_taskfast(&seg)) {
            state_mode = true;
            custom = false;
            let fd = match openat(&parent.fd, &seg, dir_flags(), Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if item.spliced => {
                    return refuse(
                        dir,
                        &format!("{} is a dangling symlink target", shown.display()),
                    )
                    .map(|()| None);
                }
                Err(Errno::NOENT) if cwd_pending => {
                    return refuse(
                        dir,
                        "the working directory vanished while its path was being resolved",
                    )
                    .map(|()| None);
                }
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
                        .map_err(|e| open_failed(dir, &seg, e))?
                }
                Err(e) => return Err(open_failed(dir, &seg, e)),
            };
            if first_state {
                let st = fstat(&fd).map_err(|e| os_err(&shown, e))?;
                check_edge(parent, st.st_uid, dir, &seg)?;
                first_state = false;
            }
            trusted_state_dir(&fd, &shown)?;
            first_state_at.get_or_insert(stack.len());
            if is_taskfast(&seg) || aliases_state {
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
            Err(Errno::NOENT) if item.spliced => {
                return refuse(
                    dir,
                    &format!("{} is a dangling symlink target", shown.display()),
                )
                .map(|()| None);
            }
            Err(Errno::NOENT) if cwd_pending => {
                return refuse(
                    dir,
                    "the working directory vanished while its path was being resolved",
                )
                .map(|()| None);
            }
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                check_edge(parent, me.euid, dir, &seg)?;
                let mode = if custom {
                    Mode::RWXU
                } else {
                    Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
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
                    .map_err(|e| open_failed(dir, &seg, e))?;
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
                let target = read_link_pinned(&parent.fd, &seg, &st, &shown)?;
                let mut spliced = Vec::new();
                pieces(Path::new(&OsString::from_vec(target)), false, &mut spliced);
                for mut item in spliced.into_iter().rev() {
                    item.spliced = true;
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
    let chain = retain.then(|| Chain {
        held: stack.into_iter().map(|h| (h.fd, h.shown)).collect(),
        state: state_at,
        first_state: first_state_at,
    });
    Ok(Some(VerifiedDir(top.fd, top.shown, chain)))
}

#[cfg(target_os = "linux")]
fn moved_to(dir: &OwnedFd) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()
}

#[cfg(target_os = "macos")]
fn moved_to(dir: &OwnedFd) -> Option<PathBuf> {
    rustix::fs::getpath(dir)
        .ok()
        .map(|p| PathBuf::from(OsString::from_vec(p.into_bytes())))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn moved_to(_dir: &OwnedFd) -> Option<PathBuf> {
    None
}

fn no_atomic_publish() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "no atomic no-replace rename here, so .taskfast/.gitignore cannot be created safely; create it with the single line `*` and run again",
    )
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_no_replace(dir: &OwnedFd, tmp: &str) -> io::Result<Published> {
    match renameat_with(dir, tmp, dir, ".gitignore", RenameFlags::NOREPLACE) {
        Ok(()) => Ok(Published::Done),
        Err(Errno::EXIST) => Ok(Published::Exists),
        Err(e) if [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::NOTSUP].contains(&e) => {
            Err(no_atomic_publish())
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_no_replace(_dir: &OwnedFd, _tmp: &str) -> io::Result<Published> {
    Err(no_atomic_publish())
}

#[derive(Debug, PartialEq, Eq)]
enum Published {
    Done,
    Exists,
}

type Publisher = fn(&OwnedFd, &str) -> io::Result<Published>;

fn publish_gitignore(dir: &OwnedFd, tmp: &str, publish: Publisher) -> io::Result<Published> {
    let fd = openat(
        dir,
        tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        file_mode(),
    )?;
    let published = fchmod(&fd, file_mode())
        .map_err(io::Error::from)
        .and_then(|()| File::from(fd).write_all(b"*\n"))
        .and_then(|()| publish(dir, tmp));
    let _ = unlinkat(dir, tmp, AtFlags::empty());
    published
}

fn provision_gitignore(dir: &OwnedFd, shown: &Path) -> io::Result<()> {
    provision_gitignore_with(dir, shown, rename_no_replace)
}

fn provision_gitignore_with(dir: &OwnedFd, shown: &Path, publish: Publisher) -> io::Result<()> {
    let gitignore = shown.join(".gitignore");
    match statat(dir, ".gitignore", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => tighten_gitignore(dir, &gitignore)?,
        Err(Errno::NOENT) => {
            let tmp = format!(".gitignore.tmp.{}", uuid::Uuid::new_v4().simple());
            match publish_gitignore(dir, &tmp, publish)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", gitignore.display())))?
            {
                Published::Done => {}
                Published::Exists => tighten_gitignore(dir, &gitignore)?,
            }
        }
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
    match open_dir(dir, false)? {
        Some(dir_fd) => check_leaf_in(&dir_fd, leaf),
        None => Ok(()),
    }
}

pub(super) fn check_leaf_in(dir_fd: &VerifiedDir, leaf: &str) -> io::Result<()> {
    let path = dir_fd.1.join(leaf);
    match statat(&dir_fd.0, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => trusted_leaf(&st, &path),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(os_err(&path, e)),
    }
}

pub(super) fn shown_in(dir_fd: &VerifiedDir) -> &Path {
    &dir_fd.1
}

pub(super) fn recheck_dir(dir_fd: &VerifiedDir) -> io::Result<()> {
    if let Some(chain) = &dir_fd.2 {
        let mut all: Vec<(&OwnedFd, &PathBuf)> = chain.held.iter().map(|(f, p)| (f, p)).collect();
        all.push((&dir_fd.0, &dir_fd.1));
        for pair in all.windows(2) {
            let ((parent, shown), (child, child_shown)) = (pair[0], pair[1]);
            let parent_st = fstat(parent).map_err(|e| os_err(shown, e))?;
            let child_st = fstat(child).map_err(|e| os_err(child_shown, e))?;
            let up = statat(child, "..", AtFlags::empty()).map_err(|e| os_err(child_shown, e))?;
            if !same_entry(&up, &parent_st) {
                return refuse(
                    child_shown,
                    "directory was moved while the request was in flight",
                );
            }
            let name = child_shown.file_name().unwrap_or_default();
            if let Some(why) = replaceable(Meta::of(&parent_st), child_st.st_uid, &who()) {
                return refuse(child_shown, &why.about_edge(shown, name));
            }
        }
        for at in chain.first_state.iter().flat_map(|&first| first..all.len()) {
            let (fd, shown) = all[at];
            trusted_state_dir(fd, shown)?;
        }
        for &at in &chain.state {
            let (fd, shown) = all[at];
            trusted_state_dir(fd, shown)?;
            fchmod(fd, Mode::RWXU).map_err(|e| os_err(shown, e))?;
            provision_gitignore(fd, shown)?;
        }
    }
    trusted_state_dir(&dir_fd.0, &dir_fd.1)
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
    let parent = path.parent().unwrap_or(Path::new(""));
    let requested = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()?.join(parent)
    };
    let dir = open_dir_pinned(parent)?;
    let mut staged = stage_in(Arc::new(dir), leaf)?;
    staged.requested = Some(requested);
    Ok(staged)
}

pub(super) fn stage_in(dir: Arc<VerifiedDir>, leaf: &OsStr) -> io::Result<Staged> {
    let path = dir.1.join(leaf);
    let path = path.as_path();
    let dest_ident = match statat(&dir.0, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            trusted_leaf(&st, path)?;
            Some(st)
        }
        Err(Errno::NOENT) => None,
        Err(e) => return Err(os_err(path, e)),
    };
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
        requested: None,
        sync: File::sync_all,
        unsynced: None,
        dest_ident,
        lost: false,
        dest: leaf.to_os_string(),
        tmp,
        file: Some(File::from(fd)),
        ident: staged,
        done: false,
    })
}

pub(super) struct StagePin {
    dir: Arc<VerifiedDir>,
    requested: Option<PathBuf>,
    dest: OsString,
}

impl StagePin {
    pub(super) fn stage(&self) -> io::Result<Staged> {
        let mut next = stage_in(self.dir.clone(), &self.dest)?;
        next.requested.clone_from(&self.requested);
        Ok(next)
    }
}

impl Staged {
    pub(super) fn commit(self, contents: &[u8]) -> io::Result<()> {
        self.finish(contents, false, false)
    }

    pub(super) fn commit_checked(self, contents: &[u8]) -> io::Result<()> {
        self.finish(contents, false, true)
    }

    pub(super) fn commit_or_keep(self, contents: &[u8]) -> io::Result<()> {
        self.finish(contents, true, true)
    }

    fn finish(mut self, contents: &[u8], keep: bool, named: bool) -> io::Result<()> {
        if let Err(e) = self.write_contents(contents) {
            if keep && self.lost {
                return self.recover_lost(contents, &e);
            }
            return Err(e);
        }
        if let Some(e) = self.unsynced.take() {
            if !keep {
                return Err(e);
            }
            self.done = true;
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "could not sync the value to disk: {e}; {}",
                    self.keep_note()
                ),
            ));
        }
        match self.publish(named) {
            Ok(()) => {
                self.done = true;
                Ok(())
            }
            Err(e) if keep => {
                self.done = true;
                Err(io::Error::new(
                    e.kind(),
                    format!(
                        "could not move the value into place: {e}; {}",
                        self.keep_note()
                    ),
                ))
            }
            Err(e) => Err(e),
        }
    }

    fn recover_lost(mut self, contents: &[u8], cause: &io::Error) -> io::Result<()> {
        recheck_dir(&self.dir)?;
        let mut tmp = self.dest.clone();
        tmp.push(format!(".tmp.{}", uuid::Uuid::new_v4().simple()));
        let fd = openat(
            &self.dir.0,
            &tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            file_mode(),
        )
        .map_err(|e| os_err(&self.shown, e))?;
        fchmod(&fd, file_mode()).map_err(|e| os_err(&self.shown, e))?;
        let mut file = File::from(fd);
        file.write_all(contents)?;
        file.sync_all()?;
        self.ident = fstat(&file).map_err(io::Error::from)?;
        self.tmp = tmp;
        self.done = true;
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the reserved temp file disappeared ({cause}); the value was written to a new private file instead: {}",
                self.keep_note()
            ),
        ))
    }

    fn keep_note(&self) -> String {
        let name = self.tmp.to_string_lossy();
        match self.verified_kept_path() {
            Some(path) => format!(
                "{} holds the value, so move it there yourself and do not commit it to Git",
                path.display()
            ),
            None => format!(
                "the private temp file {name} holds the value but moved with its directory and its location could not be verified; find it, move it there yourself and do not commit it to Git"
            ),
        }
    }

    fn verified_kept_path(&self) -> Option<PathBuf> {
        let original = self.shown.with_file_name(&self.tmp);
        let at_original = statat(rustix::fs::CWD, &original, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|st| same_entry(&st, &self.ident));
        if at_original {
            return Some(original);
        }
        self.recovery_dir().map(|dir| dir.join(&self.tmp))
    }

    fn write_contents(&mut self, contents: &[u8]) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            let staged = fstat(&f).map_err(io::Error::from)?;
            let named_now = match statat(&self.dir.0, &self.tmp, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(e) => {
                    self.lost = e == Errno::NOENT;
                    return Err(io::Error::from(e));
                }
            };
            if !same_entry(&staged, &named_now) {
                self.lost = true;
                return refuse(&self.shown, "staged file was replaced before commit");
            }
            trusted_leaf(&staged, &self.shown)?;
            if staged.st_size != 0 {
                return refuse(&self.shown, "staged file was written to before commit");
            }
            if Mode::from_raw_mode(staged.st_mode) != file_mode() {
                return refuse(&self.shown, "staged file is no longer private (mode 0600)");
            }
            f.write_all(contents)?;
            if let Err(e) = (self.sync)(&f) {
                self.unsynced = Some(e);
                return Ok(());
            }
            let mine = fstat(&f).map_err(io::Error::from)?;
            let named = match statat(&self.dir.0, &self.tmp, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(e) => {
                    self.lost = e == Errno::NOENT;
                    return Err(io::Error::from(e));
                }
            };
            if !same_entry(&mine, &named) {
                self.lost = true;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "staged file was replaced before commit",
                ));
            }
        }
        Ok(())
    }

    fn recovery_dir(&self) -> Option<PathBuf> {
        let dir = moved_to(&self.dir.0)?;
        let here = open_dir(&dir, false).ok()??;
        let held = fstat(&self.dir.0).ok()?;
        let at = fstat(&here.0).ok()?;
        let named = statat(&here.0, &self.tmp, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        (same_entry(&held, &at) && same_entry(&named, &self.ident)).then_some(dir)
    }

    pub(super) fn pin(&self) -> StagePin {
        StagePin {
            dir: self.dir.clone(),
            requested: self.requested.clone(),
            dest: self.dest.clone(),
        }
    }

    fn names_held_dir(&self) -> io::Result<()> {
        let parent = self
            .requested
            .as_deref()
            .or_else(|| self.shown.parent())
            .unwrap_or(Path::new(""));
        let held = fstat(&self.dir.0).map_err(|e| os_err(&self.shown, e))?;
        let named = open_dir(parent, false)?
            .map(|d| fstat(&d.0))
            .transpose()
            .map_err(|e| os_err(&self.shown, e))?;
        if named.is_some_and(|n| same_entry(&n, &held)) {
            return Ok(());
        }
        let now = moved_to(&self.dir.0).map_or_else(
            || "an unknown path".to_string(),
            |p| p.display().to_string(),
        );
        refuse(
            &self.shown,
            &format!("the directory was moved while the request was in flight; it is now at {now}"),
        )
    }

    fn publish(&self, require_named: bool) -> io::Result<()> {
        recheck_dir(&self.dir)?;
        if require_named {
            self.names_held_dir()?;
            let now = statat(&self.dir.0, &self.dest, AtFlags::SYMLINK_NOFOLLOW);
            let unchanged = match (&now, &self.dest_ident) {
                (Err(Errno::NOENT), None) => true,
                (Ok(now), Some(seen)) => same_entry(now, seen),
                _ => false,
            };
            if !unchanged {
                return refuse(&self.shown, "the destination changed after it was staged");
            }
        }
        match statat(&self.dir.0, &self.dest, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => trusted_leaf(&st, &self.shown)?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(os_err(&self.shown, e)),
        }
        renameat(&self.dir.0, &self.tmp, &self.dir.0, &self.dest).map_err(io::Error::from)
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
    match open_dir(dir, false)? {
        Some(dir_fd) => read_regular_in(&dir_fd, leaf),
        None => Ok(None),
    }
}

pub(super) fn read_regular_in(dir_fd: &VerifiedDir, leaf: &str) -> io::Result<Option<Vec<u8>>> {
    let path = dir_fd.1.join(leaf);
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
    .map_err(|e| match e {
        Errno::LOOP => refusal(path, "not a regular file"),
        e => os_err(path, e),
    })
}

pub(super) fn append_line(dir: &Path, leaf: &str, line: &str) -> io::Result<()> {
    append_line_in(&open_dir_creating(dir)?, leaf, line)
}

pub(super) fn append_line_in(dir_fd: &VerifiedDir, leaf: &str, line: &str) -> io::Result<()> {
    let path = dir_fd.1.join(leaf);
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
        .map_err(|_| refusal(&traces, "traces is a symlink or not a directory"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn me(euid: u32) -> Who {
        Who { euid }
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
        let user = me(1000);
        let root = me(0);
        let other = |mode| Why::Other {
            mode,
            sticky: mode & 0o1000 != 0,
        };
        let group = |gid, mode, owner| Why::Group { gid, mode, owner };
        let rows = vec![
            ("root 0755", dir(0, 0, 0o755), 1000, &user, None),
            ("own 0700", dir(1000, 1000, 0o700), 1000, &user, None),
            (
                "other user",
                dir(1001, 1001, 0o755),
                1000,
                &user,
                Some(Why::Owner(1001)),
            ),
            (
                "owned by 65534",
                dir(65534, 65534, 0o755),
                1000,
                &user,
                Some(Why::Owner(65534)),
            ),
            (
                "owned by 65534, euid 0",
                dir(65534, 65534, 0o755),
                0,
                &root,
                Some(Why::Owner(65534)),
            ),
            (
                "world writable",
                dir(0, 0, 0o777),
                1000,
                &user,
                Some(other(0o777)),
            ),
            ("sticky, own child", dir(0, 0, 0o1777), 1000, &user, None),
            ("sticky, root child", dir(0, 0, 0o1777), 0, &user, None),
            (
                "sticky, 65534 child",
                dir(0, 0, 0o1777),
                65534,
                &user,
                Some(other(0o1777)),
            ),
            (
                "sticky, foreign child",
                dir(0, 0, 0o1777),
                1001,
                &user,
                Some(other(0o1777)),
            ),
            (
                "shared group",
                dir(1000, 1002, 0o2775),
                1000,
                &user,
                Some(group(1002, 0o2775, 1000)),
            ),
            (
                "own gid group writable",
                dir(1000, 1000, 0o775),
                1000,
                &user,
                Some(group(1000, 0o775, 1000)),
            ),
            (
                "root-owned group writable",
                dir(0, 0, 0o775),
                1000,
                &user,
                Some(group(0, 0o775, 0)),
            ),
            (
                "sticky group writable, own child",
                dir(1000, 1002, 0o1775),
                1000,
                &user,
                None,
            ),
            (
                "euid 0 under uid 1000 dir",
                dir(1000, 1000, 0o755),
                0,
                &root,
                Some(Why::Owner(1000)),
            ),
            ("euid 0, all root", dir(0, 0, 0o755), 0, &root, None),
            (
                "state dir probe: sticky never exempts",
                dir(1000, 1000, 0o1777),
                NO_CHILD,
                &user,
                Some(other(0o1777)),
            ),
        ];
        for (label, meta, child, who, want) in rows {
            assert_eq!(replaceable(meta, child, who), want, "{label}");
        }
    }

    fn unsupported(dir: &OwnedFd, _tmp: &str) -> io::Result<Published> {
        let _ = dir;
        Err(no_atomic_publish())
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn racing_writer(dir: &OwnedFd, tmp: &str) -> io::Result<Published> {
        let fd = openat(
            dir,
            ".gitignore",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            file_mode(),
        )?;
        File::from(fd).write_all(b"mine\n")?;
        rename_no_replace(dir, tmp)
    }

    fn state_dir() -> (tempfile::TempDir, OwnedFd) {
        let tmp = crate::state_store::private_tempdir();
        let fd = rustix::fs::open(tmp.path(), dir_flags(), Mode::empty()).unwrap();
        (tmp, fd)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn gitignore_without_atomic_publish_errors_and_leaves_nothing() {
        let (tmp, fd) = state_dir();
        let err = provision_gitignore_with(&fd, tmp.path(), unsupported).unwrap_err();
        assert!(
            err.to_string().contains("no atomic no-replace rename"),
            "{err}"
        );
        assert_eq!(names(tmp.path()).len(), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn gitignore_created_while_publishing_keeps_its_rules() {
        let (tmp, fd) = state_dir();
        provision_gitignore_with(&fd, tmp.path(), racing_writer).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "mine\n"
        );
        assert_eq!(names(tmp.path()), vec![".gitignore"]);
    }

    #[test]
    fn existing_gitignore_is_not_republished() {
        let (tmp, fd) = state_dir();
        std::fs::write(tmp.path().join(".gitignore"), "mine\n").unwrap();
        provision_gitignore_with(&fd, tmp.path(), unsupported).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "mine\n"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn inspecting(dir: &OwnedFd, tmp: &str) -> io::Result<Published> {
        assert_eq!(
            statat(dir, ".gitignore", AtFlags::SYMLINK_NOFOLLOW).unwrap_err(),
            Errno::NOENT
        );
        let fd = openat(dir, tmp, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
        let mut body = String::new();
        File::from(fd).read_to_string(&mut body)?;
        assert_eq!(body, "*\n");
        rename_no_replace(dir, tmp)
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn gitignore_is_complete_before_it_is_published() {
        let (tmp, fd) = state_dir();
        provision_gitignore_with(&fd, tmp.path(), inspecting).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(names(tmp.path()), vec![".gitignore"]);
    }

    #[test]
    fn unreadable_state_directory_reports_the_permission_problem() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o300))
            .unwrap();
        let err = open_dir(&state, false).err();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let msg = err.expect("refused").to_string();
        assert!(msg.contains("search permission"), "{msg}");
        assert!(!msg.contains("symlink"), "{msg}");
    }

    #[test]
    fn taskfast_boundary_matches_any_ascii_case() {
        for name in [".taskfast", ".TASKFAST", ".TaskFast"] {
            assert!(is_taskfast(OsStr::new(name)), "{name}");
        }
        for name in [".taskfast2", "taskfast", ".taskfas"] {
            assert!(!is_taskfast(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn uppercase_taskfast_gets_the_state_protections() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join(".TASKFAST");
        let dir = open_dir_creating(&state).unwrap();
        drop(dir);
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_to_string(state.join(".gitignore")).unwrap(),
            "*\n"
        );
    }

    #[test]
    fn open_errors_other_than_path_refusals_keep_their_os_error() {
        let msg = open_failed(Path::new("/x"), OsStr::new("d"), Errno::MFILE).to_string();
        assert!(!msg.contains("symlink"), "{msg}");
        let msg = open_failed(Path::new("/x"), OsStr::new("d"), Errno::LOOP).to_string();
        assert!(msg.contains("symlink"), "{msg}");
    }

    #[test]
    fn unreadable_existing_taskfast_reports_the_permission_problem() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let tmp = crate::state_store::private_tempdir();
        let state = tmp.path().join(".taskfast");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o300))
            .unwrap();
        let err = open_dir(&state, false).err();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let msg = err.expect("refused").to_string();
        assert!(msg.contains("search permission"), "{msg}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn procfs_magic_links_are_refused() {
        let pid = std::process::id();
        let err = open_dir(Path::new(&format!("/proc/{pid}/root/tmp")), false)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("procfs"), "{err}");
    }

    #[test]
    fn a_link_that_changed_since_it_was_seen_is_refused() {
        let tmp = crate::state_store::private_tempdir();
        std::os::unix::fs::symlink("a", tmp.path().join("one")).unwrap();
        std::os::unix::fs::symlink("b", tmp.path().join("two")).unwrap();
        let fd = rustix::fs::open(tmp.path(), dir_flags(), Mode::empty()).unwrap();
        let one = statat(&fd, "one", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let name = OsStr::new("one");
        assert_eq!(
            read_link_pinned(&fd, name, &one, tmp.path()).unwrap(),
            b"a".to_vec()
        );
        let stale = statat(&fd, "two", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let err = read_link_pinned(&fd, name, &stale, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
    }

    #[test]
    fn an_entry_with_the_identity_of_taskfast_is_the_state_dir() {
        let tmp = crate::state_store::private_tempdir();
        std::fs::create_dir(tmp.path().join(".taskfast")).unwrap();
        std::fs::create_dir(tmp.path().join("other")).unwrap();
        let fd = rustix::fs::open(tmp.path(), dir_flags(), Mode::empty()).unwrap();
        let look = |name: &str| statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW);
        let same = look(".taskfast").unwrap();
        assert!(names_the_state_dir(&same, look(".taskfast")));
        assert!(!names_the_state_dir(
            &look("other").unwrap(),
            look(".taskfast")
        ));
        assert!(!names_the_state_dir(&same, look("missing")));
    }

    #[test]
    fn an_existing_temp_name_is_never_unlinked() {
        let (tmp, fd) = state_dir();
        std::fs::write(tmp.path().join("taken"), "theirs").unwrap();
        assert!(publish_gitignore(&fd, "taken", rename_no_replace).is_err());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("taken")).unwrap(),
            "theirs"
        );
    }

    #[test]
    fn a_symlink_entry_with_the_taskfast_identity_is_the_state_dir() {
        let tmp = crate::state_store::private_tempdir();
        std::os::unix::fs::symlink("elsewhere", tmp.path().join(".taskfast")).unwrap();
        let fd = rustix::fs::open(tmp.path(), dir_flags(), Mode::empty()).unwrap();
        let look = |name: &str| statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW);
        assert!(names_the_state_dir(
            &look(".taskfast").unwrap(),
            look(".taskfast")
        ));
        let err = open_dir(&tmp.path().join(".taskfast/x"), false)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("symlink"), "{err}");
    }

    #[test]
    fn a_replaced_working_directory_is_refused() {
        let tmp = crate::state_store::private_tempdir();
        let proj = tmp.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        std::fs::set_permissions(&proj, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let held = || rustix::fs::open(&proj, dir_flags(), Mode::empty()).unwrap();
        assert!(walk_dir(
            Path::new("state"),
            true,
            false,
            Some((held(), proj.clone()))
        )
        .is_ok());
        let old = held();
        std::fs::rename(&proj, tmp.path().join("proj.old")).unwrap();
        std::fs::create_dir(&proj).unwrap();
        std::fs::set_permissions(&proj, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let err = walk_dir(Path::new("state"), true, false, Some((old, proj.clone())))
            .err()
            .expect("refused");
        assert!(err.to_string().contains("working directory"), "{err}");
        assert!(!proj.join("state").exists());
    }

    #[test]
    fn a_vacated_working_directory_is_not_recreated() {
        let tmp = crate::state_store::private_tempdir();
        let proj = tmp.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        std::fs::set_permissions(&proj, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let held = rustix::fs::open(&proj, dir_flags(), Mode::empty()).unwrap();
        std::fs::rename(&proj, tmp.path().join("proj.old")).unwrap();
        let err = walk_dir(Path::new("state"), true, false, Some((held, proj.clone())))
            .err()
            .expect("refused");
        assert!(err.to_string().contains("working directory"), "{err}");
        assert!(!proj.exists());
    }

    #[test]
    fn strict_reads_report_a_dangling_symlink_target_but_not_an_absent_directory() {
        let tmp = crate::state_store::private_tempdir();
        std::os::unix::fs::symlink("missing/.taskfast", tmp.path().join("alias")).unwrap();
        let err = open_dir(&tmp.path().join("alias"), false)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("dangling"), "{err}");
        assert!(open_dir(&tmp.path().join("absent/.taskfast"), false)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_failed_sync_keeps_the_one_time_value_and_says_so() {
        let tmp = crate::state_store::private_tempdir();
        let dest = tmp.path().join("hook.secret");
        let mut staged = stage(&dest).unwrap();
        staged.sync = |_| Err(io::Error::other("no space left"));
        let err = staged.commit_or_keep(b"whsec").unwrap_err().to_string();
        assert!(err.contains("could not sync"), "{err}");
        let canonical = std::fs::canonicalize(tmp.path()).unwrap();
        assert!(
            err.contains(&format!("{}/hook.secret.tmp.", canonical.display())),
            "{err}"
        );
        let kept: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "whsec");
        assert!(!dest.exists());

        let mut plain = stage(&tmp.path().join("cursor")).unwrap();
        plain.sync = |_| Err(io::Error::other("no space left"));
        assert!(plain.commit(b"c").is_err());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    thread_local! {
        static REMOVE_DURING_SYNC: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    fn remove_then_sync(f: &File) -> io::Result<()> {
        REMOVE_DURING_SYNC.with(|p| std::fs::remove_file(p.borrow().as_ref().unwrap()))?;
        f.sync_all()
    }

    #[test]
    fn a_reservation_lost_during_sync_is_recovered_like_one_lost_before() {
        let tmp = crate::state_store::private_tempdir();
        let dest = tmp.path().join("hook.secret");
        let mut staged = stage(&dest).unwrap();
        let temp = std::fs::read_dir(tmp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        REMOVE_DURING_SYNC.with(|p| *p.borrow_mut() = Some(temp));
        staged.sync = remove_then_sync;

        let err = staged.commit_or_keep(b"whsec").unwrap_err().to_string();

        assert!(err.contains("disappeared"), "{err}");
        let kept: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "whsec");
        assert!(!dest.exists());
    }
}
