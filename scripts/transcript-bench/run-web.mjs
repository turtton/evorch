// Runs the browser half of the transcript bench (docs/dev/transcript-bench.md) in headless
// Chromium and prints one JSON line per frame, as the native binary does.
//
// Usage: node scripts/transcript-bench/run-web.mjs --dist DIR [--sizes N,..] [--modes 0,..]
//   [--detached] [--tool-states] [--parse-probe] [--cpu RATE] [--chromium EXE] [--no-sandbox]
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';
import { withChromium } from '../web-perf/chromium.mjs';

const warmup = 5, samples = 20;

const { values: args } = parseArgs({ options: {
  dist: { type: 'string' }, sizes: { type: 'string', default: '357,9852,11293' },
  modes: { type: 'string', default: '0,1,2,3,4,5,6,7,8' }, detached: { type: 'boolean', default: false },
  'tool-states': { type: 'boolean', default: false }, 'parse-probe': { type: 'boolean', default: false },
  cpu: { type: 'string', default: '1' }, chromium: { type: 'string', default: 'chromium' },
  'no-sandbox': { type: 'boolean' },
} });
if (!args.dist) throw new Error('--dist names the directory build-web.sh wrote');
const list = value => value.split(',').map(Number);

// Only these three files are served. COOP and COEP give performance.now() its finer resolution.
const files = {
  '/': [fileURLToPath(new URL('index.html', import.meta.url)), 'text/html; charset=utf-8'],
  '/transcript-bench.js': [join(args.dist, 'transcript-bench.js'), 'text/javascript'],
  '/transcript-bench_bg.wasm': [join(args.dist, 'transcript-bench_bg.wasm'), 'application/wasm'],
};
const server = createServer((req, res) => {
  const file = files[req.url];
  if (!file) return res.writeHead(404).end();
  res.writeHead(200, {
    'Content-Type': file[1],
    'Cross-Origin-Opener-Policy': 'same-origin',
    'Cross-Origin-Embedder-Policy': 'require-corp',
  });
  createReadStream(file[0]).on('error', () => res.destroy()).pipe(res);
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');

try {
  await withChromium({ chromium: args.chromium, noSandbox: args['no-sandbox'] }, async cdp => {
    console.error((await cdp.call('Browser.getVersion')).product);
    const page = await cdp.freshPage();
    await page.call('Page.enable');
    await page.call('Emulation.setCPUThrottlingRate', { rate: Number(args.cpu) });
    const loaded = new Promise(resolve => page.on('Page.loadEventFired', resolve));
    await page.call('Page.navigate', { url: `http://127.0.0.1:${server.address().port}/` });
    await loaded;
    await page.js('ready.then(() => true)');
    await page.js(`start(${args.detached}, ${args['tool-states']}, ${args['parse-probe']})`);
    for (const rows of list(args.sizes)) {
      for (const mode of list(args.modes)) {
        console.error(`rows ${rows} mode ${mode}`);
        for (let sample = 0; sample < warmup + samples; sample++) {
          console.log(await page.js(`bench(${rows}, ${mode}, ${sample})`));
        }
      }
    }
    await page.close();
  });
} finally {
  server.close();
}
