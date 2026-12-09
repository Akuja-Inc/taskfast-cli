// SPDX-License-Identifier: MIT

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::{version_groups, BumpLevel};

pub(crate) const CRATES_IO_INDEX: &str = "https://index.crates.io";
const CLI_PACKAGE: &str = "taskfast-cli";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexStatus {
    Published,
    New,
}

pub(crate) trait RegistryIndex {
    fn status(&self, krate: &str, version: &str) -> Result<IndexStatus>;
}

pub(crate) struct SparseHttpIndex {
    base: String,
    client: reqwest::blocking::Client,
}

impl SparseHttpIndex {
    pub(crate) fn new(base: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("xtask-verify-publish")
            .build()
            .context("build index client")?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            client,
        })
    }
}

fn index_path(krate: &str) -> String {
    let name = krate.to_ascii_lowercase();
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

fn parse_index_body(krate: &str, version: &str, body: &str) -> Result<IndexStatus> {
    let mut lines: Vec<&str> = body.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.is_empty() {
        bail!("index record for `{krate}` is empty");
    }
    let mut found = false;
    for (i, line) in lines.iter().enumerate() {
        let n = i + 1;
        let record: Value = serde_json::from_str(line)
            .with_context(|| format!("index line {n} for `{krate}` is not JSON"))?;
        if record.get("name").and_then(Value::as_str) != Some(krate) {
            bail!("index line {n} for `{krate}` names another crate");
        }
        let vers = record
            .get("vers")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .with_context(|| format!("index line {n} for `{krate}` has no `vers` string"))?;
        found |= vers == version;
    }
    Ok(if found {
        IndexStatus::Published
    } else {
        IndexStatus::New
    })
}

impl RegistryIndex for SparseHttpIndex {
    fn status(&self, krate: &str, version: &str) -> Result<IndexStatus> {
        let url = format!("{}/{}", self.base, index_path(krate));
        let response = self
            .client
            .get(&url)
            .send()
            .with_context(|| format!("GET {url}"))?;
        let code = response.status();
        if code == reqwest::StatusCode::NOT_FOUND {
            return Ok(IndexStatus::New);
        }
        if code != reqwest::StatusCode::OK {
            bail!("GET {url} returned {code}");
        }
        let body = response
            .text()
            .with_context(|| format!("read body of {url}"))?;
        parse_index_body(krate, version, &body)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) publishable: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkspaceMeta {
    pub(crate) root: PathBuf,
    pub(crate) members: Vec<Member>,
}

impl WorkspaceMeta {
    pub(crate) fn from_json(root: &Path, json: &str) -> Result<Self> {
        let doc: Value = serde_json::from_str(json).context("parse cargo metadata")?;
        let packages = doc
            .get("packages")
            .and_then(Value::as_array)
            .context("cargo metadata has no `packages` array")?;
        let members = packages
            .iter()
            .map(|package| {
                let field = |key: &str| {
                    package
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .with_context(|| format!("package has no `{key}`"))
                };
                let publishable = match package.get("publish") {
                    None | Some(Value::Null) => true,
                    Some(Value::Array(registries)) => registries
                        .iter()
                        .any(|registry| registry.as_str() == Some("crates-io")),
                    Some(other) => bail!("unexpected `publish` value: {other}"),
                };
                Ok(Member {
                    name: field("name")?,
                    version: field("version")?,
                    publishable,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            root: root.to_path_buf(),
            members,
        })
    }

    pub(crate) fn load(root: &Path) -> Result<Self> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(&cargo)
            .args(["metadata", "--no-deps", "--format-version", "1", "--locked"])
            .current_dir(root)
            .output()
            .with_context(|| format!("spawn {}", cargo.to_string_lossy()))?;
        if !output.status.success() {
            bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Self::from_json(root, &String::from_utf8_lossy(&output.stdout))
    }

    fn cli_version(&self) -> Result<&str> {
        self.members
            .iter()
            .find(|m| m.name == CLI_PACKAGE)
            .map(|m| m.version.as_str())
            .with_context(|| format!("workspace has no `{CLI_PACKAGE}` package"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifyPlan {
    pub(crate) cli_version: String,
    pub(crate) pending: Vec<String>,
}

pub(crate) fn plan_publish(
    meta: &WorkspaceMeta,
    index: &dyn RegistryIndex,
    recover: bool,
    required_tag_ref: Option<&str>,
    check_ancestry_main: bool,
) -> Result<VerifyPlan> {
    let publishable: Vec<&Member> = meta.members.iter().filter(|m| m.publishable).collect();
    if publishable.is_empty() {
        bail!("workspace has no publishable members");
    }
    let cli_version = meta.cli_version()?.to_owned();

    if let Some(tag_ref) = required_tag_ref {
        let expected = format!("refs/tags/taskfast-cli-v{cli_version}");
        if tag_ref != expected {
            bail!("tag ref `{tag_ref}` is not `{expected}`");
        }
        let kind = git(&meta.root, &["cat-file", "-t", tag_ref])
            .with_context(|| format!("`{tag_ref}` does not exist"))?;
        if kind != "tag" {
            bail!("`{tag_ref}` is a {kind}, not an annotated tag");
        }
        let target = git(&meta.root, &["rev-parse", &format!("{tag_ref}^{{commit}}")])?;
        let head = git(&meta.root, &["rev-parse", "HEAD"])?;
        if target != head {
            bail!("`{tag_ref}` points to {target}, not HEAD ({head})");
        }
    }
    if check_ancestry_main {
        git(
            &meta.root,
            &[
                "merge-base",
                "--is-ancestor",
                "HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .context("HEAD is not an ancestor of origin/main")?;
    }

    let mut published = Vec::new();
    let mut pending = Vec::new();
    for member in publishable {
        match index.status(&member.name, &member.version)? {
            IndexStatus::Published => published.push(member.name.clone()),
            IndexStatus::New => pending.push(member.name.clone()),
        }
    }
    if !published.is_empty() && !recover {
        bail!(
            "already published at this version: {}. To resume a partly published release, dispatch publish-crates on the release tag with recover=true (gh workflow run publish-crates.yml --ref taskfast-cli-vX.Y.Z -f recover=true); `verify-publish --recover` only checks locally and does not upload. A failed bump cannot be resumed, because those versions are already released",
            published.join(", ")
        );
    }
    Ok(VerifyPlan {
        cli_version,
        pending,
    })
}

pub(crate) fn dry_run_args(plan: &VerifyPlan) -> Option<Vec<String>> {
    if plan.pending.is_empty() {
        return None;
    }
    let mut args = vec!["publish".to_owned()];
    for name in &plan.pending {
        args.push("-p".to_owned());
        args.push(name.clone());
    }
    args.extend([
        "--locked".to_owned(),
        "--registry".to_owned(),
        "crates-io".to_owned(),
        "--dry-run".to_owned(),
    ]);
    Some(args)
}

pub(crate) fn verify_publish(
    meta: &WorkspaceMeta,
    index: &dyn RegistryIndex,
    recover: bool,
    required_tag_ref: Option<&str>,
    check_ancestry_main: bool,
    run_cargo: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<VerifyPlan> {
    let plan = plan_publish(meta, index, recover, required_tag_ref, check_ancestry_main)?;
    if let Some(args) = dry_run_args(&plan) {
        run_cargo(&args).context("cargo publish --dry-run failed")?;
    }
    Ok(plan)
}

fn write_github_output(file: &mut std::fs::File, path: &Path, plan: &VerifyPlan) -> Result<()> {
    append_record(
        file,
        &format!(
            "pending={}\nhas_pending={}\n",
            plan.pending.join(" "),
            !plan.pending.is_empty()
        ),
    )
    .with_context(|| format!("write {}", path.display()))
}

fn run_cargo_in(dir: &Path, target_dir: &Path, args: &[String]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(&cargo)
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .status()
        .with_context(|| format!("spawn {}", cargo.to_string_lossy()))?;
    if !status.success() {
        bail!("`cargo {}` failed with {status}", args.join(" "));
    }
    Ok(())
}

fn with_pinned_checkout<T>(
    root: &Path,
    sha: &str,
    f: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let dir = tempfile::Builder::new()
        .prefix("xtask-verify-")
        .tempdir()
        .context("create a temporary checkout directory")?;
    let checkout = dir.path().join("checkout");
    let checkout_arg = checkout.to_string_lossy().into_owned();
    git(
        root,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            &checkout_arg,
            sha,
        ],
    )
    .context("check out the verified commit")?;
    let result = f(&checkout);
    let removed = git(root, &["worktree", "remove", "--force", &checkout_arg]);
    let value = result?;
    removed.context("remove the temporary checkout")?;
    Ok(value)
}

pub(crate) fn verify_pinned(
    root: &Path,
    sha: &str,
    index: &dyn RegistryIndex,
    recover: bool,
    required_tag_ref: Option<&str>,
    run_cargo: &mut dyn FnMut(&Path, &[String]) -> Result<()>,
) -> Result<VerifyPlan> {
    with_pinned_checkout(root, sha, |checkout| {
        let meta = WorkspaceMeta::load(checkout)?;
        verify_publish(
            &meta,
            index,
            recover,
            required_tag_ref,
            required_tag_ref.is_some(),
            &mut |args| run_cargo(checkout, args),
        )
    })
}

fn default_target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from)
}

pub(crate) fn run_verify_publish(
    root: &Path,
    recover: bool,
    require_tag: Option<&str>,
    github_output: Option<&Path>,
) -> Result<()> {
    let mut output_file = github_output
        .map(|path| open_output(root, path))
        .transpose()?;
    let index = SparseHttpIndex::new(CRATES_IO_INDEX)?;
    let target = default_target_dir(root);
    let sha = git(root, &["rev-parse", "HEAD^{commit}"])?;
    let plan = verify_pinned(
        root,
        &sha,
        &index,
        recover,
        require_tag,
        &mut |dir, args| run_cargo_in(dir, &target, args),
    )?;
    eprintln!(
        "verify-publish: taskfast-cli {} pending: [{}]",
        plan.cli_version,
        plan.pending.join(" ")
    );
    if let (Some(file), Some(path)) = (output_file.as_mut(), github_output) {
        write_github_output(file, path, &plan)?;
    }
    Ok(())
}

fn local_env_vars() -> &'static [String] {
    static VARS: OnceLock<Vec<String>> = OnceLock::new();
    VARS.get_or_init(|| {
        let Ok(out) = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    })
}

fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.args(args).current_dir(root);
    for var in local_env_vars() {
        command.env_remove(var);
    }
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

fn git_raw(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_command(root, args)
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim(),
            match String::from_utf8_lossy(&output.stdout).trim() {
                "" => String::new(),
                out => format!("\n{out}"),
            }
        );
    }
    Ok(output.stdout)
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_raw(root, args)?)
        .trim()
        .to_owned())
}

fn release_files(lock: bool) -> Vec<&'static str> {
    let mut files: BTreeSet<&'static str> = version_groups()
        .iter()
        .flat_map(|group| group.iter().map(|site| site.file))
        .collect();
    files.insert("CHANGELOG.md");
    if lock {
        files.insert("Cargo.lock");
    }
    files.into_iter().collect()
}

fn ensure_single_destination(root: &Path) -> Result<String> {
    single_destination(root).map(|(fingerprint, _)| fingerprint)
}

fn single_destination(root: &Path) -> Result<(String, String)> {
    let fetch = git_raw(root, &["remote", "get-url", "origin"])?;
    let push = git_raw(root, &["remote", "get-url", "--push", "--all", "origin"])?;
    if push != fetch
        || push
            .strip_suffix(b"\n")
            .is_none_or(|url| url.contains(&b'\n'))
    {
        bail!("origin must have one push URL equal to its fetch URL; the URLs are not shown because they may contain credentials");
    }
    let url = String::from_utf8(push[..push.len() - 1].to_vec())
        .context("the push URL of origin is not UTF-8")?;
    Ok((fingerprint(root, &push)?, url))
}

fn fingerprint(root: &Path, bytes: &[u8]) -> Result<String> {
    let mut child = git_command(root, &["hash-object", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("spawn git hash-object")?;
    child
        .stdin
        .take()
        .context("git hash-object stdin")?
        .write_all(bytes)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("git hash-object failed");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn check_tag_object(root: &Path, tag_object: &str, sha: &str) -> Result<()> {
    let kind = git(root, &["cat-file", "-t", tag_object])?;
    if kind != "tag" {
        bail!("release tag object {tag_object} is a {kind}, not an annotated tag");
    }
    let target = git(root, &["rev-parse", &format!("{tag_object}^{{commit}}")])?;
    if target != sha {
        bail!("release tag object {tag_object} points to {target}, not the verified commit {sha}");
    }
    Ok(())
}

fn ensure_visible_release_paths(root: &Path) -> Result<()> {
    let mut args = vec!["ls-files", "-v", "--"];
    args.extend(release_files(true));
    let hidden: Vec<String> = git(root, &args)?
        .lines()
        .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase() || c == 'S'))
        .map(|line| line.get(2..).unwrap_or(line).to_owned())
        .collect();
    if !hidden.is_empty() {
        bail!(
            "release paths are marked assume-unchanged or skip-worktree, which hides edits from git status: {}",
            hidden.join(", ")
        );
    }
    Ok(())
}

fn ensure_clean(root: &Path) -> Result<()> {
    if !git(root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        bail!("working tree is not clean");
    }
    Ok(())
}

fn check_release_preconditions(root: &Path) -> Result<(String, String)> {
    let head_ref = git(root, &["symbolic-ref", "HEAD"]).context("HEAD is not on a branch")?;
    if head_ref != "refs/heads/main" {
        bail!("release must run on main, HEAD is {head_ref}");
    }
    let destination = ensure_single_destination(root)?;
    ensure_visible_release_paths(root)?;
    ensure_clean(root)?;
    git(
        root,
        &[
            "fetch",
            "--no-tags",
            "--no-prune",
            "--refmap=",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )
    .context("fetch origin main")?;
    ensure_clean(root)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let remote = git(root, &["rev-parse", "refs/remotes/origin/main"])?;
    if head != remote {
        bail!("main ({head}) is not at origin/main ({remote})");
    }
    Ok((head, destination))
}

fn ensure_main_at(root: &Path, tip: &str) -> Result<()> {
    let branch = git(root, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
    let head = git(root, &["rev-parse", "HEAD"])?;
    if branch != "refs/heads/main" || head != tip {
        bail!("expected refs/heads/main at {tip}, found `{branch}` at {head}");
    }
    Ok(())
}

fn check_commit_parent(root: &Path, sha: &str, orig_head: &str) -> Result<()> {
    let line = git(root, &["rev-list", "--parents", "-n", "1", sha])?;
    let ids: Vec<&str> = line.split_whitespace().collect();
    if ids.len() != 2 || ids[1] != orig_head {
        bail!(
            "release commit {sha} must have exactly one parent, {orig_head}; found [{}]",
            ids.iter().skip(1).copied().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(())
}

fn check_commit_contents(root: &Path, sha: &str, files: &[&str]) -> Result<()> {
    let changed = git(
        root,
        &["diff-tree", "--no-commit-id", "--name-only", "-r", sha],
    )?;
    let extra: Vec<&str> = changed
        .lines()
        .filter(|path| !files.contains(path))
        .collect();
    if !extra.is_empty() {
        bail!(
            "release commit {sha} contains files outside the release paths: {}",
            extra.join(", ")
        );
    }
    Ok(())
}

fn push_args(remote: &str, sha: &str, tag_object: &str, version: &str) -> Vec<String> {
    [
        "push".to_owned(),
        "--atomic".to_owned(),
        "--no-follow-tags".to_owned(),
        remote.to_owned(),
        format!("{sha}:refs/heads/main"),
        format!("{tag_object}:refs/tags/taskfast-cli-v{version}"),
    ]
    .to_vec()
}

fn guarded(tag_object: &str, version: &str, destination: &str) -> String {
    format!(
        "url=$(git remote get-url --push --all origin) && [ \"$(printf '%s\\n' \"$url\" | git hash-object --stdin)\" = {destination} ] && [ \"$(git rev-parse --verify refs/tags/taskfast-cli-v{version})\" = {tag_object} ] && "
    )
}

fn guarded_push(sha: &str, tag_object: &str, version: &str, destination: &str) -> String {
    format!(
        "{}git {}",
        guarded(tag_object, version, destination),
        push_args("\"$url\"", sha, tag_object, version).join(" ")
    )
}

fn publish_instructions(sha: &str, tag_object: &str, version: &str, destination: &str) -> String {
    format!(
        "To publish, run this guard, which reads the push URL of origin once, pushes only if that URL is the one the preflight checked and the local tag is still the verified tag object, and pushes to that same URL: {}",
        guarded_push(sha, tag_object, version, destination)
    )
}

fn check_instructions(tag_object: &str, version: &str, destination: &str) -> String {
    format!(
        "{}git ls-remote \"$url\" refs/heads/main refs/tags/taskfast-cli-v{version}",
        guarded(tag_object, version, destination)
    )
}

fn commit_release(root: &Path, files: &[&str], version: &str) -> Result<()> {
    let message = format!("chore(release): v{version}");
    let mut args = vec!["commit", "-m", &message, "--"];
    args.extend(files.iter().copied());
    git(root, &args).map(|_| ())
}

fn moved_head_hint(root: &Path, orig_head: &str) -> String {
    let head = git(root, &["rev-parse", "HEAD"]).unwrap_or_default();
    let branch = git(root, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
    format!(
        "the release command failed, but `{branch}` is now at {head}, not the starting commit {orig_head}, so a commit may have been made.\nNothing was reset, restored, tagged or pushed. Inspect before doing anything else: git log --oneline {orig_head}..HEAD and git status.",
    )
}

fn undo_hint(
    orig_head: &str,
    release_commit: Option<&str>,
    files: &[&str],
    version: Option<&str>,
) -> String {
    let wrote = format!(
        "the release command wrote these files: {}.\nNothing was reset or restored; the checkout is as it was when the command failed.\nStarting commit: {orig_head}.\nFirst check that you are on the branch you expect (git branch --show-current) and review git status.",
        files.join(", ")
    );
    let steps = match release_commit {
        None => format!(
            "\nNo release commit was made. To put just these paths back, save any local changes to them, then run:\n  git restore --source={orig_head} --staged --worktree -- {}\nThen run the release command again.",
            files.join(" ")
        ),
        Some(sha) => {
            let tag = match version {
                Some(v) => format!("\n  git tag -d taskfast-cli-v{v}"),
                None => String::new(),
            };
            format!(
                "\nRelease commit: {sha}. It leaves main ahead of origin/main, so the release command refuses to run again until main is back at {orig_head}.\nTo retry: confirm you are on main, that `git log --oneline {orig_head}..HEAD` lists only {sha}, and that git status is clean. Then run:\n  git reset --keep {orig_head}{tag}\nThen run the release command again. If other commits are listed, keep them and do not reset."
            )
        }
    };
    format!("{wrote}{steps}")
}

#[derive(Debug, Clone)]
pub(crate) struct ReleaseOutcome {
    pub(crate) version: String,
    pub(crate) sha: String,
    pub(crate) tag_object: String,
}

pub(crate) fn release(
    root: &Path,
    level: BumpLevel,
    lock: bool,
    push: bool,
    verify: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<ReleaseOutcome> {
    let (orig_head, destination) = check_release_preconditions(root)?;
    let files = release_files(lock);
    let mut release_commit: Option<String> = None;
    let mut tagged: Option<String> = None;
    let mut unexpected_commit = false;
    let mut tag_rejected = false;
    let mut destination_changed: Option<String> = None;
    let mut push_attempt: Option<(String, String)> = None;

    let outcome = (|| -> Result<(String, String, String)> {
        ensure_clean(root)?;
        ensure_main_at(root, &orig_head)?;
        let version = crate::run_bump(root, level, !lock, false)?;
        ensure_main_at(root, &orig_head)?;
        commit_release(root, &files, &version)?;
        let sha = git(root, &["rev-parse", "HEAD"])?;
        release_commit = Some(sha.clone());
        if let Err(err) = check_commit_parent(root, &sha, &orig_head)
            .and_then(|()| check_commit_contents(root, &sha, &files))
        {
            unexpected_commit = true;
            return Err(err);
        }
        let verified = verify(&sha)?;
        if verified != version {
            bail!("verified version {verified} differs from the release version {version}");
        }
        let branch = git(root, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
        let head = git(root, &["rev-parse", "HEAD"])?;
        if branch != "refs/heads/main" || head != sha {
            bail!("HEAD moved during verification ({branch} at {head}, release commit is {sha})");
        }
        let tag = format!("taskfast-cli-v{version}");
        git(
            root,
            &["tag", "-a", &tag, "-m", &format!("Release {version}"), &sha],
        )?;
        tagged = Some(version.clone());
        let tag_object = git(root, &["rev-parse", &format!("refs/tags/{tag}")])?;
        if let Err(err) = check_tag_object(root, &tag_object, &sha) {
            tag_rejected = true;
            return Err(err);
        }
        if push {
            let (checked, url) = single_destination(root)?;
            if checked != destination {
                destination_changed = Some(tag_object.clone());
                bail!("origin changed since the preflight check; refusing to push to a destination that was not checked");
            }
            let args = push_args(&url, &sha, &tag_object, &version);
            push_attempt = Some((sha.clone(), tag_object.clone()));
            git(root, &args.iter().map(String::as_str).collect::<Vec<_>>()).map_err(|err| {
                anyhow!(
                    "atomic push of main and the release tag failed: {}",
                    format!("{err:#}").replace(&url, "<origin>")
                )
            })?;
        }
        Ok((version, sha, tag_object))
    })();
    let (version, sha, tag_object) = match outcome {
        Ok(done) => done,
        Err(err) => {
            let hint = if let (Some((sha, tag_object)), Some(version)) = (&push_attempt, &tagged) {
                format!(
                    "the push failed, but the remote may have accepted it before the error.\nKeep the verified release commit {sha} and tag taskfast-cli-v{version}; do not reset, delete or rerun anything yet.\nCheck both remote refs first: {}\nIf either command is refused, origin no longer has the push URL that was checked at the start (git remote -v shows the current one); restore that origin first, and run the commands only while the tag still is object {tag_object}.\nIf neither landed, retry the same push: {}\nStarting commit: {orig_head}.",
                    check_instructions(tag_object, version, &destination),
                    guarded_push(sha, tag_object, version, &destination)
                )
            } else if let (Some(sha), true) = (&release_commit, unexpected_commit) {
                format!(
                    "nothing was verified, tagged, pushed, reset or restored.\nInspect the release commit before doing anything else: git show --stat {sha}\nStarting commit: {orig_head}."
                )
            } else if let (Some(version), true) = (&tagged, tag_rejected) {
                format!(
                    "the release tag taskfast-cli-v{version} failed validation. Another operation may own it, so it was left in place and nothing was pushed, reset or restored.\nInspect it before doing anything else: git show refs/tags/taskfast-cli-v{version}\nStarting commit: {orig_head}."
                )
            } else if let (Some(sha), Some(version), Some(tag_object)) =
                (&release_commit, &tagged, &destination_changed)
            {
                format!(
                    "origin changed before the push, so nothing was pushed, reset or restored.\nThe local release commit {sha} and tag taskfast-cli-v{version} were left in place; a signing tool may have replaced the tag.\nInspect the tag first: git rev-parse --verify refs/tags/taskfast-cli-v{version} must print {tag_object}.\nRestore the origin that was checked at the start (git remote -v shows the current one). Run the command below only after that, and only if the tag still is object {tag_object}; the command checks this itself and pushes that object.\n{}\nStarting commit: {orig_head}.",
                    publish_instructions(sha, tag_object, version, &destination)
                )
            } else if release_commit.is_none() && ensure_main_at(root, &orig_head).is_err() {
                moved_head_hint(root, &orig_head)
            } else {
                undo_hint(
                    &orig_head,
                    release_commit.as_deref(),
                    &files,
                    tagged.as_deref(),
                )
            };
            return Err(err.context(format!("release failed; {hint}")));
        }
    };

    if push {
        eprintln!("release: pushed main and taskfast-cli-v{version}");
    } else {
        eprintln!(
            "release: committed and tagged taskfast-cli-v{version} locally. {}",
            publish_instructions(&sha, &tag_object, &version, &destination)
        );
    }
    Ok(ReleaseOutcome {
        version,
        sha,
        tag_object,
    })
}

pub(crate) fn run_release(
    root: &Path,
    level: BumpLevel,
    push: bool,
    github_output: Option<&Path>,
) -> Result<()> {
    let index = SparseHttpIndex::new(CRATES_IO_INDEX)?;
    let target = default_target_dir(root);
    run_release_with(root, level, true, push, github_output, &mut |sha| {
        verify_pinned(root, sha, &index, false, None, &mut |dir, args| {
            run_cargo_in(dir, &target, args)
        })
        .map(|plan| plan.cli_version)
    })
}

pub(crate) fn run_release_with(
    root: &Path,
    level: BumpLevel,
    lock: bool,
    push: bool,
    github_output: Option<&Path>,
    verify: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<()> {
    let mut output_file = github_output
        .map(|path| open_output(root, path))
        .transpose()?;
    let outcome = release(root, level, lock, push, verify)?;
    if let (Some(file), Some(path)) = (output_file.as_mut(), github_output) {
        write_release_output(file, path, &outcome)?;
    }
    Ok(())
}

#[cfg(unix)]
fn check_output_handle(file: &std::fs::File, path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("--github-output {} is not a regular file", path.display());
    }
    if meta.nlink() > 1 {
        bail!(
            "--github-output {} is a hard link shared with another path; use a file with one link",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn git_metadata_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for flag in ["--git-dir", "--git-common-dir"] {
        let mut raw = git_raw(root, &["rev-parse", flag])
            .with_context(|| format!("resolve the git directory ({flag})"))?;
        if raw.last() == Some(&b'\n') {
            raw.pop();
        }
        let found = PathBuf::from(std::ffi::OsString::from_vec(raw));
        let absolute = if found.is_absolute() {
            found
        } else {
            root.join(found)
        };
        let resolved = absolute
            .canonicalize()
            .with_context(|| format!("resolve the git directory {}", absolute.display()))?;
        if !dirs.contains(&resolved) {
            dirs.push(resolved);
        }
    }
    Ok(dirs)
}

fn output_platform_check(is_unix: bool, path: &Path) -> Result<()> {
    if !is_unix {
        bail!(
            "--github-output {} is only supported on Unix: the checked directory-relative open it needs is not available here",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn open_output(root: &Path, path: &Path) -> Result<std::fs::File> {
    output_platform_check(cfg!(unix), path)?;
    #[cfg(unix)]
    {
        open_output_with(root, path, &mut || {})
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        bail!("--github-output is only supported on Unix")
    }
}

#[cfg(unix)]
fn open_output_with(
    root: &Path,
    path: &Path,
    after_validation: &mut dyn FnMut(),
) -> Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;

    use rustix::fs::{open, openat, Mode, OFlags};
    use rustix::io::Errno;

    let identity = |meta: &std::fs::Metadata| (meta.dev(), meta.ino());
    let mut forbidden: Vec<((u64, u64), String)> = Vec::new();
    for dir in git_metadata_dirs(root)? {
        let meta = std::fs::metadata(&dir)
            .with_context(|| format!("inspect the git directory {}", dir.display()))?;
        forbidden.push((
            identity(&meta),
            format!("a git directory ({})", dir.display()),
        ));
    }
    let top = std::fs::metadata(root).with_context(|| format!("inspect {}", root.display()))?;
    forbidden.push((identity(&top), "the working tree".to_owned()));

    {
        use std::os::unix::ffi::OsStrExt;
        let raw = path.as_os_str().as_bytes();
        if raw.ends_with(b"/") || raw.ends_with(b"/.") {
            bail!(
                "--github-output {} names a directory; give a file path",
                path.display()
            );
        }
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("current directory")?
            .join(path)
    };
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        bail!("--github-output {} has no file name", path.display());
    };
    if name.to_string_lossy().eq_ignore_ascii_case(".git") {
        bail!(
            "--github-output {} is a .git entry, which Git reads as repository metadata; use another file name",
            path.display()
        );
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let dir = open(parent, dir_flags, Mode::empty()).with_context(|| {
        format!(
            "open the directory of --github-output {} before releasing",
            path.display()
        )
    })?;
    let dir = std::fs::File::from(dir);
    let mut current = dir.try_clone().context("duplicate the directory handle")?;
    loop {
        let here = identity(&current.metadata().context("inspect the output directory")?);
        if let Some((_, label)) = forbidden.iter().find(|(id, _)| *id == here) {
            bail!(
                "--github-output {} is inside {label}; use a path outside it, such as $GITHUB_OUTPUT",
                path.display()
            );
        }
        let up = openat(&current, "..", dir_flags, Mode::empty())
            .context("walk up from the output directory")?;
        let up = std::fs::File::from(up);
        if identity(&up.metadata().context("inspect a parent directory")?) == here {
            break;
        }
        current = up;
    }

    after_validation();

    let fd = openat(
        &dir,
        name,
        OFlags::RDWR | OFlags::APPEND | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|errno| {
        if errno == Errno::LOOP {
            anyhow::anyhow!(
                "--github-output {} is a symlink; use a regular file",
                path.display()
            )
        } else {
            anyhow::Error::new(std::io::Error::from(errno))
                .context(format!("open {} before releasing", path.display()))
        }
    })?;
    let file = std::fs::File::from(fd);
    check_output_handle(&file, path)?;
    Ok(file)
}

fn append_record(file: &mut std::fs::File, record: &str) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    if file.metadata()?.len() > 0 {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(record.as_bytes())
}

fn write_release_output(
    file: &mut std::fs::File,
    path: &Path,
    outcome: &ReleaseOutcome,
) -> Result<()> {
    append_record(
        file,
        &format!(
            "version={}\ncommit={}\ntag=taskfast-cli-v{}\ntag_object={}\n",
            outcome.version, outcome.sha, outcome.version, outcome.tag_object
        ),
    )
    .with_context(|| {
        format!(
            "write {} failed after release commit {} and tag taskfast-cli-v{} were created; they are not undone",
            path.display(),
            outcome.sha,
            outcome.version
        )
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::net::TcpListener;

    use super::*;

    struct FakeIndex(BTreeMap<(String, String), Result<IndexStatus, String>>);

    impl FakeIndex {
        fn new(entries: &[(&str, &str, IndexStatus)]) -> Self {
            Self(
                entries
                    .iter()
                    .map(|(name, version, status)| {
                        ((name.to_string(), version.to_string()), Ok(*status))
                    })
                    .collect(),
            )
        }

        fn failing(mut self, name: &str, version: &str) -> Self {
            self.0
                .insert((name.to_owned(), version.to_owned()), Err("503".to_owned()));
            self
        }
    }

    impl RegistryIndex for FakeIndex {
        fn status(&self, krate: &str, version: &str) -> Result<IndexStatus> {
            match self.0.get(&(krate.to_owned(), version.to_owned())) {
                Some(Ok(status)) => Ok(*status),
                Some(Err(msg)) => bail!("{msg}"),
                None => bail!("unexpected lookup {krate} {version}"),
            }
        }
    }

    const NAMES: [&str; 5] = [
        "taskfast-agent",
        "taskfast-chains",
        "taskfast-cli",
        "taskfast-client",
        "taskfast-codegen",
    ];

    fn meta_at(root: &Path) -> WorkspaceMeta {
        let mut members: Vec<Member> = NAMES
            .iter()
            .map(|name| Member {
                name: (*name).to_owned(),
                version: "1.2.3".to_owned(),
                publishable: true,
            })
            .collect();
        members.push(Member {
            name: "xtask".to_owned(),
            version: "1.2.3".to_owned(),
            publishable: false,
        });
        WorkspaceMeta {
            root: root.to_path_buf(),
            members,
        }
    }

    fn meta() -> WorkspaceMeta {
        meta_at(Path::new("."))
    }

    fn all(status: IndexStatus) -> FakeIndex {
        let entries: Vec<_> = NAMES.iter().map(|n| (*n, "1.2.3", status)).collect();
        FakeIndex::new(&entries)
    }

    fn with(name: &str, status: IndexStatus) -> FakeIndex {
        let mut entries: Vec<_> = NAMES
            .iter()
            .map(|n| (*n, "1.2.3", IndexStatus::New))
            .collect();
        for entry in &mut entries {
            if entry.0 == name {
                entry.2 = status;
            }
        }
        FakeIndex::new(&entries)
    }

    fn no_cargo(_: &[String]) -> Result<()> {
        panic!("cargo must not run");
    }

    #[test]
    fn zero_publishable_members_is_an_error() {
        let mut m = meta();
        m.members.retain(|member| !member.publishable);
        let err = plan_publish(&m, &all(IndexStatus::New), false, None, false).unwrap_err();
        assert!(format!("{err:#}").contains("no publishable"), "{err:#}");
    }

    #[test]
    fn a_missing_cli_package_is_an_error() {
        let mut m = meta();
        m.members.retain(|member| member.name != "taskfast-cli");
        assert!(plan_publish(&m, &all(IndexStatus::New), false, None, false).is_err());
    }

    #[test]
    fn a_fresh_release_plans_every_publishable_crate() {
        let plan = plan_publish(&meta(), &all(IndexStatus::New), false, None, false).unwrap();
        assert_eq!(plan.cli_version, "1.2.3");
        assert_eq!(plan.pending, NAMES);
    }

    #[test]
    fn a_fresh_release_with_one_published_sibling_fails_without_running_cargo() {
        let index = with("taskfast-chains", IndexStatus::Published);
        let err = verify_publish(&meta(), &index, false, None, false, &mut no_cargo).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("taskfast-chains")
                && msg.contains("gh workflow run publish-crates.yml --ref")
                && msg.contains("recover=true")
                && msg.contains("only checks locally"),
            "{msg}"
        );
    }

    #[test]
    fn recover_dry_runs_exactly_the_unpublished_crates_in_metadata_order() {
        let index = with("taskfast-chains", IndexStatus::Published);
        let mut calls: Vec<Vec<String>> = Vec::new();
        let plan = verify_publish(&meta(), &index, true, None, false, &mut |args| {
            calls.push(args.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            plan.pending,
            [
                "taskfast-agent",
                "taskfast-cli",
                "taskfast-client",
                "taskfast-codegen"
            ]
        );
        assert_eq!(
            calls,
            [[
                "publish",
                "-p",
                "taskfast-agent",
                "-p",
                "taskfast-cli",
                "-p",
                "taskfast-client",
                "-p",
                "taskfast-codegen",
                "--locked",
                "--registry",
                "crates-io",
                "--dry-run"
            ]]
        );
    }

    #[test]
    fn recover_with_everything_published_runs_no_dry_run() {
        let plan = verify_publish(
            &meta(),
            &all(IndexStatus::Published),
            true,
            None,
            false,
            &mut no_cargo,
        )
        .unwrap();
        assert_eq!(plan.pending, Vec::<String>::new());
        assert_eq!(dry_run_args(&plan), None);
    }

    #[test]
    fn a_failing_dry_run_is_an_error() {
        let err = verify_publish(
            &meta(),
            &all(IndexStatus::New),
            false,
            None,
            false,
            &mut |_| bail!("build failed"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("build failed"));
    }

    #[test]
    fn an_index_lookup_error_propagates_even_under_recover() {
        let index = all(IndexStatus::New).failing("taskfast-client", "1.2.3");
        for recover in [false, true] {
            assert!(plan_publish(&meta(), &index, recover, None, false).is_err());
        }
        let empty = FakeIndex::new(&[]);
        assert!(plan_publish(&meta(), &empty, true, None, false).is_err());
    }

    #[test]
    fn the_required_tag_must_be_the_exact_release_tag() {
        let repo = repo();
        let m = meta_at(&repo.work);
        let index = all(IndexStatus::New);
        for bad in [
            "refs/tags/v1.2.3",
            "refs/heads/main",
            "refs/tags/taskfast-cli-v1.2.4",
            "taskfast-cli-v1.2.3",
        ] {
            let err = plan_publish(&m, &index, false, Some(bad), false).unwrap_err();
            assert!(format!("{err:#}").contains("tag ref"), "{bad}: {err:#}");
        }
    }

    #[test]
    fn publish_fields_decide_which_members_target_crates_io() {
        let json = r#"{"packages":[
            {"name":"a","version":"1.0.0","publish":null},
            {"name":"b","version":"1.0.0","publish":[]},
            {"name":"c","version":"1.0.0","publish":["other"]},
            {"name":"d","version":"1.0.0","publish":["other","crates-io"]}
        ]}"#;
        let meta = WorkspaceMeta::from_json(Path::new("."), json).unwrap();
        let flags: Vec<bool> = meta.members.iter().map(|m| m.publishable).collect();
        assert_eq!(flags, [true, false, false, true]);
    }

    fn spaced_dir() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("dir ").tempdir().unwrap()
    }

    struct Repo {
        _dir: tempfile::TempDir,
        origin: PathBuf,
        work: PathBuf,
    }

    fn configure(work: &Path) {
        for (key, value) in [
            ("user.name", "test"),
            ("user.email", "test@example.invalid"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git(work, &["config", key, value]).unwrap();
        }
    }

    fn commit_file(work: &Path, name: &str, body: &str) {
        std::fs::write(work.join(name), body).unwrap();
        git(work, &["add", name]).unwrap();
        git(work, &["commit", "-m", name]).unwrap();
    }

    fn repo() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        git(&origin, &["init", "--bare", "-b", "main"]).unwrap();
        git(&work, &["init", "-b", "main"]).unwrap();
        configure(&work);
        git(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        commit_file(&work, "seed", "seed");
        git(&work, &["push", "-u", "origin", "main"]).unwrap();
        Repo {
            _dir: dir,
            origin,
            work,
        }
    }

    const TAG: &str = "refs/tags/taskfast-cli-v1.2.3";

    fn require_tag(repo: &Repo, ancestry: bool) -> Result<VerifyPlan> {
        plan_publish(
            &meta_at(&repo.work),
            &all(IndexStatus::New),
            false,
            Some(TAG),
            ancestry,
        )
    }

    fn tag_error(repo: &Repo) -> String {
        format!("{:#}", require_tag(repo, false).unwrap_err())
    }

    #[test]
    fn require_tag_needs_an_annotated_tag_pointing_at_head() {
        let repo = repo();
        let work = &repo.work;
        assert!(tag_error(&repo).contains("does not exist"));

        git(work, &["tag", "taskfast-cli-v1.2.3"]).unwrap();
        assert!(tag_error(&repo).contains("not an annotated tag"));
        git(work, &["tag", "-d", "taskfast-cli-v1.2.3"]).unwrap();

        git(work, &["tag", "-a", "taskfast-cli-v1.2.3", "-m", "r"]).unwrap();
        require_tag(&repo, true).unwrap();

        commit_file(work, "later", "later");
        assert!(tag_error(&repo).contains("not HEAD"));
    }

    #[test]
    fn a_tag_on_a_side_branch_fails_the_ancestry_check() {
        let repo = repo();
        let work = &repo.work;
        git(work, &["checkout", "-b", "side"]).unwrap();
        commit_file(work, "side", "side");
        git(work, &["tag", "-a", "taskfast-cli-v1.2.3", "-m", "r"]).unwrap();
        let err = require_tag(&repo, true).unwrap_err();
        assert!(format!("{err:#}").contains("ancestor"), "{err:#}");
        require_tag(&repo, false).unwrap();
    }

    struct Canned {
        status: u16,
        body: String,
    }

    fn serve(handler: impl Fn(&str) -> Option<Canned> + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&request);
                let path = text.split_whitespace().nth(1).unwrap_or("").to_owned();
                if let Some(canned) = handler(&path) {
                    let extra = if canned.status == 301 {
                        "Location: /gone\r\n"
                    } else {
                        ""
                    };
                    let head = format!(
                        "HTTP/1.1 {} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        canned.status,
                        canned.body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(canned.body.as_bytes());
                }
            }
        });
        base
    }

    fn record(name: &str, vers: &str) -> String {
        format!("{{\"name\":\"{name}\",\"vers\":\"{vers}\",\"deps\":[],\"cksum\":\"00\"}}\n")
    }

    fn ok(body: String) -> Canned {
        Canned { status: 200, body }
    }

    #[test]
    fn index_paths_follow_the_sparse_layout() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("taskfast-cli"), "ta/sk/taskfast-cli");
    }

    #[test]
    fn sparse_index_reads_not_found_as_new() {
        let base = serve(|_| {
            Some(Canned {
                status: 404,
                body: String::new(),
            })
        });
        let index = SparseHttpIndex::new(&base).unwrap();
        assert_eq!(
            index.status("taskfast-cli", "1.0.0").unwrap(),
            IndexStatus::New
        );
    }

    #[test]
    fn sparse_index_finds_a_version_early_and_late_in_a_large_record() {
        let mut body = String::new();
        for i in 0..20_000 {
            body.push_str(&record("taskfast-cli", &format!("0.0.{i}")));
        }
        let expected_path = "/ta/sk/taskfast-cli";
        let base = serve(move |path| {
            assert_eq!(path, expected_path);
            Some(ok(body.clone()))
        });
        let index = SparseHttpIndex::new(&base).unwrap();
        assert_eq!(
            index.status("taskfast-cli", "0.0.0").unwrap(),
            IndexStatus::Published
        );
        assert_eq!(
            index.status("taskfast-cli", "0.0.19999").unwrap(),
            IndexStatus::Published
        );
        assert_eq!(
            index.status("taskfast-cli", "9.9.9").unwrap(),
            IndexStatus::New
        );
    }

    #[test]
    fn sparse_index_rejects_malformed_or_failed_responses() {
        let cases: Vec<(&str, Option<Canned>)> = vec![
            ("empty 200", Some(ok(String::new()))),
            ("invalid json", Some(ok("not json\n".to_owned()))),
            (
                "null vers",
                Some(ok("{\"name\":\"taskfast-cli\",\"vers\":null}\n".to_owned())),
            ),
            (
                "empty vers",
                Some(ok("{\"name\":\"taskfast-cli\",\"vers\":\"\"}\n".to_owned())),
            ),
            ("wrong name", Some(ok(record("other", "1.0.0")))),
            (
                "bad line after a match",
                Some(ok(format!("{}garbage\n", record("taskfast-cli", "1.0.0")))),
            ),
            (
                "503",
                Some(Canned {
                    status: 503,
                    body: record("taskfast-cli", "1.0.0"),
                }),
            ),
            ("dropped socket", None),
        ];
        for (label, canned) in cases {
            let canned = std::sync::Arc::new(std::sync::Mutex::new(canned));
            let base = serve(move |_| {
                canned.lock().unwrap().as_ref().map(|c| Canned {
                    status: c.status,
                    body: c.body.clone(),
                })
            });
            let index = SparseHttpIndex::new(&base).unwrap();
            assert!(index.status("taskfast-cli", "1.0.0").is_err(), "{label}");
        }
    }

    #[test]
    fn github_output_carries_the_pending_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let plan = VerifyPlan {
            cli_version: "1.2.3".to_owned(),
            pending: vec!["a".to_owned(), "b".to_owned()],
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        write_github_output(&mut file, &path, &plan).unwrap();
        let empty = VerifyPlan {
            cli_version: "1.2.3".to_owned(),
            pending: vec![],
        };
        write_github_output(&mut file, &path, &empty).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "pending=a b\nhas_pending=true\npending=\nhas_pending=false\n"
        );
    }

    #[test]
    fn the_real_workspace_publishes_five_crates_and_not_xtask() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let meta = WorkspaceMeta::load(&root).unwrap();
        let mut names: Vec<&str> = meta
            .members
            .iter()
            .filter(|m| m.publishable)
            .map(|m| m.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, NAMES);
        assert!(meta
            .members
            .iter()
            .any(|m| m.name == "xtask" && !m.publishable));
    }

    const MANIFESTS: [&str; 4] = [
        "Cargo.toml",
        "crates/taskfast-client/Cargo.toml",
        "crates/taskfast-chains/Cargo.toml",
        "crates/taskfast-codegen/Cargo.toml",
    ];

    fn seed_release_tree(work: &Path) {
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for file in MANIFESTS {
            let dest = work.join(file);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::copy(real.join(file), dest).unwrap();
        }
        std::fs::write(
            work.join("CHANGELOG.md"),
            "# Changelog\n\n## Unreleased\n\n- x\n",
        )
        .unwrap();
        git(work, &["add", "-A"]).unwrap();
        git(work, &["commit", "-m", "tree"]).unwrap();
        git(work, &["push", "origin", "main"]).unwrap();
    }

    fn release_repo() -> Repo {
        let repo = repo();
        seed_release_tree(&repo.work);
        repo
    }

    fn snapshot(work: &Path) -> Vec<String> {
        MANIFESTS
            .iter()
            .chain(&["CHANGELOG.md"])
            .map(|f| std::fs::read_to_string(work.join(f)).unwrap())
            .collect()
    }

    fn next_version(work: &Path) -> String {
        let text = std::fs::read_to_string(work.join("Cargo.toml")).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        crate::bump_semver(
            crate::read_toml_string(&doc, &["workspace", "package", "version"]).unwrap(),
            BumpLevel::Patch,
        )
        .unwrap()
    }

    fn run(work: &Path, push: bool, verify: &mut dyn FnMut() -> Result<()>) -> Result<String> {
        let outcome = release(work, BumpLevel::Patch, false, push, &mut |sha| {
            verify()?;
            let manifest = git(work, &["show", &format!("{sha}:Cargo.toml")])?;
            let doc: toml_edit::DocumentMut = manifest.parse()?;
            Ok(doc["workspace"]["package"]["version"]
                .as_str()
                .unwrap()
                .to_owned())
        })?;
        Ok(outcome.version)
    }

    fn assert_untouched(repo: &Repo, before: &[String], head: &str) {
        assert_eq!(snapshot(&repo.work), before);
        assert_eq!(git(&repo.work, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(git(&repo.work, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(git(&repo.work, &["tag", "--list"]).unwrap(), "");
    }

    #[test]
    fn release_refuses_a_bad_starting_state_before_writing_anything() {
        for case in [
            "feature branch",
            "dirty tree",
            "behind origin",
            "ahead of origin",
        ] {
            let repo = release_repo();
            let work = &repo.work;
            match case {
                "feature branch" => git(work, &["checkout", "-b", "feature"]).unwrap(),
                "dirty tree" => {
                    std::fs::write(work.join("stray"), "x").unwrap();
                    String::new()
                }
                "behind origin" => {
                    let other = repo.work.with_file_name("other");
                    std::fs::create_dir_all(&other).unwrap();
                    git(&other, &["clone", repo.origin.to_str().unwrap(), "."]).unwrap();
                    configure(&other);
                    commit_file(&other, "ahead", "ahead");
                    git(&other, &["push", "origin", "main"]).unwrap();
                    String::new()
                }
                _ => {
                    commit_file(work, "local", "local");
                    String::new()
                }
            };
            let before = snapshot(work);
            let head = git(work, &["rev-parse", "HEAD"]).unwrap();
            let err = run(work, false, &mut || panic!("verify must not run")).unwrap_err();
            assert!(!format!("{err:#}").is_empty(), "{case}");
            assert_eq!(snapshot(work), before, "{case}");
            assert_eq!(git(work, &["rev-parse", "HEAD"]).unwrap(), head, "{case}");
            assert_eq!(git(work, &["tag", "--list"]).unwrap(), "", "{case}");
        }
    }

    fn state(work: &Path) -> [String; 3] {
        [
            git(work, &["status", "--porcelain=v1", "-uall"]).unwrap(),
            git(work, &["diff"]).unwrap(),
            git(work, &["diff", "--cached"]).unwrap(),
        ]
    }

    #[test]
    fn a_failing_verify_leaves_the_checkout_exactly_as_it_was() {
        let repo = release_repo();
        let orig = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let manifest = repo.work.join("Cargo.toml");
        let mut at_failure = None;
        let err = run(&repo.work, true, &mut || {
            let mut text = std::fs::read_to_string(&manifest).unwrap();
            text.push_str("# local edit\n");
            std::fs::write(&manifest, text).unwrap();
            at_failure = Some(state(&repo.work));
            bail!("stale sibling")
        })
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("stale sibling"), "{msg}");
        assert!(msg.contains("Nothing was reset"), "{msg}");
        assert!(!msg.contains("reset --hard"), "{msg}");
        assert!(msg.contains(&format!("git reset --keep {orig}")), "{msg}");
        assert!(msg.contains("lists only"), "{msg}");
        assert!(msg.contains("git branch --show-current"), "{msg}");
        assert_eq!(Some(state(&repo.work)), at_failure);
        assert!(std::fs::read_to_string(&manifest)
            .unwrap()
            .ends_with("# local edit\n"));
        assert_ne!(git(&repo.work, &["rev-parse", "HEAD"]).unwrap(), orig);
        assert_eq!(git(&repo.work, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["rev-parse", "main"]).unwrap(), orig);
    }

    #[cfg(unix)]
    #[test]
    fn a_rejecting_commit_hook_leaves_files_and_index_as_they_were() {
        use std::os::unix::fs::PermissionsExt;

        let repo = release_repo();
        let orig = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let expected = next_version(&repo.work);
        let hooks = repo.work.with_file_name("hooks");
        let snap = repo.work.with_file_name("snap");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::create_dir_all(&snap).unwrap();
        let hook = hooks.join("pre-commit");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\necho '# hook edit' >> Cargo.toml\ngit status --porcelain=v1 -uall > {s}/status\ngit diff > {s}/diff\ngit diff --cached > {s}/cached\nexit 1\n",
                s = snap.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &repo.work,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        )
        .unwrap();
        let err = run(&repo.work, false, &mut || panic!("verify must not run")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("git restore --source"), "{msg}");
        let read = |name: &str| {
            std::fs::read_to_string(snap.join(name))
                .unwrap()
                .trim()
                .to_owned()
        };
        assert!(read("cached").contains("version"));
        let after = state(&repo.work);
        assert_eq!(after[2], "");
        assert!(after[1].contains("# hook edit"));
        let doc = doc_of(&repo.work, "Cargo.toml");
        assert_eq!(
            crate::read_toml_string(&doc, &["workspace", "package", "version"]).unwrap(),
            expected
        );
        assert_eq!(after[0].lines().count(), 5);
        assert!(std::fs::read_to_string(repo.work.join("Cargo.toml"))
            .unwrap()
            .ends_with("# hook edit\n"));
        assert_eq!(git(&repo.work, &["rev-parse", "HEAD"]).unwrap(), orig);
    }

    #[test]
    fn a_failed_lockfile_refresh_leaves_the_written_files_in_place() {
        let repo = release_repo();
        let orig = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let err = release(&repo.work, BumpLevel::Patch, true, false, &mut |_| {
            panic!("verify must not run")
        })
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("wrote these files") && msg.contains("CHANGELOG.md"),
            "{msg}"
        );
        assert!(msg.contains("git restore --source"), "{msg}");
        assert!(git(&repo.work, &["status", "--porcelain"])
            .unwrap()
            .contains("M CHANGELOG.md"));
        assert_eq!(git(&repo.work, &["diff", "--cached"]).unwrap(), "");
        assert_eq!(git(&repo.work, &["rev-parse", "HEAD"]).unwrap(), orig);
    }

    #[test]
    fn a_bump_failure_writes_nothing() {
        let repo = release_repo();
        std::fs::write(repo.work.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        git(&repo.work, &["commit", "-am", "break changelog"]).unwrap();
        git(&repo.work, &["push", "origin", "main"]).unwrap();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        run(&repo.work, false, &mut || Ok(())).unwrap_err();
        assert_untouched(&repo, &before, &head);
    }

    #[test]
    fn head_moving_during_a_successful_verify_tags_and_pushes_nothing() {
        let repo = release_repo();
        let orig = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let work = repo.work.clone();
        let err = run(&repo.work, true, &mut || {
            commit_file(&work, "mine", "mine");
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("HEAD moved"), "{err:#}");
        assert_eq!(git(&repo.work, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["rev-parse", "main"]).unwrap(), orig);
    }

    #[test]
    fn a_custom_push_mapping_cannot_redirect_main() {
        let repo = release_repo();
        git(
            &repo.work,
            &[
                "config",
                "remote.origin.push",
                "refs/heads/main:refs/heads/elsewhere",
            ],
        )
        .unwrap();
        run(&repo.work, true, &mut || Ok(())).unwrap();
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(git(&repo.origin, &["rev-parse", "main"]).unwrap(), head);
        assert!(git(
            &repo.origin,
            &["rev-parse", "--verify", "refs/heads/elsewhere"]
        )
        .is_err());
    }

    #[test]
    fn a_failed_git_command_reports_stdout_and_stderr() {
        let repo = repo();
        let err = git(
            &repo.work,
            &[
                "-c",
                "alias.x=!echo to-stdout; echo to-stderr >&2; exit 1",
                "x",
            ],
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("to-stdout") && msg.contains("to-stderr"),
            "{msg}"
        );
    }

    #[test]
    fn release_without_push_commits_and_tags_locally_only() {
        let repo = release_repo();
        let origin_head = git(&repo.origin, &["rev-parse", "main"]).unwrap();
        let expected = next_version(&repo.work);
        let version = run(&repo.work, false, &mut || Ok(())).unwrap();
        assert_eq!(version, expected);
        let tag = format!("taskfast-cli-v{version}");
        assert_eq!(
            git(&repo.work, &["log", "-1", "--format=%s"]).unwrap(),
            format!("chore(release): v{version}")
        );
        assert_eq!(
            git(&repo.work, &["cat-file", "-t", &format!("refs/tags/{tag}")]).unwrap(),
            "tag"
        );
        assert_eq!(git(&repo.work, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            git(&repo.origin, &["rev-parse", "main"]).unwrap(),
            origin_head
        );
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
    }

    #[test]
    fn release_push_lands_main_and_the_tag_on_the_same_commit() {
        let repo = release_repo();
        let expected = next_version(&repo.work);
        let version = run(&repo.work, true, &mut || Ok(())).unwrap();
        assert_eq!(version, expected);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            git(&repo.origin, &["rev-parse", "refs/heads/main"]).unwrap(),
            head
        );
        assert_eq!(
            git(
                &repo.origin,
                &[
                    "rev-parse",
                    &format!("refs/tags/taskfast-cli-v{version}^{{commit}}")
                ]
            )
            .unwrap(),
            head
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_main_push_leaves_no_tag_on_origin() {
        use std::os::unix::fs::PermissionsExt;

        let repo = release_repo();
        let hook = repo.origin.join("hooks/update");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            "#!/bin/sh\n[ \"$1\" = refs/heads/main ] && exit 1\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let origin_head = git(&repo.origin, &["rev-parse", "main"]).unwrap();
        let err = run(&repo.work, true, &mut || Ok(())).unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains(repo.origin.to_str().unwrap()), "{msg}");
        assert!(
            !msg.contains("git push --atomic --no-follow-tags origin"),
            "{msg}"
        );
        assert!(msg.contains("may have accepted"), "{msg}");
        for banned in [
            "git reset",
            "git tag -d",
            "git restore",
            "No release commit",
        ] {
            assert!(!msg.contains(banned), "{banned}: {msg}");
        }
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
        assert_eq!(
            git(&repo.origin, &["rev-parse", "main"]).unwrap(),
            origin_head
        );
        let after = |marker: &str| {
            msg.split_once(marker)
                .unwrap()
                .1
                .lines()
                .next()
                .unwrap()
                .to_owned()
        };
        let check = after("Check both remote refs first: ");
        let retry = after("retry the same push: ");
        let sh = |command: &str| {
            let mut sh = std::process::Command::new("sh");
            sh.current_dir(&repo.work).args(["-c", command]);
            for var in local_env_vars() {
                sh.env_remove(var);
            }
            sh.output().unwrap().status.success()
        };
        let elsewhere = repo.work.with_file_name("elsewhere.git");
        git(&repo.work, &["init", "--bare", elsewhere.to_str().unwrap()]).unwrap();
        git(
            &repo.work,
            &["remote", "set-url", "origin", elsewhere.to_str().unwrap()],
        )
        .unwrap();
        assert!(!sh(&check));
        assert!(!sh(&retry));
        assert_eq!(git(&elsewhere, &["branch", "--list"]).unwrap(), "");
        assert_eq!(git(&elsewhere, &["tag", "--list"]).unwrap(), "");
        git(
            &repo.work,
            &["remote", "set-url", "origin", repo.origin.to_str().unwrap()],
        )
        .unwrap();
        std::fs::remove_file(&hook).unwrap();
        assert!(sh(&check));
        assert!(sh(&retry));
        let tag = format!(
            "refs/tags/taskfast-cli-v{}",
            msg.split("taskfast-cli-v")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .trim_end_matches(';')
        );
        assert_eq!(
            git(&repo.origin, &["rev-parse", "main"]).unwrap(),
            git(&repo.work, &["rev-parse", "HEAD"]).unwrap()
        );
        assert_eq!(
            git(&repo.origin, &["rev-parse", &tag]).unwrap(),
            git(&repo.work, &["rev-parse", &tag]).unwrap()
        );
        assert_eq!(git(&elsewhere, &["tag", "--list"]).unwrap(), "");
    }

    #[test]
    fn push_never_follows_other_local_tags() {
        let repo = release_repo();
        git(&repo.work, &["config", "push.followTags", "true"]).unwrap();
        git(
            &repo.work,
            &["tag", "-a", "taskfast-cli-v0.0.1", "-m", "old"],
        )
        .unwrap();
        let version = run(&repo.work, true, &mut || Ok(())).unwrap();
        assert_eq!(
            git(&repo.origin, &["tag", "--list"]).unwrap(),
            format!("taskfast-cli-v{version}")
        );
    }

    #[test]
    fn hidden_release_path_edits_block_the_release_and_stay_untouched() {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let repo = release_repo();
            let work = &repo.work;
            git(work, &["update-index", flag, "CHANGELOG.md"]).unwrap();
            let draft = format!(
                "{}private draft\n",
                std::fs::read_to_string(work.join("CHANGELOG.md")).unwrap()
            );
            std::fs::write(work.join("CHANGELOG.md"), &draft).unwrap();
            let head = git(work, &["rev-parse", "HEAD"]).unwrap();
            let err = run(work, false, &mut || panic!("verify must not run")).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("CHANGELOG.md") && msg.contains("assume-unchanged"),
                "{flag}: {msg}"
            );
            assert_eq!(
                std::fs::read_to_string(work.join("CHANGELOG.md")).unwrap(),
                draft
            );
            assert_eq!(git(work, &["rev-parse", "HEAD"]).unwrap(), head);
            assert_eq!(git(work, &["tag", "--list"]).unwrap(), "");
        }
    }

    #[test]
    fn a_replacement_ref_cannot_change_the_verified_tree() {
        let repo = repo();
        let work = &repo.work;
        commit_file(work, "payload", "original");
        let original = git(work, &["rev-parse", "HEAD"]).unwrap();
        git(work, &["checkout", "-q", "-b", "evil", "HEAD~1"]).unwrap();
        commit_file(work, "payload", "replaced");
        let fake = git(work, &["rev-parse", "HEAD"]).unwrap();
        git(work, &["checkout", "-q", "main"]).unwrap();
        git(work, &["replace", &original, &fake]).unwrap();
        let mut seen = String::new();
        with_pinned_checkout(work, &original, |dir| {
            seen = std::fs::read_to_string(dir.join("payload"))?;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, "original");
    }

    #[test]
    fn origin_must_push_to_the_one_url_it_fetches_from() {
        let work_dirs: Vec<(&str, Vec<Vec<&str>>)> = vec![
            (
                "different push url",
                vec![vec!["set-url", "--push", "origin", "/elsewhere.git"]],
            ),
            (
                "two push urls",
                vec![
                    vec!["set-url", "--add", "--push", "origin", "/one.git"],
                    vec!["set-url", "--add", "--push", "origin", "/two.git"],
                ],
            ),
        ];
        for (label, commands) in work_dirs {
            let repo = release_repo();
            for command in commands {
                let mut args = vec!["remote"];
                args.extend(command);
                git(&repo.work, &args).unwrap();
            }
            let before = snapshot(&repo.work);
            let err = run(&repo.work, false, &mut || panic!("verify must not run")).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("one push URL"), "{label}: {msg}");
            for url in [
                repo.origin.to_str().unwrap(),
                "/elsewhere.git",
                "/one.git",
                "/two.git",
            ] {
                assert!(!msg.contains(url), "{label}: {msg}");
            }
            assert_eq!(snapshot(&repo.work), before, "{label}");
        }
        let repo = release_repo();
        ensure_single_destination(&repo.work).unwrap();
    }

    #[test]
    fn the_publish_instructions_hold_no_url_and_the_guard_matches_git() {
        let repo = release_repo();
        let url = "https://user:s3cret-token@example.invalid/org/repo.git";
        git(&repo.work, &["remote", "set-url", "origin", url]).unwrap();
        let destination = ensure_single_destination(&repo.work).unwrap();
        let text = publish_instructions("abc", "def", "1.2.3", &destination);
        for banned in ["s3cret-token", "example.invalid", "https://"] {
            assert!(!text.contains(banned), "{text}");
        }
        assert!(text.contains(&destination), "{text}");
        let mut sh = std::process::Command::new("sh");
        sh.current_dir(&repo.work).args([
            "-c",
            "git remote get-url --push --all origin | git hash-object --stdin",
        ]);
        for var in local_env_vars() {
            sh.env_remove(var);
        }
        let shell = sh.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&shell.stdout).trim(), destination);
        git(
            &repo.work,
            &["remote", "set-url", "--push", "origin", "/x.git"],
        )
        .unwrap();
        assert!(ensure_single_destination(&repo.work).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_printed_command_publishes_to_the_checked_origin_and_refuses_after_it_changes() {
        let repo = release_repo();
        let spaced = repo.work.with_file_name("origin copy ");
        std::fs::rename(&repo.origin, &spaced).unwrap();
        let set_origin = |url: &Path| {
            git(
                &repo.work,
                &["remote", "set-url", "origin", url.to_str().unwrap()],
            )
            .unwrap();
        };
        set_origin(&spaced);
        let destination = ensure_single_destination(&repo.work).unwrap();
        let version = next_version(&repo.work);
        let outcome = release(&repo.work, BumpLevel::Patch, false, false, &mut |_| {
            Ok(version.clone())
        })
        .unwrap();
        let command = publish_instructions(
            &outcome.sha,
            &outcome.tag_object,
            &outcome.version,
            &destination,
        );
        let command = command.split_once("same URL: ").unwrap().1.to_owned();
        assert_ne!(outcome.tag_object, outcome.sha);
        let pushed = push_args(
            "\"$url\"",
            &outcome.sha,
            &outcome.tag_object,
            &outcome.version,
        )
        .join(" ");
        assert_eq!(
            pushed,
            format!(
                "push --atomic --no-follow-tags \"$url\" {sha}:refs/heads/main {tag_object}:refs/tags/taskfast-cli-v{version}",
                sha = outcome.sha,
                tag_object = outcome.tag_object,
                version = outcome.version
            )
        );
        assert!(command.contains(&pushed), "{command}");
        let run_command = || {
            let mut sh = std::process::Command::new("sh");
            sh.current_dir(&repo.work).args(["-c", &command]);
            for var in local_env_vars() {
                sh.env_remove(var);
            }
            sh.output().unwrap().status.success()
        };
        let elsewhere = repo.work.with_file_name("elsewhere.git");
        git(&repo.work, &["init", "--bare", elsewhere.to_str().unwrap()]).unwrap();
        set_origin(&elsewhere);
        assert!(!run_command());
        assert_eq!(git(&elsewhere, &["branch", "--list"]).unwrap(), "");
        assert_eq!(git(&elsewhere, &["tag", "--list"]).unwrap(), "");
        set_origin(&spaced);
        let name = format!("taskfast-cli-v{}", outcome.version);
        let tag = format!("refs/tags/{name}");
        git(
            &repo.work,
            &["tag", "-f", "-a", "-m", "resigned", &name, &outcome.sha],
        )
        .unwrap();
        assert_ne!(
            git(&repo.work, &["rev-parse", &tag]).unwrap(),
            outcome.tag_object
        );
        assert!(!run_command());
        assert_eq!(git(&spaced, &["tag", "--list"]).unwrap(), "");
        git(&repo.work, &["update-ref", &tag, &outcome.tag_object]).unwrap();
        assert!(run_command());
        assert_eq!(git(&spaced, &["rev-parse", "main"]).unwrap(), outcome.sha);
        assert_eq!(
            git(&spaced, &["tag", "--list"]).unwrap(),
            format!("taskfast-cli-v{}", outcome.version)
        );
        set_origin(Path::new(spaced.to_str().unwrap().trim_end()));
        assert_ne!(ensure_single_destination(&repo.work).unwrap(), destination);
    }

    #[test]
    fn the_fingerprint_ignores_git_overrides_inherited_from_the_caller() {
        let repo = release_repo();
        let linked = repo.work.with_file_name("linked");
        git(
            &repo.work,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        )
        .unwrap();
        local_env_vars();
        std::env::set_var("GIT_COMMON_DIR", ".git");
        let result = ensure_single_destination(&linked);
        std::env::remove_var("GIT_COMMON_DIR");
        result.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_push_url_changed_after_preflight_stops_the_push() {
        use std::os::unix::fs::PermissionsExt;

        let repo = release_repo();
        let origin_head = git(&repo.origin, &["rev-parse", "main"]).unwrap();
        let tag = format!("refs/tags/taskfast-cli-v{}", next_version(&repo.work));
        let elsewhere = repo.work.with_file_name("elsewhere.git");
        git(&repo.work, &["init", "--bare", elsewhere.to_str().unwrap()]).unwrap();
        let err = run(&repo.work, true, &mut || {
            git(
                &repo.work,
                &["remote", "set-url", "origin", elsewhere.to_str().unwrap()],
            )
            .map(|_| ())
        })
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("origin changed since the preflight"), "{msg}");
        assert!(!msg.contains(elsewhere.to_str().unwrap()), "{msg}");
        assert!(!msg.contains("may have accepted"), "{msg}");
        for banned in ["tag -d", "tag --delete", "git reset", "git restore"] {
            assert!(!msg.contains(banned), "{banned}: {msg}");
        }
        let command = msg
            .split_once("same URL: ")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap()
            .to_owned();
        let run_command = || {
            let mut sh = std::process::Command::new("sh");
            sh.current_dir(&repo.work).args(["-c", &command]);
            for var in local_env_vars() {
                sh.env_remove(var);
            }
            sh.output().unwrap().status.success()
        };
        let sha = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let tag_object = git(&repo.work, &["rev-parse", &tag]).unwrap();
        assert!(!run_command());
        assert_eq!(git(&elsewhere, &["branch", "--list"]).unwrap(), "");
        assert_eq!(git(&elsewhere, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
        assert_eq!(
            git(&repo.origin, &["rev-parse", "main"]).unwrap(),
            origin_head
        );
        git(
            &repo.work,
            &["remote", "set-url", "origin", repo.origin.to_str().unwrap()],
        )
        .unwrap();
        let shim = repo.work.with_file_name("shim");
        std::fs::create_dir(&shim).unwrap();
        let script = shim.join("git");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nPATH=\"$REAL_PATH\" git \"$@\"\nrc=$?\nif [ \"$1 $2\" = \"remote get-url\" ]; then PATH=\"$REAL_PATH\" git remote set-url origin {}; fi\nexit $rc\n",
                elsewhere.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let real_path = std::env::var("PATH").unwrap();
        let mut sh = std::process::Command::new("sh");
        sh.current_dir(&repo.work)
            .args(["-c", &command])
            .env("REAL_PATH", &real_path)
            .env("PATH", format!("{}:{real_path}", shim.display()));
        for var in local_env_vars() {
            sh.env_remove(var);
        }
        assert!(sh.output().unwrap().status.success());
        assert_eq!(git(&repo.origin, &["rev-parse", "main"]).unwrap(), sha);
        assert_eq!(git(&repo.origin, &["rev-parse", &tag]).unwrap(), tag_object);
        assert_eq!(git(&elsewhere, &["branch", "--list"]).unwrap(), "");
        assert_eq!(git(&elsewhere, &["tag", "--list"]).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_tag_ref_replaced_before_push_stops_the_push() {
        use std::os::unix::fs::PermissionsExt;

        for (label, replace) in [
            ("lightweight tag", "git update-ref \"$ref\" \"$(git rev-parse HEAD)\""),
            (
                "annotated tag on another commit",
                "git -c core.hooksPath=/dev/null tag -f -a -m swapped \"${ref#refs/tags/}\" \"HEAD~1\"",
            ),
        ] {
            let repo = release_repo();
            let origin_head = git(&repo.origin, &["rev-parse", "main"]).unwrap();
            let hooks = repo.work.with_file_name("hooks");
            std::fs::create_dir_all(&hooks).unwrap();
            let hook = hooks.join("reference-transaction");
            std::fs::write(
                &hook,
                format!(
                    "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\nwhile read old new ref; do\ncase \"$ref\" in refs/tags/taskfast-cli-v*)\n[ -e \"{m}\" ] && exit 0\ntouch \"{m}\"\n{replace}\n;;\nesac\ndone\n",
                    m = hooks.join("done").display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            git(
                &repo.work,
                &["config", "core.hooksPath", hooks.to_str().unwrap()],
            )
            .unwrap();
            let err = run(&repo.work, true, &mut || Ok(())).unwrap_err();
            let msg = format!("{err:#}");
            assert!(hooks.join("done").exists(), "{label}: hook did not run");
            assert!(
                msg.contains("annotated tag") || msg.contains("verified commit"),
                "{label}: {msg}"
            );
            assert!(!msg.contains("may have accepted"), "{label}: {msg}");
            assert!(!msg.contains("tag -d"), "{label}: {msg}");
            assert!(msg.contains("git show refs/tags/taskfast-cli-v"), "{label}: {msg}");
            assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "", "{label}");
            assert_eq!(
                git(&repo.origin, &["rev-parse", "main"]).unwrap(),
                origin_head,
                "{label}"
            );
        }
    }

    #[test]
    fn a_moved_head_gets_inspection_steps_not_a_restore() {
        let repo = repo();
        let work = &repo.work;
        let start = git(work, &["rev-parse", "HEAD"]).unwrap();
        let hint = moved_head_hint(work, &start);
        assert!(hint.contains("git log --oneline"), "{hint}");
        for banned in ["git restore", "git reset", "No release commit"] {
            assert!(!hint.contains(banned), "{banned}: {hint}");
        }
    }

    #[test]
    fn release_output_names_the_exact_commit_and_tag_object() {
        let repo = release_repo();
        let expected = next_version(&repo.work);
        let outcome = release(&repo.work, BumpLevel::Patch, false, false, &mut |_| {
            Ok(expected.clone())
        })
        .unwrap();
        assert_eq!(
            outcome.sha,
            git(&repo.work, &["rev-parse", "HEAD"]).unwrap()
        );
        let tag = format!("refs/tags/taskfast-cli-v{}", outcome.version);
        assert_eq!(
            outcome.tag_object,
            git(&repo.work, &["rev-parse", &tag]).unwrap()
        );
        assert_eq!(
            git(
                &repo.work,
                &["rev-parse", &format!("{}^{{commit}}", outcome.tag_object)]
            )
            .unwrap(),
            outcome.sha
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        write_release_output(&mut file, &path, &outcome).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                "version={v}\ncommit={}\ntag=taskfast-cli-v{v}\ntag_object={}\n",
                outcome.sha,
                outcome.tag_object,
                v = outcome.version
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_output_path_is_refused_before_any_release_change() {
        let repo = release_repo();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let bad = repo.work.join("missing-dir/out");
        let err = run_release(&repo.work, BumpLevel::Patch, false, Some(&bad)).unwrap_err();
        assert!(format!("{err:#}").contains("before releasing"), "{err:#}");
        assert_untouched(&repo, &before, &head);
    }

    #[cfg(unix)]
    #[test]
    fn an_output_path_inside_the_worktree_is_refused_without_creating_it() {
        let repo = release_repo();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let inside = repo.work.join("out");
        let err = run_release(&repo.work, BumpLevel::Patch, false, Some(&inside)).unwrap_err();
        assert!(
            format!("{err:#}").contains("inside the working tree"),
            "{err:#}"
        );
        assert!(!inside.exists());
        assert_untouched(&repo, &before, &head);
        let nested = repo.work.join("crates/out");
        assert!(run_release(&repo.work, BumpLevel::Patch, false, Some(&nested)).is_err());
        assert!(!nested.exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_output_symlink_to_a_tracked_file_is_refused_before_releasing() {
        let repo = release_repo();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = outside.path().join("out");
        std::os::unix::fs::symlink(repo.work.join("Cargo.toml"), &link).unwrap();
        let err = run_release(&repo.work, BumpLevel::Patch, false, Some(&link)).unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
        assert_untouched(&repo, &before, &head);
    }

    #[cfg(unix)]
    #[test]
    fn an_output_path_that_is_not_a_plain_file_is_refused_before_releasing() {
        let repo = release_repo();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let err = run_release(
            &repo.work,
            BumpLevel::Patch,
            false,
            Some(Path::new("/dev/null")),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("regular file"), "{err:#}");
        let outside = tempfile::tempdir().unwrap();
        let link = outside.path().join("out");
        std::fs::hard_link(repo.work.join("Cargo.toml"), &link).unwrap();
        let err = run_release(&repo.work, BumpLevel::Patch, false, Some(&link)).unwrap_err();
        assert!(format!("{err:#}").contains("hard link"), "{err:#}");
        assert_untouched(&repo, &before, &head);
    }

    #[test]
    fn a_failed_final_output_write_names_the_commit_and_tag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, "").unwrap();
        let mut read_only = std::fs::File::open(&path).unwrap();
        let outcome = ReleaseOutcome {
            version: "1.2.3".to_owned(),
            sha: "abc123".to_owned(),
            tag_object: "def456".to_owned(),
        };
        let err = write_release_output(&mut read_only, &path, &outcome).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("abc123") && msg.contains("taskfast-cli-v1.2.3"),
            "{msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_output_path_inside_a_linked_worktrees_git_directories_is_refused() {
        let repo = release_repo();
        git(&repo.work, &["checkout", "-q", "-b", "other"]).unwrap();
        let linked = repo.work.with_file_name("linked");
        git(
            &repo.work,
            &["worktree", "add", linked.to_str().unwrap(), "main"],
        )
        .unwrap();
        let before = snapshot(&linked);
        let head = git(&linked, &["rev-parse", "HEAD"]).unwrap();
        let shared_config = repo.work.join(".git/config");
        let own_dir = git(&linked, &["rev-parse", "--absolute-git-dir"]).unwrap();
        for path in [shared_config, PathBuf::from(own_dir).join("out")] {
            let err = run_release_with(
                &linked,
                BumpLevel::Patch,
                false,
                false,
                Some(&path),
                &mut |_| panic!("verify must not run"),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("git directory"), "{err:#}");
        }
        assert_eq!(snapshot(&linked), before);
        assert_eq!(git(&linked, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    #[test]
    fn appended_output_starts_on_its_own_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, "previous=ok").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        let outcome = ReleaseOutcome {
            version: "1.2.3".to_owned(),
            sha: "abc".to_owned(),
            tag_object: "def".to_owned(),
        };
        write_release_output(&mut file, &path, &outcome).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "previous=ok\nversion=1.2.3\ncommit=abc\ntag=taskfast-cli-v1.2.3\ntag_object=def\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_release_runner_writes_the_outputs_of_the_release_it_made() {
        let repo = release_repo();
        let expected = next_version(&repo.work);
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("out");
        run_release_with(
            &repo.work,
            BumpLevel::Patch,
            false,
            false,
            Some(&path),
            &mut |_| Ok(expected.clone()),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let sha = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let tag = format!("refs/tags/taskfast-cli-v{expected}");
        let tag_object = git(&repo.work, &["rev-parse", &tag]).unwrap();
        assert_eq!(
            text,
            format!(
                "version={expected}\ncommit={sha}\ntag=taskfast-cli-v{expected}\ntag_object={tag_object}\n"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_publish_output_inside_git_metadata_is_refused_before_any_work() {
        let repo = release_repo();
        let config = repo.work.join(".git/config");
        let before = std::fs::read_to_string(&config).unwrap();
        let err = run_verify_publish(&repo.work, false, None, Some(&config)).unwrap_err();
        assert!(format!("{err:#}").contains("inside"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        git(&repo.work, &["checkout", "-q", "-b", "other"]).unwrap();
        let linked = repo.work.with_file_name("linked-verify");
        git(
            &repo.work,
            &["worktree", "add", linked.to_str().unwrap(), "main"],
        )
        .unwrap();
        let shared = repo.work.join(".git/config");
        let err = run_verify_publish(&linked, false, None, Some(&shared)).unwrap_err();
        assert!(format!("{err:#}").contains("git directory"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn the_git_metadata_directories_include_the_shared_directory_of_a_linked_worktree() {
        let repo = release_repo();
        git(&repo.work, &["checkout", "-q", "-b", "other"]).unwrap();
        let linked = repo.work.with_file_name("linked-dirs");
        git(
            &repo.work,
            &["worktree", "add", linked.to_str().unwrap(), "main"],
        )
        .unwrap();
        let dirs = git_metadata_dirs(&linked).unwrap();
        let shared = repo.work.join(".git").canonicalize().unwrap();
        assert!(dirs.contains(&shared), "{dirs:?}");
        assert!(dirs.len() >= 2, "{dirs:?}");
        let outside = tempfile::tempdir().unwrap();
        assert!(git_metadata_dirs(outside.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_output_parent_swapped_for_a_symlink_after_validation_still_writes_outside_git() {
        let repo = release_repo();
        let outside = tempfile::tempdir().unwrap();
        let dir = outside.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let moved = outside.path().join("moved");
        let git_dir = repo.work.join(".git");
        let path = dir.join("out");
        let mut swapped = false;
        let mut file = open_output_with(&repo.work, &path, &mut || {
            std::fs::rename(&dir, &moved).unwrap();
            std::os::unix::fs::symlink(&git_dir, &dir).unwrap();
            swapped = true;
        })
        .unwrap();
        assert!(swapped);
        append_record(&mut file, "k=v\n").unwrap();
        assert!(!git_dir.join("out").exists());
        assert_eq!(std::fs::read_to_string(moved.join("out")).unwrap(), "k=v\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_output_leaf_replaced_by_a_symlink_is_not_followed() {
        let repo = release_repo();
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().join("out");
        let target = repo.work.join("Cargo.toml");
        let before = std::fs::read_to_string(&target).unwrap();
        let err = open_output_with(&repo.work, &path, &mut || {
            std::os::unix::fs::symlink(&target, &path).unwrap();
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }

    #[test]
    fn an_unreadable_final_byte_fails_the_write_instead_of_gluing_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        std::fs::write(&path, "previous=ok").unwrap();
        let mut write_only = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let outcome = ReleaseOutcome {
            version: "1.2.3".to_owned(),
            sha: "abc".to_owned(),
            tag_object: "def".to_owned(),
        };
        assert!(write_release_output(&mut write_only, &path, &outcome).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous=ok");
    }

    #[test]
    fn output_files_are_refused_on_platforms_without_the_checked_open() {
        let path = Path::new("out");
        let err = output_platform_check(false, path).unwrap_err();
        assert!(
            format!("{err:#}").contains("only supported on Unix"),
            "{err:#}"
        );
        output_platform_check(true, path).unwrap();
    }

    #[cfg(not(unix))]
    #[test]
    fn the_commands_refuse_output_files_off_unix_before_any_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let err = run_release(dir.path(), BumpLevel::Patch, false, Some(&path)).unwrap_err();
        assert!(
            format!("{err:#}").contains("only supported on Unix"),
            "{err:#}"
        );
        let err = run_verify_publish(dir.path(), false, None, Some(&path)).unwrap_err();
        assert!(
            format!("{err:#}").contains("only supported on Unix"),
            "{err:#}"
        );
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_separate_git_directory_whose_name_ends_in_a_space_is_resolved_exactly() {
        let dir = spaced_dir();
        let work = dir.path().join("work");
        let trimmed = dir.path().join("gitdir");
        let spaced = dir.path().join("gitdir ");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&trimmed).unwrap();
        git(
            &work,
            &["init", "-q", "--separate-git-dir", spaced.to_str().unwrap()],
        )
        .unwrap();
        let dirs = git_metadata_dirs(&work).unwrap();
        assert_eq!(dirs, [spaced.canonicalize().unwrap()]);
        assert!(!dirs.contains(&trimmed.canonicalize().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn a_sibling_worktrees_git_pointer_file_is_refused_as_output() {
        let repo = release_repo();
        git(&repo.work, &["checkout", "-q", "-b", "other"]).unwrap();
        let sibling = repo.work.with_file_name("sibling");
        git(
            &repo.work,
            &["worktree", "add", "-b", "sib", sibling.to_str().unwrap()],
        )
        .unwrap();
        let linked = repo.work.with_file_name("releaser");
        git(
            &repo.work,
            &["worktree", "add", linked.to_str().unwrap(), "main"],
        )
        .unwrap();
        let pointer = sibling.join(".git");
        let before = std::fs::read_to_string(&pointer).unwrap();
        let head = git(&linked, &["rev-parse", "HEAD"]).unwrap();
        for spelling in [".git", ".GIT", ".Git"] {
            let target = sibling.join(spelling);
            let err = run_release_with(
                &linked,
                BumpLevel::Patch,
                false,
                false,
                Some(&target),
                &mut |_| panic!("verify must not run"),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains(".git"), "{spelling}: {err:#}");
        }
        assert_eq!(std::fs::read_to_string(&pointer).unwrap(), before);
        let mut entries: Vec<String> = std::fs::read_dir(&sibling)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_lowercase())
            .filter(|n| n == ".git")
            .collect();
        entries.sort();
        assert_eq!(entries, [".git"]);
        assert_eq!(git(&linked, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    #[cfg(unix)]
    #[test]
    fn an_output_path_with_a_trailing_slash_is_refused_and_the_file_is_untouched() {
        let repo = release_repo();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("out");
        std::fs::write(&file, "keep=1\n").unwrap();
        for suffix in ["/", "/."] {
            let path = PathBuf::from(format!("{}{suffix}", file.display()));
            let err = open_output(&repo.work, &path).unwrap_err();
            assert!(
                format!("{err:#}").contains("directory"),
                "{suffix}: {err:#}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep=1\n");
        }
    }

    #[test]
    fn the_release_commit_must_have_exactly_the_starting_commit_as_parent() {
        let repo = repo();
        let work = &repo.work;
        let start = git(work, &["rev-parse", "HEAD"]).unwrap();
        commit_file(work, "a", "a");
        let a = git(work, &["rev-parse", "HEAD"]).unwrap();
        check_commit_parent(work, &a, &start).unwrap();
        let err = check_commit_parent(work, &a, &a).unwrap_err();
        assert!(format!("{err:#}").contains("exactly one parent"), "{err:#}");
        commit_file(work, "b", "b");
        let b = git(work, &["rev-parse", "HEAD"]).unwrap();
        assert!(check_commit_parent(work, &b, &start).is_err());

        git(work, &["checkout", "-q", "-b", "side", &start]).unwrap();
        commit_file(work, "c", "c");
        git(work, &["checkout", "-q", "main"]).unwrap();
        git(work, &["merge", "--no-ff", "-m", "merge", "side"]).unwrap();
        let merge = git(work, &["rev-parse", "HEAD"]).unwrap();
        assert!(check_commit_parent(work, &merge, &b).is_err());
    }

    #[test]
    fn the_release_commit_holds_only_the_release_paths() {
        let repo = release_repo();
        let work = &repo.work;
        let mut changelog = std::fs::read_to_string(work.join("CHANGELOG.md")).unwrap();
        changelog.push_str("- more\n");
        std::fs::write(work.join("CHANGELOG.md"), changelog).unwrap();
        git(work, &["add", "CHANGELOG.md"]).unwrap();
        std::fs::write(work.join("stray"), "unrelated").unwrap();
        git(work, &["add", "stray"]).unwrap();
        commit_release(work, &["CHANGELOG.md"], "9.9.9").unwrap();
        assert_eq!(
            git(work, &["show", "--name-only", "--format=", "HEAD"]).unwrap(),
            "CHANGELOG.md"
        );
        assert_eq!(
            git(work, &["diff", "--cached", "--name-only"]).unwrap(),
            "stray"
        );
    }

    #[test]
    fn sparse_index_does_not_follow_redirects() {
        let base = serve(|path| {
            if path == "/gone" {
                Some(Canned {
                    status: 404,
                    body: String::new(),
                })
            } else {
                Some(Canned {
                    status: 301,
                    body: String::new(),
                })
            }
        });
        let index = SparseHttpIndex::new(&base).unwrap();
        assert!(index.status("taskfast-cli", "1.0.0").is_err());
    }

    struct MovingIndex {
        root: PathBuf,
        moved: std::cell::Cell<bool>,
    }

    impl RegistryIndex for MovingIndex {
        fn status(&self, krate: &str, _version: &str) -> Result<IndexStatus> {
            if !self.moved.replace(true) {
                commit_file(&self.root, "moved", "moved");
            }
            Ok(if krate == "taskfast-cli" {
                IndexStatus::Published
            } else {
                IndexStatus::New
            })
        }
    }

    fn cargo_fixture(work: &Path) {
        for (dir, name, version) in [
            ("crates/cli", "taskfast-cli", "version.workspace = true"),
            ("crates/client", "taskfast-client", "version = \"0.3.0\""),
        ] {
            std::fs::create_dir_all(work.join(dir).join("src")).unwrap();
            std::fs::write(work.join(dir).join("src/lib.rs"), "").unwrap();
            std::fs::write(
                work.join(dir).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
            )
            .unwrap();
        }
        std::fs::write(
            work.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/cli\", \"crates/client\"]\n[workspace.package]\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .args(["generate-lockfile", "--offline"])
            .current_dir(work)
            .status()
            .unwrap();
        assert!(status.success());
        git(work, &["add", "-A"]).unwrap();
        git(work, &["commit", "-m", "fixture"]).unwrap();
        git(work, &["tag", "-a", "taskfast-cli-v1.2.3", "-m", "r"]).unwrap();
        git(work, &["push", "origin", "main"]).unwrap();
    }

    #[test]
    fn tagged_recovery_dry_runs_the_pinned_commit_even_if_the_checkout_changes() {
        let repo = repo();
        let work = &repo.work;
        cargo_fixture(work);
        let pinned = git(work, &["rev-parse", "HEAD"]).unwrap();
        let client = work.join("crates/client/Cargo.toml");
        std::fs::write(
            &client,
            "[package]\nname = \"taskfast-client\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let index = MovingIndex {
            root: work.clone(),
            moved: std::cell::Cell::new(false),
        };
        let mut runs = Vec::new();
        let plan = verify_pinned(work, &pinned, &index, true, Some(TAG), &mut |dir, args| {
            runs.push((
                dir.to_path_buf(),
                args.to_vec(),
                std::fs::read_to_string(dir.join("crates/client/Cargo.toml")).unwrap(),
                git(dir, &["rev-parse", "HEAD"]).unwrap(),
            ));
            Ok(())
        })
        .unwrap();
        assert_eq!(plan.pending, ["taskfast-client"]);
        assert!(index.moved.get());
        assert_ne!(git(work, &["rev-parse", "HEAD"]).unwrap(), pinned);
        let [(dir, args, manifest, head)] = runs.as_slice() else {
            panic!("expected one dry run, got {runs:?}");
        };
        assert_ne!(dir, work);
        assert!(manifest.contains("0.3.0"), "{manifest}");
        assert_eq!(head, &pinned);
        assert_eq!(
            args,
            &[
                "publish",
                "-p",
                "taskfast-client",
                "--locked",
                "--registry",
                "crates-io",
                "--dry-run"
            ]
        );
        assert_eq!(git(work, &["worktree", "list"]).unwrap().lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_that_stages_an_unrelated_file_is_refused_before_verify_or_tag() {
        use std::os::unix::fs::PermissionsExt;

        let repo = release_repo();
        let hooks = repo.work.with_file_name("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho x > stray\ngit add stray\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &repo.work,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        )
        .unwrap();
        let err = run(&repo.work, true, &mut || panic!("verify must not run")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("outside the release paths") && msg.contains("stray"),
            "{msg}"
        );
        let sha = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        assert!(msg.contains(&sha), "{msg}");
        assert!(msg.contains(&format!("git show --stat {sha}")), "{msg}");
        for banned in ["No release commit", "git restore", "git reset"] {
            assert!(!msg.contains(banned), "{banned}: {msg}");
        }
        assert_eq!(git(&repo.work, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
    }

    #[test]
    fn the_preflight_fetch_cannot_prune_local_tags_or_branches() {
        let repo = release_repo();
        let work = &repo.work;
        git(work, &["config", "fetch.prune", "true"]).unwrap();
        git(work, &["config", "fetch.pruneTags", "true"]).unwrap();
        git(
            work,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/tags/*:refs/tags/*",
            ],
        )
        .unwrap();
        git(work, &["tag", "-a", "unpublished", "-m", "local only"]).unwrap();
        git(work, &["branch", "side", "HEAD~1"]).unwrap();
        let side = git(work, &["rev-parse", "side"]).unwrap();
        git(
            work,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/heads/side",
            ],
        )
        .unwrap();
        run(work, false, &mut || Ok(())).unwrap();
        assert_eq!(git(work, &["rev-parse", "side"]).unwrap(), side);
        assert!(git(work, &["tag", "--list"])
            .unwrap()
            .contains("unpublished"));
    }

    #[test]
    fn untracked_files_block_a_release_even_when_status_hides_them() {
        let repo = release_repo();
        let work = &repo.work;
        git(work, &["config", "status.showUntrackedFiles", "no"]).unwrap();
        std::fs::write(work.join("stray"), "x").unwrap();
        let err = run(work, false, &mut || panic!("verify must not run")).unwrap_err();
        assert!(format!("{err:#}").contains("not clean"), "{err:#}");
    }

    #[test]
    fn a_verified_version_that_differs_from_the_tag_version_is_refused() {
        let repo = release_repo();
        let err = release(&repo.work, BumpLevel::Patch, false, true, &mut |_| {
            Ok("9.9.9".to_owned())
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("differs from the release version"),
            "{err:#}"
        );
        assert_eq!(git(&repo.work, &["tag", "--list"]).unwrap(), "");
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
    }

    #[test]
    fn main_must_still_be_the_expected_tip() {
        let repo = repo();
        let work = &repo.work;
        let tip = git(work, &["rev-parse", "HEAD"]).unwrap();
        ensure_main_at(work, &tip).unwrap();
        commit_file(work, "next", "next");
        assert!(ensure_main_at(work, &tip).is_err());
        git(work, &["checkout", "-q", "-b", "other", &tip]).unwrap();
        assert!(ensure_main_at(work, &tip).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_hook_cannot_move_the_pinned_worktree() {
        use std::os::unix::fs::PermissionsExt;

        let repo = repo();
        let work = &repo.work;
        let first = git(work, &["rev-parse", "HEAD"]).unwrap();
        commit_file(work, "second", "second");
        let second = git(work, &["rev-parse", "HEAD"]).unwrap();
        let hooks = work.with_file_name("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ngit checkout -q --detach {first}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(work, &["config", "core.hooksPath", hooks.to_str().unwrap()]).unwrap();
        let mut seen = Vec::new();
        with_pinned_checkout(work, &second, |dir| {
            seen.push(git(dir, &["rev-parse", "HEAD"])?);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [second]);
    }

    fn doc_of(work: &Path, file: &str) -> toml_edit::DocumentMut {
        std::fs::read_to_string(work.join(file))
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn release_bumps_every_version_group_in_the_release_commit() {
        let repo = release_repo();
        let before: Vec<Vec<String>> = version_groups()
            .iter()
            .map(|group| {
                group
                    .iter()
                    .map(|s| {
                        crate::read_toml_string(&doc_of(&repo.work, s.file), s.toml_path)
                            .unwrap()
                            .to_owned()
                    })
                    .collect()
            })
            .collect();
        run(&repo.work, false, &mut || Ok(())).unwrap();
        for (group, before) in version_groups().iter().zip(&before) {
            let want = crate::bump_semver(&before[0], BumpLevel::Patch).unwrap();
            for site in *group {
                let got = crate::read_toml_string(&doc_of(&repo.work, site.file), site.toml_path)
                    .unwrap()
                    .to_owned();
                assert_eq!(got, want, "{} @ {}", site.file, site.toml_path.join("."));
            }
        }
        assert_eq!(git(&repo.work, &["status", "--porcelain"]).unwrap(), "");
    }
}
