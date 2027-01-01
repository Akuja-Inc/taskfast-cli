// SPDX-License-Identifier: MIT
//! Encrypted wallet persistence.
//!
//! Default: Web3 Secret Storage v3 JSON (Foundry/Geth/MetaMask-interoperable),
//! resolved under `$XDG_DATA_HOME/taskfast/wallets/` so a wallet generated here
//! can be imported by `cast wallet import` without conversion.
//!
//! This module owns two concerns and nothing else:
//!
//! 1. Path resolution — XDG-compliant directory layout with `0700` perms on
//!    the containing dir and `0600` perms on the keyfile.
//! 2. Encrypt/decrypt — saving encrypts in memory (scrypt+AES-128-CTR, the
//!    `eth-keystore` v3 layout) and writes through the open wallet folder;
//!    loading is a thin wrapper around `PrivateKeySigner::decrypt_keystore`.
//!
//! # Future: OS keychain
//!
//! `KeySource::Keychain` is reserved but not yet implemented. When it lands,
//! it'll go behind a `keyring` cargo feature so the default build has no
//! dbus/secret-service transitive deps. CLI sandboxes that need portable
//! persistence should use the file backend; keychain support is targeted at
//! interactive dev boxes.

use std::fs;
use std::path::{Path, PathBuf};

use alloy_primitives::Address;
use alloy_signer_local::PrivateKeySigner;
use thiserror::Error as ThisError;

/// Where a wallet private key is (or will be) stored.
///
/// Kept as an enum rather than a boolean flag so the CLI's `--keystore` /
/// `--keychain` flags can desugar into a discriminated choice that the
/// lower layers (and tests) can match on. Adding a `Keychain` variant
/// later is additive: existing `File` users keep working.
#[derive(Debug, Clone)]
pub enum KeySource {
    /// Encrypted JSON v3 at an explicit path (or resolved via
    /// [`default_keyfile_path`]).
    File { path: PathBuf },
    // Keychain { service: String, account: String } — deferred behind a
    // future `keyring` cargo feature; see module docs.
}

#[derive(Debug, ThisError)]
pub enum KeystoreError {
    #[error("home directory not found; set $HOME or $XDG_DATA_HOME")]
    HomeNotFound,
    #[error("failed to create keystore dir {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("keystore file not found: {0}")]
    NotFound(PathBuf),
    #[error(
        "keystore path {0} has no directory part; the CLI makes the keystore's directory \
         private, so use a dedicated private directory, such as keys/{0}"
    )]
    BareFileName(PathBuf),
    #[error("a file already exists at {0}; a keystore is never replaced")]
    Exists(PathBuf),
    #[error("signer/keystore error: {0}")]
    Signer(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Returns `$XDG_DATA_HOME/taskfast/wallets`, falling back to
/// `$HOME/.local/share/taskfast/wallets` when XDG is unset.
///
/// Creates nothing: [`save_signer`] creates the directories, syncs their
/// parents, and tightens perms to `0700` on unix. Keystore files are written
/// `0600` by [`save_signer`].
pub fn default_keystore_dir() -> Result<PathBuf, KeystoreError> {
    let base = match std::env::var("XDG_DATA_HOME") {
        Ok(xdg) if !xdg.is_empty() => PathBuf::from(xdg),
        _ => home_fallback()?,
    };
    Ok(base.join("taskfast").join("wallets"))
}

fn home_fallback() -> Result<PathBuf, KeystoreError> {
    // XDG spec §4: when $XDG_DATA_HOME is unset/empty, default to
    // $HOME/.local/share.
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(|home| PathBuf::from(home).join(".local").join("share"))
        .ok_or(KeystoreError::HomeNotFound)
}

struct Dir {
    #[cfg(unix)]
    file: fs::File,
    path: PathBuf,
}

impl Dir {
    fn sync(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        self.file.sync_all()?;
        Ok(())
    }

    fn still_named_by_path(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match (fs::metadata(&self.path), self.file.metadata()) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                _ => false,
            }
        }
        #[cfg(not(unix))]
        true
    }

    fn create_private(&self, name: &str) -> std::io::Result<fs::File> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let fd = rustix::fs::openat(
                &self.file,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?;
            Ok(fs::File::from(fd))
        }
        #[cfg(not(unix))]
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    fn link(&self, from: &str, to: &str) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            Ok(rustix::fs::linkat(
                &self.file,
                from,
                &self.file,
                to,
                rustix::fs::AtFlags::empty(),
            )?)
        }
        #[cfg(not(unix))]
        fs::hard_link(self.path.join(from), self.path.join(to))
    }

    fn unlink(&self, name: &str) -> std::io::Result<()> {
        #[cfg(test)]
        if tests::FAIL_UNLINK.with(std::cell::Cell::get) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(unix)]
        {
            Ok(rustix::fs::unlinkat(
                &self.file,
                name,
                rustix::fs::AtFlags::empty(),
            )?)
        }
        #[cfg(not(unix))]
        fs::remove_file(self.path.join(name))
    }
}

struct Created {
    #[cfg_attr(not(test), allow(dead_code))]
    parent_path: PathBuf,
    #[cfg(unix)]
    parent: fs::File,
}

impl Created {
    fn sync(&self) -> std::io::Result<()> {
        #[cfg(test)]
        tests::SYNCED.with(|v| v.borrow_mut().push(self.parent_path.clone()));
        #[cfg(unix)]
        {
            #[cfg(test)]
            {
                use std::os::unix::fs::MetadataExt;
                tests::SYNCED_INO
                    .with(|v| v.borrow_mut().push(self.parent.metadata().unwrap().ino()));
            }
            self.parent.sync_all()?;
        }
        Ok(())
    }
}

/// Creates `dir` and opens it, returning the directories that were created
/// with a handle on each one's parent, outermost first.
#[cfg(unix)]
fn ensure_dir(dir: &Path) -> Result<(Vec<Created>, Dir), KeystoreError> {
    use rustix::fs::{fchmod, mkdirat, openat, Mode, OFlags};
    use rustix::io::Errno;
    use std::path::Component;
    let fail = |e: Errno| KeystoreError::CreateDir {
        path: dir.to_path_buf(),
        source: e.into(),
    };
    let names: Vec<&std::ffi::OsStr> = dir
        .components()
        .filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir))
        .map(Component::as_os_str)
        .collect();
    let open = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut cur = fs::File::open("/")?;
    let mut cur_path = PathBuf::from("/");
    let mut created = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let leaf = i + 1 == names.len();
        let next = match openat(&cur, *name, open, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                step("before_mkdir");
                let made = Mode::from_raw_mode(if leaf { 0o700 } else { 0o777 });
                match mkdirat(&cur, *name, made) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(fail(e)),
                }
                created.push(Created {
                    parent_path: cur_path.clone(),
                    parent: cur.try_clone()?,
                });
                step("after_mkdir");
                openat(&cur, *name, open | OFlags::NOFOLLOW, Mode::empty()).map_err(fail)?
            }
            Err(Errno::ACCESS) if leaf => {
                return Err(KeystoreError::CreateDir {
                    path: dir.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                        "the folder cannot be opened; as its owner run `chmod 700 {}` and retry",
                        dir.display()
                    ),
                    ),
                })
            }
            Err(e) => return Err(fail(e)),
        };
        if leaf {
            fchmod(&next, Mode::from_raw_mode(0o700)).map_err(fail)?;
        }
        cur = fs::File::from(next);
        cur_path.push(name);
    }
    Ok((
        created,
        Dir {
            file: cur,
            path: dir.to_path_buf(),
        },
    ))
}

#[cfg(not(unix))]
fn ensure_dir(dir: &Path) -> Result<(Vec<Created>, Dir), KeystoreError> {
    let mut made: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|a| !a.as_os_str().is_empty() && !a.exists())
        .map(Path::to_path_buf)
        .collect();
    made.reverse();
    fs::create_dir_all(dir).map_err(|source| KeystoreError::CreateDir {
        path: dir.to_path_buf(),
        source,
    })?;
    let created = made
        .iter()
        .filter_map(|m| m.parent())
        .map(|p| Created {
            parent_path: p.to_path_buf(),
        })
        .collect();
    Ok((
        created,
        Dir {
            path: dir.to_path_buf(),
        },
    ))
}

/// Canonical filename for a wallet keyed by its address: lowercase hex,
/// no `0x` prefix, `.json` suffix. Matches the shape `cast wallet import`
/// produces when given `--keystore-dir` without an explicit name.
pub fn default_keyfile_name(address: Address) -> String {
    let hex = hex::encode(address.as_slice());
    format!("{hex}.json")
}

/// Resolves the default keyfile path for a given address under the default
/// keystore dir.
pub fn default_keyfile_path(address: Address) -> Result<PathBuf, KeystoreError> {
    Ok(default_keystore_dir()?.join(default_keyfile_name(address)))
}

/// Encrypts `signer` with `password` and writes it to `path`, creating parent
/// directories as needed. Never replaces anything: an existing entry at the
/// path, a symlink included, fails with [`KeystoreError::Exists`].
///
/// The ciphertext is written to a private temporary file beside `path` and
/// published with a hard link, so a failed save removes only its own
/// temporary file. On unix the file is `0600`. Returns the absolute path
/// actually written.
pub fn save_signer(
    signer: &PrivateKeySigner,
    path: &Path,
    password: &str,
) -> Result<PathBuf, KeystoreError> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| KeystoreError::NotFound(path.to_path_buf()))?;
    if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return Err(KeystoreError::BareFileName(path.to_path_buf()));
    }
    let path: &Path = &std::path::absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| KeystoreError::NotFound(path.to_path_buf()))?;
    if parent.parent().is_none() {
        return Err(std::io::Error::other(format!(
            "keystore path {} is directly under the filesystem root; use a dedicated folder \
             for the keystore",
            path.display()
        ))
        .into());
    }
    let (created, dir) = ensure_dir(parent)?;
    step("after_dir_open");

    let written = parent.join(file_name);
    let temp_name = format!(".tmp.{}", uuid::Uuid::new_v4().simple());
    let file = dir.create_private(&temp_name)?;

    let staged = owner_only(&file)
        .and_then(|()| {
            step("before_write");
            write_keystore(signer, &file, password)
        })
        .and_then(|()| sync_to_disk(&file, &dir, &created))
        .and_then(|()| {
            if dir.still_named_by_path() {
                Ok(())
            } else {
                Err(folder_changed("the wallet folder changed during the save"))
            }
        })
        .and_then(|()| {
            dir.link(&temp_name, file_name).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    KeystoreError::Exists(written.clone())
                } else {
                    e.into()
                }
            })
        });
    step("before_unlink");
    match dir.unlink(&temp_name) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let earlier = staged
                .err()
                .map(|s| format!(" (save error: {s})"))
                .unwrap_or_default();
            return Err(std::io::Error::other(format!(
                "could not remove the temporary encrypted copy {temp_name} ({e}){earlier}; it \
                 may remain in the folder that was opened at the start of this save, which may \
                 no longer be the folder the path names; the wallet was not registered. Rerun \
                 init with a new --keystore-path"
            ))
            .into());
        }
    }
    staged?;
    match (
        sync_to_disk(&file, &dir, &created),
        names_file(&written, &file),
    ) {
        (Ok(()), true) => Ok(written),
        (Ok(()), false) => Err(folder_changed(
            "the wallet folder changed during the save, so the saved keystore could not be \
             identified",
        )),
        (Err(KeystoreError::Io(source)), named) => {
            let located = if named {
                format!("keystore written to {}", written.display())
            } else {
                "the saved keystore could not be identified because the wallet folder changed"
                    .to_owned()
            };
            Err(std::io::Error::other(format!(
                "{located}, but not confirmed durable ({source}); the wallet was not registered. \
                 Check the wallet folder, then rerun init with a new --keystore-path"
            ))
            .into())
        }
        (Err(e), _) => Err(e),
    }
}

fn folder_changed(what: &str) -> KeystoreError {
    std::io::Error::other(format!(
        "{what}; no path is named and none should be deleted on this message's advice; the \
         wallet was not registered. Check the wallet folder, then rerun init with a new \
         --keystore-path"
    ))
    .into()
}

#[cfg(test)]
fn step(name: &str) {
    let hook = tests::HOOKS.with(|h| {
        let mut h = h.borrow_mut();
        let at = h.iter().position(|(n, _)| *n == name)?;
        Some(h.remove(at).1)
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(not(test))]
fn step(_: &str) {}

fn names_file(path: &Path, file: &fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(path), file.metadata()) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, file);
        true
    }
}

fn owner_only(file: &fs::File) -> Result<(), KeystoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

fn write_keystore(
    signer: &PrivateKeySigner,
    mut file: &fs::File,
    password: &str,
) -> Result<(), KeystoreError> {
    use std::io::Write;
    let json = encrypt_v3(signer.to_bytes().as_slice(), password.as_bytes())?;
    file.write_all(&json)?;
    Ok(())
}

fn encrypt_v3(pk: &[u8], password: &[u8]) -> Result<Vec<u8>, KeystoreError> {
    use aes::cipher::{KeyIvInit, StreamCipher};
    use rand::RngCore;
    let fail = |e: &dyn std::fmt::Display| KeystoreError::Signer(e.to_string());
    let mut rng = rand::thread_rng();
    let (mut salt, mut iv, mut key) = ([0u8; 32], [0u8; 16], [0u8; 32]);
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut iv);
    let params = scrypt::Params::new(13, 8, 1).map_err(|e| fail(&e))?;
    scrypt::scrypt(password, &salt, &params, &mut key).map_err(|e| fail(&e))?;
    let mut ciphertext = pk.to_vec();
    let (enc_key, mac_key) = key.split_at(16);
    let enc_key: [u8; 16] = enc_key.try_into().expect("split_at(16) of 32 bytes");
    ctr::Ctr128BE::<aes::Aes128>::new((&enc_key).into(), (&iv).into())
        .apply_keystream(&mut ciphertext);
    let mac = alloy_primitives::keccak256([mac_key, &ciphertext[..]].concat());
    serde_json::to_vec(&serde_json::json!({
        "crypto": {
            "cipher": "aes-128-ctr",
            "cipherparams": { "iv": hex::encode(iv) },
            "ciphertext": hex::encode(&ciphertext),
            "kdf": "scrypt",
            "kdfparams": { "dklen": 32, "n": 8192, "p": 1, "r": 8, "salt": hex::encode(salt) },
            "mac": hex::encode(mac),
        },
        "id": uuid::Uuid::new_v4().to_string(),
        "version": 3,
    }))
    .map_err(|e| fail(&e))
}

/// The caller registers the wallet's address with the server right after
/// this returns, so the key file and its directory entry must be durable
/// first: a crash after the registration must not lose the only copy.
fn sync_to_disk(file: &fs::File, dir: &Dir, created: &[Created]) -> Result<(), KeystoreError> {
    #[cfg(test)]
    {
        if let Some(hook) = tests::ON_SYNC.with(|h| h.borrow_mut().pop_front()) {
            hook();
        }
        if tests::FAIL_SYNC.with(std::cell::Cell::get) {
            if tests::SKIP_SYNCS.with(std::cell::Cell::get) == 0 {
                return Err(std::io::Error::other("injected sync failure").into());
            }
            tests::SKIP_SYNCS.with(|c| c.set(c.get() - 1));
        }
    }
    file.sync_all()?;
    #[cfg(test)]
    tests::SYNCED.with(|v| v.borrow_mut().push(dir.path.clone()));
    dir.sync()?;
    for made in created {
        made.sync()?;
    }
    Ok(())
}

/// Generates a fresh random signer, encrypts it, writes it to the default
/// path for its address, and returns `(signer, path)`. The most common init
/// flow: `taskfast init --generate-wallet`.
pub fn generate_and_save(password: &str) -> Result<(PrivateKeySigner, PathBuf), KeystoreError> {
    let signer = PrivateKeySigner::random();
    let path = default_keyfile_path(signer.address())?;
    save_signer(&signer, &path, password)?;
    Ok((signer, path))
}

/// True when `mode`'s group/other bits are set — i.e. the file is readable
/// (or writable) by anyone but the owner. `0o600` and `0o400` are tight;
/// `0o640`/`0o664`/`0o644` are not.
#[cfg(unix)]
fn mode_is_too_open(mode: u32) -> bool {
    mode & 0o077 != 0
}

/// Decrypts the keystore at `path` with `password` and returns the signer.
///
/// On unix, warns (does not repair — a read shouldn't silently mutate file
/// modes) when the keystore is group/world-accessible, so a leak written by
/// an older build or another tool is surfaced rather than ignored (gh#78).
pub fn load_signer(path: &Path, password: &str) -> Result<PrivateKeySigner, KeystoreError> {
    if !path.exists() {
        return Err(KeystoreError::NotFound(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode_is_too_open(mode) {
            tracing::warn!(
                keystore = %path.display(),
                mode = format!("{mode:o}"),
                "keystore is group/world-accessible (expected 0600) — \
                 run `chmod 600` on it; it holds your encrypted private key"
            );
        }
    }
    PrivateKeySigner::decrypt_keystore(path, password)
        .map_err(|e| KeystoreError::Signer(e.to_string()))
}

/// Load a signer by [`KeySource`] — dispatches to the file backend today.
/// Keychain support will slot in here under a cargo feature.
pub fn load(source: &KeySource, password: &str) -> Result<PrivateKeySigner, KeystoreError> {
    match source {
        KeySource::File { path } => load_signer(path, password),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    type Hook = (&'static str, Box<dyn FnOnce()>);

    thread_local! {
        pub(super) static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
        pub(super) static ON_SYNC: std::cell::RefCell<std::collections::VecDeque<Box<dyn FnOnce()>>> = std::cell::RefCell::new(std::collections::VecDeque::new());
        pub(super) static SYNCED_INO: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
        pub(super) static SKIP_SYNCS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        pub(super) static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(super) static FAIL_UNLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(super) static HOOKS: std::cell::RefCell<Vec<Hook>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[cfg(unix)]
    struct Switched {
        _tmp: TempDir,
        first: PathBuf,
        second: PathBuf,
        link: PathBuf,
        ran: std::rc::Rc<std::cell::Cell<bool>>,
    }

    #[cfg(unix)]
    impl Switched {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
            fs::create_dir(&first).unwrap();
            fs::create_dir(&second).unwrap();
            fs::write(second.join("k.json"), b"other").unwrap();
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&first, &link).unwrap();
            Self {
                _tmp: tmp,
                first,
                second,
                link,
                ran: std::rc::Rc::default(),
            }
        }

        fn swap(&self) -> Box<dyn FnOnce()> {
            let (link, second, ran) = (self.link.clone(), self.second.clone(), self.ran.clone());
            Box::new(move || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&second, &link).unwrap();
                ran.set(true);
            })
        }

        fn save(&self) -> Result<PathBuf, KeystoreError> {
            save_signer(&PrivateKeySigner::random(), &self.link.join("k.json"), "pw")
        }
    }

    #[cfg(unix)]
    fn swap_at(step: &'static str) {
        let w = Switched::new();
        HOOKS.with(|h| h.borrow_mut().push((step, w.swap())));
        let res = w.save();
        assert!(w.ran.get(), "the swap hook never ran");
        assert!(res.is_err(), "{res:?}");
        assert_eq!(dir_names(&w.first), Vec::<String>::new());
        assert_eq!(fs::read(w.second.join("k.json")).unwrap(), b"other");
        assert_eq!(dir_names(&w.second), ["k.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_switch_before_the_temp_file_is_created_fails_and_leaves_no_encrypted_copy() {
        swap_at("after_dir_open");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_switch_before_the_key_is_written_fails_and_leaves_no_encrypted_copy() {
        swap_at("before_write");
    }

    #[cfg(unix)]
    #[test]
    fn a_new_folder_is_synced_through_the_folder_that_holds_it_even_if_an_ancestor_is_switched() {
        let w = Switched::new();
        HOOKS.with(|h| h.borrow_mut().push(("after_mkdir", w.swap())));
        SYNCED_INO.with(|v| v.borrow_mut().clear());
        let res = save_signer(
            &PrivateKeySigner::random(),
            &w.link.join("new").join("k.json"),
            "pw",
        );
        assert!(w.ran.get(), "the swap hook never ran");
        assert!(res.is_err(), "{res:?}");
        let held = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&w.first).unwrap());
        assert!(SYNCED_INO.with(|v| v.borrow().contains(&held)));
    }

    #[cfg(unix)]
    #[test]
    fn an_unopenable_or_non_directory_wallet_folder_is_refused_and_no_mode_changes() {
        use std::os::unix::fs::PermissionsExt;
        struct Unlock<'a>(&'a Path);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
            }
        }
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = TempDir::new().unwrap();
        let (dir, file) = (tmp.path().join("keys"), tmp.path().join("file"));
        fs::create_dir(&dir).unwrap();
        let _unlock = Unlock(&dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        fs::write(&file, b"file").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let unopenable = fs::read_dir(&dir).is_err();
        let not_dir = save_signer(&PrivateKeySigner::random(), &file.join("k.json"), "pw");
        let res = save_signer(&PrivateKeySigner::random(), &dir.join("k.json"), "pw");
        assert!(not_dir.is_err(), "{not_dir:?}");
        assert_eq!(mode(&file), 0o644);
        if unopenable {
            let err = res.expect_err("a 0300 folder cannot be opened").to_string();
            assert!(err.contains("chmod 700"), "{err}");
            assert_eq!(mode(&dir), 0o300);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_created_by_another_save_in_the_meantime_is_used_and_its_parent_synced() {
        let tmp = TempDir::new().unwrap();
        let made = tmp.path().join("a");
        let hook = made.clone();
        HOOKS.with(|h| {
            h.borrow_mut().push((
                "before_mkdir",
                Box::new(move || fs::create_dir(&hook).unwrap()),
            ))
        });
        SYNCED_INO.with(|v| v.borrow_mut().clear());
        save_signer(&PrivateKeySigner::random(), &made.join("k.json"), "pw").unwrap();
        let parent = std::os::unix::fs::MetadataExt::ino(&fs::metadata(tmp.path()).unwrap());
        assert!(SYNCED_INO.with(|v| v.borrow().contains(&parent)));
    }

    #[cfg(unix)]
    #[test]
    fn a_keystore_directly_under_the_filesystem_root_is_refused() {
        let res = save_signer(&PrivateKeySigner::random(), Path::new("/k389.json"), "pw");
        let err = res
            .expect_err("the root is not a wallet folder")
            .to_string();
        assert!(err.contains("dedicated folder"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_switch_after_the_link_fails_the_save() {
        let w = Switched::new();
        ON_SYNC.with(|h| {
            let mut q = h.borrow_mut();
            q.push_back(Box::new(|| {}));
            q.push_back(w.swap());
        });
        let err = w
            .save()
            .expect_err("the requested path no longer names the saved key");
        assert!(err.to_string().contains("not registered"), "{err}");
    }

    #[test]
    fn a_temp_removal_error_fails_the_save_but_an_already_removed_temp_does_not() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("k.json");
        FAIL_UNLINK.with(|f| f.set(true));
        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");
        FAIL_UNLINK.with(|f| f.set(false));
        let err = res.expect_err("the temp copy could not be removed");
        assert!(err.to_string().contains("not registered"), "{err}");
        assert!(err.to_string().contains(".tmp."), "{err}");
        assert!(
            !err.to_string().contains(dir.path().to_str().unwrap()),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("may remain in the folder that was opened"),
            "{err}"
        );
        assert!(!err.to_string().contains("delete"), "{err}");

        let dir = TempDir::new().unwrap();
        let (path, root) = (dir.path().join("k.json"), dir.path().to_path_buf());
        HOOKS.with(|h| {
            h.borrow_mut().push((
                "before_unlink",
                Box::new(move || {
                    for n in dir_names(&root)
                        .into_iter()
                        .filter(|n| n.starts_with(".tmp."))
                    {
                        fs::remove_file(root.join(n)).unwrap();
                    }
                }),
            ))
        });
        save_signer(&PrivateKeySigner::random(), &path, "pw").unwrap();
    }

    #[test]
    fn the_parent_of_every_created_directory_is_synced_before_save_returns() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a").join("b").join("k.json");
        SYNCED.with(|v| v.borrow_mut().clear());
        save_signer(&PrivateKeySigner::random(), &path, "pw").unwrap();
        let synced = SYNCED.with(|v| v.borrow().clone());
        let root = std::path::absolute(tmp.path()).unwrap();
        for dir in [&root, &root.join("a"), &root.join("a").join("b")] {
            assert!(synced.contains(dir), "{dir:?} not in {synced:?}");
        }
    }

    #[test]
    fn a_relative_keystore_path_is_saved_and_returned_absolute() {
        let tmp = TempDir::new_in(".").unwrap();
        let rel = Path::new(tmp.path().file_name().unwrap()).join("agent keys/k.json");
        assert!(rel.is_relative());
        let written = save_signer(&PrivateKeySigner::random(), &rel, "pw").unwrap();
        assert!(written.is_absolute(), "{written:?}");
        assert_eq!(written, std::path::absolute(&rel).unwrap());
        assert!(written.exists());
    }

    #[test]
    fn the_default_path_is_created_by_the_save_and_every_new_parent_is_synced() {
        let data = TempDir::new().unwrap();
        std::env::set_var("XDG_DATA_HOME", data.path());
        let signer = PrivateKeySigner::random();
        let path = default_keyfile_path(signer.address()).unwrap();
        assert!(
            !data.path().join("taskfast").exists(),
            "resolving creates nothing"
        );
        SYNCED.with(|v| v.borrow_mut().clear());
        save_signer(&signer, &path, "pw").unwrap();
        std::env::remove_var("XDG_DATA_HOME");
        let synced = SYNCED.with(|v| v.borrow().clone());
        let root = std::path::absolute(data.path()).unwrap();
        for dir in [
            &root,
            &root.join("taskfast"),
            &root.join("taskfast/wallets"),
        ] {
            assert!(synced.contains(dir), "{dir:?} not in {synced:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bare_file_name_is_refused_and_the_working_directory_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let cwd = std::env::current_dir().unwrap();
        let before = fs::metadata(&cwd).unwrap().permissions().mode() & 0o777;
        let name = format!("bare-{}.json", std::process::id());
        let res = save_signer(&PrivateKeySigner::random(), Path::new(&name), "pw");
        let after = fs::metadata(&cwd).unwrap().permissions().mode() & 0o777;
        if after != before {
            fs::set_permissions(&cwd, fs::Permissions::from_mode(before)).unwrap();
            let _ = fs::remove_file(cwd.join(&name));
        }
        let err = res
            .expect_err("a bare file name has no directory part")
            .to_string();
        assert!(err.contains("dedicated private directory"), "{err}");
        assert_eq!(after, before, "the working directory mode changed");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_with_no_file_name_fails_and_changes_no_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("team").join("project");
        fs::create_dir_all(&project).unwrap();
        fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();
        let res = save_signer(&PrivateKeySigner::random(), &project.join(".."), "pw");
        assert!(matches!(res, Err(KeystoreError::NotFound(_))), "{res:?}");
        let mode = fs::metadata(&project).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn a_failed_sync_fails_the_save_so_the_wallet_is_not_registered() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("k.json");
        FAIL_SYNC.with(|f| f.set(true));
        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");
        FAIL_SYNC.with(|f| f.set(false));
        assert!(matches!(res, Err(KeystoreError::Io(_))), "{res:?}");
        assert!(!path.exists());
        assert_eq!(dir_names(dir.path()), Vec::<String>::new());
        assert!(save_signer(&PrivateKeySigner::random(), &path, "pw").is_ok());
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn a_redirected_parent_never_costs_the_keystore_in_the_other_directory() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let other = second.join("k.json");
        fs::write(&other, b"other").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o400)).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let swap = {
            let (link, second) = (link.clone(), second.clone());
            move || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&second, &link).unwrap();
            }
        };
        ON_SYNC.with(|h| h.borrow_mut().push_back(Box::new(swap)));
        let res = save_signer(&PrivateKeySigner::random(), &link.join("k.json"), "pw");
        assert!(res.is_err(), "{res:?}");
        assert_eq!(fs::read(&other).unwrap(), b"other");
        assert_eq!(dir_names(&second), ["k.json"]);
        assert_eq!(dir_names(&first), Vec::<String>::new());
    }

    #[test]
    fn a_successful_save_leaves_only_the_final_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("k.json");
        save_signer(&PrivateKeySigner::random(), &path, "pw").unwrap();
        assert_eq!(dir_names(dir.path()), ["k.json"]);
    }

    #[test]
    fn a_250_byte_file_name_is_saved() {
        let dir = TempDir::new().unwrap();
        let name = format!("{}.json", "a".repeat(245));
        assert_eq!(name.len(), 250);
        let path = dir.path().join(&name);
        save_signer(&PrivateKeySigner::random(), &path, "pw").unwrap();
        assert_eq!(dir_names(dir.path()), [name]);
    }

    #[test]
    fn a_sync_failure_after_the_link_names_the_kept_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("k.json");
        SKIP_SYNCS.with(|c| c.set(1));
        FAIL_SYNC.with(|f| f.set(true));
        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");
        FAIL_SYNC.with(|f| f.set(false));
        SKIP_SYNCS.with(|c| c.set(0));
        let err = res.expect_err("sync fails after the link");
        assert!(matches!(err, KeystoreError::Io(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("not confirmed durable"), "{msg}");
        assert!(msg.contains("not registered"), "{msg}");
        assert!(msg.contains(path.to_str().unwrap()), "{msg}");
        assert!(!msg.contains("remove"), "{msg}");
        assert_eq!(dir_names(dir.path()), ["k.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_sync_failure_after_a_folder_switch_names_no_path_and_advises_no_deletion() {
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(second.join("k.json"), b"other").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let swap = {
            let (link, second) = (link.clone(), second.clone());
            move || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&second, &link).unwrap();
            }
        };
        ON_SYNC.with(|h| {
            let mut q = h.borrow_mut();
            q.push_back(Box::new(|| {}));
            q.push_back(Box::new(swap));
        });
        SKIP_SYNCS.with(|c| c.set(1));
        FAIL_SYNC.with(|f| f.set(true));
        let res = save_signer(&PrivateKeySigner::random(), &link.join("k.json"), "pw");
        FAIL_SYNC.with(|f| f.set(false));
        SKIP_SYNCS.with(|c| c.set(0));
        let err = res.expect_err("sync fails after the link");
        assert!(matches!(err, KeystoreError::Io(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("could not be identified"), "{msg}");
        assert!(msg.contains("not registered"), "{msg}");
        assert!(!msg.contains(link.to_str().unwrap()), "{msg}");
        assert!(!msg.contains("remove"), "{msg}");
        assert_eq!(fs::read(second.join("k.json")).unwrap(), b"other");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_keystore_at_the_final_path_is_never_replaced() {
        let dir = TempDir::new().unwrap();
        let other = dir.path().join("other.json");
        let path = dir.path().join("k.json");
        fs::write(&other, b"other").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");
        assert!(matches!(res, Err(KeystoreError::Exists(_))), "{res:?}");
        assert_eq!(fs::read(&other).unwrap(), b"other");
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(dir_names(dir.path()), ["k.json", "other.json"]);
    }

    #[test]
    fn default_keyfile_name_is_lowercase_hex_without_prefix() {
        // Deterministic check: bytes 0x01..0x14 → "0102..14.json".
        let mut bytes = [0u8; 20];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        let addr = Address::from(bytes);
        let name = default_keyfile_name(addr);
        assert_eq!(name, "0102030405060708090a0b0c0d0e0f1011121314.json");
    }

    #[test]
    fn save_then_load_roundtrips_signer() {
        let tmp = TempDir::new().unwrap();
        let signer = PrivateKeySigner::random();
        let expected = signer.address();

        let path = tmp.path().join("wallet.json");
        save_signer(&signer, &path, "s3kret").expect("save");
        assert!(path.exists(), "keystore file must exist after save");

        let loaded = load_signer(&path, "s3kret").expect("load");
        assert_eq!(loaded.address(), expected);
    }

    /// Rule: Web3 Secret Storage v3 (scrypt + aes-128-ctr). A keystore written
    /// before the aes/ctr/scrypt major bumps (fixture from the pre-bump `encrypt_v3`, key 0x11 repeated)
    /// must still open and yield the same key.
    #[test]
    fn fixed_v3_scrypt_fixture_still_decrypts() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("fixture.json");
        fs::write(
            &path,
            r#"{"crypto":{"cipher":"aes-128-ctr","cipherparams":{"iv":"5f465a87ce0fda1e98517a5ed57ec22a"},"ciphertext":"2afdc0c451b56d3cb0edda0988546c8e589f0ce82b72556246b5e24b5d7b77c2","kdf":"scrypt","kdfparams":{"dklen":32,"n":8192,"p":1,"r":8,"salt":"14b784ac442738926827692e31317579727e0da88466e007d8655c63a0284e24"},"mac":"69b8838fb5a8cf0a6083e85d5fd7ef18fcd08b6edd1e090c8ad30e6469a30f1f"},"id":"c9296306-8724-4595-b196-478f7a58c3cf","version":3}"#,
        )
        .unwrap();
        let signer = load_signer(&path, "fixture-password").expect("load fixture");
        let key: [u8; 32] = signer.to_bytes().into();
        assert_eq!(
            hex::encode(key),
            "1111111111111111111111111111111111111111111111111111111111111111"
        );
    }

    #[test]
    fn load_with_wrong_password_errors() {
        let tmp = TempDir::new().unwrap();
        let signer = PrivateKeySigner::random();
        let path = tmp.path().join("wallet.json");
        save_signer(&signer, &path, "correct").expect("save");

        let err = load_signer(&path, "wrong").unwrap_err();
        assert!(matches!(err, KeystoreError::Signer(_)));
    }

    #[test]
    fn load_missing_file_reports_not_found() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("nope.json");
        let err = load_signer(&missing, "pw").unwrap_err();
        assert!(matches!(err, KeystoreError::NotFound(_)));
    }

    #[test]
    fn save_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("a").join("b").join("wallet.json");
        let signer = PrivateKeySigner::random();
        save_signer(&signer, &nested, "pw").expect("save");
        assert!(nested.exists());
    }

    #[cfg(unix)]
    #[test]
    fn saved_keyfile_has_0600_perms() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("wallet.json");
        let signer = PrivateKeySigner::random();
        save_signer(&signer, &path, "pw").expect("save");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "keyfile must be owner-only readable/writable");
    }

    #[test]
    fn an_existing_keystore_file_is_never_replaced() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("wallet.json");
        fs::write(&path, b"old").unwrap();

        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");

        assert!(matches!(res, Err(KeystoreError::Exists(_))), "{res:?}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(dir_names(tmp.path()), ["wallet.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_refused_and_its_target_is_not_created() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("target.json");
        let path = tmp.path().join("wallet.json");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let res = save_signer(&PrivateKeySigner::random(), &path, "pw");

        assert!(matches!(res, Err(KeystoreError::Exists(_))), "{res:?}");
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn mode_is_too_open_flags_group_and_other_bits() {
        assert!(!mode_is_too_open(0o600));
        assert!(!mode_is_too_open(0o400));
        assert!(mode_is_too_open(0o640), "group-readable is too open");
        assert!(mode_is_too_open(0o604), "other-readable is too open");
        assert!(mode_is_too_open(0o664), "the observed leak mode");
    }

    #[test]
    fn key_source_file_dispatches_to_file_backend() {
        let tmp = TempDir::new().unwrap();
        let signer = PrivateKeySigner::random();
        let expected = signer.address();
        let path = tmp.path().join("wallet.json");
        save_signer(&signer, &path, "pw").expect("save");

        let loaded = load(&KeySource::File { path: path.clone() }, "pw").expect("load");
        assert_eq!(loaded.address(), expected);
    }
}
