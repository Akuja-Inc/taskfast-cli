// SPDX-License-Identifier: MIT

#![allow(missing_docs)]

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
fn the_verify_checkout_fetches_full_history() {
    let (_, doc) = publish();
    let checkout = steps(job(&doc, "verify"))
        .into_iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        })
        .unwrap();
    assert_eq!(
        checkout
            .get("with")
            .and_then(|w| w.get("fetch-depth"))
            .and_then(Value::as_u64),
        Some(0)
    );
}

#[test]
fn the_verify_job_requires_the_release_tag_unless_dry_run() {
    let (_, doc) = publish();
    let text = dump(job(&doc, "verify"));
    for needle in [
        "verify-publish",
        "--require-tag",
        "--recover",
        "--github-output",
        "inputs.dry_run",
    ] {
        assert!(text.contains(needle), "{needle}");
    }
    assert!(text.contains("refs/remotes/origin/main"));
    let outputs = job(&doc, "verify").get("outputs").unwrap();
    assert!(outputs.get("pending").is_some() && outputs.get("has_pending").is_some());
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
fn the_upload_job_publishes_without_rebuilding_and_without_a_cache() {
    let (_, doc) = publish();
    let upload = job(&doc, "upload");
    let text = dump(upload);
    assert!(!text.contains("rust-cache"));
    let publish_step = steps(upload)
        .into_iter()
        .find(|step| dump(step).contains("cargo publish"))
        .unwrap();
    let run = publish_step.get("run").and_then(Value::as_str).unwrap();
    assert!(run.contains("--no-verify") && run.contains("--locked"));
    assert!(run.contains("^taskfast-[a-z0-9-]+$"));
    let checkout = steps(upload)
        .into_iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        })
        .unwrap();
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
    assert!(holder
        .get("run")
        .and_then(Value::as_str)
        .unwrap()
        .contains("cargo publish"));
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
    for needle in ["already_published", "index_path", "publish_one", "curl "] {
        assert!(!text.contains(needle), "{needle}");
    }
}

#[test]
fn the_bump_workflow_keeps_the_pat_out_of_the_release_and_checkout_steps() {
    let (text, doc) = load("bump.yml");
    assert_eq!(text.matches("secrets.").count(), 1);
    let bump = job(&doc, "bump");
    let all = steps(bump);
    let holder = all
        .iter()
        .find(|step| dump(step).contains("secrets.RELEASE_PLZ_TOKEN"))
        .unwrap();
    let run = holder.get("run").and_then(Value::as_str).unwrap();
    assert!(run.contains("push --atomic --no-follow-tags origin"));
    assert!(
        run.contains("\"$sha:refs/heads/main\"") && run.contains("\"$tag_object:refs/tags/$tag\"")
    );
    let release = all
        .iter()
        .find(|step| {
            step.get("run").and_then(Value::as_str) == Some("cargo xtask release \"$LEVEL\"")
        })
        .unwrap();
    assert!(!dump(release).contains("secrets."));
    let checkout = all
        .iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        })
        .unwrap();
    let with = checkout.get("with").unwrap();
    assert_eq!(
        with.get("persist-credentials").and_then(Value::as_bool),
        Some(false)
    );
    assert!(with.get("token").is_none());
    let permissions = doc.get("permissions").unwrap();
    assert_eq!(
        permissions.get("contents").and_then(Value::as_str),
        Some("read")
    );
    for (i, step) in all.iter().enumerate() {
        if let Some(run) = step.get("run").and_then(Value::as_str) {
            if !std::ptr::eq(*step, *holder) {
                for banned in ["git tag", "git push", "git commit", "xtask bump", "--push"] {
                    assert!(!run.contains(banned), "step {i}: {banned}");
                }
            }
        }
    }
}
