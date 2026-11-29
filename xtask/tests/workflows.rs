// SPDX-License-Identifier: MIT

#![allow(missing_docs)]

#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

use serde_yaml::Value;

fn load(name: &str) -> (String, Value) {
    let path = format!("{}/../.github/workflows/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap();
    let doc = serde_yaml::from_str(&text).unwrap();
    (text, doc)
}

fn job<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc.get("jobs")
        .and_then(|jobs| jobs.get(name))
        .unwrap_or_else(|| panic!("job {name} missing"))
}

fn steps(job: &Value) -> Vec<&Value> {
    job.get("steps")
        .and_then(Value::as_sequence)
        .unwrap()
        .iter()
        .collect()
}

fn dump(value: &Value) -> String {
    serde_yaml::to_string(value).unwrap()
}

fn publish() -> (String, Value) {
    load("publish-crates.yml")
}

fn is_checkout(step: &Value) -> bool {
    step.get("uses")
        .and_then(Value::as_str)
        .is_some_and(|uses| uses.starts_with("actions/checkout@"))
}

fn step_named<'a>(job: &'a Value, name: &str) -> &'a Value {
    steps(job)
        .into_iter()
        .find(|step| step.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| panic!("step {name} missing"))
}

fn run_of(step: &Value) -> String {
    step.get("run").and_then(Value::as_str).unwrap().to_owned()
}

#[cfg(unix)]
fn spaced_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("dir with space ")
        .tempdir()
        .unwrap()
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn local_git_env() -> Vec<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--local-env-vars"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
fn bash(script: &str, dir: &Path, stubs: &Path, env: &[(&str, &str)]) -> std::process::Output {
    let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .env("PATH", path);
    for var in local_git_env() {
        command.env_remove(var);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let mut output = command.output().unwrap();
    for _ in 0..20 {
        if !String::from_utf8_lossy(&output.stderr).contains("Text file busy") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        output = command.output().unwrap();
    }
    output
}

#[test]
fn the_verify_job_has_no_secrets_environment_or_write_access() {
    let (_, doc) = publish();
    let verify = job(&doc, "verify");
    assert!(!dump(verify).contains("secrets."));
    assert!(verify.get("environment").is_none());
    let permissions = verify.get("permissions").unwrap();
    assert_eq!(
        permissions.get("contents").and_then(Value::as_str),
        Some("read")
    );
    assert_eq!(permissions.as_mapping().unwrap().len(), 1);
}

#[test]
fn the_verify_checkout_fetches_full_history_and_the_refs_it_checks() {
    let (_, doc) = publish();
    let verify = job(&doc, "verify");
    let checkout = steps(verify).into_iter().find(|s| is_checkout(s)).unwrap();
    assert_eq!(
        checkout
            .get("with")
            .and_then(|w| w.get("fetch-depth"))
            .and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        checkout
            .get("with")
            .and_then(|w| w.get("ref"))
            .and_then(Value::as_str),
        Some("${{ github.sha }}")
    );
    assert!(dump(verify).contains("refs/remotes/origin/main"));
    let outputs = verify.get("outputs").unwrap();
    assert!(outputs.get("pending").is_some() && outputs.get("has_pending").is_some());
}

#[cfg(unix)]
#[test]
fn verify_publish_runs_with_the_right_arguments_for_each_trigger() {
    let (_, doc) = publish();
    let script = run_of(step_named(job(&doc, "verify"), "Verify publish"));
    let dir = spaced_tempdir();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let args_file = dir.path().join("args");
    write_exec(
        &stubs.join("cargo"),
        "printf '%s\\n' \"$@\" > \"$ARGS_FILE\"\n",
    );
    let tag = "refs/tags/taskfast-cli-v1.2.3";
    let out = dir.path().join("out");
    let out_arg = out.to_str().unwrap();
    let base = [
        "run",
        "-p",
        "xtask",
        "--locked",
        "--",
        "verify-publish",
        "--github-output",
        out_arg,
    ];
    let cases: Vec<(&str, &str, &str, Vec<&str>)> = vec![
        (
            "tag push",
            "",
            "",
            [&base[..], &["--require-tag", tag]].concat(),
        ),
        ("dry run", "", "true", base.to_vec()),
        (
            "recovery",
            "true",
            "",
            [&base[..], &["--recover", "--require-tag", tag]].concat(),
        ),
        (
            "dry run and recovery",
            "true",
            "true",
            [&base[..], &["--recover"]].concat(),
        ),
        (
            "explicit false",
            "false",
            "false",
            [&base[..], &["--require-tag", tag]].concat(),
        ),
    ];
    for (label, recover, dry_run, expected) in cases {
        let output = bash(
            &script,
            dir.path(),
            &stubs,
            &[
                ("ARGS_FILE", args_file.to_str().unwrap()),
                ("RECOVER", recover),
                ("DRY_RUN", dry_run),
                ("GITHUB_REF", tag),
                ("GITHUB_OUTPUT", out_arg),
            ],
        );
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let got = std::fs::read_to_string(&args_file).unwrap();
        assert_eq!(got.lines().collect::<Vec<_>>(), expected, "{label}");
    }
}

#[test]
fn the_upload_job_is_gated_on_verify_the_environment_and_a_release_tag() {
    let (_, doc) = publish();
    let upload = job(&doc, "upload");
    assert_eq!(upload.get("needs").and_then(Value::as_str), Some("verify"));
    assert_eq!(
        upload.get("environment").and_then(Value::as_str),
        Some("crates-io")
    );
    assert_eq!(
        upload.get("if").and_then(Value::as_str),
        Some("${{ !inputs.dry_run && needs.verify.outputs.has_pending == 'true' && startsWith(github.ref, 'refs/tags/taskfast-cli-v') }}")
    );
    let permissions = upload.get("permissions").unwrap();
    assert_eq!(
        permissions.get("contents").and_then(Value::as_str),
        Some("read")
    );
}

#[test]
fn publish_runs_of_the_same_mode_queue_per_ref_and_dry_runs_use_their_own_group() {
    let (_, doc) = publish();
    let concurrency = doc.get("concurrency").unwrap();
    assert_eq!(
        concurrency.get("group").and_then(Value::as_str),
        Some("publish-crates-${{ github.ref }}${{ inputs.dry_run && '-dry-run' || '' }}")
    );
    assert_eq!(
        concurrency
            .get("cancel-in-progress")
            .and_then(Value::as_bool),
        Some(false)
    );
}

#[test]
fn the_upload_job_has_no_cache_and_a_credential_free_checkout() {
    let (_, doc) = publish();
    let upload = job(&doc, "upload");
    assert!(!dump(upload).contains("rust-cache"));
    let checkout = steps(upload).into_iter().find(|s| is_checkout(s)).unwrap();
    let with = checkout.get("with").unwrap();
    assert_eq!(
        with.get("persist-credentials").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        with.get("ref").and_then(Value::as_str),
        Some("${{ github.sha }}")
    );
}

#[cfg(unix)]
struct Upload {
    dir: tempfile::TempDir,
    stubs: PathBuf,
}

#[cfg(unix)]
fn upload_fixture() -> Upload {
    let dir = spaced_tempdir();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(stubs.join("index")).unwrap();
    write_exec(
        &stubs.join("curl"),
        "out=''\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=\"$2\"; shift;; -w|--connect-timeout|--max-time) shift;; http*) url=\"$1\";; esac; shift; done\nname=\"${url##*/}\"\ncode=\"$(cat \"$STUBS/index/$name.code\")\"\n[ -f \"$STUBS/index/$name.body\" ] && cp \"$STUBS/index/$name.body\" \"$out\"\nprintf '%s' \"$code\"\n",
    );
    Upload { dir, stubs }
}

#[cfg(unix)]
fn index_entry(upload: &Upload, name: &str, code: &str, versions: &[&str]) {
    std::fs::write(upload.stubs.join(format!("index/{name}.code")), code).unwrap();
    if !versions.is_empty() {
        let body = versions
            .iter()
            .map(|v| format!("{{\"name\":\"{name}\",\"vers\":\"{v}\"}}\n"))
            .collect::<Vec<_>>()
            .concat();
        std::fs::write(upload.stubs.join(format!("index/{name}.body")), body).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn the_upload_job_recomputes_the_pending_crates_from_the_registry() {
    let (_, doc) = publish();
    let script = run_of(step_named(
        job(&doc, "upload"),
        "Recompute the pending crates",
    ));
    let fixture = upload_fixture();
    let metadata = r#"{"packages":[{"name":"taskfast-a","version":"1.0.0"},{"name":"taskfast-b","version":"2.0.0"},{"name":"taskfast-c","version":"3.0.0"}]}"#;
    write_exec(
        &fixture.stubs.join("cargo"),
        &format!("cat <<'EOF'\n{metadata}\nEOF\n"),
    );
    index_entry(&fixture, "taskfast-a", "404", &[]);
    index_entry(&fixture, "taskfast-b", "200", &["1.9.0", "2.0.0"]);
    index_entry(&fixture, "taskfast-c", "200", &["2.9.0"]);
    let out = fixture.dir.path().join("out");
    let runner_temp = fixture.dir.path().join("runner-temp");
    std::fs::create_dir_all(&runner_temp).unwrap();
    let run = |pending: &str| {
        let _ = std::fs::remove_file(&out);
        bash(
            &script,
            fixture.dir.path(),
            &fixture.stubs,
            &[
                ("STUBS", fixture.stubs.to_str().unwrap()),
                ("PENDING", pending),
                ("GITHUB_OUTPUT", out.to_str().unwrap()),
                ("RUNNER_TEMP", runner_temp.to_str().unwrap()),
            ],
        )
    };
    let output = run("taskfast-a taskfast-c");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "pending=taskfast-a taskfast-c\n"
    );

    let output = run("taskfast-a taskfast-b taskfast-c");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("pending set changed since verify"));
    assert!(!out.exists() || !std::fs::read_to_string(&out).unwrap().contains("pending="));

    index_entry(&fixture, "taskfast-a", "200", &["1.0.0"]);
    index_entry(&fixture, "taskfast-c", "200", &["3.0.0"]);
    let output = run("taskfast-a taskfast-c");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("pending set changed since verify"));
    index_entry(&fixture, "taskfast-a", "404", &[]);
    index_entry(&fixture, "taskfast-c", "200", &["2.9.0"]);

    assert!(!fixture.dir.path().join("index.json").exists());
    index_entry(&fixture, "taskfast-a", "503", &[]);
    assert!(!run("taskfast-a").status.success());

    let malformed = [
        ("not json", "not json\n".to_owned()),
        ("empty body", String::new()),
        (
            "wrong name",
            "{\"name\":\"other\",\"vers\":\"1.0.0\"}\n".to_owned(),
        ),
        (
            "null vers",
            "{\"name\":\"taskfast-a\",\"vers\":null}\n".to_owned(),
        ),
        (
            "empty vers",
            "{\"name\":\"taskfast-a\",\"vers\":\"\"}\n".to_owned(),
        ),
        (
            "half a record",
            "{\"name\":\"taskfast-a\",\"vers\":\"1.0".to_owned(),
        ),
    ];
    for (label, body) in malformed {
        std::fs::write(fixture.stubs.join("index/taskfast-a.code"), "200").unwrap();
        std::fs::write(fixture.stubs.join("index/taskfast-a.body"), body).unwrap();
        let output = run("taskfast-a");
        assert!(!output.status.success(), "{label}");
        assert!(
            !out.exists() || !std::fs::read_to_string(&out).unwrap().contains("pending="),
            "{label}"
        );
    }
    assert!(!run("evil;name").status.success());
}

#[cfg(unix)]
#[test]
fn the_upload_job_publishes_exactly_the_recomputed_crates() {
    let (_, doc) = publish();
    let upload = job(&doc, "upload");
    let step = step_named(upload, "Publish the verified crates");
    let env = step.get("env").unwrap();
    assert_eq!(
        env.get("PENDING").and_then(Value::as_str),
        Some("${{ steps.pending.outputs.pending }}")
    );
    let script = run_of(step);
    let dir = spaced_tempdir();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let args_file = dir.path().join("args");
    write_exec(
        &stubs.join("cargo"),
        "printf '%s\\n' \"$@\" > \"$ARGS_FILE\"\n",
    );
    let output = bash(
        &script,
        dir.path(),
        &stubs,
        &[
            ("PENDING", "taskfast-a taskfast-b"),
            ("CARGO_REGISTRY_TOKEN", "token"),
            ("ARGS_FILE", args_file.to_str().unwrap()),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "publish",
            "-p",
            "taskfast-a",
            "-p",
            "taskfast-b",
            "--locked",
            "--registry",
            "crates-io",
            "--no-verify"
        ]
    );
    let _ = std::fs::remove_file(&args_file);
    let output = bash(
        &script,
        dir.path(),
        &stubs,
        &[("PENDING", ""), ("ARGS_FILE", args_file.to_str().unwrap())],
    );
    assert!(output.status.success());
    assert!(!args_file.exists());
    let output = bash(
        &script,
        dir.path(),
        &stubs,
        &[
            ("PENDING", "taskfast-a"),
            ("CARGO_REGISTRY_TOKEN", ""),
            ("ARGS_FILE", args_file.to_str().unwrap()),
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("CRATES_IO_PUBLISH_TOKEN"),
        "the error must name the missing secret"
    );
    assert!(!args_file.exists());
}

#[test]
fn the_registry_token_is_an_environment_only_secret_used_in_one_step() {
    let (text, doc) = publish();
    assert_eq!(text.matches("secrets.").count(), 1);
    assert!(text.contains("CARGO_REGISTRY_TOKEN: ${{ secrets.CRATES_IO_PUBLISH_TOKEN }}"));
    assert!(!text.contains("secrets.CARGO_REGISTRY_TOKEN"));
    let upload = job(&doc, "upload");
    let holder = steps(upload)
        .into_iter()
        .find(|step| dump(step).contains("secrets."))
        .unwrap();
    assert!(run_of(holder).contains("cargo publish"));
    assert!(doc.get("env").is_none());
    assert!(upload.get("env").is_none());
}

#[test]
fn only_the_cli_release_tag_triggers_the_publish_workflow() {
    let (_, doc) = publish();
    let on = doc
        .get("on")
        .or_else(|| doc.get(Value::Bool(true)))
        .unwrap();
    let tags: Vec<&str> = on
        .get("push")
        .and_then(|push| push.get("tags"))
        .and_then(Value::as_sequence)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(tags, ["taskfast-cli-v*"]);
    let inputs = on
        .get("workflow_dispatch")
        .and_then(|d| d.get("inputs"))
        .unwrap();
    assert!(inputs.get("dry_run").is_some() && inputs.get("recover").is_some());
}

#[test]
fn the_bump_release_job_has_no_secrets_and_hands_over_exact_ids() {
    let (text, doc) = load("bump.yml");
    assert_eq!(text.matches("secrets.").count(), 1);
    let release = job(&doc, "release");
    assert!(!dump(release).contains("secrets."));
    assert!(release.get("environment").is_none());
    assert_eq!(
        run_of(step_named(release, "Release")),
        "cargo xtask release \"$LEVEL\" --github-output \"$GITHUB_OUTPUT\""
    );
    let outputs = release.get("outputs").unwrap();
    for key in ["commit", "tag", "tag_object"] {
        assert!(outputs.get(key).is_some(), "{key}");
    }
    let checkout = steps(release).into_iter().find(|s| is_checkout(s)).unwrap();
    let with = checkout.get("with").unwrap();
    assert_eq!(
        with.get("persist-credentials").and_then(Value::as_bool),
        Some(false)
    );
    assert!(with.get("token").is_none());
    assert_eq!(
        doc.get("permissions")
            .and_then(|p| p.get("contents"))
            .and_then(Value::as_str),
        Some("read")
    );
    for name in ["release", "push"] {
        assert_eq!(
            job(&doc, name).get("if").and_then(Value::as_str),
            Some("github.ref == 'refs/heads/main'"),
            "{name}"
        );
    }
}

#[test]
fn the_bump_push_job_runs_no_cargo_and_holds_the_pat_in_a_main_only_environment() {
    let (_, doc) = load("bump.yml");
    let push = job(&doc, "push");
    assert_eq!(push.get("needs").and_then(Value::as_str), Some("release"));
    assert_eq!(
        push.get("environment").and_then(Value::as_str),
        Some("release-main")
    );
    let text = dump(push);
    for banned in [
        "cargo ",
        "rust-toolchain",
        "actions/checkout",
        "cargo xtask",
    ] {
        assert!(!text.contains(banned), "{banned}");
    }
    let all = steps(push);
    assert_eq!(all.len(), 3);
    let holders: Vec<_> = all
        .iter()
        .filter(|step| dump(step).contains("secrets."))
        .collect();
    assert_eq!(holders.len(), 1);
    assert_eq!(
        holders[0].get("name").and_then(Value::as_str),
        Some("Push the verified release")
    );
    assert!(dump(holders[0]).contains("secrets.RELEASE_MAIN_PUSH_TOKEN"));
    let download = all[0].get("with").unwrap();
    assert_eq!(
        download.get("path").and_then(Value::as_str),
        Some("${{ runner.temp }}/artifact")
    );
    for name in ["Import and verify the release", "Push the verified release"] {
        let run = run_of(step_named(push, name));
        assert!(
            run.contains("GIT_CONFIG_NOSYSTEM=1") && run.contains("GIT_CONFIG_GLOBAL=/dev/null")
        );
        assert!(run.contains("cd \"$RUNNER_TEMP/repo\"") || name.starts_with("Import"));
    }
}

#[cfg(unix)]
struct Remote {
    dir: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
}

#[cfg(unix)]
fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for var in local_git_env() {
        command.env_remove(var);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[cfg(unix)]
const BASE_FILES: [(&str, &str); 7] = [
    (
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/taskfast-chains\"]\n\n[workspace.package]\nversion = \"0.28.0\" # the release version\nedition = \"2021\"\n\n[workspace.dependencies]\nserde = \"1\"\ntaskfast-agent = { path = \"crates/taskfast-agent\", version = \"0.28.0\" }\ntaskfast-chains = { path = \"crates/taskfast-chains\", version = \"0.1.0\" }\n",
    ),
    (
        "crates/taskfast-chains/Cargo.toml",
        "[package]\nname = \"taskfast-chains\"\nversion = \"0.1.0\"\npublish = false\n\n[dependencies]\nserde = \"1\"\n",
    ),
    (
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nchecksum = \"abc\"\n\n[[package]]\nname = \"taskfast-agent\"\nversion = \"0.28.0\"\n\n[[package]]\nname = \"taskfast-chains\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"taskfast-cli\"\nversion = \"0.28.0\"\ndependencies = [\n \"taskfast-chains 0.1.0\",\n]\n\n[[package]]\nname = \"xtask\"\nversion = \"0.28.0\"\n\n[[package]]\nname = \"taskfast-chains\"\nversion = \"9.9.9\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"def\"\n",
    ),
    ("CHANGELOG.md", "# Changelog\n\n## Unreleased\n\n- a change\n"),
    ("f", "1"),
    (".github/x.yml", "1"),
    ("crates/taskfast-chains/src.rs", "1"),
];

#[cfg(unix)]
type Edit<'a> = (&'a str, &'a str, &'a str);

#[cfg(unix)]
const REAL_BUMP: [Edit<'static>; 11] = [
    (
        "Cargo.toml",
        "version = \"0.28.0\" # the release version",
        "version = \"0.28.1\"",
    ),
    (
        "Cargo.toml",
        "agent\", version = \"0.28.0\" }",
        "agent\", version = \"0.28.1\" }",
    ),
    (
        "Cargo.toml",
        "version = \"0.1.0\" }",
        "version = \"0.1.1\" }",
    ),
    (
        "crates/taskfast-chains/Cargo.toml",
        "version = \"0.1.0\"",
        "version = \"0.1.1\"",
    ),
    (
        "Cargo.lock",
        "name = \"taskfast-agent\"\nversion = \"0.28.0\"",
        "name = \"taskfast-agent\"\nversion = \"0.28.1\"",
    ),
    (
        "Cargo.lock",
        "name = \"taskfast-chains\"\nversion = \"0.1.0\"",
        "name = \"taskfast-chains\"\nversion = \"0.1.1\"",
    ),
    (
        "Cargo.lock",
        "\"taskfast-chains 0.1.0\"",
        "\"taskfast-chains 0.1.1\"",
    ),
    (
        "Cargo.lock",
        "name = \"taskfast-cli\"\nversion = \"0.28.0\"",
        "name = \"taskfast-cli\"\nversion = \"0.28.1\"",
    ),
    (
        "Cargo.lock",
        "name = \"xtask\"\nversion = \"0.28.0\"",
        "name = \"xtask\"\nversion = \"0.28.1\"",
    ),
    (
        "CHANGELOG.md",
        "## Unreleased\n",
        "## Unreleased\n\n## [0.28.1] - 2026-01-01\n",
    ),
    ("crates/taskfast-chains/src.rs", "1", "1"),
];

#[cfg(unix)]
fn origin_with_release(
    edits: &[Edit],
    tag: &str,
    overrides: &[(&str, &str)],
    message: &str,
) -> (Remote, String, String) {
    let dir = spaced_tempdir();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(&work, &["init", "-b", "main"]);
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@example.invalid"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(&work, &["config", key, value]);
    }
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    std::fs::write(work.join("README"), "initial").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "initial"]);
    for (path, default_body) in BASE_FILES {
        let body = overrides
            .iter()
            .find(|(name, _)| *name == path)
            .map_or(default_body, |(_, text)| *text);
        std::fs::create_dir_all(work.join(path).parent().unwrap()).unwrap();
        std::fs::write(work.join(path), body).unwrap();
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    git(&work, &["push", "origin", "main"]);
    git(&work, &["fetch", "origin"]);
    for (path, find, replace) in edits {
        match *find {
            "RM" => std::fs::remove_file(work.join(path)).unwrap(),
            "CHMOD" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(work.join(path), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            "NEW" => {
                std::fs::create_dir_all(work.join(path).parent().unwrap()).unwrap();
                std::fs::write(work.join(path), replace).unwrap();
            }
            _ => {
                let text = std::fs::read_to_string(work.join(path)).unwrap();
                assert!(text.contains(find), "{path}: {find}");
                std::fs::write(work.join(path), text.replacen(find, replace, 1)).unwrap();
            }
        }
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", message]);
    git(&work, &["tag", "-a", tag, "-m", "r"]);
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let tag_object = git(&work, &["rev-parse", &format!("refs/tags/{tag}")]);
    let artifact = dir.path().join("runner/artifact");
    std::fs::create_dir_all(&artifact).unwrap();
    let (_, bump_doc) = load("bump.yml");
    let bundle_script = run_of(step_named(
        job(&bump_doc, "release"),
        "Bundle the release objects",
    ));
    let no_stubs = spaced_tempdir();
    let bundled = bash(&bundle_script, &work, no_stubs.path(), &[("TAG", tag)]);
    assert!(
        bundled.status.success(),
        "{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    std::fs::rename(work.join("release.bundle"), artifact.join("release.bundle")).unwrap();
    (
        Remote {
            dir,
            bare: origin,
            work,
        },
        commit,
        tag_object,
    )
}

#[cfg(unix)]
#[allow(clippy::struct_excessive_bools)]
struct Case<'a> {
    label: &'a str,
    edits: Vec<Edit<'a>>,
    commit: &'a str,
    tag_object: &'a str,
    tag: &'a str,
    token: &'a str,
    advance_origin: bool,
    extra_artifact_file: bool,
    rewind_before_push: bool,
    dispatched_earlier: bool,
    message: &'a str,
    verify_must_pass: bool,
    base: Vec<(&'a str, &'a str)>,
    level: &'a str,
    expect_push: bool,
}

#[cfg(unix)]
fn case<'a>(label: &'a str, edits: Vec<Edit<'a>>) -> Case<'a> {
    Case {
        label,
        edits,
        commit: "",
        tag_object: "",
        tag: "taskfast-cli-v0.28.1",
        token: "dummy",
        advance_origin: false,
        extra_artifact_file: false,
        rewind_before_push: false,
        dispatched_earlier: false,
        message: "chore(release): v0.28.1",
        verify_must_pass: false,
        base: Vec::new(),
        level: "patch",
        expect_push: false,
    }
}

#[cfg(unix)]
#[test]
fn the_push_job_verifies_the_bundle_and_pushes_exactly_the_recorded_ids() {
    let (_, doc) = load("bump.yml");
    let push = job(&doc, "push");
    let verify_script = run_of(step_named(push, "Import and verify the release"));
    let push_script = run_of(step_named(push, "Push the verified release"));
    let stubs = spaced_tempdir();
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    write_exec(
        &stubs.path().join("git"),
        "printf '%s\\n' \"$@\" >> \"$GIT_ARGV_LOG\"\nexec \"$REAL_GIT\" \"$@\"\n",
    );
    let wrong = "0".repeat(40);

    let bump_plus = |extra: Edit<'static>| {
        let mut edits = REAL_BUMP.to_vec();
        edits.push(extra);
        edits
    };
    let mut cases = vec![
        Case {
            expect_push: true,
            ..case("a real bump", REAL_BUMP.to_vec())
        },
        case(
            "a root-only version bump",
            vec![("Cargo.toml", "version = \"0.28.0\"", "version = \"0.28.1\"")],
        ),
        case(
            "a bump without the lockfile",
            REAL_BUMP
                .iter()
                .filter(|e| e.0 != "Cargo.lock")
                .copied()
                .collect(),
        ),
        case(
            "a bump missing one dependency pin",
            REAL_BUMP
                .iter()
                .filter(|e| !e.1.contains("agent\", version"))
                .copied()
                .collect(),
        ),
        case(
            "a bump missing a crate manifest",
            REAL_BUMP
                .iter()
                .filter(|e| e.0 != "crates/taskfast-chains/Cargo.toml")
                .copied()
                .collect(),
        ),
        Case {
            expect_push: true,
            ..case("a bump that keeps a trailing comment on the version", {
                let mut edits = REAL_BUMP.to_vec();
                edits[0] = (
                    "Cargo.toml",
                    "version = \"0.28.0\" # the release version",
                    "version = \"0.28.1\" # the release version",
                );
                edits
            })
        },
        case(
            "a version-only bundle without the changelog roll",
            REAL_BUMP
                .iter()
                .filter(|e| e.0 != "CHANGELOG.md")
                .copied()
                .collect(),
        ),
        case("a changelog heading in the wrong place", {
            let mut edits: Vec<_> = REAL_BUMP
                .iter()
                .filter(|e| e.0 != "CHANGELOG.md")
                .copied()
                .collect();
            edits.push((
                "CHANGELOG.md",
                "# Changelog\n",
                "# Changelog\n\n## [0.28.1] - 2026-01-01\n",
            ));
            edits
        }),
        case(
            "a changelog roll with another edit",
            bump_plus(("CHANGELOG.md", "- a change", "- a changed")),
        ),
        case("a changelog heading with the wrong version", {
            let mut edits: Vec<_> = REAL_BUMP
                .iter()
                .filter(|e| e.0 != "CHANGELOG.md")
                .copied()
                .collect();
            edits.push((
                "CHANGELOG.md",
                "## Unreleased\n",
                "## Unreleased\n\n## [9.9.9] - 2026-01-01\n",
            ));
            edits
        }),
        case(
            "a boolean swapped for an integer",
            bump_plus((
                "crates/taskfast-chains/Cargo.toml",
                "publish = false",
                "publish = 0",
            )),
        ),
        case(
            "main rewound between verification and push",
            REAL_BUMP.to_vec(),
        ),
        Case {
            expect_push: true,
            base: vec![(
                "CHANGELOG.md",
                "# Changelog\n\n## Unreleased  \n\n- a change\n",
            )],
            ..case("a changelog heading with trailing whitespace", {
                let mut edits: Vec<_> = REAL_BUMP
                    .iter()
                    .filter(|e| e.0 != "CHANGELOG.md")
                    .copied()
                    .collect();
                edits.push((
                    "CHANGELOG.md",
                    "## Unreleased  \n",
                    "## Unreleased  \n\n## [0.28.1] - 2026-01-01\n",
                ));
                edits
            })
        },
        Case {
            expect_push: true,
            base: vec![("CHANGELOG.md", "# Changelog\n\n## Unreleased")],
            ..case("an unterminated final changelog heading", {
                let mut edits: Vec<_> = REAL_BUMP
                    .iter()
                    .filter(|e| e.0 != "CHANGELOG.md")
                    .copied()
                    .collect();
                edits.push((
                    "CHANGELOG.md",
                    "## Unreleased",
                    "## Unreleased\n\n## [0.28.1] - 2026-01-01\n",
                ));
                edits
            })
        },
        case(
            "a release file made executable",
            bump_plus(("CHANGELOG.md", "CHMOD", "")),
        ),
        Case {
            expect_push: true,
            base: vec![(
                "CHANGELOG.md",
                "# Changelog\r\n\r\n## Unreleased\r\n\r\n- a change\r\n",
            )],
            ..case("a crlf changelog rolled with crlf endings", {
                let mut edits: Vec<_> = REAL_BUMP
                    .iter()
                    .filter(|e| e.0 != "CHANGELOG.md")
                    .copied()
                    .collect();
                edits.push((
                    "CHANGELOG.md",
                    "## Unreleased\r\n",
                    "## Unreleased\r\n\r\n## [0.28.1] - 2026-01-01\r\n",
                ));
                edits
            })
        },
        Case {
            base: vec![(
                "CHANGELOG.md",
                "# Changelog\r\n\r\n## Unreleased\r\n\r\n- a change\r\n",
            )],
            ..case("a changelog whose line endings were rewritten", {
                let mut edits: Vec<_> = REAL_BUMP
                    .iter()
                    .filter(|e| e.0 != "CHANGELOG.md")
                    .copied()
                    .collect();
                edits.push((
                    "CHANGELOG.md",
                    "# Changelog\r\n\r\n## Unreleased\r\n\r\n- a change\r\n",
                    "# Changelog\n\n## Unreleased\n\n## [0.28.1] - 2026-01-01\n\n- a change\n",
                ));
                edits
            })
        },
        case(
            "a valid bump on a main newer than the dispatched commit",
            REAL_BUMP.to_vec(),
        ),
        Case {
            expect_push: true,
            base: vec![(
                "CHANGELOG.md",
                "# Changelog\n\n## Unreleased\u{a0}\n\n- a change\n",
            )],
            ..case("a changelog heading ending in a non-breaking space", {
                let mut edits: Vec<_> = REAL_BUMP
                    .iter()
                    .filter(|e| e.0 != "CHANGELOG.md")
                    .copied()
                    .collect();
                edits.push((
                    "CHANGELOG.md",
                    "## Unreleased\u{a0}\n",
                    "## Unreleased\u{a0}\n\n## [0.28.1] - 2026-01-01\n",
                ));
                edits
            })
        },
        case(
            "a release message with a skip directive",
            REAL_BUMP.to_vec(),
        ),
        case(
            "a release message that is not the release subject",
            REAL_BUMP.to_vec(),
        ),
        case("a release message with an extra body", REAL_BUMP.to_vec()),
        case("a registry copy of a workspace crate name bumped", bump_plus(("Cargo.lock", "name = \"taskfast-chains\"\nversion = \"9.9.9\"", "name = \"taskfast-chains\"\nversion = \"9.9.10\""))),
        case("a second workspace entry with the same name", bump_plus(("Cargo.lock", "name = \"xtask\"\nversion = \"0.28.1\"\n", "name = \"xtask\"\nversion = \"0.28.1\"\n\n[[package]]\nname = \"xtask\"\nversion = \"0.28.1\"\n"))),
        case("a source file", vec![("f", "1", "2")]),
        case("a workflow file", vec![(".github/x.yml", "1", "2")]),
        case("a bump plus a source file", bump_plus(("f", "1", "2"))),
        case("a deleted release file", vec![("CHANGELOG.md", "RM", "")]),
        case(
            "a new file at a release path",
            vec![("crates/extra/Cargo.toml", "NEW", "x")],
        ),
        case(
            "a non-version root manifest edit",
            bump_plus(("Cargo.toml", "serde = \"1\"", "serde = \"2\"")),
        ),
        case(
            "a crate dependency edit",
            bump_plus((
                "crates/taskfast-chains/Cargo.toml",
                "[dependencies]\nserde = \"1\"",
                "[dependencies]\nserde = \"9\"",
            )),
        ),
        case(
            "a lock checksum edit",
            bump_plus(("Cargo.lock", "checksum = \"abc\"", "checksum = \"evil\"")),
        ),
        case(
            "a third-party lock version edit",
            bump_plus((
                "Cargo.lock",
                "name = \"serde\"\nversion = \"1.0.0\"",
                "name = \"serde\"\nversion = \"9.9.9\"",
            )),
        ),
        case(
            "a changelog line removed",
            bump_plus(("CHANGELOG.md", "- a change\n", "")),
        ),
        case("different commit", REAL_BUMP.to_vec()),
        case("different tag object", REAL_BUMP.to_vec()),
        case("bad tag name", REAL_BUMP.to_vec()),
        case("origin moved on", REAL_BUMP.to_vec()),
        case("an extra file in the artifact", REAL_BUMP.to_vec()),
        case("empty token", REAL_BUMP.to_vec()),
        case("a tag that is not the bumped version", REAL_BUMP.to_vec()),
        case(
            "a bump level that differs from the request",
            REAL_BUMP.to_vec(),
        ),
        case(
            "a commit that does not bump the version",
            vec![(
                "CHANGELOG.md",
                "## Unreleased\n",
                "## Unreleased\n\n## [0.28.0] - 2026-01-01\n",
            )],
        ),
    ];
    for c in &mut cases {
        match c.label {
            "different commit" => c.commit = &wrong,
            "different tag object" => c.tag_object = &wrong,
            "bad tag name" => c.tag = "v1.2.3",
            "origin moved on" => c.advance_origin = true,
            "an extra file in the artifact" => c.extra_artifact_file = true,
            "main rewound between verification and push" => {
                c.rewind_before_push = true;
                c.verify_must_pass = true;
            }
            "a valid bump on a main newer than the dispatched commit" => {
                c.dispatched_earlier = true
            }
            "a release message with a skip directive" => {
                c.message = "chore(release): v0.28.1 [skip ci]"
            }
            "a release message that is not the release subject" => c.message = "release",
            "a release message with an extra body" => {
                c.message = "chore(release): v0.28.1\n\nextra"
            }
            "empty token" => {
                c.token = "";
                c.verify_must_pass = true;
            }
            "a tag that is not the bumped version" => c.tag = "taskfast-cli-v0.28.2",
            "a bump level that differs from the request" => c.level = "minor",
            "a commit that does not bump the version" => c.tag = "taskfast-cli-v0.28.0",
            _ => {}
        }
    }
    for c in cases {
        let (fixture, real_commit, real_tag_object) =
            origin_with_release(&c.edits, c.tag, &c.base, c.message);
        if c.advance_origin {
            let other = fixture.dir.path().join("other");
            std::fs::create_dir_all(&other).unwrap();
            git(&other, &["clone", fixture.bare.to_str().unwrap(), "."]);
            for (key, value) in [
                ("user.name", "t"),
                ("user.email", "t@example.invalid"),
                ("commit.gpgsign", "false"),
            ] {
                git(&other, &["config", key, value]);
            }
            std::fs::write(other.join("g"), "x").unwrap();
            git(&other, &["add", "g"]);
            git(&other, &["commit", "-m", "newer"]);
            git(&other, &["push", "origin", "main"]);
        }
        let runner = fixture.dir.path().join("runner");
        let argv_log = fixture.dir.path().join("git-argv.log");
        if c.extra_artifact_file {
            std::fs::write(runner.join("artifact/extra"), "x").unwrap();
        }
        let mut before = git(&fixture.bare, &["rev-parse", "main"]);
        let commit = if c.commit.is_empty() {
            real_commit.as_str()
        } else {
            c.commit
        };
        let tag_object = if c.tag_object.is_empty() {
            real_tag_object.as_str()
        } else {
            c.tag_object
        };
        let dispatch_sha = if c.dispatched_earlier {
            git(&fixture.bare, &["rev-parse", "main~1"])
        } else {
            git(&fixture.bare, &["rev-parse", "main"])
        };
        let env = [
            ("COMMIT", commit),
            ("TAG", c.tag),
            ("TAG_OBJECT", tag_object),
            ("ORIGIN_URL", fixture.bare.to_str().unwrap()),
            ("RUNNER_TEMP", runner.to_str().unwrap()),
            ("LEVEL", c.level),
            ("DISPATCH_SHA", dispatch_sha.as_str()),
            ("GIT_ARGV_LOG", argv_log.to_str().unwrap()),
            ("REAL_GIT", real_git.as_str()),
        ];
        let verified = bash(&verify_script, &fixture.work, stubs.path(), &env);
        let mut err = String::from_utf8_lossy(&verified.stderr).into_owned();
        if c.verify_must_pass {
            assert!(
                verified.status.success(),
                "{}: the bundle must import and verify so the push step is what rejects it: {err}",
                c.label
            );
        }
        let mut pushed = false;
        let mut push_stdout = String::new();
        if verified.status.success() {
            let mut env = env.to_vec();
            if c.rewind_before_push {
                let initial = git(&fixture.bare, &["rev-parse", "main~1"]);
                git(&fixture.bare, &["update-ref", "refs/heads/main", &initial]);
                before = initial;
            }
            env.push(("RELEASE_MAIN_PUSH_TOKEN", c.token));
            let output = bash(&push_script, &fixture.work, stubs.path(), &env);
            push_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            err.push_str(&String::from_utf8_lossy(&output.stderr));
            pushed = output.status.success();
        }
        let after = git(&fixture.bare, &["rev-parse", "main"]);
        let tags = git(&fixture.bare, &["tag", "--list"]);
        if c.expect_push {
            assert!(pushed, "{}: {err}", c.label);
            assert_eq!(after, real_commit, "{}", c.label);
            assert_eq!(tags, "taskfast-cli-v0.28.1", "{}", c.label);
            assert_eq!(
                git(
                    &fixture.bare,
                    &["rev-parse", "refs/tags/taskfast-cli-v0.28.1"]
                ),
                real_tag_object,
                "{}",
                c.label
            );
            assert_eq!(
                git(&fixture.bare, &["cat-file", "-t", "taskfast-cli-v0.28.1"]),
                "tag",
                "{}",
                c.label
            );
            let argv = std::fs::read_to_string(&argv_log).unwrap();
            let encoded = String::from_utf8(
                Command::new("sh")
                    .args(["-c", "printf 'x-access-token:dummy' | base64 | tr -d '\\n'"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap();
            assert!(
                !argv.contains(&encoded),
                "the encoded credential is on a git command line"
            );
            assert!(
                argv.contains("--config-env=http.https://github.com/.extraheader=GIT_AUTH_HEADER")
            );
            assert!(push_stdout.contains(&format!("::add-mask::{encoded}")));
        } else {
            assert!(!pushed, "{}", c.label);
            assert_eq!(before, after, "{}", c.label);
            assert_eq!(tags, "", "{}", c.label);
        }
    }
}

#[test]
fn the_ci_test_and_coverage_jobs_install_the_python_the_verifier_needs() {
    let (_, doc) = load("ci.yml");
    for name in ["test", "coverage"] {
        let setup = steps(job(&doc, name))
            .into_iter()
            .find(|step| {
                step.get("uses")
                    .and_then(Value::as_str)
                    .is_some_and(|uses| uses.starts_with("actions/setup-python@"))
            })
            .unwrap_or_else(|| panic!("{name} has no setup-python step"));
        assert_eq!(
            setup
                .get("with")
                .and_then(|with| with.get("python-version"))
                .and_then(Value::as_str),
            Some("3.12"),
            "{name}"
        );
    }
}

#[test]
fn the_bump_push_job_runs_on_a_runner_with_the_python_it_needs() {
    let (_, doc) = load("bump.yml");
    assert_eq!(
        job(&doc, "push").get("runs-on").and_then(Value::as_str),
        Some("ubuntu-24.04")
    );
}

#[cfg(unix)]
#[test]
fn the_verifier_python_has_tomllib() {
    let output = Command::new("python3")
        .args(["-I", "-c", "import tomllib"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "python3 3.11 or newer with tomllib is required on PATH (CI installs 3.12 with actions/setup-python): {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_job_outputs_and_environment_bindings_connect_the_release_handoffs() {
    let (_, publish_doc) = publish();
    let verify = job(&publish_doc, "verify");
    let outputs = verify.get("outputs").unwrap();
    assert_eq!(
        outputs.get("pending").and_then(Value::as_str),
        Some("${{ steps.verify.outputs.pending }}")
    );
    assert_eq!(
        outputs.get("has_pending").and_then(Value::as_str),
        Some("${{ steps.verify.outputs.has_pending }}")
    );
    assert!(steps(verify)
        .into_iter()
        .any(|s| s.get("id").and_then(Value::as_str) == Some("verify")));
    let upload = job(&publish_doc, "upload");
    let recompute = step_named(upload, "Recompute the pending crates");
    assert_eq!(
        recompute
            .get("env")
            .and_then(|e| e.get("PENDING"))
            .and_then(Value::as_str),
        Some("${{ needs.verify.outputs.pending }}")
    );
    assert_eq!(recompute.get("id").and_then(Value::as_str), Some("pending"));

    let (_, bump_doc) = load("bump.yml");
    let release = job(&bump_doc, "release");
    for key in ["commit", "tag", "tag_object"] {
        assert_eq!(
            release
                .get("outputs")
                .and_then(|o| o.get(key))
                .and_then(Value::as_str),
            Some(format!("${{{{ steps.release.outputs.{key} }}}}").as_str()),
            "{key}"
        );
    }
    assert_eq!(
        step_named(release, "Release")
            .get("id")
            .and_then(Value::as_str),
        Some("release")
    );
    let push_env = job(&bump_doc, "push").get("env").unwrap();
    for (name, key) in [
        ("COMMIT", "commit"),
        ("TAG", "tag"),
        ("TAG_OBJECT", "tag_object"),
    ] {
        assert_eq!(
            push_env.get(name).and_then(Value::as_str),
            Some(format!("${{{{ needs.release.outputs.{key} }}}}").as_str()),
            "{name}"
        );
    }
    assert_eq!(
        push_env.get("LEVEL").and_then(Value::as_str),
        Some("${{ inputs.level }}")
    );
}

#[cfg(unix)]
#[test]
fn the_verify_job_fetches_main_and_the_release_tag_itself() {
    let (_, doc) = publish();
    let script = run_of(step_named(
        job(&doc, "verify"),
        "Fetch main and the release tag",
    ));
    let (remote, _commit, tag_object) = origin_with_release(
        &REAL_BUMP,
        "taskfast-cli-v0.28.1",
        &[],
        "chore(release): v0.28.1",
    );
    git(
        &remote.work,
        &["push", "origin", "main", "taskfast-cli-v0.28.1"],
    );
    let stubs = spaced_tempdir();
    for (reference, expect_tag) in [
        ("refs/tags/taskfast-cli-v0.28.1", true),
        ("refs/heads/main", false),
    ] {
        let checkout = spaced_tempdir();
        git(checkout.path(), &["init", "-q", "-b", "scratch"]);
        git(
            checkout.path(),
            &["remote", "add", "origin", remote.bare.to_str().unwrap()],
        );
        let output = bash(
            &script,
            checkout.path(),
            stubs.path(),
            &[
                ("REF", reference),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ],
        );
        assert!(
            output.status.success(),
            "{reference}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let main = git(checkout.path(), &["rev-parse", "refs/remotes/origin/main"]);
        assert_eq!(
            main,
            git(&remote.bare, &["rev-parse", "main"]),
            "{reference}"
        );
        let mut lookup = Command::new("git");
        lookup
            .args([
                "rev-parse",
                "--verify",
                "-q",
                "refs/tags/taskfast-cli-v0.28.1",
            ])
            .current_dir(checkout.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for var in local_git_env() {
            lookup.env_remove(var);
        }
        let tag = lookup.output().unwrap();
        assert_eq!(tag.status.success(), expect_tag, "{reference}");
        if expect_tag {
            assert_eq!(String::from_utf8_lossy(&tag.stdout).trim(), tag_object);
        }
    }
}

#[test]
fn the_bundle_is_uploaded_and_downloaded_under_the_same_name_and_location() {
    let (_, doc) = load("bump.yml");
    let upload = steps(job(&doc, "release"))
        .into_iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/upload-artifact@"))
        })
        .unwrap();
    let download = steps(job(&doc, "push"))
        .into_iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/download-artifact@"))
        })
        .unwrap();
    let up = upload.get("with").unwrap();
    let down = download.get("with").unwrap();
    assert_eq!(
        up.get("path").and_then(Value::as_str),
        Some("release.bundle")
    );
    assert_eq!(up.get("name"), down.get("name"));
    assert_eq!(
        up.get("name").and_then(Value::as_str),
        Some("release-bundle")
    );
    assert!(
        up.get("retention-days").is_none(),
        "the bundle must outlive the release-main approval wait, so keep the repository default retention"
    );
}

#[cfg(unix)]
fn small_workspace(work: &Path) {
    let crates: [(&str, &str, &str, &str, &str); 5] = [
        ("taskfast-codegen", "version = \"0.4.0\"", "", "lib", ""),
        (
            "taskfast-client",
            "version = \"0.24.0\"",
            "taskfast-codegen = { workspace = true }",
            "lib",
            "",
        ),
        ("taskfast-chains", "version = \"0.1.0\"", "", "lib", ""),
        (
            "taskfast-agent",
            "version.workspace = true",
            "taskfast-client = { workspace = true }",
            "lib",
            "",
        ),
        (
            "taskfast-cli",
            "version.workspace = true",
            "taskfast-agent = { workspace = true }\ntaskfast-chains = { workspace = true }\ntaskfast-client = { workspace = true }",
            "main",
            "",
        ),
    ];
    for (name, version, deps, kind, _) in crates {
        let dir = work.join("crates").join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n\n[dependencies]\n{deps}\n"),
        )
        .unwrap();
        let file = if kind == "main" { "main.rs" } else { "lib.rs" };
        let body = if kind == "main" { "fn main() {}\n" } else { "" };
        std::fs::write(dir.join("src").join(file), body).unwrap();
    }
    std::fs::write(
        work.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/taskfast-codegen\", \"crates/taskfast-client\", \"crates/taskfast-chains\", \"crates/taskfast-agent\", \"crates/taskfast-cli\"]\n\n[workspace.package]\nversion = \"0.28.0\"\n\n[workspace.dependencies]\ntaskfast-codegen = { path = \"crates/taskfast-codegen\", version = \"0.4.0\" }\ntaskfast-client = { path = \"crates/taskfast-client\", version = \"0.24.0\" }\ntaskfast-chains = { path = \"crates/taskfast-chains\", version = \"0.1.0\" }\ntaskfast-agent = { path = \"crates/taskfast-agent\", version = \"0.28.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        work.join("CHANGELOG.md"),
        "# Changelog\n\n## Unreleased\n\n- a change\n",
    )
    .unwrap();
}

#[cfg(unix)]
fn cargo_in(dir: &Path, target: &Path, args: &[&str]) {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true");
    for var in local_git_env() {
        command.env_remove(var);
    }
    let status = command.status().unwrap();
    assert!(status.success(), "cargo {args:?} failed");
}

#[cfg(unix)]
#[test]
fn a_bump_and_lock_refresh_made_by_xtask_and_cargo_pass_the_push_gate() {
    let dir = spaced_tempdir();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    let target = dir.path().join("target");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(&work, &["init", "-b", "main"]);
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@example.invalid"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(&work, &["config", key, value]);
    }
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    small_workspace(&work);
    cargo_in(&work, &target, &["generate-lockfile", "--offline"]);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    git(&work, &["push", "origin", "main"]);
    git(&work, &["fetch", "origin"]);

    let status = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["bump", "patch"])
        .current_dir(&work)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_NET_OFFLINE", "true")
        .status()
        .unwrap();
    assert!(status.success());
    let version = "0.28.1";
    git(&work, &["add", "-A"]);
    git(
        &work,
        &["commit", "-m", &format!("chore(release): v{version}")],
    );
    let changed = git(&work, &["diff", "--name-only", "HEAD~1", "HEAD"]);
    assert!(changed.lines().any(|f| f == "Cargo.lock"), "{changed}");
    assert!(changed.lines().any(|f| f == "CHANGELOG.md"), "{changed}");
    let tag = format!("taskfast-cli-v{version}");
    git(&work, &["tag", "-a", &tag, "-m", "r"]);
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let tag_object = git(&work, &["rev-parse", &format!("refs/tags/{tag}")]);

    let (_, doc) = load("bump.yml");
    let bundle_script = run_of(step_named(
        job(&doc, "release"),
        "Bundle the release objects",
    ));
    let stubs = spaced_tempdir();
    let bundled = bash(&bundle_script, &work, stubs.path(), &[("TAG", &tag)]);
    assert!(
        bundled.status.success(),
        "{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    let runner = dir.path().join("runner");
    std::fs::create_dir_all(runner.join("artifact")).unwrap();
    std::fs::rename(
        work.join("release.bundle"),
        runner.join("artifact/release.bundle"),
    )
    .unwrap();

    let verify_script = run_of(step_named(
        job(&doc, "push"),
        "Import and verify the release",
    ));
    let main = git(&origin, &["rev-parse", "main"]);
    let env = [
        ("COMMIT", commit.as_str()),
        ("TAG", tag.as_str()),
        ("TAG_OBJECT", tag_object.as_str()),
        ("ORIGIN_URL", origin.to_str().unwrap()),
        ("RUNNER_TEMP", runner.to_str().unwrap()),
        ("LEVEL", "patch"),
        ("DISPATCH_SHA", main.as_str()),
    ];
    let verified = bash(&verify_script, &work, stubs.path(), &env);
    assert!(
        verified.status.success(),
        "the push gate rejected a bump and lock refresh made by xtask and cargo: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
}

#[cfg(unix)]
#[test]
fn the_upload_job_stops_when_the_release_tag_is_gone_or_moved() {
    let (_, doc) = publish();
    let upload = job(&doc, "upload");
    let step = step_named(upload, "Check the release tag is unchanged");
    assert!(!dump(step).contains("secrets."));
    assert_eq!(
        step.get("env")
            .and_then(|e| e.get("TAG_OBJECT"))
            .and_then(Value::as_str),
        Some("${{ needs.verify.outputs.tag_object }}")
    );
    assert_eq!(
        job(&doc, "verify")
            .get("outputs")
            .and_then(|o| o.get("tag_object"))
            .and_then(Value::as_str),
        Some("${{ steps.tag.outputs.tag_object }}")
    );
    let script = run_of(step);
    let dir = spaced_tempdir();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    write_exec(&stubs.join("git"), "printf '%s' \"$LS_REMOTE_OUT\"\n");
    let tag = "refs/tags/taskfast-cli-v1.2.3";
    let verified = "a".repeat(40);
    let moved = "b".repeat(40);
    let cases = [
        ("unchanged", format!("{verified}\t{tag}\n"), true),
        (
            "peeled line ignored",
            format!("{verified}\t{tag}\n{moved}\t{tag}^{{}}\n"),
            true,
        ),
        ("deleted", String::new(), false),
        ("moved", format!("{moved}\t{tag}\n"), false),
    ];
    for (label, listing, ok) in cases {
        let output = bash(
            &script,
            dir.path(),
            &stubs,
            &[
                ("REF", tag),
                ("REPO", "o/r"),
                ("TAG_OBJECT", verified.as_str()),
                ("LS_REMOTE_OUT", listing.as_str()),
            ],
        );
        assert_eq!(output.status.success(), ok, "{label}");
    }
    let output = bash(
        &script,
        dir.path(),
        &stubs,
        &[
            ("REF", "refs/heads/main"),
            ("REPO", "o/r"),
            ("TAG_OBJECT", ""),
            ("LS_REMOTE_OUT", ""),
        ],
    );
    assert!(!output.status.success(), "a branch ref never uploads");
}
