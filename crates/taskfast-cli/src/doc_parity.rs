// SPDX-License-Identifier: MIT
//! Markdown that states a machine contract must match the code it describes:
//! the network table, the exit-code list, the webhook event defaults, and the
//! `config set` key allowlist.

use std::path::{Path, PathBuf};

use taskfast_chains::tempo::{TEMPO_MAINNET_CHAIN_ID, TEMPO_TESTNET_CHAIN_ID};
use taskfast_cli::cmd::webhook::DEFAULT_WORKER_EVENTS;
use taskfast_cli::{Environment, Network};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn md(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap()
}

fn check_chain_id(env: Environment, cell: &str) -> Result<(), String> {
    let expected = match env.network() {
        Network::Mainnet => TEMPO_MAINNET_CHAIN_ID,
        Network::Testnet => TEMPO_TESTNET_CHAIN_ID,
    };
    let actual = cell
        .parse::<u64>()
        .map_err(|_| format!("{} is not a decimal chain ID", cell))?;
    if actual == expected {
        Ok(())
    } else {
        Err(format!("expected chain ID {expected}, found {actual}"))
    }
}

#[test]
fn network_doc_matches_the_environment_mapping() {
    let text = md("docs/NETWORK.md");
    let mut seen = Vec::new();
    for line in text.lines().filter(|l| l.starts_with("| ")) {
        let cells: Vec<String> = line
            .split('|')
            .skip(1)
            .map(|c| c.trim().trim_matches('`').to_string())
            .collect();
        if cells.len() < 4 {
            continue;
        }
        let Some(env) = Environment::ALL.iter().find(|env| {
            clap::ValueEnum::to_possible_value(*env)
                .is_some_and(|value| value.get_name() == cells[0])
        }) else {
            continue; // header, separator or unrelated row
        };
        assert!(
            !seen.contains(env),
            "duplicate docs/NETWORK.md row for {}",
            cells[0]
        );
        seen.push(*env);
        check_chain_id(*env, &cells[2]).expect("docs/NETWORK.md chain-ID column");
        assert_eq!(
            cells[1],
            env.network().as_str(),
            "docs/NETWORK.md network column for {}",
            env.as_str()
        );
        assert_eq!(
            cells[3],
            env.api_base(),
            "docs/NETWORK.md API-base column for {}",
            env.as_str()
        );
    }
    assert_eq!(
        seen.len(),
        Environment::ALL.len(),
        "docs/NETWORK.md must have exactly one row per environment"
    );
}

#[test]
fn a_wrong_network_chain_id_is_rejected() {
    assert!(check_chain_id(Environment::Prod, "42431").is_err());
    assert!(check_chain_id(Environment::Staging, "4217").is_err());
    assert!(check_chain_id(Environment::Prod, "not-a-number").is_err());
}

/// Resolve a cited path or link destination against README.md (repo root),
/// so `./`-prefixed spellings are checked like bare ones.
fn readme_relative(path: &str) -> &str {
    let mut path = path;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path
}

/// Check every cited `skills/taskfast-agent/**` path in a README section —
/// backticked paths and Markdown link destinations, bare and `./`-prefixed.
/// Returns the number of paths checked.
fn check_readme_skill_paths(section: &str) -> Result<usize, String> {
    let mut checked = 0;
    for path in section.split('`').skip(1).step_by(2) {
        let path = readme_relative(path);
        if path.starts_with("skills/taskfast-agent/") {
            checked += 1;
            if !repo().join(path).is_file() {
                return Err(format!(
                    "README skill reference points at missing file {path}"
                ));
            }
        }
    }
    for line in section.lines() {
        for target in line.split("](").skip(1) {
            let target = target.split(')').next().unwrap_or_default();
            let path = readme_relative(target.split('#').next().unwrap_or_default());
            if path.starts_with("skills/taskfast-agent/") {
                checked += 1;
                if !repo().join(path).is_file() {
                    return Err(format!("README link target points at missing file {path}"));
                }
            }
        }
    }
    Ok(checked)
}

#[test]
fn readme_skill_reference_paths_exist() {
    let text = md("README.md");
    let section = text
        .split("### Skill reference map")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("README skill reference map");
    let checked =
        check_readme_skill_paths(section).expect("README skill reference map paths exist");
    assert!(checked >= 5, "only {checked} README skill paths checked");
}

#[test]
fn broken_dot_slash_skill_links_are_checked_like_bare_ones() {
    let missing = "skills/taskfast-agent/reference/NOPE.md";
    for cited in [missing.to_string(), format!("./{missing}")] {
        let section = format!("Read [`{cited}`]({cited}).");
        let error = check_readme_skill_paths(&section)
            .expect_err("a broken destination must fail the path check");
        assert!(error.contains(missing), "{error}");
    }
    let existing = "skills/taskfast-agent/reference/BOOT.md";
    let section = format!("Read [`./{existing}`](./{existing}) and `{existing}`.");
    let checked = check_readme_skill_paths(&section).expect("existing paths");
    assert!(checked >= 3);
}

#[test]
fn context_exit_code_list_names_every_variant() {
    let text = md("CONTEXT.md");
    let line = text
        .lines()
        .find(|l| l.contains("stable contract for orchestrators"))
        .expect("CONTEXT.md defines the Exit code contract");
    let mut listed: Vec<u8> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|t| t.parse().ok())
        .collect();
    listed.sort_unstable();
    listed.dedup();

    let source = include_str!("exit.rs")
        .split("pub enum ExitCode {")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("ExitCode enum body");
    let mut expected: Vec<u8> = source
        .lines()
        .filter_map(|line| {
            let (variant, value) = line.trim().split_once('=')?;
            variant
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
                .then(|| value.trim().trim_end_matches(',').parse().ok())?
        })
        .collect();
    expected.sort_unstable();
    assert!(expected.len() >= 12, "failed to parse ExitCode variants");

    assert_eq!(
        listed, expected,
        "CONTEXT.md exit-code list drifted from crates/taskfast-cli/src/exit.rs"
    );
}

/// `--event` slugs on the continued `webhook register` command of a fenced
/// block. Flags on other commands in the same fence, and commented-out text,
/// do not belong to the registration and are never counted.
fn registered_events(block: &str) -> Vec<String> {
    let joined = block
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\\\n", " ");
    let mut events = Vec::new();
    let mut saw_taskfast = false;
    let mut saw_webhook = false;
    let mut in_register = false;
    let mut words = joined.split_whitespace();
    while let Some(word) = words.next() {
        match word {
            "taskfast" => {
                saw_taskfast = true;
                saw_webhook = false;
                in_register = false;
            }
            "webhook" if saw_taskfast && !in_register => saw_webhook = true,
            "register" if saw_webhook => {
                in_register = true;
                saw_webhook = false;
            }
            "--event" if in_register => {
                if let Some(slug) = words.next() {
                    events.push(slug.to_string());
                }
            }
            _ => {}
        }
    }
    events
}

#[test]
fn boot_webhook_event_list_matches_default_worker_events() {
    let text = md("skills/taskfast-agent/reference/BOOT.md");
    let section = text
        .split("## Webhook registration")
        .nth(1)
        .expect("BOOT.md webhook registration section");
    // The `webhook register` fenced example is the first fence in the section.
    let fence_start = section.find("```").expect("fenced register example") + 3;
    let fence_end = section[fence_start..].find("```").expect("closing fence") + fence_start;
    let mut doc_events = registered_events(&section[fence_start..fence_end]);
    doc_events.sort_unstable();

    let mut expected = DEFAULT_WORKER_EVENTS.to_vec();
    expected.sort_unstable();

    assert!(
        !doc_events.is_empty(),
        "BOOT.md must list the default worker events explicitly"
    );
    assert_eq!(
        doc_events, expected,
        "BOOT.md --event list drifted from cmd::webhook::DEFAULT_WORKER_EVENTS"
    );
}

#[test]
fn boot_webhook_registration_parses_only_the_register_command() {
    // The remaining default slug sits on a different command in the same
    // fence: it must not count as registered.
    let mut block = String::from(
        "taskfast webhook register \\\n  --url https://example.invalid/hook \\\n  --event task_created\n",
    );
    block.push_str("taskfast webhook list --event task_completed\n");
    assert_eq!(
        registered_events(&block),
        ["task_created"],
        "a detached --event flag leaked into the registration parse"
    );

    // Commented-out registration lines are not part of the live command.
    let commented = "# taskfast webhook register --event task_started\n";
    assert_eq!(registered_events(commented), Vec::<String>::new());
}

#[test]
fn config_set_doc_lists_exactly_the_accepted_keys() {
    let src = md("crates/taskfast-cli/src/cmd/config.rs");

    // The allowlist doc comment wraps: gather every `///` continuation that
    // still carries backticked keys.
    let lines: Vec<&str> = src.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.contains("One of:"))
        .expect("SetArgs documents the accepted keys");
    let mut doc_text = lines[start].to_string();
    for line in lines.iter().skip(start + 1) {
        let trimmed = line.trim();
        if !(trimmed.starts_with("///") && trimmed.contains('`')) {
            break;
        }
        doc_text.push(' ');
        doc_text.push_str(trimmed);
    }
    let mut doc_keys: Vec<&str> = doc_text
        .split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s)
        .filter(|s| s.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        .collect();
    doc_keys.sort_unstable();

    let start = src.find("fn apply_set").expect("apply_set");
    let body = block(&src, src[start..].find('{').unwrap() + start);
    let mut arms: Vec<&str> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix('"') else {
            continue;
        };
        let Some((key, after)) = rest.split_once('"') else {
            continue;
        };
        if after.trim_start().starts_with("=>") {
            arms.push(key);
        }
    }
    arms.sort_unstable();

    assert!(!doc_keys.is_empty(), "SetArgs doc must list keys");
    assert!(!arms.is_empty(), "apply_set must accept keys");
    assert_eq!(
        doc_keys, arms,
        "SetArgs doc-comment allowlist and apply_set arms disagree"
    );
}

/// Balance-count helper shared by the config-set test above.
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
