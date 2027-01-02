# ADR 0050: Federate a cluster core with the local core to run lanes off the PC

## Status

Accepted (status confirmed 2027-01-02). Extends ADR 0044 with a lead on another core and ADR 0045 with a link between two cores. Scope of S2a: open a lane in a registered cluster project, receive its notices, send instructions, answer its lead-addressed questions, and close it. The cluster side (C) is implemented first; the local side (L) follows. S2b (§10) is agreed scope only. Out of scope: S3, S4, a pod-as-boundary mode, a human `rebind`, and other lane management (detach, revise, policy, verify, stop).

## Context

The user wants lanes to keep running while the PC is off. S1 runs one `evorch-core` as a StatefulSet on a home cluster, where the user logs in to providers officially (ADR 0048 decision 4). The local core keeps the lead, GitHub credentials and signing keys. Links drop and either core restarts, and the existing outbox claims only live notices.

## Decision

### 1. Trust and targets

- **Registration.** The user approves a cluster as `(kube context, namespace)`; its cores, pods and provider login are trusted, and workload names are locators. Inside that boundary there is no review, send filtering or confirmation; the cluster core reviews its own egress.
- **Targets.** A project mapping may be the default target for a local project. New threads inherit it when they open a lane. After registration, normal work needs no user action.
- **Correctness rules (not authority).** Federation-surface connections use only the `federation` namespace and core status; objects are bound to a peer ID and another peer's object is refused; queued operations are bound to the registered context and namespace and never rerouted silently.

### 2. What crosses the link

The three kinds are distinct.

- **L to C business payload.** Only the brief, instructions, answers, close notes and identifiers (project, lane, group, revisions, operation IDs). No snapshot, history or title is sent.
- **C to L notices and current values.** Journal notices (reports, questions, closes, terminal records, start failures) and lane current values (revisions, latest report, close, unresolved lead questions). They are produced by the cluster's own lane records and include what the lane reported and asked.
- **Control metadata.** Peer ID, instance ID, sequence numbers, anchors, operation IDs and request hashes. These are never model-visible.

### 3. Enablement and sandbox

The cluster core accepts federation only with `[federation] accept_peers = true` (default false), checked by every handler and by the capability advertisement. Federated lanes start and recover through the local-lane path, so ADR 0021 and ADR 0048 fail-closed behaviour applies unchanged. A start that does not happen is journaled as `start_failed` once per reason, with a `retryable` flag. Provider admission cannot tell a provider that is briefly down from a misconfigured one, so its failures are retryable: the lane stays an unblocked, unstarted intent and the next recovery scan of a new runtime starts it once the cause is gone. Only an operator's cancellation blocks an intent, and that is journaled in the same commit. Product-pod enablement belongs to S1 acceptance.

### 4. Transport

The local core spawns `kubectl --context --namespace exec -i <locator> -- evorch-core connect-stdio` and speaks the existing frames over stdio; tests may use a local core instead. The relay never starts a core, writes only frames to stdout, and exits when stdin closes, the core connection drops, a write stalls, or 10 minutes pass without traffic; it does not wait for a peer that keeps stdin open. No listener, TLS or token is added.

### 5. Delivery

- **Separate identity, order and state.** A notice ID comes from the existing semantic key, a sequence orders a per-peer stream, and current lane state is read from the cluster's lane record, never derived from the last notice.
- **Append-only journal.** A notice to a remote lead is appended in its source write's transaction; only the first occurrence of a semantic key gets a sequence. Rows are immutable (enforced by triggers) and self-contained, and are never coalesced, acknowledged or pruned in S2a. Fetch is read-only. If the notice cannot be recorded, the source write fails.
- **Terminal record.** One terminal record, written in the transaction of the close, lead change or detach, or lane deletion, ends a relationship; nothing follows it. The local core stops reading a relationship only after durably accepting that record, never on an empty page, a status read or a close reply. A retried operation that was applied before the end still returns its stored result.
- **Acceptance (L).** A contiguous page, its outbox reservations and the cursor commit together, keyed by `(binding, stream, notice ID)`, and a row belongs only to a lane the binding knows. A different record under a known key or position stops the binding visibly.
- **Unreadable data.** A row whose envelope is readable but whose body is not is set aside as quarantined, reported, and blocks nothing; this is a per-record rule. A control envelope that cannot be read, where order or destination cannot be decided safely, stops that binding only.
- **Presentation (L).** Remote notices are the fourth source of the existing lane outbox, without its liveness filter. "Once" means adopted once into the canonical snapshot with its receipt. Claims, Stop holds and startup scans are reused. The wake guard is not applied to this source: each notice has its own identity and wakes the lead once, so repeated wakes are bounded by notice identity, not by lane progress. An `instructions_withdrawn` notice (ADR 0044 §5) is the exception: it does not wake the lead, and its receipt marks the lead for restore only when another notice received with it, or one received earlier and not yet presented, does.
- **Operations.** Open, send, close and group answers carry an operation ID and a request hash. The cluster stores each result in its effect's transaction and replays it on retry; the same ID with another request is refused. Registration carries only the peer ID and answers with the current instance, head and the anchor of the head (a peer that registers again after a restart gets the same instance). Every other request names the expected cluster instance, checked before any effect.
- **Restart and restore.** Ordinary restarts continue automatically. Restoring a cluster database requires rotating its instance ID (`evorch-core federation rotate-instance`, under the launch guard, so it fails while a core runs) before the core serves requests again. A cluster refuses a fetch cursor beyond its head. The local side stops a binding on an instance mismatch, a head below the cursor or below the head it has seen, a mismatched anchor, a gap or a conflicting row: it sends and retries nothing for that binding, shows an operation it attempted as `unknown` and one it never attempted as `not_sent`, and keeps accepted notices and other bindings running. S2a has no `rebind`: a stopped binding stays visibly stopped. A restore that is not declared is not covered.

### 6. Lead tools, questions and close

- **Tools.** Tool catalog, schemas, order and descriptions do not change. `lane_open`, `lane_list`, `lane_send`, `lane_close`, `lane_questions` and `lane_answer` handle remote lanes; other lane management returns `federation_unsupported`.
- **Open.** Open resolves an existing intent by `(lead thread, creation key)` before choosing a target. On the cluster, the lane, its relationship and the receipt commit together and the root starts afterwards; a crash in between is recovered like any unstarted lane.
- **Listings.** Listings merge local and remote entries under one bound and cursor.
- **Not included.** S2a has no per-thread target override and no `federation status` command: a thread takes the default target of its project (§1). Why a binding stopped, and which operations are pending, not sent or of unknown outcome, are shown to the lead in the `execution` field of each remote entry of `lane_list` and by the `binding_halted` notice. That is information in the lead's tools; no separate user-facing display is provided.
- **Questions.** A per-peer proxy that is never a thread leads the remote lane. Lead-addressed questions reach the local lead as journal notices, and `lane_answer` resolves the original group atomically on the cluster against the current responder and revisions through the existing completion path; the requester resumes and provenance stays agent. A question group may span pages of the lead's question query, so paging and atomicity are separate: the peer reads every member with its original id, options and revisions, and one answer resolves the whole group or nothing. User-mode approvals stay on the cluster.
- **Close.** The cluster closes through an external-lead closer bound to the peer. Closing ends federation, and a reopened lane is not followed. In the transaction of the close, the lane's unanswered questions are routed to the user of the cluster core, and a question asked or forwarded later is never addressed to the ended proxy; the users of the cluster core answer them as for any lane without a lead.

### 7. Bounds

Status reads page through open lanes by a stable key and are limited in bytes as well as count. One queue limit covers all operations, and retries take no new slot. Listings are bounded across sources. Links run independently. A journal body is at most 16 KiB (longer text is cut with `truncated`). S2a has no storage cap and no GC.

### 8. Cache and compatibility

Notices are new input on normal turns, never a history-replacement boundary. Non-SDK paths use the input-derived fixture and independent wire-prefix assertions; the resident SDK path uses the pinned SDK and an isolated mock for normal delivery, refetch and same-build restart. Pre-v1, new tables need no migration layers; a record whose body is unreadable is set aside, blocks nothing and is shown (a control envelope that cannot be read stops its binding, §5).

### 9. Alternatives

Rejected: acknowledge-and-prune (loses the identity that recognises repeats), automatic new generations after a regression (old and new requests become indistinguishable), a human `rebind` in S2a (it can skip a terminal record the cluster already wrote, and a late request can end a new relationship), ending from status (stops before the final record), live-only claims (lose notices of ended relationships), a TLS listener, and mirroring into local lane records (breaks root-run invariants).

### 10. S2b (agreed scope)

After S1, S2b sends the working tree with history and, on every Ready, imports the result and re-signs it locally without user action. An amendment decides its contracts and reuses this journal, these operations and terminal records.

## Consequences

Lanes progress while the PC is off, and notices arrive once after reconnecting, with seconds of latency. Blocking questions wait for the lead; a user can detach the lane on the cluster, which ends the relationship. Journals grow uncapped in S2a. Restores need one operational step.

## Validation

Cluster side: storage and in-process tests for the journal hook, terminal records, receipts, fencing and the question path; a relay process test; negative fail-closed tests at start and recovery. Local side and a two-process failpoint E2E checked against a ledger built from report, close and input records follow with the local implementation, together with the cache tests of §8. Real-cluster checks follow S1.

## Related

ADR 0021, 0044, 0045, 0048; `docs/dev/cloud-sandbox-research.md` §10–12.
