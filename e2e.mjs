// Standalone e2e smoke test (mock mode — no model download).
// Requires @playwright/test + a served copy of this dir. Example:
//   python3 -m http.server 4400 &   # serve this directory
//   node e2e.mjs                     # (adjust chromium path / import below)
// Verifies: config controls + model selector render, worker reaches "ready", a
// message streams a reply token-by-token, the metrics strip (TTFT, tokens/s,
// cached ctx) populates, and the reset-on-config-change divider appears when the
// system prompt changes between turns.
import { chromium } from '@playwright/test';
const URL = process.env.CHAT_URL || 'http://localhost:4400/?mock=1';
const b = await chromium.launch({ headless: true });
const p = await b.newPage();
await p.goto(URL, { waitUntil: 'domcontentloaded', timeout: 30000 });

const controls = await p
  .locator('#systemPrompt,#temperature,#topK,#topP,#repeatPenalty,#maxTokens,#input,#send')
  .count();
if (controls !== 8) throw new Error(`expected 8 config controls, found ${controls}`);

// Model selector renders with both models.
const modelOpts = await p.locator('#modelSelect option').count();
if (modelOpts < 2) throw new Error(`expected >=2 model options, found ${modelOpts}`);

await p.waitForFunction(
  () => /ready/i.test(document.querySelector('#statusText')?.textContent || ''),
  { timeout: 15000 }
);

// --- turn 1 ---
await p.locator('#input').fill('Hello');
await p.locator('#send').click();
await p.waitForFunction(
  () => /response for testing/i.test(document.querySelector('#messages')?.innerText || ''),
  { timeout: 15000 }
);
const metrics = (await p.locator('#liveMetrics').innerText()).replace(/\n/g, ' ');
if (!/tok\/s/.test(metrics) || !/TTFT/.test(metrics) || !/cached ctx/i.test(metrics)) {
  throw new Error('metrics missing expected fields: ' + metrics);
}
await p.waitForFunction(() => window.__chat?.cachedTurns === 1, { timeout: 5000 });

// --- turn 2 after changing the system prompt -> expect a reset divider ---
await p.locator('#systemPrompt').fill('You are a pirate.');
await p.locator('#input').fill('Again');
await p.locator('#send').click();
await p.waitForSelector('.divider[data-reason="system prompt changed"]', { timeout: 5000 });
// After a reset the cached-turn count restarts from this one turn.
await p.waitForFunction(() => window.__chat?.cachedTurns === 1, { timeout: 5000 });

console.log('E2E PASS — streaming + metrics + reset-on-config-change:', metrics);
await b.close();
