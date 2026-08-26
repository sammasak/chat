# Chat egui rewrite — design

Date: 2026-07-24

## Goal

Build an **egui/eframe** static-WASM alternative to the current vanilla-JS
BitNet chat, deployed alongside it at **`sammasak.github.io/chat/egui/`** so
both stay live.

## Decision: native bitnet crate + gloo-worker

The existing app runs inference in a JS Web Worker (`worker.js`) driving the
`bitnet_wasm.js` wasm-bindgen facade. The egui version **drops the JS boundary**:
a Rust `gloo-worker` links the `bitnet-*` crates directly and runs the generate
loop, streaming decoded tokens back to the eframe UI over gloo-worker messages.

Rationale: eliminates the JS/wasm serialization seam and the hand-written
`worker.js` protocol; inference stays off the UI thread (required — token
generation is CPU-heavy and would jank egui's immediate-mode loop). GitHub Pages
cannot set COOP/COEP headers, so `gloo-worker` (message-passing, no
`SharedArrayBuffer`) is the correct offloading mechanism — not shared-memory
threads.

## Architecture

New crate(s) under `chat/egui-app/`:
- Bin `app` (eframe UI, `wasm32-unknown-unknown`).
- Worker `[[bin]] worker` implementing a `gloo_worker::Worker` (Trunk auto-emits
  its JS glue via a second build artifact / `data-trunk rel="rust"` with
  `data-bin`).

Worker responsibilities (mirrors current `worker.js` semantics in Rust):
- On `Load { manifest_base }`: fetch `manifest.json`, parallel-fetch model chunks
  into one `Vec<u8>` (reuse the 6-way chunked fetch pattern), parse GGUF via
  `bitnet-format`, build `bitnet-model` model + `bitnet-tokenizer`, create the
  chat session. Emit `Progress { loaded, total }` then `Ready { context_length }`.
- On `Reset { system }`: reset the session KV-cache with the system prompt.
- On `Chat { id, text, max_tokens, sampling }`: apply chat template, prefill,
  generate token-by-token, emit `Token { id, piece }` per step, then
  `Done { id, full_text, metrics }`. Turns serialized (one at a time) to keep the
  KV-cache coherent, matching current behaviour.

UI (`eframe::App`):
- `ScrollArea::vertical().stick_to_bottom(true)` transcript of user/assistant
  turns; `TextEdit` input + send button.
- Model load progress bar (from `Progress`).
- Streaming: worker `Token` messages accumulate into the in-flight assistant
  message; `ctx.request_repaint()` on each. No `.await` inside `update()`.
- Sampling controls (temperature/topK/topP/repeat penalty) mapped to
  `Sampling` message.

Model weights: reuse the existing chunked manifest at
`https://sammasak.github.io/playground/bitnet/model/` (default `manifest_base`),
same source the current chat uses. No re-hosting.

## Reuse map

- `bitnet-format` / `bitnet-model` / `bitnet-tokenizer` / `bitnet-runtime`:
  linked directly (same crates the existing `bitnet-wasm` facade wraps — already
  wasm-compatible). The generate-loop blueprint is taken from
  `bitnet-wasm/src/lib.rs::chat_send_stream`.
- Dropped: `worker.js`, `app.js`, `bitnet_wasm.js` boundary, `style.css`
  (egui owns styling). The existing static chat stays untouched at `/chat/`.

## Toolchain & deploy

New `flake.nix` for the crate: `rust-bin.stable` + `wasm32-unknown-unknown`,
`trunk`, `wasm-bindgen-cli`, `binaryen`. Build:
`trunk build --release --public-url /chat/egui/`.

The `chat` repo deploys static files committed at root. Commit the egui build
output into `chat/egui/` so Pages serves:
- `sammasak.github.io/chat/` — existing vanilla chat (unchanged)
- `sammasak.github.io/chat/egui/` — new egui app

Add a build step / documented command; `.nojekyll` already present at repo root.

## Risks / verification

- Bundle size: eframe wasm (~2–5 MB) + model download (~850 MB). Loading screen
  covers first paint; model progress bar already planned.
- wasm-compat: confirm no `std::thread`/`rayon`/`std::fs` in the bitnet crates
  on the wasm path (facade already ships to wasm, so expected clean; verify).
- gloo-worker + Trunk two-binary setup is the trickiest bit; validate a
  round-trip echo worker before wiring inference.
- Verification: `trunk build --release` output; local `trunk serve` load +
  one generated reply; post-deploy fetch of `/chat/egui/` returns 200 and the
  worker + model load.
