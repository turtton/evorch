import { writeFile } from 'node:fs/promises';
import { setTimeout as sleep } from 'node:timers/promises';
import { until } from './chromium.mjs';
import { verifyScroll } from './scroll.mjs';

// The fixtures are manual benchmarks, not timing assertions. For separate diagnostic
// builds, User Timing marks can delimit cache insertion (one measure per page) and
// history installation without including transport or appending telemetry to the product.
const sum = xs => xs.reduce((a, b) => a + b, 0);
const percentile = (xs, fraction) => [...xs].sort((a, b) => a - b)[Math.ceil(xs.length * fraction) - 1];

export async function measureThreadList(page, fixture, state, options, prefix, dpr) {
  const { threadCount: threads } = fixture;
  const details = () => fixture.requests.filter(r => r.kind === 'get_thread_detail' && r.responseBytes);
  const startup = await until(async () => {
    const s = await state();
    if (s?.firstDraw != null && (!s.coarse ||
        s.canvas?.some((pixels, i) => Math.abs(pixels - s.viewport[i] * dpr) > 1))) {
      throw new Error(`Unexpected phone viewport/backing store: ${JSON.stringify(s)}`);
    }
    if (!s?.firstDraw) return null;
    if (!fixture.summaryTree && new Set(details().map(r => r.thread)).size !== threads) return null;
    const ready = await page.js(`(() => {
      const {rpc,frames} = webPerf;
      const first = rpc.find(r => r.type === 'list_families');
      const bodies = ['list_families', 'get_project_access', 'get_project_discord_status']
        .map(type => rpc.find(r => r.type === type)?.body);
      if (bodies.some(t => t == null)) return null;
      const frame = frames.find(f => f.draws && f.start >= Math.max(...bodies));
      return frame && {start: first.start, ready: frame.end};
    })()`);
    return ready && { ...ready, observed: s.now };
  }, 'Thread list did not reach its startup state', 8 * 60_000);
  const afterReplies = fixture.summaryTree ? startup.ready : startup.observed;
  const wheel = deltaY => page.call('Input.dispatchMouseEvent', {
    type: 'mouseWheel', x: 156, y: 450, deltaX: 0, deltaY,
  });
  await page.call('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 156, y: 450 });
  await wheel(1300);
  await until(async () => (await state()).lastDraw > afterReplies, 'List did not draw after details');
  const screenshot = async name => {
    if (!options.screenshots) return;
    const { data } = await page.call('Page.captureScreenshot', { format: 'png' });
    await writeFile(`${prefix}-${name}.png`, Buffer.from(data, 'base64'));
  };
  await screenshot('list');

  async function scroll(phase) {
    await page.js(`webPerf.phase = '${phase}'`);
    // Fixed wheel stimulus and spacing, not correctness deadlines.
    for (let i = 0; i < 8; i++) {
      for (let step = 0; step < 12; step++) {
        await wheel(i % 2 ? 34 : -34);
        await sleep(12);
      }
      await sleep(140);
    }
    await page.js('webPerf.phase = null');
  }
  await scroll('verify-scroll');
  const scrollProof = verifyScroll(await page.js('webPerf.scrollMotion'), dpr);
  if (options.cpuProfile) {
    await page.call('Profiler.enable');
    await page.call('Profiler.setSamplingInterval', { interval: 1000 });
    await page.call('Profiler.start');
  }
  await scroll('list-scroll');
  const profile = options.cpuProfile && (await page.call('Profiler.stop')).profile;
  const startupDetails = details();
  if (fixture.summaryTree && startupDetails.length !== 0) {
    throw new Error(`Unexpected ${startupDetails.length} thread detail reads before opening a thread`);
  }
  const top = (await state()).now;
  await wheel(-1_000_000);
  await until(async () => (await state()).lastDraw > top, 'List did not scroll back');
  await page.js("webPerf.phase = 'open'");
  // First thread immediately after the New conversation button.
  for (const type of ['mousePressed', 'mouseReleased']) {
    await page.call('Input.dispatchMouseEvent', { type, x: 155, y: 131, button: 'left', clickCount: 1 });
  }
  const open = await until(async () => {
    const s = await state();
    const data = await page.js(`(() => {
      const s = webPerf;
      const history = s.rpc.find(r => r.type === 'read_committed_history');
      const applied = performance.getEntriesByName('web-perf:history-applied')[0]?.startTime;
      const firstRow = s.frames.find(f => f.draws && f.start >= (applied ?? history?.body));
      return { click: s.open, history, firstRow };
    })()`);
    return s.composer && data.history?.body && data.firstRow && data;
  }, 'Click did not open the expected conversation and paint after history');
  if (fixture.requests.find(r => r.kind === 'read_committed_history')?.thread !== 'thr-1') {
    throw new Error('Opened the wrong conversation');
  }
  await screenshot('conversation');
  const browser = await page.js('webPerf');
  const drawn = browser.frames.filter(f => f.phase === 'list-scroll' && f.draws);
  const frames = drawn.map(f => f.end - f.start);
  if (!frames.length) throw new Error('Measured no list-scroll frames');
  const wheelLag = browser.wheels.flatMap(t => {
    const draw = drawn.find(f => f.start >= t);
    return draw ? [draw.end - t] : [];
  });
  const snapshots = browser.rpc.filter(r => r.type === 'read_snapshot');
  const network = r => r.body - r.start;
  const snapshotWait = sum(snapshots.map(network));
  const lastReply = snapshots.at(-1)?.body ?? browser.snapshotReceived;
  const firstFamily = browser.rpc.find(r => r.type === 'list_families').start;
  const loadingDraws = browser.frames
    .filter(f => f.draws && f.end >= firstFamily && f.end <= afterReplies)
    .map(f => f.end - f.start);
  const handler = r => fixture.requests.find(p => p.id === r.id).handlerMs;
  const receipt = browser.rpc.find(r => r.type === 'get_input_receipts');
  const applyPages = await page.js("performance.getEntriesByName('web-perf:snapshot-apply').map(e => e.duration)");
  const metrics = {
    listP50: percentile(frames, 0.5), listP95: percentile(frames, 0.95),
    wheelP95: wheelLag.length ? percentile(wheelLag, 0.95) : null,
    wheelCoverage: [wheelLag.length, browser.wheels.length],
    detailsLoadMs: afterReplies - firstFamily,
    detailsFrameP95: loadingDraws.length ? percentile(loadingDraws, 0.95) : null,
    startupDetails: startupDetails.length,
    threadSnapshotBytes: fixture.threadSnapshotBytes,
    open: open.firstRow.end - open.click, openBeforeRequest: open.history.start - open.click,
    historyWait: network(open.history), historyHandler: handler(open.history),
    openAfterBody: open.firstRow.end - open.history.body,
    snapshotWait, snapshotHandler: sum(snapshots.map(handler)),
    snapshotInterPage: lastReply - browser.snapshotReceived - snapshotWait,
    snapshotTail: firstFamily - lastReply,
    snapshotApply: applyPages.length ? sum(applyPages) : null,
    receiptWait: receipt?.body === undefined ? null : network(receipt),
    receiptHandler: receipt?.body === undefined ? null : handler(receipt),
  };
  await writeFile(`${prefix}.json`, JSON.stringify({
    threads, metrics, browser, requests: fixture.requests, transfers: fixture.transfers,
    digest: fixture.digest, scrollProof, profile,
  }));
  return { threads, rate: options.rate, digest: fixture.digest, metrics, frames: frames.length };
}

export function threadListMarkdown(results) {
  const ms = n => n === null ? '—' : n.toFixed(1);
  const header = [
    '| Build | Threads | CPU | List frame p50 | Scroll frame p95 | Wheel → draw p95 | Click → first history paint | Click → POST | History RPC | Body → paint | Snapshot page RPCs | Snapshot between pages | Last page → first workspace query | Cache apply¹ | Startup details | Startup reads² | Thread snapshot bytes |',
    '| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |',
  ];
  const rows = results.map(({ label, threads, rate, metrics: m }) =>
    `| ${label} | ${threads} | ${rate}× | ${[m.listP50, m.listP95, m.wheelP95, m.open, m.openBeforeRequest, m.historyWait,
      m.openAfterBody, m.snapshotWait, m.snapshotInterPage, m.snapshotTail, m.snapshotApply].map(ms).join(' | ')} | ${m.startupDetails} | ${ms(m.detailsLoadMs)} | ${m.threadSnapshotBytes} |`);
  return [...header, ...rows, '', 'Wall times in ms. ¹ Cache apply requires a diagnostic build; see raw JSON for fixture handler times. ² From the first workspace query to the final detail observed in the fixture, or (without detail reads) the first draw after the startup workspace replies.', ''].join('\n');
}
