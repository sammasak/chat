// BitNet chat Web Worker (ES module worker).
//
// Runs the CPU-bound BitNet I2_S model fully off the main thread. All model I/O
// is same-origin: the model GGUF lives at `manifestBase` (passed in the `load`
// message), so we fetch the manifest + chunks directly (no CORS), concatenate
// them into ONE preallocated Uint8Array, and hand that to the wasm `BitnetModel`
// constructor.
//
// STATEFUL CACHE: this worker drives the model's persistent KV cache. On
// `chat_reset` it prefills the system prompt ONCE; on each `chat` it appends
// ONLY the new user turn (prior turns stay in the cache). Turns are strictly
// serialized (order matters for a stateful cache), so requests queue and drain
// one at a time.
//
// Protocol (main -> worker):
//   { type:'load', manifestBase, wasmUrl, wasmBindingsUrl }
//   { type:'chat_reset', system }
//   { type:'chat', id, text, maxTokens,
//     sampling:{ temperature, topK, topP, repeatPenalty, seed } }
//
// Protocol (worker -> main):
//   { type:'progress', loaded, total }
//   { type:'ready', contextLength }
//   { type:'reset_done', system }                     // cache reset applied
//   { type:'token', id, piece }                       // per generated token
//   { type:'done', id, fullText,
//     metrics:{ promptTokens, prefillMs, genTokens, decodeMs, totalMs } }
//   { type:'error', id?, message }

// Default model base — same-origin with our GitHub Pages site, so no CORS. The
// main thread overrides this via the `load` message's `manifestBase` (model
// selector), but we keep a sane default so a bare `{type:'load'}` still works.
const DEFAULT_MANIFEST_BASE =
  'https://sammasak.github.io/playground/bitnet/model/';

// MOCK MODE: when the worker is loaded with ?mock=1 (or self.__CHAT_MOCK) we do
// NOT fetch the model. `ready` fires immediately, `chat_reset` is a no-op, and
// each `chat` streams a fixed canned response word-by-word with fake-but-
// plausible metrics. This lets Playwright exercise the whole UI (streaming +
// metrics + reset-on-config-change) deterministically.
const MOCK =
  self.__CHAT_MOCK === true ||
  /(?:\?|&)mock=1(?:&|$)/.test(self.location.search);

// GitHub's CDN throttles per connection, so several parallel streams download the
// model far faster than one at a time. Bounded so in-flight chunks plus the single
// preallocated output stay well under the tab's memory ceiling.
const FETCH_CONCURRENCY = 6;

let model = null; // BitnetModel instance once ready
let loading = false;
let ready = false;
let contextLength = 0;

// Persistent-cache bookkeeping. `chatStarted` flips true after the first
// chat_reset so we can tell whether a session exists.
let chatStarted = false;

// Serialized turn queue. Each job is either a reset or a chat turn; they drain
// in strict order so the stateful cache stays consistent.
const jobQueue = [];
let working = false;

self.onmessage = async (e) => {
  const msg = e.data || {};
  try {
    if (msg.type === 'load') {
      await handleLoad(msg);
    } else if (msg.type === 'chat_reset') {
      jobQueue.push({ kind: 'reset', system: msg.system || '' });
      drainQueue();
    } else if (msg.type === 'chat') {
      jobQueue.push({
        kind: 'chat',
        id: msg.id,
        text: msg.text,
        maxTokens: msg.maxTokens,
        sampling: msg.sampling || {},
      });
      drainQueue();
    }
  } catch (err) {
    postError(err, msg && msg.id);
  }
};

async function handleLoad(msg) {
  if (loading || ready) return; // idempotent

  const manifestBase = msg.manifestBase || DEFAULT_MANIFEST_BASE;

  if (MOCK) {
    // Skip the model entirely. Report a plausible context length.
    contextLength = 4096;
    ready = true;
    self.postMessage({ type: 'ready', contextLength });
    drainQueue();
    return;
  }

  loading = true;
  try {
    // 1. Fetch the manifest describing chunk names, per-chunk sizes and total bytes.
    const manResp = await fetch(manifestBase + 'manifest.json');
    if (!manResp.ok) {
      throw new Error(`failed to fetch manifest.json: HTTP ${manResp.status}`);
    }
    const manifest = await manResp.json();
    const chunks = Array.isArray(manifest.chunks) ? manifest.chunks : [];
    const sizes = Array.isArray(manifest.sizes) ? manifest.sizes : null;
    const totalBytes = Number(manifest.bytes) || 0;
    if (chunks.length === 0) {
      throw new Error('manifest has no chunks (model not published yet)');
    }
    const urls = chunks.map((c) => manifestBase + c);

    // 2. Fetch all chunks in parallel straight into one preallocated buffer.
    let bytes = await fetchAndConcat(urls, totalBytes, sizes);

    // 3. Init the wasm-bindgen glue, then construct the model from the bytes.
    const wasmModule = await import(msg.wasmBindingsUrl);
    await wasmModule.default(msg.wasmUrl);
    model = new wasmModule.BitnetModel(bytes);
    // Drop the reference so the GC can reclaim it now the wasm owns the data.
    bytes = null;

    contextLength = model.context_length();
    ready = true;
    loading = false;
    self.postMessage({ type: 'ready', contextLength });
    drainQueue();
  } catch (err) {
    loading = false;
    postError(err);
  }
}

// Fetch all chunk URLs IN PARALLEL, copying each straight into ONE preallocated
// output Uint8Array at its correct offset (offsets derived from per-chunk `sizes`).
// We only ever hold a few in-flight chunks plus the single output — never a second
// full copy — so we don't OOM the tab. Falls back to sequential if sizes are absent.
async function fetchAndConcat(urls, knownTotal, sizes) {
  const haveSizes = Array.isArray(sizes) && sizes.length === urls.length;
  const total =
    knownTotal > 0 ? knownTotal : haveSizes ? sizes.reduce((a, b) => a + b, 0) : 0;

  if (!haveSizes || total === 0) {
    return fetchSequential(urls, total);
  }

  const out = new Uint8Array(total);
  const offsets = [];
  let acc = 0;
  for (const s of sizes) {
    offsets.push(acc);
    acc += s;
  }

  let loaded = 0;
  let next = 0;
  const lane = async () => {
    while (next < urls.length) {
      const i = next++;
      const resp = await fetch(urls[i]);
      if (!resp.ok) {
        throw new Error(`failed to fetch ${urls[i]}: HTTP ${resp.status}`);
      }
      let chunk = new Uint8Array(await resp.arrayBuffer());
      out.set(chunk, offsets[i]);
      loaded += chunk.byteLength;
      chunk = null; // drop immediately
      self.postMessage({ type: 'progress', loaded, total });
    }
  };

  const lanes = Math.min(FETCH_CONCURRENCY, urls.length);
  await Promise.all(Array.from({ length: lanes }, lane));
  return out;
}

// Sequential fallback for when per-chunk sizes are unknown (parallel writes need
// offsets). Preallocates the output when the total is known.
async function fetchSequential(urls, knownTotal) {
  let out = knownTotal > 0 ? new Uint8Array(knownTotal) : null;
  let dynamic = out ? null : [];
  let offset = 0;
  let loaded = 0;

  for (const url of urls) {
    const resp = await fetch(url);
    if (!resp.ok) {
      throw new Error(`failed to fetch ${url}: HTTP ${resp.status}`);
    }
    let chunk = new Uint8Array(await resp.arrayBuffer());
    if (out) out.set(chunk, offset);
    else dynamic.push(chunk);
    offset += chunk.byteLength;
    loaded += chunk.byteLength;
    chunk = null;
    self.postMessage({
      type: 'progress',
      loaded,
      total: knownTotal > 0 ? knownTotal : loaded,
    });
  }

  if (out) return out;

  out = new Uint8Array(offset);
  let o = 0;
  for (let i = 0; i < dynamic.length; i++) {
    out.set(dynamic[i], o);
    o += dynamic[i].byteLength;
    dynamic[i] = null;
  }
  dynamic = null;
  return out;
}

function drainQueue() {
  if (working || !ready || jobQueue.length === 0) return;
  working = true;
  const job = jobQueue.shift();

  // wasm calls are blocking, so wrap in a microtask: `working` stays observable
  // and errors surface through postError instead of crashing the worker.
  Promise.resolve()
    .then(() => runJob(job))
    .catch((err) => postError(err, job.kind === 'chat' ? job.id : undefined))
    .finally(() => {
      working = false;
      drainQueue();
    });
}

function runJob(job) {
  if (job.kind === 'reset') {
    return runReset(job);
  }
  return MOCK ? runMockChat(job) : runChat(job);
}

// Reset the persistent conversation: prefill (lazily) the system prompt ONCE.
// Everything the model remembers is discarded; the next chat turn starts fresh.
function runReset(job) {
  if (MOCK) {
    resetMockTurns();
  } else {
    model.chat_reset(job.system);
  }
  chatStarted = true;
  self.postMessage({ type: 'reset_done', system: job.system });
}

function runChat(job) {
  // If no session was ever started, create one implicitly with an empty system
  // prompt so a bare `chat` still works (mirrors the wasm's own fallback).
  if (!chatStarted) {
    model.chat_reset('');
    chatStarted = true;
  }

  const s = job.sampling;
  // Sampling applies to THIS (and subsequent) chat_send_stream calls and persists
  // across chat_reset. Only the system prompt is baked into the KV cache — sampling
  // is not — so changing sampling does NOT require a reset for correctness. (The
  // main thread nonetheless resets on a sampling change to keep the *visible*
  // conversation on one consistent config; that's a UX choice, not a requirement.)
  model.set_sampling(
    Number(s.temperature),
    Number(s.topK),
    Number(s.topP),
    Number(s.repeatPenalty),
    BigInt(s.seed)
  );

  const t0 = performance.now();
  // For a cached turn, the "prompt" cost is just the NEW turn's tokens — prior
  // turns are already in the cache and not re-processed.
  const promptTokens = model.count_tokens(job.text);

  // Prefill (of just this turn) completes before the FIRST on_token fires, so the
  // timestamp of token #1 marks the end of prefill (TTFT). For turn 2+ this prefill
  // is only the short new turn, so TTFT drops sharply — that's the cache benefit.
  let firstTokenAt = 0;
  let genTokens = 0;
  const onToken = (piece) => {
    if (genTokens === 0) firstTokenAt = performance.now();
    genTokens++;
    self.postMessage({ type: 'token', id: job.id, piece });
  };

  const fullText = model.chat_send_stream(job.text, job.maxTokens, onToken);
  const tEnd = performance.now();

  // If no token was produced, treat the whole span as prefill.
  const prefillMs = (firstTokenAt || tEnd) - t0;
  const decodeMs = firstTokenAt ? tEnd - firstTokenAt : 0;

  self.postMessage({
    type: 'done',
    id: job.id,
    fullText,
    metrics: {
      promptTokens,
      prefillMs,
      genTokens,
      decodeMs,
      totalMs: tEnd - t0,
    },
  });
}

// Deterministic mock chat turn: stream a canned reply word-by-word with a small
// delay, then report fake-but-plausible metrics. No model, no network. The mock
// keeps a turn counter so turn 2+ reports a smaller prefill — mirroring the real
// cache benefit so e2e can observe it.
let mockTurn = 0;
async function runMockChat(job) {
  mockTurn++;
  const t0 = performance.now();
  // New-turn token count only (the cache holds the rest), like the real path.
  const promptTokens = job.text ? countWords(job.text) : 4;
  const reply = '[mock] This is a mock streamed response for testing.';
  const pieces = reply.split(/(\s+)/).filter((p) => p.length > 0); // keep spaces

  // Simulate prefill latency: big for turn 1, small for cached later turns.
  await sleep(mockTurn === 1 ? 90 : 20);
  const firstTokenAt = performance.now();

  let genTokens = 0;
  for (const piece of pieces) {
    self.postMessage({ type: 'token', id: job.id, piece });
    genTokens++;
    await sleep(15);
  }
  const tEnd = performance.now();

  self.postMessage({
    type: 'done',
    id: job.id,
    fullText: reply,
    metrics: {
      promptTokens,
      prefillMs: firstTokenAt - t0,
      genTokens,
      decodeMs: tEnd - firstTokenAt,
      totalMs: tEnd - t0,
    },
  });
}

// In mock, a reset restarts the turn counter so the next turn reports "turn 1"
// prefill again — keeping the cache-benefit illusion consistent after a reset.
function resetMockTurns() {
  mockTurn = 0;
}

function countWords(s) {
  const m = s.trim().match(/\S+/g);
  return m ? m.length : 0;
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function postError(err, id) {
  const message = err && err.message ? err.message : String(err);
  self.postMessage({ type: 'error', id, message });
}
