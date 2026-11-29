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

### Git hooks (opt-in)

Run once after cloning to enable the same gates CI uses:

```bash
./.githooks/install.sh
```

- `pre-commit` runs `cargo fmt --check` (+ `gitleaks` and `typos` if installed).
- `commit-msg` enforces Conventional Commits on the subject line.
- `pre-push` runs `cargo clippy -D warnings`, `cargo test`, and `cargo doc -D warnings`.
- Set `TASKFAST_FULL_GATE=1` before `git push` to also run `cargo audit` +
  `cargo deny` locally (catches supply-chain fails before CI). Requires
  `cargo install cargo-audit cargo-deny`.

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

Releases are triggered by pushing a git tag of the form `taskfast-cli-vX.Y.Z`.
The tag push fires `.github/workflows/release.yml` (cargo-dist), which builds
artifacts, pushes the Homebrew formula, and creates the GitHub Release.

`cargo xtask bump <level>` keeps every version site of four independent version
lines in lockstep: the workspace version (`[workspace.package].version` and the
inline `taskfast-agent` dep ref), and for each of `taskfast-client`,
`taskfast-chains` and `taskfast-codegen` its own `[package].version` plus the
matching inline `[workspace.dependencies]` ref. It also rolls `## Unreleased` in
`CHANGELOG.md` and refreshes `Cargo.lock`.

**Permission:** Pushing `main` and the tag needs the `main` ruleset bypass (organization admin), the only bypass actor. Maintainers without it can still run the gated checks, but the atomic push will be rejected; ask an authorized operator to run the gated release.

### Option A — CI button (not recommended until it runs `verify-publish`)

The button commits, tags and pushes without `verify-publish`: it does not check the registry or dry-run the unpublished crates. Use Option B for every release, patch included, until the workflow runs `verify-publish`.

Actions tab → **Release bump (patch)** → **Run workflow** on `main`.
CI runs `cargo xtask bump patch`, commits `chore(release): vX.Y.Z`, tags
`taskfast-cli-vX.Y.Z`, and pushes via `RELEASE_PLZ_TOKEN`. The tag push triggers
cargo-dist. No local action required.

Prerequisites (one-time repo setup):

- **Secret `RELEASE_PLZ_TOKEN`** — Personal Access Token with
  `Contents: Read and write` on this repo (reused from the prior release-plz
  setup). Required instead of `GITHUB_TOKEN` because GitHub does not fire
  dependent workflows for pushes authenticated by `GITHUB_TOKEN` (anti-loop
  protection), so the release workflow would never trigger.
- **Branch protection on `main`** — the token owner (or bot account) must be
  permitted to push directly. Otherwise the CI commit will be rejected.

### Option B — local, gated (recommended for every release level)

```bash
cargo xtask release minor           # or: patch | major
#   needs a clean `main` equal to origin/main; bumps, commits, verifies, tags.
#   nothing is pushed.

git show --stat HEAD                # review the full diff: every manifest,
git show HEAD                       # Cargo.lock and CHANGELOG.md
```

`release` ends by printing the exact push for what it just made, pinned to the
release commit and the annotated tag object:

```bash
git push --atomic --no-follow-tags origin <release-commit-sha>:refs/heads/main \
  <tag-object-sha>:refs/tags/taskfast-cli-vX.Y.Z
```

Run that printed command, not a rebuilt one; a commit made after review is not
part of the verified release. `cargo xtask release <level> --push` does the same push itself. The atomic push
means a rejected `main` push never leaves the tag on the remote, and the explicit destinations stop `remote.origin.push` from redirecting `main`. A failed `release` never resets or restores anything; it prints what it wrote and safe undo steps for those paths only.

### Scope notes

- `taskfast-cli` + `taskfast-agent` version in lockstep via
  `version.workspace = true`. `xtask` also inherits, but `publish = false`.
- `taskfast-client`, `taskfast-chains` and `taskfast-codegen` version
  independently but are bumped by `cargo xtask bump` with every release; do not
  bump them by hand.
- The `taskfast-cli-v` prefix is a cargo-dist *Singular Announcement*: only the
  `taskfast-cli` binary is built and published, even though `taskfast-agent`'s
  Cargo version bumped in lockstep.

## Reporting bugs / requesting features

Use the issue templates in `.github/ISSUE_TEMPLATE/`. Security issues: see
[SECURITY.md](SECURITY.md) — **do not** open a public issue.
