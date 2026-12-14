import assert from 'node:assert/strict';
import test from 'node:test';
import { percentile, summarize } from './report.mjs';

test('nearest-rank percentiles distinguish zero from no observation', () => {
  assert.deepEqual(percentile([]), { n: 0, p50: null, p95: null });
  assert.deepEqual(percentile([9, 0]), { n: 2, p50: 0, p95: 9 });
});

test('input metrics exclude other renderers and never borrow the next key’s paint', () => {
  const raw = {
    startup: { transfers: [], requests: [{ requestBytes: 5, responseBytes: 12 }] },
    windows: { input: [0, 100], idle: [100, 300] },
    commitCount: 15,
    browser: {
      keys: [{ type: 'keydown', t: 5 }, { type: 'keydown', t: 60 }],
      touches: [], wasm: [],
      frames: [
        { phase: 'input', draws: 0, start: 20, end: 21 },
        { phase: 'input', draws: 2, start: 70, end: 80 },
        { phase: 'idle', draws: 0, start: 120, end: 121 },
      ],
    },
  };
  const trace = [
    { name: 'web-perf:input', ts: 1_000_000, pid: 1, tid: 1, args: { data: { startTime: 0 } } },
    { name: 'Paint', ph: 'X', ts: 1_011_000, dur: 2000, pid: 2, tid: 1 },
    { name: 'Paint', ph: 'X', ts: 1_082_000, dur: 2000, pid: 1, tid: 1 },
    { name: 'Paint', ph: 'X', ts: 1_092_000, dur: 1000, pid: 1, tid: 1 },
  ];
  const result = summarize(raw, trace);
  assert.deepEqual(result.input.paintsPerKey, [0, 1]);
  assert.deepEqual(result.input.keyToBlinkMs, { n: 1, p50: 24, p95: 24 });
  assert.deepEqual(result.input.keyToCanvasMs, { n: 1, p50: 20, p95: 20 });
  assert.equal(result.idle.paints, 0);
  assert.equal(result.startup.posts, 1);
  assert.equal(result.startup.postResponseBytes, 12);
});
