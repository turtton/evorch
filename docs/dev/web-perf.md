# Measure `/next/` interaction performance

This manual harness serves a **local production wasm dist** and synthetic
protocol responses on loopback. It does not connect to a real core, read a
user's conversation, need credentials, or change the product's CSP. Only use
trusted local builds. Run it on an otherwise quiet host with Node.js 22+
(no npm install) and Chromium headless. It uses a temporary browser profile
and fresh browser contexts with the HTTP cache disabled. Chromium's sandbox
stays on unless you explicitly pass `--no-sandbox` (for a sandboxed environment
that cannot launch nested Chromium, not for untrusted builds).

## Record a baseline

Run from the checkout with the harness. Nix builds the production artifact
with the same release profile, optimization and compression as the server.

```sh
dist=$(nix build .#web-ui-dist --no-link --print-out-paths)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/evorch-web-perf.XXXXXXXX")
node scripts/web-perf/profile.mjs --dist "$dist" --out "$scratch/baseline"
```

Defaults: 412×915 CSS px, DPR 2.6, coarse pointer emulation with a wheel
stimulus, 4× and 6× CDP CPU throttling, `control50` and `replay250`. Expected
backing store is about 1071×2378 px; the harness invokes eframe's DPR fallback if Chromium returns
CSS pixels in `devicePixelContentBoxSize`. Set `--chromium /path/to/chromium`
if needed. To run a single case, pass `--cpu 6 --fixture replay250`; use
`--fixture replay1000` for the long case. Both options can be repeated.

The fixtures load the same first 50 messages via history, then apply 0, 200,
or 950 synthetic commits over SSE **before** interacting. They mix Japanese
and English, multiline Markdown/code, tool entries, and a lane report. The
legacy `--scroll-input touch` workload also opens a question dock. The dock
and the lane header can take up the transcript viewport in this mobile layout;
touch events received by the canvas then do not prove the transcript moved.
Use legacy mode to compare against the old touch-only baseline, not as a
scroll benchmark. A mismatched fixture handshake or missing history is an
error. The fixture targets protocol 51 by default (`--protocol N` overrides the
advertised version only; update the fixture if the schemas change). The
quantities are scripted workloads, not real users' request mix.

## Compare merge-base and head

Build both revisions outside the measurement window. In the topic checkout:

```sh
git fetch origin main
base=$(git merge-base origin/main HEAD)
head=$(git rev-parse HEAD)
git worktree add --detach "$scratch/base-tree" "$base"
base_dist=$(cd "$scratch/base-tree" && nix build .#web-ui-dist --no-link --print-out-paths)
head_dist=$(nix build .#web-ui-dist --no-link --print-out-paths)
printf 'Merge-base: %s\nHead: %s\n' "$base" "$head"
node scripts/web-perf/profile.mjs \
  --base "$base_dist" --head "$head_dist" --out "$scratch/compare"
git worktree remove "$scratch/base-tree"
```

`summary.md` puts base/head next to each other for each fixture and CPU rate.
They run sequentially in the same Chromium process, with fresh contexts and
loopback origins. Keep both on the same fixture schema. Record the two Git
SHAs, dist digests (in `summary.json`), Chromium version and host. If results
are close, repeat in reverse order to check for ordering/host effects. A new
context removes HTTP cache effects, not all warmup or OS effects.

## What the metrics mean

- **Scroll:** wall time inside each RAF callback that issued a canvas WebGL
  draw during eight alternating CDP wheel bursts, p50/p95 (nearest rank).
  Before timing, the same bursts run from the same end position, with a
  transcript canvas strip sampled after each drawing RAF. Vertical pixel
  matching records a signed displacement, zero for identical samples or
  `null` when no reliable translation is found. The run fails if fewer
  than three frame pairs in either direction match or if matched travel
  is below 48 CSS px in either direction. The raw JSON includes the motion
  samples and `summary.json` includes the totals, painted RAF cadence and
  the stimulus mode. Timing restarts at the end of the transcript without
  pixel readback so GPU synchronization is not charged to the metric.
  Legacy touch mode keeps the original swipe positions and does not claim
  verified scrolling.
- **Input:** types 15 separate ASCII keys into the composer. Counts painted
  RAFs between each key and the next. Latencies start at renderer keydown and
  stop at the first Blink `Paint` end on the same renderer thread or at the
  first drawing RAF's end, within that key's window. A missing observation
  is not credited to a later key; the table shows coverage when incomplete.
- **Commits / idle:** painted RAFs during the 15-event SSE window and during
  about 1.9 seconds with no input. RAF wakeups without a draw are not paints.
- **Startup:** stops before replay/interaction, after the first history
  response, composer and canvas are available, and there have been no new
  POSTs for 1.2 seconds. Reports POST count and bytes of request and response
  bodies. Asset bytes are the encoded bodies actually served (Brotli where
  negotiated); initial SSE snapshot and health JSON bytes are separate. No
  HTTP/TLS framing bytes, replay events or real-server latency are included.

Raw per-case JSON and Chrome trace accompany the table. Use `--screenshots`
to inspect the viewport before interaction, or `--cpu-profile` to capture
1 ms V8 samples in the raw JSON for an investigation (not a baseline).
Blink and canvas timings are visibility proxies, not presentation times.
The emulation does not reproduce a specific phone, Safari/IME, thermal
throttling, or physical GPU/keyboard latency. There is no CI timing gate.

### Optional wasm diagnostics

`wasm-diagnostics.mjs names PROD.wasm NAMED.wasm OUT.json` extracts function
names from a `wasm-opt -g` build **only** if all non-custom sections match.
Use the map to interpret `wasm-function[N]` in V8 samples from production.
For a separate count-only run, `wasm-diagnostics.mjs counts DIST PROBES.json
NEW_DIR` injects counters into an exact matching wasm. The recipe is
`{"wasmSha256":"…","probes":[{"name":"rows","functionIndex":123}]}`; omit
`markerHex` for entry, or supply a unique byte sequence at a verified
instruction boundary in the function body. Determine those indices and
markers from the disassembly for that exact binary. Use the output with
`--dist`; counters appear in the raw RAF records. Do not compare its
timings/transfer sizes or deploy it.
