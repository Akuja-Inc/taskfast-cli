"""Track A — marketplace-skill context-window ablation driver.

Evaluates prompt-bundle variants against the locked harness in
`evaluation/skill-taskfast-agent/` by importing its primitives
(`call_model`, `grade_case`, `load_cases`, `score_case`) without
modifying any locked file. Each variant is assembled in memory from
`skills/taskfast-agent/`; the real bundle is never rewritten by this
driver (compaction lands later, via git, after the data is in).

Token counts use the chars/4 convention (the plan's 114 KB ≈ 28.5 K tok).
Output: per-run traces under `evaluation/ablation/traces/<condition-slug>/`,
per-run rows in `evaluation/ablation/summary.tsv`, and a per-condition
aggregate printed at the end.

Usage:
  python run_skill_ablation.py --list
  python run_skill_ablation.py --build-help --bin ../../target/debug/taskfast
  python run_skill_ablation.py --conditions full --runs 3 --concurrency 4
  python run_skill_ablation.py --conditions full,minus_BOOT --runs 3

Env: ZAI_API_KEY (required), ZAI_ENDPOINT_STYLE (default anthropic),
AGENT_MODEL (default glm-5.3-flash), OPTIMIZER_MODEL (default glm-5.4).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import subprocess
import sys
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
LOCKED = HERE.parent / "skill-taskfast-agent"
sys.path.insert(0, str(LOCKED))

import run_eval  # noqa: E402  (locked primitives)
import score as score_mod  # noqa: E402  (locked weights)

REPO = HERE.parent.parent
SKILL_ROOT = REPO / "skills" / "taskfast-agent"
TRACES = HERE / "traces"
SUMMARY = HERE / "summary.tsv"
HELP_CACHE = HERE / "generated_help.txt"
HELP_ENV = {"PATH": os.environ.get("PATH", "")}


def reject_unsafe_help(text: str) -> None:
    for match in re.finditer(r"\[env: ([A-Z][A-Z0-9_]*)=([^\]]*)\]", text):
        if match.group(2).strip():
            raise SystemExit(
                f"unsafe generated help: populated environment annotation for {match.group(1)}"
            )

REF_STEMS = sorted(p.stem for p in (SKILL_ROOT / "reference").glob("*.md"))

SUMMARY_HEADER = [
    "run_id", "timestamp", "condition", "est_tokens", "score", "success_rate",
    "cases", "golden_failures", "model_agent", "model_optimizer", "endpoint",
]

def trace_dir_name(condition: str) -> str:
    return re.sub(r"[^A-Za-z0-9._-]+", "-", condition).strip("-")


# One process-wide bound on concurrent model calls (rate-limit friendliness).
_call_sem = threading.Semaphore(int(os.environ.get("ABLATION_CONCURRENCY_SEM", "8")))


def bundle_files(root: Path = SKILL_ROOT) -> dict[str, str]:
    files = {"SKILL.md": (root / "SKILL.md").read_text()}
    for p in sorted((root / "reference").glob("*.md")):
        files[f"reference/{p.name}"] = p.read_text()
    return files


def to_prompt(files: dict[str, str]) -> str:
    # Mirrors run_eval.load_skill_bundle's join order and separators.
    parts = [files["SKILL.md"]]
    for rel in sorted(n for n in files if n.startswith("reference/")):
        parts.append(f"\n\n# {rel.split('/', 1)[1]}\n\n{files[rel]}")
    return "\n".join(parts)


def minus_section(files: dict[str, str], rel: str, heading: str) -> dict[str, str]:
    """Drop one markdown section (heading line through before the next
    heading of the same or higher level) from a bundle file."""
    lines = files[rel].splitlines(keepends=True)
    level = len(heading) - len(heading.lstrip("#"))
    target = heading.rstrip()
    out: list[str] = []
    skipping = False
    seen = False
    for line in lines:
        stripped = line.rstrip()
        if not skipping and stripped == target:
            skipping = seen = True
            continue
        if skipping:
            if stripped.startswith("#") and len(stripped) - len(stripped.lstrip("#")) <= level:
                skipping = False  # next sibling-or-higher heading ends the section
            else:
                continue
        out.append(line)
    if not seen:
        raise SystemExit(f"heading not found in {rel}: {heading!r}")
    files = dict(files)
    files[rel] = "".join(out)
    return files


def load_help_text() -> str:
    if not HELP_CACHE.exists():
        raise SystemExit(
            f"{HELP_CACHE} missing — run: python {Path(__file__).name} "
            "--build-help --bin <path-to-taskfast>"
        )
    text = HELP_CACHE.read_text()
    reject_unsafe_help(text)
    return text


def build_help(bin_path: Path) -> str:
    """Render root --help plus every subcommand's --help, recursively."""
    if not bin_path.exists():
        raise SystemExit(f"binary not found: {bin_path}")

    def render(path: list[str], depth: int) -> str:
        out = subprocess.run(
            [str(bin_path), *path, "--help"],
            capture_output=True, text=True, check=True,
            env=HELP_ENV,
        ).stdout
        chunks = [f"$ taskfast {' '.join(path)} --help\n{out}"]
        if depth <= 0:
            return "".join(chunks)
        in_commands = False
        for line in out.splitlines():
            if line.strip() == "Commands:":
                in_commands = True
                continue
            if in_commands and (line.startswith("Options:") or not line.strip()):
                in_commands = False
            if in_commands and line.startswith("  "):
                name = line.strip().split()[0]
                if name not in ("help",):
                    chunks.append(render([*path, name], depth - 1))
        return "".join(chunks)

    text = render([], 1)
    reject_unsafe_help(text)
    HELP_CACHE.write_text(text)
    print(f"wrote {HELP_CACHE} ({len(text)} chars ≈ {len(text) // 4} tok)")
    return text


CONDITIONS: dict[str, object] = {}


def register_conditions() -> None:
    full = bundle_files()

    CONDITIONS["full"] = lambda: to_prompt(full)
    CONDITIONS["skill_only"] = lambda: to_prompt({"SKILL.md": full["SKILL.md"]})
    CONDITIONS["help_only"] = load_help_text
    compact_root = HERE / "compacted_skill"
    if compact_root.exists():
        compact = bundle_files(compact_root)
        CONDITIONS["compacted"] = lambda: to_prompt(compact)
    for stem in REF_STEMS:
        rel = f"reference/{stem}.md"
        CONDITIONS[f"minus_{stem}"] = (
            lambda rel=rel: to_prompt({k: v for k, v in full.items() if k != rel})
        )

    def section(name: str) -> str:
        _, rel, heading = name.split(":", 2)
        return to_prompt(minus_section(full, rel, heading))

    # Named section ablations, populated as the report demands them:
    #   minus_section:reference/TROUBLESHOOTING.md:## Some heading
    CONDITIONS["__section__"] = section


def resolve_conditions(names: list[str]) -> dict[str, str]:
    slugs: dict[str, str] = {}
    for name in names:
        slug = trace_dir_name(name)
        if slug in slugs and slugs[slug] != name:
            raise SystemExit(f"conditions {slugs[slug]!r} and {name!r} collide in trace directory {slug!r}")
        slugs[slug] = name
    texts: dict[str, str] = {}
    section = CONDITIONS.get("__section__")
    for name in names:
        if name == "__section__":
            raise SystemExit("__section__ is internal")
        builder = CONDITIONS.get(name)
        if builder is None and name.startswith("minus_section:"):
            builder = lambda n=name: section(n)  # noqa: E731
        if builder is None:
            known = ", ".join(k for k in CONDITIONS if k != "__section__")
            raise SystemExit(f"unknown condition {name!r}; known: {known}")
        texts[name] = builder()
    return texts


def anthropic_call(system: str, user: str, model: str) -> dict:
    """Locked-harness-compatible anthropic call that tolerates thinking blocks.

    glm-5.3-flash puts a ThinkingBlock first in `resp.content`; the locked
    `run_eval.call_model` reads `content[0].text` and crashes on it. This
    mirrors that path exactly (base URL, max_tokens, temperature) but joins
    the text blocks and parses with the same `_safe_json`.
    """
    from anthropic import Anthropic

    client = Anthropic(
        api_key=os.environ["ZAI_API_KEY"],
        base_url=run_eval.ANTHROPIC_BASE,
        timeout=float(os.environ.get("ABLATION_MODEL_TIMEOUT", "120")),
        max_retries=0,
    )
    kwargs = dict(
        model=model,
        messages=[{"role": "user", "content": user}],
        max_tokens=8192,
        temperature=0.2,
    )
    if system:
        kwargs["system"] = system
    resp = client.messages.create(**kwargs)
    text = "".join(b.text for b in resp.content if getattr(b, "type", "") == "text")
    if not text.strip():
        raise RuntimeError("empty model response")
    return run_eval._safe_json(text)


def openai_call(system: str, user: str, model: str) -> dict:
    """Track A OpenAI path with the same empty-text handling as Anthropic."""
    from openai import OpenAI

    client = OpenAI(
        api_key=os.environ["ZAI_API_KEY"],
        base_url=run_eval.OPENAI_BASE,
        timeout=float(os.environ.get("ABLATION_MODEL_TIMEOUT", "120")),
        max_retries=0,
    )
    resp = client.chat.completions.create(
        model=model,
        messages=[
            *([{"role": "system", "content": system}] if system else []),
            {"role": "user", "content": user},
        ],
        temperature=0.2,
    )
    text = resp.choices[0].message.content or ""
    if not text.strip():
        raise RuntimeError("empty model response")
    return run_eval._safe_json(text)


def call_with_retry(system: str, user: str, model: str, endpoint: str) -> dict:
    delay = 8.0
    last: Exception | None = None
    for attempt in range(8):
        try:
            with _call_sem:
                if endpoint == "anthropic":
                    return anthropic_call(system, user, model)
                return openai_call(system, user, model)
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


def one_case(case: dict, system: str, model: str, endpoint: str) -> dict:
    prompt = run_eval.user_prompt(case)
    try:
        plan = call_with_retry(system, prompt, model, endpoint)
    except Exception as e:  # noqa: BLE001
        plan = {"calls": [], "final_state": "", "reasoning": f"harness_error: {e}"}
    graded = run_eval.grade_case(case, plan)
    print(
        f"  [{case['id']}] passed={graded['passed']} counts={graded['counts']}",
        flush=True,
    )
    return graded


def has_harness_error(graded: list[dict]) -> bool:
    return any(
        "harness_error" in case.get("plan", {}).get("reasoning", "")
        for case in graded
    )


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--conditions", default="full", help="comma-separated condition names")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--concurrency", type=int, default=4,
                   help="concurrent model calls across all runs")
    p.add_argument("--list", action="store_true")
    p.add_argument("--build-help", action="store_true")
    p.add_argument("--bin", default="../../target/debug/taskfast")
    args = p.parse_args()

    if args.build_help:
        build_help(HERE / args.bin)
        return 0

    register_conditions()
    if args.list:
        for name, builder in CONDITIONS.items():
            if name == "__section__":
                print(f"{name}:minus_section:<rel>:<heading>")
            else:
                text = builder()
                print(f"{name}\t{len(text)} chars\t≈{len(text) // 4} tok")
        return 0

    if "ZAI_API_KEY" not in os.environ:
        print("ERROR: set ZAI_API_KEY", file=sys.stderr)
        return 2
    model = os.environ.get("AGENT_MODEL", "glm-5.3-flash")
    optimizer = os.environ.get("OPTIMIZER_MODEL", "glm-5.4")
    endpoint = os.environ.get("ZAI_ENDPOINT_STYLE", "anthropic")

    texts = resolve_conditions([c.strip() for c in args.conditions.split(",") if c.strip()])
    cases = run_eval.load_cases()
    TRACES.mkdir(parents=True, exist_ok=True)

    jobs = []
    for cond, text in texts.items():
        system = run_eval.SYSTEM_WRAPPER.replace("{skill}", text)
        for run_index in range(args.runs):
            jobs.append((cond, run_index, system))
    print(
        f"{len(jobs)} runs × {len(cases)} cases = {len(jobs) * len(cases)} calls; "
        f"concurrency={args.concurrency}", flush=True,
    )

    results: dict[tuple[str, int], list[dict]] = {j[:2]: [] for j in jobs}
    with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futures = []
        for cond, run_index, system in jobs:
            for case in cases:
                futures.append((cond, run_index, pool.submit(one_case, case, system, model, endpoint)))
        for cond, run_index, fut in futures:
            results[(cond, run_index)].append(fut.result())

    new_rows = []
    invalid = False
    for cond, run_index, _ in jobs:
        graded = results[(cond, run_index)]
        run_has_harness_error = has_harness_error(graded)
        est_tokens = len(texts[cond]) // 4
        run_score = sum(score_mod.score_case(c) for c in graded)
        passed = sum(1 for c in graded if c["passed"])
        golden_fail = sum(
            1 for c in graded if c["category"] == "golden" and not c["passed"]
        )
        trace = {
            "run_id": f"{int(time.time())}-{uuid.uuid4().hex[:6]}",
            "condition": cond,
            "run_index": run_index,
            "est_tokens": est_tokens,
            "model_agent": model,
            "model_optimizer": optimizer,
            "endpoint": endpoint,
            "cases": graded,
        }
        out_dir = TRACES / trace_dir_name(cond)
        if run_has_harness_error:
            out_dir = TRACES / "_invalid_harness_error" / trace_dir_name(cond)
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / f"{trace['run_id']}.json").write_text(json.dumps(trace, indent=2))
        if run_has_harness_error:
            invalid = True
            print(f"[{cond} run {run_index}] harness errors; run quarantined", flush=True)
            continue
        row = {
            "run_id": trace["run_id"],
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "condition": cond,
            "est_tokens": est_tokens,
            "score": run_score,
            "success_rate": round(passed / len(graded), 4),
            "cases": len(graded),
            "golden_failures": golden_fail,
            "model_agent": model,
            "model_optimizer": optimizer,
            "endpoint": endpoint,
        }
        new_rows.append(row)
        print(
            f"[{cond} run {run_index}] score={run_score} "
            f"success={row['success_rate']} golden_fail={golden_fail}", flush=True,
        )

    if not SUMMARY.exists():
        SUMMARY.write_text("\t".join(SUMMARY_HEADER) + "\n")
    with SUMMARY.open("a") as f:
        for row in new_rows:
            f.write("\t".join(str(row[k]) for k in SUMMARY_HEADER) + "\n")

    print("\n=== aggregate (mean ± stdev over runs) ===")
    for cond in texts:
        rows = [r for r in new_rows if r["condition"] == cond]
        if len(rows) != args.runs:
            print(f"{cond}: only {len(rows)}/{args.runs} valid runs; aggregate withheld")
            continue
        scores = [r["score"] for r in rows]
        rates = [r["success_rate"] for r in rows]
        stdev = statistics.stdev(scores) if len(scores) > 1 else 0.0
        golden_fail = sum(r["golden_failures"] for r in rows)
        print(
            f"{cond}: tokens≈{rows[0]['est_tokens']} "
            f"score={statistics.mean(scores):.0f}±{stdev:.0f} "
            f"success={statistics.mean(rates):.3f} golden_fail={golden_fail}"
        )
    return 3 if invalid else 0


if __name__ == "__main__":
    sys.exit(main())
