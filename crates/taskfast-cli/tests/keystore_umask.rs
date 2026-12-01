// SPDX-License-Identifier: MIT
//! One test per binary: it changes the process umask.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use alloy_signer_local::PrivateKeySigner;
use taskfast_agent::keystore;

#[test]
fn a_keystore_is_saved_when_the_umask_removes_owner_write() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("wallet.json");
    let before = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o200));

    let saved = keystore::save_signer(&PrivateKeySigner::random(), &path, "pw");

    rustix::process::umask(before);
    saved.expect("the save must not depend on the umask");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    keystore::load_signer(&path, "pw").expect("loads");
}
