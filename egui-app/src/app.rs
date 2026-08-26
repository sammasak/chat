//! Main-thread eframe chat UI. Spawns the inference Web Worker, sends turns to
//! it, and renders the streamed reply with live/final metrics — parity with the
//! original vanilla-JS BitNet chat.

use std::cell::RefCell;
use std::rc::Rc;

use eframe::egui;
use wasm_bindgen::prelude::*;
use web_sys::{ErrorEvent, MessageEvent, Worker, WorkerOptions, WorkerType};

const DEFAULT_SYSTEM: &str = "You are a helpful, concise assistant.";

/// localStorage key mirroring the original app's persisted model selection.
const MODEL_STORAGE_KEY: &str = "bitnet-chat:model";

// Palette from the original style.css (:root custom properties).
const BG: egui::Color32 = egui::Color32::from_rgb(0x0e, 0x11, 0x17);
const BG_PANEL: egui::Color32 = egui::Color32::from_rgb(0x16, 0x1b, 0x22);
const BG_ELEV: egui::Color32 = egui::Color32::from_rgb(0x1c, 0x23, 0x2d);
const BORDER: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x32, 0x3d);
const TEXT: egui::Color32 = egui::Color32::from_rgb(0xe6, 0xed, 0xf3);
const TEXT_DIM: egui::Color32 = egui::Color32::from_rgb(0x9a, 0xa7, 0xb4);
const TEXT_FAINT: egui::Color32 = egui::Color32::from_rgb(0x6b, 0x76, 0x84);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x4f, 0x9d, 0xff);
const ACCENT_2: egui::Color32 = egui::Color32::from_rgb(0x7e, 0xe7, 0x87);
const USER_BUBBLE: egui::Color32 = egui::Color32::from_rgb(0x1f, 0x6f, 0xeb);
const ASSISTANT_BUBBLE: egui::Color32 = egui::Color32::from_rgb(0x21, 0x26, 0x2d);
const WARN: egui::Color32 = egui::Color32::from_rgb(0xf0, 0x88, 0x3e);
const ERR: egui::Color32 = egui::Color32::from_rgb(0xff, 0x6b, 0x6b);

/// Install a dark theme matching the original app's CSS palette.
fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(TEXT);
    visuals.panel_fill = BG_PANEL;
    visuals.window_fill = BG_PANEL;
    visuals.extreme_bg_color = BG_ELEV;
    visuals.faint_bg_color = BG_ELEV;
    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_DIM);
    visuals.widgets.inactive.bg_fill = BG_ELEV;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEV;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.hovered.bg_fill = BG_ELEV;
    visuals.widgets.hovered.weak_bg_fill = BG_ELEV;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.weak_bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.4);
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.hyperlink_color = ACCENT;
    visuals.slider_trailing_fill = true;
    let mut style = (*ctx.style()).clone();
    style.visuals = visuals;
    ctx.set_style(style);
}

/// Selectable on-device models (same hosts the original app uses).
struct ModelInfo {
    id: &'static str,
    label: &'static str,
    params: &'static str,
    size: &'static str,
    desc: &'static str,
    base: &'static str,
}

const MODELS: &[ModelInfo] = &[
    ModelInfo {
        id: "bitnet-2b",
        label: "BitNet b1.58 2B-4T",
        params: "2B",
        size: "880 MB",
        desc: "I2_S ternary weights (W1.58A8, 1.58 bits/weight) · Q8_0 embedding.",
        base: "https://sammasak.github.io/playground/bitnet/model/",
    },
    ModelInfo {
        id: "falcon3-1b",
        label: "Falcon3-1B-Instruct-1.58bit",
        params: "1B",
        size: "858 MB",
        desc: "Falcon3 1B instruct · SwiGLU · untied lm_head · 1.58-bit ternary.",
        base: "https://sammasak.github.io/model-falcon3-1b/model/",
    },
];

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Connecting,
    Loading,
    Ready,
    Generating,
    Error,
}

#[derive(Clone, Copy, PartialEq)]
struct Sampling {
    temperature: f32,
    top_k: u32,
    top_p: f32,
    repeat_penalty: f32,
    max_tokens: u32,
}

impl Default for Sampling {
    fn default() -> Self {
        // Exact defaults from the original app.
        Self { temperature: 0.70, top_k: 40, top_p: 0.95, repeat_penalty: 1.20, max_tokens: 96 }
    }
}

/// The subset of sampling values that define "one config" for the reset decision,
/// mirroring the original `samplingKey(s)` = temperature|topK|topP|repeatPenalty.
/// Both `max_tokens` (sent per-message in the chat payload) and `seed` are
/// deliberately EXCLUDED — nudging either between turns must NOT reset the KV
/// cache or draw a "— new conversation —" divider.
#[derive(Clone, Copy, PartialEq)]
struct SamplingKey {
    temperature: f32,
    top_k: u32,
    top_p: f32,
    repeat_penalty: f32,
}

impl Sampling {
    fn key(&self) -> SamplingKey {
        SamplingKey {
            temperature: self.temperature,
            top_k: self.top_k,
            top_p: self.top_p,
            repeat_penalty: self.repeat_penalty,
        }
    }
}

#[derive(Clone, Default)]
struct Metrics {
    prompt_tokens: u64,
    prefill_ms: f64,
    gen_tokens: u64,
    decode_ms: f64,
    total_ms: f64,
    cached_turns: u64,
}

enum Item {
    User(String),
    Assistant { text: String, metrics: Option<Metrics> },
    Divider(String),
}

#[derive(Default)]
struct Shared {
    loaded: u64,
    total: u64,
    ctx_len: usize,
    items: Vec<Item>,
    /// In-flight assistant reply being streamed.
    pending: Option<String>,
    /// Live metrics of the turn currently generating.
    live: Option<Metrics>,
    /// Final metrics of the last completed turn, held in the live-metrics bar.
    last_metrics: Option<Metrics>,
    error: Option<String>,
    status_ready: bool,
    generating: bool,
    /// A load/switch is in flight (shows "loading 0%" immediately, matching the
    /// original switchModel which never flashes the "starting…" init state).
    loading: bool,
    /// Turns already in the KV cache before the in-flight turn (for live display).
    live_cached_turns: u64,
    /// Authoritative cached-turn count after the last completed turn (worker-reported).
    cache_count: u64,
    /// `Date.now()` when the in-flight turn started, and when its first token landed.
    turn_started: f64,
    turn_first_token: f64,
}

pub struct ChatApp {
    shared: Rc<RefCell<Shared>>,
    worker: Worker,
    egui_ctx: egui::Context,
    mock: bool,
    input: String,
    model_idx: usize,
    system: String,
    /// System prompt currently prefilled in the worker's cache.
    applied_system: String,
    /// Sampling key currently applied (change → new conversation). Excludes
    /// max_tokens + seed, matching the original `samplingKey`.
    applied_sampling: SamplingKey,
    sampling: Sampling,
    seed: u64,
    random_each: bool,
    /// User turns currently in the persistent cache (excludes the in-flight one).
    cached_turns: u64,
    /// After an error the cache is untrusted — force a reset before the next send.
    force_reset: bool,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(ErrorEvent)>,
}

fn query_flag(name: &str) -> bool {
    let Some(search) = web_sys::window().and_then(|w| w.location().search().ok()) else {
        return false;
    };
    // Match `name=1` as a complete query parameter (not a substring like
    // `nomock=1` or `mock=10`), mirroring the original's anchored regex.
    let target = format!("{name}=1");
    search.trim_start_matches('?').split('&').any(|pair| pair == target)
}

/// Read a boolean JS global off `window` (e.g. `window.__CHAT_MOCK === true`),
/// matching the original's programmatic mock trigger used by test harnesses.
fn window_bool(name: &str) -> bool {
    web_sys::window()
        .and_then(|w| js_sys::Reflect::get(&w, &JsValue::from_str(name)).ok())
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

/// Restore the persisted model index (localStorage `bitnet-chat:model`), matching
/// the original `pickInitialModel`. Falls back to the first model.
fn pick_initial_model() -> usize {
    local_storage()
        .and_then(|s| s.get_item(MODEL_STORAGE_KEY).ok().flatten())
        .and_then(|id| MODELS.iter().position(|m| m.id == id))
        .unwrap_or(0)
}

fn set_stored_model(idx: usize) {
    if let Some(s) = local_storage() {
        let _ = s.set_item(MODEL_STORAGE_KEY, MODELS[idx].id);
    }
}

/// Spawn a fresh module Web Worker wired to the shared state + repaint context.
/// Returns the worker plus its owned closures (kept alive by the caller).
#[allow(clippy::type_complexity)]
fn spawn_worker(
    shared: &Rc<RefCell<Shared>>,
    ctx: &egui::Context,
) -> (Worker, Closure<dyn FnMut(MessageEvent)>, Closure<dyn FnMut(ErrorEvent)>) {
    let opts = WorkerOptions::new();
    opts.set_type(WorkerType::Module);
    let worker = Worker::new_with_options("./worker.js", &opts).expect("failed to spawn worker");

    let shared_cb = shared.clone();
    let ctx_cb = ctx.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if let Some(text) = ev.data().as_string() {
            handle_worker_message(&shared_cb, &text);
            ctx_cb.request_repaint();
        }
    });
    worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));

    let shared_err = shared.clone();
    let ctx_err = ctx.clone();
    let on_error = Closure::<dyn FnMut(ErrorEvent)>::new(move |ev: ErrorEvent| {
        let mut s = shared_err.borrow_mut();
        s.error = Some(format!("worker error: {}", ev.message()));
        ctx_err.request_repaint();
    });
    worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));

    (worker, on_message, on_error)
}

impl ChatApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mock = query_flag("mock") || window_bool("__CHAT_MOCK");
        let model_idx = pick_initial_model();

        let (worker, on_message, on_error) = spawn_worker(&shared, &cc.egui_ctx);

        let system = DEFAULT_SYSTEM.to_owned();
        post(&worker, &serde_json::json!({
            "cmd": "load", "base": MODELS[model_idx].base, "system": system, "mock": mock,
        }));

        Self {
            shared,
            worker,
            egui_ctx: cc.egui_ctx.clone(),
            mock,
            input: String::new(),
            model_idx,
            applied_system: system.clone(),
            system,
            applied_sampling: Sampling::default().key(),
            sampling: Sampling::default(),
            seed: 42,
            random_each: true,
            cached_turns: 0,
            force_reset: false,
            _on_message: on_message,
            _on_error: on_error,
        }
    }

    fn status(&self) -> Status {
        let s = self.shared.borrow();
        if s.generating {
            Status::Generating
        } else if s.error.is_some() {
            // A worker error surfaces as the red 'error' dot (5th state), matching
            // the original status[data-state=error]. It clears on the next send.
            Status::Error
        } else if s.status_ready {
            Status::Ready
        } else if s.total > 0 || s.loading {
            Status::Loading
        } else {
            Status::Connecting
        }
    }

    /// Reload a different model: terminate the old worker and spawn a fresh one so
    /// the new model owns a clean cache (matching the original's teardown), persist
    /// the selection to localStorage, and clear the transcript back to a loading state.
    fn switch_model(&mut self, idx: usize) {
        self.model_idx = idx;
        set_stored_model(idx);
        {
            let mut s = self.shared.borrow_mut();
            *s = Shared::default();
            s.loading = true;
        }
        self.applied_system = self.system.clone();
        self.applied_sampling = self.sampling.key();
        self.cached_turns = 0;

        // Tear down the old worker (drops its cache) and start a clean one.
        self.worker.terminate();
        let (worker, on_message, on_error) = spawn_worker(&self.shared, &self.egui_ctx);
        self.worker = worker;
        self._on_message = on_message;
        self._on_error = on_error;
        post(&self.worker, &serde_json::json!({
            "cmd": "load", "base": MODELS[idx].base, "system": self.system, "mock": self.mock,
        }));
    }

    fn send(&mut self) {
        let text = self.input.trim().to_owned();
        // A visible error state still allows sending (the worker stays ready under
        // it) — matching the original where `ready` remains true after onError and
        // only the Send button's disabled reflects it. Block only while the model is
        // still loading or a turn is already generating.
        let (ready, generating) = {
            let s = self.shared.borrow();
            (s.status_ready, s.generating)
        };
        if text.is_empty() || !ready || generating {
            return;
        }

        // Match the original's reset decision tree. A "fresh start" happens on the
        // very first turn OR after an error (which invalidated the applied config,
        // like the original's `appliedSystem = null`). A fresh start silently resets
        // the cache with NO divider — only a mid-conversation system/sampling change
        // produces a "— new conversation —" divider.
        let fresh_start = self.shared.borrow().items.is_empty() || self.force_reset;
        // The reset reason (drawn as a divider) is only computed for a live session,
        // and — mirroring the original `samplingKey` — max_tokens and seed are
        // excluded from the sampling comparison, so nudging them never resets.
        let reason = if fresh_start {
            None
        } else if self.system != self.applied_system {
            Some("system prompt changed")
        } else if self.sampling.key() != self.applied_sampling {
            Some("sampling changed")
        } else {
            None
        };
        self.force_reset = false;
        if fresh_start || reason.is_some() {
            if let Some(reason) = reason {
                self.shared.borrow_mut().items.push(Item::Divider(reason.to_owned()));
            }
            post(&self.worker, &serde_json::json!({ "cmd": "reset", "system": self.system }));
            self.cached_turns = 0; // fresh conversation
        }
        self.applied_system = self.system.clone();
        self.applied_sampling = self.sampling.key();

        if self.random_each {
            self.seed = random_seed();
        }

        {
            let mut s = self.shared.borrow_mut();
            s.items.push(Item::User(text.clone()));
            s.pending = Some(String::new());
            let mut live = Metrics::default();
            live.cached_turns = self.cached_turns;
            s.live = Some(live);
            s.live_cached_turns = self.cached_turns;
            s.turn_started = js_sys::Date::now();
            s.turn_first_token = 0.0;
            s.generating = true;
            s.error = None;
            s.last_metrics = None;
        }
        post(&self.worker, &serde_json::json!({
            "cmd": "chat",
            "text": text,
            "max": self.sampling.max_tokens,
            "temp": self.sampling.temperature,
            "topK": self.sampling.top_k,
            "topP": self.sampling.top_p,
            "rep": self.sampling.repeat_penalty,
            "seed": self.seed,
        }));
        self.input.clear();
    }
}

impl eframe::App for ChatApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Sync the cached-turn count and error-driven session reset from the worker
        // callbacks, which only touch `shared`.
        {
            let s = self.shared.borrow();
            if !s.generating {
                self.cached_turns = s.cache_count;
            }
            if s.error.is_some() {
                // A failed turn may have left the cache in an unknown state; force a
                // reset before the next send (matches the original onError()).
                self.force_reset = true;
                self.cached_turns = 0;
            }
        }
        let status = self.status();
        self.config_panel(ctx);
        self.top_bar(ctx, status);
        self.composer(ctx);
        self.transcript(ctx);
    }
}

impl ChatApp {
    fn config_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("config").resizable(false).min_width(300.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(6.0);
                ui.heading("Configuration");
                ui.separator();

                ui.label("Model");
                // Disable the selector while a turn is generating, matching the
                // original `els.modelSelect.disabled = true` in send() (cleared in
                // finishTurn()) — the user cannot switch models mid-stream.
                let generating = self.shared.borrow().generating;
                let mut new_idx = self.model_idx;
                ui.add_enabled_ui(!generating, |ui| {
                    egui::ComboBox::from_id_salt("model")
                        .selected_text(format!("{} · {}", MODELS[self.model_idx].label, MODELS[self.model_idx].size))
                        .width(270.0)
                        .show_ui(ui, |ui| {
                            for (i, m) in MODELS.iter().enumerate() {
                                ui.selectable_value(&mut new_idx, i, format!("{} · {}", m.label, m.size));
                            }
                        });
                });
                if new_idx != self.model_idx {
                    self.switch_model(new_idx);
                }
                ui.label(egui::RichText::new("switching reloads the model & clears the chat").small().color(TEXT_FAINT));

                ui.separator();
                ui.label("System prompt");
                ui.add(egui::TextEdit::multiline(&mut self.system).desired_rows(3).desired_width(f32::INFINITY));
                ui.label(egui::RichText::new("changing it starts a fresh conversation (it's cached)").small().weak());

                ui.separator();
                slider_field(ui, "Temperature", format!("{:.2}", self.sampling.temperature).as_str(),
                    egui::Slider::new(&mut self.sampling.temperature, 0.0..=2.0).show_value(false),
                    "range 0.0–2.0 · 0 = greedy / deterministic");
                slider_field(ui, "Top-k", format!("{}", self.sampling.top_k).as_str(),
                    egui::Slider::new(&mut self.sampling.top_k, 0..=100).show_value(false),
                    "range 0–100 · 0 = disabled");
                slider_field(ui, "Top-p", format!("{:.2}", self.sampling.top_p).as_str(),
                    egui::Slider::new(&mut self.sampling.top_p, 0.0..=1.0).show_value(false),
                    "range 0.0–1.0 · 1.0 = disabled");
                slider_field(ui, "Repeat penalty", format!("{:.2}", self.sampling.repeat_penalty).as_str(),
                    egui::Slider::new(&mut self.sampling.repeat_penalty, 1.0..=2.0).show_value(false),
                    "range 1.0–2.0 · 1.0 = off");
                slider_field(ui, "Max new tokens", format!("{}", self.sampling.max_tokens).as_str(),
                    egui::Slider::new(&mut self.sampling.max_tokens, 1..=256).show_value(false),
                    "range 1–256");

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Seed").color(TEXT_DIM));
                });
                ui.horizontal(|ui| {
                    // Always editable — matching the original <input type=number id=seed>.
                    // "random each message" merely overwrites it each send.
                    ui.add(egui::DragValue::new(&mut self.seed));
                    if ui.button("🎲").on_hover_text("randomize").clicked() {
                        self.seed = random_seed();
                    }
                });
                ui.checkbox(&mut self.random_each, "random each message");

                ui.add_space(12.0);
                self.model_info_card(ui);
                ui.add_space(8.0);
            });
        });
    }

    /// The structured model-info card: bold name + param/size badges, description,
    /// a "runs 100% in-browser" line, and the context length — matching the original.
    fn model_info_card(&self, ui: &mut egui::Ui) {
        let m = &MODELS[self.model_idx];
        let ctx_len = self.shared.borrow().ctx_len;
        let ctx_txt = if ctx_len > 0 { ctx_len.to_string() } else { "—".to_owned() };
        egui::Frame::new()
            .fill(BG_ELEV)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .corner_radius(12.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("MODEL").small().monospace().color(TEXT_DIM),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(m.label).strong().color(TEXT));
                    badge(ui, m.params);
                    badge(ui, m.size);
                });
                ui.add_space(4.0);
                ui.label(egui::RichText::new(m.desc).small().color(TEXT_DIM));
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Running 100% in your browser via WebAssembly (bitnet-rs), zero server.",
                    )
                    .small()
                    .color(TEXT_DIM),
                );
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Context length:").small().monospace().color(TEXT_DIM));
                    ui.label(egui::RichText::new(format!("{ctx_txt} tokens")).small().monospace().color(ACCENT_2));
                });
            });
    }

    fn top_bar(&mut self, ctx: &egui::Context, status: Status) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("◧").heading().color(ACCENT));
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("BitNet Chat").heading().strong());
                    ui.label(
                        egui::RichText::new("2B ternary LLM · 100% in-browser · zero server")
                            .small()
                            .color(TEXT_DIM),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let s = self.shared.borrow();
                    let (dot, label) = match status {
                        Status::Connecting => (TEXT_FAINT, "starting…".to_owned()),
                        Status::Loading => {
                            let pct = if s.total > 0 { (s.loaded as f64 / s.total as f64 * 100.0).round() as u32 } else { 0 };
                            (WARN, format!("loading {} {pct}%", MODELS[self.model_idx].label))
                        }
                        Status::Ready => (ACCENT_2, if self.mock { "ready (mock)".to_owned() } else { "ready".to_owned() }),
                        Status::Generating => (ACCENT, if self.mock { "generating… (mock)".to_owned() } else { "generating…".to_owned() }),
                        Status::Error => {
                            let msg = s.error.clone().unwrap_or_else(|| "unknown error".to_owned());
                            (ERR, format!("error: {msg}"))
                        }
                    };
                    ui.label(egui::RichText::new(label).monospace().small().color(TEXT_DIM));
                    ui.colored_label(dot, "●");
                });
            });
            ui.add_space(4.0);
        });
    }

    /// A persistent live-metrics strip pinned above the composer: live chips while
    /// generating, held final chips after done, or a red error chip on failure.
    fn live_metrics_bar(&mut self, ctx: &egui::Context) {
        let (live, last, error) = {
            let s = self.shared.borrow();
            (s.live.clone(), s.last_metrics.clone(), s.error.clone())
        };
        let has_content = live.is_some() || last.is_some() || error.is_some();
        if !has_content {
            return;
        }
        egui::TopBottomPanel::bottom("live_metrics")
            .frame(egui::Frame::new().fill(BG_PANEL).inner_margin(egui::Margin::symmetric(24, 8)))
            .show(ctx, |ui| {
                if let Some(msg) = error {
                    ui.horizontal_wrapped(|ui| metric_chip(ui, "error", &msg, true));
                } else if let Some(m) = live.or(last) {
                    metrics_chips(ui, &m);
                }
            });
    }

    fn composer(&mut self, ctx: &egui::Context) {
        self.live_metrics_bar(ctx);
        egui::TopBottomPanel::bottom("composer")
            .frame(egui::Frame::new().fill(BG_PANEL).inner_margin(egui::Margin::symmetric(24, 12)))
            .show(ctx, |ui| {
                // Only the Send button reflects readiness — the textarea is NEVER
                // disabled (matching the original app.js), so the user can type/queue
                // their next turn while a reply streams, and the widget keeps focus.
                // The worker stays ready under a visible error state, so sending is
                // allowed then too (mirrors `els.send.disabled = !ready || empty`).
                let (ready, generating) = {
                    let s = self.shared.borrow();
                    (s.status_ready, s.generating)
                };
                let send_ready = ready && !generating;
                let can_send = send_ready && !self.input.trim().is_empty();
                // The placeholder always invites input; loading is surfaced via the
                // top-bar status pill, not the composer.
                let hint = "Send a message…  (Enter to send · Shift+Enter for newline)";
                // Auto-grow from 1 row up to a cap as the input gains newlines,
                // mirroring the original textarea autosize().
                let rows = (self.input.matches('\n').count() + 1).clamp(1, 7);
                // Right-to-left layout so the fixed-width Send button is laid out
                // first (pinned to the right edge, never clipped) and the TextEdit
                // fills the remaining width — mirroring the original flex:1 textarea +
                // flex:none button.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Disable Send on empty input too (matches the original, whose
                    // button greys out when the textarea is empty).
                    let clicked = ui
                        .add_enabled(can_send, egui::Button::new("Send").min_size(egui::vec2(72.0, 0.0)))
                        .clicked();
                    let resp = ui.add(
                        egui::TextEdit::multiline(&mut self.input)
                            .desired_rows(rows)
                            .desired_width(f32::INFINITY)
                            .hint_text(hint)
                            .return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Enter)),
                    );
                    let enter = resp.has_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                    if (enter || clicked) && can_send {
                        self.send();
                        // Keep the editor focused so the user can keep typing turns.
                        resp.request_focus();
                    }
                });
            });
    }

    fn transcript(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::symmetric(24, 16)))
            .show(ctx, |ui| {
            let s = self.shared.borrow();
            if s.items.is_empty() && s.pending.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(egui::RichText::new("◧").size(48.0).color(BORDER));
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(
                                "Ask BitNet anything. Every token is generated locally in your browser.",
                            )
                            .color(TEXT_FAINT),
                        );
                    });
                });
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                for item in &s.items {
                    match item {
                        Item::User(t) => bubble(ui, true, t, None, false),
                        Item::Assistant { text, metrics } => {
                            bubble(ui, false, trim_for_display(text).trim(), metrics.as_ref(), false);
                        }
                        Item::Divider(reason) => {
                            ui.add_space(6.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("— new conversation ({reason}) —"))
                                        .small()
                                        .color(TEXT_FAINT)
                                        .monospace(),
                                );
                            });
                        }
                    }
                }
                if let Some(p) = &s.pending {
                    // Trim any run-on "Human:" continuation during streaming too.
                    let shown = trim_for_display(p).trim();
                    bubble(ui, false, shown, s.live.as_ref(), true);
                }
            });
        });
    }
}

/// A styled chat bubble matching the original: right-aligned blue user bubbles,
/// left-aligned bordered assistant bubbles, no author label. `streaming` appends a
/// blinking caret and requests a repaint so it blinks.
fn bubble(ui: &mut egui::Ui, user: bool, text: &str, metrics: Option<&Metrics>, streaming: bool) {
    ui.add_space(9.0);
    let layout = if user {
        egui::Layout::top_down(egui::Align::Max)
    } else {
        egui::Layout::top_down(egui::Align::Min)
    };
    ui.with_layout(layout, |ui| {
        ui.set_max_width(ui.available_width() * 0.8);
        let (fill, stroke, text_color) = if user {
            (USER_BUBBLE, egui::Stroke::NONE, egui::Color32::WHITE)
        } else {
            (ASSISTANT_BUBBLE, egui::Stroke::new(1.0_f32, BORDER), TEXT)
        };
        egui::Frame::new()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(12.0)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(egui::RichText::new(text).color(text_color));
                    if streaming {
                        // Blink the caret via time-based alpha.
                        let t = ui.input(|i| i.time);
                        let visible = (t % 1.0) < 0.5;
                        if visible {
                            ui.label(egui::RichText::new("▍").color(ACCENT));
                        }
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
                    }
                });
            });
        if let Some(m) = metrics {
            if m.gen_tokens > 0 || m.prompt_tokens > 0 {
                metrics_chips(ui, m);
            }
        }
    });
}

/// Render the six labeled metric chips (bordered mono boxes) from the original.
fn metrics_chips(ui: &mut egui::Ui, m: &Metrics) {
    let tps = if m.decode_ms > 0.0 && m.gen_tokens > 0 {
        f64::from(m.gen_tokens as u32) / (m.decode_ms / 1000.0)
    } else {
        0.0
    };
    let tps_txt = if tps > 0.0 { format!("{tps:.1} tok/s") } else { "— tok/s".to_owned() };
    let ttft = if m.prefill_ms > 0.0 { fmt_ms(m.prefill_ms) } else { "—".to_owned() };
    let total = if m.total_ms > 0.0 { fmt_ms(m.total_ms) } else { "…".to_owned() };
    let cached = if m.cached_turns > 0 {
        format!("{} turn{}", m.cached_turns, if m.cached_turns == 1 { "" } else { "s" })
    } else {
        "—".to_owned()
    };
    let chips = [
        ("new prompt", format!("{} tok", m.prompt_tokens)),
        ("cached ctx", cached),
        ("TTFT", ttft),
        ("generated", format!("{} tok", m.gen_tokens)),
        ("speed", tps_txt),
        ("total", total),
    ];
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        for (label, value) in &chips {
            metric_chip(ui, label, value, ERR_NONE);
        }
    });
}

const ERR_NONE: bool = false;

/// One bordered mono metric chip: dim label + accent-green value.
fn metric_chip(ui: &mut egui::Ui, label: &str, value: &str, is_error: bool) {
    egui::Frame::new()
        .fill(BG_PANEL)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.horizontal(|ui| {
                let (label_color, value_color) =
                    if is_error { (ERR, ERR) } else { (TEXT_FAINT, ACCENT_2) };
                ui.label(egui::RichText::new(label).small().monospace().color(label_color));
                ui.label(egui::RichText::new(value).small().monospace().strong().color(value_color));
            });
        });
}

/// A sampling field matching the original's layout: a field-head with the label
/// on the left and a right-aligned monospace accent-coloured live readout, then a
/// full-width slider (its own value box hidden), then a dim descriptive note.
fn slider_field(ui: &mut egui::Ui, label: &str, value: &str, slider: egui::Slider<'_>, note: &str) {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).color(TEXT_DIM));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(value).monospace().strong().color(ACCENT));
        });
    });
    ui.spacing_mut().slider_width = ui.available_width() - 4.0;
    ui.add(slider);
    ui.label(egui::RichText::new(note).small().weak());
}

/// A small mono badge (param count / size) like the original `.model-badge`.
fn badge(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(BG_PANEL)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).small().monospace().color(ACCENT_2));
        });
}

/// Fresh random seed spanning the same range as the original (`Math.random() *
/// Number.MAX_SAFE_INTEGER`, up to ~9e15).
fn random_seed() -> u64 {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    (js_sys::Math::random() * MAX_SAFE_INTEGER) as u64
}

/// Cut the display at the first "Human:" the model may emit — it means the reply
/// ended and it started a new turn. Mirrors the original `trimForDisplay`.
fn trim_for_display(text: &str) -> &str {
    match text.find("Human:") {
        Some(idx) => &text[..idx],
        None => text,
    }
}

fn fmt_ms(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else {
        format!("{:.0} ms", ms)
    }
}

fn post(worker: &Worker, value: &serde_json::Value) {
    if let Err(e) = worker.post_message(&JsValue::from_str(&value.to_string())) {
        web_sys::console::error_1(&e);
    }
}

fn handle_worker_message(shared: &Rc<RefCell<Shared>>, text: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return };
    let mut s = shared.borrow_mut();
    match v.get("t").and_then(|t| t.as_str()) {
        Some("progress") => {
            s.loaded = v.get("loaded").and_then(serde_json::Value::as_u64).unwrap_or(0);
            s.total = v.get("total").and_then(serde_json::Value::as_u64).unwrap_or(0);
        }
        Some("ready") => {
            s.ctx_len = v.get("ctx").and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
            s.status_ready = true;
            s.loading = false;
        }
        Some("reset_done") => {}
        Some("token") => {
            let piece = v.get("piece").and_then(|p| p.as_str()).unwrap_or("");
            if let Some(pending) = s.pending.as_mut() {
                pending.push_str(piece);
            }
            let now = js_sys::Date::now();
            if s.turn_first_token == 0.0 {
                s.turn_first_token = now;
            }
            let started = s.turn_started;
            let first = s.turn_first_token;
            if let Some(live) = s.live.as_mut() {
                live.gen_tokens += 1;
                // Prefill ends at the first token (TTFT); decode runs from there.
                live.prefill_ms = first - started;
                live.decode_ms = now - first;
            }
        }
        Some("done") => {
            let full = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_owned();
            let text = if full.is_empty() { s.pending.clone().unwrap_or_default() } else { full };
            let mut metrics = v.get("metrics").map(parse_metrics).unwrap_or_default();
            // The worker reports cachedTurns as of *before* this turn; this turn is
            // now in the cache too.
            s.cache_count = metrics.cached_turns + 1;
            metrics.cached_turns = s.live_cached_turns;
            s.last_metrics = Some(metrics.clone());
            s.items.push(Item::Assistant { text, metrics: Some(metrics) });
            s.pending = None;
            s.live = None;
            s.generating = false;
        }
        Some("error") => {
            let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("unknown error");
            // Match the original onError: keep the in-flight assistant bubble —
            // fill it with the partial streamed text, or an inline ⚠️ error if
            // nothing streamed — rather than dropping it.
            if let Some(partial) = s.pending.take() {
                let text = if partial.trim().is_empty() { format!("⚠️ {msg}") } else { partial };
                s.items.push(Item::Assistant { text, metrics: None });
            }
            s.error = Some(msg.to_owned());
            s.loading = false;
            s.live = None;
            s.last_metrics = None;
            s.generating = false;
        }
        _ => {}
    }
}

fn parse_metrics(m: &serde_json::Value) -> Metrics {
    let u = |k: &str| m.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
    let f = |k: &str| m.get(k).and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    Metrics {
        prompt_tokens: u("promptTokens"),
        prefill_ms: f("prefillMs"),
        gen_tokens: u("genTokens"),
        decode_ms: f("decodeMs"),
        total_ms: f("totalMs"),
        cached_turns: u("cachedTurns"),
    }
}
