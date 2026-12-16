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
    { name: 'Paint', ph: 'X', ts: 1_011_000, dur: 2000, pid: 2, tid: 1, args: { data: { nodeName: 'TEXTAREA' } } },
    { name: 'Paint', ph: 'X', ts: 1_014_000, dur: 1000, pid: 1, tid: 1, args: { data: { nodeName: 'BUTTON' } } },
    { name: 'Paint', ph: 'X', ts: 1_082_000, dur: 2000, pid: 1, tid: 1, args: { data: { nodeName: 'TEXTAREA' } } },
    { name: 'Paint', ph: 'X', ts: 1_092_000, dur: 1000, pid: 1, tid: 1, args: { data: { nodeName: 'TEXTAREA' } } },
  ];
  const result = summarize(raw, trace);
  assert.deepEqual(result.input.paintsPerKey, [0, 1]);
  assert.deepEqual(result.input.keyToBlinkMs, { n: 1, p50: 24, p95: 24 });
  assert.deepEqual(result.input.keyToCanvasMs, { n: 1, p50: 20, p95: 20 });
  assert.equal(result.idle.paints, 0);
  assert.equal(result.startup.posts, 1);
  assert.equal(result.startup.postResponseBytes, 12);
});

test('commit latency uses the first drawing RAF before the next event; paint count includes extras', () => {
  const frame = (start, end, draws = 1) => ({ phase: 'commits', start, end, draws });
  const raw = {
    startup: { transfers: [], requests: [] },
    windows: { input: [0, 100], idle: [100, 300], commits: [300, 500] },
    commitCount: 3,
    browser: {
      keys: [], touches: [], wasm: [],
      commits: [{ t: 310 }, { t: 350 }, { t: 410 }],
      frames: [
        frame(303, 305), frame(320, 330, 0), frame(355, 380),
        frame(420, 430), frame(440, 450, 2),
      ],
    },
  };
  const trace = [
    { name: 'web-perf:input', ts: 1_000_000, pid: 1, tid: 1, args: { data: { startTime: 0 } } },
  ];
  assert.deepEqual(summarize(raw, trace).commits, {
    events: 3, paints: 4, eventToCanvasMs: { n: 2, p50: 20, p95: 30 },
  });
});

test('pipeline distinguishes queued touch from its drawing RAF and counts only the edited composer state', () => {
  const raw = {
    startup: { transfers: [], requests: [] },
    windows: { input: [0, 100], idle: [100, 300] },
    browser: {
      keys: [], wasm: [],
      touches: [
        { phase: 'scroll', type: 'touchmove', stamp: 310, t: 323, queued: 324, cancelable: true },
        { phase: 'scroll', type: 'touchmove', stamp: 311, t: 325, queued: 327 },
      ],
      detailKeys: [
        { phase: 'input-detail', type: 'keydown', key: 'w', t: 5, previous: { enabled: false } },
        { phase: 'input-detail', type: 'input', t: 8 },
        { phase: 'input-detail', type: 'keydown', key: 'Backspace', t: 25, previous: { enabled: true } },
        { phase: 'input-detail', type: 'input', t: 28 },
      ],
      frames: [
        { phase: 'input-detail', start: 6, end: 7, draws: 1, inputState: { enabled: true } },
        { phase: 'input-detail', start: 10, end: 11, draws: 1, inputState: { enabled: null } },
        { phase: 'input-detail', start: 16, end: 24, draws: 1, inputState: { enabled: true } },
        { phase: 'input-detail', start: 32, end: 38, draws: 1, inputState: { enabled: true } },
        { phase: 'scroll', start: 330, end: 332, draws: 0 },
        { phase: 'scroll', start: 340, end: 346, draws: 1 },
      ],
    },
  };
  const trace = [
    { name: 'web-perf:input', ts: 1_000_000, pid: 1, tid: 1, args: { data: { startTime: 0 } } },
  ];
  const pipeline = summarize(raw, trace).interactionPipeline;
  assert.equal(pipeline.scrollWithoutReadback.queued, 2);
  assert.equal(pipeline.scrollWithoutReadback.cancelable, 1);
  assert.deepEqual(pipeline.scrollWithoutReadback.queuedToRaf, percentile([3]));
  assert.deepEqual(pipeline.scrollWithoutReadback.queuedToDraw, percentile([19]));
  assert.deepEqual(pipeline.scrollWithoutReadback.skippedRafs, percentile([1]));
  assert.deepEqual(pipeline.send.w.keyToChange, percentile([19]));
  assert.deepEqual(pipeline.send.w.inputToChange, percentile([16]));
  assert.deepEqual(pipeline.send.Backspace.keyToChange, percentile([]));
});
