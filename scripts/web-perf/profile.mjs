import { once } from 'node:events';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { parseArgs } from 'node:util';
import { setTimeout as sleep } from 'node:timers/promises';
import { until, withChromium } from './chromium.mjs';
import { rowCounts, startFixture } from './fixture.mjs';
import { markdown, percentile, summarize } from './report.mjs';
import { matchTouchMotion, measureCoast, scrollDisplacement, verifyScroll } from './scroll.mjs';
import { measureThreadList, threadListMarkdown } from './thread-list.mjs';

const width = 412, height = 915, keyCount = 15, commitCount = 15;
const composer = '[data-evorch-field=composer]';

// Runs before the application script in the fixture page. No product code is patched.
function instrument(threadList, interactionPipeline) {
  const sample = window.webPerf = {
    frames: [], keys: [], commits: [], touches: [], errors: [], wasm: [], firstDraw: null,
    resizeFallback: false, phase: null, scrollMotion: [], drawCount: 0,
  };
  // The input-busy phase (--input-busy): an arriving event closes the gate, so no animation frame
  // runs until the composer has had its input, which is then typed into data not yet drawn.
  const busy = { events: [], inputs: [], closed: false, held: [], eventWaiters: new Map(), drawWaiters: [] };
  sample.busy = busy;
  sample.nextEvent = id => new Promise(resolve => {
    if (busy.events.some(event => event.id === id)) resolve();
    else busy.eventWaiters.set(id, resolve);
  });
  // Resolves with the first drawing frame started after `after` and what the composer showed at
  // the end of that frame, also when it ended before this call.
  sample.nextDraw = after => new Promise(resolve => {
    const answer = frame => resolve({ start: frame.start, end: frame.end, ...frame.composer });
    const drawn = sample.frames.find(f => f.phase === 'input-busy' && f.draws && f.start > after);
    if (drawn) answer(drawn);
    else busy.drawWaiters.push({ after, answer });
  });
  window.addEventListener('error', event => sample.errors.push(event.message));
  window.addEventListener('unhandledrejection', event => sample.errors.push(String(event.reason)));
  window.addEventListener('securitypolicyviolation', event => sample.errors.push(event.violatedDirective));

  const NativeEventSource = window.EventSource;
  window.EventSource = class extends NativeEventSource {
    constructor(...args) {
      super(...args);
      if (threadList) this.addEventListener('subscription_started', () => {
        sample.snapshotReceived = performance.now();
      });
      // Register first so this timestamp precedes the app's handling of the event.
      this.addEventListener('ui_event', event => {
        if (sample.phase === 'input-busy') {
          busy.events.push({ id: event.lastEventId, t: performance.now(), draws: sample.drawCount });
          busy.closed = true;
          busy.eventWaiters.get(event.lastEventId)?.();
        }
        if (sample.phase === 'commits') {
          sample.commits.push({ id: event.lastEventId, t: performance.now() });
        }
      });
    }
  };
  if (threadList) {
    sample.rpc = [];
    sample.wheels = [];
    window.addEventListener('wheel', () => {
      if (sample.phase === 'list-scroll') sample.wheels.push(performance.now());
    }, { capture: true, passive: true });
    const fetch = window.fetch;
    window.fetch = function (url, options) {
      if (url !== '/api/v1/request') return fetch.apply(this, arguments);
      const request = JSON.parse(new TextDecoder().decode(options.body));
      const { type } = request.payload.payload;
      // Detail reads are numerous; instrument only the critical path.
      if (!['read_snapshot', 'list_families', 'get_project_access', 'get_project_discord_status',
        'read_committed_history', 'get_input_receipts'].includes(type)) {
        return fetch.apply(this, arguments);
      }
      const rpc = { type, id: request.request_id, start: performance.now() };
      sample.rpc.push(rpc);
      return fetch.apply(this, arguments).then(response => {
        const arrayBuffer = response.arrayBuffer.bind(response);
        response.arrayBuffer = async () => {
          const buffer = await arrayBuffer();
          rpc.body = performance.now();
          return buffer;
        };
        return response;
      });
    };
    window.addEventListener('pointerup', () => {
      if (sample.phase === 'open') sample.open = performance.now();
    }, { capture: true });
  }

  let frame, probes = [], canvasContext;
  const inputState = () => {
    const field = document.querySelector('[data-evorch-field=composer]');
    const button = document.querySelector('[data-evorch-button=composer-send]');
    return { height: parseFloat(field?.style.height), enabled: button ? !button.disabled : null };
  };
  if (interactionPipeline) {
    // The eframe 0.38 document listener calls this only after it queues the
    // pointer/touch events and sets NeedRepaint. This bounds those operations
    // without rebuilding/instrumenting the Wasm under test.
    const stop = Event.prototype.stopPropagation;
    Event.prototype.stopPropagation = function () {
      if (this.type === 'touchmove' && this.currentTarget === document) {
        const touch = sample.touches.at(-1);
        if (touch?.type === this.type && touch.stamp === this.timeStamp) touch.queued = performance.now();
      }
      return stop.call(this);
    };
  }
  const measureMotion = (current) => {
    // Read the same interior strip after each draw. readPixels synchronizes
    // with the GPU, so do this only in the untimed motion verification phase.
    const gl = canvasContext;
    const columns = 6, columnWidth = 32, width = columns * columnWidth;
    const height = Math.floor(gl.drawingBufferHeight * 0.25);
    const x = Math.floor(gl.drawingBufferWidth * 0.18);
    const y = Math.floor(gl.drawingBufferHeight * 0.24);
    const pixels = new Uint8Array(width * height * 4);
    gl.readPixels(x, y, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    const strip = new Uint8Array(height * columns);
    for (let row = 0; row < height; row++) {
      for (let col = 0; col < columns; col++) {
        let sum = 0;
        for (let i = 0; i < columnWidth; i += 2) sum += pixels[(row * width + col * columnWidth + i) * 4];
        strip[row * columns + col] = sum / (columnWidth / 2);
      }
    }
    // Match the pixels offline to avoid charging the search to later RAFs.
    sample.scrollMotion.push({ start: current.start, t: current.end, strip: btoa(String.fromCharCode(...strip)), columns });
    current.readbackEnd = performance.now();
  };
  const counters = () => probes.map(([, global]) => global.value);
  const raf = window.requestAnimationFrame;
  window.requestAnimationFrame = function (callback) {
    const run = timestamp => {
      if (busy.closed) {
        busy.held.push(run);
        return;
      }
      const current = { timestamp, start: performance.now(), draws: 0, phase: sample.phase };
      const before = probes.length ? counters() : null;
      frame = current;
      try {
        return callback(timestamp);
      } finally {
        current.end = performance.now();
        if (before) current.counters = Object.fromEntries(probes.map(([name, global], i) => [name, global.value - before[i]]));
        if (current.draws && ['input-detail', 'input-wrap'].includes(current.phase)) current.inputState = inputState();
        sample.frames.push(current);
        if (current.draws && ['verify-scroll', 'observe-flick'].includes(current.phase)) measureMotion(current);
        if (current.draws && current.phase === 'input-busy') {
          const field = document.querySelector('[data-evorch-field=composer]');
          const button = document.querySelector('[data-evorch-button=composer-send]');
          current.composer = { value: field?.value, enabled: button ? !button.disabled : null };
          for (const waiter of busy.drawWaiters.filter(w => current.start > w.after)) {
            busy.drawWaiters.splice(busy.drawWaiters.indexOf(waiter), 1);
            waiter.answer(current);
          }
        }
        frame = null;
      }
    };
    return raf.call(this, run);
  };
  const get = HTMLCanvasElement.prototype.getContext;
  const wrapped = new WeakSet();
  HTMLCanvasElement.prototype.getContext = function (type, ...args) {
    const context = get.call(this, type, ...args);
    if (this.id === 'evorch-canvas' && /^webgl2?$/.test(type) && context && !wrapped.has(context)) {
      canvasContext = context;
      wrapped.add(context);
      const draw = context.drawElements;
      context.drawElements = function (...args) {
        sample.firstDraw ??= performance.now();
        if (frame) frame.draws++;
        // Also the paints outside an animation frame (eframe paints from its ResizeObserver).
        sample.drawCount++;
        return draw.apply(this, args);
      };
    }
    return context;
  };
  for (const name of ['instantiateStreaming', 'instantiate']) {
    const instantiate = WebAssembly[name];
    WebAssembly[name] = async function (...args) {
      const start = performance.now();
      try {
        const result = await instantiate.apply(this, args);
        probes = Object.entries(result.instance?.exports ?? result.exports ?? {}).filter(([key]) => key.startsWith('probe_'));
        return result;
      } finally {
        sample.wasm.push({ name, ms: performance.now() - start });
      }
    };
  }
  // CDP can return CSS pixels in devicePixelContentBoxSize. Use eframe's own
  // DPR fallback in that case, rather than measuring a 1x backing store.
  const Native = ResizeObserver;
  window.ResizeObserver = class extends Native {
    constructor(callback) {
      super((entries, observer) => {
        for (const entry of entries) {
          if (entry.target.id === 'evorch-canvas' && devicePixelRatio > 1 &&
              entry.devicePixelContentBoxSize?.[0]?.inlineSize === entry.contentRect.width) {
            sample.resizeFallback = delete ResizeObserverEntry.prototype.devicePixelContentBoxSize;
          }
        }
        callback(entries, observer);
      });
    }
  };
  for (const type of ['keydown', 'input']) {
    window.addEventListener(type, event => {
      if (event.target.dataset?.evorchField !== 'composer') return;
      if (sample.phase === 'input-busy' && type === 'input') {
        busy.inputs.push({ t: performance.now(), value: event.target.value, draws: sample.drawCount });
        // Through the browser's own requestAnimationFrame: after the app has handled this input.
        busy.closed = false;
        for (const run of busy.held.splice(0)) raf.call(window, run);
      }
      if (sample.phase === 'input') {
        sample.keys.push({ type, t: performance.now(), key: event.key, length: event.target.value.length });
      } else if (['input-detail', 'input-wrap'].includes(sample.phase)) {
        (sample.detailKeys ??= []).push({ type, phase: sample.phase, t: performance.now(), key: event.key, length: event.target.value.length,
          inputType: event.inputType, previous: type === 'keydown' ? inputState() : undefined });
      }
    }, { capture: true });
  }
  for (const type of ['touchstart', 'touchmove', 'touchend', 'touchcancel']) {
    window.addEventListener(type, event => {
      if (!['scroll', 'verify-scroll', 'flick', 'observe-flick', 'flick-at-end'].includes(sample.phase)) return;
      sample.touches.push({
        type, phase: sample.phase === 'observe-flick' ? 'flick' : sample.phase,
        t: performance.now(), stamp: event.timeStamp,
        target: event.target.id || event.target.tagName,
        cancelable: event.cancelable,
      });
    }, { capture: true, passive: true });
  }
}

function matchStrips(frames) {
  let previous;
  return frames.map(({ strip, columns, ...frame }) => {
    const current = Buffer.from(strip, 'base64');
    const px = previous ? scrollDisplacement(previous, current, columns) : null;
    previous = current;
    return { ...frame, px };
  });
}

// Types 15 keys, each after a committed row has reached the page and before any frame has drawn
// it. Throws unless every key was typed in that order, appears exactly once and Send is enabled.
// Every wait is a page event; the CDP reply timeout only ends a hung run.
async function inputBusy(page, fixture, firstRow) {
  const before = await page.js(`(() => {
    const field = document.querySelector(${JSON.stringify(composer)});
    field.focus();
    field.setSelectionRange(field.value.length, field.value.length);
    webPerf.phase = 'input-busy';
    return field.value;
  })()`);
  let expected = before, last;
  const ids = [], latencies = [];
  for (let i = 0; i < keyCount; i++) {
    const key = String.fromCharCode(97 + i);
    const info = { key, code: 'Key' + key.toUpperCase(), windowsVirtualKeyCode: 65 + i };
    const id = fixture.publish(firstRow + i);
    ids.push(id);
    await page.js(`webPerf.nextEvent(${JSON.stringify(id)})`);
    await page.call('Input.dispatchKeyEvent', { type: 'keyDown', ...info, text: key, unmodifiedText: key });
    await page.call('Input.dispatchKeyEvent', { type: 'keyUp', ...info });
    expected += key;
    const inputs = await page.js('webPerf.busy.inputs.length');
    if (inputs !== i + 1) throw new Error(`input-busy: ${inputs} composer inputs after key ${i + 1}`);
    last = await page.js(`webPerf.nextDraw(webPerf.busy.inputs[${i}].t)`);
  }
  const { events, inputs, frames } = await page.js(`(() => {
    webPerf.phase = null;
    return {
      events: webPerf.busy.events, inputs: webPerf.busy.inputs,
      frames: webPerf.frames.filter(f => f.phase === 'input-busy' && f.draws),
    };
  })()`);
  if (events.length !== keyCount || events.some((event, i) => event.id !== ids[i])) {
    throw new Error(`input-busy: ${events.length} events for ${keyCount} keys, or out of order`);
  }
  events.forEach((event, i) => {
    const input = inputs[i];
    const between = frames.filter(f => f.end > event.t && f.start < input.t);
    const next = frames.find(f => f.start > input.t);
    if (!(event.t < input.t) || between.length || event.draws !== input.draws || !next) {
      throw new Error(`input-busy: key ${i + 1} was not typed before the row was drawn ` +
        `(${JSON.stringify({ event, input, between: between.length, next: next?.start })})`);
    }
    latencies.push(next.end - input.t);
  });
  if (last.value !== expected || last.enabled !== true) {
    throw new Error(`input-busy: composer ${JSON.stringify(last)} is not ${JSON.stringify(expected)} with Send enabled`);
  }
  return { keys: keyCount, inputToDraw: percentile(latencies) };
}

async function measure(cdp, fixture, rate, rows, options, prefix) {
  const { dpr } = options;
  const page = await cdp.freshPage();
  const cleanup = [];
  const traceEvents = [], profiles = {}, windows = {};
  let tracing = false;
  try {
    let lastEvent;
    cleanup.push(page.on('Network.eventSourceMessageReceived', ({ eventId }) => { lastEvent = eventId; }));
    await page.call('Page.enable');
    await page.call('Network.enable');
    await page.call('Network.setCacheDisabled', { cacheDisabled: true });
    await page.call('Emulation.setDeviceMetricsOverride', { mobile: true, width, height, deviceScaleFactor: dpr });
    await page.call('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 5 });
    await page.call('Emulation.setCPUThrottlingRate', { rate });
    await page.call('Page.addScriptToEvaluateOnNewDocument', {
      source: `(${instrument.toString()})(${Boolean(fixture.threadCount)}, ${Boolean(options.interactionPipeline)})`,
    });
    await page.call('Page.navigate', { url: fixture.url });

    const state = () => page.js(`(() => {
      const s = window.webPerf;
      const c = document.getElementById('evorch-canvas');
      return s && {
        firstDraw: s.firstDraw, lastDraw: s.frames.findLast(f => f.draws > 0)?.end,
        now: performance.now(), errors: s.errors, coarse: matchMedia('(pointer: coarse)').matches,
        composer: Boolean(document.querySelector(${JSON.stringify(composer)})),
        viewport: [innerWidth, innerHeight, devicePixelRatio], canvas: c && [c.width, c.height],
      };
    })()`);
    const stateChecked = async () => {
      const status = await state();
      const errors = [...fixture.failures, ...(status?.errors ?? [])];
      if (errors.length) throw new Error(errors.join('\n'));
      return status;
    };
    if (fixture.threadCount) {
      return await measureThreadList(page, fixture, stateChecked, options, prefix, dpr);
    }
    const start = await until(async () => {
      const status = await stateChecked();
      return status?.firstDraw != null && status?.composer && lastEvent === '7:1' &&
        fixture.requests.some(request => request.kind === 'read_committed_history') &&
        fixture.quietMs() >= 1200 && status;
    }, 'Startup did not settle (check the protocol version, history and fixture query log)');
    if (!start.coarse || start.viewport[0] !== width || start.viewport[1] !== height ||
        start.canvas?.some((n, i) => Math.abs(n - [width, height][i] * dpr) > 1) || !start.canvas) {
      throw new Error(`Unexpected mobile viewport/backing store: ${JSON.stringify(start)}`);
    }
    const startup = { requests: fixture.requests.slice(), transfers: fixture.transfers.slice() };

    if (rows > 50) {
      let end;
      const replayStart = (await state()).now;
      for (let i = 50; i < rows; i++) end = fixture.publish(i);
      await until(async () => {
        if (lastEvent !== end) return false;
        // CDP confirms transport delivery, not apply. Wait for a subsequent canvas
        // draw before the warmup (but do not require quiescence: idle repaint is measured).
        const status = await stateChecked();
        return status.lastDraw > replayStart;
      }, `Replay did not settle after ${rows - 50} commits`);
    }
    const wheelPoint = { x: 156, y: 550 };
    const wheel = deltaY => page.call('Input.dispatchMouseEvent', {
      type: 'mouseWheel', ...wheelPoint, deltaY, deltaX: 0,
    });
    const wheelToEnd = async () => {
      if (options.scrollInput === 'touch') {
        return page.call('Input.dispatchMouseEvent', {
          type: 'mouseWheel', x: 80, y: 550, deltaY: 90_000, deltaX: 0,
        });
      }
      // eframe's wheel handler forwards the delta, not its pointer position.
      await page.call('Input.dispatchMouseEvent', { type: 'mouseMoved', ...wheelPoint });
      await wheel(1_000_000);
    };
    await wheelToEnd();
    // Deliberate warmup/activity spacing, not a pass/fail timing assertion.
    await sleep(900);
    if (options.screenshots) {
      const { data } = await page.call('Page.captureScreenshot', { format: 'png' });
      await writeFile(`${prefix}.png`, Buffer.from(data, 'base64'));
    }
    const verifiedTouch = options.scrollInput === 'verified-touch';
    const touch = (type, y) => page.call('Input.dispatchTouchEvent', {
      type, touchPoints: y === undefined ? [] : [{ x: 156, y, id: 1 }],
    });
    const scrollStimulus = async () => {
      for (let i = 0; i < 8; i++) {
        const [top, bottom] = verifiedTouch ? [460, 640] : [550, 695];
        const from = i % 2 ? bottom : top, delta = i % 2 ? top - bottom : bottom - top;
        if (options.scrollInput !== 'wheel') await touch('touchStart', from);
        for (let step = 1; step <= 12; step++) {
          if (options.scrollInput !== 'wheel') await touch('touchMove', Math.round(from + delta * step / 12));
          else await wheel(i % 2 ? 34 : -34);
          await sleep(12);
        }
        if (verifiedTouch) await sleep(180); // steady drag: lift only after coming to a rest
        if (options.scrollInput !== 'wheel') await touch('touchEnd');
        await sleep(verifiedTouch ? 220 : 140);
      }
    };
    let scrollProof = null, verifiedMotion = null, touchLatency = null, flick = null, flickMotion = null;
    if (options.scrollInput !== 'touch') {
      await page.js("webPerf.phase = 'verify-scroll'");
      try {
        await scrollStimulus();
        verifiedMotion = matchStrips(await page.js('webPerf.phase = null; webPerf.scrollMotion.splice(0)'));
        scrollProof = verifyScroll(verifiedMotion, dpr);
        if (verifiedTouch) {
          const events = await page.js("webPerf.touches.filter(e => e.phase === 'verify-scroll')");
          touchLatency = matchTouchMotion(events, verifiedMotion);
        }
      } finally {
        await page.js('webPerf.phase = null');
      }
      await wheelToEnd();
      await sleep(900);
    }
    if (verifiedTouch) {
      // CDP round trips can leave >100ms between synthetic moves under
      // throttling. For the coast check drive the same DOM handlers with one
      // touch sample per RAF instead, so egui observes a deliberate flick.
      await page.js(`(async () => {
        webPerf.phase = 'flick';
        const canvas = document.getElementById('evorch-canvas');
        const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
        const send = (type, y) => {
          const p = new Touch({ identifier: 1, target: canvas, clientX: 156, clientY: y });
          const touches = type === 'touchend' ? [] : [p];
          canvas.dispatchEvent(new TouchEvent(type, { bubbles: true, cancelable: true, touches, changedTouches: [p] }));
        };
        send('touchstart', 460);
        for (let i = 1; i <= 8; i++) {
          await frame();
          send('touchmove', 460 + 20 * i);
        }
        await frame();
        webPerf.phase = 'observe-flick';
        send('touchend', 620);
        for (let i = 0; i < 6; i++) await frame();
        send('touchstart', 530);
        for (const y of [532, 535]) {
          await frame();
          send('touchmove', y);
        }
        await frame();
        send('touchend', 535);
        for (let i = 0; i < 9; i++) await frame();
        webPerf.phase = null;
      })()`);
      const events = await page.js("webPerf.touches.filter(e => e.phase === 'flick')");
      const lifted = events.find(e => e.type === 'touchend')?.t;
      const tap = events.filter(e => e.type === 'touchstart')[1]?.t;
      const tapped = events.filter(e => e.type === 'touchend')[1]?.t;
      if (![lifted, tap, tapped].every(Number.isFinite)) throw new Error('Missing flick or tap');
      flickMotion = matchStrips(await page.js('webPerf.scrollMotion.splice(0)'));
      const after = (start, end) => flickMotion.filter(p => p.start >= start && p.t < end);
      const released = after(lifted, tap);
      const stopped = after(tapped, Infinity);
      const flickFrames = await page.js("webPerf.frames.filter(f => f.draws && ['flick', 'observe-flick'].includes(f.phase))");
      const liftRaf = flickFrames.find(f => f.start >= lifted)?.start;
      flick = {
        release: measureCoast(released, dpr), tap: measureCoast(stopped, dpr), events,
        preLiftDrawingRafs: flickFrames.filter(f => f.start < lifted).map(f => f.start),
        liftRaf, preLiftDrawingRafsWithin100Ms: flickFrames.filter(f => f.start < lifted && f.start >= liftRaf - 100).length,
      };
      await wheelToEnd();
      await sleep(900);
      // At the bottom, a swipe further toward the end must not keep drawing.
      // Use a separate capture without readback, which can itself change the release speed.
      flick.atEnd = await page.js(`(async () => {
        webPerf.phase = 'flick-at-end';
        const canvas = document.getElementById('evorch-canvas');
        const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
        const send = (type, y) => {
          const p = new Touch({ identifier: 1, target: canvas, clientX: 156, clientY: y });
          const touches = type === 'touchend' ? [] : [p];
          canvas.dispatchEvent(new TouchEvent(type, { bubbles: true, cancelable: true, touches, changedTouches: [p] }));
        };
        send('touchstart', 620);
        for (let i = 1; i <= 8; i++) {
          await frame();
          send('touchmove', 620 - 20 * i);
        }
        await frame();
        send('touchend', 460);
        const lift = webPerf.touches.at(-1).t;
        const observationMs = 4200;
        await new Promise(resolve => setTimeout(resolve, observationMs));
        const draws = webPerf.frames.filter(f => f.phase === 'flick-at-end' && f.draws && f.start >= lift);
        webPerf.phase = null;
        return { observationMs, drawingRafs: draws.length, lastDrawMs: draws.length ? draws.at(-1).end - lift : null };
      })()`);
    }

    const onTrace = ({ value }) => traceEvents.push(...value);
    cdp.on('Tracing.dataCollected', onTrace);
    cleanup.push(() => cdp.off('Tracing.dataCollected', onTrace));
    await cdp.call('Tracing.start', { categories: 'devtools.timeline,blink.user_timing,v8', transferMode: 'ReportEvents' });
    tracing = true;
    if (options.cpuProfile) {
      await page.call('Profiler.enable');
      await page.call('Profiler.setSamplingInterval', { interval: 1000 });
    }
    async function phase(name, work) {
      const start = await page.js(`webPerf.phase = '${name}'; performance.mark('web-perf:${name}').startTime`);
      if (options.cpuProfile) await page.call('Profiler.start');
      await work();
      const end = await page.js('webPerf.phase = null; performance.now()');
      if (options.cpuProfile) profiles[name] = (await page.call('Profiler.stop')).profile;
      windows[name] = [start, end];
    }
    await phase('idle', () => sleep(1900));
    await phase('scroll', scrollStimulus);
    await wheelToEnd();
    await sleep(730);
    await page.js(`document.querySelector(${JSON.stringify(composer)}).focus()`);
    await sleep(520);
    await phase('input', async () => {
      for (let i = 0; i < keyCount; i++) {
        const key = String.fromCharCode(97 + i);
        const info = { key, code: 'Key' + key.toUpperCase(), windowsVirtualKeyCode: 65 + i };
        await page.call('Input.dispatchKeyEvent', { type: 'keyDown', ...info, text: key, unmodifiedText: key });
        await page.call('Input.dispatchKeyEvent', { type: 'keyUp', ...info });
        await sleep(440);
      }
    });
    if (options.interactionPipeline) {
      const key = async (name, code, vk, text = undefined) => {
        const fields = { key: name, code, windowsVirtualKeyCode: vk };
        await page.call('Input.dispatchKeyEvent', { type: 'keyDown', ...fields, text });
        await page.call('Input.dispatchKeyEvent', { type: 'keyUp', ...fields });
      };
      const fieldState = () => page.js(`(() => {
        const e = document.querySelector(${JSON.stringify(composer)});
        const b = document.querySelector('[data-evorch-button=composer-send]');
        return { len: e.value.length, height: parseFloat(e.style.height), enabled: !b.disabled };
      })()`);
      const word = length => page.call('Input.insertText', { text: 'w'.repeat(length) });
      const clear = async () => {
        await page.js(`document.querySelector(${JSON.stringify(composer)}).select()`);
        await key('Backspace', 'Backspace', 8);
        return until(async () => {
          const s = await fieldState();
          return s.len === 0 && !s.enabled && s;
        }, 'Composer did not settle empty');
      };
      const empty = await clear();
      // Find a one-character wrap at the live text width, outside the timing
      // phase. Only the subsequent single physical-style keys are measured.
      let lo = 1, hi = 96;
      while (hi - lo > 1) {
        const n = (hi + lo) >> 1;
        await clear();
        await word(n);
        await until(async () => (await fieldState()).enabled, 'Composer did not mirror prefill');
        await sleep(220);
        if ((await fieldState()).height > empty.height) hi = n;
        else lo = n;
      }
      await clear();
      await phase('input-detail', async () => {
        for (let i = 0; i < 5; i++) {
          await key('w', 'KeyW', 87, 'w');
          await until(async () => (await fieldState()).enabled, 'First key did not enable Send');
          await sleep(220);
          await key('Backspace', 'Backspace', 8);
          await until(async () => !(await fieldState()).enabled, 'Delete did not disable Send');
          await sleep(220);
        }
      });
      await word(lo);
      await until(async () => (await fieldState()).enabled, 'Composer did not mirror wrap prefill');
      await sleep(220);
      await phase('input-wrap', async () => {
        // Use the same probe for both phases; record the wrap boundary separately.
        for (let i = 0; i < 5; i++) {
          await key('w', 'KeyW', 87, 'w');
          await until(async () => (await fieldState()).height > empty.height, 'Key did not grow composer');
          await sleep(220);
          await key('Backspace', 'Backspace', 8);
          await until(async () => (await fieldState()).height === empty.height, 'Delete did not shrink composer');
          await sleep(220);
        }
      });
    }
    await page.js('document.activeElement.blur()');
    await sleep(530);
    const commitIds = [];
    await phase('commits', async () => {
      for (let i = 0; i < commitCount; i++) {
        commitIds.push(fixture.publish(rows + i));
        await sleep(500);
      }
      await until(() => lastEvent === commitIds.at(-1), 'Missing final committed SSE event');
    });
    const completed = once(cdp, 'Tracing.tracingComplete', { signal: AbortSignal.timeout(60_000) });
    await cdp.call('Tracing.end');
    await completed;
    tracing = false;
    const browser = await page.js('webPerf');
    await stateChecked();
    if (browser.keys.filter(e => e.type === 'keydown').length !== keyCount ||
        browser.keys.filter(e => e.type === 'input').length !== keyCount ||
        browser.keys.at(-1)?.length !== keyCount ||
      (options.scrollInput !== 'wheel' &&
        browser.touches.filter(e => e.phase === 'scroll' && e.type === 'touchstart').length !== 8)) {
      throw new Error('Not all synthetic key/touch events reached the measured page');
    }
    if (browser.commits.length !== commitIds.length ||
        browser.commits.some(({ id }, i) => id !== commitIds[i])) {
      throw new Error('Not all measured SSE commits reached the page in order in the commits phase');
    }
    // After the trace and its checks: this phase commits more rows.
    const busy = options.inputBusy ? await inputBusy(page, fixture, rows + commitCount) : undefined;
    const raw = {
      inputBusy: busy,
      digest: fixture.digest, diagnostic: fixture.diagnostic, rows, rate, viewport: start.viewport, canvas: start.canvas,
      startup, afterStartupRequests: fixture.requests.slice(startup.requests.length),
      keyCount, commitCount, scrollInput: options.scrollInput, scrollProof, verifiedMotion, touchLatency, flick, flickMotion,
      windows, browser, profiles,
    };
    await writeFile(`${prefix}.json`, JSON.stringify(raw));
    await writeFile(`${prefix}.trace.json`, JSON.stringify({ traceEvents }));
    return { ...summarize(raw, traceEvents), ...(busy ? { inputBusy: busy } : {}) };
  } catch (error) {
    const counts = new Map();
    for (const { kind } of fixture.requests) counts.set(kind, (counts.get(kind) ?? 0) + 1);
    throw new Error(`${error.message}; fixture POSTs: ${JSON.stringify(Object.fromEntries(counts))}`, { cause: error });
  } finally {
    if (tracing) await cdp.call('Tracing.end').catch(() => {});
    for (const remove of cleanup) remove();
    await page.close();
  }
}

async function main() {
  const { values: args } = parseArgs({ options: {
    base: { type: 'string' }, head: { type: 'string' }, dist: { type: 'string' },
    out: { type: 'string' }, chromium: { type: 'string', default: 'chromium' },
    fixture: { type: 'string', multiple: true }, cpu: { type: 'string', multiple: true },
    protocol: { type: 'string', default: '56' }, 'base-protocol': { type: 'string' }, 'no-sandbox': { type: 'boolean' },
    dpr: { type: 'string', default: '2.6' },
    'scroll-input': { type: 'string', default: 'wheel' },
    'interaction-pipeline': { type: 'boolean' },
    'cpu-profile': { type: 'boolean' }, screenshots: { type: 'boolean' }, help: { type: 'boolean' },
    'input-busy': { type: 'boolean' },
  } });
  if (args.help) {
    console.log(`Usage: node scripts/web-perf/profile.mjs (--dist DIR | --base DIR --head DIR) --out NEW_DIR
  [--fixture control50|replay250|replay1000|list500|list2000] [--cpu 1|4|6] (repeatable)
  [--scroll-input wheel|touch|verified-touch] [--dpr 1|2.6] [--chromium EXE] [--no-sandbox]
  [--protocol N] [--base-protocol N] [--cpu-profile] [--screenshots] [--interaction-pipeline]
  [--input-busy]`);
    return;
  }
  const builds = args.dist ? [['single', args.dist]] : [['base', args.base], ['head', args.head]];
  if (!args.out || builds.some(([, path]) => !path) || (args.dist && (args.base || args.head))) {
    throw new Error('Use --dist or both --base and --head, and a new --out directory (see --help)');
  }
  const fixtures = args.fixture ?? (args['input-busy'] ? ['replay1000'] : ['control50', 'replay250']);
  if (args['input-busy'] && !fixtures.includes('replay1000')) {
    throw new Error('--input-busy runs on the replay1000 fixture');
  }
  const listFixtures = { list500: 500, list2000: 2000 };
  const rates = (args.cpu ?? ['4', '6']).map(Number);
  const dpr = Number(args.dpr);
  const protocol = Number(args.protocol);
  const baseProtocol = Number(args['base-protocol'] ?? args.protocol);
  const scrollInput = args['scroll-input'];
  if (!['wheel', 'touch', 'verified-touch'].includes(scrollInput)) {
    throw new Error('Invalid --scroll-input: expected wheel, touch or verified-touch');
  }
  if (fixtures.some(name => !Object.hasOwn(rowCounts, name) && !Object.hasOwn(listFixtures, name)) ||
      (scrollInput !== 'wheel' && fixtures.some(name => Object.hasOwn(listFixtures, name))) ||
      rates.some(rate => ![1, 4, 6].includes(rate)) || ![1, 2.6].includes(dpr) ||
      ![protocol, baseProtocol].every(v => Number.isSafeInteger(v) && v > 0) ||
      new Set(fixtures).size !== fixtures.length || new Set(rates).size !== rates.length) {
    throw new Error('Invalid or duplicate --fixture/--cpu values, or invalid --dpr/--protocol (see --help)');
  }
  await mkdir(args.out);
  await withChromium({ chromium: args.chromium, noSandbox: args['no-sandbox'] }, async cdp => {
    const version = (await cdp.call('Browser.getVersion')).product;
    const results = [];
    for (const name of fixtures) {
      for (const rate of rates) {
        for (const [label, dist] of builds) {
          const prefix = join(args.out, `${label}-${name}-${rate}x`);
          console.error(`Measuring ${label} / ${name} / ${rate}x on ${version}`);
          const fixture = await startFixture(dist, label === 'base' ? baseProtocol : protocol, {
            includeQuestion: scrollInput === 'touch', threadCount: listFixtures[name],
          });
          try {
            if (fixture.diagnostic && builds.length !== 1) throw new Error('Cannot compare a diagnostic dist');
            const result = await measure(cdp, fixture, rate, rowCounts[name], {
              cpuProfile: args['cpu-profile'], screenshots: args.screenshots, scrollInput, rate, dpr,
              interactionPipeline: args['interaction-pipeline'],
              inputBusy: args['input-busy'] && name === 'replay1000',
            }, prefix);
            results.push({ label, fixture: name, ...result });
          } finally {
            fixture.close();
          }
        }
      }
    }
    const transcript = results.filter(r => !r.threads);
    const lists = results.filter(r => r.threads);
    const typed = results.filter(r => r.inputBusy).map(r => `input-busy ${r.label} ${r.fixture}: ` +
      `${r.inputBusy.keys} keys typed before their rows were drawn, none lost or repeated; ` +
      `input to draw p50 ${r.inputBusy.inputToDraw.p50} ms, p95 ${r.inputBusy.inputToDraw.p95} ms\n`).join('');
    const table = `Chromium: ${version}\n\n${transcript.length ? markdown(transcript) : ''}${lists.length ? threadListMarkdown(lists) : ''}${typed}`;
    await writeFile(join(args.out, 'summary.json'), JSON.stringify({ version, dpr, protocol, baseProtocol, results }, null, 2) + '\n');
    await writeFile(join(args.out, 'summary.md'), table);
    console.log(table);
  });
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
