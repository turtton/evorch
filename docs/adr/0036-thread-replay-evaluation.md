# ADR 0036: Evaluate agent configurations by replaying threads and judging with an LLM

Status: Accepted

The evaluation mechanism, Evaluator role, isolated replay, simulated user, and LLM judgments are implemented. The legacy `evorch benchmark` command and its documentation remain, so section 11.6 is incomplete.

## Context

We want to compare agent configurations (the model chain, prompt preset, and generation settings for each role) on real work. The two existing mechanisms do not fit:

- **Arena** runs combinations of settings against synthetic tasks defined in a spec. No production path writes its evaluation traces, and it has no reachable GUI entry.
- **`evorch benchmark`** replays one recorded leaf delegation from a hand-made fixture. Fixtures cannot use real threads. Only the model can be swapped, not the prompt preset or other settings. It assumes a snapshot of the working tree at recording time, and cannot measure effects on later review or rework. Its recording and replay branches are spread across the agent loop, compose, model, and tool boundaries.
- ADR 0031 removed the per-tool-call workspace snapshot and lock, because the shell waited on that lock indefinitely. **An equivalent lock is not reintroduced for evaluation.**

People do not compare results by eye. Relative comparison and process analysis are left to an LLM.

Evaluation is not a regular job. It starts when someone notices, during normal development, that an agent behaved oddly in a thread and consults about it. Such consultations are infrequent, so a few to a few dozen threads are enough as material. The threads of interest have already finished by then, and their starting state cannot be recovered afterwards. So the starting state must be recorded in advance.

## Decision

Use a past thread as material. Replay the whole thread from its recorded starting state, under a baseline and a candidate configuration with the same conditions. An LLM makes pairwise comparisons and analyses the process. The entry point is a consultation with an Evaluator role inside evorch. Arena and `evorch benchmark` are replaced by this mechanism and removed.

### 1. Evaluation starts with a consultation with the Evaluator role

- An **Evaluator** role is added. The Orchestrator delegates consultations about agent behaviour or configuration to it.
- Under ADR 0002, the Evaluator has evaluation tools and read access only. It has no write, edit, shell, delegate, or web tools. It talks to the user through the common user-question operation, and is bound in configuration like other roles.
- Its tools are: list threads with recorded starting state; inspect a thread (the user-visible conversation, a bounded event summary, the metrics of section 8, the delegation tree, rejected approvals, errors); save a thread as a sample with a problem description and a focus role; start an evaluation; read the report; apply a configuration.
  - Typed read-only inspection replaces shell reads of the host database. Shell reads required sandbox escalation, which was the cause of many approval requests (section 4).
  - **Starting an evaluation needs no approval.** The Evaluator states the expected cost in conversation, from the original thread's cost repriced by section 8, multiplied by the number of runs.
  - **Applying a configuration needs the user's approval**, shown as a configuration difference. It writes only through the existing settings save, and only the `agents` and `routing` sections and the matching `role_profiles` section.
- A typical consultation: the user raises a behaviour; the Evaluator investigates and proposes a hypothesis and candidate roles; the thread is fixed as a sample and a candidate overlay is made; the evaluation starts and the cost is explained; the report is summarised and the user decides whether to adopt.
- Evaluations run as separate processes of the CLI, in the background, one process per thread, grouped together. They stop when the GUI process exits. Completion is notified **once per group** to the nearest live interactive run in the caller's lineage. If no run can receive it, it is shown as a GUI diagnostic. The notification is internal and carries no user authority.

### 2. Record the starting state of a thread

- Immediately before the first root run of a **newly started** thread, the project's git state is read **once**: the `HEAD` commit, the uncommitted diff, and the untracked files (ignored files excluded). The recording ends before the run starts, so it captures the state before the agent changes the tree. A time limit applies to git reads. Exceeding it marks the thread as not replayable, and the run starts anyway.
- There is no per-tool-call recording and no lock. These are read-only git calls, so ADR 0031's waiting problem does not arise.
- The record is not stored, and the thread is marked **not replayable**, with a reason, when: the diff and untracked files exceed 8 MiB; SecretGuard finds secrets in them; the project is not under git; or recording fails. A truncated state is never replayed.
- Records are deleted after 14 days. Records of sampled threads are kept regardless.
- Out of scope for the first version: threads started from another thread's history (fork or rewind), threads created by escalation to the Orchestrator, and threads created before this recording existed.

### 3. Replay in an isolated location

- Each execution uses a runner-owned repository. Only the recorded commit is fetched from the user's repository and checked out, and the diff and untracked files are restored.
  - **`git clone` is not used.** A clone brings in branches, tags, and objects made after the recording, and the replaying agent could notice later work. A fetch of the recorded commit and its ancestors does not.
  - **`--shared`, alternates, and hardlinks are not used.** The replay's objects must not depend on the user's `.git`, so the user's garbage collection cannot break it.
  - The replay's `origin` is a local bare repository owned by the runner, so `git pull` and `git push` work without network access. A thread whose `HEAD` was detached stays detached.
  - The user's checkout and `.git` are never written to.
  - Threads that depend on the project's absolute path are noted in the procedure. Reproducing the same absolute path is not guaranteed.
- A replay uses its own storage and event bus. The user's database and sidebar state are read-only material.
- Directories allowed by ADR 0032 are not mounted. A report states when a thread depended on them.

### 4. Block side effects, and provide the environment the work needs

Automatic rejection of approvals alone would stop normal work. In the database at the time (2026-10-19), all 51 approval requests were shell sandbox escalations: GitHub access; reads of the host's evorch database and settings; test output directories outside the sandbox; and signed commits. Instead of granting these by escalation, the replay environment provides what it needs.

- Shell runs in its own network namespace. Sandbox escalation is off. Commit signing is disabled in the clone.
- Cargo runs offline, with the registry cache mounted read-only. Work that needs a new dependency fails, and the report says so.
- Both runs of a comparison get the same pre-populated build cache, so neither is favoured.
- Of the web tools, only `web_search` and `web_fetch` are allowed. A runner-only setting sends `web_fetch` to per-URL review. Browser tools that operate pages are disabled.
- Approvals that the environment cannot serve (for example `gh`, the GitHub API, or host file reads) are refused automatically. The agent is told that the environment is evaluation-only. Refused requests are counted in the report.
- Threads that depend on external state are identified from the original thread's approved escalations and marked "external dependency". Refused approvals, failed web tools, and network-looking shell errors in a replay are flagged as suspected external dependency.
- Only provider traffic and the web tools leave the sandbox.

### 5. An LLM plays the user

- The original user's messages and `ask_user` answers are rebuilt as a time series from the review evidence, and given to a simulated user.
- When the root run waits or an `ask_user` is pending, the simulated user answers, sends a further instruction, or ends the session. It sees only the user-visible conversation, not tool logs.
- It conveys the original user's intent and constraints only, and does not supply solutions the original user did not give. It ends when the original request is met, or judged unmeetable.
- Threads using a thread goal (ADR 0028) are out of scope for the first version.

### 6. Compare a baseline and a candidate

- The original thread's configuration at the time is not stored, so the original result is **not a baseline**. It is reference material for the simulated user and the judge only.
- The baseline is the **current** configuration. The candidate is the baseline with an overlay on role bindings (`models`, `preset`, `generation`) and `role_profile`. The tool set of each role is fixed by ADR 0002, so it is not a target.
- Each configuration has budgets for turns, tokens, tool calls, and elapsed time. A run over budget is recorded as **incomplete** and still judged.
- Single runs are noisy, so repeats are specified. Defaults: 2 runs per configuration for a consultation sample, and 1 run per configuration for a regression sample.

### 7. The LLM judges

After each run, the following are collected: the diff from start to end; the user-visible conversation; event-derived metrics (cost, token breakdown, cache hit rate, tool-call counts, errors and retries, delegation tree, rejected approvals, elapsed time); and, if given, verification command results. Verification runs under the same network isolation, with a timeout that counts as failure, and stores the exit code and bounded output tails. The simulated user's and judge's own requests are excluded from run metrics and shown as evaluation overhead.

Two judgments are made:

- **Pairwise comparison.** Baseline and candidate are paired by repeat index. For each criterion (requirement satisfaction, correctness, respect for scope, efficiency), the judge answers A, B, or tie, with reasons. A sample's problem description is judged as a separate criterion, if one exists. **Presentation order is swapped and both results are kept.** A criterion whose two orders disagree is a tie. Incomplete and failed runs are judged with their state stated. Judgments are stored by pair and order, and re-reporting does not re-judge unless asked.
- **Process analysis.** Each run gets a bounded, time-ordered event summary, not raw logs. The judge analyses where time and tokens went, detours and duplicate calls, the validity of delegation, and the behaviour of the replaced role.

### 8. Compare cost in money, not token counts

The `usage_requests.cost_usd` value recorded at the time is **not used**. In the database at the time, 69.7% of successful requests had `NULL` there, and subscription providers have no price or a zero plan price.
So costs are repriced at evaluation time.

- Each request's tokens are kept by input (uncached), cache read, cache write, and output. One pricing table at evaluation time is applied to both baseline and candidate. The table comes from models.dev and from settings overrides. Its fetch time is recorded in the report.
- Fast-mode and input-size tiered pricing are applied per request, using the service tier recorded with usage.
- Models models.dev cannot resolve get a manual price in settings, marked `metadata_source = "manual"`.
- **Subscription providers** get an **API-equivalent cost** from the public price of the matching API model, and the report says so. A zero plan price is never used. If all known prices are zero, the request is unpriceable.
- If any request cannot be priced, the comparison is **cost incomplete**, with the models listed. It is never treated as zero.
- Two runs with the same model and the same prompt prefix would share the provider's prompt cache, making the later one cheaper. Each run's system prompt therefore starts with a run-specific identifier, which stops cross-run cache sharing. Cache within a run is unaffected.

### 9. Judge model configuration

The judge and simulated-user models are set in evaluation settings. If the judge is in the same model family as a compared model, the report warns of self-preference. If the judge is unset, the Orchestrator's binding is used, and the report records that. Family is the first word of the models.dev family (or the model name without the provider prefix).

Results from several threads are shown **side by side per thread** (wins, losses, ties, and cost). They are not converted into an overall ranking.

### 10. Entry points

- The usual entry is the consultation with the Evaluator (section 1).
- Underneath, runs and reports are a CLI, which the Evaluator starts as a separate process. Each output directory keeps the run's database, diff, conversation, metrics, and judgments, and can be inspected with the normal inspect tool. Reports are written per directory, and a multi-directory report prints a per-thread comparison table.
- **The first version adds no new GUI panel.** Applying a configuration uses the existing approval card. Completion is a conversation notification and a diagnostic. The Evaluator reads progress and reports through its report tool.

### 11. Replacement and removal (ordered steps)

1. Remove arena (done in #272): its crate, GUI panel, the evaluation storage API, and its acceptance doc. The `eval_trace` API goes; existing rows stay as unread history. The old panel kind still deserialises, and its tab is removed on load, so old layouts load.
2. Record the starting state of threads (section 2).
3. Implement isolated replay and the simulated user as the `eval run` CLI (sections 3 to 6).
4. Implement judging, costing, and reports (sections 7 to 10).
5. Implement the Evaluator role, its tools, and the completion notification (section 1).
6. Remove `evorch benchmark` and its branches, snapshot store, and docs. Do this only after replay works.

## Compatibility

- Storage migrations are added for the starting-state records and the samples with their problem descriptions. No migration is added for the removal of the `eval_trace` API.
- The `oracle` alias that ADR 0035 kept for arena's attribution loses its last reader and goes with the API.
- Configuration gets an evaluation section (simulated-user and judge bindings, default budgets) and an Evaluator role binding. Existing sections do not change.
- The Evaluator is added to the role list of ADR 0002. Other roles' tool sets do not change.

## Validation and limits

Tests use a mock provider and a scripted model. They cover recording, replay fidelity, isolation, the simulated user, budgets, judgment aggregation under swapped order, repricing, and the Evaluator's tools. The full list is not kept here.

A real-provider evaluation is run by the user locally.

This is **not an exact reproduction** of the original thread:
- Model variance, provider caching, and differences in the simulated user's replies change results even for the same configuration.
- Work that depends on network access, allowed directories, or goals cannot be evaluated correctly in the first version.
- LLM judgment keeps position bias and self-preference. Swapping order and warnings reduce them but cannot remove them.
- One thread's result is not a general ranking of models. A configuration is also compared on regression samples before adoption.
- One run costs at least two runs' worth of provider fees. With repeats, one consultation can cost several times the original thread.

## Addendum (2026-11-28): evaluating tool descriptions and prompts from real failures

### Context

We want to compare, per model, the accuracy and context size of tool descriptions and prompts, using samples built from real failures. The evaluation above is extended for this, without a separate framework, case database, or scheduler. Each sample is still one thread, replayed with the existing mechanism. The procedure is in `evals/tool-optimization-runbook.md`. This addendum takes precedence over sections 6, 7, 8, and 1 where they conflict.

### 1. Mechanical checks and provenance

- A sample has a kind: `failure` (a real failure, the default) or `regression` (a thread that succeeded, to confirm a change does not break it). It records the source runs and events that observed the problem. Those are evidence references, not conditions the replay must match.
- Checks are typed, with no expression language. There are three kinds: bounds on successful calls of a tool, a bound on a tool's errors, and a bound on diagnostic occurrences. Each check has a scope (whole delegation tree, or a role set) and a call scope (direct calls, or including calls made inside `run_js`). No new role or category taxonomy is introduced.
- Limits are applied with rejection, not truncation.
- Checks are optional. A sample without checks, and a run without a sample, keep working, and the report says "no mechanical judgment".
- Save-time validation uses the recorded thread, without calling a provider. A failure sample with checks must have at least one failing check. A regression sample must have all checks passing on a complete record.
  - Failing on the original record does not prove recurrence on replay. Recurrence rates can only be measured with paid baseline repetitions.
- One shared event-judging function returns `pass`, `fail`, or `indeterminate`, with reasons and evidence. Missing records, read truncation, absent target roles, and unterminated calls are detected. **A pass is never issued from unobserved data.** Check results and replay validity are reported separately. An incomplete replay is not a quality pass.
- A checks-only re-judgment reads recorded evidence only. It uses no judge, simulator, verification command, or provider, and does not rewrite the manifest. Old evaluations without a fixed sample are labelled "post-hoc analysis".
- The sample is fixed in the manifest at start. Later edits to the sample do not change past manifests.

### 2. Composition and target of the overlay

- The configuration has four layers: baseline is user settings plus project settings plus **common**; candidate is baseline plus the candidate overlay.
  - The project layer may only select `role_profile`. The replay configuration is rebuilt from the reproduced project settings.
  - **Common** applies to both groups and is limited to agents, routing, and role profiles. It fixes the models both groups use, and is not part of the comparison.
  - **The candidate cannot change** evaluation, tool, or comment-checker settings. The simulator, judge, and budget are shared by both groups.
- The candidate may change **per-model tool descriptions**, keyed by provider profile and the exact model slug the provider receives.
  - Only top-level descriptions of fixed built-in tools owned by the build can be changed. Tool names, argument schemas, order, permissions, visibility, and implementations cannot. The generated `run_js` description, dynamic team tools, MCP tools, and external host tools are refused.
  - Size limits apply (a description of at most 8 KiB, a model of at most 64 tools, a stored snapshot of at most 128 KiB). Excess and secrets are refused.
- For prompt comparison, only the role binding's appendix preset is used. Baseline and candidate get differently named presets, with their content hashes fixed at start. Family presets come from a shared per-family directory, so an overlay cannot replace them. Replacing the full system text for each model is out of scope.
- The manifest records `changes`: the bindings that changed, the tool descriptions (profile, model slug, tool name, hashes), and the roles the change may reach. A description-only candidate is not disguised as a fictitious model swap.
- Before any provider call, these are refused: a candidate that changes nothing; a description for a non-built-in tool; a candidate that changes both a role's model settings and a description; a description that reaches no role or no wire.
- The manifest pins the hashes of the sample, common, candidate, settings, and presets, the build, and the configured models. Each run records the models it actually used, and the description snapshot it fixed, as observed data. The runner refuses to run if the thread digest differs from the one approved at start, and checks again before each replay.

### 3. Mechanical checks are primary; the LLM judge is supplementary

- Quality judgment relies mainly on deterministic checks and the existing verification command. The LLM judge is a supplement for semantic quality. **A regression in mechanical checks is never offset by average scores or cost savings.**
- The judge sees the actual `changes`. Payloads use A/B positions, so after swapping, the judge cannot tell which is the baseline.
- Both orders are kept. "Tie in both orders" and "tie from order disagreement" are distinguished. Prompt and payload versions are part of the judge-cache identity.
- The self-preference warning is based on `changes`, and includes a model whose description changed.
- The report separates initial context (an estimate from bytes divided by 4, not measured tokens), first-request usage, cumulative usage, quality, effective difference, cost, and validity. Costs with missing usage or price are `unknown`, not zero.
- The following are **pending**, and count neither as success nor as regression: the description was not used; the run fell back to another model; the replay record is missing or incomplete; checks are undetermined; the judge orders disagreed; the judge failed; preflight refused.
- Adoption is a human decision. Both passing counts as maintained correct behaviour, not as an improvement. An adopted configuration is applied as user settings and takes effect in new runs.

### 4. Per-model descriptions are fixed at run start, and create no cache boundary

- When a run starts, the description is chosen once, for the candidate the routing selected, and is not changed during the run. The run does not follow model switches. The choice is stored as a snapshot with the run's context before the first provider request. If saving fails, the run does not proceed.
- Restore and fork use the stored snapshot, and do not re-choose from current settings. An old record without a snapshot restores as "no override". A corrupt snapshot refuses restoration.
- A child run chooses by its own model and settings, and does not inherit the parent's map. The starting family is also fixed.
- The override is applied in one pure step shared by the live loop, preview, restore, and planned handoff. It runs before role visibility filtering and before the harness's own hints or family additions, which an override cannot remove.
- No re-selection or applier is added to model switching or to the send step. History, sent ToolResults, cache affinity, System, model, and settings are not rewritten for a description.
- **So a description override creates no new cache boundary**, and neither does a settings edit. Existing boundaries (model switch, compaction, tools-only restart after a build update) keep their handling.
- If a build update removes the target tool, the stored override is not applied, and a diagnostic is kept. The snapshot is not rewritten, and the description is not reassigned to another name. A new run refuses if its settings name an unknown tool.
- Benchmark recording and replay refuse, before any provider call, whenever an override applies.
- The AGENTS.md cache gate is not changed. Cache end-to-end tests cover the normal turn and every boundary listed in the cache contract, and check prefix reuse on the turn after each boundary (#836).

### 5. Cost and limits of stopping

- Evaluation cost comes from the pricing table (section 8) and measured usage. Missing usage or price gives "unknown".
- `eval_start` reports, in conversation: the number of pairs, the agent model, the budgets, the amount at the highest known unit price (per replay and in total), the separate simulator and judge budget, and the stop conditions.
  - **This amount is not a strict dollar cap.** Budgets are checked after a request completes, so in-flight requests and concurrent child runs can exceed them. The unit price is the highest, not a typical payment. The simulator and judge are not included. If a price is unknown, the amount is unknown.
  - No new dollar-budget mechanism is created. A strict dollar cap needs a provider-side enforced limit, and no paid run happens without one being confirmed.
- The only stop control is the existing per-replay budget across the delegation tree (tokens, tool calls, user turns, elapsed time). An over-budget replay is recorded as incomplete, and no new replay starts after a stop is requested. The watchdog and cost-limit options of the `run_js` harness do not exist in thread replay.
- A measured reference from the fixed-task harness (not a prediction for thread replay): 72 runs cost $28.407 (about $0.39 per run). One runaway run used 487 requests and about $12.6.
- Starting `eval_start` needs no approval. A paid run from the CLI needs the user's approval each time, after the cost is shown. Approval of this ADR and its plan does not include a paid pilot.

### 6. Conditions for "applied", and known limits

A description override counts as **applied** only when all four hold; if any cannot be confirmed, it is not counted.

1. The run's snapshot selected the (profile, model slug) in `changes`, and the tool is in it.
2. The tool is in the run's own recorded tool list.
3. Every request of that role was answered by the (profile, model) the run fixed, checked in the usage ledger for both groups. A role not fixed to one known model cannot be separated from a fallback, so it is pending.
4. The description reaches that model's wire, by the same function as preflight.

Known limits:
- Models without tool calling receive no tools. The evaluation assumes the router picks tool-calling models, and does not check it.
- **`apply_patch`'s description cannot be confirmed.** On the Responses wire the description is replaced by a fixed sentence, and other wires are unchecked. So `apply_patch` is never counted, and an override of its description alone is refused.
- Condition 3 is judged per role. If a role's model is not uniquely determined, the result is pending even if the description was used.
- Edit-interface narrowing sends `edit`/`write` only to some models and `apply_patch` only to others. A description for a tool not sent to a model fails condition 4.
- At the time of this addendum, the real recurrence rate and the real provider cost were **not confirmed**.

### 7. What this addendum does not change

- No separate framework, case database, scheduler, arbitrary-script checks, general judging language, or automatic optimisation is created.
- Role and category redesign is out of scope and not prevented.
- Replacing the full per-model system text, and changing descriptions inside argument schemas, are not included.
- The AGENTS.md cache gate and compatibility policy are not changed.

## Addendum: comparing model instruction presets

In addition to the common appendix, a chain entry's `preset` and a binding's family presets can be compared in an overlay. The reference text, including spare candidates and the final Reviewer's entry, is part of the pin digest. A difference that only changes a preset reference is not a model-setting difference. This `preset` is distinct from the provider's output-setting `preset`.

The text is fixed at run start and re-selected only at the existing role-chain boundary (addendum to ADR 0030). When a checkpoint is replayed on an explicit model, the saved System is used as is. Tool descriptions and per-family tool additions still follow the run-start values.
