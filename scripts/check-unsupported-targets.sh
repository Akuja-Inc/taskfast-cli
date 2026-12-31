#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

expected='error: taskfast-cli supports macOS and Linux only
error: could not compile `taskfast-cli` (lib) due to 1 previous error'
failed=0

for target in x86_64-pc-windows-msvc x86_64-unknown-freebsd; do
  if output=$(cargo check -p taskfast-cli --bin taskfast --locked --color never --target "$target" 2>&1); then
    echo "::error::$target: cargo check passed, expected the platform error"
    failed=1
  elif [[ "$(grep '^error' <<<"$output")" != "$expected" ]]; then
    echo "::error::$target: expected only the platform error, got:"
    grep -A6 '^error' <<<"$output" | head -20
    failed=1
  else
    echo "ok: $target stops with only the platform error"
  fi
done

exit "$failed"
