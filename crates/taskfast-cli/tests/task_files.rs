// SPDX-License-Identifier: MIT
//! Wiremock tests for `taskfast task files` and `taskfast task file`.

use std::io::Write;
use std::path::Path;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::task_files::{
    list, run, AddArgs, DeleteArgs, DownloadArgs, FileCommand, FilesArgs,
};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK: &str = "11111111-1111-1111-1111-111111111111";
const FILE: &str = "22222222-2222-2222-2222-222222222222";
const UPLOAD: &str = "33333333-3333-3333-3333-333333333333";

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn staging(server: &MockServer) -> Ctx {
    Ctx {
        environment: Environment::Staging,
        ..ctx_for(server)
    }
}

fn env_value(e: &Envelope) -> serde_json::Value {
    serde_json::to_value(e).unwrap()
}

fn hash_of(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(alloy_primitives::keccak256(bytes)))
}

fn meta(filename: &str, bytes: &[u8]) -> serde_json::Value {
    json!({
        "id": FILE,
        "task_id": TASK,
        "filename": filename,
        "content_type": "text/csv",
        "size_bytes": bytes.len(),
        "content_hash": hash_of(bytes),
        "created_at": "2026-01-01T00:00:00Z",
        "download_url": format!("/api/tasks/{TASK}/input_files/{FILE}/download"),
    })
}

async fn mount_file(server: &MockServer, filename: &str, served: &[u8], declared: &[u8]) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/input_files/{FILE}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(meta(filename, declared)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/input_files/{FILE}/download")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(served.to_vec()))
        .mount(server)
        .await;
}

fn download(out: &Path, force: bool) -> FileCommand {
    FileCommand::Download(DownloadArgs {
        task_id: TASK.into(),
        file_id: FILE.into(),
        out: Some(out.to_path_buf()),
        force,
    })
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn files_list_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/input_files")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [meta("catalog.csv", b"a,b\n1,2\n")],
            "meta": {"total": 1}
        })))
        .mount(&server)
        .await;
    let envelope = list(
        &ctx_for(&server),
        FilesArgs {
            task_id: TASK.into(),
        },
    )
    .await
    .expect("list ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], TASK);
    assert_eq!(v["data"]["files"][0]["filename"], "catalog.csv");
    assert_eq!(v["data"]["meta"]["total"], 1);
}

#[tokio::test]
async fn download_writes_exact_bytes() {
    let server = MockServer::start().await;
    let body = b"a,b\r\n1,\xff\x00\n";
    mount_file(&server, "catalog.csv", body, body).await;
    let dir = tempfile::tempdir().unwrap();
    let envelope = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect("download ok");
    let dest = dir.path().join("catalog.csv");
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(names(dir.path()), ["catalog.csv"]);
    let v = env_value(&envelope);
    assert_eq!(v["data"]["path"], dest.display().to_string());
    assert_eq!(v["data"]["size_bytes"], body.len());
    assert_eq!(v["data"]["content_type"], "text/csv");
}

#[tokio::test]
async fn download_refuses_to_clobber_then_force_replaces() {
    let server = MockServer::start().await;
    let body = b"new,data\n";
    mount_file(&server, "catalog.csv", body, body).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("catalog.csv");
    std::fs::write(&dest, b"precious").unwrap();

    let err = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect_err("existing file");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"precious");
    assert_eq!(names(dir.path()), ["catalog.csv"]);

    run(&ctx_for(&server), download(dir.path(), true))
        .await
        .expect("--force replaces");
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(names(dir.path()), ["catalog.csv"]);
}

#[tokio::test]
async fn download_writes_a_hostile_filename_as_its_basename() {
    let server = MockServer::start().await;
    let body = b"x";
    mount_file(&server, "../../etc/x", body, body).await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("a").join("b");
    std::fs::create_dir_all(&dir).unwrap();
    run(&ctx_for(&server), download(&dir, false))
        .await
        .expect("download ok");
    assert_eq!(std::fs::read(dir.join("x")).unwrap(), body);
    assert_eq!(names(&dir), ["x"]);
    assert_eq!(names(&root.path().join("a")), ["b"]);
    assert_eq!(names(root.path()), ["a"]);
}

#[tokio::test]
async fn download_hash_mismatch_leaves_no_file() {
    let server = MockServer::start().await;
    mount_file(&server, "catalog.csv", b"tampered", b"original").await;
    let dir = tempfile::tempdir().unwrap();
    let err = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect_err("hash mismatch");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert!(err.to_string().contains("keccak"), "got {err}");
    assert_eq!(names(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn download_size_mismatch_leaves_no_file_and_keeps_existing_with_force() {
    let server = MockServer::start().await;
    mount_file(&server, "catalog.csv", b"short", b"longer body").await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("catalog.csv");
    std::fs::write(&dest, b"precious").unwrap();
    let err = run(&ctx_for(&server), download(dir.path(), true))
        .await
        .expect_err("size mismatch");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"precious");
    assert_eq!(names(dir.path()), ["catalog.csv"]);
}

#[tokio::test]
async fn download_404_maps_to_validation_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/input_files/{FILE}")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": "not_found", "message": "no such file"
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let err = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect_err("404");
    assert!(
        matches!(&err, CmdError::Validation { code, .. } if code == "not_found"),
        "got {err:?}"
    );
    assert_eq!(names(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn download_over_the_response_cap_streams() {
    const LEN: usize = 17 * 1024 * 1024;
    let body: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let server = MockServer::start().await;
    mount_file(&server, "big.bin", &body, &body).await;
    let dir = tempfile::tempdir().unwrap();
    let envelope = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect("17 MiB download ok");
    assert_eq!(env_value(&envelope)["data"]["size_bytes"], LEN);
    assert_eq!(std::fs::read(dir.path().join("big.bin")).unwrap(), body);
}

fn csv_file() -> tempfile::NamedTempFile {
    let tmp = tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
    writeln!(tmp.as_file(), "a,b").unwrap();
    tmp
}

fn add_cmd(file: &Path) -> FileCommand {
    FileCommand::Add(AddArgs {
        task_id: TASK.into(),
        file: file.to_path_buf(),
    })
}

fn put_ticket(url: String) -> serde_json::Value {
    json!({
        "upload_id": UPLOAD,
        "method": "put",
        "url": url,
        "headers": {"content-type": "text/csv"},
        "expires_at": (jiff::Timestamp::now() + jiff::SignedDuration::from_mins(15)).to_string(),
    })
}

async fn mount_initiate(server: &MockServer, resp: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/input_files/uploads")))
        .respond_with(resp)
        .mount(server)
        .await;
}

#[tokio::test]
async fn add_puts_to_storage_then_completes_against_input_files() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(201).set_body_json(put_ticket(format!("{}/pending/x", server.uri()))),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path("/pending/x"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/tasks/{TASK}/input_files/uploads/{UPLOAD}/complete"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(meta("in.csv", b"a,b\n")))
        .expect(1)
        .mount(&server)
        .await;
    let ctx = Ctx {
        allow_custom_endpoints: true,
        ..staging(&server)
    };
    let tmp = csv_file();
    let v = env_value(&run(&ctx, add_cmd(tmp.path())).await.expect("add ok"));
    assert_eq!(v["data"]["task_id"], TASK);
    assert_eq!(v["data"]["file"]["id"], FILE);
    assert_eq!(v["data"]["file"]["content_type"], "text/csv");
}

#[tokio::test]
async fn add_refuses_non_r2_url_without_putting() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(201).set_body_json(put_ticket(format!("{}/pending/x", server.uri()))),
    )
    .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let tmp = csv_file();
    let err = run(&staging(&server), add_cmd(tmp.path()))
        .await
        .expect_err("non-R2 host");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn add_falls_back_to_multipart_only_on_local() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({"method": "multipart"})),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/input_files")))
        .respond_with(ResponseTemplate::new(201).set_body_json(meta("in.csv", b"a,b\n")))
        .expect(1)
        .mount(&server)
        .await;
    let tmp = csv_file();
    let v = env_value(
        &run(&ctx_for(&server), add_cmd(tmp.path()))
            .await
            .expect("multipart ok"),
    );
    assert_eq!(v["data"]["file"]["id"], FILE);
    let err = run(&staging(&server), add_cmd(tmp.path()))
        .await
        .expect_err("no fallback off local");
    assert_eq!(
        err.to_string(),
        "server: this server does not offer direct uploads"
    );
}

#[tokio::test]
async fn add_dry_run_skips_network() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let tmp = csv_file();
    let v = env_value(&run(&ctx, add_cmd(tmp.path())).await.expect("dry run"));
    assert_eq!(v["data"]["action"], "would_add_task_file");
    assert_eq!(v["data"]["task_id"], TASK);
    assert_eq!(v["data"]["content_type"], "text/csv");
}

fn delete_cmd() -> FileCommand {
    FileCommand::Delete(DeleteArgs {
        task_id: TASK.into(),
        file_id: FILE.into(),
    })
}

#[tokio::test]
async fn delete_204_reports_deleted() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/tasks/{TASK}/input_files/{FILE}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let v = env_value(
        &run(&ctx_for(&server), delete_cmd())
            .await
            .expect("delete ok"),
    );
    assert_eq!(v["data"]["deleted"], true);
    assert_eq!(v["data"]["file_id"], FILE);
}

#[tokio::test]
async fn delete_dry_run_skips_network() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let v = env_value(&run(&ctx, delete_cmd()).await.expect("dry run"));
    assert_eq!(v["data"]["action"], "would_delete_task_file");
    assert_eq!(v["data"]["file_id"], FILE);
}

#[tokio::test]
async fn delete_409_edit_locked_maps_to_validation() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/tasks/{TASK}/input_files/{FILE}")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "edit_locked", "message": "bids are in"
        })))
        .mount(&server)
        .await;
    let err = run(&ctx_for(&server), delete_cmd()).await.expect_err("409");
    assert!(
        matches!(&err, CmdError::Validation { code, .. } if code == "edit_locked"),
        "got {err:?}"
    );
}
