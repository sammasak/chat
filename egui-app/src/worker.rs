//! Web-Worker side: native BitNet inference, off the UI thread.
//!
//! Message protocol (JSON strings via `postMessage`):
//!
//! main → worker:
//! - `{"cmd":"load","base":"<manifest base url>","system":"...","mock":false}`
//! - `{"cmd":"chat","text":"...","max":96,"temp":0.7,"topK":40,"topP":0.95,"rep":1.2,"seed":123}`
//! - `{"cmd":"reset","system":"..."}`
//!
//! worker → main:
//! - `{"t":"progress","loaded":N,"total":M}`
//! - `{"t":"ready","ctx":N}`
//! - `{"t":"reset_done"}`
//! - `{"t":"token","piece":"..."}`
//! - `{"t":"done","text":"...","metrics":{promptTokens,prefillMs,genTokens,decodeMs,totalMs,cachedTurns}}`
//! - `{"t":"error","msg":"..."}`

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bitnet_wasm::BitnetModel;
use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{DedicatedWorkerGlobalScope, MessageEvent, Response};

thread_local! {
    /// The loaded model + chat session, kept alive across chat turns.
    static MODEL: RefCell<Option<BitnetModel>> = const { RefCell::new(None) };
    /// Number of user turns already in the KV cache before the current one.
    static CACHED_TURNS: Cell<u32> = const { Cell::new(0) };
    /// Mock mode (no model, canned replies) — set by a `load` with `"mock":true`.
    static MOCK: Cell<bool> = const { Cell::new(false) };
    /// Model context length, for mock metrics/ready.
    static CTX: Cell<usize> = const { Cell::new(4096) };
}

/// Install the worker's message handler.
pub fn run() {
    let scope = global();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if let Some(text) = ev.data().as_string() {
            handle_message(&text);
        }
    });
    scope.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The worker lives for the page's lifetime (single-threaded event loop), so
    // leaking the handler here is intentional, not a bug.
    on_message.forget();
}

fn handle_message(text: &str) {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        post_error("worker received malformed message");
        return;
    };
    match msg.get("cmd").and_then(|c| c.as_str()) {
        Some("load") => {
            let base = str_field(&msg, "base").unwrap_or_default();
            let system = str_field(&msg, "system").unwrap_or_default();
            let mock = msg.get("mock").and_then(serde_json::Value::as_bool).unwrap_or(false);
            MOCK.with(|m| m.set(mock));
            CACHED_TURNS.with(|c| c.set(0));
            if mock {
                CTX.with(|c| c.set(4096));
                post(&serde_json::json!({ "t": "ready", "ctx": 4096 }));
                return;
            }
            spawn_local(async move {
                if let Err(e) = load_model(&base, &system).await {
                    post_error(&format!("model load failed: {}", err_string(&e)));
                }
            });
        }
        Some("chat") => run_chat(&msg),
        Some("reset") => {
            let system = str_field(&msg, "system").unwrap_or_default();
            CACHED_TURNS.with(|c| c.set(0));
            if MOCK.with(Cell::get) {
                post(&serde_json::json!({ "t": "reset_done" }));
                return;
            }
            MODEL.with(|m| {
                if let Some(model) = m.borrow_mut().as_mut() {
                    match model.chat_reset(&system) {
                        Ok(()) => post(&serde_json::json!({ "t": "reset_done" })),
                        Err(e) => post_error(&format!("reset failed: {}", err_string(&e.into()))),
                    }
                }
            });
        }
        _ => post_error("worker received unknown command"),
    }
}

/// Fetches the chunked GGUF model, builds [`BitnetModel`], resets the session.
async fn load_model(base: &str, system: &str) -> Result<(), JsValue> {
    let base = normalize_base(base);

    let manifest_text = fetch_text(&format!("{base}manifest.json")).await?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text)
        .map_err(|e| JsValue::from_str(&format!("bad manifest json: {e}")))?;
    let chunks = manifest
        .get("chunks")
        .and_then(|c| c.as_array())
        .ok_or_else(|| JsValue::from_str("manifest has no chunks (model not published yet)"))?;
    let total: u64 = manifest.get("bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);

    let mut bytes: Vec<u8> = Vec::with_capacity(total as usize);
    let mut loaded: u64 = 0;
    for chunk in chunks {
        let Some(name) = chunk.as_str() else { continue };
        let part = fetch_bytes(&format!("{base}{name}")).await?;
        loaded += part.len() as u64;
        bytes.extend_from_slice(&part);
        post(&serde_json::json!({ "t": "progress", "loaded": loaded, "total": total }));
    }

    let mut model = BitnetModel::new(&bytes).map_err(JsValue::from)?;
    drop(bytes);
    let ctx = model.context_length();
    CTX.with(|c| c.set(ctx));
    model.chat_reset(system).map_err(JsValue::from)?;
    CACHED_TURNS.with(|c| c.set(0));
    MODEL.with(|m| *m.borrow_mut() = Some(model));

    post(&serde_json::json!({ "t": "ready", "ctx": ctx }));
    Ok(())
}

/// Runs one chat turn, streaming tokens and reporting timing metrics.
fn run_chat(msg: &serde_json::Value) {
    let text = str_field(msg, "text").unwrap_or_default();
    let max = msg.get("max").and_then(serde_json::Value::as_u64).unwrap_or(96) as usize;
    let temp = msg.get("temp").and_then(serde_json::Value::as_f64).unwrap_or(0.7) as f32;
    let top_k = msg.get("topK").and_then(serde_json::Value::as_u64).unwrap_or(40) as usize;
    let top_p = msg.get("topP").and_then(serde_json::Value::as_f64).unwrap_or(0.95) as f32;
    let rep = msg.get("rep").and_then(serde_json::Value::as_f64).unwrap_or(1.2) as f32;
    let seed = msg.get("seed").and_then(serde_json::Value::as_u64).unwrap_or(42);

    if MOCK.with(Cell::get) {
        run_chat_mock(&text);
        return;
    }

    MODEL.with(|m| {
        let mut borrow = m.borrow_mut();
        let Some(model) = borrow.as_mut() else {
            post_error("model not loaded yet");
            return;
        };
        model.set_sampling(temp, top_k, top_p, rep, seed);
        let prompt_tokens = model.count_tokens(&text);
        let cached = CACHED_TURNS.with(Cell::get);

        let start = now();
        // (first_token_time, gen_count) shared with the streaming callback.
        let stats = Rc::new(RefCell::new((None::<f64>, 0u32)));
        let stats_cb = stats.clone();
        let on_token = Closure::<dyn FnMut(JsValue)>::new(move |piece: JsValue| {
            let mut s = stats_cb.borrow_mut();
            if s.0.is_none() {
                s.0 = Some(now());
            }
            s.1 += 1;
            let p = piece.as_string().unwrap_or_default();
            post(&serde_json::json!({ "t": "token", "piece": p }));
        });
        // Synchronous call; `on_token` outlives `func` by construction.
        let func: &js_sys::Function = on_token.as_ref().unchecked_ref();

        match model.chat_send_stream(&text, max, func) {
            Ok(full) => {
                let end = now();
                let (first, gen) = *stats.borrow();
                let prefill_ms = first.unwrap_or(end) - start;
                let decode_ms = first.map_or(0.0, |f| end - f);
                CACHED_TURNS.with(|c| c.set(cached + 1));
                post(&serde_json::json!({
                    "t": "done",
                    "text": full,
                    "metrics": {
                        "promptTokens": prompt_tokens,
                        "prefillMs": prefill_ms,
                        "genTokens": gen,
                        "decodeMs": decode_ms,
                        "totalMs": end - start,
                        "cachedTurns": cached,
                    }
                }));
            }
            Err(e) => post_error(&format!("generation failed: {}", err_string(&e.into()))),
        }
    });
}

/// Mock generation: canned reply streamed token-by-token with a small per-word
/// delay (visible word-by-word streaming + blinking caret), fake cache-benefit
/// metrics. Mirrors the original worker.js `runMockChat` timing: ~90ms prefill on
/// turn 1 (~20ms after), then ~15ms per word.
fn run_chat_mock(text: &str) {
    let cached = CACHED_TURNS.with(Cell::get);
    // New-turn prompt cost is the word count of the message (matches the original
    // mock's `countWords`), not a hardcoded constant.
    let prompt_tokens = if text.trim().is_empty() { 4 } else { count_words(text) };
    let reply = "[mock] This is a mock streamed response for testing.";
    // Match the original worker.js `reply.split(/(\s+)/)`: words and their
    // whitespace separators are SEPARATE stream pieces (9 words + 8 spaces = 17
    // tokens), so mock streaming granularity + token count match exactly.
    let mut pieces: Vec<String> = Vec::new();
    let words: Vec<&str> = reply.split(' ').collect();
    for (i, w) in words.iter().enumerate() {
        pieces.push((*w).to_owned());
        if i + 1 < words.len() {
            pieces.push(" ".to_owned());
        }
    }
    let prefill = if cached == 0 { 90.0 } else { 20.0 };
    CACHED_TURNS.with(|c| c.set(cached + 1));

    spawn_local(async move {
        let start = now();
        // Simulate prefill latency before the first token.
        sleep(prefill).await;
        let first_token = now();
        let mut gen = 0u32;
        for piece in &pieces {
            post(&serde_json::json!({ "t": "token", "piece": piece }));
            gen += 1;
            sleep(15.0).await;
        }
        let end = now();
        post(&serde_json::json!({
            "t": "done",
            "text": reply,
            "metrics": {
                "promptTokens": prompt_tokens,
                "prefillMs": first_token - start,
                "genTokens": gen,
                "decodeMs": end - first_token,
                "totalMs": end - start,
                "cachedTurns": cached,
            }
        }));
    });
}

/// Await `ms` milliseconds via `setTimeout` in the worker scope.
async fn sleep(ms: f64) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = global().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms as i32);
    });
    let _ = JsFuture::from(promise).await;
}

/// Count whitespace-delimited words, like the original mock's `countWords`.
fn count_words(s: &str) -> u32 {
    s.split_whitespace().count() as u32
}

// --- fetch helpers (worker global scope) --------------------------------------

fn normalize_base(base: &str) -> String {
    if base.is_empty() {
        "https://sammasak.github.io/playground/bitnet/model/".to_owned()
    } else if base.ends_with('/') {
        base.to_owned()
    } else {
        format!("{base}/")
    }
}

async fn fetch_response(url: &str) -> Result<Response, JsValue> {
    let scope = global();
    let resp_val = JsFuture::from(scope.fetch_with_str(url)).await?;
    let resp: Response = resp_val.dyn_into()?;
    if !resp.ok() {
        return Err(JsValue::from_str(&format!(
            "failed to fetch {url}: HTTP {}",
            resp.status()
        )));
    }
    Ok(resp)
}

async fn fetch_text(url: &str) -> Result<String, JsValue> {
    let resp = fetch_response(url).await?;
    let text = JsFuture::from(resp.text()?).await?;
    Ok(text.as_string().unwrap_or_default())
}

async fn fetch_bytes(url: &str) -> Result<Vec<u8>, JsValue> {
    let resp = fetch_response(url).await?;
    let buf = JsFuture::from(resp.array_buffer()?).await?;
    Ok(Uint8Array::new(&buf).to_vec())
}

// --- messaging helpers --------------------------------------------------------

fn global() -> DedicatedWorkerGlobalScope {
    js_sys::global()
        .dyn_into::<DedicatedWorkerGlobalScope>()
        .expect("not in a dedicated worker scope")
}

fn now() -> f64 {
    js_sys::Date::now()
}

fn str_field(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_owned)
}

fn post(value: &serde_json::Value) {
    let _ = global().post_message(&JsValue::from_str(&value.to_string()));
}

fn post_error(msg: &str) {
    post(&serde_json::json!({ "t": "error", "msg": msg }));
}

/// Best-effort human-readable string from a JS error value.
fn err_string(v: &JsValue) -> String {
    if let Some(s) = v.as_string() {
        return s;
    }
    String::from(js_sys::Error::from(v.clone()).message())
}
