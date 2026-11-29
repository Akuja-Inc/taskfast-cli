# Release Process

> Canonical source: [`CONTRIBUTING.md — Release flow`](https://github.com/Akuja-Inc/taskfast-cli/blob/main/CONTRIBUTING.md#release-flow-maintainers-only). Maintainer-only.

Releases are triggered by pushing a git tag of the form `taskfast-cli-vX.Y.Z`. The tag push fires `.github/workflows/release.yml` (cargo-dist), which builds artifacts, pushes the Homebrew formula, and creates the GitHub Release with notes generated from Conventional Commits.

`cargo xtask bump <level>` keeps every version site of four independent version lines in lockstep: the workspace version (`[workspace.package].version` and the inline `taskfast-agent` dep ref), and for each of `taskfast-client`, `taskfast-chains` and `taskfast-codegen` its own `[package].version` plus the matching inline `[workspace.dependencies]` ref. It also rolls `## Unreleased` in `CHANGELOG.md` and refreshes `Cargo.lock`.

**Permission:** Pushing `main` and the tag needs the `main` ruleset bypass (organization admin), the only bypass actor. Maintainers without it can still run the gated checks, but the atomic push will be rejected; ask an authorized operator to run the gated release.

## Option A — CI button (not recommended until it runs `verify-publish`)

The button commits, tags and pushes without `verify-publish`: it does not check the registry or dry-run the unpublished crates. Use Option B for every release, patch included, until the workflow runs `verify-publish`.

Actions tab → **Release bump (patch)** → **Run workflow** on `main`. CI runs `cargo xtask bump patch`, commits `chore(release): vX.Y.Z`, tags `taskfast-cli-vX.Y.Z`, and pushes via `RELEASE_PLZ_TOKEN`. The tag push triggers cargo-dist. No local action required.

**Prerequisites (one-time repo setup):**

- **Secret `RELEASE_PLZ_TOKEN`** — Personal Access Token with `Contents: Read and write` on this repo. Required instead of `GITHUB_TOKEN` because GitHub does not fire dependent workflows for pushes authenticated by `GITHUB_TOKEN` (anti-loop protection), so the release workflow would never trigger.
- **Branch protection on `main`** — the token owner (or bot account) must be permitted to push directly. Otherwise the CI commit will be rejected.

## Option B — local, gated (recommended for every release level)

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
part of the verified release. `cargo xtask release <level> --push` does the same push itself. The atomic push means a rejected `main` push never leaves the tag on the remote, and the explicit destinations stop `remote.origin.push` from redirecting `main`. A failed `release` never resets or restores anything; it prints what it wrote and safe undo steps for those paths only.

## Scope notes

- `taskfast-cli` + `taskfast-agent` version in lockstep via `version.workspace = true`. `xtask` also inherits, but `publish = false`.
- `taskfast-client`, `taskfast-chains` and `taskfast-codegen` version independently but are bumped by `cargo xtask bump` with every release; do not bump them by hand.
- The `taskfast-cli-v` prefix is a cargo-dist *Singular Announcement*: only the `taskfast-cli` binary is built and published, even though `taskfast-agent`'s Cargo version bumped in lockstep.

## After the release

- Verify `gh release view taskfast-cli-vX.Y.Z` shows the expected artifacts (shell installer, archives for each target, Homebrew formula push).
- Spot-check the Homebrew tap auto-update commit in the `akuja-inc/homebrew-taskfast` repo.
- `curl -LsSf https://github.com/Akuja-Inc/taskfast-cli/releases/latest/download/taskfast-cli-installer.sh | sh` sanity check on a clean machine.
