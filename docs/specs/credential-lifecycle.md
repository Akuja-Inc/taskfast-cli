# Spec: credential lifecycle for one-time keys and secrets

Issue: #308. Part of #267. Follows #269 S2b (PR 307).
Status: **implemented (D1 to D4); covered by crates/taskfast-cli/tests/credential_lifecycle.rs and crates/taskfast-cli/tests/key_resume.rs.**

## Why

The server returns two values only once:

- the agent API key from `POST /new` (unclaimed agent) or `POST /agents` (PAT mint), used by `init`;
- the webhook signing secret from `PUT /agents/me/webhooks`, used by `webhook register` and `init --webhook-url`.

PR 307 reserves the config and the secret file before the request. It does not keep a one-time value safe
between the response and the final save. Sol found the gaps in 13 review rounds of PR 307. PR 307 deferred them here.

This spec gives both values one lifecycle. It reuses the idea of the agent starter's action ledger
(`taskfast-agent-starter`, `CONTEXT.md`, "Reservation", "Ledger", "Outcome", commit `8c12068`):
reserve before you act, record the result durably, and never blindly repeat a write that may have
reached the server.

| Starter term | Here |
|---|---|
| `reserved` | R: stage and pending file reserved before the request |
| `done` | C: committed, own pending file removed |
| `failed` (known refusal, retryable) | Refused: nothing was created on the server |
| `uncertain` (may have reached the server) | Kept or Uncertain: the next run resumes or reports it, and does not mint blindly |

## Terms

- **Credential**: the minted key (with its agent id, claim link and expiry) or the webhook secret.
- **Stage**: the private temp file that PR 307 reserves beside the destination (`.tmp.<uuid>`).
- **Pending file**: a new 0600 file that holds the credential durably until activation. It lives in the
  **pending dir** `<state root>/.taskfast-pending/`. The state root is the config's parent
  (`StateStore::from_config_path`). The name and the cleanup are decision D3. A key record stores the exact
  config path it was minted for and its mint endpoint. Several configs can share one pending dir.
- **Directory pins**: two open directory handles taken at R and checked before each use. The **pending pin**
  is on the pending dir. The **destination pin** is on the destination's parent. A webhook secret can live
  outside the config tree, even on another filesystem, so one handle cannot serve both.
- **Endpoint E**: the API base the saved config will send the key to on the next run.
- **Baseline**: the exact bytes of the credential's own destination, or "absent". For a key that is
  `config.json` as read at load. For a webhook secret it is the secret file as read at R. An edit to any
  other file never blocks the publish.
- **Attempt guard**: an exclusive, non-blocking `flock` on `<state root>/.taskfast-pending/attempts/<config file name>`.
  The file system compares the name, so two spellings of one file on a case-insensitive volume share one
  lock. A live `init` holds it from before it loads the config until
  it ends. The kernel releases it if the process dies. A second `init` for the same config and
  `config set api_key --unset` fail at once while it is held. Other config writes do not take it and rely on
  the byte check.
- **Verified path**: a path that, reopened from `/` when it is printed, names the same file
  (device and inode) the CLI wrote.

## 1. States and moves

### States

| State | Meaning | Where the credential is |
|---|---|---|
| I | Idle: nothing reserved | nowhere |
| R | Reserved before the request: the stage (if there is a destination), an empty pending file held with `flock`, the baseline, and both directory pins | nowhere |
| M | Minted: the 2xx response is in memory | memory only |
| P | Pending: written and synced to the pending file | pending file |
| V | Validated: profile is active and the network check passed for E (key only) | pending file |
| A | Activated: published to `config.json` or the secret file | destination and pending file |
| C | Committed: this attempt's pending file is removed | destination |
| Refused | Stopped before any request, or the server refused | nowhere, nothing created |
| Kept | Stopped after P. The pending file stays. Its verified path is printed | pending file |
| Unverified | Stopped after P. The file may exist, but its path cannot be verified. The message says so and names the file | pending file, path unknown |
| Lost | Stopped after M with no copy. The message says "lost" | nowhere |
| Uncertain | The request may have reached the server, but no usable answer arrived | unknown (server side); a key run keeps an uncertain marker in the pending file |

The webhook secret skips V: no request can check it, and there is no endpoint to bind it to. Its A is the
move into the secret file. A null secret ends at C with nothing written (T20).

**Webhook with no secret-file flag.** `webhook register` and `init --webhook-url` accept the flag as optional.
With no flag there is no destination and no stage. A disk-backed run reserves only the pending file. A null
secret removes it (T20). A returned secret stays in the pending file, and its verified path is printed (T29).
An ephemeral config reserves nothing (L3).

### Moves

Each row is one test row (section 5). "Key" is `init`; "Secret" is the webhook secret. "Both" is either.

| # | From | Event | To | Files after | Output |
|---|---|---|---|---|---|
| T1 | I | Reserve succeeds | R | empty stage, empty pending | none |
| T2 | I | Reserve refused: bad path, unusable pending dir, or a destination that resolves to a reserved name in the state root (`.taskfast-pending`, `.taskfast-config.lock`) | Refused | unchanged | refusal; 0 requests |
| T3 | R | Mint or PUT returns 2xx with a credential | M | as R | none |
| T4 | R | Server refuses (4xx known refusal) | Refused | own empty files removed | the server's error |
| T5 | R | Key: the request was sent and a transport error followed (a connect failure sent nothing, and is T4), or the answer was a 2xx with an unreadable body or no key. Secret: a transport error after the request was sent | Uncertain | Key: the pending file is kept as an uncertain marker (`kind` `uncertain`, no key, same config and endpoint fields as a key record) and the stage is removed. Secret: own empty files removed | "the server may have created it; no key or secret was received". Key: plus the marker path and the retire command |
| T6 | R | Crash | (next run) | empty, unlocked pending | next run: T22 |
| T7 | M | Pending write, file `fsync`, then `fsync` of the pending dir and of any parent it created, all succeed | P | pending holds the credential | none |
| T8 | M | Write fails (ENOSPC, EIO) | Lost | partial file removed | "lost and could not be saved"; claim link already printed |
| T9 | M | Write succeeds, the file or a directory `fsync` fails | Kept | pending kept | path plus "written but not synced" |
| T10 | M | Pending file removed or replaced during the request, pending pin still trusted | P | a fresh pending (`O_EXCL`), tracked as soon as it is opened | none |
| T10b | M | As T10, but the pending file vanishes again after each of 3 writes (key or secret) | Lost | none; no copy is kept | "lost and could not be saved"; for a key, no "is kept" or "a rerun resumes it" note (test: `a_pending_key_that_vanishes_after_every_sync_is_lost_with_no_resume_note`) |
| T11 | M | As T10, but the pending pin is no longer trusted | Lost | none | "lost" |
| T12 | M | Crash before the write | (gone) | empty pending | the stated limit (section 2, L1) |
| T13 | P | Key: the record's endpoint matches the effective endpoint (checked before any authenticated request), then profile, active and network check pass for E | V | as P | none |
| T14 | P | Key: 401, inactive, 5xx, network mismatch, wallet error | Kept | pending kept | verified path; retry resumes (T23) |
| T15 | P | Crash | (next run) | non-empty, unlocked pending | next run: T23 (key) or T24 (secret) |
| T16 | V (key) or P (secret) | Under the lock, the destination still equals its own baseline, and the rename (no-replace if absent) succeeds | A | destination written | none |
| T17 | V or P | The destination no longer equals its baseline, or appeared after the check began (another writer) | Kept | destination untouched | "<destination> changed while the command ran" plus path |
| T18 | V or P | Lock busy past its timeout, rename fails, or the destination pin moved, was replaced or is no longer trusted | Kept or Unverified | destination untouched | path, or "could not be verified" |
| T19 | A | Destination dir `fsync` succeeds, then own pending removed (matched by device and inode) | C | destination only | success envelope |
| T20 | M (secret) | Server returned `secret: null` | C | stage and own pending removed; existing secret file untouched | `secret_persisted: false` |
| T21 | A | Removing own pending fails | C | destination plus a stale pending | warning names the stale pending path |
| T22 | I (next run) | Empty, unlocked pending found | I | that pending removed | by prefix. `key-`: "an earlier `init` may have created an agent whose key was lost". `secret-`: "an earlier registration may have created a webhook whose secret was lost; run `taskfast webhook delete`, then register again to get a new secret" |
| T23 | I (next run, key) | Normal key resolution (flag, env var, config) finds no key, and exactly one non-empty, unlocked key record names this exact config path | P | as found | resumes at T13 with 0 mint requests |
| T24 | I (next run, secret) | Non-empty, unlocked secret pending found | I | kept | path printed before the PUT |
| T25 | I (next run) | Locked pending found (another run is live) | I | untouched | none |
| T26 | I (next run) | Unreadable or malformed pending | I | kept, never deleted | path printed |
| T27 | after step 3 (any key source; V for a pending key) | This run registered a wallet (generated or `--wallet-address`), then the config stage or publish fails (T17 or T18) | Kept | keystore kept, `config.json` untouched; a pending key record kept and named in the error | the config error, plus the wallet address, the keystore path for a generated wallet, and the `config set` commands that record them (I14) |
| T28 | I (next run, key) | As T23, but more than one record names this config path | I | all kept | every matching path; none is resumed, no mint |
| T29 | M (secret) | Secret returned and no secret-file flag | Kept | pending holds the secret | verified path |
| T30 | P (resumed key) | The record's endpoint differs from the effective endpoint, also with `--allow-custom-endpoints` | Kept | pending kept | usage error saying the record was created for a different API endpoint and naming the record; neither endpoint is printed; no request to either API |
| T31 | A | Destination dir `fsync` fails | Kept | destination and pending kept | pending path plus "final copy may not be durable" |
| T33 | I | `init` finds the attempt guard for this config held by another run | Refused | unchanged | "already minting for this config"; 0 requests |
| T34 | I (`config set api_key --unset`, or an empty value) | The attempt guard for this config is held | Refused | unchanged | "cannot clear api_key while `taskfast init` is minting" |
| T35 | I (next run, key) | Normal key resolution finds no key, and an uncertain marker names this exact config path | Refused | marker kept | the marker path and "retire it with `taskfast --config <path> config set api_key --unset`"; 0 requests to `POST /new` and `POST /agents` |
| T32 | I (`config set api_key --unset`, or an empty value) | Key records or uncertain markers name this config path | I | each renamed in place to `retired-key-<uuid>.json`, contents kept | each retired path, "kept for manual recovery; `init` will not resume it". After a retired marker, `init` may mint (T4 and a committed mint are the only other ways a run clears its own marker) |
| T36 | after step 3, generated wallet (any key source) | `POST /agents/me/wallet` was sent and the answer is unknown: 5xx, a transport error other than a connect or build failure (the server may have registered the address and the reply was lost), or an undecodable body | Kept | keystore kept; `config.json` untouched | error names the wallet address and the absolute keystore path, says the address "may not be registered", and gives the ordered steps to check it on the agent and then record it (`config set wallet_address`, `config set keystore_path`) or rerun with `--wallet-address`. A 409 `wallet_already_configured`, any other 4xx are definite refusals, and a connect or build failure never left the machine, so they remove the keystore (test: `generate_wallet_409_already_configured_returns_validation_error_and_cleans_up`). Tests for the kept cases: `generate_wallet_keeps_the_keystore_when_registration_fails_with_a_server_error` and `generate_wallet_keeps_the_keystore_when_the_registration_reply_is_lost` |

The dry run never leaves I and writes nothing (PR 307 behaviour, unchanged).

**Behaviour change (gh#238).** Step 1a' in `cmd/init.rs` used to publish a `POST /new` key to `config.json`
before validation, as a deliberate exception. That exception is removed. The key, agent id,
claim link and expiry live in the pending file until T16. A re-run finds the pending file (T23) and does not
mint again, which is what 1a' was for. The PAT path gets the same protection (r2 F2).

## 2. Invariants

Each one can be checked from outside: requests seen by the mock server, bytes on disk, stderr, or the envelope.
**[D*n*]** marks an invariant that depends on decision *n* (now decided, section 4).

- **I1. Reserve before request.** No mint POST or webhook PUT is sent unless the pending file and both pins
  are reserved, and the stage too when there is a destination. A blocked pending dir, or a destination that
  cannot be staged, gives 0 requests. With no secret-file flag only the pending file is reserved. (T1, T2, T29)
- **I2. Pending before the next step.** After a 2xx response that carries a credential, the pending file holds
  it before the CLI sends any other request, prompts, or writes another file. "Holds" means the file and
  the pending dir (and any parent the CLI created) were synced; otherwise the run ends Kept (T9). (T7, T9, T10)
- **I3. Never silently gone.** Every run that received a credential ends in exactly one of these: it is in the
  destination; it is in a pending file whose path was printed; or the output says "lost" or "could not be
  verified". This excludes limit L1. (T8–T11, T14, T17, T18, T21, T28–T31)
- **I4. Printed paths are verified.** A path printed as holding a credential is reopened from `/` at print
  time and names the file written. Otherwise the message says the location could not be verified, and names
  the file. On Linux and macOS the full path is checked; on other Unix the file name only. (T9, T14, T18)
- **I5. Validate before activate.** A key reaches `config.json` only after the profile is active and the
  network check passes for E. When `--allow-custom-endpoints` skips the check, that skip is recorded with the
  binding in I6. A failed check leaves `config.json` byte-identical. (T13, T14, T16)
- **I6. Endpoint binding [D1].** The saved config never lets the key be sent to an endpoint other than the
  one that minted it. A later run with a different effective endpoint sends 0 requests and fails with a usage
  error that prints `<redacted endpoint>` (ADR 0003). A resumed pending key is checked against its record's
  endpoint before any authenticated request, also with `--allow-custom-endpoints`. On a mismatch the record
  stays, and neither API receives a request. A key bound to a non-default endpoint is stored in a form that
  an older CLI (v2 loader) refuses to parse, so a rollback sends 0 requests. `config set environment` refuses to change the effective environment while an `api_key` is saved, because a plain key is bound to that environment's default endpoint; the way to switch deployments is a new config in a separate folder, because clearing the key leaves the old `events.cursor`. (T16, T30)
- **I7. No lost update [D2].** Activation publishes only if its own destination still equals its baseline:
  `config.json` for a key, the secret file for a secret. For a key, the check and the rename run under the
  state-root lock, whose file is opened and validated when the config is staged, before any mint, and
  taken only for the check and the rename. For a secret, they run under a lock on the destination's directory, taken through the
  pinned directory handle, so two state roots that write one secret file share the lock. The lock is taken before any byte of a credential is written to the staging file. Every CLI writer of
  either file takes its lock and compares its own baseline. Otherwise the
  destination keeps the other writer's bytes, and the pending copy stays. A CLI writer that reports success
  has its change in the final bytes. (T16, T17)
- **I8. No-replace when absent.** If the destination was absent at load, the rename is no-replace. A file
  created there meanwhile is not replaced. (T16, T17)
- **I9. Two pins, each checked.** Writes to the pending dir go through the pending pin. Writes to the
  destination go through the destination pin. Both are opened at R, before the request, and each is
  rechecked before it is used. A directory renamed or replaced during the run is never written to, and the
  files in the replacement stay byte-identical. If the destination parent changed, the pending copy stays
  (T18). (T10, T11, T18)
- **I10. Own files only.** An attempt removes only files it created, matched by device and inode. Two
  attempts never share a pending-file name. (T4, T19, T21, T25)
- **I11. Resume only the exact match, never re-mint.** An `init` resumes a pending key only when normal key
  resolution (flag, env var, config) finds no key, and exactly one readable, unlocked record names the same
  config path. It then validates and activates it with 0 mint requests. With two or more matches it prints
  every path and resumes none. A record for another config in the same dir is never used. The run counts as
  a fresh mint for the wallet prompt. A dry run never prompts and writes nothing. Clearing `api_key` with
  `config set` retires the key records for that config: they are kept for manual recovery, and `init` never
  resumes them. An uncertain marker for the config blocks any mint until it is retired the same way; it is never resumed, never removed by a scan, and a refusal (T4) or a committed mint removes only the marker that attempt made itself. (T23, T28, T32, T35)
- **I12. Pending files are ignored and never take a requested name [D3].** The pending dir is 0700. Its
  `.gitignore` is created with a no-replace rename, and its content is checked to be exactly `*`.
  `git check-ignore` matches every pending file. A config or secret destination that resolves (through the
  destination pin) to `.taskfast-pending` or `.taskfast-config.lock` in the state root, or below any
  `.taskfast-pending` directory (this config's or another's), is refused before any request. A config path
  whose file name is `.taskfast-pending` or `.taskfast-config.lock` is refused at staging, before any mint. A
  config write whose resolved path is below a `.taskfast-pending` directory is refused before it is staged.
  `.taskfast-pending` must be a real directory that is a direct child of the state root, owner-only, and never
  reached through a link; the scan removes only empty files named exactly `secret-<32 hex>.json`. The ignore
  file is synced before any pending secret is written. (T2, T7)
- **I13. Report before the next fallible step.** Once a pending file holds a credential that this run will
  not activate, its path is on stderr before any later request. A failed stderr write never panics and never
  changes the envelope. (T14, T24, T26)
- **I14. Keystore reported [D4].** If the config stage or publish fails after the server confirmed this run's
  wallet registration, the keystore file stays, and the error names the wallet address and, for a generated
  wallet, the keystore path. That path is absolute and is not a verified path under I4. A relative `--keystore-path` is resolved
  from the working directory for the file write and the report only; the config keeps the path as the
  caller gave it. A trailing slash is dropped before the save, so the config path is the file that was written. A path with no
  file name (`.`, `..`) or no directory part (`wallet.json`) is refused before any directory or permission
  changes; the bare name error says to use a dedicated private directory. Where the config path or the
  keystore path is not valid UTF-8, the error prints no command and no lossy path; it tells the caller to reuse
  the exact `--config` (or `--keystore-path`) argument from the original run. The error also gives the two
  `config set` commands that record them, each with `--config <the config path init used>`, each path quoted
  as one shell word, and tells the caller to confirm that config still belongs to the agent that registered
  the wallet before running them. Before the wallet is registered, the keystore file and its directory are
  synced, and so is the parent of every directory the CLI created for it, the default directories included (resolving the
  default path creates nothing); a failed sync stops the run before
  the request. A run that registered no wallet adds nothing. A registration whose reply was lost keeps
  the keystore too (T36). After a T27 failure the pending key record is kept and its path is in the error, for a PAT mint, a `POST /new`
  mint and a resumed key. (T27; tests in `keystore_report` in `tests/credential_lifecycle.rs`, and the keystore
  unit tests)
- **I15. No secret or endpoint in output.** No message, envelope or trace contains the key or secret bytes,
  or an endpoint value. (all rows)
- **I16. A null secret changes nothing.** `secret: null` leaves an existing secret file byte-identical and
  removes only this attempt's empty files. (T20)
- **I18. One mint at a time per config.** `init` takes the attempt guard before it loads the config, scans or
  reserves anything. A second `init` for the same config sends 0 requests and fails. `config set api_key
  --unset` takes the same guard and is refused while a mint is live, so a clear never reports success
  while a key is about to be installed. A guard for another config in the same state dir does not block.
  (T33, T34)
- **I17. The pending copy outlives the final copy.** A pending file is removed only after the destination's
  rename and an `fsync` of the destination dir and of the parent of every entry the CLI created while
  opening the path (also entries a `..` walk backs out of, and directories this process made earlier) have all
  succeeded. Those directories are opened for sync before the request, so a permission failure stops the run
  before the server mints a secret. If any of them fails, the pending copy stays and its path is printed. (T19, T31)

### Stated limits

- **L1. Crash or loss between response and pending write.** `spec/openapi.yaml` has no idempotency key and
  no key-recovery route for `POST /new` or `POST /agents`. A crash between the server's answer and T7 loses
  the key. T22 reports it on the next run; nothing can recover it. Closing this needs a server change, which
  is outside this spec.
- **L2. Non-cooperating writers.** An editor that ignores the lock can still race between the baseline check
  and the rename. The baseline catches every change made before the check.
- **L3. Ephemeral config.** With `--config /dev/null`, `/dev/stdin` or `/dev/fd/N` there is no state root
  and so no pending dir. The webhook secret keeps today's path: stage beside the destination, and on
  failure the message says it was lost. With no secret-file flag either, a returned secret is not saved,
  as today. Minting under an ephemeral config is the S4 guard (#269).

## 3. Finding map

These are the PR 307 findings deferred to #308: the issue's list, PR 307's "Known limits" table, and the B5
set (r1 F5, r2 F5, r8 F2, r9 F2, r9 F3, r10 F1, r10 F2, r10 F3). Rounds by review file: r1 `ec961991`,
r2 `62241f35`, r3 `11f37447`, r4 `9e4f2167`, r5 `fd4ae71a`, r6 `a49636d9`, r7 `08c76571`, r8 `fda64fab`,
r9 `ac311da8`, r10 `b6a942bb`, r11 `50a24ee6`, r12 `571ee759`, r13 `784ea54b`.

| Finding | Summary | Invariant |
|---|---|---|
| r1 F3 | `Config::load` on `/dev/null` is fatal | **Out of scope**: #269 S4 |
| r1 F4 | Reported secret path false after a rename | I4 |
| r1 F5 | PAT key lost on publish failure | I2, I3 |
| r2 F1 | macOS reports the old recovery path | I4 |
| r2 F2 | PAT key lost before the stage; retry mints again | I2, I11 |
| r2 F3 | Retargeted parent symlink gives false success | I9, I4 |
| r2 F5 | Kept recovery files escape `.gitignore` | I12 |
| r3 F1 | Final save stages against a replacement dir | I9 |
| r3 F2 | Failed `sync_all` deletes the only copy | I3 (T9) |
| r3 F3 | Recovery names a file that is not there | I4 |
| r4 F3 | Interactive retry cannot resume wallet setup | I11 |
| r5 F1 | Same-dir config written during the request is overwritten | I7, I8 |
| r5 F2 | Override key activated for the wrong deployment | I5, I6 |
| r5 F4 | Reserved temp removed during the request loses the secret | I3 (T10) |
| r5 F5 | Dry run prompts for a wallet on resume | I11 |
| r6 F1 | Recovery file opened after the mint | I1 |
| r6 F2 | Key activated without validating its deployment | I5, I6 |
| r6 F3 | Concurrent write overwritten (stale baseline, inode only, no serialization) | I7 |
| r6 F4 | Reservation lost during sync | I3 (T10) |
| r6 F5 | Keystore path not reported | I14 |
| r6 F6 | Keyless dry run prompts for a PAT | I11 |
| r7 F1 | Key active for the wrong deployment after a successful run | I6 |
| r7 F2 | Recovery file reserved after the mint; same name reused | I1, I10 |
| r7 F3 | PAT key active before validation | I5 |
| r7 F4 | Baseline not tied to the bytes read; no no-replace; no serialization | I7, I8 |
| r7 F5 | "Kept" file claimed when none was verified | I3, I4 |
| r7 F6 | Keystore path not reported after a refused commit | I14 |
| r7 F8 | Failed recovery write leaves an unreported file | I3, I10 (T10) |
| r8 F2 | `webhook.key.tmp.<id>` not ignored by `*.key` | I12 |
| r9 F2 | Readiness error hides the kept secret path | I13 |
| r9 F3 | Kept credential misses exact-path ignore rules | I12 |
| r10 F1 | Recovery folder can take the requested file's name | I12 |
| r10 F2 | A warning written with `eprintln!` panics on a closed stderr | I13 |
| r10 F3 | Existing recovery `.gitignore` content is not checked | I12 |

**Coverage: 34 findings. 33 map to an invariant; 1 is out of scope.**

r4 F3, r5 F5, r6 F6, r9 F2 and r10 F2 were "moot" in PR 307 only because it deleted the code they review.
Pending files and resume bring that surface back, so they are mapped and not dropped.

Not deferred (fixed in PR 307, outside this spec): r1 F1, F2, F6–F8; r2 F4, F6, F7; r3 F4–F6; r4 F1, F2, F4,
F5; r5 F3, F6; r6 F7; r7 F7, F9; r8 F1; r9 F1; r11 F1, F2; r12 F1–F3; r13 F1. The build must keep r1 F1
(directory chain recheck before the move) and r13 F1 (a short `.tmp.<uuid>` name).

## 4. Decisions

All four were decided by the operator on 2026-11-29. Each one took the recommended option.

Options from the issue are listed as given. Options I added are marked "(added)".

### D1. Wrong deployment: persist `api_base`, or never activate a non-default key?

The endpoint guard in `cmd/mod.rs` explains why `api_base` is not persisted: a cloned repo can ship a
`.taskfast/config.json` with an attacker `api_base`, and the next command would send the key there.

| Option | Pros | Cons |
|---|---|---|
| a. Persist `api_base` as the route | Custom-endpoint runs just work next time | Reopens the cloned-repo redirect. Anyone who sets `TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1` once is exposed for good |
| b. Never activate a key minted against a non-default endpoint | No new config field. Smallest change | Breaks local and dev flows that use `--api-base` with `--env staging`. The key stays pending for good |
| c. (added) Bind, do not route: store the key with a hash of its mint endpoint. Send the key only when the effective endpoint matches it | No redirect: a hostile config can cause only a refusal. Closes r5 F2, r6 F2, r7 F1. Prints nothing (ADR 0003) | Schema bump. A custom-endpoint user must pass the same `--api-base` every run. An older CLI refuses a config holding a bound key |

**Decided: c** (operator, 2026-11-29, via the Inbox). It fixes the wrong deployment without reopening the redirect.

Under every option, a pending key record stores its mint endpoint, and a resume checks it before any
request (I6, T30). The key exists before activation, so D1 decides only what `config.json` stores.
This fix does not change the recommendation.

**Storage (Sol round 2, F4).** The v2 loader warns about a newer `schema_version` but still reads a plain
`api_key` string, so a hash in a separate field would be ignored by an older CLI. A key bound to a
non-default endpoint is therefore stored as one value, `"api_key": {"key": "…", "endpoint": "<hash>"}`. The v2
loader expects a string there, fails to parse, and sends no request. A key minted at the environment default
stays a plain string, because v2 sends it to the right place; that string counts as bound to the default.
This refines option c and does not change the decision.

### D2. `flock` on a lock file for cooperating writers?

| Option | Pros | Cons |
|---|---|---|
| a. No lock: compare with the baseline, then rename | No new file or syscall | Two CLI writers can still race between the check and the rename (r6 F3) |
| b. `rustix::fs::flock` on `<state root>/.taskfast-config.lock`, held only around the check and the rename, by every config writer (`init`, `config set`, `config migrate`) | Closes the race for every CLI writer. Short hold, no network call under the lock. `rustix` 1.1.6 already has `flock` under the enabled `fs` feature | One more file, whose name is reserved (T2). Advisory only (L2). Weak on some network filesystems |
| c. (added) Hold the lock for the whole `init` run | Simplest reasoning | Blocks `config set` for the length of network calls and prompts |

**Decided: b** (operator, 2026-11-29), with a short busy timeout that ends in T18.

### D3. Pending-file naming and crash cleanup

| Option | Pros | Cons |
|---|---|---|
| a. Keep the stage (`.tmp.<uuid>` beside the destination) as the pending file | No new location | Not covered by exact-path or `*.key` ignore rules (r8 F2, r9 F3). The secret's directory may be anywhere. No way to find it on the next run |
| b. One dir `<state root>/.taskfast-pending/`, holding `key-<uuid>.json` and `secret-<uuid>.json`. Its own `.gitignore` is exactly `*`, checked. Each attempt holds `flock` on its own pending file. The next run removes an empty unlocked file (T22), resumes or reports a non-empty one (T23, T24), skips locked ones (T25), and never deletes a non-empty file | One known place to look. Ignore rules are checked. A live attempt can be told apart from a dead one. Activation is a fresh stage plus a rename, so the pending file can sit on another filesystem from the secret | New directory. Refuse destinations named `.taskfast-pending` (r10 F1). Leftover non-empty files need the operator to delete them |
| c. (added) A fresh dir per attempt, `.taskfast-pending-<uuid>/` | No name collision at all | Litter. Harder for the next run to find. A `.gitignore` per attempt |

**Decided: b** (operator, 2026-11-29). The file holds JSON: kind, credential, agent id, claim link and expiry, the endpoint
hash (D1), the exact destination path (the config path for a key; empty for a secret with no
secret-file flag), and the creation time. The pending dir can be on a different filesystem from a secret's
destination, so it has its own pin (I9).

### D4. Keystore reporting here or in #272?

| Option | Pros | Cons |
|---|---|---|
| a. Here (I14) | The failure comes from this spec's activation step (T27). One state table covers it | `cmd/init.rs` conflicts with PR 302 (#272 S1) |
| b. In #272 | #272 already moves wallet code into `Bootstrap` | #272 is a structural refactor. A behaviour fix there is easy to lose, and T27 would have no owner |

**Decided: a** (operator, 2026-11-29) for the behaviour and its test row. Build it after PR 302 merges, so the code lands
wherever #272 puts wallet setup.

## 5. Model test plan

**Two layers, one table.**

1. **Transition table (unit).** In `crates/taskfast-cli/src/credential.rs`, `#[cfg(test)] mod model`. A pure
   function `step(State, Event) -> Move` returns the next state, the files to keep and the output class.
   The test checks every (State, Event) pair exactly once, so a new state or event fails until it gets a row.
   Rows that the OS cannot produce on demand (T9 and T31 `fsync` failures, T8 ENOSPC) also run here,
   through one `#[cfg(test)]` fault hook in the file and directory sync calls. This replaces the sync hook PR 307 removed.
2. **Real filesystem (integration).** `crates/taskfast-cli/tests/credential_lifecycle.rs`. It drives
   `init::run_with_prompter` and `webhook::provision_webhook` in process against `wiremock`. It uses the
   existing pattern from `tests/webhook.rs` (`Runs`) and `tests/init.rs` (`SwapsStateDir`): a responder
   that changes the filesystem while the request is in flight. Crash rows (T6, T15, T22–T26) seed the pending
   dir before the run, so no process has to be killed. It uses `tests/common::private_tempdir`.
3. **Two writers (I7).** `two_config_writers_never_publish_from_a_stale_baseline`, a unit test in the library
   (`state_store/safe_fs/pending.rs`), because a `#[cfg(test)]` hook is not built into the crate that
   `tests/` links. The hook pauses the first writer after its baseline comparison, with the lock held. A
   second writer starts from the same baseline. The test asserts that the second writer is still waiting
   while the first is paused, then fails with "changed while the command ran" after the release, and that the
   final bytes are the first writer's. Without the lock the second writer succeeds and the first overwrites
   it, so the test fails. Command-level filesystem cases stay in `tests/credential_lifecycle.rs`.

**Invariant to rows.** I1: T1, T2, T29. I2: T7, T9, T10. I3: T8–T11, T14, T17, T18, T28–T31. I4: T9, T14,
T18, T29. I5: T13, T14. I6: T16 plus a second run without `--api-base`; T30 with two mock servers, the mint
one and the default one, each asserting 0 requests. I7: T16, T17 (final bytes equal the other writer's
bytes, and the pending file still holds the minted key; for a secret, a `config set` during the PUT does not
block the publish), the two-writer test. I8: T16, T17 with the destination absent. I9: T10,
T11, T18 (destination parent swapped, pending dir untouched). I10: T4, T19, T21, T25. I11: T32 then `init` (1 mint request, retired file unchanged), T5 and T35 (a dropped connection, a 201 with an unreadable body and a PAT 201 with no key, each rerun sends 0 mint requests; a refused connection leaves no marker), T4 (no marker, a rerun mints), T23 (two rows:
`team/a.json` resumes its own record; a keyless `team/b.json` in the same dir mints fresh and leaves the
`a` record untouched), T28. I12: T2 (one row each for `.taskfast-pending` and `.taskfast-config.lock`), T7. I3 also covers T22 (one
row per prefix). I13: T14, T24, T26. I14: T27 and T36 (T27: generated, `POST /new`, PAT, BYOW and no-wallet control rows; the PAT and `POST /new` rows also check the kept record; T36: a 503 and a dropped connection after the request, a 409 as the control). I15: every row greps the output for
the key, the secret and the mock URL. I16: T20. I17: T19, T31 (fault hook on the directory `fsync`).

**CI.** Both layers run in the existing `cargo test --workspace --locked` job on `ubuntu-22.04` and
`macos-15`. No new job or feature flag. Full-path checks in I4 run on Linux and macOS (`cfg(any(linux, macos))`);
other Unix targets check the file name only. Group-writable and no-replace rows run on all Unix.

```rust
// crates/taskfast-cli/tests/credential_lifecycle.rs (skeleton, not built yet)
mod common;
use common::private_tempdir;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// What the responder does to the filesystem while the request is in flight.
#[derive(Clone, Copy, Debug)]
enum Fault { None, RenameDir, ReplaceConfig, RemovePending, LoosenParent }

/// What the pending dir holds before the run (stands in for a crash).
/// Pending records written before the run (stand-ins for a crash). `for_config` is the
/// config file name the record names, so `team/a.json` and `team/b.json` share one pending dir.
#[derive(Clone, Copy, Debug)]
enum Seed { Nothing, EmptyUnlocked, Key { for_config: &'static str }, KeyTwice, SecretUnlocked, Locked, Malformed }

#[derive(Clone, Copy, Debug)]
enum End { Refused, Kept, Unverified, Lost, Uncertain, Committed }

/// What config.json must hold at the end.
#[derive(Clone, Copy, Debug)]
enum ConfigAfter { Baseline, OtherWriter, Minted }

struct Row {
    id: &'static str,       // "T23" or "T23-other-config"
    seed: Seed,
    config: &'static str,   // the config file this run uses, e.g. "a.json"
    mint_status: u16,       // 201, 4xx, or 0 for a dropped connection
    fault: Fault,
    profile_status: u16,
    end: End,
    mint_requests: u64,     // expected count seen by the mock
    config_after: ConfigAfter,
    pending_holds_key: bool, // a pending file still holds this run's minted or resumed key
    stderr_has: &'static [&'static str],
}

const ROWS: &[Row] = &[
    Row { id: "T2", seed: Seed::Nothing, config: "a.json", mint_status: 201, fault: Fault::None,
          profile_status: 200, end: End::Refused, mint_requests: 0, config_after: ConfigAfter::Baseline,
          pending_holds_key: false, stderr_has: &["refus"] },
    Row { id: "T14", seed: Seed::Nothing, config: "a.json", mint_status: 201, fault: Fault::None,
          profile_status: 503, end: End::Kept, mint_requests: 1, config_after: ConfigAfter::Baseline,
          pending_holds_key: true, stderr_has: &[".taskfast-pending/key-"] },
    Row { id: "T17", seed: Seed::Nothing, config: "a.json", mint_status: 201, fault: Fault::ReplaceConfig,
          profile_status: 200, end: End::Kept, mint_requests: 1, config_after: ConfigAfter::OtherWriter,
          pending_holds_key: true, stderr_has: &["config changed while init ran"] },
    Row { id: "T23", seed: Seed::Key { for_config: "a.json" }, config: "a.json", mint_status: 201,
          fault: Fault::None, profile_status: 200, end: End::Committed, mint_requests: 0,
          config_after: ConfigAfter::Minted, pending_holds_key: false, stderr_has: &[] },
    // The a.json record is never used by b.json: b mints its own key, and a's record stays.
    Row { id: "T23-other-config", seed: Seed::Key { for_config: "a.json" }, config: "b.json",
          mint_status: 201, fault: Fault::None, profile_status: 200, end: End::Committed, mint_requests: 1,
          config_after: ConfigAfter::Minted, pending_holds_key: false, stderr_has: &[] },
    Row { id: "T28", seed: Seed::KeyTwice, config: "a.json", mint_status: 201, fault: Fault::None,
          profile_status: 200, end: End::Kept, mint_requests: 0, config_after: ConfigAfter::Baseline,
          pending_holds_key: true, stderr_has: &[".taskfast-pending/key-"] },
    // ... one row or more per T-number in docs/specs/credential-lifecycle.md
];

struct FaultThen { fault: Fault, root: std::path::PathBuf, status: u16 }
impl Respond for FaultThen {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        apply(self.fault, &self.root); // rename, replace or chmod, as tests/init.rs does today
        mint_response(self.status)
    }
}

#[tokio::test]
async fn every_row_holds_its_invariants() {
    for row in ROWS {
        let tmp = private_tempdir();
        seed(row.seed, tmp.path());
        let cfg = tmp.path().join(row.config);
        let server = MockServer::start().await;
        let other = mount(&server, row, &cfg).await; // ReplaceConfig returns the bytes it wrote
        let out = run_init(&server, &cfg).await;
        assert_eq!(end_of(&out), row.end, "{}", row.id);
        assert_eq!(mint_count(&server).await, row.mint_requests, "{}", row.id);
        let after = std::fs::read(&cfg).ok();
        match row.config_after {
            ConfigAfter::Baseline => assert_eq!(after, baseline_of(row), "{}", row.id),
            ConfigAfter::OtherWriter => assert_eq!(after, other, "{}", row.id), // exact bytes
            ConfigAfter::Minted => assert_eq!(key_in(&after), out.key, "{}", row.id),
        }
        assert_eq!(pending_key(tmp.path()) == out.key, row.pending_holds_key, "{}", row.id);
        for s in row.stderr_has { assert!(out.stderr.contains(s), "{}: {s}", row.id); }
        assert_no_secret_or_endpoint(&out, &server); // I15
        assert_pending_ignored(tmp.path());          // I12
    }
}

#[test]
fn table_covers_every_move_once() {
    let ids: std::collections::BTreeSet<_> = ROWS.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), ROWS.len(), "duplicate row");
    let moves: std::collections::BTreeSet<_> =
        ROWS.iter().map(|r| r.id.split('-').next().unwrap()).collect();
    for n in 1..=32 { assert!(moves.contains(format!("T{n}").as_str()), "T{n} has no row"); }
}
```

The webhook rows (T16–T20, T24, T29 for the secret) use the same `Row` with `run_webhook` in place of
`run_init`. T30 mounts a second `MockServer` as the default API, and asserts 0 requests on both.

## 6. Out of scope

- `Config::load` under `/dev/null`, and the refuse-to-mint-without-persistence guard (#269 S4, r1 F3, L3).
- Any server change, such as an idempotency key or key recovery for `POST /new` and `POST /agents` (L1).
- Activating a pending webhook secret on the next run. It is reported (T24), and the operator moves it or
  runs `taskfast webhook delete` and registers again.
- A command to list or discard pending files. The operator deletes them by hand.
- Non-cooperating writers (L2), macOS ACLs (ADR 0004), and non-Unix builds.
- Moving wallet code into `Bootstrap` (#272). This spec owns only the T27 and T36 behaviour.
- Other one-time values (for example `post.rs`), and fee or trace state.
