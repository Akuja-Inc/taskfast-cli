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
    let condition = upload.get("if").and_then(Value::as_str).unwrap();
    for needle in [
        "!inputs.dry_run",
        "needs.verify.outputs.has_pending == 'true'",
        "startsWith(github.ref, 'refs/tags/taskfast-cli-v')",
    ] {
        assert!(condition.contains(needle), "{needle}: {condition}");
    }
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
fn the_registry_token_appears_only_in_the_upload_publish_step() {
    let (text, doc) = publish();
    assert_eq!(text.matches("CARGO_REGISTRY_TOKEN").count(), 2);
    assert_eq!(text.matches("secrets.").count(), 1);
    let upload = job(&doc, "upload");
    let holder = steps(upload)
        .into_iter()
        .find(|step| dump(step).contains("secrets.CARGO_REGISTRY_TOKEN"))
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
fn the_bump_workflow_delegates_to_xtask_release() {
    let (text, doc) = load("bump.yml");
    let runs: Vec<String> = steps(job(&doc, "bump"))
        .into_iter()
        .filter_map(|step| step.get("run").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let joined = runs.join("\n");
    assert!(joined.contains("cargo xtask release \"$LEVEL\" --push"));
    for banned in ["git tag", "git push", "git commit", "xtask bump"] {
        assert!(!joined.contains(banned), "{banned}");
    }
    assert!(text.contains("RELEASE_PLZ_TOKEN"));
}
