// Tables from the JSON lines of the transcript bench (docs/dev/transcript-bench.md).
//
// Usage: node scripts/transcript-bench/summarize.mjs OUT_DIR       (the directory of run-ab.sh)
//        node scripts/transcript-bench/summarize.mjs FILE.jsonl..  (single runs)
//
// Warm-up frames are dropped. Percentiles are nearest-rank. Of a comparison, each pair of runs
// gives a ratio r_t of the p95s; R is their median and N = max |r_t - 1|.
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { basename, join } from 'node:path';

const warmup = 5;
const rank = (values, p) => [...values].sort((a, b) => a - b)[Math.ceil(values.length * p) - 1];
const median = values => rank(values, 0.5);
const round = (value, digits = 2) => Number(value.toFixed(digits));

function read(file) {
  const scenarios = new Map();
  for (const line of readFileSync(file, 'utf8').split('\n')) {
    if (!line) continue;
    const frame = JSON.parse(line);
    if (frame.sample < warmup) continue;
    const key = `${frame.rows} ${frame.mode} ${frame.name}`;
    if (!scenarios.has(key)) scenarios.set(key, []);
    scenarios.get(key).push(frame);
  }
  return scenarios;
}

const stats = frames => {
  const ms = frames.map(frame => frame.ms);
  return { p50: rank(ms, 0.5), p95: rank(ms, 0.95), max: Math.max(...ms) };
};

const table = (head, rows) =>
  `| ${head.join(' | ')} |\n|${head.map(() => '---').join('|')}|\n` +
  rows.map(row => `| ${row.join(' | ')} |`).join('\n') + '\n';

const label = key => {
  const [rows, mode, name] = key.split(' ');
  return [rows, `${mode} ${name}`];
};

// The work a frame of each scenario did: the median over its counted frames.
function work(scenarios) {
  const columns = [
    ['ui passes', f => f.ui_passes], ['transcript passes', f => f.totals.passes],
    ['inside', f => f.totals.inside], ['unknown outside', f => f.totals.unknown_outside],
    ['skipped', f => f.totals.skipped], ['forced', f => f.totals.forced],
    ['coordinate miss', f => f.totals.coordinate_miss], ['top_same', f => f.totals.top_same],
    ['band_same', f => f.totals.band_same], ['neither', f => f.totals.neither],
    ['viewer calls', f => f.viewer_calls], ['prepares', f => f.prepares],
    ['markdown ms', f => f.markdown_ms], ['parse ms', f => f.parse_ms],
    ['tessellate ms', f => f.tessellate_ms],
  ];
  return table(['rows', 'mode', ...columns.map(([name]) => name)], [...scenarios].map(
    ([key, frames]) => [...label(key), ...columns.map(([, of]) => round(median(frames.map(of))))]));
}

// Units and time by what they show: per frame, medians over the counted frames.
function kinds(scenarios, wanted) {
  const rows = [];
  for (const [key, frames] of scenarios) {
    const [size, mode] = label(key);
    if (!wanted.some(name => mode.endsWith(` ${name}`))) continue;
    for (const kind of Object.keys(frames[0].kinds)) {
      const of = field => median(frames.map(frame => frame.kinds[kind][field]));
      if (!of('units')) continue;
      rows.push([size, mode, kind, of('units'), of('skipped'), round(of('ms'))]);
    }
  }
  return table(['rows', 'mode', 'kind', 'units', 'skipped', 'ms'], rows);
}

function single(file) {
  const scenarios = read(file);
  console.log(`## ${basename(file)}\n`);
  console.log(table(['rows', 'mode', 'p50 ms', 'p95 ms', 'max ms'], [...scenarios].map(([key, frames]) => {
    const { p50, p95, max } = stats(frames);
    return [...label(key), round(p50), round(p95), round(max)];
  })));
  console.log(work(scenarios));
  console.log(kinds(scenarios, ['cold', 'warm']));
}

function compare(dir, target) {
  const runs = arm => [1, 2, 3].map(run => read(join(dir, `${target}-${arm}-${run}.jsonl`)));
  const base = runs('base'), head = runs('head');
  const timing = [...base[0].keys()].map(key => {
    const arm = of => {
      const each = of.map(run => stats(run.get(key)));
      return {
        each,
        text: [median(each.map(s => s.p50)), median(each.map(s => s.p95)), Math.max(...each.map(s => s.max))]
          .map(v => round(v)).join(' / '),
      };
    };
    const a = arm(base), b = arm(head);
    const p95 = a.each.map((s, t) => b.each[t].p95 / s.p95);
    const p50 = a.each.map((s, t) => b.each[t].p50 / s.p50);
    return [...label(key), a.text, b.text, p95.map(v => round(v, 3)).join(' '), round(median(p95), 3),
      round(Math.max(...p95.map(v => Math.abs(v - 1))), 3), round(median(p50), 3)];
  });
  console.log(`## ${target}\n`);
  console.log('p50 / p95 are the medians of the three runs, max the largest frame of all.\n');
  console.log(table(['rows', 'mode', 'base p50 / p95 / max ms', 'head p50 / p95 / max ms',
    'r_t (p95)', 'R', 'N', 'median p50 ratio'], timing));
  const pooled = new Map([...base[0].keys()].map(key => [key, base.flatMap(run => run.get(key))]));
  console.log(`### ${target}: work per frame (base)\n`);
  console.log(work(pooled));
  console.log(`### ${target}: units by kind (base)\n`);
  console.log(kinds(pooled, ['cold', 'warm']));
}

const inputs = process.argv.slice(2);
if (!inputs.length) throw new Error('usage: summarize.mjs OUT_DIR | FILE.jsonl..');
if (statSync(inputs[0]).isDirectory()) {
  const names = readdirSync(inputs[0]);
  for (const target of ['native', 'web']) {
    if (names.includes(`${target}-base-1.jsonl`)) compare(inputs[0], target);
  }
} else {
  inputs.forEach(single);
}
