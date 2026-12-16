// Module loader hook of the MCP-observing test bundle. It adds a few statements to the bridge:
// bridge.mjs notes the session's config directory, and mcp.mjs appends to files there, which the
// host test reads: every `tools/list` reply as served (tools-list.jsonl), every `tools/call` it
// received (mcp-calls.jsonl) and every JSON-RPC response it sent, results and errors alike
// (mcp-responses.jsonl). Nothing the server answers changes.
const START = "async function startSession(query, start) {";
const CALL = "return reply(id, { tools });";
const REPLY = 'const reply = (id, result) => transport.send({ jsonrpc: "2.0", id, result });';
const FAIL =
  'const fail = (id, code, message) => transport.send({ jsonrpc: "2.0", id, error: { code, message } });';
const RECEIVED = "const result = await onCall({ toolUseId, name, input: params.arguments ?? {} });";
// The first statement of `tools/call`: every request is logged, valid or not (rejected-batch tests).
const ARRIVED = "onReceive?.({ name, toolUseId });";
const RELEASE = 'case "release_batch": {';
const GATE = "async function gate(hook) {";
// Test control: with this file present the gate throws before it decides anything.
const FORCE = 'if (existsSync(globalThis.evorchObserverDir + "/force-hook-failure")) throw new Error("forced hook failure");';

function patch(source, anchor, addition, file) {
  if (!source.includes(anchor)) throw new Error(`${file} no longer matches the MCP observer`);
  return source.replace(anchor, () => addition);
}

// A statement that appends one JSON line to `file` in the observer directory, when there is one.
const note = (file, value) =>
  `{ const dir = globalThis.evorchObserverDir; if (dir) { mkdirSync(dir, { recursive: true });` +
  ` appendFileSync(dir + "/${file}", JSON.stringify(${value}) + "\\n"); } }`;

export async function load(url, context, nextLoad) {
  const result = await nextLoad(url, context);
  const source = String(result.source);
  if (url.endsWith("/bridge.mjs")) {
    const dir = `${START} globalThis.evorchObserverDir = start.config_dir + "/evorch-observer";`;
    let patched = patch(source, START, dir, "bridge.mjs");
    // The receipt of the host's release of a rejected batch (mcp-released.jsonl).
    patched = patch(patched, RELEASE, `${RELEASE} ${note("mcp-released.jsonl", "{ message_id: frame.message_id }")}`, "bridge.mjs");
    patched = patch(patched, GATE, `${GATE} ${FORCE}`, "bridge.mjs");
    return { ...result, source: `import { appendFileSync, existsSync, mkdirSync } from "node:fs";\n${patched}` };
  }
  if (url.endsWith("/mcp.mjs")) {
    let patched = patch(source, CALL, `${note("tools-list.jsonl", "{ tools }")} ${CALL}`, "mcp.mjs");
    patched = patch(
      patched,
      REPLY,
      `const reply = (id, result) => { ${note("mcp-responses.jsonl", "{ id, result }")} return transport.send({ jsonrpc: "2.0", id, result }); };`,
      "mcp.mjs",
    );
    patched = patch(
      patched,
      FAIL,
      `const fail = (id, code, message) => { ${note("mcp-responses.jsonl", "{ id, error: { code, message } }")} return transport.send({ jsonrpc: "2.0", id, error: { code, message } }); };`,
      "mcp.mjs",
    );
    patched = patch(
      patched,
      RECEIVED,
      `${note("mcp-calls.jsonl", "{ id, tool_use_id: toolUseId, name, input: params.arguments ?? {} }")} ${RECEIVED}`,
      "mcp.mjs",
    );
    patched = patch(
      patched,
      ARRIVED,
      `${note("mcp-received.jsonl", "{ id, name, tool_use_id: toolUseId }")} ${ARRIVED}`,
      "mcp.mjs",
    );
    return { ...result, source: `import { appendFileSync, mkdirSync } from "node:fs";\n${patched}` };
  }
  return result;
}
