// The single in-process MCP server the SDK is given: `evorch`, whose tool list is
// exactly the catalog the host sent at start (ADR 0048, decision 2).
//
// It implements just enough of the MCP JSON-RPC surface for Claude Code, so that
// arbitrary JSON Schemas pass through unchanged and the SDK's optional peer
// packages (zod, @modelcontextprotocol/sdk) are not needed. It never executes
// anything: every `tools/call` is handed to `onCall` and answered only with what
// the host returned for that Claude tool-use ID.

export const SERVER_NAME = "evorch";
export const TOOL_PREFIX = `mcp__${SERVER_NAME}__`;
const TOOL_USE_ID_META = "claudecode/toolUseId";
const MAX_TOOL_NAME_BYTES = 64;
const DEFAULT_PROTOCOL = "2025-11-25";

export class CatalogError extends Error {}

// Rejects what cannot be exposed faithfully; never repairs it.
export function validateCatalog(catalog) {
  if (!Array.isArray(catalog) || catalog.length === 0) throw new CatalogError("catalog is empty");
  const seen = new Set();
  for (const entry of catalog) {
    const name = entry?.name;
    if (typeof name !== "string" || !/^[A-Za-z0-9_-]+$/.test(name)) {
      throw new CatalogError(`tool name ${JSON.stringify(name)} is not representable`);
    }
    if (Buffer.byteLength(TOOL_PREFIX + name) > MAX_TOOL_NAME_BYTES) {
      throw new CatalogError(`tool name ${name} is too long`);
    }
    if (seen.has(name)) throw new CatalogError(`duplicate tool name ${name}`);
    seen.add(name);
    if (typeof entry.description !== "string") throw new CatalogError(`tool ${name} has no description`);
    const schema = entry.input_schema;
    if (schema === null || typeof schema !== "object" || Array.isArray(schema) || schema.type !== "object") {
      throw new CatalogError(`tool ${name} has an input schema that is not an object schema`);
    }
  }
}

// `onCall({ toolUseId, name, input })` resolves to `{ content, isError }`.
// It must reject for anything it cannot answer; the rejection is reported to the
// CLI as a JSON-RPC error, never as a tool result.
// `onReceive({ name, toolUseId })` is told of every `tools/call` request first, valid or not
// (the rejected-batch gate counts them; it answers nothing).
export function createEvorchServer({ catalog, onCall, onReceive }) {
  validateCatalog(catalog);
  const tools = catalog.map((entry) => ({
    name: entry.name,
    description: entry.description,
    inputSchema: entry.input_schema,
  }));
  const known = new Set(tools.map((tool) => tool.name));
  let transport;

  const reply = (id, result) => transport.send({ jsonrpc: "2.0", id, result });
  const fail = (id, code, message) => transport.send({ jsonrpc: "2.0", id, error: { code, message } });

  async function handle(message) {
    if (message === null || typeof message !== "object" || !("method" in message)) return;
    const { id, method, params } = message;
    const isRequest = id !== undefined && id !== null;
    try {
      switch (method) {
        case "initialize":
          return reply(id, {
            protocolVersion: typeof params?.protocolVersion === "string" ? params.protocolVersion : DEFAULT_PROTOCOL,
            capabilities: { tools: { listChanged: false } },
            serverInfo: { name: SERVER_NAME, version: "1" },
          });
        case "ping":
          return reply(id, {});
        case "tools/list":
          return reply(id, { tools });
        case "tools/call": {
          const name = params?.name;
          const toolUseId = params?._meta?.[TOOL_USE_ID_META];
          onReceive?.({ name, toolUseId });
          if (!known.has(name)) return fail(id, -32602, `unknown tool ${JSON.stringify(name)}`);
          if (typeof toolUseId !== "string" || toolUseId === "") {
            return fail(id, -32602, "tool call carries no Claude tool-use ID");
          }
          const result = await onCall({ toolUseId, name, input: params.arguments ?? {} });
          return reply(id, { content: result.content, ...(result.isError ? { isError: true } : {}) });
        }
        default:
          if (isRequest) return fail(id, -32601, `method not found: ${method}`);
      }
    } catch (error) {
      if (isRequest) return fail(id, -32603, String(error?.message ?? error));
    }
  }

  // Shape the SDK drives: `instance.connect(transport)` with its own transport object.
  return {
    async connect(connected) {
      transport = connected;
      transport.onmessage = (message) => void handle(message);
      await transport.start?.();
    },
    async close() {
      await transport?.close?.();
    },
  };
}
