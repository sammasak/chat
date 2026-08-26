# BitNet-rs in-browser chat

A tiny ChatGPT-style demo that runs Microsoft's **BitNet b1.58 2B-4T** model **100% in your browser**
via WebAssembly (`bitnet-rs`) — zero server, zero third-party. Streams responses token-by-token and
shows live metrics (time-to-first-token, tokens/second, context usage).

Live: https://sammasak.github.io/chat/

Static site (no build). `?mock=1` runs a deterministic mock for e2e without downloading the model.

## Running the e2e test

```bash
python3 -m http.server 4400 &
CHAT_URL="http://localhost:4400/?mock=1" node e2e.mjs
```

Runs in mock mode (no model download) and checks config controls, readiness, token streaming, and metrics.
