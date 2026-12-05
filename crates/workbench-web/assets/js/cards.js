// Cards for things that wait for the user: questions and tool approvals.
// Each card keeps its own input element across updates, so text being typed
// (including an IME composition) survives a re-render.

import { h, replaceChildren } from "./dom.js";
import { label, SURFACE, shortId } from "./format.js";
import { command, describeError, formatBytes } from "./wire.js";

/** Lines or characters above which a summary is folded until expanded. */
const FOLD_LINES = 6;
const FOLD_CHARS = 400;

/**
 * A button that needs a second press within a short time. The first press
 * changes its label to `confirmText`; leaving it (blur) or waiting resets it.
 * `onArm` runs at the first press and what it returns is handed to `onConfirm`, so the
 * second press acts on what the first one showed. `button.disarm()` resets it from outside and `button.shown()` is what the
 * armed button was armed with (`undefined` while it is not armed).
 */
export function confirmButton({ text, confirmText, className, ariaLabel, onArm, onConfirm, resetMs = 4000 }) {
  let armed = false;
  let armedWith;
  let timer = null;
  const button = h("button", { type: "button", class: className, text, attrs: { "aria-label": ariaLabel } });
  const reset = () => {
    armed = false;
    armedWith = undefined;
    button.textContent = text;
    button.classList.remove("armed");
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
  button.addEventListener("click", () => {
    if (!armed) {
      armed = true;
      armedWith = onArm?.();
      button.textContent = confirmText;
      button.classList.add("armed");
      timer = setTimeout(reset, resetMs);
      return;
    }
    const shown = armedWith;
    reset();
    onConfirm(shown);
  });
  button.addEventListener("blur", reset);
  button.disarm = reset;
  button.shown = () => armedWith;
  return button;
}

/** Submit on Ctrl/Cmd+Enter, never while an IME composition is open. */
export function submitShortcut(textarea, submit) {
  textarea.addEventListener("keydown", (event) => {
    if (event.key !== "Enter" || event.isComposing || event.keyCode === 229) return;
    if (!(event.ctrlKey || event.metaKey)) return;
    event.preventDefault();
    submit();
  });
}

function threadLink(ctx, threadId) {
  return h("a", { class: "card-thread", href: `#/t/${encodeURIComponent(threadId)}`, text: ctx.threadTitle(threadId) });
}

/**
 * One card for one `ask_user` call: every question of the group, one input each, and one
 * button that sends all the answers in a single command. The inputs keep their text across
 * updates, so a resync of the same group never replaces what is being typed.
 *
 * @param {object} ctx `{api, store, toast, threadTitle, refreshQuestions}`
 * @param {object[]} group the QuestionViews of one group, in slot order
 * @param {{showThread?: boolean}} options
 */
export function questionGroupCard(ctx, group, { showThread = false } = {}) {
  let qs = group;
  let busy = false;
  let unknownRequest = null;
  let renderedKey = null;
  /** The text typed for each question, by question ID. */
  const drafts = new Map();
  const inputs = new Map();

  const head = h("div", { class: "card-head" });
  const title = h("p", { class: "card-title selectable" });
  const lead = h("p", { class: "card-hint selectable" });
  const items = h("div", { class: "question-items" });
  const send = h("button", { type: "button", class: "button primary", text: "回答を送信", disabled: true });
  const summary = h("span", { class: "card-hint" });
  const status = h("p", { class: "card-status", attrs: { role: "status", "aria-live": "polite" } });
  const recheck = h("button", { type: "button", class: "button", text: "届いたか確認して再送", hidden: true });

  const el = h(
    "article",
    { class: "card question", attrs: { "aria-label": "エージェントからの質問" } },
    head,
    title,
    lead,
    items,
    h("div", { class: "answer-row" }, send, summary),
    status,
    recheck,
  );

  const closed = () => qs.some((q) => q.answer || q.cancelled);
  const valid = (text) => text.trim() !== "" && new TextEncoder().encode(text).length <= 4096;
  const filled = () => qs.filter((q) => valid(drafts.get(q.id) ?? "")).length;

  const setBusy = (value) => {
    busy = value;
    for (const control of items.querySelectorAll("button, textarea")) control.disabled = value || closed();
    send.disabled = value || closed() || filled() < qs.length;
    summary.textContent = `${filled()}/${qs.length} 件入力済み`;
  };

  async function submit({ confirmFirst = false } = {}) {
    if (busy || filled() < qs.length) return;
    setBusy(true);
    recheck.hidden = true;
    status.textContent = "送信中…";
    const body = command("answer_user_question_group", {
      thread: qs[0].requester.thread,
      group_id: qs[0].group.id,
      answers: qs.map((q) => ({
        question_id: q.id,
        question_revision: q.revision,
        answer: drafts.get(q.id),
      })),
    });
    const result = await ctx.api.sendCommand(body, {
      requestId: confirmFirst ? unknownRequest.requestId : undefined,
      confirmFirst,
    });
    if (result.ok) {
      unknownRequest = null;
      drafts.clear();
      for (const input of inputs.values()) input.value = "";
      status.textContent = "回答しました。";
      ctx.toast("回答を送信しました");
      ctx.refreshQuestions(qs[0].requester.thread);
      return;
    }
    setBusy(false);
    if (result.unknown) {
      unknownRequest = { requestId: result.requestId };
      status.textContent = "回答が届いたか確認できませんでした。";
      recheck.hidden = false;
      return;
    }
    unknownRequest = null;
    if (result.error.code === "stale_revision") {
      status.textContent = "質問が更新されました。内容を確認してから回答し直してください。";
      ctx.refreshQuestions(qs[0].requester.thread);
    } else if (result.error.code === "already_resolved") {
      status.textContent = "この質問は既に回答されています。";
      ctx.refreshQuestions(qs[0].requester.thread);
    } else {
      status.textContent = describeError(result.error);
    }
  }

  send.addEventListener("click", () => submit());
  recheck.addEventListener("click", () => {
    if (unknownRequest) submit({ confirmFirst: true });
  });

  function questionItem(q, slot) {
    const input = h("textarea", {
      class: "answer-input",
      rows: 2,
      attrs: { "aria-label": `${q.heading} への回答`, placeholder: "自由入力で回答" },
    });
    input.value = drafts.get(q.id) ?? "";
    input.addEventListener("input", () => {
      drafts.set(q.id, input.value);
      setBusy(busy);
    });
    // Enter on a question that has one after it moves on; Shift+Enter, Enter in the last
    // question and the Enter that confirms an IME conversion are left to the textarea.
    input.addEventListener("keydown", (event) => {
      if (event.key !== "Enter" || event.shiftKey || event.isComposing || event.keyCode === 229) return;
      if (event.ctrlKey || event.metaKey || slot + 1 >= qs.length) return;
      event.preventDefault();
      inputs.get(qs[slot + 1].id)?.focus();
    });
    submitShortcut(input, () => submit());
    inputs.set(q.id, input);
    const options = h(
      "div",
      { class: "options", attrs: { role: "group", "aria-label": "選択肢" } },
      q.options.map((option) =>
        h("button", {
          type: "button",
          class: "button option",
          text: option,
          attrs: { "aria-label": `「${option}」を入力` },
          on: {
            click: () => {
              drafts.set(q.id, option);
              input.value = option;
              setBusy(busy);
            },
          },
        }),
      ),
    );
    options.hidden = q.options.length === 0;
    return h(
      "section",
      { class: "question-item" },
      h("h3", { class: "question-heading", text: `${slot + 1}/${qs.length} ${q.heading}` }),
      h("p", { class: "selectable", text: q.body }),
      q.blocking ? h("span", { class: "chip warn", text: "実行を停止中" }) : null,
      options,
      input,
    );
  }

  function render() {
    const first = qs[0];
    const chips = [h("span", { class: "chip", text: "質問" })];
    if (qs.some((q) => q.blocking)) chips.push(h("span", { class: "chip warn", text: "実行を停止中" }));
    if (first.routed_by_lead) chips.push(h("span", { class: "chip info", text: "Lead 経由" }));
    replaceChildren(head, chips, showThread ? threadLink(ctx, first.requester.thread) : null);
    title.textContent = first.group.title;
    lead.textContent = first.lead_note ? `Lead からのメモ: ${first.lead_note}` : "";
    lead.hidden = !first.lead_note;
    inputs.clear();
    replaceChildren(items, qs.map(questionItem));
    if (qs.every((q) => q.answer)) {
      const by = qs[0].answer.answered_by ? `（${label(SURFACE, qs[0].answer.answered_by.surface)}）` : "";
      status.textContent = `回答済み${by}: ${qs.map((q) => q.answer.text).join(" / ")}`;
    } else if (qs.some((q) => q.cancelled)) {
      status.textContent = "取消済み（回答なしで閉じられました）";
    }
    setBusy(busy);
  }

  // Re-render only on a real change, so live updates elsewhere do not replace an input
  // that has keyboard focus or an IME composition.
  const keyOf = (list) =>
    list
      .map((q) => [q.id, q.revision, q.routing_revision, Boolean(q.answer), Boolean(q.cancelled), q.routed_by_lead, q.lead_note].join("|"))
      .join(";");
  el.refresh = (next) => {
    const same = keyOf(next) === renderedKey;
    qs = next;
    if (!same) {
      renderedKey = keyOf(next);
      render();
    }
  };
  renderedKey = keyOf(qs);
  render();
  return el;
}

 function folds(text) {
  return text.length > FOLD_CHARS || text.split("\n").length > FOLD_LINES;
}

/**
 * @param {object} ctx `{api, store, toast, threadTitle, refreshApprovals, maxBodyChunk}`
 * @param {object} approval an ApprovalView
 */
export function approvalCard(ctx, approval, { showThread = false } = {}) {
  let a = approval;
  let busy = false;
  let expanded = false;
  let unknownRequest = null;
  /** The full input read for the current epoch and revision (see approvalReady). */
  let loaded = emptyInput(a);

  const head = h("div", { class: "card-head" });
  const caption = h("p", { class: "card-label" });
  const summary = h("pre", { class: "approval-summary selectable" });
  const expand = h("button", { type: "button", class: "button link", attrs: { "aria-expanded": "false" } });
  const fetchFull = h("button", { type: "button", class: "button small", dataset: { action: "load-input" } });
  const progress = h("p", { class: "card-status", attrs: { role: "status", "aria-live": "polite" } });
  const hint = h("p", { class: "card-hint", attrs: { role: "note" } });
  const status = h("p", { class: "card-status", attrs: { role: "status", "aria-live": "polite" } });
  const recheck = h("button", { type: "button", class: "button", text: "届いたか確認して再送", hidden: true });

  // Read the complete input chunk by chunk. Every chunk is bound to the epoch
  // and revision shown, so a replaced or settled request fails the read
  // instead of mixing two inputs; a refresh to another revision abandons it.
  async function loadInput() {
    const key = inputKey(a);
    if (loaded.loading || loaded.complete || loaded.blocked) return;
    loaded.loading = true;
    loaded.error = null;
    render();
    while (!loaded.complete) {
      const result = await ctx.api.query("get_approval_input", {
        approval_id: a.id,
        core_epoch: a.core_epoch,
        approval_revision: a.revision,
        offset: loaded.next,
        max_bytes: ctx.maxBodyChunk(),
      });
      if (inputKey(a) !== key || loaded.key !== key) return;
      if (!result.ok) {
        loaded.loading = false;
        const code = result.error.code;
        if (code === "stale_epoch" || code === "stale_revision" || code === "already_resolved" || code === "not_found") {
          loaded.blocked = true;
          ctx.refreshApprovals(a.thread);
        } else {
          loaded.error = result.error;
        }
        render();
        return;
      }
      const chunk = result.value;
      if (chunk.core_epoch !== a.core_epoch || chunk.approval_revision !== a.revision || chunk.offset !== loaded.next) {
        loaded.loading = false;
        loaded.error = { code: "internal", message: "取得した入力が要求と一致しません" };
        render();
        return;
      }
      loaded.text += chunk.text;
      loaded.total = chunk.total_bytes;
      if (chunk.next_offset) {
        loaded.next = chunk.next_offset;
        render();
      } else {
        loaded.complete = true;
        // The whole input is shown unfolded, so nothing the tool would run
        // with is hidden behind "すべて表示" when approving becomes possible.
        expanded = true;
      }
    }
    loaded.loading = false;
    render();
  }

  /** The text that is the whole input, or null while only a part is known. */
  function wholeInput() {
    if (!a.summary_truncated) return a.summary;
    return loaded.complete ? loaded.text : null;
  }

  /** The whole input is on screen: known, and not folded. */
  function wholeInputVisible() {
    const text = wholeInput();
    return text !== null && (!folds(text) || expanded);
  }

  async function decide(decision, { confirmFirst = false } = {}) {
    if (busy) return;
    if (decision === "approve" && !approvalReady(a, loaded, { visible: wholeInputVisible() })) return;
    busy = true;
    render();
    recheck.hidden = true;
    status.textContent = "送信中…";
    const body = command("decide_tool_approval", {
      approval_id: a.id,
      core_epoch: a.core_epoch,
      approval_revision: a.revision,
      decision,
    });
    const result = await ctx.api.sendCommand(body, {
      requestId: confirmFirst ? unknownRequest.requestId : undefined,
      confirmFirst,
    });
    busy = false;
    if (result.ok) {
      unknownRequest = null;
      status.textContent = decision === "approve" ? "承認しました。" : "拒否しました。";
      ctx.toast(decision === "approve" ? "承認しました" : "拒否しました");
      busy = true;
      render();
      ctx.refreshApprovals(a.thread);
      return;
    }
    render();
    if (result.unknown) {
      unknownRequest = { requestId: result.requestId, decision };
      status.textContent = "決定が届いたか確認できませんでした。";
      recheck.hidden = false;
      return;
    }
    unknownRequest = null;
    const code = result.error.code;
    if (code === "stale_revision" || code === "stale_epoch") {
      status.textContent = "承認要求が更新されました。内容を確認し直してください。";
      ctx.refreshApprovals(a.thread);
    } else if (code === "already_resolved") {
      status.textContent = "この承認要求は既に決定されています。";
      ctx.refreshApprovals(a.thread);
    } else {
      status.textContent = describeError(result.error);
    }
  }

  const approve = confirmButton({
    text: "承認",
    confirmText: "もう一度押して承認",
    className: "button primary",
    ariaLabel: "このツール実行を承認",
    onConfirm: () => decide("approve"),
  });
  const deny = h("button", {
    type: "button",
    class: "button danger",
    text: "拒否",
    attrs: { "aria-label": "このツール実行を拒否" },
    on: { click: () => decide("deny") },
  });
  expand.addEventListener("click", () => {
    expanded = !expanded;
    render();
  });
  fetchFull.addEventListener("click", () => loadInput());
  recheck.addEventListener("click", () => {
    if (unknownRequest) decide(unknownRequest.decision, { confirmFirst: true });
  });

  const el = h(
    "article",
    { class: "card approval", attrs: { "aria-label": "ツール実行の承認要求" } },
    head,
    caption,
    summary,
    expand,
    fetchFull,
    progress,
    hint,
    h("div", { class: "decide-row" }, deny, approve),
    status,
    recheck,
  );

  function render() {
    el.dataset.revision = a.revision;
    replaceChildren(
      head,
      h("span", { class: "chip", text: "承認待ち" }),
      h("span", { class: "chip tool", text: a.tool_name }),
      h("span", { class: "chip muted", text: `run ${shortId(a.run)}` }),
      showThread ? threadLink(ctx, a.thread) : null,
    );
    const truncated = Boolean(a.summary_truncated);
    const full = truncated && loaded.complete;
    // Shown exactly as received: re-encoding the JSON could change it (large
    // integers lose precision in JavaScript numbers).
    const shown = full ? loaded.text : a.summary;
    caption.textContent = !truncated
      ? "実行内容"
      : full
        ? "実行内容（全文）"
        : `実行内容（要約。全体は ${formatBytes(a.input_bytes)}）`;
    summary.textContent = shown;
    const foldable = folds(shown);
    summary.classList.toggle("folded", foldable && !expanded);
    expand.hidden = !foldable;
    expand.textContent = expanded ? "折りたたむ" : "すべて表示";
    expand.setAttribute("aria-expanded", String(expanded));

    fetchFull.hidden = !truncated || loaded.complete || loaded.blocked;
    fetchFull.disabled = loaded.loading;
    fetchFull.textContent = loaded.error ? "全文の読み込みを再試行" : `全文を読み込む（${formatBytes(a.input_bytes)}）`;
    progress.textContent = loaded.loading
      ? `全文を読み込み中… ${formatBytes(String(loaded.text.length ? loaded.next : 0))} / ${formatBytes(loaded.total ?? a.input_bytes)}`
      : loaded.error
        ? describeError(loaded.error)
        : "";

    const decided = a.state !== "pending";
    const ready = approvalReady(a, loaded, { visible: wholeInputVisible() });
    hint.hidden = ready || decided;
    hint.textContent = loaded.blocked
      ? "この承認要求は更新されたか既に解決済みのため、ここからは承認できません。"
      : wholeInput() === null
        ? "要約は一部だけです。全文を読み込んで確認すると承認できます（拒否はいつでもできます）。"
        : "「すべて表示」で内容全体を表示すると承認できます（拒否はいつでもできます）。";
    approve.disabled = busy || decided || !ready;
    deny.disabled = busy || decided;
    if (decided && !status.textContent) {
      status.textContent = a.state === "approved" ? "承認済み" : a.state === "denied" ? "拒否済み" : "期限切れ";
    }
  }

  el.refresh = (next) => {
    const same = next.revision === a.revision && next.state === a.state && next.core_epoch === a.core_epoch;
    a = next;
    if (loaded.key !== inputKey(a)) loaded = emptyInput(a);
    if (!same) render();
  };
  render();
  return el;
}

function inputKey(approval) {
  return `${approval.id}:${approval.core_epoch}:${approval.revision}`;
}

function emptyInput(approval) {
  return { key: inputKey(approval), text: "", next: "0", total: null, loading: false, complete: false, blocked: false, error: null };
}

/**
 * Whether the person can see everything the tool would run with: the summary
 * when it is the whole input, otherwise the full input read for exactly this
 * approval, epoch and revision; and in either case shown unfolded
 * (`visible`). Denying never needs this.
 */
export function approvalReady(approval, loaded, { visible = false } = {}) {
  if (approval.state !== "pending" || !visible) return false;
  if (!approval.summary_truncated) return true;
  return Boolean(loaded && loaded.key === inputKey(approval) && loaded.complete && !loaded.blocked);
}
