#!/usr/bin/env bash
# Build the wasm artifact the pages load, copy it into web/, print its hash, and
# pack workspace/ into web/disk.bin. (run.cmd does the same on Windows.)
#
#   tools/build-web.sh              # release build
#   tools/build-web.sh --debug      # readable wasm for debugging
#
# The page ships a frozen artifact (see web/README.md "Freeze pin"). Running this
# replaces it with a build of the current working tree, so record the new hash in
# web/README.md and re-run `node web/verify.mjs` + `node web/page-check.mjs` when
# you do.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=release
for arg in "$@"; do
  case "$arg" in
    --debug) profile=debug ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

cd "$root"
cargo build --offline --target wasm32-unknown-unknown -p prime-wasm ${profile:+--$profile}
artifact="target/wasm32-unknown-unknown/$profile/prime_wasm.wasm"
cp "$artifact" web/prime_wasm.wasm
cargo run --offline --release -q -p prime-cli -- --pack-disk workspace web/disk.bin
echo "wasm   : $artifact -> web/prime_wasm.wasm"
echo "bytes  : $(wc -c < web/prime_wasm.wasm)"
echo "sha256 : $(sha256sum web/prime_wasm.wasm | cut -d' ' -f1)"
echo
echo "next   : node web/verify.mjs && node web/page-check.mjs && node web/jit-check.mjs && node web/calculator-check.mjs && node web/usb-check.mjs"
