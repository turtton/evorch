// Optional investigation tools, never used for the production comparison.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync as read, writeFileSync as write, mkdirSync } from 'node:fs';
import { join } from 'node:path';

const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const cat = (...parts) => Buffer.concat(parts.flat());
function leb(value) {
  const bytes = [];
  do {
    bytes.push((value & 127) | (value > 127 ? 128 : 0));
    value >>>= 7;
  } while (value);
  return Buffer.from(bytes);
}
function reader(bytes) {
  let pos = 0;
  return {
    get pos() { return pos; },
    get done() { return pos === bytes.length; },
    take(n) {
      assert(pos + n <= bytes.length, 'Unexpected end of wasm section');
      const value = bytes.subarray(pos, pos + n);
      pos += n;
      return value;
    },
    u32() {
      let value = 0;
      for (let shift = 0; shift <= 28; shift += 7) {
        const byte = this.take(1)[0];
        value += (byte & 127) * 2 ** shift;
        if (!(byte & 128)) return value;
      }
      throw new Error('Invalid LEB128');
    },
    string() { return this.take(this.u32()).toString('utf8'); },
  };
}
function sections(wasm) {
  assert(WebAssembly.validate(wasm), 'Invalid wasm');
  const input = reader(wasm.subarray(8)), result = [];
  while (!input.done) result.push({ id: input.take(1)[0], data: input.take(input.u32()) });
  return result;
}

function names(production, named, output) {
  const actual = sections(read(production));
  const decorated = sections(read(named));
  const code = sections => sections.filter(s => s.id).map(s => [s.id, sha(s.data)]);
  assert.deepEqual(code(actual), code(decorated), 'Non-custom wasm sections differ; function indices are not comparable');
  const map = {};
  for (const { data } of decorated.filter(s => s.id === 0)) {
    const custom = reader(data);
    if (custom.string() !== 'name') continue;
    while (!custom.done) {
      const type = custom.take(1)[0], subsection = reader(custom.take(custom.u32()));
      if (type !== 1) continue;
      for (let n = subsection.u32(); n > 0; n--) map[subsection.u32()] = subsection.string();
    }
  }
  assert(Object.keys(map).length, 'No function names');
  write(output, JSON.stringify(map, null, 2), { flag: 'wx' });
}

function counts(dist, spec, output) {
  const { wasmSha256, probes } = JSON.parse(read(spec));
  const manifest = JSON.parse(read(join(dist, 'dist-manifest.json')));
  const asset = manifest.files.find(file => file.path.endsWith('.wasm'));
  const wasm = read(join(dist, asset.path));
  assert.equal(sha(wasm), wasmSha256, 'Probe recipe was not reviewed for this exact wasm');
  assert(probes.length && new Set(probes.map(p => p.name)).size === probes.length);
  const imports = WebAssembly.Module.imports(new WebAssembly.Module(wasm));
  const importCount = kind => imports.filter(i => i.kind === kind).length;
  const parsed = sections(wasm);
  const global = parsed.find(s => s.id === 6), exp = parsed.find(s => s.id === 7), code = parsed.find(s => s.id === 10);
  const g = reader(global.data), e = reader(exp.data), c = reader(code.data);
  const globals = g.u32(), exports = e.u32(), functions = c.u32();
  const snippets = new Map();
  const newExports = probes.map(({ name, functionIndex, markerHex }, index) => {
    assert(/^[a-zA-Z][a-zA-Z0-9_]*$/.test(name));
    const fn = functionIndex - importCount('function');
    assert(Number.isInteger(fn) && fn >= 0 && fn < functions, 'Not a defined function');
    assert(markerHex === undefined || /^(?:[0-9a-f]{2})+$/i.test(markerHex), 'Invalid marker hex');
    const target = globals + importCount('global') + index;
    const increment = cat(Buffer.from([0x23]), leb(target), Buffer.from([0x41, 1, 0x6a, 0x24]), leb(target));
    if (!snippets.has(fn)) snippets.set(fn, []);
    snippets.get(fn).push({ markerHex, increment });
    const label = Buffer.from(`probe_${name}`);
    return cat(leb(label.length), label, Buffer.from([3]), leb(target));
  });
  global.data = cat(leb(globals + probes.length), global.data.subarray(g.pos), probes.map(() => Buffer.from([0x7f, 1, 0x41, 0, 0x0b])));
  exp.data = cat(leb(exports + probes.length), exp.data.subarray(e.pos), newExports);
  const bodies = [];
  for (let fn = 0; fn < functions; fn++) {
    const body = c.take(c.u32());
    const local = reader(body);
    for (let n = local.u32(); n > 0; n--) { local.u32(); local.take(1); }
    const insertions = (snippets.get(fn) ?? []).map(({ markerHex, increment }) => {
      if (!markerHex) return [local.pos, increment];
      const marker = Buffer.from(markerHex, 'hex'), at = body.indexOf(marker, local.pos);
      assert(at >= local.pos && body.indexOf(marker, at + 1) === -1, 'Missing or ambiguous probe marker');
      return [at, increment];
    }).sort(([a], [b]) => b - a);
    let updated = body;
    for (const [at, increment] of insertions) updated = cat(updated.subarray(0, at), increment, updated.subarray(at));
    bodies.push(cat(leb(updated.length), updated));
  }
  code.data = cat(leb(functions), bodies);
  const result = cat(wasm.subarray(0, 8), parsed.map(s => cat(Buffer.from([s.id]), leb(s.data.length), s.data)));
  assert(WebAssembly.validate(result), 'Probe insertion produced invalid wasm');
  // Keep the original JS URL. This renamed output directory is a diagnostic
  // dist, not fit to ship; never serve the uninstrumented compressed wasm.
  mkdirSync(output);
  manifest.files = manifest.files.filter(file => ![`${asset.path}.br`, `${asset.path}.gz`].includes(file.path));
  asset.size = result.length;
  asset.sha256 = sha(result);
  manifest.digest = `sha256:${sha(manifest.files.map(file => `${file.sha256}  ${file.path}\n`).join(''))}`;
  manifest.diagnostic = true;
  for (const { path } of manifest.files) write(join(output, path), path === asset.path ? result : read(join(dist, path)));
  write(join(output, 'dist-manifest.json'), JSON.stringify(manifest, null, 2));
}

const [mode, ...args] = process.argv.slice(2);
if (mode === 'names' && args.length === 3) names(...args);
else if (mode === 'counts' && args.length === 3) counts(...args);
else {
  console.error('Usage: wasm-diagnostics.mjs names PROD.wasm NAMED.wasm OUT.json\n       wasm-diagnostics.mjs counts DIST PROBES.json NEW_DIR');
  process.exitCode = 1;
}
