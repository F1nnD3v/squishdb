#!/usr/bin/env sh
# Builds squishdb.wasm for the browser demo and the Node smoke test.
set -eu
cd "$(dirname "$0")/../.."
rustup target add wasm32-wasip1 >/dev/null
cargo build --lib --release --target wasm32-wasip1
cp target/wasm32-wasip1/release/squishdb.wasm demo/wasm/squishdb.wasm
ls -l demo/wasm/squishdb.wasm
