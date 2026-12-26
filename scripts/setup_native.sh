#!/usr/bin/env bash
# Link the verified native libraries into native/lib. Nothing is downloaded or installed.
# Usage: setup_native.sh DIR, where DIR holds the libraries of sherpa-onnx-core 2.0.4.
set -euo pipefail
cd "$(dirname "$0")/.."
src="$(realpath -e "${1:?usage: setup_native.sh DIR}")"
(cd "$src" && sha256sum -c -) <<'SUMS'
4b3607aebd1784b26b6f9b20e4bd974c7ab8287043e4d095cb7d2cb40b5e566e  libonnxruntime.so
b39629eda4ebcac8d952a928a2ef36d0b23d519a1b31cbdba1f87776602bfba7  libsherpa-onnx-c-api.so
SUMS
mkdir -p native/lib
ln -sfn "$src/libonnxruntime.so" "$src/libsherpa-onnx-c-api.so" native/lib/
echo "native/lib -> $src"
