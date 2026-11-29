// SPDX-License-Identifier: MIT

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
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
                    Some(Value::Array(registries)) => !registries.is_empty(),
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
            "already published at this version: {}; rerun with --recover to resume a partial release",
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
    args.extend(["--locked".to_owned(), "--dry-run".to_owned()]);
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

fn write_github_output(path: &Path, plan: &VerifyPlan) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    writeln!(
        file,
        "pending={}\nhas_pending={}",
        plan.pending.join(" "),
        !plan.pending.is_empty()
    )
    .with_context(|| format!("write {}", path.display()))
}

fn cargo_runner(root: &Path) -> impl FnMut(&[String]) -> Result<()> + '_ {
    move |args| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(&cargo)
            .args(args)
            .current_dir(root)
            .status()
            .with_context(|| format!("spawn {}", cargo.to_string_lossy()))?;
        if !status.success() {
            bail!("`cargo {}` failed with {status}", args.join(" "));
        }
        Ok(())
    }
}

pub(crate) fn run_verify_publish(
    root: &Path,
    recover: bool,
    require_tag: Option<&str>,
    github_output: Option<&Path>,
) -> Result<()> {
    let meta = WorkspaceMeta::load(root)?;
    let index = SparseHttpIndex::new(CRATES_IO_INDEX)?;
    let plan = verify_publish(
        &meta,
        &index,
        recover,
        require_tag,
        require_tag.is_some(),
        &mut cargo_runner(root),
    )?;
    eprintln!(
        "verify-publish: taskfast-cli {} pending: [{}]",
        plan.cli_version,
        plan.pending.join(" ")
    );
    if let Some(path) = github_output {
        write_github_output(path, &plan)?;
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

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(root);
    for var in local_env_vars() {
        command.env_remove(var);
    }
    let output = command
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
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

fn check_release_preconditions(root: &Path) -> Result<String> {
    let head_ref = git(root, &["symbolic-ref", "HEAD"]).context("HEAD is not on a branch")?;
    if head_ref != "refs/heads/main" {
        bail!("release must run on main, HEAD is {head_ref}");
    }
    if !git(root, &["status", "--porcelain"])?.is_empty() {
        bail!("working tree is not clean");
    }
    git(
        root,
        &[
            "fetch",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )
    .context("fetch origin main")?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let remote = git(root, &["rev-parse", "refs/remotes/origin/main"])?;
    if head != remote {
        bail!("main ({head}) is not at origin/main ({remote})");
    }
    Ok(head)
}

pub(crate) fn release(
    root: &Path,
    level: BumpLevel,
    lock: bool,
    push: bool,
    verify: &mut dyn FnMut() -> Result<()>,
) -> Result<String> {
    let orig_head = check_release_preconditions(root)?;

    let prepared = (|| -> Result<String> {
        let version = crate::run_bump(root, level, !lock, false)?;
        let mut add = vec!["add", "--"];
        add.extend(release_files(lock));
        git(root, &add)?;
        git(
            root,
            &["commit", "-m", &format!("chore(release): v{version}")],
        )?;
        verify()?;
        git(
            root,
            &[
                "tag",
                "-a",
                &format!("taskfast-cli-v{version}"),
                "-m",
                &format!("Release {version}"),
            ],
        )?;
        Ok(version)
    })();
    let version = match prepared {
        Ok(version) => version,
        Err(err) => {
            git(root, &["reset", "--hard", &orig_head])
                .context("restore the pre-release commit")?;
            return Err(err.context("release aborted, tree restored"));
        }
    };

    if push {
        git(
            root,
            &[
                "push",
                "--atomic",
                "origin",
                "refs/heads/main",
                &format!("refs/tags/taskfast-cli-v{version}"),
            ],
        )
        .context("atomic push of main and the release tag")?;
        eprintln!("release: pushed main and taskfast-cli-v{version}");
    } else {
        eprintln!(
            "release: committed and tagged taskfast-cli-v{version} locally; rerun with --push to publish"
        );
    }
    Ok(version)
}

pub(crate) fn run_release(root: &Path, level: BumpLevel, push: bool) -> Result<()> {
    release(root, level, true, push, &mut || {
        let meta = WorkspaceMeta::load(root)?;
        let index = SparseHttpIndex::new(CRATES_IO_INDEX)?;
        verify_publish(&meta, &index, false, None, false, &mut cargo_runner(root)).map(|_| ())
    })
    .map(|_| ())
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
            msg.contains("taskfast-chains") && msg.contains("--recover"),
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
        let index = all(IndexStatus::New);
        let ok = Some("refs/tags/taskfast-cli-v1.2.3");
        assert!(plan_publish(&meta(), &index, false, ok, false).is_ok());
        for bad in [
            "refs/tags/v1.2.3",
            "refs/heads/main",
            "refs/tags/taskfast-cli-v1.2.4",
            "taskfast-cli-v1.2.3",
        ] {
            let err = plan_publish(&meta(), &index, false, Some(bad), false).unwrap_err();
            assert!(format!("{err:#}").contains("tag ref"), "{bad}: {err:#}");
        }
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

    #[test]
    fn a_tag_on_a_side_branch_fails_the_ancestry_check() {
        let repo = repo();
        let m = meta_at(&repo.work);
        let tag = Some("refs/tags/taskfast-cli-v1.2.3");
        let index = all(IndexStatus::New);
        plan_publish(&m, &index, false, tag, true).unwrap();

        git(&repo.work, &["checkout", "-b", "side"]).unwrap();
        commit_file(&repo.work, "side", "side");
        let err = plan_publish(&m, &index, false, tag, true).unwrap_err();
        assert!(format!("{err:#}").contains("ancestor"), "{err:#}");
        plan_publish(&m, &index, false, tag, false).unwrap();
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
                    let head = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
        write_github_output(&path, &plan).unwrap();
        let empty = VerifyPlan {
            cli_version: "1.2.3".to_owned(),
            pending: vec![],
        };
        write_github_output(&path, &empty).unwrap();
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
        release(work, BumpLevel::Patch, false, push, verify)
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

    #[test]
    fn a_failing_verify_restores_the_head_and_leaves_no_tag() {
        let repo = release_repo();
        let before = snapshot(&repo.work);
        let head = git(&repo.work, &["rev-parse", "HEAD"]).unwrap();
        let err = run(&repo.work, true, &mut || bail!("stale sibling")).unwrap_err();
        assert!(format!("{err:#}").contains("stale sibling"));
        assert_untouched(&repo, &before, &head);
        assert_eq!(git(&repo.origin, &["rev-parse", "main"]).unwrap(), head);
    }

    #[test]
    fn a_bump_failure_restores_the_tree() {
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
        run(&repo.work, true, &mut || Ok(())).unwrap_err();
        assert_eq!(git(&repo.origin, &["tag", "--list"]).unwrap(), "");
        assert_eq!(
            git(&repo.origin, &["rev-parse", "main"]).unwrap(),
            origin_head
        );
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
