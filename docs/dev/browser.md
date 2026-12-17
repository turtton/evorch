# Embedded Browser: building and testing

The development part of [Embedded Browser](../browser.md): verification, building and tests.

## Low-memory verification

Use `CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`.

- `cargo test -p gui --test workbench_shell -- browser::`
- `cargo test -p gui --test workbench_shell -- agent_browser_workbench::`
- `cargo test -p browser`
- With installed Chromium: `cargo test -p browser --test agent_chromium -- --ignored`

The Chromium integration test uses only an ephemeral localhost HTTP fixture.
It is ignored by the normal test run to avoid launching Chromium implicitly.

## Web workbench verification

**L4 — Chromium.** Run the ignored `workbench-web::web_wasm_chromium` suite with `EVORCH_WEB_UI_DIR` pointing to the built dist and `EVORCH_PRODUCT_CORE_EXE` pointing to a sealed product (with its helper bundle). The CI browser job runs the same suite. Open `/`, not the retired preview path. Verify CSP and Trusted Types, startup and reconnect, native browser text input and clipboard, drafts and receipts, and no management requests from `/#/admin`. Shared UI behavior is also covered by the dock and compact kittests.

**L5 — physical devices.** Verify Android Chrome, iOS Safari, and iOS Chrome. On a long conversation, drag upward and load older messages without selecting text or losing your place. Open the keyboard, enter five lines (including Japanese IME), and confirm the composer stays visible; Send and Paste must keep focus and must not close the keyboard. In a question thread, scroll to the last part of a long question, answer it in the editing sheet, and repeat while the keyboard changes the viewport. Reload or return after app suspension and confirm the draft is restored. Chromium's viewport emulation does not replace these checks.

## In-app HTML preview (CEF)

### Building

- The core resolves its offline renderer from `EVORCH_RENDERER_EXEC` (a
  nonempty absolute path), or from `evorch-renderer` beside its executable when
  unset. Nix CEF wrappers supply the libexec path as a default and preserve an
  explicit user setting. CLI/core-only packages do not install CEF.
- `evorch-core --print-renderer-helper` is a **read-only diagnostic** using the
  same resolver as the owner. It prints the configured path without starting
  the core/helper, creating files/sockets, taking ownership locks or opening a
  database. Invalid overrides/resolution failures exit nonzero with a reason on
  stderr. Printing a candidate does not check its existence; Nix's package
  check additionally verifies that the default exists, is executable and loads
  without an ambient `LD_LIBRARY_PATH`. This does not enable the F2 provider.
- Renderer profile reclamation retries at startup and after a generation is
  reclaimed. Eight queued generations is the threshold that stops **new
  allocations**, not a maximum queue length: startup migration of preexisting
  profiles can exceed eight. Cleanup is retried before allocation resumes.
- Nix: on x86_64-linux, `nix build` (`packages.default`, also `.#evorch-gui`)
  is the CLI and tools from `.#evorch` with `bin/evorch-gui` starting
  `evorch-gui-cef`. `.#evorch` holds the CLI and `evorch-core` only, on every
  system: Nix builds no non-CEF GUI. Other systems get `.#evorch` as
  `packages.default` and `apps.default` and have no `.#evorch-gui`: the GUI
  needs CEF, which Nix builds on x86_64-linux only.
  `nix build .#evorch-gui-cef` builds the CEF GUI alone. It fetches the CEF
  build cef-rs pins with a fixed hash, strips `libcef.so`, keeps the `en-US`
  and `ja` locales, and installs `evorch-gui-cef` with the helper and CEF files
  in one `libexec` directory. That directory also holds `evorch` (the run_js
  worker) and a wrapper `evorch-core`: with no option the GUI connects to or
  starts the core beside it, and the launcher accepts only a regular file
  there, so the install check requires one that is not a link.
- Development: the default `nix develop` shell (`.#cef` is the same shell) sets
  `CEF_PATH` to that distribution and puts it at the end of `LD_LIBRARY_PATH`.
  Outside Nix, run `scripts/setup-cef.sh <dir>` once, which installs the
  pinned distribution in the same layout, then export `CEF_PATH=<dir>` and
  `LD_LIBRARY_PATH=<dir>`. Without `CEF_PATH`, cef-dll-sys downloads CEF itself
  on the first build, and `libcef.so` must still be on `LD_LIBRARY_PATH`.
- cef-dll-sys copies the CEF runtime beside the build artifacts only where cargo
  puts intermediate files under `target/`. The turtton/cargo fork keeps them
  under `~/.cargo/targets`, so `target/debug` does not hold `libcef.so`. Do
  not rely on that copy: CEF reads its resources (paks, ICU data, locales) from
  the directory of the `libcef.so` it loaded, so `LD_LIBRARY_PATH` must name the
  distribution directory itself.
- The distribution bundles a Vulkan loader (`libvulkan.so.1`) that would shadow
  the system one for wgpu. Put the distribution after the system's Vulkan loader
  on `LD_LIBRARY_PATH`, or use a directory holding only a `libcef.so` link where
  CEF is not started (a CI job that runs `setup-cef` links CEF; only one that passes
  `runtime-path: full`, such as `cef-e2e` and `release-expiry`, starts it).

`cargo build -p gui` builds `evorch-gui` only, and the GUI links no CEF. CEF is linked by
`evorch-renderer`, the out-of-process helper the core starts for HTML previews, which
spawns `evorch-cef-helper` (a binary of `browser-cef`). The GUI is a client of the single
core, which it starts from the `evorch-core` beside it (stage 19a), so build them all
together:

```sh
cargo build --locked -p gui -p browser-cef -p evorch-renderer -p evorch-core --features browser-cef/cef --bin evorch-gui --bin evorch-cef-helper --bin evorch-renderer --bin evorch-core
target/debug/evorch-gui
```

`cargo run -p gui --bin evorch-gui` works once `evorch-core` has been built into
the same `target/debug`. The embedded-window options (`--demo`, `--legacy-embedded`) are
refused.

### Tests

The pure parts (frame upload, input translation including IME, popup placement,
the URL allowlist) run in the normal workspace suite. The end-to-end tests start
CEF and are ignored by default; the `cef-e2e` CI job runs them.

```sh
nix develop -c cargo nextest run -p browser-cef --features cef --run-ignored all
```

`offline_isolation` serves a page that probes fetch, XHR, WebSocket, beacon,
WebRTC, file URLs, `window.open`, forms and navigation against a loopback
listener. It then asserts that no connection arrived, the CSP fired and WebRTC
is gone (checked through the in-process DevTools session). It also checks that
a killed renderer reloads the artifact and that a snapshot captures the page
after its scripts ran.

`interaction` drives the preview pane (`CefView`) through egui_kittest, with a
test clipboard in place of egui's. It opens a `<select>` and checks that the
popup is drawn over the pane and that clicking an option selects it. It answers
`confirm`, `prompt` and `alert` in the modal and checks what the page received.
It copies with `execCommand`, `navigator.clipboard.writeText` and Ctrl+C after
`select()`, checks that each copy reached the clipboard, and checks that
`readText` is denied. It also checks that an agent page settles its dialogs and
reports them.

The client side of the preview is tested against a production core and the real
renderer helper in `core-client-e2e` (`--test preview_cef`, ignored by default). It
needs `evorch-renderer` and the helper built, and `EVORCH_RENDERER_EXE` naming the
renderer:

- `a_conversation_reaches_the_artifact_its_preview_and_its_inspection_after_resync`:
  a conversation reaches an artifact's body, its preview (frames as a texture) and
  the preview's inspection result by clicks.
- `a_full_core_renderer_does_not_stop_a_window_from_opening_a_preview`: every slot
  of the core's renderer is taken, and a window still shows its preview.
- `an_agents_inspection_works_without_a_gui_and_beside_one`: an agent's page answers
  with no GUI, beside a window's preview, and after the window is gone.

- `both_open_entries_run_the_page_in_the_windows_own_helper_without_the_core_renderer`:
  a real GUI process (a copy of the test executable bound as the `gui` caller of the guard bundle, so
  `bind_installed("gui")` runs as in the product) opens a page larger than 256 KiB, with its control after
  the first 256 KiB, an image and a CSS background, from the conversation's card and then from the Artifacts
  view. With each it runs the page, clicks, types (a paste is not forwarded), resizes, asks for Notices,
  Capture and Inspect, and closes. The page runs the probes of `leak.html` (fetch and XHR to a loopback
  listener, the internet and a file, WebSocket, images from the internet and a file, a popup, the clipboard,
  WebRTC, a beacon, a prefetch, an iframe, a form post, a navigation); each is refused, the Notices say
  so, and the listener is never reached. A proxy in front of the core's socket records, on receipt, every
  request of the window's connections (read to their end): none is a request of the core's renderer or the
  old `open_preview` (an explicit list of the wire names), and the window opens no data connection. A
  client that makes those requests through the same proxy is seen on it. The non-ignored test
  `the_tap_recognizes_every_request_for_the_cores_renderer_and_the_old_preview` serializes the real
  protocol types to check the names.
- `a_window_without_its_renderer_shows_the_reason_and_the_source_and_starts_nothing`: with no bundle beside
  the executable, a caller altered after binding, or no helper where it is said to be, the pane gives each
  its own reason, shows the head of the page's source (a line of the fixture) and says it was cut at
  256 KiB; no process runs below the window, the page reaches nothing and the core's renderer is not asked.
- `a_killed_window_takes_only_its_own_helper_with_it`: one of two windows is killed. After its helper tree
  has ended, the test tells the other window to resize: its page reports the new size and its helper
  delivers a frame after it. The agent's page in the core's renderer answers throughout.

The first test also asserts that none of it reached the core's renderer (it stays
stopped and holds no tab). The window starts its own helper under the guard bundle
(`EVORCH_PROCESS_GUARD_BUNDLE`) that `scripts/guard-cargo.sh` supplies.

The core of the test starts the renderer under a process-guard bundle, so prepare one
and run through `scripts/guard-cargo.sh` as CI does (the `cef-e2e` job). The bundle
script needs `jq` on `PATH`; install it first if your environment does not have it:

```sh
nix develop
export "$(scripts/guard-artifact.sh prepare --profile release --out /absolute/outside-target/guard)"
cargo build -p evorch-renderer
cargo build -p browser-cef --features cef --bin evorch-cef-helper
export EVORCH_RENDERER_EXE=$PWD/target/debug/evorch-renderer
scripts/guard-cargo.sh run -p core-client-e2e --test preview_cef --run-ignored only --success-output immediate --no-tests fail
```

### Local caveats for the Chromium and CEF tests

CI (the `browser-e2e`, `cef-e2e` and `release-expiry` jobs) is the reference environment. Three
local setups fail for reasons that are not product bugs. Do not loosen a test to
get around them.

- **Long `TMPDIR`.** Chromium binds its `SingletonSocket` to a path under
  `TMPDIR`. When that path exceeds the `AF_UNIX` `sun_path` limit, Chromium
  cannot start (SIGTRAP). A thread scratch under the sandbox `$TMPDIR` can be
  long enough. Run the Chromium tests with a short `TMPDIR` (a short directory,
  or `TMPDIR=/proc/self/cwd` from a short working directory).
  [renderer-measurement.md](renderer-measurement.md) uses the same workaround.
- **cargo fork and the CEF helper.** The turtton/cargo fork does not put test
  executables in `<profile>/deps`, so a test that looks for `evorch-cef-helper`
  beside its target directory (for example the ignored
  `terminating_after_sending_a_screenshot_completes_its_waiter` in `browser-cef`)
  does not find it. Build the helper
  (`cargo build -p browser-cef --features cef --bin evorch-cef-helper`) and set
  `EVORCH_CEF_HELPER` to its absolute path.
- **Nix Chromium and `core_browser_expiry`.** The cell finds the Chromium it
  started by matching `--remote-debugging-port=0` in the process arguments and
  `HOME=<cell home>` in its environment (`find_target_root`). A Chromium built
  and wrapped by Nix can present different arguments or environment, so the
  cell can report `expected exactly one target root` or a HOME mismatch. CI runs
  the cells with the runner's Chrome (`CHROME`). Rely on CI for those cells, or
  name a Chromium that keeps its arguments and environment with `CHROME`.
