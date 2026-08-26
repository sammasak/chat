// Inference Web Worker entry. Loads the same wasm module as the main app and
// runs the native BitNet generate loop off the UI thread.
import init, { start_worker } from "./app.js";

await init();
start_worker();
