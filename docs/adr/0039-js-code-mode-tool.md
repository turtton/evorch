# ADR 0039: A JS execution environment that can call tools (code mode)

## Status

Accepted (status confirmed 2027-01-02: implemented, off by default). The direction was agreed with the user: JS only, no npm, and decide adoption after measurement. This ADR sets the design direction; adoption is decided by the evaluation below.

A prototype was merged into main with the feature **off by default**. The evaluation has been completed (two stages). Its conclusion is that the feature should **stay off by default** for now. A GUI switch in the Agent features settings is planned, and it is not merged yet.

Amended on 2026-12-26: in `yolo`, a `shell` call made from `run_js` runs on the host; the `run_js` worker itself stays sandboxed ([ADR 0055](0055-yolo-without-sandbox-and-destination-checks.md)).

## Context

Some agent tools (oh-my-pi, senpi) provide an `eval` tool that runs JS or Python code which can call the agent's own tools. Similar ideas exist in Cloudflare's Code Mode and Anthropic's "code execution with MCP": tools are exposed as a code API, and intermediate results are processed without returning to the context. Cloudflare runs such code in a sandbox that can reach only the tools passed in.

We measured how the current tools are used. The data came from a read-only aggregation of the GUI store on 2026-10-22 (34,464 tool events over 950 runs, and 35,967 successful requests costing $842). Turns were assigned to the last request of the run before each tool started. Read-only status was judged by regular expressions on tool names and shell commands, so these are approximations.
- 83% of turns that used tools had exactly one call.
- 38% of those turns used only read-only tools. Read-only turns often run two or more in a row (1,434 such runs; the longest was 94 turns).
- Merging those runs would remove at most 15.4% of requests, about 20.8% of prompt tokens, and $175 of $842. Some of that exploration depends on reading results before deciding the next step, so the real saving would be smaller.
- Scripts written inside shell commands were common: 339 Python calls, 157 of which failed with "command not found" in this environment. Node scripts appeared 194 times, with a median command length of 1,144 characters. Scripts often rewrote files directly, bypassing `edit`/`write`. So diffs were not shown, and the post-edit hooks did not run.
- For the user, long shell scripts are hard to follow. File rewrites are visible only as a result diff. Chained one-line commands (build, test, `sed`, `git grep`) make it unclear which step is running.

The measurement is older than several shell and edit changes (automatic yield and poll for synchronous shell calls, multi-location `edit`, and `apply_patch`). So its numbers are not a current baseline.

Existing parts used: tools run through the common executor (argument validation, approval, result normalisation, and events); per-role tool permissions; shell runs only inside bwrap (ADR 0021), and out-of-sandbox runs go through per-call review; write paths have boundaries (ADR 0033) and post-edit hooks; shared tools within a turn run concurrently; an interrupted tool call is not re-run, but restored as "result unknown" (ADR 0027); thread replay evaluation (ADR 0036).

## Decision

### A `run_js` tool

- A tool `run_js` executes JS written by the agent and returns the result. It is not named `eval`, to avoid confusion with the replay evaluation and the Evaluator role.
- Only JS (ES2023-level) is supported. No other language. No npm packages and no Node or Bun APIs.
- The available built-ins are the ECMAScript standard library (strings, regular expressions with named groups, lookbehind, `\p{…}`, `JSON`, `Array`, `Map`, `Set`, and so on). The prototype confirmed the engine's actual support: some modern built-ins exist (for example microtasks, `performance`, `atob`/`btoa`, iterator helpers, `Object.groupBy`). Others do not: `structuredClone`, timers, `fetch`, `require`, `TextEncoder`, `URL`, `Intl`, and dynamic `import()`. The engine has no Intl, so `localeCompare` compares code points after NFC normalisation and ignores the locale.
- Arguments are the code and an optional timeout. The code runs as the body of an async function, so top-level `await` works. The result is the returned value and printed output. A returned string is passed through as raw text. Other values are JSON.

### The engine is QuickJS-NG, in a separate sandboxed process

- The engine is QuickJS-NG via the rquickjs binding, which provides memory, stack, and interrupt limits.
- It does not run inside the evorch process. evorch starts itself in a JS-worker mode and runs that process in its own minimal sandbox, separate from the shell's. The constraints are:
  - Only the executable, a verified ELF loader, and the shared libraries it needs are visible, read-only. The workspace and other files are not visible.
  - `/tmp` is a private tmpfs. `/proc` shows only the worker's own PID namespace. Network and IPC are not shared. All capabilities are dropped.
  - No credentials or general environment variables are passed. Only the library-path variable is forwarded, for dev builds.
  - The loader must be root-owned and not writable, under the Nix store or a standard system directory.
  - The evaluation environment is NixOS. Other layouts (FHS or usr-merge) have not been tested.
- The reason for a separate process: a memory-safety bug in QuickJS that model-written code exploits should not reach the evorch process outside the sandbox. If the worker dies, the call fails.
- QuickJS's `std` and `os` modules are not included, and module import is not offered.

### The outside world is reached only through tools

- When code calls `tools.<name>(args)`, the worker sends a request over stdio to evorch, which runs it through the same executor as ordinary tool calls. Role permissions, path boundaries, network guard, approval, secret redaction, and post-edit hooks all apply.
- `tools.<name>` returns a Promise. Concurrency follows each tool's execution mode: shared tools run in parallel, while `edit`, `write`, and `shell` run alone, in program order.
- A tool is callable from code only if **both** hold: (1) the run's role permits it, and (2) it is on the code-call list. The first-stage list is `read`, `grep`, `git_diff`, `edit`, `write`, and `shell`.
- Code cannot make calls that need approval or review. Shell from code accepts only `isolated` sandbox access. `network` and `unsandboxed` return an error. An approval-needing call also returns an error, whose message says to make it as a normal tool call.
- Delegation, questions to the user, goal, todo, presentation, and MCP tools cannot be called from code in the first stage.

### Result shape for code

Ordinary tool output is written for a model reader. For example, `read` truncates at 300 lines or 16 KiB and appends a continuation hint to the text. Code would process that hint as data. So results for code are normalised to a common shape:

- `{ ok, text, truncated, next, detail }`.
  - `ok` is false on a tool error.
  - `text` holds only the body, with no model-facing hint.
  - `truncated` and `next` give truncation and the arguments needed to continue, structured per tool.
  - `detail` holds metadata the tool supplies.
- Normalisation is a per-tool conversion in the host. Ordinary tool output for models is unchanged.
- For sub-calls, some outputs differ. `edit`, `write`, and `git_diff` return a short summary in `text` (for example, `edited <path> (+N −M)`), and the full diff in `detail`, so diffs do not flood the context. A child shell's output up to 1 MiB is returned in full to JS, kept in a runtime-only sidecar. The events and GUI still show bounded output. Beyond 1 MiB, the result is truncated and points to reading the file.
- A helper `readText(path)` follows continuations and returns a whole file, with a total limit (initially 4 MiB). More helpers are added only when evaluation shows a need.

### Explanation to the agent

- The `run_js` description is longer than an ordinary tool's, because it must show usable APIs and result shape. It is sent on every request, so its size is controlled:
  - **Type declarations are generated** from the tool schemas that the run's role permits. They are not written by hand, so the description cannot drift from the implementation (ADR 0010, item 6). Because contents vary by role, prompt caching works per run configuration.
  - **The body is short.** It contains only: when to use and when not to; that only printed or returned output enters the context; the result shape and parallel calls with `Promise.all`; the unavailable APIs and the calls that code cannot make; and the limits.
  - **Long examples go in a built-in skill** loaded on demand. The prototype did not include such a skill, and the description carried three short examples instead. Fixed cost is measured in evaluation.
- Other tools' guidance points to `run_js`: the shell guidance says not to process data or edit many places with inline scripts, and the `edit` guidance says to use `run_js` with `tools.edit` for the same edit across many files.
- Long processes such as builds and long tests stay as normal shell jobs, not inside `run_js`. Compiler output can be written to a file by shell and then read in `run_js`.
- Points added during prototyping: prefer `run_js` over inline interpreters, `awk`, loops for aggregation, and `xargs sed -i`. Do not use it for a thin wrapper or a single call. Print only essential lines. `truncated: true` means partial text: follow `next` if it exists, otherwise narrow the query. Do not count or conclude from partial output.
- The estimated fixed cost is about 600 to 800 tokens for the description (about 250 for the body, and 40 to 80 per declared tool). The average prompt in the measured period was about 126K tokens per request, so this is roughly 0.5% to 0.6% per request.

### Sub-calls are recorded as tool calls

- Each sub-call gets its own call ID under the parent's ID, emits the normal started and completed events, and carries an optional `parent_call_id`. Old events lack this field. In tracing, sub-calls are children of the parent `run_js` span.
- Duplicate-call detection, budgets, and escalation accounting count sub-calls too. Accounting is done by the host, so it is not affected by artifact spill.
- Accounting is adjusted by cost, so that a program processing many files is not mistaken for a stuck loop:
  - sub-calls `read`, `grep`, and `git_diff` count as one tool call per ten; `edit`, `write`, and `shell` count one each;
  - a continuation matching the host's `next` is free, once. Same offset alone is not a continuation;
  - re-reading a file after a shell or write in the same program does not count against the re-read limit. Reading an artifact does not count either.
- Beyond the call budget, further requests are cut off after a fixed count, and the error messages returned in that period are size-limited.

### Only the result goes back to the model

- Only the returned value and printed text reach the model. Raw sub-call output does not enter the context unless the code prints it. This is the main way tokens are saved.
- A string is returned as raw text, not as a JSON string. Observed in practice: JSON-encoding a string escaped newlines, hurting readability and increasing size.
- The shape is: a notice of failures or truncation (if any), then the output, then `=> <value>`, then a final summary line such as `[run_js: N calls, M failed (…); wrote: …; may have changed: …; warnings: …]`.
- The summary always appears, so side effects are not missed. It lists the number of sub-calls, failed calls with short reasons, files written, and whether an edit hook warned (without the warning text). Failure reasons and warnings are kept by the host and always included, even if the code printed nothing.
- The summary is bounded, with per-list count and length limits, and a total of about 4.6 KB. Truncated shell jobs are named first.
- The whole body fits within the capture limit of 8 MiB. If it does not, printed output is cut first, so the summary survives. If still too large, the existing artifact spill applies.
- The GUI separates the body using byte offsets from structure, so printed lines starting with `=> ` are not mistaken for the result.
- JS exceptions are returned as stack traces with cell-relative line numbers.

### Showing what the code did in the GUI

- The transcript's tool card shows the highlighted code, the sub-call lines (reusing existing displays: `edit` as a diff, `shell` as command and output), and the output, return value, and errors.
- During execution, sub-calls appear in the order they start. A child shell's live output (`ShellJobOutput`) streams into the child line inside the `run_js` card, so what a shell inside `run_js` is doing can be followed before it ends.

### No state in the first stage

- Each call runs in a fresh JS context. Values do not persist across calls.
- An interrupted `run_js` is restored as "result unknown" like other tools, and is not re-run. Completed sub-calls remain as events.
- A stateful cell is considered for the second stage (Open questions).

### Limits

- Default time limit is 30 seconds, maximum 300. It includes waiting for sub-calls. When exceeded, JS is interrupted and running sub-calls are cancelled. Stopping a run uses the same path.
- Heap limit is 64 MiB, which is the QuickJS heap, not the process's resident memory. Sub-calls are limited to 1000 per execution (the configured maximum; the prototype started at 200 and was raised in evaluation). The count is after the accounting adjustment above.
- On timeout or cancellation, started sub-calls are stopped and collected before the parent `run_js` completes. If a stop cannot be confirmed, the run is halted and the workspace and ownership are kept (fail-closed).
- Side effects of a shell that was cut off inside `run_js` are treated as **unobserved**. The exception: when `run_js`'s final summary names the job and that line survives into the final body, confirmed by a runtime-only receipt. Only the tool can set the receipt; body text is not trusted. Such a job is treated as observed, like a normal shell response. If there is no receipt (stop, cancel, panic, output error), it stays unobserved. In an environment without a durable snapshot, an unobserved job leads to the run becoming an Error.
- A general guard, not specific to `run_js`: if a response ends while unobserved shell jobs remain, a reminder names the job IDs and states. Three consecutive reminders, or ten in total, make the run an Error. The consecutive count resets only when the named job is resolved (read, stopped, or confirmed), not by other tool calls. The trigger was an evaluation runaway: a cargo job cut off inside `run_js` left an unobserved job, and the model answered the same nudge 483 times (about $12.6 at the price table).
- All these values are initial and will be tuned from evaluation results.

### Scope and defaults

- The roles that can be given `run_js` are the ones whose capability includes it: Worker and the read roles (Explorer, Reviewer, Advisor, Planner, WebResearcher). Callable tools are limited to what that role permits. A read role therefore gets read-only tools.
  - Later change (PR #567): Reviewer gained `shell`, so its permitted tools are `read`, `grep`, `shell`, `git_diff`, and `run_js` (not `write`, `edit`, or `apply_patch`). A Reviewer with `run_js` can also call `shell` from code. Read-only is enforced by instruction, not technically.
- Not given to Orchestrator (ADR 0002), Evaluator, or MultimodalLooker, even if listed in settings.
- Given only when enabled in settings. Default: disabled.
- When enabled, the output is restricted by a scopes setting (user layer only). Each entry is a role, or a role and category. Invalid entries are rejected by strict validation. Default: Worker's `deep` and `high-reasoning` categories.
  - Reason: in evaluation, a lighter model (luna, used for Explorer, WebResearcher, and quick) got worse with `run_js`. Read roles gain little, because they cannot call shell from code, and were not evaluated. The `high-reasoning` sol was not evaluated either. It was judged that only capable models use it well, so it is limited to Worker's `deep` and `high-reasoning` for now.
  - Eligibility is decided at run start, by role and category, and does not change during the run (prompt cache). The call-time gate checks the same rule against current settings, and additionally requires that the run had `run_js` at start. Disabling or removing a scope refuses calls in running runs. Added scopes take effect in the next run.
  - Headless evaluation runs have no category, so the evaluation overlay sets `scopes = ["worker"]`.
- The explanation's content is set in the section "Explanation to the agent".

### Evaluation

The purpose is to improve turn and token efficiency. A second aim is to make processing that used to happen in shell scripts and one-liners visible and followable. The evaluation has two stages.

#### Stage 1: observe models using `run_js` and improve it

- Method: Worker runs are executed headless with `run_js` enabled. The model is switched by an overlay configuration directory for each model. The thread replay (ADR 0036) was not used. Running a fixed task under the same conditions for each model was judged lighter.
- Models: five candidates. Provider `codex-personal`: sol, luna, astra. Provider `claude-personal`: opus, sonnet. Four were evaluated. sol was excluded at the user's decision, because its provider reported "model is not advertised".
- Material: a specific evorch commit. Each run uses a dedicated clone or worktree of that commit, never the user's working tree.
- Tasks: about six. Each has a check command that confirms the work finished correctly: (1) investigation and summary across files; (2) log or JSON aggregation; (3) an edit following the same rule in several places; (4) a multi-step task including build and test; (5) a single-call task, as a control where `run_js` should not be used; (6) investigate then fix a mixed task.
- Repetition: a preliminary pass of each task once per model (to check procedure and cost), then about three repeats per condition to see variance.
- Metrics per run: turns and tokens (input, cache read, cache write, output), and cost; `run_js` usage (count, sub-calls per execution, output size returned to context, errors and retries, limit stops, attempts to call approval-needing tools inside); fit (use where useful, none where not); shell processing (inline script count, script file rewrites, one-liner complexity measured by programmatic structure); and quality (check results and LLM grading).
- Improvement: problems found (not using where useful, misuse, misreading of the explanation, awkward result shapes) led to changes in the explanation, result shape, helpers, and limits, then the same tasks were re-run. Changes and their metric effects were recorded.
- Task history: tasks were revised from v1 to v3. v1 and v2 let the model finish in one script, so there were not enough round trips to measure `run_js`. v3 added varied inputs, facts that need reading to find, fixes driven by compiler output, and multi-crate changes, which made round trips necessary.
- Rounds r1 to r4. In r3, a cut-off cargo inside `run_js` left an unobserved job, leading to the runaway above. Results up to r3 led to fixes in accounting, result shape, explanation, and unobserved-job handling.
- r4 (the first complete v3 run with the final design): 22 of 24 pairs passed. Cost by price table was $9.76. In the five non-control tasks, `run_js` was used in: astra 5, luna 5, opus 3, sonnet 3 of the tasks. The two Claude models continued to write shell programs (such as heredocs) even after explanation changes.
- The 72-run repeat (4 models × 6 tasks × 3) finished with no aborted runs. The results are in the next section.

#### Stage 2: comparison with `run_js` disabled

- The plan had been to decide on Stage 2 after seeing Stage 1's cost. The user chose to run it.
- The same tasks, models, and repeats were run with `run_js` disabled (72 runs). Without this comparison, Stage 1 cannot show whether turns and tokens fell.
- The 2026-10-22 measurements were from before several shell and edit changes, so they were not used as a comparison.

#### Results of the evaluation

Conditions: implementation at the commit of the r4 runs, v3 tasks, four models (luna+fast, astra, opus, sonnet), effort high, three repeats each, 72 runs per side (ON with `run_js`, OFF without).

| Metric (ON / OFF ratio) | ON | OFF | ratio |
|---|---|---|---|
| Requests | 1,196 | 1,104 | 1.08 |
| Cost (price table) | $28.41 | $24.80 | 1.15 |
| Time | 9,836 s | 9,028 s | 1.09 |
| New input (input − cache read) | 2.29 M | 2.28 M | 1.01 |
| Output tokens | 517,549 | 456,830 | 1.13 |
| Top-level tool calls | 1,315 | 1,242 | 1.06 |
| Shell commands | 657 | 791 | 0.83 |
| Programmatic shell structures | 130 | 255 | 0.51 |
| Shell scripts (inline interpreters) | 66 | 183 | 0.36 |
| Shell commands over 500 characters | 49 | 135 | 0.36 |
| Chained build commands | 60 | 52 | 1.15 |
| Check command passes | 67 / 72 | 69 / 72 | — |

- Quality: the difference in passes is two luna runs, not significant.
- By model: astra's programmatic structures dropped to 0.05 of the OFF level, but its cost rose 1.25 times, accounting for most of the increase. luna's scripts dropped (34 to 9), yet its requests and time got worse in t1 and t2. The Claude models moved only partly. Cost ratios were 1.02 to 1.06.
- By task (request ratio): t1 investigation 1.27 (cost 1.19, notably luna); t2 aggregation 1.13 (0.92 to 0.96 except luna); t3 rename 1.10 (opus 1.51); t4 build 1.04 (cost 1.25, astra 1.59). The control t5 and t6 showed no difference.
- Variance: of 24 model-task pairs, only two had non-overlapping request ranges (luna t1 and opus t3), and both had more requests with ON. No pair showed ON clearly lower. Within-condition variance was about 1.4 in median max/min ratio, so differences within ±15% cannot be distinguished.
- Fixed cost: the definition adds about +2.25K input tokens per first request for Claude, and about +1.4K for GPT, on every request.
- Use: 228 `run_js` calls, median code length 836 characters, p90 4,274. Some judged the opaque part moved into JS. Sub-calls are recorded one by one (8,038 in total), visible in the GUI card, so progress visibility improved.
- ON-only side effects: four reminders, two cut-offs, and four cargo calls inside `run_js` (no runaway).
- Total observed cost across all rounds was about $82 at the price table. Real billing is against subscription quotas.

Judgment:
- The aim of improving turn and token efficiency is **not supported**. Requests, cost, and time were higher with ON, and new input was about equal.
- It **clearly reduced shell script-style execution** (heredocs, inline scripts, long commands), especially with GPT models. No quality difference was observed.
- The default-on condition below requires that requests do not increase. That is not met, so the default **stays off**.

#### Conditions for enabling by default

- All of these must hold, judged on the Stage 2 comparison. Until then the default stays off:
  - quality (check commands and grading) does not drop;
  - over the task set, prompt tokens per task fall by at least 10%;
  - requests do not increase;
  - on tasks where `run_js` should not help, the added tokens stay within the fixed-cost range.
- **After enabling:** keep checking real threads with the same metrics (calls per turn, read runs, tokens per task, `run_js` use rate, one-liner complexity). If the effect fades or the fixed cost exceeds the gain, revise the explanation or the default.

## Alternatives considered

- **An external JS runtime resident process (Bun, Node, or Deno), as in oh-my-pi and senpi.** Rejected. Their file, process, and network APIs bypass tool permissions, path boundaries, and review. Even inside bwrap, it would differ from the shell only by being able to call tools, and it adds a runtime dependency.
- **QuickJS inside the evorch process.** Rejected. Simpler and faster, but an engine bug would reach outside the sandbox.
- **V8 (deno_core).** Rejected. Build time and binary size outweigh the benefits. Revisit if performance is needed.
- **boa (a pure-Rust JS engine).** Second choice. Better memory safety, but behind QuickJS in performance and maturity. When it runs in a separate process, the memory-safety difference is small.
- **A Python environment.** Rejected. Keep one language that users can read easily.
- **Provider-hosted execution (for example Claude API programmatic tool calling).** Rejected. Works only with one provider, and code would run outside evorch's sandbox and records.
- **Only encouraging parallel tool calls.** Kept as a complement. About 83% of turns use one call, so the potential is real. But aggregation and filtering in the middle cannot be done without intermediate results entering the context.

## Consequences

- Merging read runs and keeping intermediate results out of the context is expected to reduce requests and tokens. The evaluation found this did not hold in practice, so the expected effect is not claimed.
- When shell-script work moves into `run_js`, file writes go through `edit`/`write`. Diffs and post-edit hooks apply, and GUI shows what the code did.
- The `rquickjs` dependency (with C code) is added. The JS-worker mode and its stdio protocol need upkeep.
- `ToolStarted` and `ToolCompleted` gain an optional `parent_call_id`. Readers (storage projections, GUI, tracing, the replay recorder) must handle sub-calls.
- Operations needing approval cannot be done from code. Work needing elevated permission uses ordinary tool calls.
- Whether models can use `run_js` well varies by model family, so Stage 1 observed both Codex and Claude models.
- Evaluation uses the user's subscription quota, so evaluation runs reduce quota for normal work.
- The explanation is longer than other tools', and adds a fixed 600 to 800 tokens to each request. The evaluation measured this against the effect.
- Result normalisation for code is a per-tool conversion that must be maintained. When a tool's output shape changes, its conversion changes too.

## Open questions

- Whether to add a stateful cell (values kept across calls within a run) in the second stage. If so, how to tell the model that state is lost on stop, resume, or compaction.
- Whether to allow delegation (spawning and waiting for sub-agents) from code. Its boundary with ADR 0002 and ADR 0022 needs review.
- Whether to expose MCP tools as `tools.*`.
- Whether to add network tools such as `web_fetch` to the code-call list.
- Whether `evorch inspect` should provide the same aggregation as this ADR's measurements (counts per tool, read runs, scripts in shell). The measurements here aggregated the store directly.
- The values of the time, memory, and call-count limits.
- The worker sandbox's behaviour on FHS or usr-merge layouts. Only NixOS was tested.
- How to count one-liner complexity. Counting separators alone would include quoted symbols and pipelines that form one operation. The "programmatic structure" measure is the main indicator, and was checked in evaluation. It counts heredoc and inline interpreter bodies, file iteration with `for`, `while`, or `xargs`, text processing of three or more stages, and `sed -i` on several files. Heredocs that only write a file are excluded. Chained build counts are a separate indicator.
- Re-evaluation on tasks with large-scale traversal or bulk edits, which `run_js` is meant for. The v3 tasks may not be large enough to show the effect.
- Whether to make it default on. Held.
- Position: whether to keep the default off and frame the benefit as replacing scripted shell use and making progress visible.
- Whether the fixed cost of the definition (1.4 to 2.3K tokens per request) can be reduced.
- A specific investigation of why luna got worse on t1 and t2.
