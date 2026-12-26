# Existing desktop workbench design

Tokens and their values, colour roles, type, spacing, radii, the run phase table
(label, colour, glyph, badge) and component dimensions are described in the
[UI design guidelines](../../docs/dev/ui-design-guidelines.md); this file keeps the
rules and behaviour that are not there.

## 1. Direction
Preserve the operational egui workbench; no redesign or new visual dependencies.

## 2. Color
Colour roles and tokens: [UI design guidelines](../../docs/dev/ui-design-guidelines.md)
§2 (values in §9.1); run phases and the state colours of other views: §7.
Status is expressed in text as well as color.
Run status text and color come only from `phase_label`/`agent_phase_label` and
`phase_color`/`agent_phase_color`.
A run that waits is told apart by the reason the core carries (`RunSummary::waiting_kind`),
never guessed from questions or history: a finished turn is Idle, a blocking question and a
pending approval are Needs you, and any other wait stays Waiting for input.
The shapes (`panes/phase_glyph.rs`) are drawn with the painter, so the states differ by
form as well as colour; the question bubble carries "?" and the Failed triangle "!", and
hover and accessible names tell a question from an approval.
The run tab badge fills for Needs you however much was read, as reading a tab answers
nothing, and an Agents card names its own open questions to the user ("· 2 questions").
Questions and approvals awaiting the user take their colour from `attention_color`.

## 3. Typography
Sizes, weights and fonts: [UI design guidelines](../../docs/dev/ui-design-guidelines.md) §4.
IDs use monospace.

## 4. Spacing
Spacing, radii and strokes: [UI design guidelines](../../docs/dev/ui-design-guidelines.md) §3.
Panels own their scrolling.

## 5. Primitives
Reuse egui TextEdit, ComboBox, Button, ScrollArea, Grid and collapsing headers.
Keep native keyboard focus and selected/hover/disabled states.
Routing uses named collapsing headers: registered routes start closed, new routes
start open, and expansion persists through saves within the modal session.
Usage labels remain visible when collapsed. Candidate models span declared profiles;
subscription profiles precede alphabetically ordered API profiles.
Thread archive uses a Painter-drawn box at Small text height, a 1.2pt stroke,
a wider lid with a centered handle slit, and native interaction text color.
Its native small Button reserves Small text height + SP_2 on each axis;
pinned threads use egui's disabled painting and cannot activate Archive;
while a family has a running or pending run, Archive is hidden and a running
row's spinner takes its slot, so Pin stays in place.
Thread titles open a right-click menu with Copy thread ID / Copy thread title. With `[pull_requests] enabled` it also offers
"Link PR…", a small dialog taking a URL or `owner/repo#N` that warns (never blocks) when the
pull request's repository is not the project's origin.
A thread linked to a pull request (ADR 0043) shows its pull requests in the progress band above
the composer, also in a subagent's transcript, and a badge on its row: `#12` and a glyph (check,
cross, filled circle for running) or the word `merged`; colour is never the only signal and
merged is `MERGED_FG`. Under the queue and goal rows the band's last row is the plan row; the
pull requests' chips sit at its right end, from the first link on, newest first, one per link:
`#12` and the CI glyph of every open pull request (a failing one is red, bold and says
`failing`, and shows a ring while it is the shown one), the word of a merged or closed one,
`auto` for a link the core made. A dotted line joins the plan to the chips (red while one
fails), and "+" (Link another PR) follows the chips; only the chips scroll sideways. A thread
with pull requests and no plan has a "Pull requests" row instead. Pressing the shown chip
opens or closes the drawer; pressing another shows that pull request and opens it. The drawer
sits above the plan row and has three tabs (the card of ADR 0043, shared with the Pull requests
tab): a handle on its top edge; the number, state, CI summary, statuses and title; the
repository, review and last fetch; the controls (Auto fix, Send to agent, Reset count, Refresh,
Unlink) with the tabs Overview (the default, the description as Markdown), Checks (failed checks
one by one, passes on one line) and Details (branches, head, local HEAD and fetch time); for a
failing pull request a red line naming the failed checks; the local-checkout mismatch; and the
description area, one height for every tab (120pt at first, at least 64, at most what leaves the
conversation log 96pt once the question dock's share is taken; the 96pt is kept out of the whole
band, with its goal, queue and /btw card, which scrolls inside when it does not fit) that
scrolls inside. The handle
sets that height by dragging (up grows), double click (back to 120) or the keyboard (arrows
16pt, with Shift 48pt, Home and End; a splitter named "Resize description" for assistive
technology); the height is one value for the window, held in memory only. Below 640pt the
summary line and the controls wrap, as in the Pull requests tab. The chosen
tab is the window's own (no command), kept per thread, and starts again on the Overview for
another link. The description is third-party text drawn passively: images and raw HTML are
never drawn or loaded, a link opens only on a click and only when it is an absolute http(s)
address. Unlink is the only way out and there is no
Link… on the drawer. A move into CI failure opens the drawer once, on the Checks tab; a drawer
the person closed stays closed. Success is never drawn
for no checks, a partial list, an unknown state or a failed fetch. No trust-boundary note is
shown; mismatch, fetch failure and not-signed-in are. A `gh pr create` output gets a chip
under its card (`owner/repo#N`, Link PR / Ignore) that becomes one linked line. CI failed and
Merged notifications use the existing rows and open the thread.
The thread list draws 1pt tree rails in TEXT_MUTED at 45% from each expanded
parent's caret down to its last child, with an elbow into every child row.
Child rows name why they are nested with a TEXT_MUTED marker: ARROW_FAT_LINE_UP
"Escalated thread" or GIT_FORK "Forked thread", resolved through rewinds from
the version group's original. A leaf child shows it in its empty caret slot;
a child with children shows it after the caret. A family with children gets
an extra SP_1 above and below; childless roots stay packed.
A collapsed row shows a TEXT_MUTED pill counting its hidden descendants between
its title and Pin ("3 hidden child threads"), and rolls up what they need:
question, approval and unread indicators, and the running spinner in the
Archive slot. The row's own indicators take precedence; rolled-up ones say
"in a collapsed child thread" in their tooltip and accessible label.
Pending tool approvals, including a subagent's, mark the owning thread with the
WARNING_FG shield and "Approval needed" text, and an unanswered question of the user's with
the WARNING_FG speech bubble, so both stay distinguishable when a row has both. A row whose
root run settled and has nothing else to show draws the glyph of how it ended or waits (moon,
checked circle, rounded square; the bubble for a root blocked on a question routed to a lead).
A failure or an unread report takes its place first, and a working subagent keeps the spinner.
Quota bars fill SUCCESS above 50% remaining, WARNING_FG from 20–50% and ERROR_FG
below 20%; the percentage stays in the summary, tooltip and accessible value.
Reset and expiry times read relative ("resets in 1d 5h 30m"), with the absolute
UTC time in the same detail line or tooltip; unknown stays "resets unknown".
Saved/refresh/candidate times read as "5m 12s ago" with absolute UTC on hover.
File previews have no reload button: a visible preview stats its file once per
second and, on an mtime/size change or (dis)appearance, loads the new version in
the background, swapping it in only when ready so content never flashes.
Workspace contention adds a Painter-drawn hourglass in WARNING_FG alongside the
thread's existing status and question indicators, including waits from subagents.
Its tooltip lists elapsed wait, waiting tool, authoritative current holder and
workspace; shell commands use bounded, redacted previews. Unknown holders remain
explicitly unknown. Only visible tooltips request elapsed-time repainting.
Sandbox settings reuse the settings modal and native labeled Checkbox with
unchecked/checked/focused states, Save/Cancel, inline errors and explicit scope text.
Conversation message/reasoning cards show a small TEXT_MUTED `[role]` label
above the body, resolved from the entry's run ID and current task rows.
Unknown runs and legacy entries omit the label; no role is inferred from focus.
Reasoning uses a lowercase `thinking` collapsing header in TEXT_MUTED, with a
wrapped, muted italic body. Live reasoning opens; the following answer or run
completion closes it once. History starts closed. Native keyboard and pointer
toggles remain available, and manual expansion persists across subsequent frames.
Expanded tool-call titles stay at the transcript viewport's top while their card
is being read, then leave with the card's bottom edge. The original title button
and shell-log action retain their identities; collapsed/running calls do not
stick. Collapsing a pinned call reveals its normal title position without an
animation. Output continues to use the transcript's single vertical scroll area.
Agent rows read `model · provider profile` (provider kind as fallback, kind on
hover); tokens use `format::compact_count`, TTFT `format::latency`, Δ
`format::elapsed`; exact counts stay in the tooltip.
One tool call is one card: approval states update the original card, and sandbox
escape and network access reviews show as a small line under its title, visible
while collapsed; denied or declined reviews use WARNING_FG and a shield-warning icon.
Reviews without a card (legacy history) render standalone. Coordination tools name
their agents (`Delegate worker-w1 (worker)`, `Message → reviewer-r1 · preview`).
Agent messages read `→ name (role): text`; unknown runs show a shortened ID.
Compaction is one tool-style card per operation, keyed by run and operation, and only
for work that actually began. While it works the card shows `Compacting context…` with
a spinner and the time counted from the first word this window had of it (no
progress figure); a model-written summary reads `Summarizing context…` and shows the
text written so far. When it succeeds the committed row takes over as `Context
compacted` with the reason and token sizes; a `Details` section, closed until
pressed, holds range, threshold, window, checkpoint and the summary (plain text).
A failed or cut-short operation shows `Context compaction did not complete` after
the committed rows and nowhere else; it is not history, and the run's next reply or
next compaction removes it.
The composer panel is sized from measured parts every frame. The input grows
with wrapped rows up to COMPOSER_MAX_HEIGHT before expanded goal/procedure
details, which shrink to a scroll viewport of at least ROW_DENSE; one
transcript row stays visible. Only in-progress procedures use TEXT and a
half-filled circle; pending (circle) and completed (check) use TEXT_MUTED.
The composer's selector row holds, in order, the escalation shield, the role and model
buttons and a Reminders bell icon (accessible name and tooltip "Reminders"; drawn only when
the thread's reminders are readable), wrapping in the same order when narrow. The shield
shows only the running global escalation mode ("Auto", "Ask me", "Deny", "Yolo") beside the
glyph; its accessible name stays "Escalation: <mode>". Its popover offers
Auto (review purpose and safety), Ask me, Deny, and a warning-marked Yolo (no
review or confirmation; while it is selected a warning says shell runs without the
sandbox and web_fetch and web_search without NetworkGuard's HTTPS and address
checks), plus an Auto-only "Ask me when automatic review denies
a call" toggle. Changes are saved globally before taking effect in all projects
and threads. Stop halts the current run; a stopped run with
live subagents shows Stop subagents for the subtree. Both tooltips name the scope.
Stopped runs stay resumable; there is no separate discard control.
Follow-ups sent while a run is busy wait in the band above goal and procedures,
oldest first and in TEXT, later ones in TEXT_MUTED. Only the next one carries a
return-key button (tooltip "Send sooner"), replaced by an hourglass once
requested. They join the transcript when the runtime consumes them; ones a
finished run dropped show a warning icon with edit and dismiss buttons.
Self-improvement settings sit in the ⚙ menu, not the composer.
The thread header shows `Total cost` (the thread, its subagents and the lanes it opened;
the hover splits the thread from its subagents, and adds a lanes line when it opened any); the status strip cost
covers the main agent only and says so on hover. Wall time uses format::duration.
Memory uses labeled search and status controls, result count, expandable evidence,
explicit empty/error states and refresh. The status filter opens on promoted
lessons, the ones task prompts receive. Reject asks for an inline confirmation,
because a rejected lesson cannot return.
Browser reuses pane_root, labeled inputs, wrapping toolbars and aspect-preserving
textures. States are stopped, starting, streaming and error. Stop remains available.

## 6. Layout
Dock panels remain movable. Wrap long lesson text and scroll wide task grids.
Memory and task dependencies are supplementary panels, not modal workflows.
Browser is an opt-in egui window. Start is explicit; headful selection applies to
the next session and creates a minimized background window. Closing stops it.
Never request external focus or activate a browser target from the UI.

## 7. Accessibility
Label every input, retain keyboard focus, and never use color as the only status.
No motion is introduced. Long IDs must remain inspectable without clipping.
Runs read by agent name (else thread title), never by run ID; the ID sits behind
`copy_id_button` (named `Copy run ID`, full value on hover). Notification
summaries name runs the same way. Clicking an agent name drills into its run.
Transcript prose avoids inline run, call and question IDs; `copy_id_button` keeps
them available, with the full ID on hover.
Agent headers title `name / role`; the run ID sits behind a Copy run ID button
that shows the full ID on hover.
The ownership header abbreviates owner IDs to five characters plus `…`, with the
full ID, generation and state on hover. Access retains the last confirmed state
(or `checking ownership` initially) while probes retry. SQLite contention gets a
one-second grace before an access-label `⚠` in WARNING_FG; other failures warn
immediately. Retry details stay in the tooltip, never a raw header error or an
agent-stopped status. Action errors stay beside ownership buttons or in the close
dialog. Cached display state never authorizes writes; live ownership checks do.

## 8. Verification and debt
Use egui headless interaction tests for controls and native screenshot evidence
where a graphics backend is available. Browser Lighthouse does not apply.
Browser frame/texture tests use an injected FrameSource; CDP tests use local HTTP.
The screencast is a raster inspection view, not an accessibility tree. Native
compositor focus behavior requires platform QA.
