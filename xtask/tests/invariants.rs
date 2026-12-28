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

/// CommonMark fenced blocks in `text` as (info string, body, byte offset just
/// after the closing fence). A block closes only on a fence line made of
/// backticks alone: a "``` trailing" line does not close it, which is how a
/// malformed closer keeps the following headings inside the code block.
fn fenced_blocks(text: &str) -> Vec<(String, String, usize)> {
    let mut blocks = Vec::new();
    let mut open: Option<(usize, String)> = None;
    let mut body = String::new();
    let mut pos = 0usize;
    for line in text.lines() {
        let line_len = line.len();
        let stripped = line.trim_start();
        let indent = line.len() - stripped.len();
        if let Some((run, info)) = open.take() {
            let closer = stripped.trim_end();
            let closing_run = closer.chars().take_while(|&c| c == '`').count();
            if closing_run >= run && closing_run == closer.len() {
                blocks.push((info, std::mem::take(&mut body), pos + line_len + 1));
            } else {
                body.push_str(line);
                body.push('\n');
                open = Some((run, info));
            }
        } else if indent <= 3 {
            let run = stripped.chars().take_while(|&c| c == '`').count();
            if run >= 3 && !stripped[run..].contains('`') {
                open = Some((run, stripped[run..].trim().to_string()));
                body = String::new();
            }
        }
        pos += line_len + 1;
    }
    blocks
}

fn payment_query() -> &'static str {
    "taskfast task get \"$TASK_ID\" | jq '.data.task.settlement"
}

fn payment_query_is_fenced(section: &str) -> bool {
    fenced_blocks(section)
        .iter()
        .any(|(info, body, _)| info == "bash" && body.contains(payment_query()))
}

/// After the payment block's real closing fence, the review heading must be
/// parsed as a heading outside every fence; a malformed closer swallows it.
fn review_heading_is_parsed_after_payment_block(text: &str) -> bool {
    let Some(end) = fenced_blocks(text)
        .iter()
        .find(|(info, body, _)| info == "bash" && body.contains(payment_query()))
        .map(|(_, _, end)| *end)
    else {
        return false;
    };
    let Some(rest) = text.get(end..) else {
        return false;
    };
    let mut inside = false;
    for line in rest.lines() {
        let stripped = line.trim_start();
        if inside {
            let run = stripped.chars().take_while(|&c| c == '`').count();
            if run >= 3 && run == stripped.trim_end().len() {
                inside = false;
            }
        } else {
            if stripped == "## Review after payment" {
                return true;
            }
            let run = stripped.chars().take_while(|&c| c == '`').count();
            if run >= 3 && !stripped[run..].contains('`') {
                inside = true;
            }
        }
    }
    false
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
        assert!(
            review_heading_is_parsed_after_payment_block(&text),
            "{root}: the review heading must render after the payment block's real closing fence"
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
    // A closer with trailing text does not close the fence in CommonMark, so
    // the block has no real closer and the following heading never renders.
    assert!(!payment_query_is_fenced(&format!(
        "```bash\n{query}\n``` trailing\n"
    )));
    assert!(!review_heading_is_parsed_after_payment_block(&format!(
        "```bash\n{query}\n``` trailing\n## Review after payment\n"
    )));
    assert!(review_heading_is_parsed_after_payment_block(&format!(
        "```bash\n{query}\n```\n## Review after payment\n"
    )));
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
/// not participate in the contract. Any construction whose state is not a
/// string literal (a named constant, a variable) is an error, because the
/// scan would silently miss it.
fn production_recovery_states(src: &str) -> Result<Vec<String>, String> {
    let production = src
        .lines()
        .take_while(|line| !line.trim_start().starts_with("#[cfg(test)]"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut states = Vec::new();
    for (start, _) in production.match_indices("Recovery {") {
        let before = production[..start].trim_end();
        if before.ends_with("struct") || before.ends_with("impl") {
            continue;
        }
        let open = start + "Recovery ".len();
        for line in block(&production, open).lines() {
            let Some((_, value)) = line.split_once("state:") else {
                continue;
            };
            let value = value.trim().trim_end_matches(',');
            match value
                .strip_prefix('"')
                .and_then(|literal| literal.split_once('"').map(|(state, _)| state))
            {
                Some(state) => states.push(state.to_string()),
                None => {
                    return Err(format!(
                        "Recovery literal with a non-literal state: {value:?}"
                    ))
                }
            }
        }
    }
    for (start, _) in production.match_indices("bond_recovery(") {
        let before = production[..start].trim_end();
        if before.ends_with("fn") {
            continue;
        }
        let args = &production[start + "bond_recovery(".len()..];
        let first_arg = args.split(')').next().unwrap_or("");
        match first_arg
            .split_once('"')
            .and_then(|(_, rest)| rest.split_once('"').map(|(state, _)| state))
        {
            Some(state) => states.push(state.to_string()),
            None => {
                return Err(format!(
                    "bond_recovery call with a non-literal state: {:?}",
                    first_arg.trim()
                ))
            }
        }
    }
    Ok(states)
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
        let states =
            production_recovery_states(&src).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        constructed.extend(states);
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
    let mut states = production_recovery_states(production).unwrap();
    states.sort();
    assert_eq!(states, ["brand_new", "confirmed_report_failed"]);
}

#[test]
fn recovery_state_scan_rejects_named_constants() {
    let struct_constant = r#"
        Recovery { operation: "op".into(), state: NEW_STATE, signed_tx_hash: String::new() }
    "#;
    assert!(production_recovery_states(struct_constant).is_err());

    let call_constant = r#"
        bond_recovery(NEW_STATE, &hash, summary, text);
    "#;
    assert!(production_recovery_states(call_constant).is_err());

    let struct_definition_and_impl = r#"
        pub struct Recovery {
            pub state: &'static str,
        }
        impl Recovery {
            pub fn new() -> Self { Recovery { state: "brand_new", .. } }
        }
    "#;
    assert_eq!(
        production_recovery_states(struct_definition_and_impl).unwrap(),
        ["brand_new"]
    );

    let fn_definition = r#"
        fn bond_recovery(
            state: &'static str,
        ) -> Recovery { unimplemented!() }
    "#;
    assert_eq!(
        production_recovery_states(fn_definition).unwrap(),
        Vec::<String>::new()
    );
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
        run_hook_with(repo, records, tmpdir, home, full_gate, None, &[])
    }

    fn run_hook_with(
        repo: &Path,
        records: &str,
        tmpdir: &Path,
        home: &Path,
        full_gate: bool,
        stat_stub: Option<&str>,
        envs: &[(&str, &str)],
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
        if let Some(script) = stat_stub {
            let program = stub.path().join("stat");
            fs::write(&program, script).unwrap();
            let mut permissions = fs::metadata(&program).unwrap().permissions();
            permissions.set_mode(0o700);
            fs::set_permissions(&program, permissions).unwrap();
        }
        let marker = stub.path().join("cargo-was-called");
        let mut command = isolated_command("bash");
        command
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
            .env("TASKFAST_FULL_GATE", if full_gate { "1" } else { "0" });
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

    #[test]
    fn stat_failure_or_non_octal_mode_never_selects_an_unchecked_tmpdir() {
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

        // A TMPDIR candidate that passes -d/-r/-x but whose mode stat cannot
        // answer for (exit 1, or a non-octal value).
        let candidate = fixture.path().join("candidate-tmp");
        fs::create_dir(&candidate).unwrap();
        let real_stat = String::from_utf8(
            isolated_command("bash")
                .arg("-c")
                .arg("command -v stat")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let stat_stub = r#"#!/usr/bin/env bash
if [[ "${STAT_FAIL_ALL:-}" == "1" || "$*" == *"$STAT_FAIL_TARGET"* ]]; then
    if [[ "${STAT_FAIL_BANANA:-}" == "1" ]]; then
        printf 'banana\n'
        exit 0
    fi
    exit 1
fi
exec "$REAL_STAT" "$@"
"#;

        // Both a failed stat and a non-octal answer must send Cargo to the
        // safe HOME fallback, never to the unchecked candidate.
        for banana in ["0", "1"] {
            let (output, selected) = run_hook_with(
                &repo,
                &records,
                &candidate,
                fixture.path(),
                false,
                Some(stat_stub),
                &[
                    ("REAL_STAT", real_stat.as_str()),
                    ("STAT_FAIL_TARGET", candidate.to_str().unwrap()),
                    ("STAT_FAIL_ALL", "0"),
                    ("STAT_FAIL_BANANA", banana),
                ],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(42), "{stderr}");
            assert!(!stderr.contains("invalid integer constant"), "{stderr}");
            assert_ne!(
                selected.trim(),
                candidate.display().to_string(),
                "Cargo must not run on the unchecked TMPDIR"
            );
            // The hook picks the HOME fallback when its real ancestors are
            // vetted-safe, and /tmp otherwise; either is acceptable.
            let selected = selected.trim();
            assert!(
                selected == "/tmp"
                    || selected
                        == fixture
                            .path()
                            .join(".cache/taskfast-pre-push-tmp")
                            .display()
                            .to_string(),
                "unexpected TMPDIR selection: {selected}"
            );
        }

        // When every stat answer fails there is no vetted fallback left: a
        // clear stop instead of Cargo on an unchecked directory.
        let (output, selected) = run_hook_with(
            &repo,
            &records,
            &candidate,
            fixture.path(),
            false,
            Some(stat_stub),
            &[
                ("REAL_STAT", real_stat.as_str()),
                ("STAT_FAIL_TARGET", candidate.to_str().unwrap()),
                ("STAT_FAIL_ALL", "1"),
                ("STAT_FAIL_BANANA", "0"),
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(selected, "", "Cargo must not run at all");
        assert!(
            stderr.contains("no safe TMPDIR fallback worked"),
            "stderr: {stderr} | stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
