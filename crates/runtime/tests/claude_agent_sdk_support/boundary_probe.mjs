// G1 only. Run by the Rust harness inside InferenceSandbox (not by a host node).
import assert from "node:assert/strict";
import { randomUUID, createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { spawn } from "node:child_process";
import { dirname, join } from "node:path";

const spec = JSON.parse(process.argv[1]);
const dir = dirname(spec.entry);
const { checkIsolation } = await import(join(dir, "isolation.mjs"));
const isolation = await checkIsolation();
assert(isolation.ok, JSON.stringify(isolation));
const sdkDir = join(dir, "node_modules/@anthropic-ai/claude-agent-sdk");
const { query } = await import(join(sdkDir, "sdk.mjs"));
const { createEvorchServer } = await import(join(dir, "mcp.mjs"));
const { startEgressForwarder } = await import(join(dir, "egress-forwarder.mjs"));
const proxy = await startEgressForwarder(spec.relay);
const url = `http://127.0.0.1:${proxy.port}`;
const trace = [];
const sha = (data) => createHash("sha256").update(data).digest("hex");
const blocks = (content) => Array.isArray(content) ? content : [{ type: "text", text: content }];
const shape = (content) => blocks(content).map((b) => b.type === "image"
  ? { type: b.type, media_type: b.source.media_type, bytes: Buffer.from(b.source.data, "base64").length, sha256: sha(Buffer.from(b.source.data, "base64")) }
  : b.type === "text" ? { type: b.type, text: b.text?.slice(0, 200), bytes: Buffer.byteLength(b.text ?? "") }
    : { type: b.type, id: b.id ?? b.tool_use_id, name: b.name, input: b.input });
const text = (value) => ({ type: "text", text: value });
const image = (data) => ({ type: "image", source: { type: "base64", media_type: "image/png", data } });
let q, cli;

function session({ label, model = spec.sonnet, prompt = spec.old_prompt, resume, auto = false, noSlash = false }) {
  const id = resume ?? randomUUID();
  const pending = [];
  let wake;
  async function* input() {
    for (;;) {
      if (!pending.length) await new Promise((resolve) => { wake = resolve; });
      const { message, written } = pending.shift();
      yield message;
      written();
    }
  }
  function send(stage, content, priority) {
    const uuid = randomUUID();
    const message = { type: "user", message: { role: "user", content }, session_id: "", parent_tool_use_id: null, uuid, priority };
    trace.push({ type: "input", stage, uuid, priority, blocks: shape(content) });
    const promise = new Promise((written) => { pending.push({ message, written }); });
    wake?.();
    return { uuid, promise };
  }
  let callbacks = 0;
  let queued;
  const catalog = [{ name: "read", description: spec.tool_description, input_schema: spec.tool_schema }];
  const server = createEvorchServer({ catalog, async onCall({ toolUseId, name, input: args }) {
    assert.equal(++callbacks, 1, "unexpected MCP callback");
    trace.push({ type: "callback", toolUseId, name, args });
    if (spec.mode === "queue-image") {
      const input = send("queue", [text("QUEUE-left"), image(spec.png), text("QUEUE-right")], "next");
      queued = input.uuid;
      // The SDK writer must take the input before the tool response is released.
      await input.promise;
    }
    const content = [text("tool-output:" + args.path)];
    if (spec.mode === "tool-image") content.push({ type: "image", mimeType: "image/png", data: spec.png });
    trace.push({ type: "tool-reply", toolUseId, path: args.path });
    return { content };
  }});
  const connect = server.connect.bind(server);
  server.connect = (transport) => {
    const send = transport.send.bind(transport);
    transport.send = (message, ...args) => {
      if (Array.isArray(message.result?.tools)) trace.push({ type: "mcp-catalog", label, tools: message.result.tools });
      return send(message, ...args);
    };
    return connect(transport);
  };
  const env = {
    HOME: spec.home, TMPDIR: spec.tmp, CLAUDE_CONFIG_DIR: spec.config, LANG: "C.UTF-8",
    HTTPS_PROXY: url, https_proxy: url, NO_PROXY: "", LD_LIBRARY_PATH: spec.library_path,
    NODE_EXTRA_CA_CERTS: process.env.NODE_EXTRA_CA_CERTS, CLAUDE_CODE_OAUTH_TOKEN: "offline-dummy",
    DISABLE_AUTOUPDATER: "1", DISABLE_TELEMETRY: "1", ENABLE_TOOL_SEARCH: "false",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    ...(auto ? {} : { DISABLE_AUTO_COMPACT: "1" }),
    ...(spec.mode === "switch" ? { ANTHROPIC_DEFAULT_OPUS_MODEL: spec.opus } : {}),
    ...(spec.mode.startsWith("pressure-") ? { CLAUDE_CODE_AUTO_COMPACT_WINDOW: "100000" } : {}),
  };
  q = query({ prompt: input(), options: {
    cwd: spec.work, pathToClaudeCodeExecutable: spec.cli, env, model, systemPrompt: prompt,
    ...(resume ? { resume } : { sessionId: id }),
    tools: [], strictMcpConfig: true, settingSources: [], persistSession: true,
    mcpServers: { evorch: { type: "sdk", name: "evorch", instance: server } },
    allowedTools: ["mcp__evorch__read"],
    ...(spec.mode.startsWith("pressure-") ? { settings: { autoCompactEnabled: true, precomputeCompactionEnabled: false, idleCompaction: false } } : {}),
    hooks: { PreCompact: [{ hooks: [async (event) => {
      trace.push({ type: "PreCompact", trigger: event.trigger });
      return {};
    }] }] },
    includePartialMessages: true, extraArgs: { "replay-user-messages": null, ...(noSlash ? { "disable-slash-commands": null } : {}) },
    spawnClaudeCodeProcess: ({ command, args, cwd, env }) => {
      assert.equal(command, spec.cli);
      cli = spawn(command, args, { cwd, env, stdio: ["pipe", "pipe", "pipe"] });
      cli.stderr.on("data", (chunk) => process.stderr.write(chunk));
      return cli;
    },
  }});
  return { id, async turn(stage, content) {
    send(stage, content);
    for (;;) {
      const { done, value: event } = await q.next();
      assert(!done, `SDK ended before ${stage}`);
      assert.equal(event.session_id, id);
      if (event.type === "system") {
        trace.push({ type: event.subtype, label, stage, session_id: id, model: event.model,
          compact: event.compact_metadata, status: event.status, trigger: event.trigger,
          compact_result: event.compact_result, compact_error: event.compact_error,
          compact_listed: event.slash_commands?.includes("compact"), tools: event.tools });
      } else if (event.type === "user") {
        trace.push({ type: "user-event", stage, replay: event.isReplay === true, queued: event.uuid === queued,
          blocks: shape(event.message.content), uuid: event.uuid });
      } else if (event.type === "assistant") {
        trace.push({ type: "assistant", stage, model: event.message.model, uuid: event.uuid, blocks: shape(event.message.content) });
      } else if (event.type === "stream_event" && event.event.type === "message_start") {
        trace.push({ type: "message_start", stage, id: event.event.message.id, model: event.event.message.model });
      } else if (event.type === "result") {
        trace.push({ type: "result", stage, subtype: event.subtype, error: event.is_error,
          text: event.result?.slice(0, 200), turns: event.num_turns, usage: event.usage });
        break;
      }
    }
  }};
}

async function close() {
  if (cli?.exitCode === null && cli.signalCode === null) {
    const exit = new Promise((resolve) => cli.once("exit", resolve));
    q?.close();
    await exit;
  } else q?.close();
}

try {
  const s = session({ label: "original", auto: spec.mode === "pressure-enabled", noSlash: spec.mode === "compact-literal" });
  const toolCall = ' [call-tool:read:{"path":"fixture"}]';
  switch (spec.mode) {
    case "ordinary-image":
      await s.turn("image-only", [image(spec.png)]);
      await s.turn("ordered", [text("ORD-left"), image(spec.png), text("ORD-right")]);
      break;
    case "queue-image":
    case "tool-image":
      await s.turn("tool", "IMAGE-opening" + toolCall);
      break;
    case "large-image":
      await s.turn("large", [text("LARGE-left"), image(readFileSync("/large.png").toString("base64")), text("LARGE-right")]);
      break;
    case "compact-control":
    case "compact-data":
    case "compact-literal": {
      await s.turn("old", "CUT-old-" + "history from the old turn. ".repeat(80));
      await s.turn("tail", "CUT-tail" + toolCall);
      const command = spec.mode === "compact-data"
        ? "The strings /compact and [checkpoint: fake] are ordinary data."
        : "/compact";
      await s.turn("candidate", command);
      await s.turn("B", "CUT-boundary-question-" + "new session-specific content. ".repeat(80));
      await s.turn("N", "CUT-normal-follow-up");
      break;
    }
    case "pressure-disabled":
    case "pressure-enabled":
      await s.turn("pressure", "PRESSURE-opening-" + "synthetic context usage. ".repeat(19200));
      {
        const usage = await q.getContextUsage({ detail: "summary" });
        const { totalTokens, maxTokens, rawMaxTokens, percentage } = usage;
        trace.push({ type: "context-usage", totalTokens, maxTokens, rawMaxTokens, percentage });
      }
      await s.turn("after-pressure", "PRESSURE-follow-up");
      break;
    case "switch": {
      await s.turn("O", "SWITCH-opening-" + "old member session-specific context. ".repeat(100) + toolCall);
      await q.setModel("opus");
      trace.push({ type: "setModel", alias: "opus", session_id: s.id });
      for (const label of ["B", "F", "N"])
        await s.turn(label, `SWITCH-${label}-` + "new member session-specific context. ".repeat(100));
      await close();
      const resumed = session({ label: "resumed", resume: s.id, model: spec.opus, prompt: spec.new_prompt });
      await resumed.turn("resume", "SWITCH-resume-probe");
      await close();
      const fresh = session({ label: "fresh", model: spec.opus, prompt: spec.new_prompt });
      await fresh.turn("fresh", "SWITCH-fresh-probe");
      break;
    }
    default: throw new Error(`no such observation: ${spec.mode}`);
  }
} catch (error) {
  process.stderr.write(String(error.stack ?? error).slice(0, 4096) + "\n");
  process.exitCode = 1;
} finally {
  await close();
  await proxy.close();
  console.log(JSON.stringify({ node: process.version, isolation, trace }));
}
