// Module loader hook of the MCP-observing test bundle. It adds two statements to the bridge:
// bridge.mjs notes the session's config directory, and mcp.mjs appends every `tools/list` reply,
// as served, to a file there, which the host test reads. Nothing the server answers changes.
const START = "async function startSession(query, start) {";
const CALL = "return reply(id, { tools });";

function patch(source, anchor, addition, file) {
  if (!source.includes(anchor)) throw new Error(`${file} no longer matches the tools/list observer`);
  return source.replace(anchor, addition);
}

export async function load(url, context, nextLoad) {
  const result = await nextLoad(url, context);
  const source = String(result.source);
  if (url.endsWith("/bridge.mjs")) {
    const note = `${START} globalThis.evorchObserverDir = start.config_dir + "/evorch-observer";`;
    return { ...result, source: patch(source, START, note, "bridge.mjs") };
  }
  if (url.endsWith("/mcp.mjs")) {
    const record =
      `{ const dir = globalThis.evorchObserverDir; if (dir) { mkdirSync(dir, { recursive: true });` +
      ` appendFileSync(dir + "/tools-list.jsonl", JSON.stringify({ tools }) + "\\n"); } } ${CALL}`;
    return {
      ...result,
      source: `import { appendFileSync, mkdirSync } from "node:fs";\n${patch(source, CALL, record, "mcp.mjs")}`,
    };
  }
  return result;
}
