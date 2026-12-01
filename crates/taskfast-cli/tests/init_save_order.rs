// SPDX-License-Identifier: MIT
//! A failed local key save still comes after the claim-link note.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLAIM_URL: &str = "https://staging.taskfast.app/new/claim?claim_token=tok";

fn created() -> ResponseTemplate {
    ResponseTemplate::new(201).set_body_json(json!({
        "agent_id": "22222222-2222-2222-2222-222222222222",
        "api_key": "am_live_synthetic",
        "claim_url": CLAIM_URL,
        "expires_at": "2026-11-26T17:48:51Z",
        "terms_accepted": true,
    }))
}

#[tokio::test]
async fn a_failed_key_save_still_prints_the_claim_note_first() {
    let tmp = common::private_tempdir();
    let state = tmp.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let pending = state.join(".taskfast-pending");
    std::fs::create_dir(&pending).unwrap();
    std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o700)).unwrap();
    for dir in [&state, &pending] {
        std::fs::write(dir.join(".gitignore"), "*\n").unwrap();
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(created())
        .expect(1)
        .mount(&server)
        .await;

    let (base, config) = (server.uri(), tmp.path().join(".taskfast/config.json"));
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("sh")
            .args(["-c", "ulimit -f 0; trap '' XFSZ; exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(config.parent().unwrap().parent().unwrap())
            .env_clear()
            .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
            .args([
                "--api-base",
                &base,
                "--config",
                &config.display().to_string(),
            ])
            .args(["init", "--no-interactive", "--skip-wallet"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{stderr}{stdout}");
    assert!(
        stdout.contains("could not be saved"),
        "the save should fail: {stdout}"
    );
    assert!(stderr.contains(CLAIM_URL), "claim link missing: {stderr}");
}
