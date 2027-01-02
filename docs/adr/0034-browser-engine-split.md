# ADR 0034: Split the browser foundation by purpose: CEF OSR for HTML preview, external Chromium over CDP for agent browsing

## Status

Accepted (2026-10-18). It closes the question of an in-app webview and interactive HTML in the conversation that
[ADR 0029](0029-conversation-artifacts.md) had deferred. It settles the browser pane that ADR 0029 stage 2 left open.

Amendments:

- 2026-10-22: the Nix default package includes CEF on x86_64-linux. The cargo `cef` feature stays opt-in.
- 2026-10-23: the separate browser window was removed. The agent browser moved from a window into a per-conversation dock tab.
- 2026-12-01: the desktop preview is drawn by a renderer helper owned by the GUI. When CEF is unavailable, the preview shows the source instead of handing the page to an external app.
- 2026-12-12: a conversation card shows a larger still image, which becomes live in place when pressed (one live window at a time). A card can also be expanded to a modal, and an explicit "open in default app" action was added. The second change moves the trust boundary for explicit user actions, and the user approved it.
- 2026-12-24: "Open in default app" also accepts verified PNG, JPEG, GIF and WebP images, from the image card menu and the View pane. The user approved it.

## Context

Available parts at the time:

- The opt-in `browser` feature drove an external Chromium through CDP and drew screencast frames as a texture. It supported navigate and CSS-selector clicks only. It did
  not forward mouse, keys, or IME, and the agent could not use it.
- An `present`ed HTML artifact could only be passed to an external app through the desktop portal.
- The agent's web tools were search and fetch only.
- Tool results carried text only, and MCP images were discarded.

Two needs followed: (A) agent browsing with navigate, click, type, scroll, screenshot, and structure retrieval, with images returned to the model; (B) interactive
artifacts inside the app, rendered offline with no network.

Candidates were compared with a prototype on the same fixtures. The main results:

- An embedded webview based on the platform webview could not be embedded under Wayland, had no DevTools protocol for the agent, and added a large dependency.
- CEF off-screen rendering drew native popups (select, date, colour) that screencast did not show, at 2x resolution on HiDPI, with lower CPU and memory in the measured case. It
  also supported an isolated renderer process that the GUI survives. Its drawbacks were the distribution size of about 310 to 375 MB, and that it ignored per-context network and WebRTC settings,
  so it could not share normal browsing.
- For agent browsing, the external CDP Chromium worked as well as CEF on the accessibility-tree snapshot scenarios and kept normal browsing separate.

## Decision

### Engine by purpose

- **B, HTML preview, uses CEF off-screen rendering embedded in egui.** Input (mouse, wheel, keys, IME, cursor, popups, dialogs, clipboard) is forwarded by evorch.
  - The 2026-12-01 revision decided to move the rendering into a helper process owned by the GUI (see the amendment below). The original in-GUI design is superseded.
  - Clipboard: the page can only send copies to the host. It cannot read the host clipboard. Copy events, `execCommand('copy')`, and `navigator.clipboard.writeText` are captured.
  - On pages no user is watching (agent pages), dialogs are auto-handled: alerts are closed, confirms and prompts are cancelled, and the result is recorded.
  - CEF is used only to show `present`ed artifacts and for the agent to check them offline, not for general browsing, because CEF cannot apply network settings per context.
  - Containment is layered: artifacts are served from a fictitious origin through a scheme handler; every other request is cancelled; a CSP applies; the process-wide proxy points nowhere; the WebRTC API is removed.
    A containment test is kept permanently.
- **A, agent browsing, uses an external Chromium driven over CDP.** It is headless and runs untrusted pages in a process separate from the GUI. Reachable hosts follow the same network policy as
  `web_fetch`, enforced through CDP fetch interception. The user can watch agent browsing in a screencast pane, which is an observation tool and accepts that native popups are not shown.
- **One agent tool layer, with a swappable CDP target** (the external Chromium, or CEF's in-process DevTools). The page structure comes from the accessibility tree, with a reference for each element.
  Actions use references. Coordinate actions are opt-in. The model does not guess CSS selectors. CEF as a target is used for the agent to check its own HTML offline ([ADR 0029](0029-conversation-artifacts.md) stage 3).

### Prerequisites

- Tool results can carry images, with provider differences absorbed by the canonical message normalisation (formerly ADR 0020, now deleted; its rules are in the code). MCP images are passed through, not dropped.
- Browser session management is split out of the GUI crate, so runtime and tools can use it.

### Conversation cards

- An HTML card shows a static snapshot taken with CEF.
- Opening a card showed an interactive page in the CEF pane. The fallback to the desktop portal was dropped by the 2026-12-01 revision.
- No multiple live browsers inside the scrolling conversation, because each browser has its own renderer process and memory grows with each.

### Amendment 2026-12-01: preview source, and no fallback when CEF is unavailable

- The HTML artifact the user opens is shown and operated in the browser pane. The card shows a static snapshot and opens the pane on demand.
- The desktop preview is to be drawn by a GUI-owned renderer helper. This was decided on 2026-12-01 and was not yet implemented in the latest version of this ADR; the core owns the helper for now. Its content is fetched from the core through the existing read path. After display, input, resizing, frames, capture, notices, and inspection
  do not go through the core. The agent's own artifact inspection still runs on the core-owned helper.
- If CEF, the helper, or the required bundle is unavailable, the pane shows the reason and a bounded HTML source. **The page is never handed to the desktop portal or an external browser, nor to the core renderer.**
  External apps are outside the containment, so this replaces the portal fallback.
- First-version scope: self-contained HTML (with images embedded as data URIs at import), and the existing preview input, resizing, capture, notices, and inspection. Dialogs and clipboard copy
  integration of the old CEF view, extra HiDPI work, and page state across disconnects are not included.
- Paste from the host clipboard is not forwarded to pages. This is a deliberate change from the earlier preview. Ordinary key input and Japanese IME are kept.
- The helper applies the same containment as the core renderer.

### Amendment 2026-12-12: live card in place, and explicit open

- A still image is shown large, at 16:9 with a size limit relative to the transcript, and is not written to disk. Pressing it makes that card's page live in place, through the same helper and the same containment.
  Only one live page exists per window. Pressing another card returns the previous one to its still image. Scrolling out stops rendering, and switching thread closes it. Opening the pane closes the inline live page first.
  Wheel input goes to the page only when the page has keyboard focus and the pointer is over it. Stopping is done by a control outside the page. Without a renderer, or on wasm32, the card does not go live.
- A card can be expanded to a modal. The modal reuses the existing live page and creates no new one. It is closed by Escape, a close button, or a backdrop click. Expansion is allowed only for the user's
  own conversation cards and only when a renderer is available.
- An explicit "Open in default app" action sends a verified HTML file to the OS default app for `text/html`. It runs only when the user chooses it, with no confirmation prompt and no automatic fallback.
  The file is written to a temporary location with exclusive creation and owner-only permissions, is opened read-only, and is handed to the desktop portal's open-file method. Completion is the portal's acceptance of
  the request. Later results are not tracked. Temporary files are not deleted automatically, because the opened app may read them later.
- This explicit action changes the trust boundary: the page then runs outside evorch's containment, with scripts that can reach the network. The user approved this change. The browser pane and the live cards keep their containment.
- Known limits: some sandboxed browsers cannot read the temporary location, and real display in a browser was not checked.

### Amendment 2026-12-24: images in the default app

- Scope: the explicit "Open in default app" action also accepts image artifacts of type `image/png`, `image/jpeg`, `image/gif` and `image/webp`. It is offered on the caret menu of an image card (and on the context menu of its row) of the conversation shown in the window, and on the info row of a shown image in the View pane. It is desktop only: the Web build offers no entry. It runs only when the user chooses it, with no confirmation prompt and no automatic fallback. An image that the View pane or the Artifacts pane failed to decode is never handed to the default app on its own.
- Verification: the bytes are read by reference through the same client data plane the View pane uses, at the same 8 MiB limit, and are handed to the system only if all of these agree: the SHA-256 of the received bytes equals the blob's digest (checked by the connection actor), and that digest equals the SHA-256 digest of the artifact reference (checked by the client); the number of received bytes equals the blob's declared length (`BlobStart.total_bytes`; an artifact reference carries no length); the blob's media type equals the type the card declared; and the first bytes of the content are the signature of that type (PNG, JPEG SOI, GIF87a/GIF89a, RIFF…WEBP). Anything else is refused with one note in the status line, and nothing is handed over. The signature check does not decode the image.
- File and hand-off: the same rules as for HTML. The file is created exclusively with owner-only permissions, opened again read-only and checked to be the same regular file, and given to the desktop portal's open-file method. Its extension (`.png`, `.jpg`, `.gif`, `.webp`) comes from the verified type, never from the declared type or the title. Completion is the portal's acceptance of the request. Later results are not tracked, and temporary files are not deleted automatically.
- Trust boundary: the image is then decoded by an external program, outside the limits evorch applies when it decodes an image itself. evorch checks identity and type only, not that the image is well formed. The 2026-12-12 decision for HTML is unchanged, and the View and Artifacts panes keep decoding within their limits. The user approved this change (approval record: question-2f9491eaa925f43abe0a04a37653fc53-0).
- Known limits: a damaged or very large image is the external program's to handle; some sandboxed viewers cannot read the temporary location; and real display in a desktop viewer was not checked.

### Distribution

- The CEF stays opt-in as a cargo feature, because a cargo build outside Nix would otherwise need about 1.8 GB of CEF. The Nix default packages include CEF on x86_64-linux. The `browser` feature of the GUI is on by default, because the runtime
  and the tools already depend on the browser crate, so no dependency is added.
- Nix fetches the CEF distribution matching the pinned version, with a fixed hash, strips the library, and trims locales. The helper binary sits beside the GUI binary.
- The setuid sandbox helper is not used. The user-namespace sandbox is relied on. GPU is disabled by default; a GPU path is to be evaluated later.

## Consequences

- The user can operate a `present`ed HTML mock as a real Chromium in the app. Popups, HiDPI, IME, and CPU load are better than with screencast.
- The agent can browse with stable references, and the pages it browses are kept in a process separate from the GUI.
- There are two Chromium engines, the bundled CEF and the external Chromium.
- The distribution grows by about 310 to 375 MB. CEF updates need roughly a day of work about once a month.
- In the earlier in-GUI CEF design, a crash of the browser process would take the GUI down. The helper process avoids that now.

## Open questions

- Whether CEF handles Japanese input correctly on the user's compositor and input method (conversion display, candidate window, Enter on commit). The user checks on real hardware.
- Whether to use the GPU path (dmabuf import). It is to be evaluated after the library mismatch in the development shell is fixed.
- The question of moving CEF into a sidecar process is resolved: CEF runs in a renderer helper separate from the GUI ([ADR 0045](0045-single-core-and-client-protocol.md), section 3). Whether the desktop preview helper is owned by the GUI is decided (2026-12-01) but not yet implemented; the core owns it today.
