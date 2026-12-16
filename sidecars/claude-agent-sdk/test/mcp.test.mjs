import assert from "node:assert/strict";
import { test } from "node:test";
import { CatalogError, createEvorchServer, validateCatalog } from "../mcp.mjs";

const schema = { type: "object", properties: { path: { type: "string" } }, required: ["path"] };
const catalog = [{ name: "read_file", description: "Read a file.", input_schema: schema }];

function connected(onCall) {
  const sent = [];
  const transport = { send: (message) => sent.push(message), start: async () => {} };
  const server = createEvorchServer({ catalog, onCall });
  return { sent, transport, server };
}

test("tools/list returns the catalog with its schema unchanged", async () => {
  const { sent, transport, server } = connected(async () => assert.fail("no call expected"));
  await server.connect(transport);
  transport.onmessage({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(sent[0].result.tools, [{ name: "read_file", description: "Read a file.", inputSchema: schema }]);
});

test("tools/call is answered only with what onCall returned, keyed by the tool-use ID", async () => {
  const calls = [];
  const { sent, transport, server } = connected(async (call) => {
    calls.push(call);
    return { content: [{ type: "text", text: "host result" }], isError: true };
  });
  await server.connect(transport);
  transport.onmessage({
    jsonrpc: "2.0", id: 7, method: "tools/call",
    params: { name: "read_file", arguments: { path: "a" }, _meta: { "claudecode/toolUseId": "toolu_1" } },
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls, [{ toolUseId: "toolu_1", name: "read_file", input: { path: "a" } }]);
  assert.deepEqual(sent[0], { jsonrpc: "2.0", id: 7, result: { content: [{ type: "text", text: "host result" }], isError: true } });
});

test("a call without a tool-use ID or for an unknown tool is a JSON-RPC error", async () => {
  const { sent, transport, server } = connected(async () => assert.fail("must not be called"));
  await server.connect(transport);
  transport.onmessage({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "read_file", arguments: {} } });
  transport.onmessage({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "bash", _meta: { "claudecode/toolUseId": "x" } } });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(sent[0].error.code, -32602);
  assert.equal(sent[1].error.code, -32602);
});

test("a rejecting onCall never becomes a tool result", async () => {
  const { sent, transport, server } = connected(async () => {
    throw new Error("boom");
  });
  await server.connect(transport);
  transport.onmessage({
    jsonrpc: "2.0", id: 3, method: "tools/call",
    params: { name: "read_file", arguments: {}, _meta: { "claudecode/toolUseId": "toolu_2" } },
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(sent[0].result, undefined);
  assert.equal(sent[0].error.code, -32603);
});

test("unrepresentable catalogs are rejected at start", () => {
  const entry = catalog[0];
  assert.throws(() => validateCatalog([]), CatalogError);
  assert.throws(() => validateCatalog([entry, entry]), CatalogError);
  assert.throws(() => validateCatalog([{ ...entry, name: "bad name" }]), CatalogError);
  assert.throws(() => validateCatalog([{ ...entry, name: "x".repeat(60) }]), CatalogError);
  assert.throws(() => validateCatalog([{ ...entry, input_schema: { type: "array" } }]), CatalogError);
  assert.throws(() => validateCatalog([{ ...entry, description: undefined }]), CatalogError);
  validateCatalog([entry]);
});

test("every tools/call is reported to onReceive first, valid or not, and an invalid one is never called", async () => {
  const received = [];
  const sent = [];
  const transport = { send: (message) => sent.push(message), start: async () => {} };
  const server = createEvorchServer({
    catalog,
    onCall: async () => assert.fail("an invalid call must not reach onCall"),
    onReceive: (call) => received.push(call),
  });
  await server.connect(transport);
  transport.onmessage({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "nothere", arguments: {}, _meta: { "claudecode/toolUseId": "toolu_1" } } });
  transport.onmessage({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "read_file", arguments: {} } });
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(received, [
    { name: "nothere", toolUseId: "toolu_1" },
    { name: "read_file", toolUseId: undefined },
  ]);
  assert.deepEqual(sent.map((message) => message.error?.code), [-32602, -32602]);
});
