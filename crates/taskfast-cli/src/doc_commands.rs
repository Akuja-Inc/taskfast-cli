// SPDX-License-Identifier: MIT
//! Every `taskfast …` written in the markdown names a real command and real flags.
//!
//! Only names are checked, never values, so docs can keep `<task_id>` and `$VAR`.

use std::path::{Path, PathBuf};

use clap::CommandFactory;

use super::Cli;

/// Markdown that records history or a frozen snapshot, not current behaviour.
const SKIP: &[&str] = &[
    "CHANGELOG.md",
    "docs/specs/",
    "docs/adr/",
    "evaluation/",
    "retros/",
    "wiki/",
];

fn markdown(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "target" || name.starts_with("tmp") {
            continue;
        }
        if path.is_dir() {
            markdown(root, &path, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            && !SKIP.iter().any(|s| rel.starts_with(s))
        {
            out.push(path);
        }
    }
}

/// Code spans and fenced lines, with `\` continuations joined.
fn code(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fenced = false;
    let mut pending: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if fenced {
            let (start, mut joined) = pending.take().unwrap_or((index + 1, String::new()));
            joined.push_str(line.trim_end_matches('\\'));
            if line.ends_with('\\') {
                pending = Some((start, joined));
            } else {
                out.push((start, joined));
            }
        } else {
            out.extend(
                line.split('`')
                    .skip(1)
                    .step_by(2)
                    .map(|span| (index + 1, span.to_string())),
            );
        }
    }
    out
}

/// Split a shell invocation into words without treating quoted spaces as
/// separators. Quote delimiters are not part of the resulting words.
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for ch in text.chars() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            word.push(ch);
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The command words in a supported Markdown invocation.
fn invocation(snippet: &str) -> Option<Vec<String>> {
    let snippet = snippet.trim_start().trim_start_matches("$ ");
    if let Some(rest) = snippet.strip_prefix("taskfast ") {
        return Some(shell_words(rest));
    }
    if let Some((_, rest)) = snippet.split_once("$(taskfast ") {
        return Some(shell_words(rest));
    }
    let words = shell_words(snippet);
    if words.first().is_some_and(|word| word == "cargo")
        && words.get(1).is_some_and(|word| word == "run")
    {
        let separator = words.iter().position(|word| word == "--")?;
        let has_package = words[..separator].windows(2).any(|pair| {
            matches!(pair[0].as_str(), "-p" | "--package") && pair[1] == "taskfast-cli"
        });
        if has_package && separator + 1 < words.len() {
            return Some(words[separator + 1..].to_vec());
        }
    }
    None
}

/// The first unknown subcommand or flag in one invocation (words after `taskfast`).
fn unknown(root: &clap::Command, words: &str) -> Option<String> {
    unknown_tokens(root, shell_words(words).into_iter())
}

fn unknown_tokens(root: &clap::Command, tokens: impl Iterator<Item = String>) -> Option<String> {
    let mut command = root;
    let mut tokens = tokens.peekable();
    while let Some(token) = tokens.next() {
        // A shell operator, comment or prose dash ends the invocation.
        if matches!(
            token.as_str(),
            "|" | "||" | "&&" | ";" | "#" | ">" | "2>" | "→" | "—"
        ) {
            break;
        }
        let bare = token
            .trim_start_matches('[')
            .trim_end_matches([']', ';', ')', ',']);
        if let Some(flag) = bare.strip_prefix("--") {
            let (flag, inline) = match flag.split_once('=') {
                Some((name, _)) => (name, true),
                None => (flag, false),
            };
            if flag.is_empty() || flag == "help" || flag == "version" {
                continue;
            }
            let found = command
                .get_arguments()
                .chain(root.get_arguments())
                .find(|arg| arg.get_long() == Some(flag));
            let Some(arg) = found else {
                return Some(format!("--{flag}"));
            };
            if !inline && arg.get_action().takes_values() {
                let optional_value = tokens.peek().is_some_and(|next| {
                    !next.starts_with('-')
                        && !matches!(
                            next.as_str(),
                            "|" | "||" | "&&" | ";" | "#" | ">" | "2>" | "→" | "—"
                        )
                });
                if optional_value {
                    tokens.next();
                }
            }
        } else if command.has_subcommands() {
            // `approve|dispute` and `approve/dispute` name several commands.
            let names: Vec<&str> = bare.split(['|', '/']).collect();
            if !bare.starts_with(|c: char| c.is_ascii_lowercase()) {
                break;
            }
            if let Some(name) = names.iter().find(|n| command.find_subcommand(n).is_none()) {
                return Some((*name).to_string());
            }
            command = command.find_subcommand(names[0]).unwrap();
        }
    }
    None
}

#[test]
fn documented_commands_exist() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    markdown(&repo, &repo, &mut files);
    assert!(
        files.len() > 20,
        "found only {} markdown files",
        files.len()
    );

    let mut command = Cli::command();
    command.build();
    let mut checked = 0;
    let mut wrong = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let rel = file.strip_prefix(&repo).unwrap().display().to_string();
        for (line, snippet) in code(&text) {
            let invocation = invocation(&snippet);
            if let Some(tokens) = invocation {
                checked += 1;
                if let Some(name) = unknown_tokens(&command, tokens.into_iter()) {
                    wrong.push(format!("{rel}:{line}: `{name}` in `{snippet}`"));
                }
            }
        }
    }
    assert!(checked > 200, "only {checked} invocations checked");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_wrong_name_is_reported() {
    let mut command = Cli::command();
    command.build();
    assert_eq!(
        unknown(&command, "task frobnicate"),
        Some("frobnicate".into())
    );
    assert_eq!(
        unknown(&command, "post --network=mainnet"),
        Some("--network".into())
    );
    assert_eq!(unknown(&command, "task get <task_id> --env prod"), None);
    let cargo = invocation("cargo run -p taskfast-cli -- config frobnicate").unwrap();
    assert_eq!(
        unknown_tokens(&command, cargo.into_iter()),
        Some("frobnicate".into()),
        "cargo run examples must reach the command gate"
    );
    let markdown = "```bash\n$ cargo run --locked -p taskfast-cli -- config frobnicate\n$ cargo run -p taskfast-cli -- config --verbose --frobnicate\n```";
    let mut snippets = code(markdown).into_iter();
    let first = invocation(&snippets.next().unwrap().1).unwrap();
    assert_eq!(
        unknown_tokens(&command, first.into_iter()),
        Some("frobnicate".into())
    );
    let second = invocation(&snippets.next().unwrap().1).unwrap();
    assert_eq!(
        unknown_tokens(&command, second.into_iter()),
        Some("--frobnicate".into())
    );
    let quoted = invocation(
        "cargo run -p taskfast-cli -- --config \"scratch config.json\" task get <task_id>",
    )
    .unwrap();
    assert_eq!(unknown_tokens(&command, quoted.into_iter()), None);
    assert_eq!(
        unknown(&command, "task get <task_id> --config \"a b\""),
        None,
        "a quoted flag value must not become a subcommand"
    );
}
