# Embedded Browser

The agent browser (launch, CDP, network guard) lives in `crates/browser` so
runtime and tools can use it. The GUI tab that watches it is always built: it
reads the core through the protocol and links neither `browser` nor CEF, so a
plain `cargo build -p gui` needs no CEF distribution. CEF is linked by
`browser-cef` (its `cef` feature) and `evorch-renderer`; building those needs
the distribution (see Building).
Install Chromium separately. No browser is downloaded or opened automatically.

The GUI used to have a manual **Browser** window (navigate a URL, click a CSS
selector and record `browser.action`, `browser.screenshot` and
`browser.dom_diff` diagnostics). It predated the agent tools and the CEF
preview and was removed; presented HTML opens in the in-app preview (below),
and agent pages show in the agent browser tab. The diagnostic codes stay
defined so that events stored by older versions still read.

The agent browser keeps memory bounded: screencasts are limited to 1280x720
and decoded with image allocation limits, and only the latest decoded frame of
the watched page is kept.

## Agent browser tools

When a Chromium or Chrome executable is installed (or named by `CHROME`), the
runtime registers `browser_navigate`, `browser_navigate_back`,
`browser_navigate_forward`, `browser_snapshot`, `browser_click`,
`browser_hover`, `browser_type`, `browser_select_option`, `browser_upload_file`,
`browser_press_key`, `browser_scroll`, `browser_wait_for`, `browser_handle_dialog`,
`browser_tabs`, `browser_switch_tab`, `browser_close_tab`,
`browser_screenshot` and `browser_close` (ADR 0034). WebResearcher and the conversation root Worker may
use them; `sandbox.web_tools_enabled` is their global switch, as for the other
Web tools.

`[tools.browser]` in the user configuration (`~/.config/evorch/config.toml`
or a file its root `include` list names) adjusts them. Project files, environment variables and CLI
overrides cannot set it, because it names a program to run and widens what
agents can do.

```toml
[tools.browser]
enabled = true                    # false keeps the tools unregistered
executable = "/usr/bin/chromium"  # default: CHROME, then auto-detection
max_pages = 8                     # tabs across all runs; more closes the least recently used run
max_tabs = 4                      # tabs per run; a popup beyond this is closed
coordinate_actions = false        # true also registers browser_click_at
```

`browser_click_at` clicks a point given in CSS pixels from the top-left of the
visible viewport, as `browser_screenshot` shows it. It is for targets the
outline cannot name, such as a canvas; refs stay the default.

- One headless Chromium is launched on first use, with a temporary profile.
  Each run gets its own tab; at most `max_pages` tabs stay open across all
  runs, and opening one more closes the least recently used other run with
  all its tabs. A run's tabs close when the run ends or on `browser_close`.
- Links with `target=_blank` and `window.open` open a new tab in the run of
  the page that opened it, `noopener` ones included. The result of the action
  that opened it says so under "Tabs:"; the opener stays the active tab until
  `browser_switch_tab`, and every other tool acts on the active tab.
  `browser_tabs` lists the run's tabs (`t1`, `t2`, ...; ids are not reused)
  with their URL, title and opener. `browser_close_tab` closes one; the tab
  that opened it, or else the newest one left, becomes active.
- A run holds at most `min(max_tabs, max_pages)` tabs. A popup beyond that is
  closed as soon as it is caught (until then its requests pass the same
  checks as any other tab), and the next result says so. A page that
  no run opened, such as one a page could create some other way, is closed.
- Pages are read as an accessibility outline. Elements carry `[ref=eN]`,
  where `N` is the element's DOM node, so a ref stays the same for as long as
  the element exists. The action tools accept any ref of the page as last
  read, including refs that the result left out. `browser_screenshot` returns
  a PNG image result.
- `browser_snapshot` returns the whole outline. With `ref` it returns only
  the part under that element, and with `depth` at most that many levels
  below it. A cut level is summed up in one line ("… 12 more lines
  deeper"), so the agent knows where to look closer.
- The other tools return only what changed in the outline since the page
  was last read. Each change is shown as `+` added, `-` removed or `~`
  changed (with the old line), under the unchanged lines that hold it. Lines
  are matched by their DOM node.
  - The whole outline comes back after `browser_navigate`, after
    `browser_switch_tab`, the first time a tab is read, and when the change
    list would be at least half as long as the outline (a new document, for
    instance). With no change, the result says so in one line.
  - Changes are the default because a full outline after every click
    repeats the whole page, up to 800 lines, while the agent needs to see
    what its action did. The change list says that directly, and it costs
    a few lines. The agent loses nothing by it: refs it does not show keep
    working, and `browser_snapshot` reads the whole page at any time.
- `browser_navigate` and `web_fetch` follow `sandbox.escalation_approval` for
  each URL when the tool policy would otherwise allow the call automatically.
  `auto` (default) reviews whether all targets and effects fit the current
  goal and whether they are safe. Critical risk and partial or unknown scope
  are denied even if the reviewer proposes approval. A policy denial returns
  its reason to the agent unless `sandbox.escalate_to_user_on_deny` is enabled;
  then the user is asked to approve that one call. Review errors such as a
  timeout or malformed verdict instead stop the call without asking the user.
  See [Escalation modes and automatic review](harness-reliability.md#escalation-modes-and-automatic-review).
  `user` asks the user, `off` refuses, and `yolo` skips review. In `off` you
  cannot open a URL with `browser_navigate`, but click, back and forward on
  an already open page still work. Back and forward revisit history entries,
  which load under the same request policy; the back/forward cache is
  disabled, so every entry loads again.
- `browser_wait_for` waits until the active tab shows what the agent names:
  text appearing or disappearing in the outline's names and values, a ref
  appearing or disappearing, no request in flight, the URL containing some
  text, or the URL changing. All named conditions must hold at the same
  check, and the result is the outline.
  - The conditions are checked once, then again after each page event. Page
    events are DOM changes, requests starting or ending, and main-frame loads
    and navigations. A `MutationObserver` reports the DOM changes from an
    isolated world, so the page can neither see it nor send reports through
    it. The Network domain tracks requests in flight.
  - The wait gives up after 1000 page events, which ends it on a busy page.
    A page that does nothing sends no event to count, so the wait also gives
    up after 30 seconds. That is the CDP request timeout the agent browser
    already uses, so a wait blocks the run no longer than one stuck CDP
    command could. A wait that gave up is an error result that still
    carries the outline, and the agent may wait again.
  - Network idle means no request in flight at a check, not a quiet period.
    Long-lived requests such as EventSource streams keep it from holding,
    and WebSockets do not count.
- `browser_select_option` picks `<select>` options by value or visible label
  and fires `input` and `change`, as a selection by the user would.
- `browser_upload_file` sets the files of a file input through
  `DOM.setFileInputFiles`. Only files the run's sandbox may read are accepted:
  the same boundary as `read`, judged after links are resolved, with no
  `unsandboxed` escape, and no uploads at all from an executor without a
  sandbox boundary. Files over 32 MiB and files the secret guard recognises as
  credentials (key blocks, API key shapes, configured credential values) are
  refused; other secrets such as an arbitrary `.env` are only kept out by the
  boundary. The ref must be a file input, and the files must be regular files.
  Upload follows the same four modes as navigation. In `auto` the reviewer
  checks the receiving document's URL and origin, the page URL, and the file
  paths and sizes against the current goal. As with URL review, a policy
  denial only reaches the user through the enabled deny fallback; a review
  error stops the upload. Both `user` mode and `auto` fallback show the
  receiving frame's origin and the filenames and sizes for confirmation.
  Core opens each approved file through its sandbox boundary and gives Chromium
  a private copy of exactly the bytes that passed the credential check. The copy
  keeps the resolved filename. Reviewed uploads send the same snapshot that was
  reviewed, even if the source has since changed. The page can send the files
  only through the proxy and Fetch rules below.
  The copies live under `/var/tmp/evorch-browser-upload-<uid>`. If the run's
  sandbox includes the staging directory, any ancestor, or any descendant,
  the upload is refused. This is checked before copying and immediately before
  dispatch. It does not cover allowed directories added after upload or the
  boundaries of other projects' runs.
  Chromium may read the copies after the tool returns, so it keeps them until
  its process group is confirmed reaped. They can accumulate in long-lived
  browser sessions, and remain on disk if reap cannot be confirmed or core is
  forcibly terminated.
- **`yolo` skips the URL and upload reviews, not the technical checks.** The
  proxy and NetworkGuard still permit loopback and RFC1918 addresses: review
  no longer stops inappropriate requests to these addresses, sensitive data in
  otherwise valid URLs, or unrequested uploads. WebResearcher has no shell, so
  this opens unreviewed sending paths it did not have before. A role restriction, disabled Web tools,
  and policy `Deny` still block calls. An explicit policy `Ask` still asks the user.
- JavaScript dialogs never wait for an answer. Alerts are closed and
  `beforeunload` lets the page go. Confirm and prompt dialogs are dismissed
  unless `browser_handle_dialog` answered them for the action that opened
  them, so nothing a page guards behind a confirmation runs unless the agent
  asked. Each dialog is listed in the next result. An open dialog would block
  the page and every further tool call on it, which is why none is held open.
- Chromium reaches the network only through a loopback proxy that evorch
  starts with it (`--proxy-server`, with `--proxy-bypass-list=<-loopback>` so
  loopback is not bypassed). The proxy applies the `web_fetch` rules to every
  CONNECT tunnel and plain HTTP request: only TLS tunnels pass, link-local and
  CGNAT addresses are refused, and the proxy dials exactly the addresses it
  checked, so DNS rebinding cannot swap them. WebSockets and worker or
  service-worker fetches take the same path.
- Requests the CDP Fetch domain can pause (navigations, redirects,
  subresources and frames) are also checked there first, and refused ones are
  listed in the next result.
- New tabs are caught before they run anything. A second CDP connection asks
  the browser to auto-attach to every new page and hold it
  (`Target.setAutoAttach` with `waitForDebuggerOnStart` and `flatten`). Fetch
  interception is enabled on the held tab, and only then does it resume, so a
  popup's first request is checked like any other, and it goes through the
  same proxy.
- QUIC is disabled and WebRTC is limited to proxied UDP. TLS certificate
  errors fail the load. Pages see the window's own size (1280 wide): evorch
  does not emulate a viewport.

### Watching the agent browser

In GUI builds with the `browser` feature, a read-only **Browser** tab shows
the agent pages of the open conversation. Every executor of the process,
including the ones runs build for their own sandbox, shares one agent browser.

- When a run of a conversation opens its first page, the tab appears in that
  conversation's subagent region (beside the Subagents tab) and comes to the
  front of it. Keyboard focus stays where it was.
- The tab belongs to its conversation: opening another conversation takes it
  out of the dock, and coming back puts it back, in front only if it was in
  front when the conversation was left.
- It shows the run that last used a browser tool. When several runs of the
  conversation opened pages, a Run picker switches between them.
- Each `browser_*` tool card has a **View** button that shows that run's page
  in the tab, opening the tab again if it was closed. Closing the tab hides it
  until a run of the conversation opens another page or View is used.
- Only the shown run's active tab is screencast, and only while the Browser
  tab is drawn; a tab behind another one or out of the dock stops it. When the
  run switches or closes tabs, the view follows its active tab and names it
  above the frame.
- A page that closed keeps its last frame with "The page was closed." The last
  frames of up to eight runs are kept. Pages do not survive a restart, so a
  saved layout does not bring the tab back.
- The stacked panes of the Subagents tab can show a run's page too (the
  **Browser** button of a pane, enabled while the core lists a page for that
  run). It is the same single observation: the pane whose Browser or
  **Observe this run** button was pressed last is watched, and every other
  pane keeps its last frame as a still picture with its age ("12s ago") and
  the same button. A pane whose still was pushed out of the eight kept says
  "No image". The watch is held only while a pane (or the Browser tab) draws
  that run's page; a pane scrolled out of view, switched back to its
  transcript, or a minimized window lets it go, and no other pane takes it
  over. The list of runs is read while the Subagents tab shows panes and again
  every 30 seconds, so a page that opens later enables the button at the
  next read (about 30 seconds in the normal case; the period waits while a read
  is out and stops after a failed one until Retry list).

The latest actions (every browser tool call, with failures), refused requests
and closed dialogs are laid over the frame. Typed text is
shown up to 40 characters. The tab never sends input to the page.

## Low-memory verification

Use `CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`.

- `cargo test -p gui --test workbench_shell -- browser::`
- `cargo test -p gui --test workbench_shell -- agent_browser_workbench::`
- `cargo test -p browser`
- With installed Chromium: `cargo test -p browser --test agent_chromium -- --ignored`

The Chromium integration test uses only an ephemeral localhost HTTP fixture.
It is ignored by the normal test run to avoid launching Chromium implicitly.
See [gui-verification.md](gui-verification.md) for the full GUI verification
layer matrix, where this test is layer L6.

## In-app HTML preview (CEF)

This section covers two different things. Keep them apart:

- **The current desktop preview** (next subsection): what the GUI does today.
  The GUI owns the renderer helper and shows its frames in the Browser pane.
- **The legacy in-process `CefView`** ("Isolation and the legacy `CefView`"
  below): the egui widget in `browser-cef` (`crates/browser-cef/src/view.rs`)
  that ran CEF
  inside the GUI process. The product GUI no longer uses it. Its features
  (native popups drawn over the pane, a modal for JS dialogs, copying to the
  host clipboard) are covered only by the `interaction` test of `browser-cef`.
  They are not features of the current desktop preview.

### Current desktop preview

- **Where it opens.** Open on an HTML artifact card in the conversation, or
  Open preview in the Artifacts view, opens the artifact in the Browser pane.
  Other artifacts open in the Artifacts view. The card of an HTML artifact also
  shows one still picture of the page (see "Pictures on cards" below); Open
  does not wait for it and does not use it.
- **Who renders it.** The window renders the page in a helper it starts itself.
  The GUI reads the stored HTML of the artifact from the core with the
  artifact queries `Get` and `ReadContent` (the whole page, checked against
  its reference, size and digest, one page at a time). It hands the bytes to
  `evorch-renderer`, which it starts through process-guard on the first Open
  (`bind_installed("gui")`) and stops 30 seconds after the last preview closed.
  After that, frames, input, resize, Capture, Notices and Inspect go between the
  GUI and its helper only: the core's renderer, its session and tab budget and
  its data plane are not used. The core still owns the helper of
  `inspect_artifact` and the agents' observation, which a window neither needs
  nor affects.
- **What the user can do.**
  - Input: mouse, wheel, keys and IME are forwarded. A host paste is not
    forwarded: the page never reads the host clipboard (ADR 0034).
  - The page follows the size of the pane.
  - Capture, Notices (the requests the offline policy blocked, and the dialogs
    the page opened), and Inspect (Layout, Accessibility, DOM).
  - At most four previews are open.
- **JS dialogs.** The preview page is an offline artifact page with dialogs
  suppressed: `alert` is closed, `confirm` and `prompt` are dismissed, and
  Notices lists them. No modal is shown.
- **When it cannot show the page.** If the page cannot be read, or the tab is
  lost (helper crash, a disconnect from the core, a change of conversation), the
  pane shows the reason and Open again. If no renderer can run at all (no CEF,
  helper or guard bundle), the pane shows the reason and the page's HTML source,
  bounded to the first 256 KiB, and runs nothing. Nothing is sent to the XDG
  Portal, an external application or the core's renderer.
- **Isolation.** The isolation is the same as below: the artifact origin,
  request and navigation filtering, the CSP, the unreachable proxy, and WebRTC
  removal.
- **Pictures on cards.** A card of an HTML artifact has a frame of a fixed height
  (120 points, in every state). While the frame is in view, the window reads the
  page the same way as an Open (the one verified read of the connection, only
  when it is free), opens it in a short-lived tab of the same helper (960x540,
  scale 1, no streaming) and keeps a 320x180 picture in memory: nothing is
  written to disk. The helper takes the one picture itself, when the page has
  finished loading and Chromium has returned the screenshot, and closes the tab
  before it answers; nothing in this path is decided by how long the page took.
  The only time limit is a safety valve of 120 seconds for the whole card,
  because a page that never finishes loading gives the helper no event to wait for:
  such a card holds the one card place and a renderer process until then (it used
  to be given up after about 0.75 seconds), and then fails with a message of its
  own. This is the only reason the helper starts without an Open: it
  starts when an HTML card is in view and the window is connected, not at
  startup (it still stops 30 seconds after its last tab closed). One picture is
  made at a time, the newest card in view first, and there are at most 16 per
  conversation. A card out of view, a measured frame, a held history, a hidden
  or minimized window and a disconnected window start nothing. A picture that could not be made says
  so until the conversation or the connection changes, and is not retried by
  itself. A pane Open always goes first and never waits for the card's page: it
  takes the reader and its tab place from a picture in the making, the helper
  closes the card's tab at once whatever the page is doing, the Open is sent once
  that close is confirmed, and the card (which shows no failure for it) is asked
  again afterwards if it is still in view. Isolation is that of the pane (same helper, same offline page
  policy); nothing of a card is interactive.
Figures for Open and wheel input before and after the move are in
[renderer-measurement.md](renderer-measurement.md) §11.

### Isolation and the legacy `CefView`

The CEF renderer (`browser-cef`'s `cef` feature, run by `evorch-renderer`) renders presented HTML artifacts (`.html`/`.htm`)
off-screen (`crates/browser-cef`, ADR 0034 B). The paragraphs on the user's
pane below describe the legacy in-process `CefView` window and its Portal
fallback. The current GUI has neither (see above). The Nix default package
includes CEF on x86_64-linux (see Building).
A cargo build of `evorch-renderer`, or of `browser-cef` with `--features cef`, needs the
CEF distribution: it reads `CEF_PATH`, and downloads CEF there when the variable is
unset (see Building). `gui` does not link CEF.

The preview is offline. The artifact is served from
`https://artifact.evorch.invalid` by a scheme handler, every other request and
navigation is cancelled, a Content-Security-Policy is attached, the process
proxy points at an unreachable address, and WebRTC constructors are deleted in
each renderer. A crashed renderer is reloaded up to three times.

What the user could do in the legacy `CefView` pane (not the current desktop
preview):

- Native popups: `<select>` dropdowns and other popup widgets are painted
  over the pane (kept inside it) and take pointer input.
- JS dialogs: `alert`, `confirm`, `prompt` and `beforeunload` open an egui
  modal, and the page receives the answer. Closing the modal is Cancel (OK
  for an alert).
- Copying: copies the user makes (Ctrl+C or Ctrl+X on a selection,
  `document.execCommand("copy")`, and `navigator.clipboard.writeText`, each
  only with user activation) reach the host clipboard. Headless CEF keeps its
  own clipboard, so a hook installed before page scripts reports the copied
  text to the browser process. `navigator.clipboard.write` with
  `ClipboardItem` is not forwarded.
- The page never reads the host clipboard: `readText` and `read` reject with
  `NotAllowedError`, and host pastes are not forwarded.
- Still suppressed: file choosers, `window.open` popups and the context menu.

In practice Chromium did not ask for a `beforeunload` dialog in this off-screen
setup, whether the page or the browser reloaded, so the page leaves without a
prompt. The modal is wired for when CEF does ask.

Legacy `CefView` only: conversation cards showed a snapshot of each HTML
artifact. The current GUI shows no snapshot on the card. ADR 0034 keeps the
static snapshot as the card's intended design, as a separate unit of work. A throwaway browser
renders it offline at 1024×768 DIP under the same isolation, waits for loading
to finish and one more paint, and stores a PNG in
`$XDG_CACHE_HOME/evorch/html-snapshots/<sha256>-v1.png`. Artifacts are
content-addressed, so a cached snapshot is never stale. Snapshots render one at
a time on a worker thread; clicking one opens the in-app preview.

Agents check their HTML artifacts through CEF with `inspect_artifact`. The
action `open` loads an artifact of the caller's conversation into an offline
page that no window shows (1024×768 DIP, same isolation). The page is driven by
the same `PageAgent` layer as the `browser_*` tools, over CEF's in-process
DevTools. The actions `snapshot`, `click`, `hover`, `select_option`, `type`,
`press_key`, `scroll` and `screenshot` work as their `browser_*` counterparts.
There is no `navigate`, `back` or `forward`: the tool takes no URL and the page
cannot navigate, so nothing leaves CEF. Refused navigations and
popups are listed in the next outline. Nobody sees the page's JS dialogs:
`alert` is closed, `confirm` and `prompt` are dismissed (`false` and `null`),
`beforeunload` leaves, and the next outline lists each under "Dialogs:" by
its kind and what was done, such as `confirm (dismissed)`, never with the
page's own text. Known limitation: the question a `confirm` or `prompt` asked
is therefore not shown to the agent.

- Who can use it: visual Workers, and the conversation's root Worker or root
  Orchestrator, the same agents that capture or present artifacts. Ownership
  is checked against the artifact store as for `present`.
- Pages: each run has one page, and at most four are open at once. A run's
  page closes when the run ends or on `close`.
- Startup: the core registers `inspect_artifact` whether or not the helper is
  installed or running, so the tool schema does not change when the helper
  starts, stops or crashes. Neither the GUI nor its lifetime is involved. The
  core starts `evorch-renderer` on demand (see Building); if it cannot, the
  tool call returns the error and the tool stays registered.
- Legacy in-process `CefView` (not the current product): CEF was not started
  with the GUI. At startup evorch only checked that
  the helper (`evorch-cef-helper`) existed and registered the artifact pages
  and the tool. CEF was
  initialized on the GUI thread (which also shut it down) when the first HTML
  preview, card snapshot or `inspect_artifact` call needed it.
  - An `inspect_artifact` call that arrived first asked the GUI thread to
    initialize CEF and waited for it up to the page timeout (30 seconds). A
    request that timed out did not start CEF later.
  - If initialization failed, the tool call returned it as an error; the
    registered tool was not removed. The result, success or failure, was kept, so
    later calls did not try again. A preview that could not start went to the XDG
    Portal.
  - While the window was hidden or minimized, eframe skipped `ui` but still ran
    `logic`. The request was served in the `logic` pass, so tool calls did not
    depend on the window drawing frames.
  - Frame rates: off-screen rendering was capped at 30 fps for the preview window
    and 10 fps for agent pages. Card snapshots stayed at 60 fps: a lower rate
    exposed a blank-frame capture in the isolation test when it was tried.
  - Runtimes without the GUI did not offer the tool. The core now offers it
    without a GUI (ADR 0045 §3).
- Why it is separate from `browser_*`:
  - It reaches different agents.
  - It needs no network permission.
  - It has no URL parameter that would need refusing.

Rendering is headless (`--ozone-platform=headless`) with the GPU disabled. The
Chromium sandbox relies on unprivileged user namespaces; the SUID
`chrome-sandbox` is not shipped. `EVORCH_CEF_NO_SANDBOX=1` disables the sandbox
on hosts without user namespaces, `EVORCH_CEF_HELPER` overrides the helper path
(default: `evorch-cef-helper` beside the executable) and `EVORCH_CEF_LOG=<file>`
writes a verbose CEF log.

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
