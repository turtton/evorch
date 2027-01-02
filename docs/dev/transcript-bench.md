# Measure transcript frames (issue #1766)

The harness draws the thread view over synthetic histories and times each `run_ui`, discarded
passes included. It draws `render_transcript` and a plain text field only: no composer, side
panel, connection, platform input, graphics or IPC. A number here is a budget of the transcript
pane, not the frame time of the window. It is built only with the `transcript-bench` feature of
`gui`; no product build or default test has it.

## Build

Native, in the dev shell (or through the `sandbox-build` skill's wrapper):

```sh
cargo build --release -p gui --features transcript-bench --bin transcript-bench
```

Browser, built like the web UI (profile `web-release`, wasm-bindgen of the version in
`Cargo.lock`, `wasm-opt -Oz`):

```sh
scripts/transcript-bench/build-web.sh OUT_WEB
```

`WASM_BINDGEN`, `WASM_OPT` and `CARGO` name other tools. The build needs the
`wasm32-unknown-unknown` standard library; if the compiler on `PATH` has none, set
`EVORCH_WEB_RUSTFLAGS="--sysroot=DIR"` to a toolchain of the same version that has it.

## Run

```sh
transcript-bench > native.jsonl
node scripts/transcript-bench/run-web.mjs --dist OUT_WEB > web.jsonl   # Node 22+, Chromium
node scripts/transcript-bench/summarize.mjs native.jsonl web.jsonl
```

One JSON line per frame. Both take `--sizes N,..` (default 357,9852,11293), `--modes 0,..` and
the variants below; `run-web.mjs` also takes `--cpu RATE`, `--chromium EXE` and `--no-sandbox`
(only for a sandbox that cannot start a nested Chromium).

| mode | frames |
|---|---|
| 0 cold | a new `Context`, window and prepared-markdown cache for each frame |
| 1 warm | the view at the end, nothing changes |
| 2 scroll | 580 pt up per frame from one page above the end, inside the content |
| 3 width | the window narrows 4 pt per frame (30 widths) |
| 4 find | the find bar is open with a word that has hits |
| 5 append | a 300-byte assistant row is committed before each frame |
| 6 stream_one_paragraph | the composing reply grows from 16 kB, without line breaks |
| 7 typing | a character arrives in a focused multi-line `TextEdit` (not the composer) |
| 8 stream_paragraphs | as 6, with a blank line about every 400 bytes |

Each scenario runs 5 warm-up frames and 20 counted ones; percentiles are nearest-rank. Screen
960×800 pt at 1×, dock layout in the browser. The sizes have fixed counts of roles in a fixed
permutation and generated text; all rows are already loaded.

Variants (their frame times are not comparable with the default ones):

- `--detached`: a third of the assistant messages have an unread body.
- `--tool-states`: some folded tool groups are open, and one call in twenty belongs to a run
  that stopped without a reply, so there are unfolded groups. The default histories have
  neither.
- `--parse-probe`: every text handed to a markdown viewer is parsed once more and timed
  (`parse_ms`).

### What a line holds

`ms` (the timed `run_ui`), `tessellate_ms` (separate, for reference), `ui_passes`,
`viewer_calls`, `markdown_ms`, `prepares`, `parse_ms`, and:

- `totals`: all transcript layout passes of the frame together. `passes`, `inside`,
  `unknown_outside`, `skipped`, `coordinate_miss` are the row window's counters; `forced` the
  units laid out without the window (find). `top_same`, `band_same` and `neither` split the warm
  rows outside the window whose version and bounds still match by where they start now: at the
  top they were measured at, else in the same coordinate band, else neither.
- `kinds`: units, skipped units and layout time by what they show. The three `tools_*` kinds are
  a folded group that is closed, one the person opened, and an unfolded group.

The per-kind timer reads the clock around each unit that is laid out, so `ms` of a bench build
includes that cost in both arms of a comparison.

## Compare two builds

Build both before measuring, on an otherwise quiet host with the same toolchain. The merge base
must already contain the harness.

```sh
scripts/transcript-bench/run-ab.sh BASE_BIN HEAD_BIN BASE_WEB HEAD_WEB OUT
node scripts/transcript-bench/summarize.mjs OUT
```

The script alternates base and head three times each and records the host and the build
digests. For each scenario `r_t` is the head p95 over the base p95 of pair `t`, `R` their
median and `N = max |r_t − 1|`.

The noise width `N` of a scenario and target is measured by passing the same build as both. A
change is adopted only when, for its main scenario, `R ≤ 0.8` and every `r_t < 1 − N`, the
tests pass, and every other scenario's median p50 ratio is at most `1 + N + 0.10`.

## Typing while the transcript changes

A frame in which the followed transcript grows is laid out twice, and the second pass gets no
input. These check that no typed character is lost or repeated:

- Native, in the default tests: `core_client::shell_tests::input_busy` types into the real
  composer in the same frames as committed rows and a growing composing reply.
- Native timing of the same frames:

  ```sh
  cargo nextest run --cargo-profile release -p gui --lib -E 'test(perf_probe_typing)' \
    --run-ignored only --no-capture
  ```

- Browser, on a production web UI dist (see `web-perf.md`):

  ```sh
  node scripts/web-perf/profile.mjs --dist DIST --out NEW_DIR --input-busy --protocol N
  ```

  `N` is `ProtocolVersion::CURRENT` of the build. After each committed row reaches the page, the
  harness holds every animation frame until the composer has had a key's input, then checks that
  nothing was drawn in between (also outside animation frames, by counting draw calls), that the
  next frame drew, and that the composer holds exactly the typed text with Send enabled.
