// Client-side read model: what the core told us, in the order it happened.
//
// Revisions are opaque (the core may use content hashes, which can go down),
// so they are never compared for order. Order comes from the event stream:
// every snapshot and every event is applied in cursor order and advances a
// local logical clock, and each entity remembers the clock value at which it
// was written. A query result is stamped with the clock value at which the
// query was issued (`mark()`); it may only write an entity that no snapshot
// or event has written since then. A query answer therefore never overwrites
// a newer event, and a query issued before a snapshot reset is ignored.

const ACTIVE_PHASES = new Set(["pending", "running", "waiting_for_user", "waiting_for_approval"]);
const KINDS = ["projects", "threads", "runs", "questions", "approvals", "receipts"];

/**
 * The composer role a thread's messages go to, from its root run:
 * `"orchestrator"` or `"worker"` when known, `"choose"` when the thread has no
 * root run (the person picks), and `null` while the thread view or the root
 * run has not been read yet. Callers must not guess while it is `null`.
 */
export function composerRoleFor(view, runs) {
  if (!view) return null;
  if (!view.root_run) return "choose";
  const root = runs.get(view.root_run);
  if (!root) return null;
  return root.role === "orchestrator" ? "orchestrator" : "worker";
}

/** Most live subagents one Stop names (the protocol's `MAX_STOP_DESCENDANTS`). */
export const MAX_STOP_DESCENDANTS = 256;

function descendsFrom(run, rootId, runs) {
  let parent = run.parent_run;
  // A parent chain is at most as long as the runs known; this also ends a cycle.
  for (let steps = 0; parent && steps <= runs.size; steps += 1) {
    if (parent === rootId) return true;
    parent = runs.get(parent)?.parent_run;
  }
  return false;
}

/**
 * What a Stop of the thread whose current root is `rootId` stops, from the runs the page
 * holds, in the shape the core compares: `root_only` while the root is active, `subagents`
 * (every live descendant, grandchildren included) once the root is stopped. `null` when the
 * page cannot tell: the root is unknown, nothing is left to stop, or the set is too large
 * to send whole. The caller makes sure the runs of the thread were read to the end.
 */
export function stopTargetOf(rootId, runs) {
  const root = rootId ? runs.get(rootId) : undefined;
  if (!root) return null;
  if (ACTIVE_PHASES.has(root.phase)) {
    return { expected_root: rootId, expected: { type: "root_only" } };
  }
  if (root.phase !== "cancelled") return null;
  const live = [...runs.values()]
    .filter((run) => ACTIVE_PHASES.has(run.phase) && descendsFrom(run, rootId, runs))
    .map((run) => run.id)
    .sort();
  if (live.length === 0 || live.length > MAX_STOP_DESCENDANTS) return null;
  return { expected_root: rootId, expected: { type: "subagents", payload: { live_descendants: live } } };
}

export function createStore() {
  const state = {
    coreStatus: null,
    projects: new Map(),
    threads: new Map(),
    runs: new Map(),
    questions: new Map(),
    approvals: new Map(),
    receipts: new Map(),
    threadViews: new Map(),
    /** The last snapshot was cut short; lists are being completed by queries. */
    partial: false,
  };
  /** Clock value at which each entity was last written, per kind. */
  const written = Object.fromEntries(KINDS.map((kind) => [kind, new Map()]));
  let clock = 0;
  let resetAt = 0;
  let coreStatusAt = 0;
  const listeners = new Set();
  /** How many times each thread's history was renumbered by a late delivery. */
  const historyMarks = new Map();

  function notify(change) {
    for (const listener of listeners) listener(change);
  }

  function write(kind, key, item, at) {
    state[kind].set(key, item);
    written[kind].set(key, at);
  }

  /** Write a query result unless something newer already wrote the entity. */
  function writeQueried(kind, key, item, issued) {
    if (issued < resetAt) return false;
    const at = written[kind].get(key);
    if (at !== undefined && at > issued) return false;
    write(kind, key, item, issued);
    return true;
  }

  function keyOf(kind, item) {
    return kind === "receipts" ? item.submission_id : item.id;
  }

  const ITEM_KINDS = {
    project: "projects",
    thread: "threads",
    run: "runs",
    question: "questions",
    approval: "approvals",
  };

  return {
    state,

    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },

    /** The logical time to stamp on a query that is about to be sent. */
    mark() {
      return clock;
    },

    /**
     * A `subscription_started` answer. With a `snapshot_id` the snapshot
     * replaces what was held; without one the core is replaying and the
     * current state stays. A snapshot page with a `next_cursor` is partial:
     * `state.partial` stays set until the rest was read (`applySnapshotPage`)
     * and `completeSnapshot()` was called.
     */
    applySubscriptionStarted(started) {
      const reset = Boolean(started.snapshot_id);
      if (reset) {
        clock += 1;
        resetAt = clock;
        for (const kind of KINDS) {
          if (kind === "receipts") continue;
          state[kind].clear();
          written[kind].clear();
        }
        state.threadViews.clear();
        state.partial = Boolean(started.initial_page?.next_cursor);
        for (const item of started.initial_page?.items ?? []) {
          if (item.type === "core_status") {
            state.coreStatus = item.payload;
            coreStatusAt = clock;
          } else if (ITEM_KINDS[item.type]) {
            const kind = ITEM_KINDS[item.type];
            write(kind, keyOf(kind, item.payload), item.payload, clock);
          }
        }
      }
      notify({ type: reset ? "snapshot" : "replay", partial: state.partial });
      return reset;
    },

    /** The clock value of the current snapshot, to stamp its later pages. */
    snapshotMark() {
      return resetAt;
    },

    /**
     * Changes whenever a late delivery renumbers the history of `threadId`: a page or a body
     * read before it, and anything kept under a `<run>#<index>` of that thread, may name
     * another message now.
     */
    historyMark(threadId) {
      return historyMarks.get(threadId) ?? 0;
    },

    /**
     * A later page of the snapshot taken at `stamp` (ReadSnapshot). It is the
     * same cut as the first page, so an entity an event wrote since then
     * keeps the event's value, and a page of a replaced snapshot is ignored.
     */
    applySnapshotPage(items, stamp) {
      if (stamp !== resetAt) return false;
      let changed = false;
      for (const item of items) {
        if (item.type === "core_status") {
          if (coreStatusAt <= stamp) {
            state.coreStatus = item.payload;
            changed = true;
          }
        } else if (ITEM_KINDS[item.type]) {
          const kind = ITEM_KINDS[item.type];
          changed = writeQueried(kind, keyOf(kind, item.payload), item.payload, stamp) || changed;
        }
      }
      if (changed) notify({ type: "page", kind: "snapshot" });
      return true;
    },

    /** Every page of a partial snapshot has been applied. */
    completeSnapshot() {
      state.partial = false;
      notify({ type: "page", kind: "snapshot" });
    },

    /** Apply one UiEvent (already in cursor order). Returns the change or null. */
    applyEvent(event) {
      const p = event.payload ?? {};
      let change = null;
      switch (event.type) {
        case "core_status_changed":
          clock += 1;
          coreStatusAt = clock;
          state.coreStatus = p.status;
          change = { type: "core_status" };
          break;
        case "thread_changed": {
          clock += 1;
          write("threads", p.thread.id, p.thread, clock);
          const view = state.threadViews.get(p.thread.id);
          if (view) view.summary = p.thread;
          change = { type: "thread", thread: p.thread.id, project: p.thread.project };
          break;
        }
        case "run_changed":
          clock += 1;
          write("runs", p.run.id, p.run, clock);
          change = { type: "run", thread: p.run.thread, run: p.run.id };
          break;
        case "question_changed":
          clock += 1;
          write("questions", p.question.id, p.question, clock);
          change = { type: "question", id: p.question.id, thread: p.question.requester.thread };
          break;
        case "approval_changed":
          clock += 1;
          write("approvals", p.approval.id, p.approval, clock);
          change = { type: "approval", id: p.approval.id, thread: p.approval.thread };
          break;
        case "input_receipt_changed":
          clock += 1;
          write("receipts", p.receipt.submission_id, p.receipt, clock);
          change = { type: "receipt", receipt: p.receipt };
          break;
        case "message_committed":
          change = { type: "message", message: p.message };
          break;
        case "reminder_changed":
          // The event carries no text: the view re-reads its history to show the card.
          change = { type: "reminder", thread: p.thread };
          break;
        case "history_invalidated":
          // The mark moves whether or not a view of the thread is open to hear of it.
          historyMarks.set(p.thread, (historyMarks.get(p.thread) ?? 0) + 1);
          change = { type: "history_invalidated", thread: p.thread };
          break;
        default:
          return null;
      }
      notify(change);
      return change;
    },

    /**
     * Merge items from a query page issued at `issued` (from `mark()`).
     * `kind` is one of projects, threads, runs, questions, approvals, receipts.
     */
    mergePage(kind, items, issued) {
      let changed = false;
      for (const item of items) changed = writeQueried(kind, keyOf(kind, item), item, issued) || changed;
      if (changed) notify({ type: "page", kind });
      return changed;
    },

    /** A GetThread answer issued at `issued`. */
    setThreadView(view, issued) {
      if (issued < resetAt) return;
      const id = view.summary.id;
      const current = state.threads.get(id);
      const fresh = writeQueried("threads", id, view.summary, issued);
      state.threadViews.set(id, { ...view, summary: fresh ? view.summary : (current ?? view.summary) });
      notify({ type: "thread", thread: id, project: view.summary.project });
    },

    // ---- selectors ------------------------------------------------------

    /** Questions waiting for the user. A question that waits on a lead is never sent here. */
    pendingQuestions(threadId) {
      return [...state.questions.values()].filter(
        (q) => !q.answer && !q.cancelled && (!threadId || q.requester.thread === threadId),
      );
    },

    /**
     * The groups of pending questions, each in slot order. A group is listed only when every
     * one of its questions has arrived and is pending, so a person is never offered part of one
     * `ask_user` call.
     */
    pendingGroups(threadId) {
      const byGroup = new Map();
      for (const q of this.pendingQuestions(threadId)) {
        const list = byGroup.get(q.group.id) ?? [];
        list.push(q);
        byGroup.set(q.group.id, list);
      }
      return [...byGroup.values()]
        .map((list) => list.sort((a, b) => a.group.index - b.group.index))
        .filter((list) => list.length === list[0].group.size && list.every((q, slot) => q.group.index === slot));
    },

    pendingApprovals(threadId) {
      return [...state.approvals.values()].filter(
        (a) => a.state === "pending" && (!threadId || a.thread === threadId),
      );
    },

    /** Questions and approvals waiting for the user in this thread. */
    threadAttention(threadId) {
      return {
        questions: this.pendingQuestions(threadId).length,
        approvals: this.pendingApprovals(threadId).length,
      };
    },

    projectAttention(projectId) {
      let questions = 0;
      let approvals = 0;
      for (const q of this.pendingQuestions()) {
        if (state.threads.get(q.requester.thread)?.project === projectId) questions += 1;
      }
      for (const a of this.pendingApprovals()) {
        if (state.threads.get(a.thread)?.project === projectId) approvals += 1;
      }
      return { questions, approvals };
    },

    totalAttention() {
      return {
        questions: this.pendingQuestions().length,
        approvals: this.pendingApprovals().length,
      };
    },

    threadsOf(projectId) {
      const time = (t) => Number(t.updated_at) || 0;
      return [...state.threads.values()]
        .filter((t) => t.project === projectId)
        .sort((a, b) => time(b) - time(a));
    },

    activeRuns(threadId) {
      return [...state.runs.values()].filter(
        (r) => r.thread === threadId && ACTIVE_PHASES.has(r.phase),
      );
    },
  };
}
