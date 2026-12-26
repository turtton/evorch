# Embedded Browser

The agent browser (launch, CDP, network guard) lives in `crates/browser` so
runtime and tools can use it. The GUI tab that watches it is always built: it
reads the core through the protocol and links neither `browser` nor CEF, so a
plain `cargo build -p gui` needs no CEF distribution. CEF is linked by
`browser-cef` (its `cef` feature) and `evorch-renderer`; building those needs
the distribution (see [Building](dev/browser.md#building)).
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
- **`yolo` skips the URL and upload reviews, not the browser's technical checks.** The
  browser proxy and CDP Fetch checks stay as they are (unlike `web_fetch` and
  `web_search`, which skip NetworkGuard's HTTPS and address checks in `yolo`,
  [ADR 0055](adr/0055-yolo-without-sandbox-and-destination-checks.md)). The
  proxy and NetworkGuard permit loopback and RFC1918 addresses: review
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

- When a run of a conversation opens its first page, the tab comes to the
  front. In the default layout it is in the right-bottom tab group with
  Artifacts and Pull requests; saved layouts keep their chosen placement.
  Keyboard focus stays where it was.
- The two right-hand tab groups use compact tabs. Inactive icon-only tabs have
  a 40×24 press target and 8-point gaps, with no ×. Close a closable tab from
  its right-click **Close** menu or with Shift+click; its tooltip says
  **Shift+Click to close**.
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

## In-app HTML preview (CEF)

This section covers two different things. Keep them apart:

- **The current desktop preview** (next subsection): what the GUI does today.
  The GUI owns the renderer helper and shows its frames in the Browser pane.
- **The legacy in-process `CefView`** ("Isolation and the legacy `CefView`"
  below): the egui widget in `browser-cef` (`crates/browser-cef/src/view.rs`)
  that ran CEF
  inside the GUI process. The product GUI no longer uses it. Its native popups
  and modal for JS dialogs are not features of the current desktop preview.

### Current desktop preview

- **Where it opens.** Open preview in the Artifacts view opens an HTML artifact
  in the Browser pane; other artifacts open in the Artifacts view. The card of
  an HTML artifact in a conversation has no Open button and does not open the
  pane. It shows one still picture of the page (see "Pictures on cards"
  below), which can be pressed to run the page live in the card (see "Live page
  on a card") and enlarged in a modal; the user can also hand the page to the
  desktop's default application (see "Open in default app" below). A card's
  picture does not wait for a pane Open and does not use it.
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
  - Copy: Ctrl+C on a selection in the pane or live card copies that selection
    to the host clipboard. The GUI asks headless CEF for the selected text only
    on that explicit shortcut; a script's clipboard write cannot reach the
    host. The native CEF context menu remains disabled.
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
  Portal, an external application or the core's renderer on its own; only the
  user's explicit "Open in default app" (below) reaches an external application.
- **Isolation.** The isolation is the same as below: the artifact origin,
  request and navigation filtering, the CSP, the unreachable proxy, and WebRTC
  removal.
- **Pictures on cards.** A card of an HTML artifact has a frame (in the
  Conversation, Run and Subagents transcripts) whose height is 16:9 of the card's
  width, at most 0.7 of the transcript's scroll area and at least 120 points,
  the same in every state. While the frame is in view, the window reads the
  page the same way as an Open (the one verified read of the connection, only
  when it is free), opens it in a short-lived tab of the same helper (960x540,
  scale 1, no streaming) and keeps the captured 960x540 picture in memory, shown
  whole in the frame and never enlarged: nothing is written to disk. The helper
  takes the one picture itself, when the page has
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
  policy); the picture itself is not interactive, but pressing it makes the card
  live (below).
- **Live page on a card.** Pressing the still picture of a card in the
  Conversation tab runs that page in place, in the frame of the card, as a
  preview of the same helper (it takes one of the four places). The window has
  at most one: pressing another card's picture puts the earlier card back to the
  picture it had. The page stops drawing while it is out of view and is closed
  when the conversation is switched; an Open that goes to the Browser pane
  closes it first. The Run tab and the Subagents panes show still pictures only.
  Input is forwarded as in the pane; the wheel goes to the page only while it
  has the keyboard and the pointer is over it. **Stop live page** is in the
  card's header, outside the page, and gives the card its picture back. A lost
  page offers **Open again**. Where no renderer can run the page, including the
  wasm32 build, pressing the picture does nothing. The card can also be enlarged
  in a modal of the window (the same live page, moved; Esc, × or the backdrop
  closes it; see [conversation-artifacts.md](conversation-artifacts.md)).
- **Open in default app.** A user's explicit request (the right-click menu of a
  card's row in the Conversation, Run and Subagents transcripts, the header of
  the enlarged modal, or the frame of a card where no renderer can run the
  page) hands the verified page to the desktop's default application for
  `text/html` through the XDG Desktop Portal (`OpenURI.OpenFile`, with a
  read-only file descriptor). It is the only path to an external application,
  and never an automatic fallback. It is done when the portal accepts the call;
  a refusal or a failure is shown once in the status line, and nothing after the
  acceptance is followed. The page is written to an `evorch-*.html` file in the
  operating system's temporary directory (mode 0600, created exclusively) that
  evorch does not delete. It does not use the helper, and the page it opens is
  outside the isolation below (ADR 0034).
Figures for Open and wheel input before and after the move are in
[renderer-measurement.md](dev/renderer-measurement.md) §11.

### Isolation and the legacy `CefView`

The CEF renderer (`browser-cef`'s `cef` feature, run by `evorch-renderer`) renders presented HTML artifacts (`.html`/`.htm`)
off-screen (`crates/browser-cef`, ADR 0034 B). The paragraphs on the user's
pane below describe the legacy in-process `CefView` window and its Portal
fallback. The current GUI has neither (see above). The Nix default package
includes CEF on x86_64-linux (see [Building](dev/browser.md#building)).
A cargo build of `evorch-renderer`, or of `browser-cef` with `--features cef`, needs the
CEF distribution: it reads `CEF_PATH`, and downloads CEF there when the variable is
unset (see [Building](dev/browser.md#building)). `gui` does not link CEF.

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

Conversation cards of HTML artifacts show a still picture of the page, but not
through the legacy `CefView`: the current desktop GUI makes it in the renderer
helper and keeps it in memory only (see "Pictures on cards" above). No
snapshot is written to disk. Pressing the picture runs the page live in the card
(see "Live page on a card"); Open in default app is a separate request.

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
  core starts `evorch-renderer` on demand (see [Building](dev/browser.md#building)); if it cannot, the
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
