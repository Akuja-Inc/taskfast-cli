# SPDX-License-Identifier: MIT
"""Offline fixtures for the pull-request changelog gate."""

from pathlib import Path
import os
import subprocess
import tempfile
import unittest

import changelog_gate


class ChangelogGateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name) / "repo"
        self.repo.mkdir()
        self.git("init", "--quiet")
        (self.repo / "crates").mkdir()
        (self.repo / "crates/a.rs").write_text("fn a() {}\n")
        (self.repo / "CHANGELOG.md").write_text(
            "# Changelog\n\n## Unreleased\n\n## [1.0.0] - 2026-01-01\n\n- old release note\n"
        )
        self.commit("merge base")
        self.base = self.head()
        self.git("branch", "pr")
        (self.repo / "CHANGELOG.md").write_text(
            (self.repo / "CHANGELOG.md").read_text().replace("old release", "new release")
        )
        self.commit("main edits released note")
        self.base_tip = self.head()
        self.git("switch", "--quiet", "pr")

    def git_env(self):
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith("GIT_")
        }
        env.update({"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"})
        return env

    def git(self, *args):
        subprocess.run(
            ["git", *args],
            cwd=self.repo,
            check=True,
            capture_output=True,
            text=True,
            env=self.git_env(),
        )

    def commit(self, message):
        self.git("add", ".")
        self.git(
            "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null",
            "commit", "-qm", message,
        )

    def head(self):
        return subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=self.repo, check=True,
            capture_output=True, text=True, env=self.git_env(),
        ).stdout.strip()

    def gate(self):
        previous = Path.cwd()
        os.chdir(self.repo)
        try:
            return changelog_gate.main([self.base_tip, self.head()])
        finally:
            os.chdir(previous)

    def test_base_only_released_note_change_does_not_reject_valid_pr(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- b\n"))
        self.commit("valid PR entry")
        self.assertEqual(self.gate(), 0)

    def test_valid_bot_note_passes(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace(
                "## Unreleased\n", "## Unreleased\n\n### Changed\n\n- b\n"
            )
        )
        self.commit("bot note")
        self.assertEqual(self.gate(), 0)

    def test_link_only_repair_under_released_heading_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "[fixture]: https://example.invalid\n")
        self.commit("link repair")
        self.assertEqual(self.gate(), 0)

    def test_blank_line_only_edit_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "\n\n")
        self.commit("blank line repair")
        self.assertEqual(self.gate(), 0)

    def test_code_with_only_link_repair_is_rejected(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "[fixture]: https://example.invalid\n")
        self.commit("code with link repair")
        self.assertEqual(self.gate(), 1)

    def test_code_with_standalone_unreleased_paragraph_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- a\n")
        )
        self.commit("pre-existing unreleased entry")
        self.base_tip = self.head()
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path.write_text(
            path.read_text().replace("- a\n", "- a\n\ndetached prose\n")
        )
        self.commit("code with detached unreleased prose")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_standalone_released_paragraph_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "\ndetached released prose\n")
        self.commit("detached released prose")
        self.assertEqual(self.gate(), 1)

    def test_code_with_unindented_continuation_under_unreleased_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- a\n")
        )
        self.commit("pre-existing unreleased entry")
        self.base_tip = self.head()
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path.write_text(
            path.read_text().replace("- a\n", "- a\ncontinuation\n")
        )
        self.commit("code with unindented continuation")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_unindented_continuation_under_released_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "released continuation\n")
        self.commit("docs continuation under release")
        self.assertEqual(self.gate(), 1)

    def test_code_with_one_space_detached_prose_under_unreleased_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- a\n")
        )
        self.commit("pre-existing unreleased entry")
        self.base_tip = self.head()
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path.write_text(
            path.read_text().replace("- a\n", "- a\n\n detached prose\n")
        )
        self.commit("code with one-space detached prose")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_one_space_detached_prose_under_released_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "\n detached prose\n")
        self.commit("docs one-space detached prose under release")
        self.assertEqual(self.gate(), 1)

    def test_code_with_indented_continuation_after_blank_line_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- a\n")
        )
        self.commit("pre-existing unreleased entry")
        self.base_tip = self.head()
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path.write_text(
            path.read_text().replace("- a\n", "- a\n\n  second paragraph\n")
        )
        self.commit("code with blank-line indented continuation")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_indented_continuation_after_blank_line_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "\n  more entry prose\n")
        self.commit("docs blank-line indented continuation")
        self.assertEqual(self.gate(), 1)

    def test_code_with_third_paragraph_change_inside_entry_passes(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace(
                "## Unreleased\n", "## Unreleased\n\n- a\n\n  second paragraph\n"
            )
        )
        self.commit("entry with two paragraphs")
        self.base_tip = self.head()
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path.write_text(
            path.read_text().replace(
                "  second paragraph\n", "  second paragraph\n\n  third paragraph\n"
            )
        )
        self.commit("code with third paragraph change")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_third_paragraph_change_inside_released_entry_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text() + "\n  second paragraph\n\n  third paragraph\n"
        )
        self.commit("third paragraph inside released entry")
        self.assertEqual(self.gate(), 1)

    def test_code_with_quote_line_under_unreleased_passes(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(
            path.read_text().replace("## Unreleased\n", "## Unreleased\n\n- a\n> quoted note\n")
        )
        self.commit("code with quoted note")
        self.assertEqual(self.gate(), 0)

    def test_docs_with_quote_line_under_released_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "> quoted released note\n")
        self.commit("quoted note under release")
        self.assertEqual(self.gate(), 1)

    def test_code_with_released_entry_continuation_is_rejected(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "  released continuation\n")
        self.commit("code with released continuation")
        self.assertEqual(self.gate(), 1)

    def test_docs_with_released_entry_continuation_is_rejected(self):
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "  released continuation\n")
        self.commit("released continuation")
        self.assertEqual(self.gate(), 1)

    def test_entry_under_released_heading_is_rejected(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        path = self.repo / "CHANGELOG.md"
        path.write_text(path.read_text() + "- wrongly released entry\n")
        self.commit("wrong section")
        self.assertEqual(self.gate(), 1)

    def test_code_change_without_changelog_is_rejected(self):
        (self.repo / "crates/b.rs").write_text("fn b() {}\n")
        self.commit("code without note")
        self.assertEqual(self.gate(), 1)

    def test_rust_to_markdown_rename_still_requires_changelog(self):
        self.git("mv", "crates/a.rs", "guide.md")
        self.commit("rename code to docs")
        self.assertEqual(self.gate(), 1)


if __name__ == "__main__":
    unittest.main()
