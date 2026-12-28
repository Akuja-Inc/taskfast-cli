# TaskFast CLI — working rules

This is a thin orchestrator over the taskfast API. The server is the source of
truth; the CLI never computes or hardcodes values the server owns. Its one
unique job is signing safety: the poster's passkey lives here because v2 is
non-custodial.

Every rule below is enforced by `cargo test --workspace` unless it is a
judgment call; run that before you push.

## Deliberate client-side exceptions (do not "fix")

The CLI deliberately distrusts these server-owned fields; each is a
refuse-to-sign/refuse-to-send guard:

- Fee-token allowlist (`crates/taskfast-chains/src/tempo/mod.rs`) — a
  compromised server must not steer the fee `transfer` to an arbitrary ERC-20.
- R2 host pin (`check_upload_url` in `crates/taskfast-cli/src/cmd/artifact.rs`)
  — presigned PUTs must target `https://*.r2.cloudflarestorage.com` (gh#193);
  only `--allow-custom-endpoints` lifts it.
- v4 escrow id check and 60 s open-deadline margin
  (`crates/taskfast-cli/src/cmd/escrow_v4.rs`) — recompute the escrow id before
  committing funds; never buy a transaction that must miss its deadline.
- Payout-approval lifetime 36 h (`crates/taskfast-cli/src/cmd/escrow.rs`) —
  midpoint of the server's 24-48 h window.
- Upload complete budget 240 s (`crates/taskfast-client/src/client.rs`) — exit
  code 11 means POST submit was never sent; the same submit can run again.
- Env→network mapping (`crates/taskfast-cli/src/lib.rs`), `taskRef` derivation
  (`cmd/bond.rs`), webhook `--default-events` list (`cmd/webhook.rs`) —
  transitional client-side conveniences.

## Public API stability (cargo-semver-checks gates the PR)

- New behavior goes in a new module or command. Never add a field to a public
  `*Args` struct or change a public enum's payload.
- A new contract function goes in its own `sol!` block; adding to an existing
  block grows its public `*Calls` enum.
- A breaking change needs a version bump, which only `cargo xtask release`
  makes. New public API in `taskfast-client` must bump its version or the
  crates.io publish fails after the tag.

## Tests

- Red-Green-Refactor. A rule test names the rule it checks; start from a
  passing example, then break one precondition at a time.
- Results and request counts need a real socket; exact waits need a
  paused clock with no socket; a test that pauses the clock over a real socket
  must hold the clock during the I/O (`hold_clock`).
- A mock matches the method, path, query, body and headers the rule requires,
  and the test asserts no unexpected request was received.
- A step that moves money: record what the error says when the send may have
  landed, keep the hash in the error, keep send-time checks inside the wallet
  lock, never confirm success from chain state alone.

## Repo facts

- Never hand-edit `spec/openapi.yaml`; re-vendor with `scripts/vendor-spec.sh`.
- A PR touching `crates/**` or `spec/**` needs a CHANGELOG.md entry under
  `## Unreleased` (or the `no-changelog` label).
- `knowledge "<question>"` is for facts outside this checkout (server
  contract, coordinator docs); cite passage id, repo, path, commit. HEAD wins
  over an older passage.
