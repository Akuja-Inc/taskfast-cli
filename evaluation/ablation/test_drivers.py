"""Offline checks for the ablation drivers and objective graders."""

from pathlib import Path
from types import SimpleNamespace
import json
import os
import shutil
import signal
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

import run_coding_ablation as coding
import run_skill_ablation as skill


class RawCallRetryTests(unittest.TestCase):
    @patch("run_skill_ablation.time.sleep", return_value=None)
    def test_skill_empty_then_thinking_text_is_retried(self, _sleep):
        client = Mock()
        client.messages.create.side_effect = [
            SimpleNamespace(content=[]),
            SimpleNamespace(content=[
                SimpleNamespace(type="thinking", thinking="plan"),
                SimpleNamespace(type="text", text="{}"),
            ]),
        ]
        with patch.dict(skill.os.environ, {"ZAI_API_KEY": "test"}), patch(
            "anthropic.Anthropic", return_value=client
        ):
            self.assertEqual(skill.call_with_retry("", "prompt", "model", "anthropic"), {})
        self.assertEqual(client.messages.create.call_count, 2)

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


class HelpSafetyTests(unittest.TestCase):
    def test_build_help_drops_credentials_and_cached_help_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "taskfast"
            binary.write_text(
                "#!/usr/bin/env python3\n"
                "import os\n"
                "print('[env: TASKFAST_API_KEY=' + os.environ.get('TASKFAST_API_KEY', '') + ']')\n"
                "print('[env: TASKFAST_HUMAN_API_KEY=' + os.environ.get('TASKFAST_HUMAN_API_KEY', '') + ']')\n"
                "print('[env: TEMPO_RPC_URL=' + os.environ.get('TEMPO_RPC_URL', '') + ']')\n"
            )
            binary.chmod(0o700)
            cache = root / "generated_help.txt"
            with patch.object(skill, "HELP_CACHE", cache), patch.dict(
                skill.os.environ,
                {"TASKFAST_API_KEY": "agent-synthetic", "TASKFAST_HUMAN_API_KEY": "pat-synthetic", "TEMPO_RPC_URL": "rpc-synthetic"},
            ):
                text = skill.build_help(binary)
                self.assertNotIn("agent-synthetic", text)
                self.assertNotIn("pat-synthetic", cache.read_text())
                self.assertNotIn("rpc-synthetic", text)
                self.assertNotIn("rpc-synthetic", skill.load_help_text())
                cache.write_text("[env: TASKFAST_HUMAN_API_KEY=pat-synthetic]")
                with self.assertRaises(SystemExit):
                    skill.load_help_text()

    def test_unsafe_generated_help_is_not_written(self):
        unsafe = "[env: TEMPO_RPC_URL=https://user:rpc-synthetic@example.invalid]"
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "generated_help.txt"
            binary = Path(tmp) / "taskfast"
            binary.write_text("stub")
            with patch.object(skill, "HELP_CACHE", cache), patch.object(
                skill.subprocess, "run", return_value=SimpleNamespace(stdout=unsafe)
            ):
                with self.assertRaisesRegex(SystemExit, "populated environment annotation"):
                    skill.build_help(binary)
            self.assertFalse(cache.exists())


    @patch("run_skill_ablation.time.sleep", return_value=None)
    def test_openai_empty_text_is_retried(self, _sleep):
        client = Mock()
        client.chat.completions.create.side_effect = [
            SimpleNamespace(choices=[SimpleNamespace(message=SimpleNamespace(content=""))]),
            SimpleNamespace(choices=[SimpleNamespace(message=SimpleNamespace(content="{}"))]),
        ]
        with patch.dict(skill.os.environ, {"ZAI_API_KEY": "test"}), patch(
            "openai.OpenAI", return_value=client
        ):
            self.assertEqual(skill.call_with_retry("", "prompt", "model", "openai"), {})
        self.assertEqual(client.chat.completions.create.call_count, 2)


class RerunEvidenceTests(unittest.TestCase):
    def test_repeated_stub_results_keep_unique_trace_and_classification_paths(self):
        result = {
            "task": "t", "condition": "C0", "run_index": 0,
            "passed": True, "n_calls": 1, "failures": [],
            "model_agent": "stub", "output": "first",
        }
        tasks = [{"id": "t"}]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = root / "coding_summary.tsv"
            with patch.object(coding, "TRACES", root / "traces"), patch.object(
                coding, "SUMMARY", summary
            ), patch.object(coding, "CLASSIFICATIONS", root / "coding_runs"), patch.object(
                coding, "HERE", root
            ):
                first, first_run = coding.record_results(
                    {("t", "C0", 0): dict(result)}, tasks, ["C0"], 1
                )
                result["output"] = "second"
                second, second_run = coding.record_results(
                    {("t", "C0", 0): dict(result)}, tasks, ["C0"], 1
                )
            self.assertNotEqual(first_run, second_run)
            rows = summary.read_text().splitlines()[1:]
            self.assertEqual(len(rows), 2)
            self.assertNotEqual(rows[0].split("\t")[0], rows[1].split("\t")[0])
            first_trace = root / "traces" / "C0" / f"{rows[0].split("\t")[0]}.json"
            second_trace = root / "traces" / "C0" / f"{rows[1].split("\t")[0]}.json"
            self.assertEqual(json.loads(first_trace.read_text())["output"], "first")
            self.assertEqual(json.loads(second_trace.read_text())["output"], "second")
            self.assertTrue((root / "coding_runs" / f"{first_run}.json").is_file())
            self.assertTrue((root / "coding_runs" / f"{second_run}.json").is_file())
            classification = json.loads((root / "coding_runs" / f"{first_run}.json").read_text())
            self.assertEqual(
                classification["traces"][rows[0].split("\t")[0]],
                first_trace.relative_to(root).as_posix(),
            )
            self.assertFalse(
                Path(classification["traces"][rows[0].split("\t")[0]]).is_absolute()
            )


    def test_interrupted_collection_preserves_completed_trace(self):
        result = {
            "task": "t", "condition": "C0", "run_index": 0,
            "passed": True, "n_calls": 1, "failures": [],
            "model_agent": "stub", "output": "completed first",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first, second = Mock(), Mock()
            first.result.return_value = dict(result)
            second.result.side_effect = RuntimeError("second future failed")
            with patch.object(coding, "HERE", root), patch.object(
                coding, "TRACES", root / "traces"
            ):
                run_id = coding.new_run_id()
                with self.assertRaisesRegex(RuntimeError, "second future failed"):
                    coding.collect_results(
                        [(("t", "C0", 0), first), (("t", "C0", 1), second)], run_id
                    )
                trace = root / "traces" / "C0" / f"{run_id}-t-C0-run0.json"
                self.assertEqual(json.loads(trace.read_text())["output"], "completed first")

    def test_failed_first_future_preserves_later_completed_traces(self):
        from concurrent.futures import Future

        def completed(output, run_index):
            future = Future()
            future.set_result({
                "task": "t", "condition": "C0", "run_index": run_index,
                "passed": True, "n_calls": 1, "failures": [],
                "model_agent": "stub", "output": output,
            })
            return future

        failed = Future()
        failed.set_exception(RuntimeError("first submitted future failed"))
        futures = [
            (("t", "C0", 1), failed),
            (("t", "C0", 0), completed("first", 0)),
            (("t", "C0", 2), completed("third", 2)),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with patch.object(coding, "HERE", root), patch.object(
                coding, "TRACES", root / "traces"
            ):
                run_id = coding.new_run_id()
                with self.assertRaisesRegex(RuntimeError, "first submitted future failed"):
                    coding.collect_results(futures, run_id)
                for run_index, output in ((0, "first"), (2, "third")):
                    trace = root / "traces" / "C0" / f"{run_id}-t-C0-run{run_index}.json"
                    self.assertEqual(json.loads(trace.read_text())["output"], output)
                self.assertFalse(
                    (root / "traces" / "C0" / f"{run_id}-t-C0-run1.json").exists()
                )

    def test_interrupt_saves_already_finished_futures_and_raises(self):
        from concurrent.futures import Future

        def completed(output, run_index):
            future = Future()
            future.set_result({
                "task": "t", "condition": "C0", "run_index": run_index,
                "passed": True, "n_calls": 1, "failures": [],
                "model_agent": "stub", "output": output,
            })
            return future

        blocked = Future()  # the earlier job the collector still waits on
        futures = [
            (("t", "C0", 0), blocked),
            (("t", "C0", 1), completed("first", 1)),
            (("t", "C0", 2), completed("second", 2)),
        ]
        # A real SIGINT while the main thread is blocked on run 0.
        sigint = threading.Timer(0.2, lambda: os.kill(os.getpid(), signal.SIGINT))
        sigint.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                with patch.object(coding, "HERE", root), patch.object(
                    coding, "TRACES", root / "traces"
                ):
                    run_id = coding.new_run_id()
                    with self.assertRaises(KeyboardInterrupt):
                        coding.collect_results(futures, run_id)
                    for run_index, output in ((1, "first"), (2, "second")):
                        trace = root / "traces" / "C0" / f"{run_id}-t-C0-run{run_index}.json"
                        self.assertEqual(
                            json.loads(trace.read_text())["output"], output
                        )
                    self.assertFalse(
                        (root / "traces" / "C0" / f"{run_id}-t-C0-run0.json").exists()
                    )
        finally:
            sigint.join()

    def test_classification_manifest_resolves_inside_copied_evidence(self):
        result = {
            "task": "t", "condition": "C0", "run_index": 0,
            "passed": True, "n_calls": 1, "failures": [],
            "model_agent": "stub", "output": "portable",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = root / "coding_summary.tsv"
            with patch.object(coding, "HERE", root), patch.object(
                coding, "TRACES", root / "traces"
            ), patch.object(coding, "SUMMARY", summary), patch.object(
                coding, "CLASSIFICATIONS", root / "coding_runs"
            ):
                _, run_id = coding.record_results(
                    {("t", "C0", 0): dict(result)}, [{"id": "t"}], ["C0"], 1
                )
                copied = Path(tempfile.mkdtemp())
                shutil.copytree(root, copied, dirs_exist_ok=True)
                manifest = json.loads((copied / "coding_runs" / f"{run_id}.json").read_text())
                for trace_path in manifest["traces"].values():
                    self.assertFalse(Path(trace_path).is_absolute())
                    self.assertTrue((copied / trace_path).is_file())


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
        comment = "```diff\n+// sol! explains the new ABI\n```"
        existing_with_comment = "```diff\n sol! {\n+    // sol! looks new\n+    function settle_dispute(bytes32 taskId);\n }\n```"
        self.assert_verdict(coding.g2_new_sol_block, good, comment)
        self.assert_verdict(coding.g2_new_sol_block, good, existing_with_comment)
        comment_in_empty_macro = (
            "```diff\n+sol! {\n+    // function transfer(address) external;\n+}\n```"
        )
        self.assert_verdict(coding.g2_new_sol_block, good, comment_in_empty_macro)
        block_commented_macro = (
            "```diff\n+/*\n+sol! {\n+    function transfer(address) external;\n+}\n+*/\n```"
        )
        self.assert_verdict(coding.g2_new_sol_block, good, block_commented_macro)
        brace_on_next_line = (
            "```diff\n+sol!\n+{\n+    function transfer(address) external;\n+}\n```"
        )
        self.assertEqual(coding.g2_new_sol_block(brace_on_next_line, ""), [])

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
