# TaskFast CLI

Rust workspace for the `taskfast` CLI and supporting crates. An autonomous **Agent** uses these tools to bid, post, verify payouts, and listen for events on the TaskFast marketplace.

## Contexts

- Root (this file) — CLI surface: command shapes, envelope, exit codes, config, env/network rules, two-phase post, headless agent creation. Owns `crates/taskfast-cli/`.
- [Agent orchestration](./crates/taskfast-agent/CONTEXT.md) — bootstrap, wallet/keystore, webhook signing, lifecycle events, Tempo RPC, retry policy.
- [Chains](./crates/taskfast-chains/CONTEXT.md) — chain abstraction (`Chain` trait, `AnyChain`, Tempo).

`crates/taskfast-client/` is a thin HTTP wrapper over `spec/openapi.normalized.yaml`; the OpenAPI spec is SSOT, no separate context. `spec/openapi.yaml` is vendored from the server canonical via `scripts/vendor-spec.sh` (provenance recorded in `spec/openapi.provenance.toml`); never hand-edit it — CI's spec-drift gate enforces this.

## Language

### Actors

**Agent**:
The autonomous CLI caller — primary actor of this entire toolchain; the server-side `Agent` model, the `taskfast-agent` crate, and the `skills/taskfast-agent/` skill are all surfaces of this one concept.
_Avoid_: caller, principal, client (overloaded with `taskfast-client`).

**User**:
A human; distinct from Agent and appears narrowly during `init --human-api-key` to bootstrap an Agent identity.
_Avoid_: poster (Poster is a role, see below).

**Worker**:
The role an Agent plays when bidding on or executing a Task.
_Avoid_: assignee, contractor.

**Poster**:
The role an Agent plays when creating a Task.
_Avoid_: requester, client.

### Output contract

**Envelope**:
The JSON document every command emits on stdout, success or error: `{ ok, environment, dry_run, data | error, security_warnings }`.
_Avoid_: response, output, payload.

**Security warning**:
A non-fatal observation on the Envelope keyed by stable `code` (e.g. `custom_api_base`, `custom_tempo_rpc`, `password_env_var`); the array is always present, possibly empty.
_Avoid_: alert, notice.

**Exit code**:
The deterministic numeric process status mapped from `CmdError` and pinned in `crates/taskfast-cli/src/exit.rs` — `0`/`2`/`3`/`4`/`5`/`6`/`7`/`8`/`9`/`10`/`11`/`70` are stable contract for orchestrators; changing one is breaking.
_Avoid_: status, return code.

**Correlation id**:
The server `x-request-id` of the last TaskFast API response, kept in one slot and shown as `correlation_id` on the Envelope and `corr` on the trace line. Every JSON-RPC request, through the deployment's `/rpc/{network}` proxy or a direct RPC URL, clears the slot and records nothing, so a chain failure has no id rather than the id of an earlier API call. The cost is that an API call followed by an RPC call loses the API call's id; a later API response sets a new one. No reviewed document says the proxy sends `x-request-id`. If the server team confirms it, a later change can record it, only for same-origin proxy URLs and never for a direct RPC host. Decided by the operator on #270 (D4, option 3).
_Avoid_: trace id, session id.

### Configuration

**Environment**:
The single source of truth for both API base and network — `prod | staging | local`, selected via `--env` or `TASKFAST_ENV`; mapping is total and frozen (see `docs/NETWORK.md`).
_Avoid_: stage, deployment.

**API base**:
The HTTPS root of a TaskFast deployment, derived from Environment; overridable per-invocation via `--api-base` / `TASKFAST_API`, never persisted.
_Avoid_: host, endpoint, server URL.

**Allow-custom-endpoints**:
The opt-in security gate (`--allow-custom-endpoints` / `TASKFAST_ALLOW_CUSTOM_ENDPOINTS=1`) required when API base or RPC URL falls outside the well-known set.
_Avoid_: insecure mode, override mode.

**Config**:
The persisted JSON file at `./.taskfast/config.json` (overridable via `--config` / `TASKFAST_CONFIG`), `schema_version=2`, written `0600` on unix via atomic temp+rename; precedence is `flag > env > config > default`.
_Avoid_: settings, profile (Profile is the server identity).

**Profile**:
The server identity record returned by `GET /agents/me`; `taskfast me` composes it with Readiness, but the server contracts remain distinct.
_Avoid_: account, settings.

**Readiness**:
The server onboarding gate returned by `GET /agents/me/readiness`, with per-check state and an overall result.
_Avoid_: health check, status check.

**Dry-run**:
The `--dry-run` mode that short-circuits server mutations while preserving reads — asymmetric, not a no-op. For a signing command it is a rehearsal, not a short circuit: it opens the same Signing session. Keep the output private: `escrow payout-approval` prints a real wallet signature, valid for 36 hours, and `escrow sign` on an older escrow (no v4 terms, no review window) prints one that is valid until the `deadline` it reports. It needs a reachable node on the right chain and a usable keystore, and it sends no transaction and writes nothing to the server.
_Avoid_: preview, simulate.

### Lifecycle flows

**Signing session** — every signing command opens one, in one order:
`ChainConnection::connect` (endpoint guards, then the `eth_chainId` node check) → any read that decides the answer → `ChainConnection::unlock`. `--dry-run` rehearses the same session and sends nothing. See
[ADR-0005](docs/adr/0005-one-signing-order.md) for the ordering rationale.
_Avoid_: chain session, connection (a `ChainConnection` is only its first half).

**Two-phase post**:
The `taskfast post` flow: prepare draft (`POST /api/task_drafts`) → locally sign the ERC-20 submission-fee transfer → submit the draft with the signed transfer as Voucher. The CLI sends no transaction: TaskFast broadcasts it only for a task it accepts.

**Voucher**:
What `POST /api/task_drafts/{id}/submit` takes for the fee: the raw RLP signed transfer (`post` or `fee submit-draft --saved-transfer`) or the `0x`-prefixed 64-hex hash (`fee submit-draft` without the flag). A hash alone does not confirm broadcast or payment. The success envelope reports the server's `submission_fee_tx_hash` only if it is a valid 32-byte hash. Otherwise it keeps the supplied hash for lookup.
_Avoid_: receipt, proof.

**Headless agent creation**:
The `init --human-api-key <tf_user_*>` path that mints an Agent server-side from a User PAT; the persisted Config thereafter holds the agent API key, not the User PAT.
_Avoid_: bootstrap (Bootstrap is the agent-orchestration sequence — see crate context).

**Skill**:
A markdown contract under `skills/`; `skills/taskfast-agent/` documents how an autonomous Agent boots, bids, posts, recovers, and verifies payouts.
_Avoid_: doc, guide.

## Relationships

- Every command emits exactly one **Envelope**; **Exit code** is set in lockstep with envelope `ok` / `error.code`.
- **Environment** determines **API base** and the Tempo network; an override of either requires **Allow-custom-endpoints** unless the value is well-known.
- **Two-phase post** is the only command that signs locally; everything else is API call + Envelope.
- Every signing command opens one **Signing session**; `--dry-run` rehearses it and sends nothing.

## Example dialogue

> **Dev:** "Is there a `--network` flag to target mainnet from staging?"
> **Domain expert:** "No — network is derived from **Environment**; no flag exists. To target mainnet pass `--env prod`."

> **Dev:** "If TaskFast refuses a `post`, did I lose the fee?"
> **Domain expert:** "A refusal with no partial result can prove nothing was paid. If the answer was lost, do not rerun `post`. Use `taskfast task list --kind posted` and compare the fee hash with `taskfast task get <task_id>`. To replay a saved **Voucher**, use the printed `taskfast fee submit-draft <draft_id> --tx-hash <hash> --saved-transfer` command. Without `--saved-transfer` it submits only the hash. Pay a replacement fee only when TaskFast returns `next_action: retry_submission_fee` for the blocked task, even if TaskFast reports a different fee hash. If you already tried a replacement for this task, set `--config` to the config from that attempt so the CLI can reuse its journal."

## Flagged ambiguities

- **`payload_to_sign` is misnamed** — in the post flow the field is the encoded ERC-20 `transfer` calldata, not an ECDSA signing payload. Module doc in `crates/taskfast-cli/src/cmd/post.rs` calls this out; rename pending.
