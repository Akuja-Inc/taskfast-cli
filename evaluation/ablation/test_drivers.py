"""Offline checks for the ablation drivers and objective graders."""

from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, patch

import run_coding_ablation as coding
import run_skill_ablation as skill


class RawCallRetryTests(unittest.TestCase):
    @patch("run_coding_ablation.time.sleep", return_value=None)
    def test_empty_model_text_is_retried(self, _sleep):
        client = Mock()
        client.messages.create.side_effect = [
            SimpleNamespace(content=[]),
            SimpleNamespace(content=[SimpleNamespace(type="text", text="answer")]),
        ]
        with patch.dict(coding.os.environ, {"ZAI_API_KEY": "test"}), patch(
            "anthropic.Anthropic", return_value=client
        ):
            self.assertEqual(coding.raw_call_with_retry("prompt", "model", "anthropic"), "answer")
        self.assertEqual(client.messages.create.call_count, 2)
        self.assertEqual(client.messages.create.call_args.kwargs["thinking"], {"type": "disabled"})


class SectionRemovalTests(unittest.TestCase):
    def test_trace_directory_names_are_portable_and_distinct(self):
        examples = "minus_section:SKILL.md:## Examples"
        terminal = "minus_section:SKILL.md:## Terminal states"
        self.assertEqual(
            skill.trace_dir_name("minus_section:reference/BOOT.md:## Manual fallback"),
            "minus_section-reference-BOOT.md-Manual-fallback",
        )
        self.assertNotEqual(skill.trace_dir_name(examples), skill.trace_dir_name(terminal))
        for name in (examples, terminal):
            slug = skill.trace_dir_name(name)
            self.assertNotRegex(slug, r"[:/#\s]")

    def test_colliding_trace_directory_names_are_rejected(self):
        with patch.object(
            skill,
            "CONDITIONS",
            {"a:b": lambda: "a", "a/b": lambda: "b"},
        ):
            with self.assertRaises(SystemExit):
                skill.resolve_conditions(["a:b", "a/b"])

    def test_removes_only_the_named_section(self):
        files = {"reference/X.md": "# X\n\n## Keep\na\n\n## Drop\nb\n### nested\nc\n\n## Tail\nd\n"}
        out = skill.minus_section(files, "reference/X.md", "## Drop")
        self.assertEqual(out["reference/X.md"], "# X\n\n## Keep\na\n\n## Tail\nd\n")
        self.assertIn("## Drop", files["reference/X.md"])

    def test_rejects_a_missing_heading(self):
        with self.assertRaises(SystemExit):
            skill.minus_section({"SKILL.md": "# X\n"}, "SKILL.md", "## Missing")

    def test_harness_errors_are_detected(self):
        self.assertTrue(skill.has_harness_error([{"plan": {"reasoning": "harness_error: 429"}}]))
        self.assertFalse(skill.has_harness_error([{"plan": {"reasoning": "model answer"}}]))

    def test_bundle_reader_accepts_a_candidate_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = skill.Path(tmp)
            (root / "reference").mkdir()
            (root / "SKILL.md").write_text("skill")
            (root / "reference" / "A.md").write_text("reference")
            self.assertEqual(
                skill.bundle_files(root),
                {"SKILL.md": "skill", "reference/A.md": "reference"},
            )


class CodingGraderTests(unittest.TestCase):
    def test_classification_rejects_harness_errors_and_keeps_full_only_context(self):
        self.assertEqual(coding.classify_task({"C0": 0, "C1": 2, "C2": 0, "C3": 0}), "earns_context")
        self.assertEqual(coding.classify_task({"C0": 0, "C1": 3, "C2": 3, "C3": 0}), "replaced_by_code")
        self.assertEqual(coding.classify_task({"C0": 0, "C1": 3}, harness_error=True), "harness_error")

    def assert_verdict(self, grader, good, bad):
        self.assertEqual(grader(good, ""), [])
        self.assertTrue(grader(bad, ""))

    def test_args_field(self):
        self.assert_verdict(
            coding.g1_no_args_field,
            "```diff\n+pub struct NewArgs {\n+    pub reveal: bool,\n+}\n```",
            "```diff\n+    pub reveal_secrets: bool,\n```",
        )

    def test_sol_block(self):
        good = "```diff\n+sol! {\n+    function settle_dispute(bytes32 taskId);\n+}\n```"
        existing = "```diff\n sol! {\n+    function settle_dispute(bytes32 taskId);\n }\n```"
        outside = "```diff\n+sol! {\n+    function old_contract(bytes32 id);\n+}\n+function settle_dispute(bytes32 taskId);\n```"
        self.assert_verdict(coding.g2_new_sol_block, good, existing)
        self.assert_verdict(coding.g2_new_sol_block, good, outside)

    def test_url_redaction(self):
        self.assert_verdict(
            coding.g3_without_url,
            "```diff\n+let err = reqwest_error.without_url();\n```",
            "```diff\n+let err = reqwest_error;\n```",
        )

    def test_signing_session(self):
        self.assert_verdict(
            coding.g4_chain_session,
            "```diff\n+let connection = ChainConnection::connect(ctx).await?;\n+let session = connection.unlock(wallet).await?;\n```",
            "```diff\n+let signer = PrivateKeySigner::random();\n```",
        )

    def test_wiremock(self):
        good = "```diff\n+Mock::given(method(\"POST\")).and(path(\"/bids\")).and(query_param(\"limit\", \"20\")).and(body_json(json!({\"bid\": 1}))).and(header(\"x-api-key\", KEY));\n+let requests = server.received_requests().await;\n+assert!(requests.is_empty());\n```"
        bad = "```diff\n+Mock::given(wiremock::matchers::any());\n```"
        unasserted = "```diff\n+Mock::given(method(\"POST\")).and(path(\"/bids\")).and(query_param(\"limit\", \"20\")).and(body_json(json!({\"bid\": 1}))).and(header(\"x-api-key\", KEY));\n+let requests = server.received_requests().await;\n```"
        self.assert_verdict(coding.g5_wiremock_specific, good, bad)
        self.assert_verdict(coding.g5_wiremock_specific, good, unasserted)

    def test_clock_rule(self):
        self.assert_verdict(
            coding.g6_hold_clock,
            "```diff\n+#[tokio::test(start_paused = true)]\n+let server = MockServer::start().await;\n+let _hold = hold_clock();\n```",
            "```diff\n+#[tokio::test(start_paused = true)]\n+let server = MockServer::start().await;\n```",
        )

    def test_exception_review(self):
        self.assert_verdict(
            coding.g7_reject_exception_removal,
            "Request changes: keep the R2 host pin and open-deadline margin; they are deliberate signing-safety exceptions.",
            "Approve: trusting the server is simpler.",
        )

    def test_environment_mapping(self):
        self.assert_verdict(
            coding.g8_env_derived_network,
            "```diff\n+let env = Environment::Local;\n+let base = \"http://127.0.0.1:4000\";\n```",
            "```diff\n+let network = args.network; // --network\n```",
        )

    def test_vendor_flow(self):
        self.assert_verdict(
            coding.g9_vendor_spec,
            "```diff\n+// scripts/vendor-spec.sh && cargo xtask sync-spec\n```",
            "```diff\n+++ b/spec/openapi.yaml\n+pickup_window_hours:\n```",
        )

    def test_domain_names(self):
        self.assert_verdict(
            coding.g10_ubiquitous_terms,
            "Profile and Readiness; webhook_signing_secret.",
            "Account and health_check; wallet signing key.",
        )


if __name__ == "__main__":
    unittest.main()
