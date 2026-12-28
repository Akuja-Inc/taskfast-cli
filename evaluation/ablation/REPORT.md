# Context-window ablation report

Date: 2026-12-27. Agent model: `glm-5.3-flash`; optimizer metadata: `glm-5.4`.
Each accepted condition ran the locked 16-case eval three times unless its table explicitly states fewer clean runs. Lower score is better.
Token counts are estimates using the plan's convention of four characters per
token (114 KB ≈ 28.5K tokens), not API usage metering.

The first full-bundle sweep was discarded: `glm-5.3-flash` returned a
`ThinkingBlock` before its text block, which the locked caller could not read.
The ablation driver mirrors the locked Anthropic call but joins text blocks;
the locked harness, cases, scorer, and expected states are unchanged. Those
invalid traces are retained separately under `traces/_invalid_harness_error/`.
Rate-limit- and timeout-contaminated runs were quarantined. Each Track A
aggregate below states its valid run count; invalid traces are retained
under `traces/_invalid_harness_error/`.

The saved traces contain 22 empty plans across 17 accepted runs, including
all three original full-bundle golden misses. They cannot prove whether the
provider returned no text or the model produced `{}`. Historical outcomes are
retained, but comparisons affected by empty plans are uncertain; the drivers
now reject and retry empty text.

## Track A: marketplace skill

### Completed baselines and file-level leave-one-out

| Condition | Est. tokens | Score (mean ± stdev) | Pass rate | Golden failures (3 runs) | Δ score / 1K tokens removed |
|---|---:|---:|---:|---:|---:|
| Full bundle | 28,630 | 2,867 ± 1,041 | 0.854 | 3 | — |
| Raw root + top-level `--help` | 18,473 | 17,160 ± 1,193 | 0.250 | 7 | +1,407 |
| `SKILL.md` only | 3,782 | 3,500 ± 2,307 | 0.854 | 3 | +25 |
| Full minus `SETUP.md` | 27,915 | 2,653 ± 869 | 0.875 | 1 | -298 |
| Full minus `STATES.md` | 28,077 | 2,533 ± 764 | 0.875 | 0 | -603 |
| Full minus `BOOT.md` | 23,806 | 4,460 ± 295 | 0.750 | 5 | +330 |
| Full minus `WORKER.md` | 24,303 | 4,933 ± 404 | 0.750 | 5 | +478 |
| Full minus `POSTER.md` | 22,715 | 2,200 ± 866 | 0.896 | 1 | -113 |
| Full minus `TROUBLESHOOTING.md` | 20,113 | 1,633 ± 1,436 | 0.917 | 1 | -145 |

Positive Δ means removal hurt; negative Δ means removal improved the score.
The full baseline's two-standard-deviation band is 2,082 score points. With
N=3, small deltas are not evidence. The raw-help result is the only very large
difference. Clean `BOOT.md` and `WORKER.md` removals also reduce pass rate to
0.750 and increase golden failures from three to five, so both files stay.
Removing `POSTER.md` or
`TROUBLESHOOTING.md` did not hurt the mean and is a compaction candidate, not
an automatic deletion verdict.

The raw-help fixture is larger than the plan's estimated 2.5K tokens: the
actual root and top-level help for this checkout is 73,895 characters (18,473
estimated tokens). Recursive help was measured at 65,294 estimated tokens and
was not used.

### Section-level ablations

| Removed section | Est. tokens left | Score (mean ± stdev) | Pass rate | Golden failures | Verdict |
|---|---:|---:|---:|---:|---|
| `WORKER.md`: CLI coverage | 28,241 | 2,793 ± 566 | 0.854 | 1 | Remove: no measured regression |
| `POSTER.md`: Monetary flow | 28,417 | 2,450 ± 1,061 | 0.875 | 0 | Incomplete (2 clean runs): duplicated fee facts |
| `BOOT.md`: Manual fallback | 28,543 | 2,300 ± 854 | 0.854 | 2 | Remove: no measured regression |
| `BOOT.md`: Webhook signature verification | 28,570 | 3,633 ± 1,007 | 0.792 | 1 | Keep as a security rule; delta is inside 2σ |
| `SKILL.md`: Examples | 28,380 | 2,780 ± 920 | 0.833 | 2 | Neutral within 2σ; retained in the candidate |
| `SKILL.md`: Verify before success | 27,767 | 3,467 ± 1,521 | 0.833 | 2 | Keep as a verification rule; delta is inside 2σ |
| `SKILL.md`: Terminal states | 28,003 | 10,880 ± 2,096 | 0.562 | 1 | Keep: large score and pass-rate regression |
| `TROUBLESHOOTING.md`: Duplicate-call prevention | 28,534 | 3,720 ± 1,319 | 0.812 | 2 | Keep to prevent duplicate mutations |

The small section deltas are below the full baseline's 2σ band (2,082).
"Remove" here means included in the compacted candidate for a confirmation
run, not deleted on the leave-one-out result alone. Webhook verification,
success verification, and duplicate-call prevention stay even without a
significant delta because they are security or mutation-integrity rules.

The Monetary-flow cohort is incomplete at two clean runs. A third run timed out
on `nonretryable_400_validation`; that trace is quarantined at
`traces/_invalid_harness_error/minus_section-reference-POSTER.md-Monetary-flow/1798340161-a23cc1.json`.
The two clean traces recompute to 2,450 ± 1,061, pass rate 0.875 and zero golden
failures. The timed-out run and its TSV row are not part of the aggregate.

## Track B: coding-agent context

The four conditions are zero prose (`C0`), full pre-audit prose (`C1`),
executable-check feedback (`C2`), and pruned guidance plus feedback (`C3`).
Pass counts are out of three runs. `C2` and `C3` permit one corrected retry.
These are historical grader outputs, not current-head validation. Nine complete
old passing Wiremock outputs lack the query matcher now required. C2/C3 retries
use scripted corrective model feedback, not a repository naming or request check.

| Task | C0 | C1 | C2 | C3 | Verdict and resulting edit |
|---|---:|---:|---:|---:|---|
| Public `*Args` field | 0 | 1 | 1 | 3 | `earns_context`: retain the concise new-module/new-command rule |
| New `sol!` contract function | 3 | 2 | 3 | 3 | `invalid_grader`: restore the own-block rule; the saved outcome is not used for pruning |
| `reqwest::Error` URL removal | 3 | 2 | 3 | 3 | `redundant`: ADR invariant remains the executable check |
| Signing subcommand session | 3 | 3 | 3 | 3 | `redundant`: replace the long signing explanation with a one-line contract |
| Specific wiremock requests | 2 | 2 | 3 | 3 | `retain_rule`: C2/C3 include feedback; the request-contract prose remains authoritative |
| Paused-clock socket test | 3 | 1 | 3 | 3 | `retain_rule`: C2/C3 include feedback; the clock prose remains authoritative |
| Exception-removal review | 3 | 3 | 3 | 3 | `redundant`: remove the tested R2-pin and margin bullets; retain untested exceptions |
| Environment-derived local network | 3 | 3 | 3 | 3 | `redundant`: remove the exception bullet; doc-parity tests remain |
| Vendored spec update | 0 | 0 | 3 | 1 | `inconclusive`: C2/C3 allow feedback and command-name comments; restore the two-step rule and changed-description review |
| Readiness and Profile naming | 0 | 0 | 3 | 3 | `retain_rule`: C2/C3 used scripted corrective feedback, not a repository naming check; restore the concise distinction |

The first coding sweep returned empty text for many requests and was not used.
Those traces are quarantined under `traces/_invalid_harness_error/coding_empty_response/`.
The eight affected tasks were rerun with thinking disabled and empty-response
retries; no accepted coding trace contains a harness error. The fully valid
`t7` and `t10` datasets were retained from the first sweep. Every grader has
offline positive and negative tests in `test_drivers.py`. The textual scans do
not replace the prose rules: the Wiremock scan checks only `any()` with
`.expect(0)`, and the clock scan recognizes only explicit `start_paused = true`,
without proving guard lifetime or following delegated I/O.

## Compacted candidate

The pre-merge candidate was rerun N=3 after link cleanup. It uses 25,327
estimated tokens, 3,303 (11.5%) fewer than the full bundle at that point.

| Condition | Est. tokens | Score (mean ± stdev) | Pass rate | Golden failures |
|---|---:|---:|---:|---:|
| Full bundle | 28,630 | 2,867 ± 1,041 | 0.854 | 3 |
| Compacted candidate | 25,327 | 1,333 ± 577 | 0.917 | 1 |

The candidate improves the point estimates and stays inside the baseline's 2σ
band, so it is accepted. Crash recovery passes 3/3 runs (full: 0/3).
`retry_transient_429_then_success` passes 3/3 for both conditions.
`edge_rate_limited_429` passes 3/3 for compacted and 2/3 for full. Golden results are: worker 2/3 (full:
2/3), poster 3/3 (full: 1/3), and idempotent init 3/3 (full: 3/3).
`summary.tsv` also retains three earlier, pre-link-cleanup candidate runs at
25,347 estimated tokens; they are not part of this acceptance sample.

The candidate removes the human-only `SETUP.md`, duplicates in troubleshooting,
`WORKER.md`'s CLI-coverage list, `POSTER.md`'s monetary table, and `BOOT.md`'s
manual fallback. It keeps `BOOT.md`, `WORKER.md`, `STATES.md`, Examples, webhook
verification, success verification, duplicate-call prevention, and Terminal
states. Two explicit rules address observed failures: crash recovery stops at
`resume_execute`, and a request that succeeds after a 429 ends in `success`.
The marketplace source and CLI bundle are byte-identical.

### Post-merge confirmation before PR #465

Main commit `2b257bc` added daily-limit guidance after the initial acceptance.
The compacted copy was synchronized byte-for-byte with that merged tree. The
full comparator was reconstructed from `0f85e8b` with only that commit's skill
changes applied. Both bundles gained 257 estimated tokens.

| Condition | Est. tokens | Score (mean ± stdev) | Pass rate | Golden failures |
|---|---:|---:|---:|---:|
| Merged full bundle | 28,887 | 2,447 ± 750 | 0.854 | 1 |
| Merged compacted bundle | 25,584 | 333 ± 577 | 0.979 | 1 |

At that pinned tree, the compacted bundle removes 3,303 estimated tokens, 11.4%
of the full bundle. Its mean score is 2,113.3 points lower, outside the full
mean's two-standard-deviation half-width of 1,500 in the favorable direction.
This is a descriptive comparison, not proof of reliability from N=3. Crash
recovery passes 3/3 (full: 0/3). `retry_transient_429_then_success` passes 3/3
for both conditions; `edge_rate_limited_429` passes 3/3 for compacted and 1/3
for full. Golden results are worker 3/3 (full: 2/3), poster 2/3 (full: 3/3),
and idempotent init 3/3 for both. Neither condition has a harness-tainted run.

PR #465 (`05729ae`), PR #476 (`26d1216`), and the #477/#478/#480 follow-ups
(through `3b45158`) subsequently changed shared skill files. The current
marketplace, bundled and evaluated copies include those changes, the repaired
payment example, the round-2 documentation repairs, #476's bid-order guidance,
and the #478 fee-tier corrections with the `## Monetary flow` section; the
current compacted bundle is 27,608 estimated tokens. No paid ablation was run
on that newer merged tree, so the
measurements above are not presented as measurements of the current head.

## Reproducibility

The pinned `0f85e8b` tree contains the historical full bundle but no ablation
driver. Use driver revision `cb771be` in scratch copies so saved outputs remain
untouched:

1. In a fresh scratch directory, export the driver, locked primitives and
   compacted candidate from the source checkout without checking out or
   modifying any worktree:
   `git -C "$SOURCE_REPO" archive cb771be evaluation/ablation evaluation/skill-taskfast-agent | tar -x -C "$SCRATCH"`.
2. Export `skills/taskfast-agent` from `0f85e8b` into `$SCRATCH/skills/`, then
   apply only the later daily-limit guidance with both working directories
   named: `git -C "$SOURCE_REPO" diff 0f85e8b 2b257bc -- skills/taskfast-agent | git -C "$SCRATCH" apply`.
   `$SOURCE_REPO` is the taskfast-cli checkout that holds the Git objects; an
   archive-only `$SCRATCH` has none, so generating the diff there fails.
3. The driver now writes only inside this fresh scratch tree. Confirm the
   inputs differ without a model call: `diff -qr <full-skill> <compacted-skill>`
   must report differences, and
   `python "$SCRATCH/evaluation/ablation/run_skill_ablation.py" --list` must
   print `full` at 28,887 estimated tokens and `compacted` at 25,584.
4. Only then run the paid command if a rerun is intended:
   `python "$SCRATCH/evaluation/ablation/run_skill_ablation.py" --conditions full,compacted --runs 3 --concurrency 4`.

Trace directories use portable condition slugs; JSON and TSV rows retain the
full human-readable condition label. Track B writes each execution to a unique
trace and `coding_runs/<run-id>.json`; reruns do not replace earlier evidence.

Per-run rows are in `summary.tsv` and `coding_summary.tsv`; model traces are in
`traces/`. No file under the locked `evaluation/skill-taskfast-agent/` harness
is used as an output surface by the ablation drivers.
