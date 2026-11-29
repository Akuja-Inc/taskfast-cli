# Spec: credential lifecycle for one-time keys and secrets

Issue: #308. Part of #267. Follows #269 S2b (PR 307).
Status: **draft for operator approval. No code until approved.**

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
  (`StateStore::from_config_path`). The name and the cleanup are decision D3.
- **Endpoint E**: the API base the saved config will send the key to on the next run.
- **Baseline**: the exact bytes of `config.json` read at load, or "absent".
- **Verified path**: a path that, reopened from `/` when it is printed, names the same file
  (device and inode) the CLI wrote.

## 1. States and moves

### States

| State | Meaning | Where the credential is |
|---|---|---|
| I | Idle: nothing reserved | nowhere |
| R | Reserved: stage, empty pending file (held with `flock`), baseline and directory pin all taken before the request | nowhere |
| M | Minted: the 2xx response is in memory | memory only |
| P | Pending: written and synced to the pending file | pending file |
| V | Validated: profile is active and the network check passed for E (key only) | pending file |
| A | Activated: published to `config.json` or the secret file | destination and pending file |
| C | Committed: this attempt's pending file is removed | destination |
| Refused | Stopped before any request, or the server refused | nowhere, nothing created |
| Kept | Stopped after P. The pending file stays. Its verified path is printed | pending file |
| Unverified | Stopped after P. The file may exist, but its path cannot be verified. The message says so and names the file | pending file, path unknown |
| Lost | Stopped after M with no copy. The message says "lost" | nowhere |
| Uncertain | The request may have reached the server, but no response arrived | unknown (server side) |

The webhook secret skips V: no request can check it, and there is no endpoint to bind it to. Its A is the
move into the secret file. A null secret ends at C with nothing written (T20).

### Moves

Each row is one test row (section 5). "Key" is `init`; "Secret" is the webhook secret. "Both" is either.

| # | From | Event | To | Files after | Output |
|---|---|---|---|---|---|
| T1 | I | Reserve succeeds | R | empty stage, empty pending | none |
| T2 | I | Reserve refused: bad path, unusable pending dir, destination named `.taskfast-pending` | Refused | unchanged | refusal; 0 requests |
| T3 | R | Mint or PUT returns 2xx with a credential | M | as R | none |
| T4 | R | Server refuses (4xx known refusal) | Refused | own empty files removed | the server's error |
| T5 | R | Transport error after the request was sent | Uncertain | own empty files removed | "the server may have created it; no key or secret was received" |
| T6 | R | Crash | (next run) | empty, unlocked pending | next run: T22 |
| T7 | M | Pending write and sync succeed | P | pending holds the credential | none |
| T8 | M | Write fails (ENOSPC, EIO) | Lost | partial file removed | "lost and could not be saved"; claim link already printed |
| T9 | M | Write succeeds, `sync_all` fails | Kept | pending kept | path plus "written but not synced" |
| T10 | M | Pending file removed or replaced during the request, pinned dir still trusted | P | a fresh pending (`O_EXCL`), tracked as soon as it is opened | none |
| T11 | M | As T10, but the pinned dir is no longer trusted | Lost | none | "lost" |
| T12 | M | Crash before the write | (gone) | empty pending | the stated limit (section 2, L1) |
| T13 | P | Key: profile, active and network check pass for E | V | as P | none |
| T14 | P | Key: 401, inactive, 5xx, network mismatch, wallet error | Kept | pending kept | verified path; retry resumes (T23) |
| T15 | P | Crash | (next run) | non-empty, unlocked pending | next run: T23 (key) or T24 (secret) |
| T16 | V (key) or P (secret) | Baseline matches, under the lock, rename (no-replace if absent) succeeds | A | destination written | none |
| T17 | V or P | Baseline changed (another writer) | Kept | destination untouched | "config changed while init ran" plus path |
| T18 | V or P | Lock busy past its timeout, rename fails, or pinned dir moved, replaced or no longer trusted | Kept or Unverified | destination untouched | path, or "could not be verified" |
| T19 | A | Own pending removed (matched by device and inode) | C | destination only | success envelope |
| T20 | M (secret) | Server returned `secret: null` | C | stage and own pending removed; existing secret file untouched | `secret_persisted: false` |
| T21 | A | Removing own pending fails | C | destination plus a stale pending | warning names the stale pending path |
| T22 | I (next run) | Empty, unlocked pending found | I | that pending removed | "an earlier run may have created an agent whose key was lost" |
| T23 | I (next run, key) | Non-empty, unlocked config pending found | P | as found | resumes at T13 with 0 mint requests |
| T24 | I (next run, secret) | Non-empty, unlocked secret pending found | I | kept | path printed before the PUT |
| T25 | I (next run) | Locked pending found (another run is live) | I | untouched | none |
| T26 | I (next run) | Unreadable or malformed pending | I | kept, never deleted | path printed |
| T27 | V (key) | Wallet registered, then T17 or T18 | Kept | pending and keystore kept | keystore path and wallet address (I14) |

The dry run never leaves I and writes nothing (PR 307 behaviour, unchanged).

**Behaviour change (gh#238).** Today step 1a' in `cmd/init.rs` publishes a `POST /new` key to `config.json`
before validation, as a deliberate exception. This spec removes that exception. The key, agent id,
claim link and expiry live in the pending file until T16. A re-run finds the pending file (T23) and does not
mint again, which is what 1a' was for. The PAT path gets the same protection (r2 F2).

## 2. Invariants

Each one can be checked from outside: requests seen by the mock server, bytes on disk, stderr, or the envelope.
**[D*n*]** marks an invariant that holds only under the recommended option of decision *n*.

- **I1. Reserve before request.** No mint POST or webhook PUT is sent unless the stage and the pending file
  are both reserved. A blocked pending dir, or a destination that cannot be staged, gives 0 requests. (T1, T2)
- **I2. Pending before the next step.** After a 2xx response that carries a credential, the pending file holds
  it, synced, before the CLI sends any other request, prompts, or writes another file. (T7, T9, T10)
- **I3. Never silently gone.** Every run that received a credential ends in exactly one of these: it is in the
  destination; it is in a pending file whose path was printed; or the output says "lost" or "could not be
  verified". This excludes limit L1. (T8–T11, T14, T17, T18, T21)
- **I4. Printed paths are verified.** A path printed as holding a credential is reopened from `/` at print
  time and names the file written. Otherwise the message says the location could not be verified, and names
  the file. On Linux and macOS the full path is checked; on other Unix the file name only. (T9, T14, T18)
- **I5. Validate before activate.** A key reaches `config.json` only after the profile is active and the
  network check passes for E. When `--allow-custom-endpoints` skips the check, that skip is recorded with the
  binding in I6. A failed check leaves `config.json` byte-identical. (T13, T14, T16)
- **I6. Endpoint binding [D1].** The saved config never lets the key be sent to an endpoint other than the
  one that minted it. A later run with a different effective endpoint sends 0 requests and fails with a usage
  error that prints `<redacted endpoint>` (ADR 0003). (T16, row I6 of the test)
- **I7. No lost update [D2].** Activation publishes only if `config.json` still equals the baseline, and
  the check and the rename run under the config lock that every CLI config writer takes. Otherwise
  `config.json` keeps the other writer's bytes. (T16, T17)
- **I8. No-replace when absent.** If the destination was absent at load, the rename is no-replace. A file
  created there meanwhile is not replaced. (T16, T17)
- **I9. One directory pin.** Every write of one attempt goes to the directory opened at R. A directory renamed
  or replaced during the run is never written to, and the files in the replacement stay byte-identical. (T18)
- **I10. Own files only.** An attempt removes only files it created, matched by device and inode. Two
  attempts never share a pending-file name. (T4, T19, T21, T25)
- **I11. Resume, do not re-mint.** An `init` that finds a readable, unlocked config pending file validates and
  activates it with 0 mint requests. The run counts as a fresh mint for the wallet prompt. A dry run never
  prompts and writes nothing. (T23)
- **I12. Pending files are ignored and never take a requested name [D3].** The pending dir is 0700. Its
  `.gitignore` is created with a no-replace rename, and its content is checked to be exactly `*`.
  `git check-ignore` matches every pending file. A config or secret path whose file name is `.taskfast-pending`
  is refused before any request. (T2, T7)
- **I13. Report before the next fallible step.** Once a pending file holds a credential that this run will
  not activate, its path is on stderr before any later request. A failed stderr write never panics and never
  changes the envelope. (T14, T24, T26)
- **I14. Keystore reported [D4].** If activation fails after the wallet was registered, the error names the
  keystore path and the wallet address, and the keystore file stays. (T27)
- **I15. No secret or endpoint in output.** No message, envelope or trace contains the key or secret bytes,
  or an endpoint value. (all rows)
- **I16. A null secret changes nothing.** `secret: null` leaves an existing secret file byte-identical and
  removes only this attempt's empty files. (T20)

### Stated limits

- **L1. Crash or loss between response and pending write.** `spec/openapi.yaml` has no idempotency key and
  no key-recovery route for `POST /new` or `POST /agents`. A crash between the server's answer and T7 loses
  the key. T22 reports it on the next run; nothing can recover it. Closing this needs a server change, which
  is outside this spec.
- **L2. Non-cooperating writers.** An editor that ignores the lock can still race between the baseline check
  and the rename. The baseline catches every change made before the check.
- **L3. Ephemeral config.** With `--config /dev/null`, `/dev/stdin` or `/dev/fd/N` there is no state root
  and so no pending dir. The webhook secret keeps today's path: stage beside the destination, and on
  failure the message says it was lost. Minting under an ephemeral config is the S4 guard (#269).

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

## 4. Decisions needed

Options from the issue are listed as given. Options I added are marked "(added)".

### D1. Wrong deployment: persist `api_base`, or never activate a non-default key?

The endpoint guard in `cmd/mod.rs` explains why `api_base` is not persisted: a cloned repo can ship a
`.taskfast/config.json` with an attacker `api_base`, and the next command would send the key there.

| Option | Pros | Cons |
|---|---|---|
| a. Persist `api_base` as the route | Custom-endpoint runs just work next time | Reopens the cloned-repo redirect. Anyone who sets `TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1` once is exposed for good |
| b. Never activate a key minted against a non-default endpoint | No new config field. Smallest change | Breaks local and dev flows that use `--api-base` with `--env staging`. The key stays pending for good |
| c. (added) Bind, do not route: store a hash of the mint endpoint next to the key. Send the key only when the effective endpoint matches it | No redirect: a hostile config can cause only a refusal. Closes r5 F2, r6 F2, r7 F1. Prints nothing (ADR 0003) | New field and a schema bump. A custom-endpoint user must pass the same `--api-base` every run. An old config without the field counts as bound to the environment default |

**Recommendation: c.** It fixes the wrong deployment without reopening the redirect.

### D2. `flock` on a lock file for cooperating writers?

| Option | Pros | Cons |
|---|---|---|
| a. No lock: compare with the baseline, then rename | No new file or syscall | Two CLI writers can still race between the check and the rename (r6 F3) |
| b. `rustix::fs::flock` on `<state root>/.taskfast-config.lock`, held only around the check and the rename, by every config writer (`init`, `config set`, `config migrate`) | Closes the race for every CLI writer. Short hold, no network call under the lock. `rustix` 1.1.6 already has `flock` under the enabled `fs` feature | One more file. Advisory only (L2). Weak on some network filesystems |
| c. (added) Hold the lock for the whole `init` run | Simplest reasoning | Blocks `config set` for the length of network calls and prompts |

**Recommendation: b**, with a short busy timeout that ends in T18.

### D3. Pending-file naming and crash cleanup

| Option | Pros | Cons |
|---|---|---|
| a. Keep the stage (`.tmp.<uuid>` beside the destination) as the pending file | No new location | Not covered by exact-path or `*.key` ignore rules (r8 F2, r9 F3). The secret's directory may be anywhere. No way to find it on the next run |
| b. One dir `<state root>/.taskfast-pending/`, holding `key-<uuid>.json` and `secret-<uuid>.json`. Its own `.gitignore` is exactly `*`, checked. Each attempt holds `flock` on its own pending file. The next run removes an empty unlocked file (T22), resumes or reports a non-empty one (T23, T24), skips locked ones (T25), and never deletes a non-empty file | One known place to look. Ignore rules are checked. A live attempt can be told apart from a dead one. Activation is a fresh stage plus a rename, so the pending file can sit on another filesystem from the secret | New directory. Refuse destinations named `.taskfast-pending` (r10 F1). Leftover non-empty files need the operator to delete them |
| c. (added) A fresh dir per attempt, `.taskfast-pending-<uuid>/` | No name collision at all | Litter. Harder for the next run to find. A `.gitignore` per attempt |

**Recommendation: b.** The file holds JSON: kind, credential, agent id, claim link and expiry, the endpoint
hash (D1), the destination path, and the creation time.

### D4. Keystore reporting here or in #272?

| Option | Pros | Cons |
|---|---|---|
| a. Here (I14) | The failure comes from this spec's activation step (T27). One state table covers it | `cmd/init.rs` conflicts with PR 302 (#272 S1) |
| b. In #272 | #272 already moves wallet code into `Bootstrap` | #272 is a structural refactor. A behaviour fix there is easy to lose, and T27 would have no owner |

**Recommendation: a** for the behaviour and its test row. Build it after PR 302 merges, so the code lands
wherever #272 puts wallet setup.

## 5. Model test plan

**Two layers, one table.**

1. **Transition table (unit).** In `crates/taskfast-cli/src/credential.rs`, `#[cfg(test)] mod model`. A pure
   function `step(State, Event) -> Move` returns the next state, the files to keep and the output class.
   The test checks every (State, Event) pair exactly once, so a new state or event fails until it gets a row.
   Rows that the OS cannot produce on demand (T9 sync failure, T8 ENOSPC) also run here, through one
   `#[cfg(test)]` fault hook in the pending writer. This replaces the sync hook PR 307 removed.
2. **Real filesystem (integration).** `crates/taskfast-cli/tests/credential_lifecycle.rs`. It drives
   `init::run_with_prompter` and `webhook::provision_webhook` in process against `wiremock`. It uses the
   existing pattern from `tests/webhook.rs` (`Runs`) and `tests/init.rs` (`SwapsStateDir`): a responder
   that changes the filesystem while the request is in flight. Crash rows (T6, T15, T22–T26) seed the pending
   dir before the run, so no process has to be killed. It uses `tests/common::private_tempdir`.

**Invariant to rows.** I1: T1, T2. I2: T7, T10. I3: T8–T11, T14, T17, T18. I4: T9, T14, T18. I5: T13, T14.
I6: T16 plus a second run without `--api-base`. I7: T16, T17. I8: T16, T17 with the destination absent.
I9: T18. I10: T4, T19, T21, T25. I11: T23. I12: T2, T7. I13: T14, T24, T26. I14: T27. I15: every row greps
the output for the key, the secret and the mock URL. I16: T20.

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
#[derive(Clone, Copy, Debug)]
enum Seed { Nothing, EmptyUnlocked, KeyUnlocked, SecretUnlocked, Locked, Malformed }

#[derive(Clone, Copy, Debug)]
enum End { Refused, Kept, Unverified, Lost, Uncertain, Committed }

struct Row {
    id: &'static str,       // "T14"
    seed: Seed,
    mint_status: u16,       // 201, 4xx, or 0 for a dropped connection
    fault: Fault,
    profile_status: u16,
    end: End,
    mint_requests: u64,     // expected count seen by the mock
    config_changed: bool,   // config.json bytes differ from the baseline
    stderr_has: &'static [&'static str],
}

const ROWS: &[Row] = &[
    Row { id: "T2", seed: Seed::Nothing, mint_status: 201, fault: Fault::None, profile_status: 200,
          end: End::Refused, mint_requests: 0, config_changed: false, stderr_has: &["refus"] },
    Row { id: "T14", seed: Seed::Nothing, mint_status: 201, fault: Fault::None, profile_status: 503,
          end: End::Kept, mint_requests: 1, config_changed: false, stderr_has: &[".taskfast-pending/key-"] },
    Row { id: "T23", seed: Seed::KeyUnlocked, mint_status: 201, fault: Fault::None, profile_status: 200,
          end: End::Committed, mint_requests: 0, config_changed: true, stderr_has: &[] },
    // ... one row per T-number in docs/specs/credential-lifecycle.md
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
        let baseline = read_config(tmp.path());
        let server = MockServer::start().await;
        mount(&server, row).await;
        let out = run_init(&server, tmp.path()).await;
        assert_eq!(end_of(&out), row.end, "{}", row.id);
        assert_eq!(mint_count(&server).await, row.mint_requests, "{}", row.id);
        assert_eq!(read_config(tmp.path()) != baseline, row.config_changed, "{}", row.id);
        for s in row.stderr_has { assert!(out.stderr.contains(s), "{}: {s}", row.id); }
        assert_no_secret_or_endpoint(&out, &server); // I15
        assert_pending_ignored(tmp.path());          // I12
    }
}

#[test]
fn table_covers_every_move_once() {
    let ids: std::collections::BTreeSet<_> = ROWS.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), ROWS.len(), "duplicate row");
    for n in 1..=27 { assert!(ids.contains(format!("T{n}").as_str()), "T{n} has no row"); }
}
```

The webhook rows (T16–T20, T24 for the secret) use the same `Row` with `run_webhook` in place of
`run_init`.

## 6. Out of scope

- `Config::load` under `/dev/null`, and the refuse-to-mint-without-persistence guard (#269 S4, r1 F3, L3).
- Any server change, such as an idempotency key or key recovery for `POST /new` and `POST /agents` (L1).
- Activating a pending webhook secret on the next run. It is reported (T24), and the operator moves it or
  runs `taskfast webhook delete` and registers again.
- A command to list or discard pending files. The operator deletes them by hand.
- Non-cooperating writers (L2), macOS ACLs (ADR 0004), and non-Unix builds.
- Moving wallet code into `Bootstrap` (#272). This spec owns only the T27 behaviour.
- Other one-time values (for example `post.rs`), and fee or trace state.
