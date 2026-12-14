# module-fix trial: operating procedure

Status: trial procedure for PR #1712 (the `module-fix` Worker category, merged in `cd0795c9`).
The trial has not started until the ledger header's start instant is filled.

This file is the procedure for the real-issue trial of the Worker category `module-fix`
(`claude-haiku` route, `claude-haiku-5-5`, effort medium, single entry). The ledger is
[`trial-log.md`](trial-log.md); the effective binding is in the user's top-level
`config.toml` with no role profile selected. Its route candidates are `claude-work` and
`claude-personal`, both explicitly configured for the native backend. The category has no
`review_models` override and inherits `worker.review_models` (`gpt-sol`, high); the
category-less Worker comparison uses `claude-sonnet`, high. Section numbers in "Plan §n" refer to the approved plan for the category
(§1 routing condition, §2 delegation contract, §3 hand-off after a failure, §4 break-even,
§5 trial and continuation).

The trial answers one question: **on real evorch issues, does routing a settled
single-module fix to Haiku `module-fix` lower the full cost per accepted fix compared with
giving the same kind of fix directly to a category-less Sonnet Worker, without lowering the
final acceptance rate?** It does not rank models in general; 20 cases is an operating
decision, not a statistical proof.

## What this is not

- No automatic assignment code, no new service, no duplicate review, no extra eval. The
  ledger has one row per case; everything else is read from the existing issue/PR records
  and `evorch inspect`.
- No new role, no other category, no GLM. `quick` and the category-less Worker keep their
  current models. Plan/plan-review, Final review (max 3 rounds), the C1 added Reviewer and
  the Advisor rules (`AGENTS.md`, "Current role boundary") are unchanged.
- No rollback to an older build is planned.

## 1. Start conditions

All of these before the first registration:

1. PR #1712 is merged and the build containing it is installed.
2. The effective user config has `role_profile` unselected and the top-level
   `agents.worker.categories.module-fix` binding set to the `claude-haiku` route at effort
   medium. There is no separate trial role profile. The category is public in **every**
   profile's schema, so the binding does not by itself restrict who can pick it: the
   restriction is the lead's operating rule in Section 3 (Plan §1, M1).
3. The **intake owner** (one named person; the same person registers and assigns for the
   whole trial) fills the ledger header: start instant, intake deadline, build identity,
   active config description, and the **expected** route/effort values (Section 7). The H
   route, model, effort and native backend are fixed before intake; for S, fix the known
   `claude-sonnet` route and `high` effort, then establish the actual backend and
   `provider`/`profile`/`model` from the first S run. Do not infer those S values.
4. Intake deadline = **start instant + 42 days (a UTC date-time, exclusive)**, or **Seq 20**,
   whichever comes first. Registration and new assignment are allowed only strictly before
   the deadline instant; a candidate on the deadline date but at or after the instant is not
   registered. It is never extended automatically. A case already registered keeps its
   assignment: delegating it after the deadline is the execution of a fixed assignment, not a
   new assignment.

## 2. Which issues may be registered (Plan §1)

Register only an issue that, **before implementation**, the lead can write down all three of
the following for, each backed by an existing spec, a failure example or an approved plan:

1. what must be fixed for acceptance;
2. what must not break;
3. the one responsibility (one module and its direct tests) the fix should stay inside.

Not registered (and not routed to `module-fix`): work that newly decides public API,
persistence format, permission boundary or concurrency semantics; work whose pass/fail is
only visible in an environment we cannot reproduce and with no substitute evidence; and
"looks short" or "want it cheap" as the only reason. Fixes whose change site and checks are
already fixed stay `quick`; unsettled causes stay `focused`; cross-boundary surface hunts stay
`wide`. Those never enter the ledger.

Eligibility is judged **before** the arm is known, so the judgment cannot be tilted by the
arm.

## 3. Registration and alternation (single intake owner, single ledger)

Per issue, the intake owner does these steps in one edit of `trial-log.md`:

1. **Duplicate check.** Search the ledger for the issue number (and its PR). One issue is one
   row for the whole trial, including reopened or split work; a second registration of the
   same issue is forbidden. Follow-up issues found during a case are new candidates and are
   registered only through this procedure.
2. **Window check.** Intake must be open: now (UTC) is strictly before the intake deadline
   instant and the last Seq < 20. Seq 20 is the last case whose group is fixed during intake.
3. **Seq.** Append the next number (no gaps, no reuse; rows are never deleted).
4. **Arm = by Seq parity.** Odd Seq = **H** (Haiku `module-fix` group), even Seq = **S**
   (direct category-less Sonnet group). Deriving the arm from Seq, not from "the previous
   arm", removes order drift after aborted or skipped rows: a row keeps its arm even if the
   case is aborted.
5. **Write the registration fields** (UTC date-time, issue, arm, basis for Section 2)
   **before** the delegation exists. A case delegated without a ledger row is a **deviation**:
   report it to the lead and note it in the header. It is **not** backfilled into the trial
   (that would let the arm be chosen after the fact) and is not mixed with the registered
   cases.
6. **Row 20.** Registering Seq 20 gives it its arm in the same edit and closes intake. Check
   the header: rows 1–20 must read H,S,H,S,… ending in S, i.e. 10 + 10. If intake closes at
   the deadline instant before Seq 20, write the closing line in the header (instant, last
   Seq) in the same edit that notices it.

The lead then delegates by arm:

- **H:** `delegate` Worker with category `module-fix` (Plan §2 contract below).
- **S:** `delegate` Worker with no category (Sonnet via the Worker base binding).

**Selection rule (Plan §1, M1; a lead operating rule).** `module-fix` is chosen only for a
case using the approved trial config **and** registered during intake **and** assigned
to the H group. Technical fit alone is never a reason to choose it. S-group cases,
unregistered issues and non-trial runs are routed as before (`quick` / `focused` / `wide` /
category-less). After intake closes or the trial is stopped, no new assignment to
`module-fix` is made. Because the category is visible in every profile, an accidental
`module-fix` delegation outside the trial would apply the configured category overlay; it is
not a trial case, is not in the ledger, and is reported to the lead as a protocol slip.

The same issue is never implemented twice (no shadow run in the other arm). Reviewer
standards and the opposing-Reviewer chain are the same in both arms (Section 5). A case
that turns out harder than registered **stays in the ledger**.

## 4. Delegation contract (Plan §2)

An ordinary `delegate.prompt` with four items; no separate form:

1. **Purpose and basis** for the expected behavior, with observed facts and the requester's
   guesses kept apart.
2. **Boundary**: owning module, related tests, external contracts to keep, out of scope.
   Permissions are stated with their origin as usual; the category carries none.
3. **Acceptance**: behavior to fix and old behavior to keep, as inputs and observable
   results; check same-meaning entry points and re-run paths. No fixed procedure or answer.
4. **Hand-off** the Worker returns: changed places, actual result per acceptance condition,
   the added/extended regression test that distinguishes the failure **and the grounds that
   its expected values match the spec or a known example (not only that it is green)**,
   existing-test results, unverified items.

Return-to-lead points: another module needs an implementation change, a spec choice or a
new permission is needed → stop and return before widening. An environment-blocked check is
reported as "unverified", never "done", and the same denied/identical build is not repeated.

## 5. After a failure (Plan §3), and review rules

| When | Action |
|---|---|
| Before Final review | Missing evidence or an identified local fix: **one** follow-up to the same Haiku Worker. A missed path, a misread completion condition, a boundary overrun or a repeat of the same defect: no more follow-ups; hand off to a **new category-less Sonnet Worker** with the original diff, reproduction, failed conditions and unverified points. That new Worker is the R1 primary (`review_of`). |
| After R1 fails | Same Worker if the fix is identified and no follow-up was used; otherwise a category-less Worker fixes (writes serialized). The R1 primary Worker and the way the opposing Reviewer is chosen do **not** change; the same Reviewer takes R2. |
| After R2 fails | Advisor consultation before the next fix; R3 follows. R3 failure = not accepted and stop, unless the lead explicitly decides to continue (ADR 0046 §5). |

Model outage or judgment-impossible is **not** a failed round and not a "strike" (Section 6).
In the S arm the same round rules apply with no Haiku step.

Review chain: `review_models` is inherited from the Worker base (or written explicitly with
the same eligible opposing candidates; never different between arms). If no eligible
candidate is configured or the candidates are exhausted, **the case stops** and the stop is
recorded as a chain failure in "Route events"; it is never processed as a quality failure of
the Worker.

## 6. What to record per case (one row)

Column meanings of `trial-log.md`. Fill what exists; write `n/a` (not applicable) or
`MISSING` (should exist but could not be obtained). Never leave a cell silently empty.

| Column | Content |
|---|---|
| Registered | UTC date-time of the registration edit. |
| Seq, Issue, Arm | Section 3. |
| Basis | Accept / must-not-break / one module, and the source (spec, failure example, approved plan; link). |
| PR | PR number(s) or `none`. |
| Actual backend / model / effort | Initial Worker, observed: `protocol` (from `evorch inspect events --run <run-id>`, `RequestStarted`), `provider` / `profile` / `model` (same event, or `usage_requests` via `evorch inspect run`), plus the effort from the profile setting (the request ledger has no effort column, so it is the configured value). `unconfirmed` if the protocol cannot be read. Checked **per case** (Section 7). |
| Route events | Model failure, chain exhaustion (Worker or review chain), any switch to another model, or `none`. Recorded here and **never** as a quality failure. |
| First-pass | `Y` = R1 accepted with no follow-up and no hand-off, judged on the first attempt not disrupted by a route event; `N`; `n/a` if aborted before any valid R1 (not a `Y`, not an `N`; it stays in the registered count used for `p`, Section 9). Recorded for both arms. |
| Disrupted attempts | Number of attempts lost to model failure, chain exhaustion or a model switch (`0` if none). Not counted in first-pass; their cost is in the cost columns. |
| Follow-up / hand-off | `none`, `follow-up (1)` or `hand-off`, and the reason class: missed path / completion misread / boundary overrun / same defect repeated / evidence missing / local fix. |
| Rounds | e.g. `R1 fail (2 must), R2 pass`. |
| Final status | `accepted`, `not accepted`, `aborted` (with reason) or `open`. Aborted cases stay in the totals. |
| Review conditions | C1 yes/no (added Reviewer cost goes in the cost columns and is flagged), Advisor used, Reviewer replaced. Different cost conditions are noted, not removed. |
| Worker runs / Review runs / Other runs | One entry per run: `run-id: API-USD, input/output tokens` (tokens from the same `usage_requests` rows). Other = Advisor, hand-off Worker if listed separately, and lead re-delegation (upper-bound estimate; tokens `est`). |
| API-equivalent total (low / high) | Two sums in USD. **low** = known run costs + the *lower* estimate of lead re-delegation; **high** = known run costs + the *upper* estimate. Equal when there is no estimate. A run with a missing cost is not summed into either (see Cost rules). |
| Billed USD | Amount actually billed that can be attributed to the case, or `not attributable`. API-equivalent and billed are never mixed in one cell. |
| Cost status | `complete` (all runs read, no estimate), `estimated` (all runs read, includes a lead re-delegation range) or `missing` (any run's cost absent or incomplete; the known part is written as `≥ sum`, never as the total). |
| Post-acceptance regressions | Defects found after acceptance and traced to the case, with link; `none yet` until the continuation judgment. |
| Notes | Anything else. |

### Cost rules

- Per run: `evorch inspect run <run-id>`, sum `usage_requests.cost_usd` (API-equivalent)
  and keep the request count. Run-level totals, not a per-case estimate.
- **`null` is missing, not zero.** A failed request is recorded with `cost_usd = null`. If any
  row of a run has a `null` cost, or a row that should exist is absent, the run and the case
  are `missing`; the known partial sum is written only as `≥ sum`. A failed request can
  carry zero token counts together with `cost_usd = null` (the ledger's initial values), so
  zero tokens do **not** make the cost 0. A `null` row is resolved only by a separate record
  of its actual cost; otherwise the run and the case stay `missing`.
- **Lead re-delegation** (the lead's own requests from the failure decision to the dispatch
  of the new/fixing Worker; same rule in both arms) cannot be read per case. Record a
  **range**: a lower and an upper estimate, with the basis (which requests were counted),
  for **both** arms. The case is `estimated` and has a low and a high total.
- **Conservative direction.** The continuation decision must hold on the side unfavourable to
  Haiku: H-arm quantities at their **high** totals and S-arm quantities at their **low**
  totals. If it holds only with point or favourable estimates, the answer is "savings not
  confirmed at the conservative bound" (not continued).
- A case's total includes Worker(s), hand-off Worker, every Reviewer round (and the C1 added
  Reviewer), Advisor, and the lead re-delegation estimate. Aborted and not-accepted cases
  count their cost.
- If any cost in an arm is `missing` (e.g. `evorch inspect` unavailable) and the total cannot
  be fixed, that arm's savings read **"not confirmed"** and **no continuation is decided**
  while it stays so; it counts neither as failure nor as success.
- Billed amounts that cannot be attributed per case are noted once per period in the ledger
  summary and used only as a cross-check; the decision uses API-equivalent. If the two point
  in opposite directions, report it; do not decide on either alone.

## 7. Backend and model check (prerequisite and risk)

The current top-level `module-fix` binding uses route `claude-haiku` at effort `medium`.
Its candidates are `claude-work` and `claude-personal`, both `anthropic-subscription`
providers with `backend = native` explicitly set; the route's model is
`claude-haiku-5-5`. The native subscription transport accepts `medium` for this model:
`crates/providers/src/provider/claude/profile.rs` maps it to `AdaptiveXhigh`, whose
`effort_levels` include `medium`.

This is a fact about the current configuration, not an inference from the provider name.
The pinned Agent SDK's `limits.rs` also includes `claude-haiku-5-5` in `EFFORT_MODELS`,
and derives its supported effort levels from the native table intersected with the SDK's
effort options, so the code can pass `medium` for this model through that backend too.
That does **not** authorize continuing this trial after a backend change: if the selected
provider backend changes to `agent-sdk`, stop new H assignments and return to the lead.
The current category has no `review_models` override, so its review chain inherits the base
`worker.review_models` route `gpt-sol` at effort `high`. The category-less S Worker uses
route `claude-sonnet` at effort `high`.

- Which backend served a request **cannot be told from `usage_requests`**. Use
  the existing `evorch inspect events --run <run-id>`: the `RequestStarted` event carries
  `protocol` (`anthropic-messages` = native, `claude-agent-sdk` = SDK), together with
  `provider`, `profile` and `model`. If a run has no `RequestStarted`, read its end reason
  with `evorch inspect run <run-id>`.
  **No evidence, no "native confirmed"**: if the protocol cannot be read, the case is marked
  backend `unconfirmed` and treated like an unexpected backend below.
- The H expected values (protocol, provider, profile, model) are written in the ledger
  header before intake opens. For S, the expected route and effort are written there; do not
  infer the backend, protocol, provider, profile or model. Establish and record those values
  from the first S case's `RequestStarted` event. Observed values are recorded on the first
  case of each group and on every case (ledger column).
- On the first case in each group, check `RequestStarted.protocol` and `model` to confirm
  the actual backend and model, and record the event values in the ledger. For H, the
  expected model is `claude-haiku-5-5` on the native protocol; for S, record the actual
  model, profile and backend without inferring them from the `claude-sonnet` route. Check
  every H case as well. If an H request used the SDK
  protocol, a different model, or was refused for the effort setting, **stop new assignment
  and return to the lead.** Do not edit the config or add a mechanism from within the trial.
- Model outage, chain exhaustion and switch to another model are recorded in "Route
  events" and kept separate from quality failures (Plan §3: a model failure or an
  undecidable judgment is not counted as a verdict or a strike). A **disrupted attempt is not
  itself a quality verdict**: it is not an N, and first-pass for the case is judged on the
  attempt made after the disruption is resolved. The number of disrupted attempts goes in
  its own ledger column, and their cost stays in the group's total cost. The **case**, however,
  stays in its group (Plan §5/M2) whatever happens to it. If it is aborted with no valid
  attempt its first-pass cell is `n/a`: not an N (not a quality failure), but also not a Y,
  and it stays in the count of registered cases (Section 9, `p`).

## 8. Intake close and the continuation judgment

Two different dates:

- **Intake close** (Section 1.4): no new registration or assignment at or after the
  deadline instant, or after Seq 20.
- **Judgment**: only when **every registered case is finalised** (`accepted`, `not
  accepted` or `aborted`) **and all costs are fixed** (`complete` or `estimated`).
  Cases still `open` at the intake close are worked to a result; they are not excluded, and
  the judgment is never made on the early-finishing cases alone. An aborted case stays in the
  denominator of the group it was first assigned to, and its cost up to the abort is part of
  that group's total cost. A cost that cannot be fixed leaves the savings "not confirmed"
  (Section 6), with no continuation decision. Waiting for registered cases to finish and settle
  is **not** an extension of intake.

If fewer than 10 cases per arm exist at close, the judgment is "not enough cases": neither
success nor failure, no automatic extension. An extension needs an explicit decision by
the lead/user, written in the ledger header with the reason.

## 9. Continuation criteria (Plan §5)

Continue (make permanent / extend the category) only if **all** hold:

1. Each arm has **10** finalised cases.
2. H arm first-pass is **at least 8/10**, where
   **`p` = (number of H cases with first-pass `Y`) ÷ (number of all registered H cases)**.
   An aborted case with first-pass `n/a` is not a `Y` and stays in the denominator (e.g. 8 Y,
   1 N, 1 aborted → `p` = 80%, not 8/9); it is not turned into an N either. A rate over
   the decidable cases only may be shown, as a separate figure, never as `p`.
3. The **break-even updated with measured costs is exceeded**, computed on the side
   unfavourable to Haiku (Section 6): H-arm quantities at their high totals, S-arm at their low.
   - If every H case is first-pass `Y` there is no extra-cost term: compare `H̄ < S̄` (mean
     initial Worker cost; the review rounds are the same in both arms).
   - Otherwise compare per case, counting each extra cost **once per path**:
     `S̄ − H̄ > (1 − p) × Ē`, with H̄ and S̄ the mean initial Worker cost of the H and S
     arms, `p` as above, and Ē the mean extra cost of an H case that was **not** first-pass:
     everything it spent after the first Worker run — follow-up Worker, hand-off Worker,
     extra review rounds (R2, R3), Advisor, and the lead re-delegation estimate on its
     conservative side. R1 is a review round both arms spend, so it is common cost and is not
     in Ē. Nothing is counted twice; if the hand-off Worker's cost cannot be split
     from the rest, use its whole cost once. (Plan §4's example path gives
     Ē = D + S + R; with H=$0.015, S=$0.15, R=$0.30, D=$0.05 this is p* = 73%. Replace with
     measured values; the example path is not assumed.)
   - Absence of an observation is never zero cost: if some H case is not `Y` and its extra
     cost has no measured or reasoned estimate, the result is "break-even not confirmed" and
     no continuation.
4. **Full-process cost per accepted case in H is lower than in S**: for each arm,
   total cost of all its cases (including not accepted and aborted) ÷ number accepted, on the
   unfavourable side (H high vs S low, Section 6). If an arm has zero accepted cases, no unit
   cost is computed; show the total.
5. **Final acceptance rate in H is not lower than in S**, and there is no serious miss or
   post-acceptance regression attributable to H cases.

Otherwise it is not made permanent; report which of cost, mis-routing or quality is the
cause. Insufficient cases or missing cost is not a proof of failure and is not counted as
success. These numbers are guides, not absolute gates (as with the review-split trial).

## 10. Stop conditions

Stop new registration **and** new assignment immediately, **without waiting for the intake
close or for all cases to settle**, and return to the lead with the ledger as is, when any of
these is confirmed:

- a dangerous change outside the boundary, or a serious false completion;
- the `module-fix` provider backend changes to the SDK, a build/config change alters the
  expected route, or a case's actual backend/model is not the expected one (Section 7);
- the lead decides to stop for any other reason.

Cases already in progress are finished or aborted by the lead's decision, and recorded. A
case that is registered but not yet delegated when the trial is stopped is not delegated to
`module-fix` without the lead's decision; it stays in the ledger as registered. At
the intake close nothing needs to be stopped; the judgment of Section 8 follows.

## 11. Plan correspondence

| This file | Plan |
|---|---|
| Section 2, 3 | §1 routing condition and negative conditions; §1 trial selection rule (M1: profile + intake + H group only; lead operating rule); §5 alternation and "no double implementation" |
| Section 4 | §2 delegation contract and stop points |
| Section 5 | §3 follow-up / hand-off / R1 primary unchanged / Advisor |
| Section 6 (cost rules) | §4 (measure total cost ÷ accepted, not the Worker unit price), §5 (cost record, `savings not confirmed`) |
| Section 8, 9 | §4 break-even (with measured values), §5 continuation criteria and no automatic extension; M2 (intake close ≠ judgment date; judgment after all registered cases settle; aborted cases stay in their group) |
| Section 10 | §5 stop / review |
| Section 7 | not in the plan; added from the lead's instruction (SDK migration risk) |
