export function percentile(samples) {
  const sorted = samples.filter(Number.isFinite).sort((a, b) => a - b);
  const at = p => sorted.length ? Math.round(sorted[Math.ceil(sorted.length * p) - 1] * 100) / 100 : null;
  return { n: sorted.length, p50: at(0.5), p95: at(0.95) };
}

export function traceWindow(raw, trace, phase) {
  const mark = trace.find(event => event.name === `web-perf:${phase}` && Number.isFinite(event.args?.data?.startTime));
  if (!mark) throw new Error(`Missing Chromium trace clock anchor for ${phase}`);
  const origin = mark.ts - mark.args.data.startTime * 1000;
  return { origin, events: trace.filter(e => e.pid === mark.pid && e.tid === mark.tid) };
}

function interactionPipeline(raw) {
  const { frames, touches, detailKeys } = raw.browser;
  if (!detailKeys) return undefined;
  const scroll = phase => {
    const events = touches.filter(touch => touch.phase === phase);
    const callbacks = frames.filter(frame => frame.phase === phase);
    const moves = events.filter(touch => touch.type === 'touchmove');
    const drawing = callbacks.filter(frame => frame.draws);
    const samples = new Map();
    for (let i = 0; i < events.length; i++) {
      const event = events[i];
      if (!Number.isFinite(event.queued)) continue;
      const raf = callbacks.find(frame => frame.start >= event.queued);
      const draw = drawing.find(frame => frame.start >= event.queued);
      // A newer sample in this drawing callback supersedes the older one.
      if (draw && (events[i + 1]?.t ?? Infinity) > draw.start) {
        samples.set(draw, { event, raf });
      }
    }
    return {
      moves: moves.length,
      cancelable: moves.filter(move => move.cancelable).length,
      queued: moves.filter(move => Number.isFinite(move.queued)).length,
      stampToCapture: percentile(moves.map(move => move.t - move.stamp)),
      captureToQueued: percentile(moves.map(move => move.queued - move.t)),
      queuedToRaf: percentile([...samples.values()].map(({ event, raf }) => raf.start - event.queued)),
      skippedRafs: percentile([...samples].map(([draw, { event }]) =>
        callbacks.filter(frame => frame.start >= event.queued && frame.start < draw.start).length)),
      queuedToDraw: percentile([...samples].map(([draw, { event }]) => draw.end - event.queued)),
      drawWork: percentile(drawing.map(draw => draw.end - draw.start)),
      readbackWork: percentile(drawing.map(draw => draw.readbackEnd - draw.end)),
    };
  };
  const stateChanges = (phase, field) => {
    const keys = detailKeys.filter(e => e.phase === phase && e.type === 'keydown');
    const input = detailKeys.filter(e => e.phase === phase && e.type === 'input');
    const painted = frames.filter(f => f.phase === phase && f.inputState);
    const samples = keys.map((key, i) => {
      const end = keys[i + 1]?.t ?? Infinity;
      const edit = input.find(e => e.t >= key.t && e.t < end);
      const valid = value => typeof value === 'boolean' || Number.isFinite(value);
      const paint = edit && valid(key.previous[field]) && painted.find(f => f.start >= edit.t && f.end < end &&
        valid(f.inputState[field]) &&
        f.inputState[field] !== key.previous[field]);
      return { key: key.key, keyToChange: paint?.end - key.t, inputToChange: paint?.end - edit?.t };
    });
    return Object.fromEntries(['w', 'Backspace'].map(key => {
      const subset = samples.filter(sample => sample.key === key);
      return [key, { total: subset.length, keyToChange: percentile(subset.map(s => s.keyToChange)),
        inputToChange: percentile(subset.map(s => s.inputToChange)) }];
    }));
  };
  return {
    scrollWithReadback: scroll('verify-scroll'),
    scrollWithoutReadback: scroll('scroll'),
    send: stateChanges('input-detail', 'enabled'),
    wrap: stateChanges('input-wrap', 'height'),
  };
}

export function summarize(raw, trace) {
  const frames = phase => raw.browser.frames.filter(frame => frame.phase === phase && frame.draws > 0);
  const scroll = frames('scroll');
  const input = frames('input');
  const commitFrames = frames('commits');
  const keys = raw.browser.keys.filter(event => event.type === 'keydown');
  const { origin, events } = traceWindow(raw, trace, 'input');
  const blink = events.filter(event =>
    event.name === 'Paint' && event.ph === 'X' && event.args?.data?.nodeName === 'TEXTAREA')
    .map(event => ({ start: (event.ts - origin) / 1000, end: (event.ts + event.dur - origin) / 1000 }))
    .sort((a, b) => a.start - b.start);
  const paints = [], canvasLatencies = [], blinkLatencies = [], blinkBeforeCanvas = [];
  for (const [i, key] of keys.entries()) {
    const end = keys[i + 1]?.t ?? raw.windows.input[1];
    const inWindow = frame => frame.start >= key.t && frame.end <= end;
    const matching = input.filter(inWindow);
    paints.push(matching.length);
    canvasLatencies.push(matching[0]?.end - key.t);
    const paint = blink.find(inWindow);
    blinkLatencies.push(paint?.end - key.t);
    if (paint && matching[0]) blinkBeforeCanvas.push(paint.end <= matching[0].start);
  }
  const commits = raw.browser.commits ?? [];
  const commitLatencies = commits.map((event, i) => {
    const end = commits[i + 1]?.t ?? raw.windows.commits[1];
    return commitFrames.find(frame => frame.start >= event.t && frame.end <= end)?.end - event.t;
  });
  const sum = (records, field) => records.reduce((n, item) => n + (item[field] ?? 0), 0);
  return {
    digest: raw.digest, diagnostic: raw.diagnostic, rows: raw.rows, rate: raw.rate, canvas: raw.canvas,
    interactionPipeline: interactionPipeline(raw),
    scroll: {
      stimulus: raw.scrollInput, motionProof: raw.scrollProof,
      paintedRafs: scroll.length,
      paintedRafMs: percentile(scroll.map(frame => frame.end - frame.start)),
      gapMs: percentile(scroll.slice(1).map((frame, i) => frame.timestamp - scroll[i].timestamp)),
      touchTargets: [...new Set(raw.browser.touches.map(touch => touch.target))],
      touchToMotion: raw.touchLatency && percentile(raw.touchLatency.samples.map(sample => sample.latency)),
      touchDispatch: raw.touchLatency && percentile(raw.touchLatency.samples.map(sample => sample.dispatch)),
      touchHandlerToMotion: raw.touchLatency && percentile(raw.touchLatency.samples.map(sample => sample.handlerToMotion)),
      beforeMotion: raw.touchLatency && percentile(raw.touchLatency.samples.map(sample => sample.earlierFrames)),
      firstDrawToMotion: raw.touchLatency && percentile(raw.touchLatency.samples.map(sample => sample.firstDrawToMotion)),
      touchMoves: raw.touchLatency?.moves,
      gestures: raw.touchLatency && { total: raw.touchLatency.gestures, moved: raw.touchLatency.moved },
      flick: raw.flick,
    },
    input: {
      keys: keys.length, paintsPerKey: paints, paints: percentile(paints),
      keyToCanvasMs: percentile(canvasLatencies), keyToBlinkMs: percentile(blinkLatencies),
      // The empty draft's first glyph can also enable Send. The remaining
      // keys in this single-line fixture do not resize or enable anything.
      keyToBlinkAfterFirstMs: percentile(blinkLatencies.slice(1)),
      blinkBeforeCanvas: blinkBeforeCanvas.filter(Boolean).length,
    },
    commits: {
      events: raw.commitCount,
      paints: commitFrames.length,
      eventToCanvasMs: percentile(commitLatencies),
    },
    idle: { ms: Math.round(raw.windows.idle[1] - raw.windows.idle[0]), paints: frames('idle').length },
    startup: {
      posts: raw.startup.requests.length,
      postRequestBytes: sum(raw.startup.requests, 'requestBytes'),
      postResponseBytes: sum(raw.startup.requests, 'responseBytes'),
      assetBytes: sum(raw.startup.transfers.filter(item => item.kind === 'asset'), 'bytes'),
      snapshotBytes: sum(raw.startup.transfers.filter(item => item.kind === 'snapshot'), 'bytes'),
      healthBytes: sum(raw.startup.transfers.filter(item => item.kind === 'health'), 'responseBytes'),
      wasmInitMs: raw.browser.wasm.map(item => item.ms), firstDrawMs: raw.browser.firstDraw,
    },
  };
}

export function markdown(results) {
  const p = ({ n, p50, p95 }, expected = n) => n ? `${p50} / ${p95}${n < expected ? ` (${n}/${expected})` : ''}` : '—';
  const n = value => value.toLocaleString('en-US');
  const headings = [
    'Build', 'Fixture', 'CPU', 'Stimulus RAF ms p50/p95', 'Motion check (up/down frames)', 'Paints/key p50/p95',
    'Key→Blink ms p50/p95', 'Key→canvas ms p50/p95', 'Paints / 15 commits', 'Commit→canvas ms p50/p95',
    'Idle paints', 'Startup POSTs', 'POST req / resp B', 'Asset / snapshot B',
    'Move→motion ms p50/p95', 'Flick / after tap CSS px (samples)',
  ];
  const line = fields => `| ${fields.join(' | ')} |`;
  return [
    line(headings),
    line(headings.map(() => '---')),
    ...results.map(r => line([
      r.label + (r.diagnostic ? ' (diagnostic)' : ''), r.fixture, `${r.rate}×`, p(r.scroll.paintedRafMs),
      r.scroll.motionProof ? `${r.scroll.motionProof.up} / ${r.scroll.motionProof.down}` : 'Unverified touch', p(r.input.paints),
      p(r.input.keyToBlinkMs, r.input.keys), p(r.input.keyToCanvasMs, r.input.keys),
      r.commits.paints, p(r.commits.eventToCanvasMs, r.commits.events), r.idle.paints, r.startup.posts,
      `${n(r.startup.postRequestBytes)} / ${n(r.startup.postResponseBytes)}`,
      `${n(r.startup.assetBytes)} / ${n(r.startup.snapshotBytes)}`,
      r.scroll.touchToMotion ? p(r.scroll.touchToMotion, r.scroll.touchMoves) : '—',
      r.scroll.flick ? [r.scroll.flick.release, r.scroll.flick.tap].map(
        ({ cssPx, classified }) => `${cssPx?.toFixed(1) ?? 'unobserved'} (${classified})`
      ).join(' / ') : '—',
    ])),
    '',
  ].join('\n');
}
