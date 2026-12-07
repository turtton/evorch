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

The mode and **Ask me when automatic review denies a call**
(`sandbox.escalate_to_user_on_deny`, off by default, used only in Auto and
retained when switching modes) form one value. ⚙ → Features → Sandbox review
edits the global default: it is saved with the other features as a
`SaveFeatureSettings` patch that updates only the changed keys in `[sandbox]`
in `config.toml`, and applies to the running core without a restart (or
reports that it was saved but could not be applied). It names no project or
thread.

The composer's shield opens a dialog for that one thread. A thread either
follows the global value (the default) or holds its own, stored in the thread
record of the shared sidebar and never in `config.toml`. Choosing a mode, or
the fallback, pins the thread, even to the value the global setting already
has, so a later global change no longer reaches it. **Follow the global
setting** releases it. A pin also becomes what the next ordinary new thread of
the same project starts with, and releasing it clears that start value; both
are copied once when a thread is created and are independent afterwards. A new
conversation keeps the choice as a draft until its first message, so
looking at the dialog creates no thread. A fork, `open_lane` and
`handoff_to_lane` copy the source thread's own setting (not the project's
start value), before the lane's first tool decision and without waiting for the
GUI. A delegated child run uses the current value of its root's thread. Only a
person can set or release a thread's value (the writer requires a human
transport provenance, also for the choice sent with a first message); agents,
tools, MCP and lane briefs cannot. A thread that starts in a copied Yolo is
marked by a warning in its composer, not by a tag on the shield.

A change of the effective (mode, fallback) of a thread voids an approval still
waiting for that thread, even if the value later changes back; edits of other
threads, of the global value while the thread is pinned, and re-pinning the same
value do not. The review value is never an input of the tool catalog, the
system prompt or the sent history, so changing it keeps the provider prompt
cache.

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
condition; the anti-workaround and consultation guidance (which also says a fresh
call may be submitted for review once the stated reason no longer applies, and
that a new call is never an approval) and the reminder that sandbox work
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

Pending tool intent is saved before dispatch, so an incomplete side effect
blocks automatic restoration instead of silently repeating a tool excluded from
the terminal history. The restore contract is
[ADR 0027](../intents/evorch/decisions/0027-restore-contract.md).

Working memory now uses a latest working note and explicit original-evidence
access at context and escalation boundaries. See [Working notes](working-notes.md)
for its persistence, approval-provenance, cache, and evaluation contracts.

### Execution and interaction

- Runtime meta tools expose concrete JSON schemas. Schema acceptance and argument
  deserialization are checked together, including roles and structured failures.
- Every `shell` start is supervised as an owner-scoped job from launch. With
  omitted `yield_ms`, short commands retain the `exit_code` result format.
  Model tool calls automatically return a continuing job after **10,000 ms**,
  or earlier when host input or a message from the run's parent arrives (the
  same input that ends a poll), without restarting or reapproving the command. This
  releases the shell wait, not necessarily the next model request: other tools
  in the batch can still be waiting. Direct callers and the benchmark verifier
  use `ShellWaitPolicy::UntilTerminal` and never judge a running job as success.
  Omitted-yield starts close stdin (pipe null input / PTY EOF). Model starts
  (`ShellWaitPolicy::AutoYield`) and explicit-yield jobs default to a one-hour
  lifetime, so a job that a poll waits on cannot run unattended forever; direct
  `UntilTerminal` callers keep no default timeout. Use an explicit `yield_ms` to
  retain stdin. `timeout_ms` applies to the original process lifetime and has no
  upper limit.
- Explicit start `yield_ms: 0..1800000` waits for completion or its deadline
  (earlier when host input or a parent message arrives; `yield_ms: 0` never
  waits), ignoring intermediate output, then returns a `job_id` and cursor. `poll`
  **ignores `yield_ms`**: it waits until the job finishes or new input arrives
  for the run (host input, or a message from its parent), and never returns for
  new output alone. One poll waits at most 30 minutes by default; the caller can
  change that with `max_wait_ms` (minimum 100, so a limited poll still counts as
  having waited). At the limit the poll returns `status: running` with the
  elapsed time and the last few lines of output, and the job keeps running; its
  `timeout_ms` is unchanged and remains the only bound on the job's lifetime.
  The returned cursor stays at the output not yet shown, so the next poll
  continues from it. One poll therefore still covers a long, noisy build in one
  provider turn; the earlier sixty-second default cost a turn per minute, and
  models often polled every second. Input ends the poll without stopping the
  job, and the result says so. For an interactive prompt with no
  input to send, explicitly use `return_on: "output"` on poll; that poll also
  returns once retained output exists beyond its cursor. `stdin` preserves its
  output-or-completion wait and defaults to zero; `stop` also defaults to zero
  and waits for teardown/deadline. Both have the existing 60,000 ms maximum.
  Zero returns immediately. Output never extends a deadline.
- Time a poll spends blocked (`ToolResult::idle_wait`, runtime-only) is excluded
  from `max_elapsed`, like the Waiting phase of `wait`, so a long build no longer
  exhausts a Worker's elapsed budget while it only waits.
  Use `{"action":"stop","job_id":"...","yield_ms":1000}` to stop the process
  group and wait up to one second for teardown, then poll to terminal if needed.
  Stop does not roll back prior filesystem effects.
- Output cursors remain redacted UTF-8 byte offsets. An omitted cursor continues
  after the highest cursor returned. When input ends a completion-oriented
  poll while the job still runs, its omitted-cursor preview favors the last
  8 KiB / 200 lines of new retained output; skipped bytes are flagged with
  `output_gap`. Explicit cursors (including zero) keep ordered paging and allow
  re-reading retained skipped output. Completion artifacts preserve bounded
  stdout-then-stderr output for omitted-yield starts (explicit jobs retain
  interleaved capture); live events continue to stream redacted lines.
- The shared limit is 8 running / 32 retained jobs, including synchronous
  starts. At capacity commands fail immediately **without spawning**, never
  wait for a slot or fall back to an unsupervised process. Diagnostics show at
  most three jobs matching this registry, run and thread; `None` is not a
  wildcard. Completed starts that never exposed a handle are observed and
  removed from both indexes immediately. Exposed handles retain normal paging
  and outcome-observation semantics.
- Accepted host input and parent messages (send, reply, steering) wake model
  shell waits (omitted-yield and positive-`yield_ms` starts, and polls) without
  cancelling their jobs. All three share one wait; the result says a message
  arrived and names the `job_id` to poll again. The wait only observes: the
  input is presented once at the post-tools boundary, so the next poll of the
  same job waits again. Child messages, completion and question notices, and
  lane deliveries never end the wait. For host input, a shared run-incarnation
  handoff reservation survives the last
  shell receiver. At the post-tools boundary, `seal_for_next_request` fixes a
  sequence cut under the enqueue lock; inputs through the cut enter history
  once via `take_user_input`, while newer input stays pending. This cut does not
  close host acceptance (unlike permanent PR4b `seal`). No additional receipt
  or replay path is introduced: Delivered still requires the PR4b committed
  snapshot, and Stop / Unknown / Dropped keep that implementation's contract.
- The identical-call guard stops a run after
  `max_identical_tool_call_repeats` consecutive identical calls. Ordinary calls
  are checked by input before the batch runs. Calls whose tool reports progress
  (an explicit shell `poll` and `wait`) run and are judged by their result. A
  poll advances with new output, a status change, input that ended it, or at
  least 100 ms of real waiting; a `wait` advances with a first observed child
  completion, a question not yet reported to the caller, an agent message or
  user input. An immediate unchanged or failed result counts toward the limit,
  so repeated waits on an already finished child are still stopped. The
  call that reaches the limit has already run; its wave is recorded before the
  run stops. Each kind of call ends the other kind's streak.
  The stop reason, like the `NoProgress` one, keeps its code first and then
  names the tool and the fixed class of its last failure, e.g.
  `IdenticalToolCalls: tool=edit last_error=invalid_args; consecutive identical
  tool calls reached max_identical_tool_call_repeats=10`; `last_error` is left
  out when the last result succeeded. Inputs and error texts never enter it, so
  a parent reading a truncated reason still sees which tool looped and how.
  A job belongs to its launching run and retains its sandbox and cwd. It is not
  a durable task and cannot survive process restart.
- Shell control uses short `job-N` handles. Internal UUIDs remain in GUI events
  and result details; provider messages contain only the short handle. Numbers
  are allocated durably under the user config directory in `shell-job-handles/`
  and are shared across executors and processes. Incomplete, corrupt, or unwritable
  state fails closed: do not delete or roll back this directory to recover it.
  Restoration scans the complete saved history and compaction summaries for
  reservation hints without rewriting the provider prefix. Each `job-N` hint
  contributes only when `N + 1` is at most `u32::MAX`. Larger, overflowing, or
  unparseable numbers in quoted text are ignored individually; they neither
  block restoration nor suppress other valid hints. The allocator still rejects
  reservations above that limit unless its counter has already reached them.
  Normal allocation retains its full `u64` range, and the durable counter protects
  already-issued high numbers. Rejected reservations leave existing state
  untouched. GUI logs and cards use run, handle, and internal UUID together
  so historical instances cannot attach to another job's output.
- At most 8 running jobs / 32 retained handles per executor registry, 64 KiB live output per job, and
  an 8 MiB output artifact bound resource usage. Large output uses the existing
  private `/var/tmp` artifact facility. Truncation and the file path remain visible.
  An explicit-yield job defaults to a one-hour lifetime unless a timeout is supplied.
- Process groups are stopped and reaped before a job reports completion. There is
  no workspace lock: `write` / `edit` / `shell` never wait for a running job, in
  another run or in the run that owns it. (The run that owned a job used to have
  its mutating calls rejected until the job was polled or stopped; this was
  removed on 2026-10-15 by user decision.) The model must observe each
  terminal result before declaring completion. Run completion is published after
  process drain, final checkpoint and workspace teardown. Only then may the same
  run ID be reused; completed job handles can be released without losing persisted
  uncertainty markers. Missing cleanup confirmation keeps the workspace and reports
  failure. Snapshot failures without uncertain shell effects remain non-fatal diagnostics.
  Escalation prepares question inheritance and workspace transfer before publishing
  the source terminal event, then starts the new root in the existing event order.
- Secret filtering buffers incomplete output lines. A PTY prompt without a newline
  may not become visible until the line completes or the process exits. PTY output
  capture is bounded and cursor-based; this does not promise terminal emulation.
- `wait` is exposed to all general-purpose roles and has **no deadline**
  (the agent loop drops a `timeout_ms` copied from older transcripts before
  validation; `run_output` is the non-waiting snapshot). It retires `wait_reply`
  (historical transcripts remain readable, and legacy stored reply waits return
  an error without consuming messages or releasing correlations). Explicit
  targets (`run_id` or up to 8 `run_ids`, with `mode: "any" | "all"`) are
  restricted to direct parent and direct children only; terminal targets return
  immediately. With no targets (`wait()`), it discovers active wait sources:
  direct children (including reviews and in-flight admissions),
  the caller's unanswered questions, managed lanes, the caller's own running
  background shell jobs, and the evaluation groups the caller started with
  `eval_start` (only a targetless wait; a finished group is returned once with
  its id and a note to read it with `eval_report`, which the model must not
  poll for completion; the state is process memory and a restarted core begins
  without it). When no sources exist and no unread events are ready,
  it returns a non-error `no_wait_sources` result immediately without advancing
  progress; report status rather than polling. A live parent alone is not a
  source; explicit parent waits remain supported, and parent termination still
  interrupts implicit waits. Targetless `mode: "any"` / `"all"` are equivalent
  to `wait()`. `any`/`all` applies only to run
  completion; ordinary messages and replies, questions and answers, host input,
  managed lanes, direct-parent termination, and shell teardown interrupt either
  mode; an evaluation group finishing does not interrupt an explicit wait. Parent questions, idle turns, and output are not observed. A waking
  message is returned in `messages` and consumed, and presenting child output
  acknowledges that completion/generation and its automatic notice (phase-only
  reads do not acknowledge); only unobserved automatic notices remain queued
  for `inbox`. A synchronous `delegate` wait leaves messages queued and sets
  `inbox_ready`. Running shell jobs stay wait sources; terminal completion cites
  the original call ID without duplicate ToolResults, and is acknowledged only
  upon presentation into context. New events (new messages, new questions or
  answers, newly observed completions, host input, lane readiness, parent
  termination, shell completion, or the first presentation of a finished
  evaluation group) are progress for `max_no_progress_rounds`;
  repeated `no_wait_sources` or identical unadvancing waits count toward
  `max_identical_tool_call_repeats`. Provider admission retains parent identity
  before registration.
- `ask_user` persists a question and immediately returns its ID; options are
  suggestions and free text is supported. The model can continue independent work.
  A required unanswered question blocks completion; answer delivery wakes the loop.
  `user_answers` reads only the run's own or explicitly inherited questions.
  Chat continuation and Worker-to-Orchestrator escalation persist explicit question
  recipients before starting the new run; failed inheritance prevents startup.
- The first answer is final; retries of the same answer are idempotent. At most 32
  unanswered questions per run are permitted (answering frees a slot); there is no
  workbench-wide limit. A run's answer history is not capped: reading, answer
  injection and continuation keep working past 32 lifetime questions, and the
  `user_answers` and `subagent_questions` tools list every unanswered question
  plus the 32 most recent answered or cancelled ones. A cancelled question
  (offline cleanup only; no answer, never delivered as one) is terminal and does not block finish. Storage or
  secret-guard failures are surfaced. No answer grants tool permission.
- The GUI shows questions in their owning conversation. A storage acknowledgement
  clears an answered card even if an old run's event fence rejects its event.
  Current consumer ownership is checked; the event fence itself stays intact.

#### Escalation question inheritance acceptance

The escalation question UI and answer contract supplements
[orchestration intent](../intents/evorch/features/orchestration/overview.md) and
[GUI workbench intent](../intents/evorch/features/gui-workbench/overview.md).
The completed PR #76
[packet](../.intent-cli/issues/v02-direct-escalation-handoff/packet.yaml) remains
historical evidence; these additional requirements do not rewrite that packet.

1. An inherited unanswered question appears in the destination Orchestrator
   thread with its original question ID and requester provenance unchanged.
2. An answer to that existing ID from the legitimate destination thread is
   accepted after checking current recipient / ownership. After the model
   observes the answer, the inherited blocking question no longer prevents finish.
3. The source thread shows that the question has been handed off and identifies
   the destination. It does not create a replacement question ID.
4. An answer submitted from an unrelated thread is rejected, even when it names
   a valid inherited question ID.
5. Orchestrator startup explicitly lists inherited unanswered questions and
   directs the user to answer the existing questions, not ask again with new IDs.
6. Storage restart recovery and multiple continuations preserve question identity,
   original provenance, and tracking of the current recipient / ownership.

The handoff memo must include constraints and completion criteria agreed with the
user, adopted and rejected approaches with reasons, and unverified items. These
items must not turn an unanswered question into an assumed agreement. Question
inheritance and workspace preparation still precede source termination and new
root startup; failed preparation prevents startup (ADR 0027).

#### Escalation conversation and goal ownership

The public root Worker tool is `handoff_to_lane` (formerly `escalate`). It starts an
Orchestrator in a detached, independent top-level lane conversation
`escalation-{new_run_id}`. This origin link does not join retention families. The source conversation retains its Worker root and
history. The Orchestrator and its delegates belong to the target conversation;
the source project and transferred workspace remain fixed across UI project
changes. (Until PR 20 (#866) the runtime also prepared the child's ADR 0024 ownership permit here; the permit was removed with the ownership mechanism.)
History replay reconstructs the conversation without acquiring write authority.
Preparation failure retains the source workspace. If provider admission fails or
is stopped, the child's memo and workspace remain available for explicit resume
with current host authority, including after restart.

An active thread goal moves to the child with the same goal ID, objective,
original request, criteria, cumulative token usage and token budget. Review and
pause settings, review rounds and findings also survive. The previous root stays
in the goal's related roots so remaining work contributes to the same budget.
Checks and in-progress review results are invalidated for the new root; a blocked
goal remains blocked. Only the child owns the transferred goal, including after
event replay and restart. Follow-up in the source conversation starts independent
Worker work rather than reclaiming the child's goal.

Public handoff events appear in this order: source terminal state,
`EscalationRequested`, the child's `ThreadGoalUpdated` when a goal exists, and
`AgentRunStarted`. The new Orchestrator begins a fresh provider context from the
handoff memo. Subsequent requests within each root retain their existing wire
prefix and prompt cache contract.

> Historical (removed in PR 20, #866): events linking the source and child used to
> validate both ADR 0024 ownership generations. If acquiring a later guard
> encountered a writer, all previously acquired guards were released before
> waiting, then every generation was revalidated, so that ownership checkpoints
> and multi-run event validation did not wait on each other's SQLite locks. The
> ownership generations no longer exist; this paragraph is kept as history only.

### Shell execution environment

The shell tool describes its execution boundaries and a general diagnosis rule:
errors describe the selected environment, not the whole host. Connectivity,
filesystem access, HOME/configuration, environment variables, authentication, and
command errors require different responses. Repeating a deterministic failure in
an unchanged environment is not a new diagnosis.

| `sandbox_access` | Filesystem / HOME | Network | Environment |
| --- | --- | --- | --- |
| `isolated` (default) | Configured sandbox mounts / private HOME | Isolated | Filtered variables and explicit tool values |
| `network` | Same mounts / private HOME | Host network for this command | Same filtered environment |
| `unsandboxed` | Host filesystem / inherited HOME | Host network | evorch process environment with explicit tool overrides |

Network-only access does not restore host credentials, configuration files, or
agent sockets. Request the narrowest scope that supplies the required resources;
a host dependency already known from the task can justify requesting unsandboxed
execution directly. Network and unsandboxed commands need a nonempty justification
and follow the current [escalation mode](#escalation-modes-and-automatic-review):
automatic purpose and risk review, user confirmation, refusal, or unreviewed
execution in `yolo`. A request does not itself establish approval. On denial, the
model must use the actual returned reason instead of guessing a GUI prompt or
user refusal.

Host execution inherits native environment names and values, including
non-UTF-8 values, without copying them into command metadata or Debug output.
It inherits the evorch process, not an interactive login shell; shell startup
configuration is not loaded automatically. Unchecked DirectSandbox and delivery
paths keep their existing limited environment. Pipe, PTY, and background-job
output is filtered for known credentials and credential-shaped spans before it
is returned or written as an artifact.

A new host-supplied human request during chat restoration is fresh review evidence
and reaches delegated descendants. Restored messages, tool results, summaries, and
agent-authored delegations do not grant execution authority. Successful restoration
still reuses conversation history without rewriting the provider input prefix.

### Recovery and diagnosis

ADR 0027 defines current-authority renewal, durable tool intent before
side effects, interruption diagnosis, and the boundaries that remain unsupported.
It does not replay uncertain side effects. A durable task may seed a new run after
its actual effects have been reconciled through existing task controls.

The GUI's execution diagnostics show the last saved context, refusal reason,
interrupted tools, and related durable task. Progress distinguishes model, tools,
children, user input and compaction. Context estimates separate instructions, tool
schemas, conversation and tool output; cumulative usage remains a separate number.
The estimate is serialized UTF-8 bytes / 4, not a model-specific tokenizer or a
billing claim. Tool schemas are included consistently in compaction guards and
before/after estimates. Historical progress does not become a live timer on restart.

Sandbox preflight checks the actual launch executable and cwd. A missing sandbox
binary is reported before launch; there is no fallback to an unconfined process.
The configured policy still applies to each escalation.

### Repeatable checks

Run `scripts/check-harness.sh focused` for the deterministic reliability suite,
or `scripts/check-harness.sh full` for workspace tests, lint and optional-feature
compilation. Logs go to a newly allocated `/var/tmp/evorch-harness-check.*` directory;
the script prints its path. Remove that directory after inspection. The suite
uses scripted models and real local processes, without external model calls.

Environment-dependent ignored tests (real bwrap, display, Chromium) are not a pass
claim from this suite. Run those in their existing CI/environment jobs. The ordinary
suite covers missing executable/cwd, cancellation, storage failures, incomplete
side effects, malformed schemas, restarts, question races and ownership boundaries.

No fixed orchestration sequence, polling scheduler, blanket model approval,
unbounded log retention, provider retry layer, or new task execution engine is added.

### Prompt-cache regression gate

CI enforces the offline cache contract with `scripts/check-cache-contracts.sh` in
a named step. The harness checks also run the script, and it can be run manually
for focused local validation. Repository branch protection is configured
separately.

`StreamingMockOpenAi::spawn_with_prompt_cache` derives cached usage from the
actual HTTP requests, instead of returning scripted high cache counts. It puts
stable request settings before the conversation, canonicalizes JSON object keys,
keeps array order and string bytes, and finds the longest prior input prefix for
the same model and cache key. One UTF-8 byte is one synthetic token; this is a
mutation detector, not a real tokenizer, cache TTL/routing simulator, or billing
estimate. JSON and SSE return consistent input/cached/total usage.

The runtime E2E exercises configuration, routing, provider HTTP/SSE, tool returns,
compaction events, and usage aggregation. Twelve consecutive tool calls cross
the former eight-result pruning boundary, including large output artifacts,
errors, and multilingual text. Every ordinary turn must retain the full previous
input prefix and report at least that much cached input. Raw request assertions
use a separate test oracle, independent of both the mock cache calculation and
the production warning logic. Actual provider clients also verify stable wire
input for OpenAI, OpenAI Compatible, Codex Responses, and Anthropic, including
images, multiple tool results, and changing tool registration order.

A successful same-run `Compacted` event permits replacement only in the next
request, with the matching new checkpoint and unchanged instructions/settings.
Subsequent requests must preserve that new prefix. Both manual and automatic
compaction are covered; checkpoint-like text alone grants no exemption.

When adding a cache-affecting feature, extend the relevant E2E path and add a
negative case for its unintended history mutation. Intentional boundaries need
an explicit event and coverage showing reuse resumes afterward. Passing these
contracts protects the exercised request construction paths; it does not promise
production cache availability or automatically cover every future execution path.

### Lane management public ingress (Phase 3E)

- `lane_set_policy` takes `operation_id` (1–256 bytes), `lane_id`,
  `expected_management_revision` (integer), and `policy` (`attached` or `summary`).
  `lane_detach` takes the same identity/revision fields, without policy.
  Only the current lane-external root Orchestrator lead may execute them; the
  dispatcher supplies the actor. There is no `lane_reattach` tool.
- The catalog is fixed at run start from role and immutable lane scope, never
  rebuilt after a policy transition. Detached lane management fails at execution.
  Older saved tool catalogs (including `escalate`) restore with the current
  catalog; historical tool calls/results remain unchanged evidence.
- Protocol `manage_lane` wraps the lane-management request and, for a human
  sidebar D&D reattach, `expected_family_revision`. The `get_lane_management`
  query returns current membership and the independent-family revision. Wire
  revisions are decimal strings. Reattach has no policy argument and starts
  with `summary`. Only authenticated desktop/web human ingress may reattach.
- Both desktop and evorch-core call the delivery runtime's clone, sharing its
  RunStore and completion gate. The ingress must own the lane, current lead,
  and reattach target; a foreign/missing owner is refused without claiming it.
  Sidebar pin/archive checks hold its file lock across the SQL commit. The core
  reads only independent-family state and never rewrites GUI drafts or falsely
  ACKs projection: pending projection is repaired by the desktop. A successful
  command is not rolled back by projection failure; identical operation retries
  replay the commit snapshot. Query current state rather than projecting an old
  replay result over a newer revision.
- Handoff parameters retain `original_request`, `escalation_reason`, findings,
  files_touched, blockers, workspace_state and suggested_next. No destination
  lead/policy is accepted. Sandbox permission escalation and `escalation_review`
  are separate and unchanged.
