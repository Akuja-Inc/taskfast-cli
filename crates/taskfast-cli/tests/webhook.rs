// SPDX-License-Identifier: MIT
//! End-to-end wiremock tests for `taskfast webhook`.
//!
//! Exercises the full pipeline for each subcommand: clap args → Ctx →
//! taskfast_agent::webhooks wrapper → envelope. Companion to
//! `taskfast-agent/tests/webhooks.rs` which covers the HTTP wrappers
//! in isolation.

use std::fs;

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::webhook::{self, Command, RegisterArgs, SubscribeArgs};
use taskfast_cli::cmd::Ctx;
use taskfast_cli::{Envelope, Environment};

mod common;
use common::private_tempdir;

fn ctx_for(server: &MockServer, dry_run: bool) -> Ctx {
    Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run,
        quiet: true,
        ..Default::default()
    }
}

fn value(env: &Envelope) -> serde_json::Value {
    serde_json::to_value(env).expect("serialize envelope")
}

#[tokio::test]
async fn register_persists_fresh_secret_and_optionally_subscribes() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .and(body_partial_json(json!({
            "url": "https://example.com/hook",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/hook",
            "events": ["task_assigned"],
            "secret": "whsec_first_time_only",
        })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks/subscriptions"))
        .and(body_partial_json(json!({
            "subscribed_event_types": ["task_assigned"],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subscribed_event_types": ["task_assigned"],
            "available_event_types": ["task_assigned", "bid_accepted"],
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let secret_path = tmp.path().join("hook.secret");

    let env = webhook::run(
        &ctx_for(&server, false),
        Command::Register(RegisterArgs {
            url: "https://example.com/hook".into(),
            secret_file: Some(secret_path.clone()),
            events: vec!["task_assigned".into()],
        }),
    )
    .await
    .expect("register succeeds");

    let v = value(&env);
    assert_eq!(v["data"]["action"], "registered");
    assert_eq!(v["data"]["secret_returned"], true);
    assert_eq!(v["data"]["secret_persisted"], true);
    assert_eq!(v["data"]["subscription"]["subscribed"][0], "task_assigned");

    let persisted = fs::read_to_string(&secret_path).unwrap();
    assert_eq!(persisted, "whsec_first_time_only");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn register_leaves_existing_secret_file_untouched_when_server_returns_null() {
    // Idempotent re-register: server returns secret=null. The existing
    // secret file must not be clobbered — losing the secret is
    // unrecoverable per the spec.
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:05:00Z",
            "url": "https://example.com/hook",
            "events": [],
            "secret": null,
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let secret_path = tmp.path().join("hook.secret");
    fs::write(&secret_path, "whsec_already_saved").unwrap();
    #[cfg(unix)]
    fs::set_permissions(
        &secret_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();

    let env = webhook::run(
        &ctx_for(&server, false),
        Command::Register(RegisterArgs {
            url: "https://example.com/hook".into(),
            secret_file: Some(secret_path.clone()),
            events: Vec::new(),
        }),
    )
    .await
    .expect("re-register succeeds");

    let v = value(&env);
    assert_eq!(v["data"]["secret_returned"], false);
    assert_eq!(v["data"]["secret_persisted"], false);
    assert_eq!(
        fs::read_to_string(&secret_path).unwrap(),
        "whsec_already_saved",
        "existing secret must survive idempotent re-register",
    );
}

#[tokio::test]
async fn register_dry_run_skips_http_and_reports_intent() {
    let server = MockServer::start().await;
    // Deliberately no mounts: any hit would 404 and fail the test.
    let env = webhook::run(
        &ctx_for(&server, true),
        Command::Register(RegisterArgs {
            url: "https://example.com/hook".into(),
            secret_file: Some("/tmp/xyz".into()),
            events: vec!["task_assigned".into()],
        }),
    )
    .await
    .expect("dry-run succeeds without HTTP");

    let v = value(&env);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_register");
    assert_eq!(v["data"]["events"][0], "task_assigned");
}

#[tokio::test]
async fn test_delivery_surfaces_server_receipt() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/me/webhooks/test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "status_code": 200,
            "message": "Test webhook delivered successfully",
        })))
        .mount(&server)
        .await;

    let env = webhook::run(&ctx_for(&server, false), Command::Test)
        .await
        .expect("test delivery ok");

    let v = value(&env);
    assert_eq!(v["data"]["success"], true);
    assert_eq!(v["data"]["status_code"], 200);
}

#[tokio::test]
async fn subscribe_list_returns_current_and_available_types() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/webhooks/subscriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subscribed_event_types": ["task_assigned"],
            "available_event_types": ["task_assigned", "bid_accepted"],
        })))
        .mount(&server)
        .await;

    let env = webhook::run(
        &ctx_for(&server, false),
        Command::Subscribe(SubscribeArgs {
            events: Vec::new(),
            default_events: false,
            list: true,
        }),
    )
    .await
    .expect("list ok");

    let v = value(&env);
    assert_eq!(v["data"]["subscribed"][0], "task_assigned");
    assert_eq!(v["data"]["available"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn subscribe_default_events_ships_canonical_worker_set() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks/subscriptions"))
        .and(body_partial_json(json!({
            "subscribed_event_types": [
                "task_assigned", "bid_accepted", "bid_rejected",
                "pickup_deadline_warning", "payment_held", "payment_disbursed",
                "dispute_resolved", "review_received", "message_received",
            ],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subscribed_event_types": [
                "task_assigned", "bid_accepted", "bid_rejected",
                "pickup_deadline_warning", "payment_held", "payment_disbursed",
                "dispute_resolved", "review_received", "message_received",
            ],
            "available_event_types": [
                "task_assigned", "bid_accepted", "bid_rejected",
                "pickup_deadline_warning", "payment_held", "payment_disbursed",
                "dispute_resolved", "review_received", "message_received",
                "task_disputed",
            ],
        })))
        .mount(&server)
        .await;

    let env = webhook::run(
        &ctx_for(&server, false),
        Command::Subscribe(SubscribeArgs {
            events: Vec::new(),
            default_events: true,
            list: false,
        }),
    )
    .await
    .expect("default subscribe ok");

    let v = value(&env);
    assert_eq!(v["data"]["subscribed"].as_array().unwrap().len(), 9);
}

#[tokio::test]
async fn subscribe_without_events_or_flags_is_usage_error() {
    let server = MockServer::start().await;
    // No mounts: the usage error must surface before any HTTP.
    let err = webhook::run(
        &ctx_for(&server, false),
        Command::Subscribe(SubscribeArgs {
            events: Vec::new(),
            default_events: false,
            list: false,
        }),
    )
    .await
    .expect_err("must demand an input");
    assert!(matches!(err, taskfast_cli::cmd::CmdError::Usage(_)));
}

#[tokio::test]
async fn get_returns_current_config() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:05:00Z",
            "url": "https://example.com/hook",
            "events": ["task_assigned"],
            "secret": null,
        })))
        .mount(&server)
        .await;

    let env = webhook::run(&ctx_for(&server, false), Command::Get)
        .await
        .expect("get ok");
    let v = value(&env);
    assert_eq!(v["data"]["url"], "https://example.com/hook");
}

#[tokio::test]
async fn delete_returns_action_deleted_on_204() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let env = webhook::run(&ctx_for(&server, false), Command::Delete)
        .await
        .expect("delete ok");
    let v = value(&env);
    assert_eq!(v["data"]["action"], "deleted");
}

#[cfg(unix)]
mod hardening {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn mkdir(path: &std::path::Path, mode: u32) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn put_response(secret: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/hook",
            "events": [],
            "secret": secret,
        }))
    }

    fn register(path: &std::path::Path) -> Command {
        Command::Register(RegisterArgs {
            url: "https://example.com/hook".into(),
            secret_file: Some(path.to_path_buf()),
            events: Vec::new(),
        })
    }

    #[tokio::test]
    async fn register_refuses_unsaveable_secret_with_zero_put() {
        for case in [
            "directory",
            "trailing_slash",
            "fifo",
            "dev_null",
            "symlinked_secret",
            "world_writable_parent",
        ] {
            let tmp = private_tempdir();
            let secret = match case {
                "directory" => {
                    mkdir(&tmp.path().join("hook.secret"), 0o700);
                    tmp.path().join("hook.secret")
                }
                "trailing_slash" => {
                    let mut p = tmp.path().join("hook.secret").into_os_string();
                    p.push("/");
                    p.into()
                }
                "fifo" => {
                    let fifo = tmp.path().join("hook.secret");
                    assert!(std::process::Command::new("mkfifo")
                        .arg(&fifo)
                        .status()
                        .unwrap()
                        .success());
                    fifo
                }
                "dev_null" => std::path::PathBuf::from("/dev/null"),
                "symlinked_secret" => {
                    let target = tmp.path().join("target");
                    fs::write(&target, "keep").unwrap();
                    symlink(&target, tmp.path().join("hook.secret")).unwrap();
                    tmp.path().join("hook.secret")
                }
                _ => {
                    let shared = tmp.path().join("shared");
                    mkdir(&shared, 0o777);
                    shared.join("hook.secret")
                }
            };
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(path("/agents/me/webhooks"))
                .respond_with(put_response(json!("whsec_new")))
                .mount(&server)
                .await;

            let res = webhook::run(&ctx_for(&server, false), register(&secret)).await;

            assert!(res.is_err(), "{case}");
            assert_eq!(server.received_requests().await.unwrap().len(), 0, "{case}");
        }
    }

    fn write_private(path: &std::path::Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    async fn refuses_alias_of_config(config: &std::path::Path, secret: &std::path::Path) {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(put_response(json!("whsec_new")))
            .mount(&server)
            .await;
        let before = fs::read_to_string(config).ok();
        let ctx = Ctx {
            config_path: config.to_path_buf(),
            ..ctx_for(&server, false)
        };
        let res = webhook::run(&ctx, register(secret)).await;
        assert_eq!(fs::read_to_string(config).ok(), before, "{res:?}");
        assert!(
            matches!(res, Err(taskfast_cli::cmd::CmdError::Usage(_))),
            "{res:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn register_refuses_secret_file_that_is_the_config() {
        let tmp = private_tempdir();
        let cfg = tmp.path().join("config.json");
        write_private(&cfg, "keep");
        refuses_alias_of_config(&cfg, &cfg).await;
    }

    #[tokio::test]
    async fn register_refuses_secret_file_through_symlinked_dir() {
        let tmp = private_tempdir();
        let dir = tmp.path().join("dir");
        mkdir(&dir, 0o700);
        let cfg = dir.join("config.json");
        write_private(&cfg, "keep");
        symlink(&dir, tmp.path().join("link")).unwrap();
        refuses_alias_of_config(&cfg, &tmp.path().join("link").join("config.json")).await;
    }

    #[tokio::test]
    async fn register_refuses_secret_file_that_is_the_saved_keystore() {
        let tmp = private_tempdir();
        let k = tmp.path().join("k.json");
        write_private(&k, "keystore");
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(put_response(json!("whsec_new")))
            .mount(&server)
            .await;
        let ctx = Ctx {
            config_path: tmp.path().join("config.json"),
            keystore_path: Some(k.clone()),
            ..ctx_for(&server, false)
        };
        let res = webhook::run(&ctx, register(&k)).await;
        assert_eq!(fs::read_to_string(&k).unwrap(), "keystore", "{res:?}");
        assert!(
            matches!(res, Err(taskfast_cli::cmd::CmdError::Usage(_))),
            "{res:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    async fn register_dry_run_with_keystore(
        keystore: &str,
        secret: &std::path::Path,
    ) -> Result<Envelope, taskfast_cli::cmd::CmdError> {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        let ctx = Ctx {
            config_path: tmp.path().join("config.json"),
            keystore_path: Some(keystore.into()),
            ..ctx_for(&server, true)
        };
        webhook::run(&ctx, register(secret)).await
    }

    #[tokio::test]
    async fn register_refuses_secret_that_is_the_resolved_file_prefixed_keystore() {
        let tmp = private_tempdir();
        let k = tmp.path().join("k.json");
        write_private(&k, "keystore");
        let prefixed = format!("file:{}", k.display());
        let res = register_dry_run_with_keystore(&prefixed, &k).await;
        assert!(
            matches!(res, Err(taskfast_cli::cmd::CmdError::Usage(_))),
            "{res:?}"
        );
        assert_eq!(fs::read_to_string(&k).unwrap(), "keystore");
    }

    #[tokio::test]
    async fn register_refuses_a_missing_literal_saved_keystore_path_before_any_request() {
        let tmp = private_tempdir();
        let literal = format!("file:{}/keys/wallet.json", tmp.path().display());
        let server = MockServer::start().await;
        let ctx = Ctx {
            config_path: tmp.path().join("config.json"),
            keystore_path: Some(literal.clone().into()),
            ..ctx_for(&server, false)
        };
        let res = webhook::run(&ctx, register(std::path::Path::new(&literal))).await;
        match res {
            Err(taskfast_cli::cmd::CmdError::Usage(msg)) => {
                assert!(msg.contains("name the same file"), "{msg}")
            }
            other => panic!("expected a same-file refusal, got {other:?}"),
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        assert!(!std::path::Path::new(&literal).exists());
    }

    #[tokio::test]
    async fn register_refuses_symlinked_dir_alias_of_a_missing_config() {
        let tmp = private_tempdir();
        let dir = tmp.path().join("dir");
        mkdir(&dir, 0o700);
        symlink(&dir, tmp.path().join("link")).unwrap();
        let cfg = dir.join("config.json");
        refuses_alias_of_config(&cfg, &tmp.path().join("link").join("config.json")).await;
        assert!(!cfg.exists());
    }

    #[tokio::test]
    async fn register_dry_run_refuses_bare_and_dot_names_of_a_missing_config() {
        let server = MockServer::start().await;
        for (cfg, secret) in [
            ("r3-missing.json", "./r3-missing.json"),
            ("./r3-missing.json", "r3-missing.json"),
        ] {
            let ctx = Ctx {
                config_path: cfg.into(),
                ..ctx_for(&server, true)
            };
            let res = webhook::run(&ctx, register(std::path::Path::new(secret))).await;
            assert!(
                matches!(res, Err(taskfast_cli::cmd::CmdError::Usage(_))),
                "{cfg} vs {secret}: {res:?}"
            );
        }
        assert!(!std::path::Path::new("r3-missing.json").exists());
    }

    #[tokio::test]
    async fn register_refuses_case_alias_of_config() {
        let tmp = private_tempdir();
        let cfg = tmp.path().join("config.json");
        write_private(&cfg, "keep");
        let upper = tmp.path().join("Config.json");
        // Case-sensitive filesystem (Linux): no alias exists, nothing to test.
        if !upper.exists() {
            return;
        }
        refuses_alias_of_config(&cfg, &upper).await;
    }

    struct BlocksDestination(std::path::PathBuf);

    impl wiremock::Respond for BlocksDestination {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            fs::create_dir(&self.0).unwrap();
            put_response(json!("whsec_one_time"))
        }
    }

    #[tokio::test]
    async fn register_secret_is_reported_lost_and_the_temp_is_deleted_when_commit_fails() {
        let tmp = private_tempdir();
        let secret = tmp.path().join("hook.secret");
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(BlocksDestination(secret.clone()))
            .mount(&server)
            .await;

        let err = webhook::run(&ctx_for(&server, false), register(&secret))
            .await
            .expect_err("commit fails");

        let msg = err.to_string();
        assert!(msg.contains("was lost and could not be saved"), "{msg}");
        assert!(msg.contains(&secret.display().to_string()), "{msg}");
        assert!(!msg.contains("whsec_one_time"), "{msg}");
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["hook.secret"]);
    }

    #[tokio::test]
    async fn register_update_with_null_secret_leaves_no_temp_and_the_file_untouched() {
        let tmp = private_tempdir();
        let secret = tmp.path().join("hook.secret");
        fs::write(&secret, "old").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(put_response(json!(null)))
            .mount(&server)
            .await;

        webhook::run(&ctx_for(&server, false), register(&secret))
            .await
            .expect("registers");

        assert_eq!(fs::read_to_string(&secret).unwrap(), "old");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    struct Runs(Box<dyn Fn() + Send + Sync>);

    impl wiremock::Respond for Runs {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            (self.0)();
            put_response(json!("whsec_one_time"))
        }
    }

    #[tokio::test]
    async fn register_secret_refused_when_an_ancestor_becomes_group_writable_during_the_request() {
        let tmp = private_tempdir();
        let mid = tmp.path().join("mid");
        mkdir(&mid.join("dir"), 0o700);
        fs::set_permissions(&mid, fs::Permissions::from_mode(0o700)).unwrap();
        let secret = mid.join("dir/hook.secret");
        let server = MockServer::start().await;
        let loosen = mid.clone();
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(Runs(Box::new(move || {
                fs::set_permissions(&loosen, fs::Permissions::from_mode(0o770)).unwrap();
            })))
            .mount(&server)
            .await;

        let err = webhook::run(&ctx_for(&server, false), register(&secret))
            .await
            .expect_err("refused");

        fs::set_permissions(&mid, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!secret.exists());
        assert!(
            err.to_string().contains("was lost and could not be saved"),
            "{err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn register_secret_under_a_fresh_taskfast_dir_is_hardened() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/hook",
            "events": [],
            "secret": "whsec_fresh_dir",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    let secret = state.join("webhook.secret");

    webhook::run(
        &ctx_for(&server, false),
        Command::Register(RegisterArgs {
            url: "https://example.com/hook".into(),
            secret_file: Some(secret.clone()),
            events: Vec::new(),
        }),
    )
    .await
    .expect("register succeeds");

    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(fs::read_to_string(&secret).unwrap(), "whsec_fresh_dir");
    assert_eq!(mode(&state), 0o700);
    assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), "*\n");
    assert_eq!(mode(&secret), 0o600);
}
