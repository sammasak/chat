// Main thread / UI for BitNet Chat.
//
// Owns the DOM, the config controls, the conversation transcript, the model
// selector, and the worker lifecycle. Generation (wasm) runs entirely in
// worker.js; this file sends {type:'load'} / {type:'chat_reset'} / {type:'chat'}
// and renders progress, streamed tokens, and per-response metrics.
//
// STATEFUL CACHE (the headline): the worker holds a persistent KV cache. The
// system prompt is prefilled ONCE via chat_reset; each user message appends ONLY
// its own turn via chat_send_stream — prior turns are reused from the cache, not
// re-processed. So turn 2+ has a much smaller prefill (TTFT) than turn 1. This
// file's job is to (a) send each turn statefully and (b) reset the session when
// the config that's *baked into the visible conversation* changes.

// ?mock=1 (or window.__CHAT_MOCK) -> the worker skips the model download and
// streams a canned "[mock]" reply. Deterministic e2e without downloading anything.
const MOCK =
  window.__CHAT_MOCK === true || /(?:\?|&)mock=1(?:&|$)/.test(location.search);

// ---- models ----
// The selectable models. `manifestBase` is where the worker fetches
// `${manifestBase}manifest.json` + chunks from (same-origin => no CORS).
// NOTE: __FALCON3_1B_URL__ is a placeholder — the orchestrator replaces it with
// the real same-origin manifest base once Falcon3-1B hosting is solved.
const MODELS = [
  {
    id: 'bitnet-2b',
    label: 'BitNet b1.58 2B-4T',
    params: '2B',
    size: '880 MB',
    desc: 'I2_S ternary weights (W1.58A8, 1.58 bits/weight) · Q8_0 embedding.',
    manifestBase: 'https://sammasak.github.io/playground/bitnet/model/',
  },
  {
    id: 'falcon3-1b',
    label: 'Falcon3-1B-Instruct-1.58bit',
    params: '1B',
    size: '858 MB',
    desc: 'Falcon3 1B instruct · SwiGLU · untied lm_head · 1.58-bit ternary.',
    manifestBase: 'https://sammasak.github.io/model-falcon3-1b/model/',
    // Falcon3-3B works natively but is dropped from the browser: its 1.47GB
    // shrunk file exceeds GitHub Pages' 1GB/site limit and its ~3GB wasm + load
    // spike risks a tab OOM.
  },
];

const MODEL_STORAGE_KEY = 'bitnet-chat:model';

function pickInitialModel() {
  let saved = null;
  try {
    saved = localStorage.getItem(MODEL_STORAGE_KEY);
  } catch (_) {
    /* localStorage may be unavailable (private mode) — fall through */
  }
  return MODELS.find((m) => m.id === saved) || MODELS[0];
}

let activeModel = pickInitialModel();

// Absolute wasm URLs relative to THIS page (works at any Pages path).
const WASM_BINDINGS_URL = new URL('./bitnet_wasm.js', location.href).href;
const WASM_URL = new URL('./bitnet_wasm_bg.wasm', location.href).href;

// ---- DOM ----
const $ = (id) => document.getElementById(id);
const els = {
  status: $('status'),
  statusText: $('statusText'),
  ctxLen: $('ctxLen'),
  modelSelect: $('modelSelect'),
  modelName: $('modelName'),
  modelDesc: $('modelDesc'),
  modelParams: $('modelParams'),
  modelSize: $('modelSize'),
  systemPrompt: $('systemPrompt'),
  temperature: $('temperature'),
  topK: $('topK'),
  topP: $('topP'),
  repeatPenalty: $('repeatPenalty'),
  maxTokens: $('maxTokens'),
  seed: $('seed'),
  randomSeed: $('randomSeed'),
  randomEachMessage: $('randomEachMessage'),
  messages: $('messages'),
  emptyHint: $('emptyHint'),
  liveMetrics: $('liveMetrics'),
  input: $('input'),
  send: $('send'),
};

// Slider live readouts. `fixed` = decimal places for the readout text.
const SLIDERS = [
  { el: els.temperature, out: $('temperatureValue'), fixed: 2 },
  { el: els.topK, out: $('topKValue'), fixed: 0 },
  { el: els.topP, out: $('topPValue'), fixed: 2 },
  { el: els.repeatPenalty, out: $('repeatPenaltyValue'), fixed: 2 },
  { el: els.maxTokens, out: $('maxTokensValue'), fixed: 0 },
];
for (const s of SLIDERS) {
  const update = () => (s.out.textContent = Number(s.el.value).toFixed(s.fixed));
  s.el.addEventListener('input', update);
  update();
}

// ---- state ----
// Number of user turns currently held in the persistent cache (excludes the
// in-flight one until it completes). Shown as the "cached context" indicator.
let cachedTurns = 0;
let ready = false;
let busy = false; // a turn is in flight
let contextLength = 4096;
let reqId = 0;
let current = null; // in-flight response bookkeeping
let worker = null;

// The config the CURRENT cached session was built with. `null` => no live
// session (next send must chat_reset). We compare these to the live controls at
// SEND time to decide whether to reset. Only the system prompt is actually baked
// into the cache; we ALSO track sampling here purely so the *visible*
// conversation is guaranteed to have used one consistent config (a UX choice).
let appliedSystem = null;
let appliedSampling = null;

// ---- worker lifecycle ----
function samplingKey(s) {
  // A stable string of the sampling values that define "one config". Seed is
  // intentionally EXCLUDED: with "random each message" the seed changes every
  // turn by design, and we don't want that to force a reset on every message.
  return [s.temperature, s.topK, s.topP, s.repeatPenalty].join('|');
}

function spawnWorker() {
  // Pass ?mock=1 through to the worker's URL so its own MOCK check matches.
  const workerUrl = new URL('./worker.js', location.href);
  if (MOCK) workerUrl.searchParams.set('mock', '1');
  const w = new Worker(workerUrl, { type: 'module' });
  w.onmessage = onWorkerMessage;
  w.onerror = (e) => onError(e.message || 'worker crashed');
  return w;
}

function loadActiveModel() {
  // Tear down any existing worker so a fresh one owns a clean cache + model.
  if (worker) {
    worker.terminate();
    worker = null;
  }
  ready = false;
  busy = false;
  current = null;
  appliedSystem = null;
  appliedSampling = null;
  cachedTurns = 0;

  worker = spawnWorker();
  worker.postMessage({
    type: 'load',
    manifestBase: activeModel.manifestBase,
    wasmUrl: WASM_URL,
    wasmBindingsUrl: WASM_BINDINGS_URL,
  });
  setStatus(
    'loading',
    MOCK ? `mock: loading ${activeModel.label}…` : `loading ${activeModel.label} 0%`
  );
  els.send.disabled = true;
}

function onWorkerMessage(e) {
  const m = e.data || {};
  switch (m.type) {
    case 'progress':
      onProgress(m.loaded, m.total);
      break;
    case 'ready':
      onReady(m.contextLength);
      break;
    case 'reset_done':
      // The worker confirms the cache was reset; no UI action needed here (we
      // already rendered the divider optimistically on the main thread).
      break;
    case 'token':
      onToken(m.id, m.piece);
      break;
    case 'done':
      onDone(m.id, m.fullText, m.metrics);
      break;
    case 'error':
      onError(m.message, m.id);
      break;
  }
}

// ---- status helper ----
function setStatus(state, text) {
  els.status.dataset.state = state;
  els.statusText.textContent = text;
}

function onProgress(loaded, total) {
  const pct = total > 0 ? Math.round((loaded / total) * 100) : 0;
  setStatus('loading', `loading ${activeModel.label} ${pct}%`);
}

function onReady(ctx) {
  ready = true;
  contextLength = ctx || contextLength;
  els.ctxLen.textContent = String(contextLength);
  setStatus('ready', MOCK ? 'ready (mock)' : 'ready');
  els.send.disabled = els.input.value.trim().length === 0;
  els.input.focus();
}

// ---- config -> sampling ----
function currentSeed() {
  if (els.randomEachMessage.checked) {
    // Fresh random u64-ish seed per message; reflect it in the input for transparency.
    const seed = Math.floor(Math.random() * Number.MAX_SAFE_INTEGER);
    els.seed.value = String(seed);
    return seed;
  }
  return Math.max(0, Math.floor(Number(els.seed.value) || 0));
}

function readSampling(seed) {
  return {
    temperature: Number(els.temperature.value),
    topK: Number(els.topK.value),
    topP: Number(els.topP.value),
    repeatPenalty: Number(els.repeatPenalty.value),
    seed, // number; worker wraps in BigInt
  };
}

// ---- rendering ----
function hideEmptyHint() {
  if (els.emptyHint) els.emptyHint.style.display = 'none';
}

function addMessage(role, text) {
  hideEmptyHint();
  const wrap = document.createElement('div');
  wrap.className = `msg ${role}`;
  const bubble = document.createElement('div');
  bubble.className = 'bubble';
  bubble.textContent = text;
  wrap.appendChild(bubble);
  els.messages.appendChild(wrap);
  scrollToBottom();
  return { wrap, bubble };
}

// A visible "— new conversation —" divider. Shown whenever the session resets so
// the user (and e2e) can see the cache was cleared and why.
function addDivider(reason) {
  hideEmptyHint();
  const div = document.createElement('div');
  div.className = 'divider';
  div.dataset.reason = reason;
  div.textContent = `— new conversation (${reason}) —`;
  els.messages.appendChild(div);
  scrollToBottom();
}

function scrollToBottom() {
  els.messages.scrollTop = els.messages.scrollHeight;
}

// Cut display at the first "Human:" the model may emit (it means the reply ended
// and it started a new turn). Transparency demo: otherwise show the raw stream.
function trimForDisplay(text) {
  const idx = text.indexOf('Human:');
  return idx >= 0 ? text.slice(0, idx) : text;
}

const CARET = '▍';

function renderStreaming(bubble, rawText) {
  bubble.textContent = trimForDisplay(rawText).replace(/\s+$/, '');
  const caret = document.createElement('span');
  caret.className = 'caret';
  caret.textContent = CARET;
  bubble.appendChild(caret);
  scrollToBottom();
}

// ---- metrics ----
function metricsHTML(m, live) {
  const ttft = m.prefillMs != null ? fmtMs(m.prefillMs) : '—';
  const tps =
    m.decodeMs > 0 && m.genTokens > 0
      ? (m.genTokens / (m.decodeMs / 1000)).toFixed(1)
      : '—';
  // For a cached turn, "prompt" is the NEW turn's token count only — prior turns
  // live in the cache and are not re-processed. We surface the retained-turn
  // count separately so the cache benefit is legible.
  const cachedLabel =
    m.cachedTurns > 0 ? `${m.cachedTurns} turn${m.cachedTurns === 1 ? '' : 's'}` : '—';
  const rows = [
    ['new prompt', `${m.promptTokens} tok`],
    ['cached ctx', cachedLabel],
    ['TTFT', ttft],
    ['generated', `${m.genTokens} tok`],
    ['speed', `${tps} tok/s`],
    ['total', m.totalMs != null ? fmtMs(m.totalMs) : live ? '…' : '—'],
  ];
  return (
    `<div class="metrics">` +
    rows
      .map(
        ([l, v]) =>
          `<span class="metric"><span class="m-label">${l}</span><span class="m-value">${v}</span></span>`
      )
      .join('') +
    `</div>`
  );
}

function fmtMs(ms) {
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)} s` : `${Math.round(ms)} ms`;
}

// ---- reset decision ----
// At SEND time, decide whether the persistent cache must be reset before this
// turn. Reset triggers (checked ONLY here, never on every slider drag):
//   1. No live session yet (appliedSystem === null).
//   2. The system prompt changed — it's baked into the cache, so a change MUST
//      start a fresh conversation.
//   3. Any sampling value changed (temp/top-k/top-p/repeat-penalty). Sampling is
//      NOT cached, so this reset isn't required for correctness — it's a UX
//      guarantee that the whole visible conversation used one consistent config.
// Returns the reason string if a reset is needed, else null.
function resetReason(system, sampling) {
  if (appliedSystem === null) return null; // fresh start handled by caller
  if (system !== appliedSystem) return 'system prompt changed';
  if (appliedSampling !== samplingKey(sampling)) return 'sampling changed';
  return null;
}

// ---- send flow ----
function send() {
  if (!ready || busy || !worker) return;
  const text = els.input.value.trim();
  if (!text) return;

  const systemPrompt = els.systemPrompt.value;
  const seed = currentSeed();
  const sampling = readSampling(seed);

  // Decide on a reset BEFORE appending the user message so the divider lands
  // above it in the transcript.
  const freshStart = appliedSystem === null;
  const reason = resetReason(systemPrompt, sampling);
  if (freshStart || reason) {
    if (reason) addDivider(reason);
    worker.postMessage({ type: 'chat_reset', system: systemPrompt });
    appliedSystem = systemPrompt;
    appliedSampling = samplingKey(sampling);
    cachedTurns = 0; // fresh conversation
  }

  addMessage('user', text);
  els.input.value = '';
  autosize();

  const id = ++reqId;
  const assistant = addMessage('assistant', '');
  current = {
    id,
    bubble: assistant.bubble,
    raw: '',
    promptTokens: 0,
    genTokens: 0,
    cachedTurns, // turns already in cache before this one
    startedAt: performance.now(),
    firstTokenAt: 0,
  };

  busy = true;
  els.send.disabled = true;
  els.modelSelect.disabled = true;
  setStatus('generating', MOCK ? 'generating… (mock)' : 'generating…');
  els.liveMetrics.hidden = false;
  renderStreaming(current.bubble, '');
  updateLiveMetrics();

  worker.postMessage({
    type: 'chat',
    id,
    text,
    maxTokens: Number(els.maxTokens.value),
    sampling,
  });
}

function onToken(id, piece) {
  if (!current || current.id !== id) return;
  if (current.genTokens === 0) current.firstTokenAt = performance.now();
  current.genTokens++;
  current.raw += piece;
  renderStreaming(current.bubble, current.raw);
  updateLiveMetrics();
}

function updateLiveMetrics() {
  if (!current) return;
  const now = performance.now();
  const decodeMs = current.firstTokenAt ? now - current.firstTokenAt : 0;
  const prefillMs = current.firstTokenAt
    ? current.firstTokenAt - current.startedAt
    : now - current.startedAt;
  els.liveMetrics.innerHTML = metricsHTML(
    {
      promptTokens: current.promptTokens,
      cachedTurns: current.cachedTurns,
      prefillMs,
      genTokens: current.genTokens,
      decodeMs,
      totalMs: null,
    },
    true
  );
}

function onDone(id, fullText, metrics) {
  if (!current || current.id !== id) return;
  const display = trimForDisplay(fullText).trim();
  current.bubble.textContent = display; // drop caret

  // Final, authoritative metrics from the worker + the cached-turn count as of
  // this turn (prior turns reused from the cache).
  const withCache = { ...metrics, cachedTurns: current.cachedTurns };
  current.bubble.parentElement.insertAdjacentHTML(
    'beforeend',
    metricsHTML(withCache, false)
  );
  els.liveMetrics.innerHTML = metricsHTML(withCache, false);

  // This turn is now in the persistent cache.
  cachedTurns = current.cachedTurns + 1;

  finishTurn('ready', MOCK ? 'ready (mock)' : 'ready');
}

function onError(message, id) {
  // If a turn was in flight, surface the error in its bubble.
  if (current && (id == null || current.id === id)) {
    current.bubble.textContent = current.raw
      ? trimForDisplay(current.raw).trim()
      : `⚠️ ${message}`;
  }
  // A failed turn may have left the cache in an unknown state; force a reset
  // before the next send so we don't append onto a broken session.
  appliedSystem = null;
  appliedSampling = null;
  els.liveMetrics.hidden = false;
  els.liveMetrics.innerHTML = `<div class="metrics"><span class="metric" style="color:var(--err)"><span class="m-label">error</span><span class="m-value" style="color:var(--err)">${escapeHtml(
    message
  )}</span></span></div>`;
  finishTurn('error', `error: ${message}`);
}

function finishTurn(state, statusText) {
  busy = false;
  current = null;
  setStatus(state, statusText);
  els.send.disabled = !ready || els.input.value.trim().length === 0;
  els.modelSelect.disabled = false;
  scrollToBottom();
}

function escapeHtml(s) {
  return String(s).replace(
    /[&<>"']/g,
    (c) =>
      ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])
  );
}

// ---- model selector ----
function populateModelSelect() {
  els.modelSelect.innerHTML = '';
  for (const m of MODELS) {
    const opt = document.createElement('option');
    opt.value = m.id;
    opt.textContent = `${m.label} · ${m.size}`;
    els.modelSelect.appendChild(opt);
  }
  els.modelSelect.value = activeModel.id;
}

function renderModelInfo() {
  els.modelName.textContent = activeModel.label;
  els.modelDesc.textContent = activeModel.desc;
  els.modelParams.textContent = activeModel.params;
  els.modelSize.textContent = activeModel.size;
}

function clearTranscript() {
  // Remove every rendered message/divider but keep the empty hint element.
  const kids = Array.from(els.messages.children);
  for (const k of kids) {
    if (k !== els.emptyHint) k.remove();
  }
  if (els.emptyHint) els.emptyHint.style.display = '';
  els.liveMetrics.hidden = true;
  els.liveMetrics.innerHTML = '';
}

function switchModel(id) {
  const next = MODELS.find((m) => m.id === id);
  if (!next || next.id === activeModel.id) return;
  activeModel = next;
  try {
    localStorage.setItem(MODEL_STORAGE_KEY, activeModel.id);
  } catch (_) {
    /* persistence is best-effort */
  }
  clearTranscript();
  els.ctxLen.textContent = '—';
  renderModelInfo();
  loadActiveModel(); // terminates old worker, spawns fresh, loads new manifestBase
}

// ---- input wiring ----
function autosize() {
  els.input.style.height = 'auto';
  els.input.style.height = Math.min(els.input.scrollHeight, 160) + 'px';
}

els.input.addEventListener('input', () => {
  autosize();
  els.send.disabled = !ready || busy || els.input.value.trim().length === 0;
});

els.input.addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault();
    send();
  }
});

els.send.addEventListener('click', send);

els.randomSeed.addEventListener('click', () => {
  els.seed.value = String(Math.floor(Math.random() * Number.MAX_SAFE_INTEGER));
});

els.modelSelect.addEventListener('change', () => switchModel(els.modelSelect.value));

// ---- boot ----
populateModelSelect();
renderModelInfo();
loadActiveModel();

// Expose a few internals for e2e assertions.
window.__chat = {
  get ready() {
    return ready;
  },
  get cachedTurns() {
    return cachedTurns;
  },
  get activeModel() {
    return activeModel.id;
  },
  get appliedSystem() {
    return appliedSystem;
  },
};
