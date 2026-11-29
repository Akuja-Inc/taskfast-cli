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
    command.output().unwrap()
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
    assert!(dump(verify).contains("refs/remotes/origin/main"));
    let outputs = verify.get("outputs").unwrap();
    assert!(outputs.get("pending").is_some() && outputs.get("has_pending").is_some());
}

#[cfg(unix)]
#[test]
fn verify_publish_runs_with_the_right_arguments_for_each_trigger() {
    let (_, doc) = publish();
    let script = run_of(step_named(job(&doc, "verify"), "Verify publish"));
    let dir = tempfile::tempdir().unwrap();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let args_file = dir.path().join("args");
    write_exec(
        &stubs.join("cargo"),
        &format!("printf '%s\\n' \"$@\" > {}\n", args_file.display()),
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
fn publish_runs_are_serialized_per_ref_and_never_cancelled() {
    let (_, doc) = publish();
    let concurrency = doc.get("concurrency").unwrap();
    assert_eq!(
        concurrency.get("group").and_then(Value::as_str),
        Some("publish-crates-${{ github.ref }}")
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
    let dir = tempfile::tempdir().unwrap();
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
            ],
        )
    };
    let output = run("taskfast-a taskfast-b taskfast-c");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "pending=taskfast-a taskfast-c\n"
    );

    index_entry(&fixture, "taskfast-a", "200", &["1.0.0"]);
    index_entry(&fixture, "taskfast-c", "200", &["3.0.0"]);
    let output = run("taskfast-a taskfast-c");
    assert!(output.status.success());
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "pending=\n");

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
    let dir = tempfile::tempdir().unwrap();
    let stubs = dir.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let args_file = dir.path().join("args");
    write_exec(
        &stubs.join("cargo"),
        &format!("printf '%s\\n' \"$@\" > {}\n", args_file.display()),
    );
    let output = bash(
        &script,
        dir.path(),
        &stubs,
        &[("PENDING", "taskfast-a taskfast-b")],
    );
    assert!(output.status.success());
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
            "--no-verify"
        ]
    );
    let _ = std::fs::remove_file(&args_file);
    let output = bash(&script, dir.path(), &stubs, &[("PENDING", "")]);
    assert!(output.status.success());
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
fn the_inline_bash_publisher_is_gone() {
    let (text, _) = publish();
    for needle in [
        "already_published",
        "index_path",
        "publish_one",
        "pkg_version",
    ] {
        assert!(!text.contains(needle), "{needle}");
    }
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
    for banned in ["cargo", "rust-toolchain", "actions/checkout", "xtask"] {
        assert!(!text.contains(banned), "{banned}");
    }
    let holder = step_named(push, "Import, verify and push the release");
    assert!(dump(holder).contains("secrets.RELEASE_MAIN_PUSH_TOKEN"));
    assert_eq!(steps(push).len(), 2);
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
    command.args(args).current_dir(dir);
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
fn origin_with_release(changed: &[&str]) -> (Remote, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(work.join("crates/taskfast-chains")).unwrap();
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
    let files = [
        "Cargo.toml",
        "Cargo.lock",
        "CHANGELOG.md",
        "crates/taskfast-chains/Cargo.toml",
        "f",
        ".github/x.yml",
    ];
    std::fs::create_dir_all(work.join(".github")).unwrap();
    for file in files {
        std::fs::write(work.join(file), "1").unwrap();
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    git(&work, &["push", "origin", "main"]);
    git(&work, &["fetch", "origin"]);
    for file in changed {
        if let Some(path) = file.strip_prefix("rm:") {
            std::fs::remove_file(work.join(path)).unwrap();
        } else if let Some(path) = file.strip_prefix("new:") {
            std::fs::create_dir_all(work.join(path).parent().unwrap()).unwrap();
            std::fs::write(work.join(path), "1").unwrap();
        } else {
            std::fs::write(work.join(file), "2").unwrap();
        }
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "release"]);
    git(&work, &["tag", "-a", "taskfast-cli-v1.2.3", "-m", "r"]);
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let tag_object = git(&work, &["rev-parse", "refs/tags/taskfast-cli-v1.2.3"]);
    git(
        &work,
        &[
            "bundle",
            "create",
            "release.bundle",
            "refs/heads/main",
            "refs/tags/taskfast-cli-v1.2.3",
            "^refs/remotes/origin/main",
        ],
    );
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
#[test]
fn the_push_job_verifies_the_bundle_and_pushes_exactly_the_recorded_ids() {
    let (_, doc) = load("bump.yml");
    let script = run_of(step_named(
        job(&doc, "push"),
        "Import, verify and push the release",
    ));
    let stubs = tempfile::tempdir().unwrap();
    let release_files = [
        "Cargo.toml",
        "Cargo.lock",
        "CHANGELOG.md",
        "crates/taskfast-chains/Cargo.toml",
    ];

    struct Case<'a> {
        label: &'a str,
        changed: &'a [&'a str],
        commit: &'a str,
        tag_object: &'a str,
        tag: &'a str,
        token: &'a str,
        advance_origin: bool,
        expect_push: bool,
    }
    let wrong = "0".repeat(40);
    let tag = "taskfast-cli-v1.2.3";
    let cases = [
        Case {
            label: "a real bump",
            changed: &release_files,
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: true,
        },
        Case {
            label: "a source file",
            changed: &["f"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "a workflow file",
            changed: &[".github/x.yml"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "a bump plus a source file",
            changed: &["Cargo.toml", "f"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "a deleted release file",
            changed: &["rm:CHANGELOG.md"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "a new file at a release path",
            changed: &["new:crates/extra/Cargo.toml"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "a source file renamed onto a release path",
            changed: &["rm:f", "new:crates/renamed/Cargo.toml"],
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "different commit",
            changed: &release_files,
            commit: &wrong,
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "different tag object",
            changed: &release_files,
            commit: "",
            tag_object: &wrong,
            tag,
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "bad tag name",
            changed: &release_files,
            commit: "",
            tag_object: "",
            tag: "v1.2.3",
            token: "dummy",
            advance_origin: false,
            expect_push: false,
        },
        Case {
            label: "origin moved on",
            changed: &release_files,
            commit: "",
            tag_object: "",
            tag,
            token: "dummy",
            advance_origin: true,
            expect_push: false,
        },
        Case {
            label: "empty token",
            changed: &release_files,
            commit: "",
            tag_object: "",
            tag,
            token: "",
            advance_origin: false,
            expect_push: false,
        },
    ];
    for case in cases {
        let (fixture, real_commit, real_tag_object) = origin_with_release(case.changed);
        if case.advance_origin {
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
        let before = git(&fixture.bare, &["rev-parse", "main"]);
        let commit = if case.commit.is_empty() {
            real_commit.as_str()
        } else {
            case.commit
        };
        let tag_object = if case.tag_object.is_empty() {
            real_tag_object.as_str()
        } else {
            case.tag_object
        };
        let output = bash(
            &script,
            &fixture.work,
            stubs.path(),
            &[
                ("COMMIT", commit),
                ("TAG", case.tag),
                ("TAG_OBJECT", tag_object),
                ("ORIGIN_URL", fixture.bare.to_str().unwrap()),
                ("RELEASE_MAIN_PUSH_TOKEN", case.token),
            ],
        );
        let after = git(&fixture.bare, &["rev-parse", "main"]);
        let tags = git(&fixture.bare, &["tag", "--list"]);
        let err = String::from_utf8_lossy(&output.stderr);
        if case.expect_push {
            assert!(output.status.success(), "{}: {err}", case.label);
            assert_eq!(after, real_commit, "{}", case.label);
            assert_eq!(tags, "taskfast-cli-v1.2.3", "{}", case.label);
        } else {
            assert!(!output.status.success(), "{}: {err}", case.label);
            assert_eq!(before, after, "{}", case.label);
            assert_eq!(tags, "", "{}", case.label);
        }
    }
}
