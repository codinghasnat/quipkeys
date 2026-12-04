#!/bin/sh
# Build the engine for the browser into site/tryitout/quipkeys.wasm.bin (gzipped;
# the page unpacks it). Run before deploying the site; the file isn't kept in git.
set -e
cd "$(dirname "$0")/.."
rustup target list --installed | grep -q wasm32-unknown-unknown || rustup target add wasm32-unknown-unknown
CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=true \
  cargo build --release --lib --target wasm32-unknown-unknown
gzip -9 -c target/wasm32-unknown-unknown/release/quipkeys.wasm > site/tryitout/quipkeys.wasm.bin
echo "built site/tryitout/quipkeys.wasm.bin ($(du -h site/tryitout/quipkeys.wasm.bin | cut -f1))"
