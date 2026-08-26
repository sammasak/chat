#!/usr/bin/env bash
# Build the egui BitNet chat to a static bundle (run inside `nix develop`).
# Publishes into ../egui so GitHub Pages serves it at sammasak.github.io/chat/egui/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=dist
rm -rf "$OUT"
mkdir -p "$OUT"

cargo build --release --target wasm32-unknown-unknown

wasm-bindgen target/wasm32-unknown-unknown/release/chat_egui.wasm \
  --out-dir "$OUT" --out-name app --target web --no-typescript

# rustc 1.97 emits post-MVP wasm features; wasm-opt must accept them.
wasm-opt -Oz \
  --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int \
  --enable-mutable-globals --enable-reference-types --enable-multivalue \
  "$OUT/app_bg.wasm" -o "$OUT/app_bg.wasm"

cp index.html worker.js "$OUT/"
touch "$OUT/.nojekyll"

# Publish into the repo's /egui dir (chat repo deploys committed static files).
PUB=../egui
rm -rf "$PUB"
mkdir -p "$PUB"
cp "$OUT"/app.js "$OUT"/app_bg.wasm "$OUT"/index.html "$OUT"/worker.js "$OUT"/.nojekyll "$PUB"/

echo "built -> $OUT and published -> $PUB ($(du -h "$OUT/app_bg.wasm" | cut -f1) wasm)"
