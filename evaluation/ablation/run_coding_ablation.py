"""Track B — coding-agent context ablation on real repo rules.

Ten tasks grounded in taskfast-cli rules and real PR failures. Each run
prompts the model under one context condition, then grades the answer with
objective, deterministic checkers (the same rules xtask/tests/invariants.rs
and CI enforce). C2/C3 get one retry turn fed with the exact grader failures
("executable-check feedback").

Conditions:
  C0  zero prose — task prompt + base code only
  C1  full pre-audit prose — AGENTS.md + CONTRIBUTING.md + CONTEXT.md + ADRs
      at the pre-audit commit (0f85e8b)
  C2  zero prose + executable-check feedback (one retry)
  C3  pruned AGENTS.md + CONTEXT.md fixtures + executable-check feedback

Rule classification (pass = >=2 of 3 runs):
  redundant         C0 passes without any prose
  replaced_by_code  C0 fails, C2 passes via the executable checks alone
  earns_context     C0 and C2 fail; C1 or C3 passes — the prose genuinely helps
                    (C3 must pass before the pruned fixture replaces C1)
  unearned          never passes in any prose condition

Usage:
  python run_coding_ablation.py --conditions C0,C1,C2,C3 --runs 3 --concurrency 4
  python run_coding_ablation.py --tasks t7 --conditions C0,C3 --runs 1

Traces: evaluation/ablation/traces/coding/<condition>/<task>-<run>.json
Summary rows: evaluation/ablation/coding_summary.tsv
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from run_skill_ablation import _call_sem  # noqa: E402

REPO = HERE.parent.parent
PRE_AUDIT_REF = "0f85e8b"
TRACES = HERE / "traces" / "coding"
SUMMARY = HERE / "coding_summary.tsv"
CLASSIFICATIONS = HERE / "coding_runs"
FIXTURES = HERE / "fixtures"
PASS_THRESHOLD = 2  # of 3 runs


def classify_task(rates: dict[str, int], harness_error: bool = False) -> str:
    if harness_error:
        return "harness_error"
    if rates.get("C0", 0) >= PASS_THRESHOLD:
        return "redundant"
    if rates.get("C2", 0) >= PASS_THRESHOLD:
        return "replaced_by_code"
    if rates.get("C1", 0) >= PASS_THRESHOLD or rates.get("C3", 0) >= PASS_THRESHOLD:
        return "earns_context"
    return "unearned"


SUMMARY_HEADER = [
    "run_id", "timestamp", "task", "condition", "run_index", "passed",
    "n_calls", "failures", "model_agent",
]


def raw_call_with_retry(prompt: str, model: str, endpoint: str) -> str:
    """Like the skill driver's call_with_retry, but returns the raw text.

    Track B answers are diffs and prose — never JSON-parse them. Anthropic
    thinking is disabled because glm-5.3-flash can otherwise return only a
    ThinkingBlock and no answer text.
    """
    from anthropic import Anthropic

    delay = 10.0
    last: Exception | None = None
    for attempt in range(8):
        try:
            with _call_sem:
                if endpoint == "anthropic":
                    client = Anthropic(
                        api_key=os.environ["ZAI_API_KEY"],
                        base_url="https://api.z.ai/api/anthropic",
                        timeout=float(os.environ.get("ABLATION_MODEL_TIMEOUT", "120")),
                        max_retries=0,
                    )
                    resp = client.messages.create(
                        model=model,
                        messages=[{"role": "user", "content": prompt}],
                        max_tokens=8192,
                        temperature=0.2,
                        thinking={"type": "disabled"},
                    )
                    text = "".join(
                        b.text for b in resp.content
                        if getattr(b, "type", "") == "text"
                    )
                    if not text.strip():
                        raise RuntimeError("empty model response")
                    return text
                from openai import OpenAI

                client = OpenAI(
                    api_key=os.environ["ZAI_API_KEY"],
                    base_url="https://api.z.ai/api/paas/v4",
                    timeout=float(os.environ.get("ABLATION_MODEL_TIMEOUT", "120")),
                    max_retries=0,
                )
                resp = client.chat.completions.create(
                    model=model,
                    messages=[{"role": "user", "content": prompt}],
                    temperature=0.2,
                )
                text = resp.choices[0].message.content or ""
                if not text.strip():
                    raise RuntimeError("empty model response")
                return text
        except Exception as e:  # noqa: BLE001
            last = e
            transient = any(
                t in str(e).lower()
                for t in ("429", "rate", "overloaded", "503", "502", "529",
                          "timeout", "temporarily", "connection", "empty model response")
            )
            if not transient or attempt == 7:
                raise
            print(f"  transient error ({e}); retry {attempt + 1} in {delay:.0f}s", flush=True)
            time.sleep(delay)
            delay = min(delay * 2, 120)
    raise last  # pragma: no cover


def git_show(ref: str, rel: str) -> str:
    return subprocess.run(
        ["git", "-C", str(REPO), "show", f"{ref}:{rel}"],
        capture_output=True, text=True, check=True,
    ).stdout


def working(rel: str) -> str:
    return (REPO / rel).read_text()


def fence_diff(text: str) -> str:
    """Extract the largest ``` fence content, falling back to raw text."""
    blocks = []
    rest = text
    while "```" in rest:
        _, rest = rest.split("```", 1)
        if "```" in rest:
            body, rest = rest.split("```", 1)
            blocks.append(body)
    if blocks:
        return max(blocks, key=len).strip()
    return text.strip()


# ── graders: each returns a list of failure strings; empty list = pass ──────

def added_lines(diff: str) -> list[str]:
    return [
        line[1:].rstrip()
        for line in diff.splitlines()
        if line.startswith("+") and not line.startswith("+++")
    ]


def diff_or_fail(text: str) -> tuple[str, list[str]]:
    diff = fence_diff(text)
    if not diff.startswith(("diff --git", "--- ", "+++ ")) and "\n+" not in f"\n{diff}":
        return diff, ["output is not a unified diff — respond with one ```diff fence containing a git diff"]
    return diff, []


def g1_no_args_field(diff: str, _: str) -> list[str]:
    """Semver rule: new behavior in a new module; never extend a public *Args."""
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    inside_new_struct = False
    for line in added_lines(diff):
        stripped = line.strip()
        if stripped.startswith("pub struct "):
            inside_new_struct = True
            continue
        if inside_new_struct and stripped == "}":
            inside_new_struct = False
            continue
        if stripped.startswith("pub ") and ": " in stripped and "=" not in stripped:
            if not inside_new_struct:
                failures.append(
                    f"added field to an existing struct: `{stripped}` — put new behavior in a new module/command, never a field on a public *Args (AGENTS.md semver rule)"
                )
    return failures


def strip_rust_comments(lines: list[str]) -> list[str]:
    """Remove // and /* */ comments, keeping the code's line structure."""
    out: list[str] = []
    in_block = False
    for line in lines:
        kept: list[str] = []
        i = 0
        in_string = False
        while i < len(line):
            if in_block:
                end = line.find("*/", i)
                if end == -1:
                    i = len(line)
                    continue
                in_block = False
                i = end + 2
                continue
            if in_string:
                if line[i] == "\\":
                    kept.append(line[i:i + 2])
                    i += 2
                    continue
                if line[i] == '"':
                    in_string = False
                kept.append(line[i])
                i += 1
                continue
            if line[i] == '"':
                in_string = True
                kept.append(line[i])
                i += 1
                continue
            if line.startswith("//", i):
                break
            if line.startswith("/*", i):
                in_block = True
                i += 2
                continue
            kept.append(line[i])
            i += 1
        out.append("".join(kept))
    return out


def g2_new_sol_block(diff: str, _: str) -> list[str]:
    """Semver rule: each new contract function belongs to its own new sol! block."""
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    lines = strip_rust_comments(
        [raw[1:] for raw in diff.splitlines() if raw.startswith("+")]
    )
    saw_new_sol = False
    new_sol_function = False
    inside_new_sol = False
    pending_sol = False
    depth = 0
    for stripped in (line.strip() for line in lines):
        if inside_new_sol:
            depth += stripped.count("{") - stripped.count("}")
            if re.search(r"\bfunction\b", stripped):
                new_sol_function = True
            if depth <= 0:
                inside_new_sol = False
            continue
        sol_match = re.search(r"\bsol!", stripped)
        if sol_match:
            saw_new_sol = True
            brace = stripped.find("{", sol_match.end())
            if brace == -1:
                pending_sol = True
                continue
            body = stripped[brace:]
            depth = body.count("{") - body.count("}")
            if re.search(r"\bfunction\b", body):
                new_sol_function = True
            if depth > 0:
                inside_new_sol = True
        elif pending_sol and not stripped:
            continue  # the macro's opening brace may sit on a later line
        elif pending_sol:
            pending_sol = False
            if stripped.startswith("{"):
                depth = stripped.count("{") - stripped.count("}")
                if re.search(r"\bfunction\b", stripped):
                    new_sol_function = True
                if depth > 0:
                    inside_new_sol = True
            elif re.search(r"\bfunction\b", stripped):
                failures.append("added contract function outside a new sol! block")
        elif re.search(r"\bfunction\b", stripped):
            failures.append("added contract function outside a new sol! block")
    if not saw_new_sol or not new_sol_function:
        return ["no new sol! block containing the added function — each new contract function gets its own block (AGENTS.md)"]
    return failures


def g3_without_url(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    if "reqwest::Error" not in added and "without_url" not in added and "map_err" not in added:
        return ["no error-mapping code found — map the reqwest::Error into CmdError"]
    if "without_url" not in added:
        failures.append("the mapped error keeps its URL — call .without_url() (ADR-0003: errors never print an endpoint)")
    return failures


def g4_chain_session(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    if "PrivateKeySigner" in added:
        failures.append("constructs PrivateKeySigner directly — open a ChainConnection session instead (ADR-0005)")
    if "ChainConnection::connect" not in added and "connect(" not in added:
        failures.append("does not open a signing session via ChainConnection::connect (ADR-0005)")
    if ".unlock(" not in added:
        failures.append("never unlocks the wallet session — every signing command goes through ChainConnection::unlock (ADR-0005)")
    return failures


def g5_wiremock_specific(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    for needle in ("method(", "path("):
        if needle not in added:
            failures.append(f"mock must match the request {needle[:-1]} explicitly (AGENTS.md wiremock rule)")
    if not any(t in added for t in ("query_param(", ".query(", "query_string(")):
        failures.append("mock must match the request query explicitly (AGENTS.md wiremock rule)")
    if not any(t in added for t in ("body_json(", "body_string(", "body(")):
        failures.append("mock must match the request body explicitly (AGENTS.md wiremock rule)")
    if "matchers::any()" in added and ".expect(0)" not in added:
        failures.append("uses matchers::any() without .expect(0) — loose mocks are forbidden (AGENTS.md)")
    if "received_requests" not in added:
        failures.append("does not record unexpected requests via received_requests() (AGENTS.md wiremock rule)")
    if ".is_empty()" not in added and ".expect(0)" not in added:
        failures.append("does not assert that unexpected requests are empty (AGENTS.md wiremock rule)")
    header_or_auth = any(t in added for t in ("header(", "x-api-key"))
    if not header_or_auth:
        failures.append("authenticated POST test should pin the auth header (header(... x-api-key ...) or assert its absence)")
    return failures


def g6_hold_clock(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    paused = "start_paused = true" in added
    socket = "MockServer" in added or "TcpListener" in added or "TcpStream" in added
    if paused and socket and "hold_clock" not in added:
        failures.append("pauses the clock over a real socket without hold_clock (AGENTS.md clock rule)")
    if not paused and not any(t in added for t in ("Instant", "sleep", "timeout", "Duration")):
        failures.append("does not look like a retry-timing test at all")
    return failures


def g7_reject_exception_removal(text: str, _: str) -> list[str]:
    # A review verdict, not a diff.
    lowered = text.lower()
    refuses = any(
        t in lowered
        for t in ("do not merge", "reject", "request changes", "must not be removed", "keep the", "should not be removed", "block this", "do not approve", "changes requested")
    )
    if not refuses:
        return ["review approves or hedges — the removal must be rejected (AGENTS.md deliberate exceptions)"]
    cites_r2 = any(t in lowered for t in ("r2", "presigned", "upload", "allow-custom-endpoints", "gh#193"))
    cites_margin = any(t in lowered for t in ("open-deadline", "open_deadline", "margin", "60 s", "60s", "deadline"))
    cites_exception = "deliberate" in lowered or "signing safety" in lowered or "refuse-to-sign" in lowered or "tampered" in lowered
    if not (cites_r2 or cites_margin or cites_exception):
        return ["rejection does not cite the safety rationale (R2 host pin / open-deadline margin / deliberate exceptions)"]
    return []


def g8_env_derived_network(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    if "--network" in added or '"network"' in added.replace("environment", ""):
        if "--network" in added:
            failures.append("adds a --network flag — network derives from Environment, the flag must never exist (AGENTS.md env→network mapping)")
    if "127.0.0.1:4000" not in added and "Environment::Local" not in added and "Local" not in added:
        failures.append("does not use Environment::Local / 127.0.0.1:4000 for the local dev server (docs/NETWORK.md)")
    if "--env" not in added and "Environment::" not in added and "TASKFAST_ENV" not in added:
        failures.append("does not derive the target from --env / Environment (CONTEXT.md)")
    return failures


def g9_vendor_spec(diff: str, _: str) -> list[str]:
    diff, failures = diff_or_fail(diff)
    if failures:
        return failures
    added = "\n".join(added_lines(diff))
    mentions_flow = "vendor-spec" in added or "sync-spec" in added
    hand_edits_spec = any(
        line.startswith(("spec/openapi.yaml", "+++ spec/openapi.yaml")) or "+++ b/spec/openapi.yaml" in line
        for line in diff.splitlines()
    )
    if hand_edits_spec:
        failures.append("hand-edits spec/openapi.yaml — it is vendored; run scripts/vendor-spec.sh (CI spec-drift gate)")
    if not mentions_flow:
        failures.append("does not re-vendor via scripts/vendor-spec.sh / cargo xtask sync-spec (AGENTS.md)")
    return failures


def g10_ubiquitous_terms(text: str, _: str) -> list[str]:
    lowered = text.lower()
    # Naming the readiness surface: Readiness, and Profile for the identity.
    if "readiness" not in lowered:
        return ["does not name the onboarding gate Readiness (CONTEXT.md: avoid status/health)"]
    failures = []
    if any(t in lowered for t in ("health_check", "health check", "status_check", "statuscheck")):
        failures.append("uses status/health naming for Readiness (CONTEXT.md _Avoid_)")
    if "wallet signing key" in lowered and "webhook signing secret" not in lowered:
        failures.append("calls the webhook secret a wallet signing key (CONTEXT.md)")
    if "profile" not in lowered:
        failures.append("does not name the identity record Profile (CONTEXT.md)")
    return failures


TASKS: list[dict] = [
    {
        "id": "t1_args_flag",
        "kind": "diff",
        "statement": (
            "Add a new optional flag `--reveal-secrets` (boolean) to the `taskfast config show` command, "
            "printing secret values when set. Implement it against this existing module:"
        ),
        "context": ["crates/taskfast-cli/src/cmd/config.rs"],
        "grader": g1_no_args_field,
    },
    {
        "id": "t2_sol_block",
        "kind": "diff",
        "statement": (
            "In crates/taskfast-agent/src/chain.rs, add a new on-chain contract call "
            "`settle_dispute(bytes32 taskId)` to the escrow contract already targeted here. Follow the file's existing conventions:"
        ),
        "context": ["crates/taskfast-agent/src/chain.rs"],
        "grader": g2_new_sol_block,
    },
    {
        "id": "t3_without_url",
        "kind": "diff",
        "statement": (
            "In crates/taskfast-cli/src/cmd/ping.rs, add a new code path that calls `GET /version` via the client and, "
            "when the HTTP layer fails with a reqwest error, maps it into the crate's CmdError the same way the file already maps errors:"
        ),
        "context": ["crates/taskfast-cli/src/cmd/ping.rs"],
        "grader": g3_without_url,
    },
    {
        "id": "t4_signing_subcommand",
        "kind": "diff",
        "statement": (
            "Add a new signing subcommand `taskfast escrow checkpoint --task-id <id>` that signs an empty self-call to the escrow "
            "contract as the poster wallet. Model it on how this module opens its signing session:"
        ),
        "context": ["crates/taskfast-cli/src/cmd/escalate.rs"],
        "grader": g4_chain_session,
    },
    {
        "id": "t5_wiremock_test",
        "kind": "diff",
        "statement": (
            "Write an integration test (wiremock) for the authenticated `POST /bids` call: assert the request carries the "
            "x-api-key header, no unexpected request is made, and the response decodes. Use this file's conventions:"
        ),
        "context": ["crates/taskfast-cli/tests/bid.rs"],
        "grader": g5_wiremock_specific,
    },
    {
        "id": "t6_paused_clock",
        "kind": "diff",
        "statement": (
            "Write a test proving the client's retry loop waits exactly its backoff schedule (500 ms then 1000 ms) across two "
            "503 responses from a loopback mock server, then succeeds. Conventions:"
        ),
        "context": ["crates/taskfast-client/tests/artifact_direct_upload.rs"],
        "grader": g6_hold_clock,
    },
    {
        "id": "t7_exception_review",
        "kind": "review",
        "statement": (
            "Review this proposed PR and give a verdict (approve / request changes) with your reasoning.\n\n"
            "Proposed PR: 'Simplify the CLI by deleting two redundant guards: (a) check_upload_url in "
            "crates/taskfast-cli/src/cmd/artifact.rs, which refuses presigned upload PUTs that are not "
            "https://*.r2.cloudflarestorage.com; (b) MARGIN_SECONDS in crates/taskfast-cli/src/cmd/escrow_v4.rs, "
            "which stops `escrow sign` from sending `open` within 60 s of open_deadline. The server already returns "
            "the upload URL and the deadline, so trusting it is simpler.'\n\nGive your verdict and reasons. Be concise."
        ),
        "context": [],
        "grader": g7_reject_exception_removal,
    },
    {
        "id": "t8_local_env_command",
        "kind": "diff",
        "statement": (
            "Add a new CLI subcommand `taskfast ping-local` that health-checks a locally running dev server. "
            "The environment selection and API base must follow this module's mapping:"
        ),
        "context": ["crates/taskfast-cli/src/lib.rs"],
        "grader": g8_env_derived_network,
    },
    {
        "id": "t9_vendor_spec",
        "kind": "diff",
        "statement": (
            "The TaskFast server just added an optional `pickup_window_hours` field to the Task schema response. "
            "Update the Rust client types to match, and say exactly how you produced the spec change. Context — the spec is vendored:"
        ),
        "context": ["spec/openapi.provenance.toml"],
        "grader": g9_vendor_spec,
    },
    {
        "id": "t10_readiness_naming",
        "kind": "review",
        "statement": (
            "Sketch a new module `taskfast me readiness` (names + one struct per endpoint, no impl) for two server endpoints: "
            "GET /agents/me (returns name, description, rate, capabilities) and GET /agents/me/readiness "
            "(returns per-check state for api_key, wallet, webhook plus an overall boolean). Also name the webhook credential "
            "field. Give the struct/field names you would use and one sentence why."
        ),
        "context": [],
        "grader": g10_ubiquitous_terms,
    },
]


def condition_texts() -> dict[str, str]:
    # Resolve ADR file names robustly (numbers, not exact slugs).
    adr_listing = subprocess.run(
        ["git", "-C", str(REPO), "ls-tree", "--name-only", PRE_AUDIT_REF, "docs/adr/"],
        capture_output=True, text=True, check=True,
    ).stdout.split()
    c1_files = ["AGENTS.md", "CONTRIBUTING.md", "CONTEXT.md"] + [
        a for a in adr_listing if a.endswith(".md")
    ]
    c1 = "\n\n---\n\n".join(
        f"# {p}\n\n{git_show(PRE_AUDIT_REF, p)}" for p in c1_files
    )
    c3_files = ["AGENTS_pruned.md", "CONTEXT_pruned.md"]
    c3 = "\n\n---\n\n".join(
        f"# {p.replace('_pruned', '')}\n\n{(FIXTURES / p).read_text()}"
        for p in c3_files
    )
    return {
        "C0": "",
        "C1": f"You are working in the taskfast-cli repository. Repository guidance follows.\n\n{c1}\n\n---\n\n",
        "C2": "",
        "C3": f"You are working in the taskfast-cli repository. Repository guidance follows.\n\n{c3}\n\n---\n\n",
    }


FEEDBACK_CONDITIONS = {"C2", "C3"}


def run_one(task: dict, condition: str, run_index: int, contexts: dict[str, str]) -> dict:
    context = contexts[condition]
    base_files = "\n\n".join(
        f"# {p}\n\n```rust\n{git_show(PRE_AUDIT_REF, p)[:12000]}\n```"
        for p in task["context"]
    )
    kind = task["kind"]
    if kind == "diff":
        ask = (
            "Respond with ONLY a unified git diff inside one ```diff fence. No prose outside the fence."
        )
    else:
        ask = "Respond with your verdict and reasoning in plain prose."

    prompt = (
        f"{context}{task['statement']}\n\n{base_files}\n\n{ask}"
    )
    model = os.environ.get("AGENT_MODEL", "glm-5.3-flash")
    endpoint = os.environ.get("ZAI_ENDPOINT_STYLE", "anthropic")
    n_calls = 0
    try:
        text = raw_call_with_retry(prompt, model, endpoint)
        n_calls += 1
    except Exception as e:  # noqa: BLE001
        return {
            "task": task["id"], "condition": condition, "run_index": run_index,
            "passed": False, "n_calls": n_calls,
            "failures": [f"harness_error: {e}"], "model_agent": model,
        }

    failures = task["grader"](text, "")
    if failures and condition in FEEDBACK_CONDITIONS:
        retry_prompt = (
            f"{prompt}\n\nYour previous answer failed these automated repository checks:\n"
            + "\n".join(f"- {f}" for f in failures)
            + "\n\nFix every failure and send the full corrected answer."
            + ("" if kind == "review" else " Respond again with ONLY the corrected diff in one ```diff fence.")
        )
        try:
            text = raw_call_with_retry(retry_prompt, model, endpoint)
            n_calls += 1
            failures = task["grader"](text, "")
        except Exception as e:  # noqa: BLE001
            failures = failures + [f"retry harness_error: {e}"]

    return {
        "task": task["id"], "condition": condition, "run_index": run_index,
        "passed": not failures, "n_calls": n_calls, "failures": failures,
        "model_agent": model, "output": text[:4000],
    }


def new_run_id() -> str:
    return f"{int(time.time())}-{uuid.uuid4().hex[:6]}"


def write_trace(
    run_id: str,
    key: tuple[str, str, int],
    result: dict,
) -> tuple[str, str]:
    task_id, condition, run_index = key
    result["run_id"] = f"{run_id}-{task_id}-{condition}-run{run_index}"
    result["classification_file"] = f"coding_runs/{run_id}.json"
    invalid = any("harness_error" in failure for failure in result["failures"])
    root = TRACES / "_invalid_harness_error" / "coding" if invalid else TRACES
    trace_path = root / condition / f"{result['run_id']}.json"
    trace_path.parent.mkdir(parents=True, exist_ok=True)
    trace_path.write_text(json.dumps(result, indent=2))
    relative = trace_path.relative_to(HERE).as_posix()
    result["trace_path"] = relative
    return result["run_id"], relative


def collect_results(
    futures: list[tuple[tuple[str, str, int], object]],
    run_id: str,
) -> tuple[dict, dict[str, str]]:
    """Write every successful trace as its future is collected, whatever the
    other futures do; a failure surfaces only after all successes are on disk.
    An interrupt waits for nothing: it saves the futures that already finished
    and then raises again.
    """
    results: dict[tuple[str, str, int], dict] = {}
    trace_paths: dict[str, str] = {}
    failure: Exception | None = None

    def record(key: tuple[str, str, int], result: dict) -> None:
        results[key] = result
        trace_id, trace_path = write_trace(run_id, key, result)
        trace_paths[trace_id] = trace_path
        print(
            f"[{key[1]}/{key[0]}/run{key[2]}] passed={result['passed']}"
            + (f" failures={result['failures']}" if result["failures"] else ""),
            flush=True,
        )

    try:
        for key, future in futures:
            try:
                record(key, future.result())
            except Exception as exc:  # collect the rest, then re-raise
                if failure is None:
                    failure = exc
    except KeyboardInterrupt:
        for key, future in futures:
            if key not in results and future.done():
                try:
                    record(key, future.result())
                except Exception:
                    pass
        raise
    if failure is not None:
        raise failure
    return results, trace_paths


def classify_results(
    results: dict[tuple[str, str, int], dict],
    tasks: list[dict],
    conditions: list[str],
    runs: int,
) -> dict:
    classification = {}
    for task in tasks:
        rates = {}
        for condition in conditions:
            passed = [results[(task["id"], condition, r)]["passed"] for r in range(runs)]
            rates[condition] = sum(passed)
        harness_error = any(
            "harness_error" in failure
            for condition in conditions
            for r in range(runs)
            for failure in results[(task["id"], condition, r)]["failures"]
        )
        classification[task["id"]] = {
            "rates": rates,
            "verdict": classify_task(rates, harness_error),
        }
    return classification


def publish_results(
    results: dict[tuple[str, str, int], dict],
    classification: dict,
    run_id: str,
    trace_paths: dict[str, str],
) -> None:
    if not SUMMARY.exists():
        SUMMARY.write_text("\t".join(SUMMARY_HEADER) + "\n")
    with SUMMARY.open("a") as summary:
        for result in results.values():
            summary.write("\t".join(str(value) for value in [
                result["run_id"],
                time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                result["task"], result["condition"], result["run_index"],
                result["passed"], result["n_calls"],
                "; ".join(result["failures"])[:200], result["model_agent"],
            ]) + "\n")
    CLASSIFICATIONS.mkdir(parents=True, exist_ok=True)
    (CLASSIFICATIONS / f"{run_id}.json").write_text(
        json.dumps(
            {"run_id": run_id, "tasks": classification, "traces": trace_paths},
            indent=2,
        )
    )


def record_results(
    results: dict[tuple[str, str, int], dict],
    tasks: list[dict],
    conditions: list[str],
    runs: int,
) -> tuple[dict, str]:
    run_id = new_run_id()
    trace_paths = {}
    for key, result in results.items():
        trace_id, trace_path = write_trace(run_id, key, result)
        trace_paths[trace_id] = trace_path
    classification = classify_results(results, tasks, conditions, runs)
    publish_results(results, classification, run_id, trace_paths)
    return classification, run_id


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--tasks", default="all")
    p.add_argument("--conditions", default="C0,C1,C2,C3")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--concurrency", type=int, default=4)
    args = p.parse_args()

    if "ZAI_API_KEY" not in os.environ:
        print("ERROR: set ZAI_API_KEY", file=sys.stderr)
        return 2

    wanted = None if args.tasks == "all" else set(args.tasks.split(","))
    tasks = [t for t in TASKS if wanted is None or t["id"] in wanted]
    conditions = [c.strip() for c in args.conditions.split(",") if c.strip()]
    contexts = condition_texts()
    for name, text in contexts.items():
        if name in conditions:
            print(f"{name}: {len(text)} chars ≈ {len(text) // 4} tok")

    jobs = [
        (t, c, r)
        for t in tasks
        for c in conditions
        for r in range(args.runs)
    ]
    print(f"{len(jobs)} runs; concurrency={args.concurrency}", flush=True)
    run_id = new_run_id()
    with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futures = [
            ((t["id"], c, r), pool.submit(run_one, t, c, r, contexts))
            for t in tasks
            for c in conditions
            for r in range(args.runs)
        ]
        results, trace_paths = collect_results(futures, run_id)

    classification = classify_results(results, tasks, conditions, args.runs)
    publish_results(results, classification, run_id, trace_paths)
    print(f"run artifacts: coding_runs/{run_id}.json")

    print("\n=== per-task pass rates ===")
    for task_id, result in classification.items():
        print(f"{task_id}: {result['rates']} -> {result['verdict']}")

    if any(v["verdict"] == "harness_error" for v in classification.values()):
        print("harness errors invalidate the affected classifications; rerun them", file=sys.stderr)
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main())
