// The decision about a tool batch the Claude Code CLI itself rejected (ADR 0048, "Calls outside
// the catalog"). Pure: bridge.mjs collects what it observed and asks `decideBatch` what to do at
// the PostToolBatch hook, so that the rule is tested without a CLI.
//
// A batch whose calls are all outside the host catalog is rejected by the CLI before any MCP
// request (the model asked for a tool this session does not have). The bridge never runs such a
// call. It reports the batch and the CLI's own rejection text to the host and holds the hook
// until the host released the batch; everything else that is not a plain host batch stops the
// session (kill first), exactly as before.
//
// The pin is judged only by the host (`recognizes` in rejection.rs): nothing here knows which
// SDK or CLI version it runs under.

import { TOOL_PREFIX } from "./mcp.mjs";

// The CLI's text for a call of a tool the session does not have (the same in 2.1.329 and the
// pinned 2.1.355: the rejection suites of both pass on these texts), as the
// `tool_result` block carries it. test/rejection-fixtures.json holds the observed texts.
export const PREFIX = "<tool_use_error>Error: No such tool available: ";
export const END = "</tool_use_error>";
export const MAX_BYTES = 8192;
// What would change how the CLI treats a rejected batch (bare mode drops the SDK host's hooks).
export const FORBIDDEN_ENV = ["CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES"];
export const FORBIDDEN_ARGS = ["--bare", "--await-claim"];

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

// The CLI's rejection of a call to `name`: its fixed text, an optional hint, its fixed end.
export function isCliRejection(name, content) {
  if (typeof name !== "string" || typeof content !== "string") return false;
  if (Buffer.byteLength(content) > MAX_BYTES) return false;
  const head = PREFIX + name;
  if (!content.startsWith(head) || !content.endsWith(END)) return false;
  const hint = content.slice(head.length, content.length - END.length);
  if (hint.includes(END)) return false;
  return hint === "" || hint.startsWith(". ");
}

const die = (code) => ({ kind: "die", code });

// What the model is told with the release of a rejected batch that used a catalog tool's bare name
// (the CLI's own text only says that no such tool exists), or null. It is appended context, never a
// result: the CLI's results stay as they are and nothing is run.
export function canonicalNameHint(calls, catalogNames) {
  const bare = [...new Set(calls.map((call) => call.name).filter((name) => catalogNames.has(name)))];
  if (bare.length === 0) return null;
  const names = bare.map((name) => `\`${TOOL_PREFIX}${name}\` (not \`${name}\`)`);
  return `Tool names here carry the \`${TOOL_PREFIX}\` prefix. Call the exact name: ${names.join(", ")}.`;
}

// `finalized`: `{ stop_reason, uses: [{ id, name, input }] }` of the last assistant message, or null.
// `hookCalls`: the hook's `tool_calls` as `{ tool_use_id, tool_name, tool_input, tool_response }`.
// `results`: tool-use ID -> the non-replay `tool_result`s seen: `{ content, is_error, tool_use_result }`
// (content only for IDs outside the catalog). `received`: MCP requests seen in the window.
export function decideBatch({ initTools, catalogNames, finalized, hookCalls, results, received, failureSeen }) {
  const hostNames = new Set([...catalogNames].map((name) => `${TOOL_PREFIX}${name}`));
  const isHost = (name) => hostNames.has(name);
  const finalizedUses = finalized?.uses ?? [];
  const names = [...hookCalls.map((call) => call.tool_name), ...finalizedUses.map((use) => use.name)];
  if (names.every(isHost)) return { kind: "pass" };
  if (names.some(isHost)) return die("mixed_batch");
  // Every call is outside the catalog from here on.
  if (!finalized || finalized.stop_reason !== "tool_use") return die("not_finalized");
  if (finalizedUses.length === 0 || finalizedUses.length !== hookCalls.length) return die("batch_mismatch");
  const ids = new Set();
  for (const [index, use] of finalizedUses.entries()) {
    const call = hookCalls[index];
    if (call.tool_use_id !== use.id || call.tool_name !== use.name || !same(call.tool_input, use.input)) return die("batch_mismatch");
    if (!isObject(use.input) || typeof use.id !== "string" || use.id === "" || ids.has(use.id)) return die("batch_shape");
    ids.add(use.id);
  }
  // E1: the CLI exposed exactly the host catalog.
  if (!Array.isArray(initTools) || initTools.length !== hostNames.size || !initTools.every((name) => hostNames.has(name))) return die("tools_mismatch");
  // E5, E6: no MCP request, no failure hook for any call of this window.
  if (received !== 0) return die("mcp_received");
  if ([...ids].some((id) => failureSeen.has(id))) return die("failure_seen");
  const calls = [];
  for (const [index, use] of finalizedUses.entries()) {
    // E3: exactly one result, an error, the CLI's own text. E4: the hook saw the same text.
    const seen = results.get(use.id);
    if (!seen || seen.length !== 1) return die("result_mismatch");
    const [result] = seen;
    if (result.is_error !== true || !isCliRejection(use.name, result.content)) return die("result_mismatch");
    // The CLI's structured result of the call is the same text without the wrapper tags.
    if (typeof result.tool_use_result !== "string" || `<tool_use_error>${result.tool_use_result}${END}` !== result.content) return die("result_mismatch");
    if (hookCalls[index].tool_response !== result.content) return die("hook_mismatch");
    calls.push({ call_id: use.id, name: use.name, input: use.input, content: result.content, is_error: true });
  }
  return { kind: "foreign", calls, hint: canonicalNameHint(calls, catalogNames) };
}

// The effective launch of the CLI: nothing that changes how a rejected batch is treated.
export function checkLaunch(env, args) {
  for (const key of FORBIDDEN_ENV) if (env && Object.hasOwn(env, key)) return die("launch_env");
  for (const arg of args ?? []) {
    if (FORBIDDEN_ARGS.some((flag) => arg === flag || String(arg).startsWith(`${flag}=`))) return die("launch_args");
  }
  return null;
}
