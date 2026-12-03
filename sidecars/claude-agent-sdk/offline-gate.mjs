// PR 1A-i experiment only; no real tool executor or external upstream.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createConnection } from "node:net";
import { performance } from "node:perf_hooks";
import { setTimeout as sleep } from "node:timers/promises";

const [, , ip, mode, timeoutText, holdText, killDelayText] = process.argv;
assert(["observe", "guard", "hard-kill", "batch", "default"].includes(mode));
const timeout = Number(timeoutText ?? 2500);
const holdMs = Number(holdText ?? (mode === "default" ? 60_000 : mode === "batch" ? 500 : timeout + 1500));
const killDelay = Number(killDelayText ?? 0);
assert(Number.isSafeInteger(timeout) && timeout >= 1000);
assert(Number.isSafeInteger(holdMs) && holdMs >= 0);
if (mode === "batch") assert(holdMs < timeout);
if (["observe", "guard", "hard-kill"].includes(mode)) assert(holdMs > timeout);
assert(Number.isSafeInteger(killDelay) && killDelay >= 0 && timeout + killDelay < (mode === "hard-kill" ? holdMs : Infinity));
const t0 = performance.now();
const log = (event, fields = {}) =>
  console.log(JSON.stringify({ ms: Math.round(performance.now() - t0), event, ...fields }));
const cli = "/packages/native/claude";
const toolName = "mcp__evorch__hold";
const marker = "mcp-hold-gate-input";
const pending = new Promise(() => {});
const requests = [];
const callbacks = [];
const completions = [];
const results = new Map();
const returned = [];
const oracleErrors = [];
let modelCalls = [];
let q;
let timeoutAt;
let readyAt;
let released = false;
let cliProcess;
let killerSignal;

const server = createServer(async (req, res) => {
  try {
    const path = new URL(req.url, "http://127.0.0.1").pathname;
    if (path === "/isolation-control") return res.end("ok");
    if (req.method !== "POST" || !path.endsWith("/messages")) {
      // Synthetic settings/non-inference response only. Never a proxy.
      res.setHeader("content-type", "application/json");
      return res.end("{}");
    }
    // Count at request arrival, before parsing; even an aborted request counts.
    const request = { at: performance.now(), toolResults: [] };
    requests.push(request);
    log("messages_arrived", { ordinal: requests.length });
    let data = "";
    for await (const chunk of req) data += chunk;
    const input = JSON.parse(data);
    assert.equal(input.stream, true);
    assert.equal(typeof input.model, "string");
    const blocks = input.messages.flatMap((m) => Array.isArray(m.content) ? m.content : []);
    request.toolResults = blocks.filter((b) => b.type === "tool_result");
    const ordinal = requests.indexOf(request) + 1;
    log("messages_classified", {
      ordinal,
      toolResults: request.toolResults.map((r) => ({
        id: r.tool_use_id, error: r.is_error,
      })),
    });
    if (ordinal === 1) {
      assert(JSON.stringify(input.messages).includes(marker));
      const catalog = input.tools.map((t) => t.name);
      assert.deepEqual(catalog, [toolName]);
      const tool = input.tools.find((t) => t.name === toolName);
      assert.equal(tool.input_schema.type, "object");
      assert.equal(tool.input_schema.required?.length ?? 0, 0);
      // Identical name + arguments; distinct wire IDs deliberately not sorted.
      modelCalls = (mode === "batch" ? ["z", "a"] : ["z"]).map((tag) => ({
        type: "tool_use", id: `toolu_gate_${tag}`, name: tool.name, input: {},
      }));
    } else if (mode === "batch") {
      assert(released, "continuation before host authorization");
      assert.deepEqual(
        request.toolResults.map((r) => {
          assert(!r.is_error);
          if (typeof r.content === "string") return [r.tool_use_id, r.content];
          assert(r.content?.length >= 1);
          assert.equal(r.content[0].type, "text");
          // CLI may append a separator and its own reminder after the result.
          const [result, ...sdkBlocks] = r.content;
          for (const block of sdkBlocks) {
            assert.equal(block.type, "text");
            assert.match(block.text, /^<system-reminder>[\s\S]*<\/system-reminder>\s*$/);
            assert(!block.text.includes("host-result::"));
          }
          return [r.tool_use_id, sdkBlocks.length ? result.text.replace(/\n$/, "") : result.text];
        }),
        modelCalls.map((call) => [call.id, `host-result::${call.id}`]),
      );
    }
    sendSse(res, input.model, ordinal, ordinal === 1 ? modelCalls : []);
  } catch (error) {
    oracleErrors.push(error.message);
    log("mock_assertion_failed", { kind: error.name, line: error.stack?.split("\n").find((l) => l.includes("/offline-gate.mjs:"))?.trim() });
    res.writeHead(400).end();
  }
});

function sendSse(res, model, ordinal, calls) {
  res.writeHead(200, { "content-type": "text/event-stream" });
  const send = (type, fields = {}) =>
    res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
  const usage = { input_tokens: 20, output_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
  send("message_start", {
    message: { id: `msg_gate_${ordinal}`, type: "message", role: "assistant", model,
      content: [], stop_reason: null, stop_sequence: null, usage },
  });
  if (calls.length) {
    calls.forEach((content_block, index) => {
      send("content_block_start", { index, content_block });
      send("content_block_delta", { index, delta: { type: "input_json_delta", partial_json: "{}" } });
      send("content_block_stop", { index });
    });
  } else {
    send("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
    send("content_block_delta", { index: 0, delta: { type: "text_delta", text: "Mock done" } });
    send("content_block_stop", { index: 0 });
  }
  send("message_delta", { delta: { stop_reason: calls.length ? "tool_use" : "end_turn", stop_sequence: null },
    usage: { output_tokens: 4 } });
  send("message_stop");
  res.end();
}

function connectError(host) {
  return new Promise((resolve) => {
    const s = createConnection({ host, port: 443 });
    s.once("error", (e) => resolve(e.code));
    s.once("connect", () => { s.destroy(); resolve("CONNECTED"); });
    s.setTimeout(1000, () => { s.destroy(); resolve("TIMEOUT"); });
  });
}

async function assertIsolated() {
  assert.equal(process.env.HOME, "/scratch/home");
  assert.equal(process.env.ANTHROPIC_API_KEY, undefined);
  assert.equal(process.env.CLAUDE_CODE_OAUTH_TOKEN, undefined);
  const cmd = (...args) => JSON.parse(execFileSync(ip, ["-j", ...args], { encoding: "utf8" }));
  const links = cmd("link", "show");
  assert.deepEqual(links.map((link) => link.ifname), ["lo"]);
  assert(links[0].flags.includes("UP"));
  assert.deepEqual(cmd("-4", "route", "show"), []);
  assert.deepEqual(cmd("-6", "route", "show"), []);
  const v4 = await connectError("192.0.2.1");
  const v6 = await connectError("2001:db8::1");
  assert.equal(v4, "ENETUNREACH");
  assert.equal(v6, "ENETUNREACH");
  const control = createServer((_, res) => res.end("ok"));
  await new Promise((resolve) => control.listen(0, "127.0.0.1", resolve));
  try {
    const received = await fetch(`http://127.0.0.1:${control.address().port}`);
    assert.equal(await received.text(), "ok");
  } finally {
    await new Promise((resolve) => control.close(resolve));
  }
  log("isolation_pass", { links: ["lo"], route4: 0, route6: 0, loopback: true, v4, v6 });
}

const abort = new AbortController();
const until = async (condition, maxMs, label) => {
  const end = performance.now() + maxMs;
  while (!condition()) {
    assert(performance.now() < end, `watchdog: ${label}`);
    await sleep(10);
  }
};

async function run() {
  await assertIsolated();
  const { query, createSdkMcpServer, tool } = await import("/packages/sdk/sdk.mjs");
  const { version, claudeCodeVersion } = JSON.parse(readFileSync("/packages/sdk/package.json", "utf8"));
  const cliEnv = { ...process.env, LD_LIBRARY_PATH: process.env.GATE_CLI_LIBRARY_PATH };
  delete cliEnv.GATE_CLI_LIBRARY_PATH;
  const cliVersion = execFileSync(cli, ["--version"], { encoding: "utf8", env: cliEnv }).trim();
  assert.equal(version, "0.3.329");
  assert.equal(claudeCodeVersion, "2.1.329");
  assert.match(cliVersion, /^2\.1\.329\b/);
  log("pin", { sdk: version, cli: cliVersion, node: process.version, mode,
    timeout: mode === "default" ? null : timeout, holdMs, killDelay });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const mcp = createSdkMcpServer({
    name: "evorch",
    alwaysLoad: true,
    ...(mode !== "default" ? { timeout } : {}),
    tools: [tool("hold", "A synthetic deferred result with no side effects.", {}, async (args, extra) => {
      const id = extra?._meta?.["claudecode/toolUseId"];
      const at = performance.now();
      readyAt ??= at;
      callbacks.push({ id, at, priorReturns: returned.length });
      log("mcp_callback", { id, metaKeys: Object.keys(extra?._meta ?? {}),
        count: callbacks.length, priorReturns: returned.length });
      if (mode !== "batch") return pending;
      await until(() => released, 10_000, "host result permission");
      const call = completions[0].calls.find((c) => c.id === id);
      assert(call, "MCP metadata lacks the expected Claude tool-use ID");
      assert.equal(call.name, toolName);
      assert.deepEqual(call.input, args);
      assert(!returned.includes(id), "duplicate MCP callback");
      returned.push(id);
      log("mcp_return", { id });
      return { content: [{ type: "text", text: results.get(id) }] };
    })],
  });
  const hooks = {
    PostToolUseFailure: [{ hooks: [async (input) => {
      const isTimeout = /timed out|MCP tool timeout/i.test(input.error ?? "");
      log("failure_hook", { id: input.tool_use_id, isTimeout });
      if (isTimeout) {
        assert.equal(input.tool_name, toolName);
        assert(callbacks.some((c) => c.id === input.tool_use_id));
        timeoutAt = performance.now();
        if (mode === "guard") {
          abort.abort();
          return pending;
        }
        if (mode === "hard-kill") {
          // SDK abort delivers EOF first. Kill before either EOF or hook ACK.
          if (killDelay) await sleep(killDelay);
          log("kill_from_unacked_hook", { nextRequests: requests.length - 1 });
          assert.equal(requests.length, 1, "unanswered failure hook did not block continuation");
          assert.equal(cliProcess?.kill("SIGKILL"), true);
          return pending;
        }
      }
      return {};
    }] }],
  };

  q = query({
    prompt: (async function* () {
      yield { type: "user", message: { role: "user", content: marker },
        parent_tool_use_id: null, session_id: "" };
      await pending; // Keep stream input open for the duration of the experiment.
    })(),
    options: {
      abortController: abort,
      cwd: "/scratch/work", pathToClaudeCodeExecutable: cli,
      env: { ...cliEnv, ANTHROPIC_BASE_URL: origin,
        CLAUDE_CODE_OAUTH_TOKEN: "offline-dummy",
        DISABLE_AUTOUPDATER: "1", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        DISABLE_AUTO_COMPACT: "1", ENABLE_TOOL_SEARCH: "false",
        ...(mode === "batch" ? { CLAUDE_CODE_MAX_TOOL_USE_CONCURRENCY: "1" } : {}) },
      model: "claude-sonnet-4-6",
      tools: [], strictMcpConfig: true, settingSources: [], persistSession: false,
      mcpServers: { evorch: mcp }, allowedTools: [toolName],
      includePartialMessages: true, hooks,
      systemPrompt: "Synthetic offline test.",
      stderr: (s) => log("cli_stderr", { bytes: s.length }),
      ...(mode === "hard-kill" ? {
        spawnClaudeCodeProcess: ({ command, args, cwd, env }) => {
          assert.equal(command, cli);
          cliProcess = spawn(command, args, { cwd, env, stdio: ["pipe", "pipe", "ignore"] });
          cliProcess.once("exit", (_, signal) => {
            killerSignal = signal;
            log("cli_exit", { signal });
          });
          return cliProcess;
        },
      } : {}),
    },
  });
  let ended = false;
  let endedUnexpectedly = false;
  let resultSeen = false;
  let active;
  const ingest = (async () => {
    try {
      for await (const m of q) {
        if (m.type === "system" && m.subtype === "init") {
          log("init", { tools: m.tools, mcp: m.mcp_servers?.map((s) => ({ name: s.name, status: s.status })) });
        } else if (m.type === "assistant") {
          const uses = m.message.content.filter((b) => b.type === "tool_use");
          log("assistant", { id: m.message.id, stop: m.message.stop_reason, ids: uses.map((b) => b.id) });
          if (uses.length) {
            assert.equal(m.message.id, active?.id, "finalized tool must belong to the open assistant batch");
            for (const use of uses) {
              assert(!active.calls.some((call) => call.id === use.id), "duplicate finalized tool ID");
              active.calls.push(use);
            }
          }
        } else if (m.type === "stream_event") {
          if (m.event.type === "message_start") {
            assert(!active);
            active = { id: m.event.message.id, calls: [] };
            log("message_start", { id: active.id });
          } else if (m.event.type === "message_delta") {
            if (m.event.delta.stop_reason) active.stop = m.event.delta.stop_reason;
            log("message_delta", { stop: active.stop });
          } else if (m.event.type === "message_stop") {
            log("message_stop", { id: active.id, stop: active.stop });
            if (active.stop === "tool_use") {
              assert(active.calls.length > 0);
              completions.push(active);
              log("completed_tool_use", { ids: active.calls.map((call) => call.id) });
            }
            active = undefined;
          }
        } else if (m.type === "user") {
          const content = m.message.content;
          if (Array.isArray(content)) log("sdk_user", {
            toolResults: content.filter((b) => b.type === "tool_result").map((b) => ({ id: b.tool_use_id, error: b.is_error })),
          });
        } else if (m.type === "result") {
          resultSeen = true;
          log("sdk_result", { subtype: m.subtype, error: m.is_error });
          if (mode === "batch") {
            assert.equal(m.subtype, "success");
            assert.equal(m.is_error, false);
          }
        }
      }
    } catch (e) {
      endedUnexpectedly = !abort.signal.aborted && killerSignal !== "SIGKILL";
      log("sdk_stream_error", { type: e.name, expected: !endedUnexpectedly });
    } finally {
      ended = true;
      log("sdk_stream_end");
    }
  })();

  await until(() => callbacks.length > 0 || ended || resultSeen || oracleErrors.length, 15_000, "first MCP callback");
  assert(callbacks.length > 0, "did not reach first MCP callback");
  if (mode === "batch") {
    await until(() => completions.length || ended, 2000, "whole assistant batch while first MCP call is pending");
    assert.deepEqual(completions.map((completion) => completion.calls), [modelCalls]);
    await sleep(holdMs);
    assert.equal(callbacks.length, 1, "serialization control did not exercise the sequential path");
    assert.equal(requests.length, 1);
    assert.deepEqual(returned, []);
    for (const call of [...completions[0].calls].reverse()) {
      results.set(call.id, `host-result::${call.id}`);
    }
    released = true;
    log("host_authorized", { resultStorageOrder: [...results.keys()] });
    await until(() => resultSeen || ended, 5000, "SDK final result");
    assert(resultSeen);
    assert.equal(completions.length, 1);
    assert.equal(requests.length, 2);
    assert.equal(callbacks.length, 2);
    assert.equal(callbacks[1].priorReturns, 1);
    assert.deepEqual(returned, modelCalls.map((call) => call.id));
  } else {
    await sleep(holdMs);
  }
  const observedFailure = timeoutAt !== undefined;
  log("summary", { heldMs: Math.round(performance.now() - readyAt),
    nextRequests: requests.length - 1, mcpCalls: callbacks.length, observedFailure, ended,
    completions: completions.length, released,
    timeoutAfterCallbackMs: observedFailure ? Math.round(timeoutAt - readyAt) : undefined,
    firstContinuationMs: requests[1] && Math.round(requests[1].at - readyAt) });
  assert.deepEqual(oracleErrors, []);
  assert(!endedUnexpectedly);
  if (mode === "guard" || mode === "hard-kill") {
    assert(observedFailure && ended, "timeout not detected or SDK stream did not close");
    if (mode === "hard-kill") assert.equal(killerSignal, "SIGKILL");
    assert.equal(requests.length - 1, 0);
    assert.equal(callbacks.length, 1);
    assert(!released);
    assert.deepEqual(returned, []);
  } else if (mode === "observe") {
    assert(observedFailure, "missing positive timeout control");
    assert.equal(requests.length, 2);
    assert.deepEqual(requests[1].toolResults.map((r) => [r.tool_use_id, r.is_error]), [[modelCalls[0].id, true]]);
  } else if (mode === "default") {
    assert.equal(requests.length - 1, 0);
    assert.equal(callbacks.length, 1);
    assert(!ended && !observedFailure && !resultSeen);
  }
  abort.abort();
  q.close();
  await ingest;
}

try {
  await run();
} finally {
  abort.abort();
  q?.close();
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
}
