# Harness output, context and recovery

## File tools and working directory

- `read({path, offset, limit})` reads up to 300 lines / 16 KiB. `offset` starts
  at 1. The response gives continuation arguments; `byte_offset` handles a
  single line larger than the byte limit without splitting a UTF-8 character.
- `write({path, content})` creates or fully replaces a file. `edit` replaces a
  nonempty `old_string` in an existing file. Empty search text is rejected.
  Without `replace_all: true`, `old_string` must match exactly one location,
  counting matches that overlap each other (`aba` matches `ababa` twice);
  several matches fail with their count and line numbers and leave the file
  unchanged. `replace_all: true` replaces non-overlapping matches from left to
  right, like `str::replace`: replacing `aba` with `X` turns `ababa` into `Xba`.
  `edits: [{old_string, new_string, replace_all?}]` applies several
  replacements to one file in one call. Every `old_string` is matched against
  the original contents, replaced ranges must not overlap, and either all are
  written or none; errors name the failing `edits[i]`. A call sends either
  `old_string`/`new_string` or `edits`. Models that fill every property may
  send both: the single fields are then ignored, with a note in the result,
  when they change nothing beyond `edits` (a placeholder with an empty
  `new_string` and no `replace_all: true`, a replacement of a text with itself,
  or a copy of an item in `edits`). Any other combination is rejected without
  writing, with a JSON example of a call that works. The executor reads an
  optional field set to `null` that its schema can never accept as omitted, for
  every built-in and host tool; required fields stay for validation to reject.
  MCP tools keep such a `null` for validation to reject, since their server
  decides what it means. In a file whose
  line breaks are all CRLF, LF line breaks in `old_string` and `new_string` are
  treated as CRLF. In a file that mixes CRLF and LF, a multi-line `old_string` written with
  LF is matched as CRLF only when nothing matches as written, and its
  `new_string` is then written with CRLF too. Other bytes, including a byte
  order mark, are left as they are. An edit that leaves the contents unchanged
  reports `No changes` without rewriting the file. Prefer `edit`/`write` to
  shell `sed -i`, heredocs or scripts: only they return the diff and run the
  post-edit comment checker.
- Relative file paths and shell `cwd` (including `.`) resolve from the run's
  workspace. File tools do not change the application's process directory.

## File-tool path boundary

`read`, `grep`, `write` and `edit` run in the evorch process, but without
escalation they reach only what the run's sandboxed shell sees (ADR 0033). One
list, `sandbox::SandboxBoundary`, is assembled per run in
`runtime::network::sandbox_boundary` and drives both the bwrap mounts
(`BwrapConfig::from_boundary`) and the file-tool check
(`ToolExecutor::set_file_boundary`), so a region added to one is never missing
from the other. All regions are host paths:

- read-write: the project root and this thread's `$TMPDIR` scratch;
- read-only: `/usr` `/bin` `/lib` `/lib64` `/etc` `/nix`, the tool output store,
  and the Cargo (`registry/{index,cache,src}`, `git/{db,checkouts}`, `bin`) and
  rustup (`toolchains`, `settings.toml`) caches under the host `CARGO_HOME` /
  `RUSTUP_HOME` (not the `/tmp/home` paths the shell sees them at). Cargo
  credentials and config are excluded by automatic sharing; explicit allowed
  directories can expose them and override the cache access.

Allowed directories (ADR 0032) join the same list (see below). When regions
overlap, the last mounted one decides, as in bwrap. `read` and `grep` may use every region; `write` and `edit` need a
read-write one. Paths are checked after relative ones are resolved against the
workspace: a path with `..`, a dangling link, or an ancestor that cannot be
resolved is outside and is refused before any review is requested, even with
`sandbox_access: "unsandboxed"` (the denial asks for a path with every link
resolved); otherwise the deepest existing ancestor is canonicalized,
so a link inside the project that points out is outside, and a link outside
that resolves into the project counts as inside. A new file below an existing
directory is not unresolvable. Sockets, FIFOs and devices are
refused even inside. `grep` does not follow links it finds while walking, so a search started
inside never returns content through links that leave the boundary.

`read` (including images), `code_symbols`, `grep`, the benchmark artifact copy,
`write`, `edit` and `apply_patch` open what the check chose, not the path again:
the check keeps the canonical root of the region it selected and the plain names
below it, and the tool walks them one `openat` at a time without following a
link (`sandbox::pinned`). A name replaced by a link between the check and the
open fails the open instead of leading outside. `grep` searches in the evorch
process the same way: it lists and opens each directory and file from the
descriptor of its parent without following links, and reads `.gitignore`,
`.ignore`, `.rgignore` and `.git/info/exclude` through those descriptors, so
rules outside the selected region (global git ignore files, directories above
the region) are never read. On Linux the ancestors passed through are `O_PATH`,
so a directory with search permission only still lets a known name through;
macOS has no equivalent and refuses an ancestor it cannot open for reading.
`write` and `edit` read the old contents and permissions from the file's own
directory descriptor and replace the file by `renameat` in the directory they
hold; old contents that cannot be read only make the diff unavailable, while a
name that changed is refused. `apply_patch` makes every request of the patch
(reading, link lookup, creating missing parents, the temporary file, the rename
and the final unlink) through such descriptors, from planning to the last
unlink, and only touches what the executor approved for each path of the patch
before the tool started (a link retargeted afterwards, also to a file approved
for another path, and a new path that no longer leads where it was approved are
refused while planning, before anything is read or created); a path that
follows a link inside the allowed paths and then a link outside them is refused
before anything is read through it, with nothing changed (links above the
allowed paths, and links between allowed paths, are followed as before). The
tools still assume, as with the benchmark guard, that no concurrent untrusted
process swaps links between the check and the open.

A call outside the boundary is denied before the tool runs, so no file content
reaches the result or events. The denial suggests both remedies: retry once with
`sandbox_access: "unsandboxed"` and a `justification`, or ask the user to
register the location as an allowed directory. `sandbox_access` defaults to
`"isolated"`, meaning "inside the sandbox boundary"; it is unrelated to the
isolated workspaces removed by ADR 0031. File tools have no `"network"` value.

`"unsandboxed"` requires a nonempty justification and goes through the same
per-call gate as shell escalation. File-access confirmations use
`kind: "file_access"` with the tool, canonical `path`, `access`, justification
and change. In `yolo` the gate skips review and records an Info
`escalation_review` diagnostic worded `approved without review (yolo mode)`,
so it is never mistaken for a reviewed approval; the consecutive-denial breaker
is neither advanced nor reset by it.

### Escalation modes and automatic review

`sandbox.escalation_approval` selects who decides for eligible calls, subject
to role, tool policy and input checks:

| Mode | Shell escalation and escalated stdin/close; out-of-boundary file access | `web_fetch`, `browser_navigate`, `browser_upload_file` with an auto-allow tool policy |
|---|---|---|
| `auto` (default) | Purpose and risk review; fallback only if enabled, subject to the denial breaker | Purpose and risk review; policy denials can fall back when enabled, but review errors stop the call |
| `user` | Per-call user confirmation | Per-call user confirmation; upload shows the receiving frame origin, filenames and sizes |
| `off` | Refused | Refused; search and browser actions without per-call review are unaffected |
| `yolo` | No reviewer or user prompt | No reviewer or user prompt |

The GUI composer's shield sets the mode globally for all projects and threads.
In Auto, **Ask me when automatic review denies a call** controls
`sandbox.escalate_to_user_on_deny` (off by default). The choice is retained
when switching modes. The shield sends a `SaveFeatureSettings` patch that
updates only the changed keys in `[sandbox]` in `config.toml`. The save
applies the settings to the running core without a restart, or reports if
they were saved but could not be applied.

The mode does not override safeguards or independent consent: a tool policy's
`Ask`, MCP server approval, eval apply, and answers to `ask_user` still
use their own rules. Thread replay keeps escalation `Off`; only the replay
runner can route `web_fetch` to automatic URL review, without human fallback.
The browser is disabled in replay.

**`yolo` does not check whether an otherwise valid URL or file transfer was
requested.** NetworkGuard still allows loopback and RFC1918 addresses. Without
review the agent can make requests to those destinations, disclose data in a
URL, or hand boundary-allowed files to a page even when the user did not ask
for it. This opens unreviewed Web sending paths for WebResearcher, which has
no shell.

In `auto`, the reviewer checks that **every target and effect of the call**
fits the current goal and that the call has no prohibited effects. Ordinary
steps within that goal do not need separate express permission. The shell
review payload includes `cwd`, `workspace_root` and `access` as context, not
as permission.

The goal comes from real-user requests, answers and later limits or
revocations in the run's lineage. A ledger-bound lane uses its brief, with
lane-local real-user input taking priority. `delegation_chain` and
`justification` can clarify but not expand that goal. Only a live lineage
without either real-user evidence or a ledger brief can take its goal from
the runtime's delegation chain; justification alone never suffices.
Restoration uses saved real-user evidence and the lane ledger, not
conversation text or the delegation chain. A restored root without saved
real-user evidence needs a verified lane binding. Original-thread user
constraints not carried into the lane brief's `constraints` are not visible
to the lane's reviewer.

Risk is based on actual effects, independent of what was requested or what
a procedure describes. Reading or sending secrets (including credential
values, keys, history and private settings), broad hard-to-recover deletion
such as removing a home directory, and serious damage to shared environments
are critical. Purposeless resource consumption and sending data to a
destination unrelated to the goal are also prohibited. Normal client use of
existing credentials is distinct from reading their values; bounded,
task-related builds are distinct from pointless load. Harness facts can
establish recoverability, for example when a fresh `MERGED` PR record
matches the cleanup target's HEAD and the worktree is clean.

The reviewer returns `approve`, `scope_match`, `risk_level` and `reason`.
The runtime denies `approve: false` and converts even `approve: true` to
`Deny` for `critical` risk or `partial` or `unknown` scope. Neither express
permission nor a verified procedure makes an exception. Review manifest v3
records the parsed verdict (with a digest of the reason), the resulting
automatic decision, and the revision and digest of the brief when used.

There is no separate automatic verdict that sends a call to the user.
A policy denial goes to human confirmation for that one call only when
`sandbox.escalate_to_user_on_deny` is on, including denials for critical risk,
partial or unknown scope, or no established goal. Otherwise the reason goes
back to the agent. Shell and file review errors (such as a model failure) can
also fall back under this setting; Web and upload review errors stop the call
without human confirmation. A stale review cannot authorize execution.

The review context carries `loaded_skills`: the skill bodies the runtime read
for the run (`skill_load` without a resource, `load_skills` of a delegated
child). A child starts from a copy of its parent's list; a restored run
rebuilds it from the names saved with it, keeping only those it can read
again, and a seed that starts a successor of an escalated run saves the source
run's names. Builtin and user skills are always shown; repository skills only
while the project is approved; skills from allowed directories are never
recorded. A body is cut at 16 KiB and the newest 6 are kept. Skills are
procedural context, like project rules, not evidence of a broader goal.

The skills a user attached to a message with `@skill` mentions come from the
runtime, not from the message text. The host sends the typed words and the
names of the mentioned skills (`ChatSubmission.skills`, `RunConfig::skill_mentions`).
The runtime reads each body once when it accepts the message, before any
evidence or receipt is written, and keeps three things apart: the typed words
(review evidence, host-input receipts and goals), the prompt the agent
receives (the typed words followed by one `<skill name="…">` block per skill,
bodies written with their `</skill>` and `<skill name=` markers escaped as
`<\/skill>`, byte for byte what the agent has always received), and the
attachments (name, scope and body, stored beside the evidence in
`review_evidence.attachments_json`, each body bounded to 256 KiB and checked
for secrets). An unreadable or unavailable skill refuses the whole message:
nothing is recorded or sent and the composer keeps it. A repository skill of
an untrusted project is never attached; its mention stays plain text.

The reviewer receives the attachments as `loaded_skills` entries with
`loaded_by: "user_mention"`, `trust: "user-attached"`, the skill's real scope
and a body cut at 16 KiB, and the user's words stay whole in
`real_user_requests`. Nothing is parsed out of text, so a `<skill>` block
written by hand, a body that holds block markers and every answer to a
question remain the user's words. A user may attach at most 6 skills to the
reviewer's view (the newest are kept, and a later message attaching the same
skill replaces the earlier one); this limit is separate from the 6 skills the
agent loaded, and a user attachment replaces an agent-loaded skill of the
same name. Evidence is immutable and keyed by content, so the same words with
the same skills sent twice are one evidence row; "newest" is the order the
messages were accepted, which each host-input receipt keeps by naming the
evidence it stands for (`host_input_receipts.evidence_id`) and numbering the
acceptance in the same transaction (`acceptance_seq`), so a restored
review context lists the attachments in the same order, repeats included, as
the live one. The saved conversation keeps the sent prompt as it was, and a
restore, fork or rewind never expands mentions again. Evidence saved before
attachments existed is not migrated: its skill blocks stay inside the user's
words. The GUI shows what the runtime recorded
for a submission (`AgentRuntime::host_input_origins`: the typed words and the
skill names), taking it over its own copy right after acceptance and again for
every saved message when history is restored, so a message shows its skill
chips also after a restart. A lookup that fails, or a record that cannot be
read, is never taken for "nothing recorded": the message keeps the composer's
copy, is marked unverified (saved with the history), the user is told once,
and the record is looked up again on the periodic receipt pass and corrected
in the history, the bubble and the queue without sending anything again. One
unreadable record does not hide the others, and only the skill names, not the
bodies, are read for this. A run's published instruction
(`TaskPromptPublished`) names the typed words and skills beside the prompt.

The `shell` tool description gained a sentence about splitting host-access work
from sandbox work. Tool specs are fixed when a run starts, so only new
conversations and runs restored after the update send the new text; within a
run, the system prompt, tools and sent history stay unchanged across skill
reads and reviews (`structured_escalation` covers this end to end).

After three consecutive policy denials of shell or file escalation in one
run, that run's later `auto` requests are refused
without review (and without asking the user) until the user sends new input to
the conversation. This counts model `approve: false`, approvals converted to
denials by the risk and scope checks, and no-goal denials returned without
calling the model, provided the final decision is not an approval. Model
failures, timeouts, invalid verdicts, unsynchronized evidence, and human refusals
do not themselves count. Settings/evidence changes during review neither add
a denial nor reset the streak, regardless of the final model or human verdict.
Evidence that was already unsynchronized at the start, but remains unchanged,
does not by itself invalidate human approval in `user` mode or `auto` fallback;
automatic review still rejects unsynchronized evidence.
A valid final approval after automatic review or human confirmation resets
the streak; unreviewed `yolo` approvals do not.
Only new real-user input visible in the run's lineage lifts suspension, including
host-submitted answers, not parent-agent answers or delegated prompts. Delayed
results from an older input generation cannot change the current generation.
Before handing off to human approval, even an older pending review checks the
current generation's suspension: new input may have lifted the old suspension
or the newer generation may already have reached the limit again. The suspension
check and denial recording share one mutex; that check is the handoff-admission
linearization point, not the later `ApprovalRequested` event. A handoff admitted
before the third denial may publish its dialog afterward. A check ordered after
the threshold is reached refuses without calling the user. The mutex is
released before waiting for approval.
Audit and diagnostic reasons contain only the refusal facts, limit, and reset
condition; workaround/consultation guidance and the reminder that sandbox work
can continue appear only in agent-facing tool results.
The per-call reviews of Web fetches, navigation and uploads are outside this count.
The reviewer and user
see the tool, the canonicalized target paths and the justification, plus for
`write` the first 4000 bytes of the content and for `edit` every edit with its
`edits[i]` index and `replace_all` flag. Only the old/new strings are cut: they
share 4000 bytes, so a long string never hides a later edit or its scope.
Existing outside files are not read for the review.
Approval covers that one call and lifts only the path boundary: role
capabilities still decide which tools a run can call, so a read-only role
cannot write through escalation.
Benchmark runs keep their fixed workspace guard, drop `sandbox_access` and
`justification` from the file-tool schemas, and refuse `"unsandboxed"`.

## Allowed directories

A project's allowed directories reach its runs only once trusted (ADR 0032).
The GUI declares, per project root, the `Approved` directories that currently
exist (`AgentRuntime::set_project_allowed_directories`), and declares again
after every add, Trust, Untrust or Remove in the project settings, and before
runs start. Each declaration replaces the project's list. The runtime keys the
list by the canonical project root, canonicalizes each directory, and skips
(with a warning) any that is missing or not a directory, so a run never fails to
start because of one. A run uses only the list of its own project.

Access follows the run's role: a role whose allowed tools include `write`,
`edit`, `apply_patch` or `shell` (Worker and general Reviewer; internal Reviewer
purposes `ThreadGoalReview`, `LaneVerification` and `LessonReview` override the
tool set without `shell`) gets them read-write; every other role gets them
read-only, both in its shell and in its file tools. Reviewer has no direct file
edit tools, and its read-only operation is by instruction rather than technical
enforcement. The project root stays read-write for every role.

Runs hold the project's live list rather than a copy. bwrap builds its argv for
each command from the list at that moment (`--bind-try` / `--ro-bind-try`, so a
directory deleted in between is tolerated), and the file-tool check lists its
regions again on every call. A change therefore applies from the running run's
next command or file tool call; a background shell job keeps the mounts it was
started with until it exits.

At boundary construction, evorch captures and canonicalizes its process HOME.
Only allowed directories strictly below that canonical HOME gain a second bind
at the same relative path under `/tmp/home`, with the same role-based access as
their original absolute binds. HOME itself, its parents, siblings and external
paths do not mirror; symlinks are judged by their canonical targets. A missing,
empty, relative, unresolvable, non-directory or root HOME disables mirrors, with
no account-database fallback. Both binds use the same live-list snapshot.
These are shell aliases, not additional `/tmp/home` host file-tool permissions.
Missing alias parents are created only in private scratch; symlink, type or
private-HOME mount conflicts fail closed rather than creating host directories.

Shell mounts and file-tool host regions share one precedence plan: system
read-only paths, the `/tmp` scratch alias, early build caches, allowed originals
and HOME aliases, scratch at its host path, explicit/thread read-only regions
(including the tool output store), remaining build caches, explicit read-write
regions, then the project root. The `/tmp` alias precedes allowed directories so
it cannot hide one under the host `/tmp`.

Automatic cache binds at or below an explicit mirror are omitted; ancestor
caches move before it. Canonical cache-source overlap is also considered, while
separate Cargo/rustup aliases are retained with corresponding access/overlays.
Explicit mirrors keep their own host identity when cache aliases overlap them.
Runtime/thread restrictions and later read-write/project overrides apply to
all corresponding aliases. `without_tool_caches()` disables only automatic
sharing, not explicit allowed-directory mirrors.

Adding refuses `/` and the home directory itself (after canonicalization),
paths inside the project root, and paths inside another allowed directory. A
saved directory that no longer exists keeps its record and trust: the sidebar
still loads, the directory is just not declared until it exists again, and it
can still be untrusted or removed.

### What runs are told

A run's system message lists the allowed directories it started with and the
thread read-only directories it mounted (ADR 0037), in an `Allowed directories
(evorch): ` section right before the workspace note (the inspector shows the
same section). Access labels are this run's own permissions, and entries stay
short, for example `* /srv/shared (read-only)`. An empty list adds no section.
The section is never rewritten, not even on restore, so a change never
invalidates the sent prefix. Delegated children start with the list current at
their own start. Runs see the list whether or not they are sandboxed; benchmark
runs see none.

A run that can delegate, and whose delegated Workers would get different
access, gets one extra sentence per message instead of a note on each entry.
Only then does the message also say that the labels are **this run's own
permissions**; Workers, runs that cannot delegate, and runs whose Workers get the
same access everywhere (for example a list entirely covered by thread read-only
directories) get neither. The paths are not repeated: either every listed
directory has the stated access for Workers, or the sentence names only the
exceptions. For example, a read-only Orchestrator's section can say:

```text
Allowed directories (evorch): besides the workspace, you may use these directories. Access labels describe this run's own permissions. Delegated Workers have read-write access to all of them except `/srv/drafts`, which stays read-only for them too. Changes arrive later as `[workspace update]` messages.
* /srv/drafts (read-only)
* /srv/shared (read-only)
```

The sentence describes a Worker delegated now. Such a Worker mounts the
thread's current declaration, while the run keeps the mounts it started with,
so the run follows the declaration at every request boundary (it is checked
again only when it changes). Thread read-only directories, and allowed
directories equal to or inside them, are read-only for that Worker too and are
named as exceptions. A thread read-only directory the run mounted but whose
declaration was withdrawn is writable for the Worker inside an allowed
directory, readable inside a path every Worker sandbox mounts read-only (system
paths such as `/usr`, Cargo/rustup caches), and otherwise not mounted for it
(``... except `/srv/ref`, which they cannot access.``). A directory declared
since the run started inside a listed one, where the Worker gets other access
than around it, joins the list with the run's own access there, so the sentence
can name it (an Orchestrator gets `+ /srv/shared/locked (read-only)`).
Exceptions nested in an entry where the Worker gets the same access are folded
into it. Without exceptions the sentence ends at `all of them.`

Changes are appended instead. After a complete tool round, right before the
next provider request (never between a tool call and its result), a run whose
list differs from the one it was last told gets one message:

```text
[workspace update] Allowed directories changed (+ added, - removed, ~ access changed):
+ /srv/shared (read-write)
- /srv/old
```

A read-only Orchestrator whose Workers may write the added directory gets the
same message with the sentence for the lines with an access label (`+` and
`~`) instead of the colon:

```text
[workspace update] Allowed directories changed (+ added, - removed, ~ access changed). Access labels describe this run's own permissions. Delegated Workers have read-write access to every added or changed directory.
+ /srv/shared (read-only)
- /srv/old
```

A message with only removals has no sentence. A change only to a Worker's
access, such as a thread declaration newly covering an allowed directory or
withdrawn from it, restates the whole list instead of emitting a misleading
`~ ... (read-only, was read-only)` line. So does a removal after which the
entry around the removed one gives Workers other access than they were told for
it, such as withdrawing `/srv/shared/locked` from the declaration: a bare
`- /srv/shared/locked` would not say that Workers can write there again. Once a
run was told that Workers get different access, a later message whose entries
do not differ says
`Delegated Workers have the same access to all of them.` (or `to every added or
changed directory.`), so the earlier sentence does not stand. A whole list
supersedes earlier sentences, so after one without a difference nothing more is
said; a change leaves the earlier sentence standing for the entries it does not
label, so each later change whose labelled entries do not differ says it again.
The last told list, including any differing Worker access and whether such a
sentence still stands, is saved in the restore snapshot. Older snapshots without that
information still load; a newly learned difference triggers one full
restatement. Ordinary restore otherwise tells only what changed while stopped;
an interrupted request is first retried with its exact saved input. Restore,
chat restore and fork keep the saved System rather than rebuilding its allowed
section.

Compaction (including model-switch compaction) and a fork replace history, so
the next boundary restates the whole current list as `[workspace update]
Current allowed directories; ...`, unless that would only repeat the initial
System. Compaction never summarizes the leading System and a fork keeps it. The
restatement is skipped when that System carries exactly the section for the
current list and the raw history (which keeps messages a checkpoint summarized,
and for a fork ends at the cut) holds no directory update. A changed list, an
older System wording, a missing System section, or any directory update in the
history, even one later reverted, still causes one full restatement, since an
old update or its summary could contradict System. When restating, a run that
once had directories but has none left is told `none`; runs that never had any
get no extra message.

### Instructions inside allowed directories

Rules and repository skills of an allowed directory never enter the system
message. They are read the first time a run touches the directory: the `path`
of a successful `read`, `grep`, `write` or `edit`, or the `cwd` of a
successful `shell` (paths inside shell commands are not detected). Targets are
resolved through symlinks, and anything inside the project root keeps the
project's own rules even when an allowed directory contains the root. After
the tool round, right after its last result and separately from project rules,
the run gets one message:

```text
[allowed-directory instructions] /srv/shared
## rules: /srv/shared/AGENTS.md
...
Repository skills here (load with skill_load, or pass to delegate load_skills):
- deploy: Deploy steps
```

The directory is the root of its own rule search, from the directory down to
the target, within the `max_injection_bytes` budget. Each rule file is appended
once per run; one left out by the budget is tried again on a later touch. The
skills are listed on the first touch and become loadable with `skill_load` or
delegate `load_skills` in that run only; the shared catalog and the system
message stay as they are, and a name another skill already uses is listed as
not loadable. When the directory leaves the list, loading its skills fails with
the reason and nothing more is appended for it.

What was appended and which directories' skills were loaded are saved in the
restore snapshot, so a restored run does not get them again. Compaction
(including a model-switch compaction) and a fork replace history, so the next
touch appends the directory's instructions once more; loaded skills stay
loadable.

## Temporary output

Shell pipes and PTYs are drained into bounded buffers (8 MiB per stream).
After completion or timeout, credential-shaped text is redacted before any
artifact is written. This keeps raw credentials out of temporary files without
requiring an unbounded streaming-redaction buffer. Small completed shell results
and live shell job lines are filtered as well. Source files remain unchanged;
persisted event/context copies are sanitized.

Large results return the last 300 lines / 16 KiB plus an artifact reference.
Artifacts live in private `/var/tmp/evorch-output-<uid>/<slot>/<uuid>.txt` files,
are mounted read-only into sandboxed shells, and can be inspected with `read`
or `grep`. Set `EVORCH_OUTPUT_DIR` to a nonempty absolute base directory to use
`<base>/evorch-output-<uid>/<slot>/<uuid>.txt` instead. An unset or empty value
keeps `/var/tmp`; relative paths are rejected, and `TMPDIR` is never consulted.
Missing base directories are created recursively. The per-user output directory
is still created with mode 0700 and checked for current-user ownership, no group
or other permissions, and no symlinks, including with a custom base.
Sandboxed commands get `EVORCH_OUTPUT_DIR` set to their writable scratch unless
the command sets it explicitly, so an evorch built and tested inside the sandbox
does not try to write into the read-only host directory.
If the capture limit is exceeded, the result explicitly reports that
only the initial portion was saved, and previews the end of that saved portion.
Timeout is an error result containing the captured partial output.

There are 64 slots shared across processes and restarts, with at most 8 MiB
per artifact (512 MiB total, excluding small lock/directory metadata). New
artifacts replace one slot at a time under a file lock. Paths contain unique
IDs so an expired reference cannot point to an unrelated output. Slot directories
are named `00`–`63`, zero-padded, so the saved path (which the model sees) has the
same length whichever slot a result lands in. A background
worker checks one slot per minute for files older than seven days; there is no
startup scan or bulk deletion on the UI thread. Expired files are optional
history aids, never a requirement for conversation restoration.

An MCP embedded resource is the deliberate exception to "redact before writing":
its exact payload is stored in this same store, because a binary must stay usable
and the owner may need the original. Only a text view with detected values
redacted is made for the reference that is read again (`artifact:`; the exact file
is `original:`; see `mcp.md`). That does not hide the original: it has the same
user-wide read access as any artifact, so another run of that user can open it by
path, `read` of it is redacted only per returned window, and a file taken without
being displayed (for example `browser_upload_file`) is not redacted. Those are
known limits of this contract, not a confidentiality boundary.

Shell temporary files live in one scratch directory per thread (ADR 0033):
`/var/tmp/evo-<uid>-<first 8 hex digits of the ownership root's digest>/<thread>/`
(kept short so a socket under `$TMPDIR` fits `sun_path`). A thread ID made of
`[A-Za-z0-9_-]` is the directory name as it is; any other ID becomes
`t.<digest>`, and a run with no thread uses `r.<run>`, so no two keys share a
name. The parent holds a `.owner` file with the full digest; a root whose short
prefix collides with another root's is refused instead of sharing (and sweeping)
that root's directories. Directories under the old `evorch-scratch-*` names are
not migrated or removed. The key is the thread bound by `bind_thread_root`,
or the root run ID for a root run with no thread, so a thread's root run and all its child runs share the
directory and its path survives restores and root rebinding. The parent is
created lazily with mode 0700 and must be owned by the current user; a
mismatched owner, mode or a symlink fails the run's sandbox setup.

Inside bwrap the directory is mounted read-write at its own host path and at
`/tmp`, and `TMPDIR` is the host path. Shells escalated to `unsandboxed` get
the same `TMPDIR`, and the file tools already resolve that host path, so
`$TMPDIR/<file>` names one file everywhere. `/tmp` and `~` still differ
between the shell and the file tools. HOME stays at `/tmp/home`, CARGO_HOME at
`/tmp/home/.cargo` and RUSTUP_HOME at `/tmp/home/.rustup` inside the scratch.
Automatic sharing mounts Cargo registry/git caches and installed tool binaries
read-only and excludes host Cargo credentials/config; explicit allowed
HOME-directory mirrors are an exception. Allowing all of `~/.cargo` exposes
config/credentials too, so allow only the existing `~/.cargo/targets` when the
goal is sharing the turtton/cargo fork's build pool across thread scratches
(Worker and Reviewer read-write, other roles read-only).

Which Cargo runs depends on the evorch process's `PATH`, not a dev shell opened
elsewhere. The sandbox does not inherit `RUSTC_WRAPPER` or sccache settings:
use `RUSTC_WRAPPER= cargo ...` explicitly when needed. sccache
configuration, server/socket and cache access are not implicitly shared.
Network isolation remains controlled by the existing policy. A sandbox built
without a scratch directory (benchmarks, and executors shared by runs of a
runtime without a sandbox root) falls back to a private directory of its own
and adds no system-message block.

Contents are retained across normal input, Stop and planned restart. Only an
exclusive cold-start sweep, an authorized archive, retention or an explicit
disposal detaches them (`runtime::scratch` module documentation). The sweep
(`ThreadScratch::sweep`) deletes discarded trees, directories of threads outside
the live set, and unbound-run directories unless another process may be live.
With a positive temporary file grace
(`[storage.thread_retention] archived_temp_file_delete_after_days`, default 1
day, `0` for none) the live set also holds archived threads still within their
grace, and close-only archives whose current close the sweep cannot match; a
start with a committed but unprojected lane close, or with a sidebar it cannot
read, skips the root-wide sweep instead of guessing what is archived.
(Until PR 20 (#866) the contents lasted only while the process owned the thread
under ADR 0024: claiming emptied the directory and releasing or handing off
deleted it. That owner lifetime and the ownership host that swept at open were
removed.) Runtimes without a shared ownership root (`ThreadScratch::ephemeral`)
use a private parent removed with the runtime. Removal renames the tree aside immediately, then a process-wide background
collector deletes it with throttled, symlink-safe traversal; nothing scans or
deletes on the UI thread.

A saved family archive also releases its scratch directories while the process
stays up, once the archive's temporary file grace has ended (until then the
checker below answers "retain", the hint is dropped, and the existing archive
cleanup scan hints the thread again after the grace). Existing archive eligibility checks are unchanged; recovery adds no
new rejection and stops no runs. The host's `SetFamilyArchived` command and the native window's
archive action each send a hint (thread IDs only, for every family member) once
the archive is saved and the sidebar save lock is released, and before any
attachment removal; a repeated archive request hints again, and a failed save,
a busy attachment lock or a restore sends none. The sender only queues the IDs
in memory: sidebar reads, the fenced revalidation and renames run on a
dedicated archive thread (`evorch-scratch-archive`, `runtime::scratch::archive`), never on the UI thread or in a
host command, and an archive's result never waits for or depends on scratch
recovery. For each hinted thread that no run uses, the archive thread asks the
checker both entry points inject whether the saved shared sidebar says the
thread's family is archived. Only that answer allows the same rename-aside as a
release; the tree is then deleted by the background collector. A thread still in use
is collected after its last user ends, and a finished turn that waits for input
counts as idle. Tool/question waits do not: run bodies, child runs and shell
jobs hold separate identities, and a shell job remains a user until terminal
state and confirmed teardown are both observed. Resuming an archived thread
prepares the same path again, and a separate archive-disappearance notice is
appended once to new input; the existing reset notice is unchanged. The checker reads the sidebar
without taking the save lock. A thread whose family cannot be resolved, a
missing shared sidebar and a read error all keep the directory; a known
unarchived thread drops the hint. Attachments are not touched: scratch
recovery never calls the attachment removal API, takes no attachment lock and
does not open the attachment root. Normal Stop, shutdown and planned restart do
not delete thread scratch (the former restart/takeover reset was removed with
the ownership mechanism in PR 20).

On disk the `.trash-*` entries under the scratch parent are the source of
truth for pending physical deletion. They are discovered at startup and when
notified, so a crash after a rename leaves nothing the next start cannot
collect. Deletion is throttled: 2 ms after every 256 entries, and a contended
archive attempt (`ArchiveError` with `contention`) is retried once after 100 ms. A failed tree is not retried
again in that pass or self-scheduled: another notification or startup retries it.
Normal shutdown stops producers and attempts drain (the ownership release
step was removed in PR 20), then stops the archive worker and collector; failures are reported without skipping
collector shutdown.

Known limits: pending hints live in
memory only, so a planned handoff drops them and the next release or a normal
start collects the directory; without a shared sidebar archive-time detachment is skipped;
a saved archive and the physical deletion are separate events, and the second
finishes later; a tree that cannot be deleted stays, with a diagnostic.

New runs carry a `Temporary files (evorch): $TMPDIR is <path>.` block in their
system message, separate from the workspace note and never rewritten on
restore. A restored run whose system message lacks that block, or names
another path, gets the same text appended once before its next model request
instead; a restored run whose directory was emptied by a claim gets a one-time
"was emptied" notice. Both are appended after the already-sent prefix and wait
for an interrupted request to replay its exact saved input first.

## Token accounting and compaction

Canonical `input_tokens` includes cached reads and cached writes. Cache counts
are subsets used for cost calculations, not additional context or budget usage.
OpenAI-compatible/Kimi input already has this total. Legacy Kimi root-level
`cached_tokens` is a fallback when nested cache details are absent. Anthropic
input is normalized from uncached input + cache read + cache creation.

Context pressure projects the next request from the provider's reported input
and output usage plus an estimate for messages added since that response. The
cumulative input/output totals remain checkpoint telemetry; they do not stop a
run by default. An operator may explicitly set `[budget].max_tokens` as a
separate run-level usage cap. Cached input counts once in that optional cap.
Price estimates apply the provider's separate cached rates. Without reported
usage, serialized UTF-8 bytes / 4 remains a heuristic rather than a
model-specific tokenizer. Codex context limits come from its `/models`
response when available, followed by models.dev and the configured fallback.

Old bulky tool results are replaced by saved artifact references, retaining
call IDs and error status. The eight most recent results remain visible.
Summaries stream through a private event bus, without mixing summary text into
the chat. Model summaries default to 90 seconds of stream inactivity and a
600-second overall deadline, including provider retries. Official Codex
compaction uses a dedicated HTTP client with a 600-second overall deadline and
a 300-second network-read timeout. Ordinary provider requests retain their
90-second network-read timeout. Failed summaries back off for 4, 8, 16, ...
turns. If context still reaches the model window, the run stops with a
recoverable checkpoint.

The following configuration fields are exposed (values shown are defaults):

```toml
[budget]
max_elapsed_secs = 7200

[compaction]
summary_idle_timeout_secs = 90
summary_timeout_secs = 600
failure_cooldown_turns = 4
```

## Recovery

A structurally valid checkpoint is saved after completed tool batches and at
run start. Credential-shaped spans in message payloads are replaced in the
persisted copy, preserving roles and tool-call IDs. Terminal persistence errors
emit a diagnostic and retain any previous valid checkpoint. An incomplete tool
batch is excluded from terminal snapshots. Restoration does not open output
artifact paths; missing temporary files do not prevent continuation.


## Interactive execution and recovery diagnostics

See [the runtime improvements](harness-runtime-improvements.md) for bounded shell
jobs, durable user questions, event-driven waits, context composition, the restore
contract proposal and repeatable regression commands. Pending tool intent is now
saved before dispatch, so an incomplete side effect blocks automatic restoration
instead of silently repeating a tool excluded from the terminal history.
