# Release Process

> Canonical source: [`CONTRIBUTING.md — Release flow`](https://github.com/Akuja-Inc/taskfast-cli/blob/main/CONTRIBUTING.md#release-flow-maintainers-only). Maintainer-only.

Run `cargo xtask release <patch|minor|major> --push` (or the **Release bump** workflow) from a clean `main`. The tag push starts the binary release, the Docker image and the crates.io publish. Recovery of a partly published release, the permissions and the one-time setup are in CONTRIBUTING.

## After the release

- Verify `gh release view taskfast-cli-vX.Y.Z` shows the expected artifacts (shell installer and an archive for each target).
- Verify the Homebrew formula push separately: it goes to the `Akuja-Inc/homebrew-taskfast` repository, not this one.
- Verify the crates on crates.io show the new version.
