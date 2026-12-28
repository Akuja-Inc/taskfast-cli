# SPDX-License-Identifier: MIT
"""Keep code/spec changes in Unreleased, using the PR's merge base."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def added_changelog_lines(base: str, head: str) -> list[int]:
    diff = git("diff", "-U0", base, head, "--", "CHANGELOG.md")
    hunk = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")
    added = []
    line_no = None
    for raw in diff.splitlines():
        if raw.startswith("@@"):
            match = hunk.match(raw)
            line_no = int(match.group(1)) if match else None
        elif line_no is None or raw.startswith("\\"):
            continue
        elif raw.startswith("+") and not raw.startswith("+++"):
            added.append(line_no)
            line_no += 1
        elif raw.startswith("-"):
            pass
        else:
            line_no += 1
    return added


def entry_classifications(base: str, head: str) -> tuple[list[tuple[int, str]], bool]:
    lines = git("show", f"{head}:CHANGELOG.md").splitlines()
    violations = []
    unreleased_changed = False
    for number in added_changelog_lines(base, head):
        raw = lines[number - 1]
        text = raw.lstrip()
        marker = bool(re.match(r"^(?:[-+*]|\d+\.)\s+\S", text))
        if not marker:
            if not text or text.startswith("#") or re.match(r"^\[[^\]]+\]:", text):
                continue
            # Only prose indented under its bullet continues that entry; a
            # column-0 paragraph is standalone and owns no bullet.
            if not raw[:1].isspace():
                continue
            previous = next(
                (
                    index
                    for index in reversed(range(number - 1))
                    if re.match(r"^\s*(?:[-+*]|\d+\.)\s+\S", lines[index])
                ),
                None,
            )
            if previous is None or any(
                line.startswith("## ") for line in lines[previous + 1:number - 1]
            ):
                continue
        heading = next(
            (line for line in reversed(lines[:number]) if line.startswith("## ")),
            None,
        )
        if heading != "## Unreleased":
            violations.append((number, heading or "(no release heading)"))
        else:
            unreleased_changed = True
    return violations, unreleased_changed


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base_sha")
    parser.add_argument("head_sha")
    args = parser.parse_args(argv)
    base = git("merge-base", args.base_sha, args.head_sha).strip()
    files = git("diff", "--no-renames", "--name-only", base, args.head_sha).splitlines()

    code = [path for path in files if path.startswith(("crates/", "spec/"))]
    if code and "CHANGELOG.md" not in files:
        print(
            "This PR changes crates/** or spec/** but not CHANGELOG.md. Add an "
            "entry under '## Unreleased' (Keep a Changelog format), or apply "
            "the 'no-changelog' label and say why. See CONTRIBUTING.md.",
            file=sys.stderr,
        )
        return 1

    violations, unreleased_changed = entry_classifications(base, args.head_sha)
    if code and not unreleased_changed:
        print(
            "This PR changes crates/** or spec/** without adding or updating an "
            "entry under '## Unreleased'. Link repairs, formatting, and "
            "standalone paragraphs are not entries.",
            file=sys.stderr,
        )
        return 1
    for number, heading in violations:
        print(
            f"CHANGELOG.md:{number}: entry under released heading {heading!r}; "
            "move it under ## Unreleased",
            file=sys.stderr,
        )
    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
