//! Static-WASM BitNet chat in egui.
//!
//! One wasm binary with two entry points:
//! - [`start_app`] runs on the main thread and mounts the eframe UI on the canvas.
//! - [`start_worker`] runs inside a Web Worker and drives native BitNet inference,
//!   streaming tokens back to the UI thread via `postMessage`.
//!
//! Built for `wasm32-unknown-unknown` and post-processed with
//! `wasm-bindgen --target web`. The panic hook is installed by the `bitnet-wasm`
//! dependency's own `#[wasm_bindgen(start)]`, so this crate declares no `start`.

mod app;
mod worker;

use wasm_bindgen::prelude::*;

/// Main-thread entry: mount the egui chat UI on `#the_canvas_id`.
#[wasm_bindgen]
pub fn start_app() -> Result<(), JsValue> {
    use wasm_bindgen::JsCast as _;
    let web_options = eframe::WebOptions::default();

    wasm_bindgen_futures::spawn_local(async {
        let document = web_sys::window()
            .expect("no window")
            .document()
            .expect("no document");
        let canvas = document
            .get_element_by_id("the_canvas_id")
            .expect("missing #the_canvas_id")
            .dyn_into::<web_sys::HtmlCanvasElement>()
            .expect("#the_canvas_id is not a canvas");

        eframe::WebRunner::new()
            .start(
                canvas,
                web_options,
                Box::new(|cc| Ok(Box::new(app::ChatApp::new(cc)))),
            )
            .await
            .expect("failed to start eframe");
    });

    Ok(())
}

/// Web-Worker entry: install the message handler that loads the model and runs
/// inference. Called from `worker.js` after the wasm module initialises.
#[wasm_bindgen]
pub fn start_worker() {
    worker::run();
}
