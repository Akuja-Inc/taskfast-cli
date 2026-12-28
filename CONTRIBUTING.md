# Contributing to `taskfast-cli`

Thanks for your interest. This document describes how to get a local dev loop
going, the style we enforce, and how to ship changes.

## Development loop

```bash
# Build all crates
cargo build --workspace --locked

# Run the CLI
cargo run -p taskfast-cli -- --help

# Full test suite
cargo test --workspace --locked

# Format + lints (must be clean before PR)
cargo fmt --all --check
cargo clippy --all-targets --all-features --workspace --locked -- -D warnings

# Regenerate the OpenAPI-derived client when spec changes
cargo xtask sync-spec
```

MSRV is **Rust 1.97** (pinned in `rust-toolchain.toml`). CI tests on stable and
`1.97`; do not use features newer than 1.97 without bumping `rust-version` in
`Cargo.toml`.

- Before review, run the macOS-sensitive tests (on a Mac or in CI), and compare resolved paths in any test that prints a path.
- Collect regression evidence with `cargo test --workspace --locked --no-fail-fast`, because Cargo otherwise stops at the first failed test binary.
- Set one `CARGO_TARGET_DIR` per worktree before the first build, for tests, gates and pushes, and use a private tempdir in tests: test binaries hold checkout paths.
- Put every path a filesystem test writes under a unique root outside any workspace, pass lookup helpers that root, and run once with a sentinel file and once with an in-tree `CARGO_TARGET_DIR`.
- Before you code a command that rewrites a user file, list what it must preserve (unknown fields, big integers, config version, newer writes) and write one test per rule.
- For each path a command creates or names, list its mode, reserved names, pending-directory parent, case folding and syncs; check local failures before a request that mints a one-time value, and test that zero requests are sent.
- Validate the original path input first, then resolve it, then touch the disk. When a refused path has two valid spellings (bare and `file:`), refuse both unconditionally, also while the file is missing.
- Check the exact path the writer uses, after its cleanup, only when the write will happen, and put a before-any-request check after every step that changes what the path means.
- Put staging, locks and atomic writes in the shared `state_store` and `safe_fs` helpers, in their own PR, not in a refactor or hint PR.
- For each string the CLI prints as advice, list its inputs in the plan and test a relative path, a space, a trailing slash and a non-UTF-8 path before the code.
- Run every printed recovery step by hand in a test repository, and build the message from a function that already has a test.
- Before you change a spec walker, write a fixture for each OpenAPI container, and check that the real spec still gives the `codegen.rs` hash of `main`, unless the change must alter it.

### Git hooks (opt-in)

Run once after cloning to enable the same gates CI uses:

```bash
./.githooks/install.sh
```

- `pre-commit` runs `cargo fmt --check` (+ `gitleaks` and `typos` if installed).
- `commit-msg` enforces Conventional Commits on the subject line.
- `pre-push` runs the clippy/test/doc gates for code changes and skips them for Markdown-only pushes.
- Before `cargo test` or a push, point `TMPDIR` at a mode-700 directory with no group- or world-writable, non-sticky ancestor. The pre-push hook substitutes `$HOME/.cache/taskfast-pre-push-tmp` or sticky `/tmp` when it can; direct `cargo test` has no hook-level fallback, and the state-store tests fail elsewhere.
- Set `TASKFAST_FULL_GATE=1` before `git push` to also run `cargo audit` +
  `cargo deny` locally (catches supply-chain fails before CI). Requires
  `cargo install cargo-audit cargo-deny`.
- Run `gh pr create` only after `git ls-remote origin <branch>` shows your commit, because a failed hook stops the push.

Bypass a hook with `--no-verify` (CI will still block).
`make ci` runs the standard gate; `make ci-full` adds audit + deny.

## Mutation testing

A green test suite proves the tests don't _complain_, not that they'd _catch a
regression_. [`cargo-mutants`](https://mutants.rs) mutates the source — flips
conditionals, drops `return`s, replaces constants — and re-runs the suite. A
mutant that's **caught** (some test fails) is good; one that **survives**
("missed") means no assertion exercised that change. It's the gap line coverage
can't show you.

```bash
cargo install cargo-mutants --locked   # one-time
make mutants                           # reads .cargo/mutants.toml
```

This is a **diagnostic, not a gate** — runs can take a while, so CI runs it
weekly + on demand (`.github/workflows/mutants.yml`), `continue-on-error`, with
results uploaded as the `mutants-out` artifact. It does not block PRs.

Scope lives in `.cargo/mutants.toml`. We start narrow on one high-value,
security-critical module — `crates/taskfast-cli/src/config.rs` — and widen
`examine_globs` as each module's suite strength is understood.

### Baseline (2026-06-19, cargo-mutants 27.1.0)

`config.rs`: **17 mutants → 10 caught, 5 missed, 2 unviable** (67% catch rate on
the 15 viable). The 5 survivors (see `mutants.out/missed.txt` after a run) point
at real gaps, not noise:

- The non-`NotFound` branch of `Config::load`'s read-error match — no test
  forces a read error other than a missing file (e.g. a permission-denied open).
- The `schema_version > CURRENT_SCHEMA_VERSION` comparison (3 mutants): the
  newer-version test asserts the file still loads, but the branch's only effect
  is a `tracing::warn!`, so flipping the comparison changes nothing observable.
- `Config::default_path()`'s return value is never asserted against
  `DEFAULT_CONFIG_PATH`.

Closing these (asserting `default_path()`, capturing the warn, exercising a
real IO error) is tracked as follow-up — kill the survivors before widening
scope to other modules.

## Commit style — Conventional Commits

Every commit on `main` must follow [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<scope>): <summary>

[optional body]

[optional footer(s)]
```

Allowed types: `feat`, `fix`, `docs`, `chore`, `refactor`, `perf`, `test`, `ci`,
`build`, `revert`. Scope is usually a crate name (`cli`, `agent`, `client`,
`chains`).

`cargo-dist` uses these commits to generate GitHub Release notes between tags —
non-conforming subjects read poorly there.

Breaking changes: append `!` after the type/scope (e.g. `feat(cli)!: ...`) or
include a `BREAKING CHANGE:` footer.

## PR checklist

- [ ] `cargo fmt --all --check` clean
- [ ] `cargo clippy --all-targets --all-features --workspace --locked -- -D warnings` clean
- [ ] `cargo test --workspace --locked` green
- [ ] New public items have rustdoc (workspace warns on `missing_docs`)
- [ ] Commits follow Conventional Commits
- [ ] `CHANGELOG.md`: add an entry under `## Unreleased` for user-visible changes (or apply the `no-changelog` label and say why)
- [ ] Before round 1, give the reviewer a scope line, name the pre-existing behaviors as out of scope and file them as issues; after round 3, stop and re-plan.
- [ ] List the open PRs that touch the same functions up front, and expect renames at merge.
- [ ] Compare with the remote head before a merge, and keep a fix on a bot branch as one cherry-pickable commit.

### Adding dependencies

CI runs `cargo machete` to catch unused workspace deps. Two cases to know:

- **Truly unused.** Remove it. If a macro re-exports it, keep but add to
  `[package.metadata.cargo-machete] ignored = ["..."]` in the offending
  `Cargo.toml` with a one-line reason.
- **Used only in generated code.** `taskfast-client` builds `$OUT_DIR/codegen.rs`
  from `spec/openapi.yaml` via `build.rs`. Machete scans source only, so deps
  that appear only in the generated file read as unused. Add them to the
  `[package.metadata.cargo-machete] ignored` list in `crates/taskfast-client/Cargo.toml`.

Run `cargo machete` locally (or set `TASKFAST_FULL_GATE=1` before `git push`) to
catch this before CI.

## Release flow (maintainers only)

A release is a `taskfast-cli-vX.Y.Z` tag on `main`. The tag push starts
`release.yml` (cargo-dist binaries, Homebrew, GitHub Release), `docker.yml` and
`publish-crates.yml` (crates.io).

`cargo xtask release <patch|minor|major>` is the one entry point. It needs a
clean checkout of `main` equal to `origin/main`, then:

1. bumps every version site and rolls `## Unreleased` in `CHANGELOG.md`
   (the workspace version with `taskfast-agent`, and `taskfast-client`,
   `taskfast-chains` and `taskfast-codegen` on their own lines) and refreshes
   `Cargo.lock`;
2. commits only those paths as `chore(release): vX.Y.Z`;
3. runs `verify-publish` on that commit: the crates.io index lookup and one
   `cargo publish --dry-run` of every unpublished crate together;
4. tags the verified commit.

Add `--push` to push `main` and the tag in one atomic push. Without it, review
`git show HEAD` and run the push command the tool prints (it pins the commit and
the tag object). A failed run never resets or restores anything: it prints what
it wrote and safe undo steps.

Two ways to run it:

- **CI:** Actions → **Release bump** → **Run workflow** on `main`, pick the level.
  Job `release` runs `cargo xtask release <level>` with no token and hands the
  verified commit SHA and annotated tag object ID to job `push` through a git
  bundle. Job `push` runs no Cargo and no repo code. It unpacks the artifact into
  its own empty directory (which must hold only `release.bundle`), imports the
  bundle into a fresh repository under `RUNNER_TEMP` with system and global git
  config off, and checks that `origin/main` is still the commit the run was dispatched for, that the commit is one commit on it, that the
  tag object points at it, and that it only edits release files. A short
  `python3 -I` verifier (never code from the bundle) parses every manifest and
  `Cargo.lock` as TOML: every release version site (the workspace version, each
  `taskfast-*` dependency pin, each crate's package version, each `taskfast-*` and
  `xtask` lock entry) must be exactly the requested bump of its old value, the rest
  of the parsed data must be identical, the tag must be `taskfast-cli-v<new
  version>`, and `CHANGELOG.md` must only gain a dated `## [<new version>]` heading
  right after `## Unreleased`. Only then does a separate final step, holding
  `RELEASE_MAIN_PUSH_TOKEN`, push exactly those two
  IDs. The job is bound to the `release-main` environment, which holds that token
  and runs only from `main`. If `main` moves while a run waits for approval, the gate
  refuses the stale commit and approving or retrying that run cannot fix it: reject it and
  dispatch a fresh run from the current `main`.
- **Local:** run the command yourself. Pushing needs the `main` ruleset bypass
  (organization admin); without it, ask an authorized operator to run the CI
  button.

Note that bare `vX.Y.Z` tags no longer publish crates, and a manual dispatch from `main` can only
verify (`dry_run=true` is required there, `recover=true` is optional), never upload. `publish-crates.yml` then runs on the tag. Job `verify` has no secrets and
re-runs `verify-publish --require-tag`. Job `upload` runs only for a
`taskfast-cli-v*` tag, in the `crates-io` environment, and publishes exactly the
pending crates with `cargo publish --locked --no-verify`.

**Recovery.** To resume a partly published release, dispatch the workflow on the
release tag with recovery on (the GitHub UI branch picker does not offer tags, so use
the CLI):

```bash
gh workflow run publish-crates.yml --ref taskfast-cli-vX.Y.Z -f recover=true
```

It verifies and uploads only the crates not yet on the registry. The rules for the
two inputs, in one place:

- On the release tag, `recover=true` resumes the upload. `dry_run` is not needed.
- On a branch such as `main`, `dry_run=true` is required (`recover` is optional): the
  run only verifies and uploads nothing. `recover=true` on its own fails, because it
  needs the release tag as its ref. A dry run with recovery goes green without
  packaging anything when every crate is already published.
- On an un-bumped commit a plain dry run fails by design, because every version is
  already published.

Runs are serialized per ref. `upload` re-checks the registry and the release tag right
before it publishes, and it stops (it does not skip and continue) if the pending list
changed since `verify` or the tag moved. So **Re-run failed jobs** after a partial upload
keeps failing: start a fresh dispatch on the tag with `recover=true`, which verifies and
uploads only what is still missing. The sparse index can lag an accepted upload, so after
a run stopped right after an upload wait a few minutes before that dispatch, or it can try
that crate again, be rejected as a duplicate, and stop before the remaining crates. GitHub replaces a
queued run in the same concurrency group with a newer one, so start a recovery only
when `gh run list --workflow publish-crates.yml` shows no other run for that tag
queued or running. `cargo xtask verify-publish [--recover]` runs the same check
locally but never uploads. `--github-output` is supported on Unix only.

**One-time repository setup (an operator does these in order).** The workflows
read two environment-only secrets, `CRATES_IO_PUBLISH_TOKEN` in `crates-io` and
`RELEASE_MAIN_PUSH_TOKEN` in `release-main`. Neither name exists at repository
level, so nothing outside those environments can resolve them. The order is:
tag protection, then the environments, then the credentials.

1. Settings → Rules → Rulesets → New tag ruleset `release-tags`: Enforcement
   Active, target `taskfast-cli-v*`, restrict creations, updates and deletions,
   bypass for organization admin (the same actor as the `main` ruleset).
2. Check the tags that already match, read-only, and investigate any you did not
   create before going on:

   ```bash
   git ls-remote --tags https://github.com/Akuja-Inc/taskfast-cli 'refs/tags/taskfast-cli-v*'
   ```

3. Settings → Environments → New environment `crates-io`. Under Deployment
   branches and tags choose Selected branches and tags, add a rule with ref type
   Tag and pattern `taskfast-cli-v*`, and add no branch rules or reviewers.
4. Settings → Environments → New environment `release-main`. Add one deployment
   rule, ref type Branch and pattern `main`, add **required reviewers**, and turn on **Prevent administrators from bypassing** (disable
   administrator bypass) so an administrator outside the reviewer list cannot skip the approval: the release
   maintainers who may authorize a release. Anyone who can dispatch the workflow can
   start it, so this approval is the only check on who may release; the job then uses
   a token with bypass rights the dispatcher may not have.
5. crates.io → Account Settings → API Tokens → New Token: name
   `taskfast-cli-gha-publish`, scope publish-update only, crate pattern
   `taskfast-*`, with an expiry. The crates.io account that owns the token needs a
   verified email address, or every upload fails with HTTP 400 even though the dry run
   passes. In `crates-io`, add the environment secret
   `CRATES_IO_PUBLISH_TOKEN` with that token.
6. In `release-main`, add the environment secret `RELEASE_MAIN_PUSH_TOKEN`: a
   fine-grained PAT with `Contents: Read and write`, owned by an actor that may
   push `main` and the release tag.
7. At cutover, first finish any publish still running on the old workflow (a bare
   `vX.Y.Z` tag or an earlier release whose crates are only partly on crates.io), because a
   retry of a pre-cutover release uses the old workflow and its repository secret. Only then delete the repository-level secrets `CARGO_REGISTRY_TOKEN` and
   `RELEASE_PLZ_TOKEN` (Settings → Secrets and variables → Actions), and revoke
   the old crates.io token (API Tokens → Revoke).

Before cutover, run one token-free dry run that uses the new workflow. `cargo xtask release`
cannot do this before merge (it needs local `main` equal to `origin/main`, so its commit would
carry the old workflow). Instead, on a temporary branch that contains this PR, run
`cargo xtask bump patch`, commit the result, push the branch, and dispatch `publish-crates` on
that branch with `dry_run=true`. Confirm in the `verify` log that Cargo packages and builds the
siblings together (one multi-crate `cargo publish --dry-run`, not a no-op recovery) and that the
run used the new `verify` job. This repository's tests replace Cargo with a recorder and cannot
prove it. Delete the branch afterwards.

Do steps 1 to 6 before the first release, and before merging the change that
wires the workflows. Until step 6 the CI button cannot push (its `push` job fails
with a clear message); until step 5 the crates.io upload fails closed. A local
`cargo xtask release --push` still pushes a tag that starts the binary builds,
so do not run it before step 5 either.

The workflow tests in `xtask/tests/workflows.rs` that run shell blocks are
Unix-only and need `bash`, `jq`, `git` and `python3` 3.11 or newer on `PATH`.

## Reporting bugs / requesting features

Use the issue templates in `.github/ISSUE_TEMPLATE/`. Security issues: see
[SECURITY.md](SECURITY.md) — **do not** open a public issue.
