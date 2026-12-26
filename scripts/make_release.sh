#!/usr/bin/env bash
# Builds the binary archive and its checksum into dist/. Run scripts/setup_native.sh first.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' crates/theater-core/Cargo.toml)"
name="AgentTheater-v$version-linux-x86_64"
libs=(libsherpa-onnx-c-api.so libonnxruntime.so)
fail() { echo "make_release: $*" >&2; exit 1; }

# The libraries must be the ones the notices in licenses/ describe.
grep -E '^[0-9a-f]{64}  ' scripts/setup_native.sh | (cd native/lib && sha256sum -c -)
python3 scripts/rust_licenses.py --check
cmp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" licenses/rust-std.html

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
# No symbols and no paths of this machine. DT_RPATH instead of DT_RUNPATH, so that
# LD_LIBRARY_PATH cannot put another library before the ones in the archive.
export CARGO_TARGET_DIR="$work/target" CARGO_PROFILE_RELEASE_STRIP=symbols
export RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src=/cargo --remap-path-prefix=$root=/src -C link-arg=-Wl,--disable-new-dtags"
cargo build --release --locked -p theater-core -p audio-worker

stage="$work/$name"
mkdir -p "$stage"
for f in theater-core audio-worker; do
  install -m 755 "$CARGO_TARGET_DIR/release/$f" "$stage/"
  if grep -aqF -e "$HOME" -e "$root" -e "$work" "$stage/$f"; then fail "$f contains a path of this machine"; fi
done
readelf -d "$stage/audio-worker" | grep -qF '(RPATH)' || fail "audio-worker has no RPATH"
for f in "${libs[@]}"; do install -m 644 "native/lib/$f" "$stage/"; done
install -m 644 config.example.toml README.md LICENSE THIRD_PARTY_NOTICES.md "$stage/"
cp -r licenses docs "$stage/"
find "$stage" -type d -exec chmod 755 {} +
find "$stage/licenses" "$stage/docs" -type f -exec chmod 644 {} +

mkdir -p dist
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner -cf - "$name" | gzip -9n > "dist/$name.tar.gz"
(cd dist && sha256sum "$name.tar.gz" | tee "$name.tar.gz.sha256")
