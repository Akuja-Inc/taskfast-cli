# Installation

Four supported channels. Pick the one that matches your platform + workflow.

## Shell installer (macOS / Linux)

Recommended for interactive setups. Downloads the latest pre-built binary from GitHub Releases.

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/Akuja-Inc/taskfast-cli/releases/latest/download/taskfast-cli-installer.sh | sh
```

The installer places `taskfast` on your `PATH` and prints the resolved path. Verify:

```bash
taskfast --version
```

## Cargo

Install from crates.io. Requires Rust `1.97+` on macOS or Linux.

```bash
cargo install taskfast-cli --locked
```

`--locked` pins transitive deps to the `Cargo.lock` shipped with the release — skip only if you need fresher patch-bumped deps.

## Homebrew (macOS + Linux)

```bash
brew install akuja-inc/taskfast/taskfast-cli
```

Tap auto-updates on each release via `cargo-dist`.

## Docker

Runtime image published to GHCR on every release:

```bash
docker run --rm ghcr.io/akuja-inc/taskfast-cli:latest --help
```

The image ships `taskfast` at `/usr/local/bin/taskfast` plus the `skills/taskfast-agent/` skill tree at `/opt/taskfast-skills`. Mount a `.taskfast` folder if you need to keep state. Export your API key as `TASKFAST_API_KEY` first.

The `.taskfast` folder must be yours, with mode 0700. The example sets that mode, also on a folder that already exists. `--user` runs the image as you, because its own user has uid 1000.

```bash
mkdir -p -m 700 .taskfast
chmod 700 .taskfast
docker run --rm --user "$(id -u):$(id -g)" -e TASKFAST_API_KEY \
  -v "$PWD/.taskfast:/state/.taskfast" -w /state \
  ghcr.io/akuja-inc/taskfast-cli:latest me
```

## Pre-built binaries

Every [GitHub release](https://github.com/Akuja-Inc/taskfast-cli/releases) attaches platform-specific archives (`taskfast-cli-x86_64-unknown-linux-gnu.tar.xz`, `taskfast-cli-aarch64-apple-darwin.tar.xz`, etc.) if you want to pin a specific version without a package manager.

## Build from source

```bash
git clone https://github.com/Akuja-Inc/taskfast-cli.git
cd taskfast-cli
cargo build -p taskfast-cli --release
./target/release/taskfast --help
```

MSRV is Rust `1.97` (pinned in `rust-toolchain.toml`). CI tests on stable + 1.97.

## Verify

```bash
taskfast --version
taskfast --help
```

Next: [Quickstart](Quickstart).
