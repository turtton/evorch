# Conversation artifacts

Agents can show images and HTML mocks to the user as cards in a conversation,
for example to compare UI layouts. Capturing and presenting are separate
permissions ([ADR 0029](../intents/evorch/decisions/0029-conversation-artifacts.md)).

## Tools

`render_artifact` stores the current content of a workspace or `$TMPDIR` file and
returns an `artifact_id`. It does not show anything to the user. It is available to:

- a Worker delegated with the `visual` category;
- the conversation's own root Worker (`conversation` category).

`present` shows up to eight captured artifacts as one card in the conversation.
Only the conversation owner may call it: the root Worker or root Orchestrator of
a user-facing conversation. Delegated agents return their `artifact_id` values in
their result, and the Orchestrator presents them.

`inspect_artifact` opens an HTML artifact of the caller's conversation in an
offline CEF page. The agent reads the page as an accessibility outline, clicks
or types by ref, and takes screenshots. Only `evorch-gui` built with the `cef`
feature (on by default) offers it
([browser.md](browser.md)). The agents that may capture or
present artifacts may use it.

These conditions come from the runtime (category, root, purpose), not from model
input. Each tool checks them again when it runs.

## Generated materials

[`generate_image`](image-generation.md) creates or edits material images in the
workspace or this thread's `$TMPDIR`. Save a variant and reference it relative to
an HTML mock, then call `render_artifact`. The UI itself must be built in HTML,
not replaced by a generated screenshot. A root Orchestrator delegates this work
to a visual Worker and presents its returned artifact IDs.

## Capture rules

- The file must be a regular file inside the run's workspace or its thread's
  temporary directory (`$TMPDIR`, [ADR 0033](../intents/evorch/decisions/0033-file-tool-path-boundary.md))
  after symlinks are resolved. Relative paths resolve from the workspace root.
  Another thread's `$TMPDIR` and allowed directories
  ([ADR 0032](../intents/evorch/decisions/0032-project-allowed-directories.md)) are not
  sources, even when file tools can read them. Reference material and drafts
  can stay in `$TMPDIR` so they do not touch the repository. Reads use retained
  root directory descriptors, refuse symlinks in every resolved path component,
  and check the opened descriptor is a regular file; concurrent symlink or FIFO
  replacements cannot redirect or block a capture.
- Supported formats: `.png`, `.jpg`/`.jpeg`, `.gif`, `.webp` up to 8 MiB, and
  `.html`/`.htm` up to 2 MiB as written. The content must match the extension.
- HTML is rejected when the secret guard detects a credential in it. The guard
  checks the HTML as written, before images are inlined.
- Each capture is an immutable copy. Editing or deleting the working file never
  changes what was presented, so capture again after each revision.

### Images referenced by HTML

The stored HTML must not need other files, because the preview loads nothing
else ([browser.md](browser.md)). Capturing HTML therefore inlines the images it
references by path ([ADR 0038](../intents/evorch/decisions/0038-image-generation.md)):

- `<img src>` values and CSS `url()` in `<style>` elements and `style`
  attributes become `data:` URIs. Paths resolve like a browser opening the real
  HTML file (after symlinks): relative to its directory, `/` from the
  filesystem root, with `?query` and `#fragment` ignored and percent escapes
  decoded. Attribute values decode the complete WHATWG character-reference
  table (including legacy names), and CSS uses tokenization for escaped `url`
  names, strings and comments. CSS nested more than 128 blocks/functions is
  rejected rather than leaving deep references unresolved.
- HTML `<style>` text is literal; plain SVG/MathML `<style>` text decodes
  character references in Data context (legacy-name exceptions apply only to
  attribute values). CSS is parsed over the whole style element with source
  offsets preserved. Foreign style elements containing a literal `<` (including
  CDATA, comments, child markup, or even `<` in a CSS string), or lacking an
  explicit closing tag, are conservatively refused. The error lists the first
  eight unsupported style positions/reasons and counts the rest; nothing is
  stored. Use plain text there or move the CSS to an HTML `<style>` element.
- References with a scheme (`http:`, `https:`, `data:`, `file:`, `blob:`, …), a
  host (`//host/…`), only a fragment (`#id`) or no value are kept as written.
  Comments, strings and raw text such as `<script>`, `<textarea>` and
  `<noscript>` are not read.
- Each referenced file must be a `.png`, `.jpg`/`.jpeg`, `.gif` or `.webp` of up
  to 8 MiB whose content matches its extension, inside the workspace or the
  same `$TMPDIR`. If any reference is missing, outside, another format (for
  example a font) or too large, nothing is stored and the error lists the
  failing references with the reason (the first eight, then a count).
- The stored HTML, with its images inlined, may be up to 8 MiB.
- `srcset`, `<link>` stylesheets, `<script src>`, CSS `image-set()` and fonts are
  not inlined; put CSS and scripts in the file itself.
- The metadata lists each inlined file once (`inlined_assets`: source path,
  SHA-256 and size). HTML without such references and images are stored
  byte for byte as before.

## Presentation rules

- Every listed artifact must belong to the presenting conversation: it was
  captured in the same delegation tree, or by an earlier root of the same thread
  (for example before an escalation). If any id is invalid, nothing is shown.
- The tool result contains `[artifact <id>: <title>]` references, which remain in
  the model's history after compaction.

## Storage and display

`evorch-gui` stores captures in `artifacts/` next to its database:
`blobs/<sha256>.<ext>` holds content and `meta/<artifact_id>.json` holds the
owner, thread, source path and inlined images. There is no size quota or
cleanup yet.

### Legacy embedded GUI cards

In the legacy embedded GUI, the conversation card shows the title and caption
and a scaled preview for images.

- Images: clicking the preview opens an in-app viewer over the workbench. The
  wheel or a pinch zooms around the pointer, dragging pans, and double-click
  switches between fitting the window and actual size (one image pixel per
  screen pixel). The toolbar and the keys `+`, `-`, `0` (fit) and `1` (actual
  size) do the same, and Esc closes it. **Open in external app** in the
  preview's or the viewer's context menu passes the file to the desktop's
  default application through the XDG Desktop Portal (`OpenFile`).
- HTML mocks: an **Open** button opens them in an in-app CEF preview. If CEF
  cannot start, HTML goes to the Portal, so it opens in the browser rather than
  the in-app file viewer, and the card shows no preview. This section describes
  the legacy GUI only; the cards of the current GUI are described below.

A card whose stored file is missing shows "Artifact unavailable".

Presentations are `ToolEvent::ArtifactsPresented` events. Restored
conversations replay them and show the same cards; replay grants no tool
authority.

### Core-client conversation cards

The new `core_client` GUI shows each artifact presentation as a separate
transcript card, including presentations with no artifacts. The card contains
the presentation title (or "Artifacts" when absent), its caption, and a row
for each artifact with its title, media type and caption. An image's row has
**Open**, disabled until the conversation's project is known. An HTML artifact's
row has no Open; it gets a picture frame under its row, with a still picture of
the page or a short status such as "Preparing preview…" until it exists (see
"Pictures on cards" in [browser.md](browser.md#in-app-html-preview-cef));
other artifacts have no preview (an image's is described below). The frame is
as wide as the card. Its height is 16:9 of the width, at most 0.7 of the height of the conversation's scroll
area, and at least 120 points (where the two limits meet, 120 wins); it does
not depend on what the frame shows, so the rows below it do not move when a
picture arrives. Drawing the card does not read artifact contents.

Pressing the still picture (accessible name "Preview of {title}") runs that
card's page live, in place, in the Conversation tab:

- There is at most one live page in the window. Pressing another card's picture
  puts the earlier card back to the still picture it had before.
- The live page stops drawing while it is out of view, and it is closed when
  the conversation is switched. Opening a page in the Browser pane (Open preview
  in the Artifacts view) also closes it, and the card shows its
  still picture again.
- The page takes the keyboard when it is pressed. The wheel goes to the page
  only while it has the keyboard and the pointer is over it; otherwise it
  scrolls the conversation. The conversation does not follow its end while the
  page has the keyboard.
- **Stop live page** (the `STOP_CIRCLE` icon) sits in the header row of the
  live card, in the row of the artifact and outside the page's frame, and puts the card back
  to its still picture. A page that was lost offers **Open again** in the
  frame; if no renderer can run it, the frame offers **Open in default app**
  (see below).
- The live page is the same offline page as in the Browser pane, in the same
  helper, and takes one of the helper's four places (see
  [browser.md](browser.md#current-desktop-preview)).
- Only the Conversation tab has a live page. The Run tab, the Subagents panes
  and a card inherited by a branch keep the still picture (the last takes no
  press).
- Where no renderer can run the page, and in the wasm32 build (which has
  none), pressing the picture does nothing. Where the desktop has no renderer,
  the frame offers **Open in default app** from the start; the wasm32 build
  offers nothing.

#### Enlarging a card

A card of an HTML artifact in the Conversation tab can be shown enlarged in a
modal of the window: the **Expand** button (`CORNERS_OUT`) in the artifact's
row, or **Expand** in the row's right-click menu. It needs a renderer that can
run the page and a card of this conversation (not one a branch inherited).

- It is the same live page as in the card, so there is still at most one live
  page in the window. A card that was a still picture becomes the live page, and
  one that already ran is moved. Closing the modal leaves the page live in its
  card.
- Esc, the × button and a press on the backdrop close it. While the page has the
  keyboard, Esc goes to the page instead. The wheel goes to the page only while
  it has the keyboard and the pointer is over it.
- The header shows a **Live** pill while the page runs, and a page that was lost
  offers **Open again**.

#### Open in default app

The user can hand an HTML artifact to the desktop's default application for
`text/html` (ADR 0034). It is always an explicit action; nothing falls back to
it by itself, and there is no confirmation dialog. It is offered:

- in the right-click menu of the artifact's row, in the Conversation, Run and
  Subagents transcripts (**Open in default app**, `ARROW_SQUARE_OUT`);
- in the header of the enlarged modal;
- in the frame of a card where no renderer can run the page (desktop only), and
  where a live page became unavailable.

The Run and Subagents cards take no press; they offer it only in the menu. It
is not offered for a card a branch inherited, a card whose conversation's
project is not known, in the wasm32 build, or in the web shell.

What happens: the window reads the page from the core with the same verified
read as a pane Open, writes it to a new `evorch-*.html` file in the operating
system's temporary directory (created exclusively with mode 0600), opens that
file again read-only, checks that it is the file it wrote, and passes the file
descriptor to the XDG Desktop Portal (`OpenURI.OpenFile`). The system decides
which program opens it; evorch does not choose or ask. The request is done when
the portal accepts it, and is not followed after that. If the portal refuses, the
file cannot be handed over or the read fails, the status line says so once. A
request can be taken back (with a status line) only until the read ends, for
example by a disconnect; one request is in that stage at a time.

The temporary file is not deleted by evorch (the program that opened it may read
it later), so each open leaves one file until the system clears its temporary
directory.

The opened page runs outside evorch's offline isolation: its scripts can reach
the network. A program that cannot read the temporary directory, such as a
snap-packaged browser, may fail to open the file. These are not covered by the
Browser pane's guarantees ([browser.md](browser.md)).

An image card (`image/png`, `image/jpeg`, `image/gif`, `image/webp`) shows a
preview of the image under its row, and its **Open** is unchanged: it hands the
artifact to the Artifacts feature. Pressing the preview does the same.

Opening uses the artifact reference recorded on that card, scoped to its
conversation and project. The request is handled on the feature's next pass and
is dropped if its conversation is no longer selected or its scope was reset
(including on disconnect or a new snapshot). A missing artifact is reported by
the existing unavailable state. The Artifacts view's **Open preview** still
opens an HTML artifact in the Browser pane.

#### Image previews

- **When.** Only a card in view asks for its picture. Until the picture is
  there, a placeholder 96 points high says "Loading preview…". An image that
  cannot be read, is over the decoder limits (the same as the Artifacts view's:
  8 MiB of data, 8192 pixels per side, 3840×2160 pixels) or whose bytes do not match the
  reference's digest leaves the row as it was, with **Open** only; it is not
  asked for again until the connection's projection changes. A card of a
  conversation whose project is not known asks for nothing.
- **How.** The Artifacts feature reads the bytes through the existing
  `DataSource::Artifact` request and checks them against the card's reference
  exactly as the Artifacts view does, one picture at a time, whether or not the
  Artifacts panel is drawn. The slot is released as soon as the bytes are
  taken. Decoding runs on a thread of its own and reduces the picture to at most
  1280×960 (translucent pixels stay as they were); the reduced picture is kept on the same
  board as the page pictures (at most 16 pictures for the conversation, cleared with the
  projection). A picture is put there without pushing out the picture of a page or image
  card that is in view.
- **Size.** The preview keeps the image's proportions, is never enlarged, and
  is at most 640×480 points and as wide as the conversation.
- **Native only.** The browser build (Web) carries no binary data and cannot start the
  decoder thread, so there an image card keeps **Open** only: it asks for nothing and holds
  no place for a picture.

A successful `read` call that returned an image shows the file in its tool
card, under the output, when the card is open and has been in view. The card
uses the `path` and `media_type` lines of the call's details (as the history shows them) and the file viewer's
bounded local loader (32 MiB, 8192 pixels per side, 16 megapixels; decoded on a
thread of its own), and draws at most 640×480 points. Only an absolute `path`
is shown, because the client knows no working folder to resolve another one
against; a relative path, a file that cannot be loaded and every browser build
(which has no local files) leave the card with its text.

## Not yet supported

Multiple viewports, self-review of HTML when CEF cannot start, and attaching
artifacts to `ask_user` choices are later phases of ADR 0029. Cards already show
HTML pictures, run a pressed page live in place, enlarge it in a modal and hand
it to the desktop's default application ([browser.md](browser.md)).
