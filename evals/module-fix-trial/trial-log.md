# module-fix trial ledger

Procedure: [`README.md`](README.md). One row per case; rows are never deleted or
renumbered. Cell conventions: `n/a` = not applicable, `MISSING` = should exist but could not be
obtained, never an empty cell. Costs are API-equivalent USD unless the column says Billed. A
cost with a `null` row or a missing row is `missing` and is written `≥ known sum`, never as a
total (README section 6).

## Header (filled by the intake owner before intake opens)

| Field | Value |
|---|---|
| Intake owner | (name) |
| Intake start instant (UTC date-time) | (YYYY-MM-DDThh:mmZ, the moment registration opens) |
| Intake deadline | start + 42 days (UTC date-time, exclusive) = (YYYY-MM-DDThh:mmZ), or Seq 20, whichever is first |
| Intake closed at / last Seq | (filled when closed; reason: deadline instant or Seq 20) |
| Build identity | (evorch version / commit that contains PR #1712) |
| Trial profile / project(s) | (profile name; project(s) that select it) |
| Expected: native Haiku | `RequestStarted.protocol` = `anthropic-messages`; `provider` / `profile` / `model` = (fill) |
| Expected: native Sonnet | `protocol` = `anthropic-messages`; `provider` / `profile` / `model` = (fill) |
| Expected: SDK (to notice a migration) | `protocol` = `claude-agent-sdk` |
| Observed, first H case | (run id, date, observed protocol/provider/profile/model, match yes/no) |
| Observed, first S case | (same) |
| Deviations | none (cases delegated without a registered row, unexpected backend, etc.; each with date and what the lead was told) |
| Extension decisions | none (an extension needs an explicit lead/user decision and a reason here) |
| Billed amount for the period | (period total, cross-check only; `not attributable` per case) |

## Cases

Arm: odd Seq = H (Haiku `module-fix`), even Seq = S (direct category-less Sonnet). Arm is
fixed at registration and does not change. `p` (README section 9) = rows with H and
first-pass `Y` ÷ all H rows.

| Seq | Registered (UTC date-time) | Issue | Arm | Basis (accept / must-not-break / module; source) | PR | Observed backend: protocol / provider / profile / model / effort (initial Worker; `unconfirmed` if unreadable) | Route events | Disrupted attempts | First-pass (Y/N/n/a) | Follow-up / hand-off (reason class) | Rounds | Final status | Review conditions (C1, Advisor, Reviewer change) | Worker runs (run-id: USD, in/out tokens) | Review runs (run-id: USD, in/out tokens) | Other runs (Advisor; lead re-delegation range low–high with basis) | API-equivalent total, low (USD) | API-equivalent total, high (USD) | Billed (USD) | Cost status (complete / estimated / missing) | Post-acceptance regressions | Notes |
|---:|---|---|---|---|---|---|---|---:|---|---|---|---|---|---|---|---|---:|---:|---:|---|---|---|
| 0 (fictional example, not real data) | 2000-01-01T00:00Z | #0000 | H | accept: X returns Y for input Z; keep: empty input unchanged; module: foo/normalize + its tests; source: failure example #0000 | #0001 | anthropic-messages / claude / (profile) / claude-haiku-4-5 / medium (configured) | none | 0 | N | hand-off (missed path: same cause in the batch entry) | R1 fail (2 must), R2 pass | accepted | C1 no; Advisor no | run-aaaa: 0.02, 300k/4k (Haiku); run-bbbb: 0.16, 900k/6k (hand-off Sonnet) | run-cccc: 0.30, 1.5M/8k (R1 and R2) | lead re-delegation: 0.03–0.05 (requests from the R1 verdict to the new dispatch) | 0.51 | 0.53 | not attributable | estimated | none yet | example only |
