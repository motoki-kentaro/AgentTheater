#!/usr/bin/env bash
# Builds and starts theater-core with the given arguments, in the directory of the caller.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"
(cd "$root" && cargo build --release --locked -p theater-core)
target="${CARGO_TARGET_DIR:-target}"
[[ $target == /* ]] || target="$root/$target"
exec "$target/release/theater-core" "$@"
