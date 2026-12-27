// SPDX-License-Identifier: MIT
//! Repo-policy invariants: AGENTS.md / ADR rules that prose kept restating,
//! enforced here so the prose can shrink to a pointer.
//!
//! Each test names the rule it pins. All checks are textual scans over the
//! tracked sources — cheap, dependency-free, and green on a fresh checkout.

use std::fs;
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn read(rel: &str) -> String {
    fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn rust_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "target" {
            continue;
        }
        if path.is_dir() {
            rust_files_under(&path, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            out.push(path);
        }
    }
}

fn md_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "target" {
            continue;
        }
        if path.is_dir() {
            md_files_under(&path, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
}

/// Balance-count the braces of the block opened at `open` (index of `{`).
fn block(src: &str, open: usize) -> &str {
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    for (i, &b) in bytes[open..].iter().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=open + i];
                }
            }
            _ => {}
        }
    }
    &src[open..]
}

/// ADR-0001 (`docs/adr/0001-*`): `pub trait Chain` is identity-only. Signing
/// surfaces live as free functions in chain modules, never on the trait.
#[test]
fn adr_0001_chain_trait_declares_no_signing_methods() {
    let src = read("crates/taskfast-chains/src/chain.rs");
    let start = src
        .find("pub trait Chain")
        .expect("crates/taskfast-chains/src/chain.rs defines pub trait Chain");
    let open = src[start..].find('{').expect("trait body") + start;
    for line in block(&src, open).lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("fn ")
            .or_else(|| trimmed.strip_prefix("async fn "))
        else {
            continue;
        };
        let name = rest.split(['(', ':', '<']).next().unwrap();
        for banned in ["sign", "send", "broadcast", "approve", "transfer"] {
            assert!(
                !name.to_ascii_lowercase().contains(banned),
                "trait Chain must stay identity-only (ADR-0001); found `fn {name}`"
            );
        }
    }
}

/// ADR-0003 (`docs/adr/0003-*`): errors never print an endpoint. Every source
/// file that names `reqwest::Error` must strip the URL from the mapped error
/// (`without_url`), or be allowlisted here because a downstream helper strips
/// it on the only path out.
#[test]
fn adr_0003_reqwest_errors_drop_the_request_url() {
    for dir in ["crates/taskfast-cli/src", "crates/taskfast-agent/src"] {
        let mut files = Vec::new();
        rust_files_under(&repo().join(dir), &mut files);
        for file in files {
            let src = fs::read_to_string(&file).unwrap();
            for (start, _) in src.match_indices("impl From<reqwest::Error>") {
                let open = src[start..].find('{').unwrap() + start;
                let rel = file.strip_prefix(repo()).unwrap().display().to_string();
                assert!(
                    block(&src, open).contains("without_url"),
                    "{rel}: a From<reqwest::Error> mapping does not call .without_url() (ADR-0003)"
                );
            }
        }
    }
}

/// ADR-0003: the log filter must drop every transport target whose handshake
/// or frame logs carry the API key, and `--verbose` must not be able to
/// re-enable them.
#[test]
fn adr_0003_trace_filters_every_sensitive_log_target() {
    let main_rs = read("crates/taskfast-cli/src/main.rs");
    let start = main_rs
        .find("SENSITIVE_LOG_TARGETS")
        .expect("main.rs defines SENSITIVE_LOG_TARGETS");
    let open = main_rs[start..].find("= [").unwrap() + start + 1;
    let close = main_rs[open..].find(']').unwrap() + open;
    let listed: Vec<&str> = main_rs[open + 1..close]
        .split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s)
        .collect();
    let required = [
        "tungstenite",
        "tokio_tungstenite",
        "hyper",
        "hyper_util",
        "h2",
        "reqwest",
        "rustls",
    ];
    for target in required {
        assert!(
            listed.contains(&target),
            "SENSITIVE_LOG_TARGETS must include {target} (ADR-0003); got {listed:?}"
        );
    }
    assert_eq!(
        listed.len(),
        required.len(),
        "SENSITIVE_LOG_TARGETS drifted: {listed:?} vs the ADR-0003 set {required:?} — update this invariant together with the filter"
    );
}

/// ADR-0005 (`docs/adr/0005-one-signing-order.md`): one signing order. A
/// signing command opens a `ChainConnection` session; only wallet creation and
/// the session internals may hold a raw `PrivateKeySigner`.
#[test]
fn adr_0005_private_key_signer_is_confined_to_wallet_creation_and_session() {
    const ALLOWED: &[&str] = &[
        // Keystore → signer wallet creation (`taskfast init`, `wallet`).
        "crates/taskfast-cli/src/bootstrap/wallet.rs",
        // Shared keystore/password resolver feeding ChainConnection::unlock.
        "crates/taskfast-cli/src/cmd/wallet_args.rs",
        // ChainConnection internals: the session itself.
        "crates/taskfast-cli/src/tempo_session.rs",
    ];
    let mut files = Vec::new();
    rust_files_under(&repo().join("crates/taskfast-cli/src"), &mut files);
    for file in files {
        let src = fs::read_to_string(&file).unwrap();
        if !src.contains("PrivateKeySigner") {
            continue;
        }
        let rel = file.strip_prefix(repo()).unwrap().display().to_string();
        assert!(
            ALLOWED.contains(&rel.as_str()),
            "{rel}: constructs PrivateKeySigner outside wallet creation / ChainConnection (ADR-0005)"
        );
    }
}

/// AGENTS.md (wiremock rule): a mock that matches `any()` request asserts a
/// request count, never a behavior — so it may only appear with `.expect(0)`
/// (the zero-request guard) on the same builder chain. This narrow scan does
/// not check request values or assert unexpected requests; AGENTS.md remains
/// authoritative for those duties.
#[test]
fn wiremock_any_matcher_is_only_used_with_expect_zero() {
    for dir in [
        "crates/taskfast-cli/tests",
        "crates/taskfast-client/tests",
        "crates/taskfast-agent/tests",
    ] {
        let mut files = Vec::new();
        rust_files_under(&repo().join(dir), &mut files);
        for file in files {
            let src = fs::read_to_string(&file).unwrap();
            for (idx, line) in src.lines().enumerate() {
                if !line.contains("matchers::any()") {
                    continue;
                }
                let mut window = String::new();
                for line in src.lines().skip(idx).take(8) {
                    window.push_str(line);
                    window.push(' ');
                    if line.contains(".mount") {
                        break;
                    }
                }
                let rel = file.strip_prefix(repo()).unwrap().display().to_string();
                assert!(
                    window.contains(".expect(0)"),
                    "{rel}:{}: wiremock any() is allowed only with .expect(0) (AGENTS.md wiremock rule)",
                    idx + 1
                );
            }
        }
    }
}

/// AGENTS.md (clock rule): check exact waits in a paused-clock test with no
/// socket; a test that pauses the clock and uses real sockets must hold the
/// clock during the I/O (`hold_clock`). This lexical scan covers only the
/// explicit `start_paused = true` spelling in integration-test crates. It does
/// not recognize other clock APIs, prove guard lifetime, or follow delegated I/O;
/// the prose rule and behavioral tests remain authoritative.
#[test]
fn paused_clock_tests_over_real_sockets_hold_the_clock() {
    for dir in [
        "crates/taskfast-cli/tests",
        "crates/taskfast-client/tests",
        "crates/taskfast-agent/tests",
    ] {
        let mut files = Vec::new();
        rust_files_under(&repo().join(dir), &mut files);
        for file in files {
            let src = fs::read_to_string(&file).unwrap();
            if !src.contains("start_paused = true") {
                continue;
            }
            if !(src.contains("MockServer") || src.contains("TcpListener")) {
                continue;
            }
            let rel = file.strip_prefix(repo()).unwrap().display().to_string();
            assert!(
                src.contains("hold_clock"),
                "{rel}: pauses the clock over a real socket without hold_clock (AGENTS.md clock rule)"
            );
            for (start, _) in src.match_indices("#[tokio::test(start_paused = true)]") {
                let tail = &src[start..];
                let function = tail.find("async fn ").expect("paused test function");
                let open = tail[function..].find('{').unwrap() + function;
                let body = block(tail, open);
                if body.contains("MockServer") || body.contains("TcpListener") {
                    assert!(
                        body.contains("hold_clock"),
                        "{rel}: a paused-clock test uses a real socket without holding the clock during its I/O"
                    );
                }
            }
        }
    }
}

/// AGENTS.md ("Deliberate client-side exceptions"): every cited path must
/// exist and every `symbol` in `path` citation must name code that is there,
/// so the exception list cannot rot into folklore.
#[test]
fn deliberate_exception_citations_point_at_real_code() {
    let agents = read("AGENTS.md");
    let section = agents
        .split("### Deliberate client-side exceptions")
        .nth(1)
        .expect("AGENTS.md deliberate-exceptions section")
        .split("\n## ")
        .next()
        .unwrap()
        .to_string();

    let mut paths: Vec<String> = Vec::new();
    let mut token = section.match_indices('`');
    while let Some((start, _)) = token.next() {
        let Some((end, _)) = token.next() else {
            break;
        };
        let inner = &section[start + 1..end];
        if inner.starts_with("crates/") {
            paths.push(inner.to_string());
        }
    }
    assert!(
        paths.len() >= 6,
        "expected the deliberate-exception paths, found {paths:?}"
    );
    for path in &paths {
        assert!(
            repo().join(path).is_file(),
            "AGENTS.md cites {path} but the file does not exist"
        );
    }

    // `symbol` in `path` citations.
    let mut scan = section.as_str();
    while let Some(pos) = scan.find("` in `") {
        let sym_start = scan[..pos]
            .rfind('`')
            .expect("opening backtick of the symbol");
        let symbol = &scan[sym_start + 1..pos];
        let rest = &scan[pos + "` in `".len()..];
        let path_end = rest.find('`').expect("closing backtick of the path");
        let path = &rest[..path_end];
        if path.starts_with("crates/") {
            let src = read(path);
            assert!(
                src.contains(symbol),
                "AGENTS.md cites `{symbol}` in {path} but the symbol is not there"
            );
        }
        scan = &rest[path_end + 1..];
    }
}

/// AGENTS.md: the bundled copy under `crates/taskfast-cli/skills/` is a
/// byte-for-byte mirror of the marketplace bundle `skills/taskfast-agent/`.
#[test]
fn bundled_skill_matches_the_marketplace_bundle_byte_for_byte() {
    fn bundle(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        md_files_under(root, &mut out);
        out.sort();
        out.into_iter()
            .map(|p| {
                let rel = p.strip_prefix(root).unwrap().display().to_string();
                (rel, fs::read(&p).unwrap())
            })
            .collect()
    }
    let marketplace = bundle(&repo().join("skills/taskfast-agent"));
    let bundled = bundle(&repo().join("crates/taskfast-cli/skills/taskfast-agent"));
    assert!(
        !marketplace.is_empty(),
        "skills/taskfast-agent/ has no markdown files"
    );
    assert_eq!(
        marketplace, bundled,
        "bundled skill drifted from skills/taskfast-agent/ — re-sync crates/taskfast-cli/skills/taskfast-agent/"
    );
}

fn bash_blocks(section: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in section.lines() {
        let trimmed = line.trim_start();
        if trimmed == "```bash" {
            current = Some(String::new());
        } else if trimmed.starts_with("```") {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
        } else if let Some(block) = &mut current {
            block.push_str(line);
            block.push('\n');
        }
    }
    blocks
}

fn payment_query_is_fenced(section: &str) -> bool {
    bash_blocks(section)
        .iter()
        .any(|block| block.contains("taskfast task get \"$TASK_ID\" | jq '.data.task.settlement"))
}

#[test]
fn poster_payment_tracking_remains_a_visible_bash_example() {
    for root in [
        "skills/taskfast-agent",
        "crates/taskfast-cli/skills/taskfast-agent",
        "evaluation/ablation/compacted_skill",
    ] {
        let text = read(&format!("{root}/reference/POSTER.md"));
        let rest = text
            .split("### Payment tracking")
            .nth(1)
            .expect("POSTER payment-tracking section");
        let section = rest.split("\n---").next().unwrap();
        assert!(rest.contains("## Review after payment"));
        assert!(
            payment_query_is_fenced(section),
            "{root}: settlement query must be inside the payment Bash block"
        );
    }
}

#[test]
fn payment_query_outside_bash_fails_the_rendering_guard() {
    let query = "taskfast task get \"$TASK_ID\" | jq '.data.task.settlement'";
    assert!(!payment_query_is_fenced(&format!(
        "```bash\ntrue\n```\n{query}\n"
    )));
    assert!(payment_query_is_fenced(&format!("```bash\n{query}\n```\n")));
}

/// GitHub-style anchor slugs for the link-integrity check.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter_map(|c| match c {
            'a'..='z' | '0'..='9' | '-' | '_' => Some(c),
            ' ' => Some('-'),
            _ => None,
        })
        .collect()
}

fn heading_slugs(text: &str) -> Vec<String> {
    let mut slugs = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            let trimmed = line.trim_start();
            let level = trimmed.chars().take_while(|&c| c == '#').count();
            if level > 0 && trimmed[level..].starts_with(' ') {
                slugs.push(slug(&trimmed[level..]));
            }
        }
    }
    slugs
}

/// Skill bundle integrity: every relative link and `#anchor` inside
/// `skills/taskfast-agent/` resolves.
#[test]
fn skill_markdown_links_and_anchors_resolve() {
    let root = repo().join("skills/taskfast-agent");
    let mut files = Vec::new();
    md_files_under(&root, &mut files);
    assert!(!files.is_empty(), "skill bundle has no markdown files");

    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let rel = file.strip_prefix(&root).unwrap().display().to_string();
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while let Some(off) = text[i..].find("](") {
            let target_start = i + off + 2;
            let Some(target_end_rel) = bytes[target_start..].iter().position(|&b| b == b')') else {
                break;
            };
            let target = &text[target_start..target_start + target_end_rel];
            i = target_start + target_end_rel;
            // Strip a Markdown link title: [x](path "title").
            let target = target.split(' ').next().unwrap();
            let (path_part, anchor) = match target.split_once('#') {
                Some((p, a)) => (p, Some(a)),
                None => (target, None),
            };
            if path_part.starts_with("http://")
                || path_part.starts_with("https://")
                || path_part.starts_with("mailto:")
            {
                continue;
            }
            let target_file = if path_part.is_empty() {
                file.clone()
            } else {
                file.parent().unwrap().join(path_part)
            };
            assert!(
                target_file.is_file(),
                "{rel}: link target `{target}` does not resolve"
            );
            if let Some(anchor) = anchor {
                let target_text = fs::read_to_string(&target_file).unwrap();
                let slugs = heading_slugs(&target_text);
                assert!(
                    slugs.iter().any(|s| s == &slug(anchor)),
                    "{rel}: anchor `#{anchor}` not found in {} (have {slugs:?})",
                    target_file.display()
                );
            }
        }
    }
}

/// Collect states only from production `Recovery` literals and direct
/// `bond_recovery` construction calls; fixture text and unrelated slugs do
/// not participate in the contract.
fn production_recovery_states(src: &str) -> Vec<String> {
    let production = src
        .lines()
        .take_while(|line| !line.trim_start().starts_with("#[cfg(test)]"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut states = Vec::new();
    for (start, _) in production.match_indices("Recovery {") {
        let open = start + "Recovery ".len();
        for line in block(&production, open).lines() {
            let Some((_, value)) = line.split_once("state:") else {
                continue;
            };
            let value = value.trim();
            if let Some(literal) = value.strip_prefix('"') {
                if let Some((state, _)) = literal.split_once('"') {
                    states.push(state.to_string());
                }
            }
        }
    }
    for (start, _) in production.match_indices("bond_recovery(") {
        let args = &production[start + "bond_recovery(".len()..];
        let first_arg = args.split(')').next().unwrap_or("");
        if let Some((_, rest)) = first_arg.split_once('"') {
            if let Some((state, _)) = rest.split_once('"') {
                states.push(state.to_string());
            }
        }
    }
    states
}

/// `Recovery::state` is machine-readable contract (`error.partial.state`).
/// The slug list documented on the field must be exactly the set the CLI
/// constructs — neither stale slugs in the doc, nor undocumented states in
/// the code.
#[test]
fn recovery_state_documentation_matches_the_constructed_set() {
    let partial = read("crates/taskfast-cli/src/partial.rs");
    let lines: Vec<&str> = partial.lines().collect();
    let field = lines
        .iter()
        .position(|line| line.contains("pub state: &'static str,"))
        .expect("partial.rs Recovery.state field");
    let mut doc_lines = Vec::new();
    for line in lines[..field].iter().rev() {
        if !line.trim_start().starts_with("///") {
            break;
        }
        doc_lines.push(*line);
    }
    let doc = doc_lines.join(" ");
    let documented: Vec<&str> = doc
        .split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        .collect();
    assert!(
        documented.len() >= 4,
        "partial.rs must document the recovery-state slugs; found {documented:?}"
    );

    let mut files = Vec::new();
    rust_files_under(&repo().join("crates/taskfast-cli/src"), &mut files);
    let mut constructed: Vec<String> = Vec::new();
    for file in files {
        let src = fs::read_to_string(&file).unwrap();
        constructed.extend(production_recovery_states(&src));
    }
    constructed.sort();
    constructed.dedup();

    let mut documented_sorted: Vec<String> = documented.iter().map(|s| s.to_string()).collect();
    documented_sorted.sort();

    assert_eq!(
        documented_sorted, constructed,
        "Recovery.state docs and construction sites disagree — update partial.rs and the sites together"
    );
}

#[test]
fn recovery_state_scan_uses_production_construction_sites_only() {
    let production = r#"
        Recovery { operation: "op".into(), state: "brand_new", signed_tx_hash: String::new() }
        bond_recovery("confirmed_report_failed", "hash", summary, text);
        let unrelated = "fixture_failed";
        #[cfg(test)]
        Recovery { operation: "op".into(), state: "test_only", signed_tx_hash: String::new() }
    "#;
    let mut states = production_recovery_states(production);
    states.sort();
    assert_eq!(states, ["brand_new", "confirmed_report_failed"]);
}

#[cfg(unix)]
mod pre_push_fixture {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn isolated_command(program: &str) -> Command {
        let mut command = Command::new(program);
        // A pre-push hook exports Git variables that would redirect fixture operations.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = isolated_command("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .status()
            .expect("run git");
        assert!(status.success(), "git {:?} failed", args);
    }

    fn commit(repo: &Path, message: &str) {
        git(repo, &["add", "."]);
        git(
            repo,
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-m",
                message,
            ],
        );
    }

    fn run_hook(
        repo: &Path,
        records: &str,
        tmpdir: &Path,
        home: &Path,
        full_gate: bool,
    ) -> (std::process::Output, String) {
        let stub = tempfile::tempdir().unwrap();
        for name in ["cargo", "cargo-audit", "cargo-deny", "cargo-machete"] {
            let program = stub.path().join(name);
            fs::write(
                &program,
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$TMPDIR\" > \"$CARGO_MARKER\"\nexit 42\n",
            )
            .unwrap();
            let mut permissions = fs::metadata(&program).unwrap().permissions();
            permissions.set_mode(0o700);
            fs::set_permissions(&program, permissions).unwrap();
        }
        let marker = stub.path().join("cargo-was-called");
        let mut command = isolated_command("bash");
        let mut child = command
            .arg(super::repo().join(".githooks/pre-push"))
            .current_dir(repo)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    stub.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("HOME", home)
            .env("TMPDIR", tmpdir)
            .env("CARGO_MARKER", &marker)
            .env("TASKFAST_FULL_GATE", if full_gate { "1" } else { "0" })
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn pre-push");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(records.as_bytes())
            .unwrap();
        let output = child.wait_with_output().expect("pre-push exits");
        let selected = fs::read_to_string(marker).unwrap_or_default();
        (output, selected)
    }

    #[test]
    fn rust_to_markdown_rename_runs_the_cargo_gate() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(repo.join("crates")).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join("crates/example.rs"), "fn main() {}\n").unwrap();
        commit(&repo, "base");
        let base = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        git(&repo, &["mv", "crates/example.rs", "example.md"]);
        commit(&repo, "rename source to Markdown");
        let head = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let (output, selected) = run_hook(
            &repo,
            &format!("refs/heads/main {head} refs/heads/main {base}\n"),
            &std::env::temp_dir(),
            fixture.path(),
            false,
        );
        assert_eq!(
            output.status.code(),
            Some(42),
            "rename skipped Cargo: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(selected, "", "the Rust half of the rename must run Cargo");
    }

    #[test]
    fn markdown_only_multi_ref_push_still_skips_cargo() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join("a.md"), "a\n").unwrap();
        fs::write(repo.join("guide with space.md"), "guide\n").unwrap();
        commit(&repo, "base");
        let base = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        fs::write(repo.join("a.md"), "changed\n").unwrap();
        fs::write(repo.join("guide with space.md"), "changed guide\n").unwrap();
        commit(&repo, "Markdown only");
        let head = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let record = format!("refs/heads/main {head} refs/heads/main {base}\n");
        let (output, selected) = run_hook(
            &repo,
            &format!("{record}{record}"),
            &std::env::temp_dir(),
            fixture.path(),
            false,
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(selected, "", "Markdown-only pushes must not run Cargo");
    }

    #[test]
    fn markdown_only_full_gate_runs_supply_chain_checks() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join("guide.md"), "guide\n").unwrap();
        commit(&repo, "base");
        let base = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        fs::write(repo.join("guide.md"), "changed\n").unwrap();
        commit(&repo, "Markdown only");
        let head = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let (output, selected) = run_hook(
            &repo,
            &format!("refs/heads/main {head} refs/heads/main {base}\n"),
            &std::env::temp_dir(),
            fixture.path(),
            true,
        );
        assert_eq!(output.status.code(), Some(42));
        assert_ne!(
            selected, "",
            "the full gate must reach its supply-chain check"
        );
    }

    #[test]
    fn nonsticky_group_write_tmpdir_uses_a_safe_fallback() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join("guide.md"), "guide\n").unwrap();
        commit(&repo, "base");
        let base = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        fs::write(repo.join("crates"), "not markdown\n").unwrap();
        commit(&repo, "non-Markdown change");
        let head = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let shared = fixture.path().join("group-shared");
        fs::create_dir(&shared).unwrap();
        let mut mode = fs::metadata(&shared).unwrap().permissions();
        mode.set_mode(0o770);
        fs::set_permissions(&shared, mode).unwrap();
        let unsafe_tmp = shared.join("tmp");
        fs::create_dir(&unsafe_tmp).unwrap();
        let mut mode = fs::metadata(&unsafe_tmp).unwrap().permissions();
        mode.set_mode(0o700);
        fs::set_permissions(&unsafe_tmp, mode).unwrap();
        let (output, selected) = run_hook(
            &repo,
            &format!("refs/heads/main {head} refs/heads/main {base}\n"),
            &unsafe_tmp,
            fixture.path(),
            false,
        );
        assert_eq!(
            output.status.code(),
            Some(42),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(selected.trim(), unsafe_tmp.display().to_string());
        assert_ne!(selected.trim(), "");
    }

    #[test]
    fn missing_tmpdir_and_unsafe_home_use_verified_fallbacks() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join("crates"), "not markdown\n").unwrap();
        commit(&repo, "base");
        let base = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        fs::write(repo.join("crates"), "changed\n").unwrap();
        commit(&repo, "non-Markdown change");
        let head = String::from_utf8(
            isolated_command("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let records = format!("refs/heads/main {head} refs/heads/main {base}\n");
        let missing = fixture.path().join("missing-tmp");

        let (output, selected) = run_hook(&repo, &records, &missing, fixture.path(), false);
        assert_eq!(output.status.code(), Some(42));
        assert_ne!(selected, "", "a missing TMPDIR must select a safe fallback");

        let unsafe_home = fixture.path().join("unsafe-home");
        fs::create_dir(&unsafe_home).unwrap();
        let mut mode = fs::metadata(&unsafe_home).unwrap().permissions();
        mode.set_mode(0o770);
        fs::set_permissions(&unsafe_home, mode).unwrap();
        let (output, selected) = run_hook(&repo, &records, &missing, &unsafe_home, false);
        assert_eq!(output.status.code(), Some(42));
        assert_eq!(
            selected.trim(),
            "/tmp",
            "an unsafe HOME must not be trusted"
        );
    }
}
