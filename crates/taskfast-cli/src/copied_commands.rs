// SPDX-License-Identifier: MIT
//! The `taskfast` commands that people and agents copy must parse, so a wrong
//! or missing option in the docs fails CI.

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

use super::Cli;

/// Files whose commands get copied, relative to the repo root.
const DOCS: &[&str] = &[
    "wiki/Quickstart.md",
    "wiki/Commands-Post.md",
    "wiki/Commands-and-Exit-Codes.md",
    "wiki/Commands-Webhook.md",
    "wiki/Agent-Poster-Loop.md",
    "wiki/Network-Configuration.md",
    "docs/NETWORK.md",
    "site/index.html",
    "scripts/build-wiki-site.mjs",
    "site/prompts/_rules.txt",
    "site/prompts/_hire.txt",
    "site/prompts/_work.txt",
    "site/prompts/hire.txt",
    "site/prompts/work.txt",
    "site/prompts/both.txt",
];

/// Templates and shared rules, which may hold no command of their own.
const MAY_BE_EMPTY: &[&str] = &[
    "site/prompts/_rules.txt",
    "site/prompts/hire.txt",
    "site/prompts/work.txt",
    "site/prompts/both.txt",
];

/// The parts of a file that hold commands: ```` ```bash ```` blocks in markdown,
/// `<code id>` blocks in the front page, and all of a prompt.
fn shell_text(path: &str, text: &str) -> String {
    let (open, close) = match path.rsplit_once('.') {
        Some((_, "md")) => ("```bash\n", "\n```"),
        Some((_, "html")) => ("<code id=", "</code>"),
        _ => return text.to_owned(),
    };
    text.split(open)
        .skip(1)
        .filter_map(|block| block.split_once(close))
        .map(|(block, _)| match open {
            "<code id=" => block.split_once('>').map_or("", |(_, code)| code),
            _ => block,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Splits one line as a shell would, as far as the docs need: quotes group, and
/// `|`, `;`, `&` or `#` outside quotes ends the command.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (None, '|' | ';' | '&' | '#') => break,
            (None, _) if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// `<task-id>` and the like stand for a value. The parser checks the shape of
/// ids and hashes, so those get one of the right shape.
fn fill_placeholders(line: &str) -> String {
    let mut filled = String::new();
    let mut rest = line;
    while let Some((before, after)) = rest.split_once('<') {
        filled.push_str(before);
        let Some((name, after)) = after.split_once('>') else {
            filled.push('<');
            rest = after;
            continue;
        };
        filled.push_str(match name {
            _ if name.ends_with("id") => "00000000-0000-4000-8000-000000000000",
            "hash" => "0x0000000000000000000000000000000000000000000000000000000000000000",
            _ => "1",
        });
        rest = after;
    }
    filled + rest
}

/// Every command in `text`. A trailing `\` carries on to the next line, and a
/// line with `…` is a fragment, not a command.
fn commands(text: &str) -> Vec<String> {
    text.replace("\\\n", " ")
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("taskfast ") && !line.contains('…'))
        .map(str::to_owned)
        .collect()
}

/// The commands the front page's game shows. The page builds each from quoted
/// strings, `BS`, `PW` and the job title, after `() => `.
fn game_commands(html: &str) -> String {
    let pw = html
        .split_once("PW = '")
        .and_then(|(_, rest)| rest.split_once('\''))
        .map_or("", |(pw, _)| pw);
    let mut shell = String::new();
    for mut rest in html.split("() => ").skip(1) {
        if !(rest.starts_with("'taskfast ") || rest.starts_with("\"taskfast ")) {
            continue;
        }
        loop {
            rest = rest.trim_start_matches([' ', '+']);
            if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
                let (string, after) = rest[1..].split_once(quote).expect("an unclosed string");
                shell.push_str(&string.replace("\\n", "\n"));
                rest = after;
            } else if let Some(after) = rest.strip_prefix("BS") {
                shell.push(' ');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("PW") {
                shell.push_str(pw);
                rest = after;
            } else if let Some(after) = rest.strip_prefix("q(job())") {
                shell.push_str("'a job'");
                rest = after;
            } else {
                assert!(
                    rest.starts_with([',', ';', '}', ']', '\n']),
                    "a game command this test cannot read: {:.60}",
                    rest
                );
                break;
            }
        }
        shell.push('\n');
    }
    shell
}

/// The commands named inside a sentence: `code` spans in markdown, and the
/// escaped ones in the script that writes llms.txt. Each comes with whether
/// the word before it says to run it.
fn inline_commands(path: &str, text: &str) -> Vec<(String, bool)> {
    let pieces: Vec<Vec<&str>> = match path.rsplit_once('.') {
        Some((_, "md")) => text
            .split("```")
            .step_by(2)
            .map(|prose| prose.split('`').collect())
            .collect(),
        Some((_, "mjs")) => vec![text.split("\\`").collect()],
        _ => Vec::new(),
    };
    pieces
        .iter()
        // Text and spans take turns.
        .flat_map(|parts| parts.as_chunks::<2>().0)
        .filter(|pair| pair[1].starts_with("taskfast ") && !pair[1].contains("<command>"))
        .map(|pair| {
            let before = pair[0].trim_end();
            let before = before
                .strip_suffix(':')
                .unwrap_or(before)
                .to_ascii_lowercase();
            let mut said = before
                .split_whitespace()
                .rev()
                .map(|word| word.trim_start_matches(|c: char| !c.is_ascii_alphabetic()));
            let told_to_run = said.next() == Some("run")
                && !matches!(said.next(), Some("not" | "never" | "don't" | "don’t"));
            // A table cell writes a pipe as `\|`.
            (pair[1].replace("\\|", "|"), told_to_run)
        })
        .collect()
}

/// Whether the command `words` runs takes a wallet password file.
fn takes_wallet_password(words: &[String]) -> bool {
    let cli = Cli::command();
    let Ok(matches) = cli.clone().try_get_matches_from(words) else {
        return false;
    };
    let (mut command, mut matches) = (&cli, &matches);
    while let Some((name, sub)) = matches.subcommand() {
        command = command.find_subcommand(name).expect("a parsed subcommand");
        matches = sub;
    }
    // `init` opens a new wallet only when it makes one.
    (command.get_name() != "init" || words.iter().any(|w| w == "--generate-wallet"))
        && command
            .get_arguments()
            .any(|a| a.get_long() == Some("wallet-password-file"))
}

/// Whether an inline command is meant to be run, not just named: it has a
/// placeholder, or an option after its subcommand.
fn is_example(command: &str) -> bool {
    command.contains('<')
        || command
            .split_whitespace()
            .skip(1)
            .skip_while(|word| word.starts_with('-'))
            .any(|word| word.starts_with("--"))
}

/// Returns how many commands `text` holds, and what is wrong with them.
fn check(path: &str, text: &str) -> (usize, Vec<String>) {
    let shell = match path.rsplit_once('.') {
        Some((_, "mjs")) => String::new(),
        Some((_, "html")) => shell_text(path, text) + "\n" + &game_commands(text),
        _ => shell_text(path, text),
    };
    let mut wrong = Vec::new();
    if path.starts_with("site/prompts/") {
        for line in shell.lines().map(str::trim) {
            if !line.starts_with("taskfast ") && line.contains("taskfast ") && line.contains(" --")
            {
                wrong.push(format!(
                    "{path}: put a command with options on its own line: {line}"
                ));
            }
        }
    }
    let whole = commands(&shell);
    let inline = inline_commands(path, text);
    let checked = whole.len() + inline.len();
    for (command, in_sentence, told_to_run) in whole
        .into_iter()
        .map(|c| (c, false, true))
        .chain(inline.into_iter().map(|(c, told)| (c, true, told)))
    {
        let words = words(&fill_placeholders(&command));
        match Cli::try_parse_from(&words) {
            // A sentence may name a command without all it needs, or ask for
            // its help. An example, or a command the reader is told to run,
            // must have all its arguments.
            Err(e)
                if in_sentence
                    && match e.kind() {
                        ErrorKind::DisplayHelp
                        | ErrorKind::DisplayVersion
                        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => true,
                        ErrorKind::MissingRequiredArgument | ErrorKind::MissingSubcommand => {
                            !told_to_run && !is_example(&command)
                        }
                        _ => false,
                    } => {}
            Err(e) => wrong.push(format!("{path}: {command}\n{e}")),
            // A command that parses can be run as written, so it needs the
            // password file. A bare name in a sentence does not parse.
            Ok(_)
                if takes_wallet_password(&words)
                    && !words
                        .iter()
                        .any(|w| w.starts_with("--wallet-password-file")) =>
            {
                wrong.push(format!(
                    "{path}: {command}\nerror: add --wallet-password-file"
                ));
            }
            Ok(_) => {}
        }
    }
    (checked, wrong)
}

#[test]
fn documented_commands_parse() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut wrong = Vec::new();
    for path in DOCS {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .replace("\r\n", "\n");
        let (checked, errors) = check(path, &text);
        // A file whose commands are no longer found would pass unread.
        assert!(
            checked > 0 || MAY_BE_EMPTY.contains(path),
            "{path}: no command found"
        );
        wrong.extend(errors);
    }
    wrong.extend(event_table_errors(&root));
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// People run the commands in the poster's event table as events arrive, in
/// either shipped copy of the guide.
fn event_table_errors(root: &std::path::Path) -> Vec<String> {
    let mut wrong = Vec::new();
    for path in [
        "skills/taskfast-agent/reference/POSTER.md",
        "crates/taskfast-cli/skills/taskfast-agent/reference/POSTER.md",
    ] {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .replace("\r\n", "\n");
        let (_, table) = text
            .split_once("\n## Poster event dispatch\n")
            .unwrap_or_else(|| panic!("{path}: no event table"));
        let rows: Vec<&str> = table.lines().filter(|line| line.starts_with('|')).collect();
        let (checked, errors) = check(path, &rows.join("\n"));
        assert!(checked > 0, "{path}: no command in the event table");
        wrong.extend(errors);
    }
    wrong
}

/// Pages that say to read bids again. The rest of their commands are not all
/// read above, so their bid reads are checked here.
#[test]
fn bid_reads_in_the_reference_pages_parse() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for path in [
        "wiki/Commands-Task.md",
        "skills/taskfast-agent/reference/POSTER.md",
    ] {
        let text = std::fs::read_to_string(root.join(path)).unwrap();
        let reads: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("taskfast task bids"))
            .collect();
        let (checked, wrong) = check(path, &format!("```bash\n{}\n```\n", reads.join("\n")));
        assert!(checked > 0, "{path}: no bid read found");
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }
}

/// What a new user or agent reads to get set up. `scripts/build-wiki-site.mjs`
/// writes llms.txt.
const SETUP_PAGES: &[&str] = &[
    "site/index.html",
    "wiki/Home.md",
    "wiki/Quickstart.md",
    "scripts/build-wiki-site.mjs",
    "site/prompts/_rules.txt",
    "site/prompts/_hire.txt",
    "site/prompts/_work.txt",
    "site/prompts/hire.txt",
    "site/prompts/work.txt",
    "site/prompts/both.txt",
];

/// Rule (Akuja-Inc/taskfast-cli#485): agents work on production, so setup
/// pages never send a new user to the test network.
#[test]
fn setup_pages_do_not_name_the_test_network_setup() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut wrong = Vec::new();
    for path in SETUP_PAGES {
        let text = std::fs::read_to_string(root.join(path)).unwrap();
        for word in [
            "--env staging",
            "--env=staging",
            "TASKFAST_ENV=staging",
            "--fund",
        ] {
            if text.contains(word) {
                wrong.push(format!("{path}: {word}"));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Each way a command can be written is read, so a bad one there fails.
#[test]
fn a_bad_option_in_any_format_is_found() {
    for (path, text) in [
        ("a.md", "```bash\ntaskfast me --nope\n```\n"),
        ("a.md", "Run `taskfast me --nope` first.\n"),
        ("a.html", "<code id=\"x\">taskfast me --nope</code>"),
        ("a.html", "cmd: () => 'taskfast me' + BS + '--nope',"),
        ("a.html", "also: ['change', () => \"taskfast me --nope\"],"),
        ("site/prompts/a.txt", "   taskfast me --nope\n"),
        ("site/prompts/a.txt", "Run taskfast me --nope\n"),
        ("a.mjs", "- Run \\`taskfast me --nope\\` first.\n"),
        ("a.html", "const ping = () => \"taskfast me --nope\";"),
        (
            "a.md",
            "| 9 | `taskfast escrow payout-approval <task-id>` |\n",
        ),
        (
            "a.md",
            "`taskfast escrow payout-approval --wallet-password-file f`\n",
        ),
        ("a.md", "Then run `taskfast task bids` again.\n"),
        ("a.mjs", "- Then run \\`taskfast task bids\\` again.\n"),
    ] {
        let (_, wrong) = check(path, text);
        assert_eq!(wrong.len(), 1, "{path}: {text}");
    }
}

#[test]
fn inline_run_instructions_require_ids_but_mentions_do_not() {
    for (path, tick) in [("a.md", "`"), ("a.mjs", "\\`")] {
        let errors = |lead: &str, command: &str| {
            let text = format!("- {lead} {tick}{command}{tick} again.\n");
            let (checked, wrong) = check(path, &text);
            assert_eq!(checked, 1, "{path}: {text}");
            wrong
        };
        for lead in ["Run", "Run:", "Then run"] {
            assert!(
                errors(lead, "taskfast task bids <task-id>").is_empty(),
                "{path}: {lead}"
            );
            let wrong = errors(lead, "taskfast task bids");
            assert!(
                wrong.len() == 1 && wrong[0].contains("<ID>"),
                "{path}: {lead}: {wrong:?}"
            );
        }
        for lead in ["See", "After a budget overrun", "Do not run", "Never run"] {
            let wrong = errors(lead, "taskfast task bids");
            assert!(wrong.is_empty(), "{path}: {lead}: {wrong:?}");
        }
    }
}
