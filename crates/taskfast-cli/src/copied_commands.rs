// SPDX-License-Identifier: MIT
//! The `taskfast` commands that people and agents copy must parse, so a wrong
//! or missing option in the docs fails CI.

use clap::Parser;

use super::Cli;

/// Files whose commands get copied, relative to the repo root.
const DOCS: &[&str] = &[
    "wiki/Quickstart.md",
    "wiki/Commands-Post.md",
    "wiki/Commands-and-Exit-Codes.md",
    "site/index.html",
    "site/prompts/_rules.txt",
    "site/prompts/_hire.txt",
    "site/prompts/_work.txt",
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

#[test]
fn documented_commands_parse() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut wrong = Vec::new();
    let mut checked = 0;
    for path in DOCS {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .replace("\r\n", "\n");
        let shell = shell_text(path, &text);
        if path.starts_with("site/prompts/") {
            for line in shell.lines().map(str::trim) {
                assert!(
                    line.starts_with("taskfast ")
                        || !(line.contains("taskfast ") && line.contains(" --")),
                    "{path}: put a command with options on its own line: {line}"
                );
            }
        }
        for command in commands(&shell) {
            checked += 1;
            let words = words(&fill_placeholders(&command));
            if let Err(e) = Cli::try_parse_from(&words) {
                wrong.push(format!("{path}: {command}\n{e}"));
            } else if words.iter().any(|w| w == "--generate-wallet")
                && !words.iter().any(|w| w == "--wallet-password-file")
            {
                wrong.push(format!(
                    "{path}: {command}\nerror: --generate-wallet needs --wallet-password-file"
                ));
            }
        }
    }
    assert!(checked > 30, "only {checked} commands found");
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
