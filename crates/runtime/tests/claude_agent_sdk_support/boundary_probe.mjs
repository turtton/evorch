// Boundary observations only. Run by the Rust harness inside InferenceSandbox.
import assert from "node:assert/strict";
import { randomUUID, createHash } from "node:crypto";
import { readFileSync, watch } from "node:fs";
import { spawn } from "node:child_process";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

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
const rawPressure = ["pressure-enabled", "pressure-disabled"].includes(spec.mode);
const sha = (data) => createHash("sha256").update(data).digest("hex");
const blocks = (content) => Array.isArray(content) ? content : [{ type: "text", text: content }];
const shape = (content) => blocks(content).map((b) => b.type === "image"
  ? { type: b.type, media_type: b.source.media_type, bytes: Buffer.from(b.source.data, "base64").length, sha256: sha(Buffer.from(b.source.data, "base64")) }
  : b.type === "text" ? { type: b.type, text: b.text?.slice(0, 200), bytes: Buffer.byteLength(b.text ?? "") }
    : { type: b.type, id: b.id ?? b.tool_use_id, name: b.name, input: b.input });
const text = (value) => ({ type: "text", text: value });
const image = (data) => ({ type: "image", source: { type: "base64", media_type: "image/png", data } });
let q, cli;
let checkpointReader, checkpointLines;

// The Rust TLS mock counts requests independently before it acknowledges the checkpoint.
// The acknowledgement carries that count back, so the probe can report it in its trace.
async function checkpoint(name, info) {
  checkpointReader ??= createInterface({ input: process.stdin });
  checkpointLines ??= checkpointReader[Symbol.asyncIterator]();
  console.log(JSON.stringify({ checkpoint: name, info }));
  const ack = await checkpointLines.next();
  const { requests } = JSON.parse(ack.value);
  assert(Number.isInteger(requests), ack.value);
  return requests;
}

async function waitForResumeCatalog(query) {
  const deadline = AbortSignal.timeout(5000);
  let servers;
  const ready = async () => {
    while (!deadline.aborted) {
      servers = await query.mcpServerStatus();
      const [server] = servers;
      if (servers.length === 1 && server.name === "evorch" && server.status === "connected"
          && server.tools?.length === 1 && server.tools[0].name === "read") return true;
      await delay(10);
    }
    return false;
  };
  const connected = await Promise.race([
    ready(),
    new Promise((resolve) => deadline.addEventListener("abort", () => resolve(false), { once: true })),
  ]);
  assert(connected, `resumed MCP catalog did not become ready: ${JSON.stringify(servers)}`);
}

function pendingOnDisk(id, callId) {
  const file = join(spec.config, "projects/-work", `${id}.jsonl`);
  return new Promise((resolve, reject) => {
    const listener = watch(dirname(file), () => inspect());
    listener.on("error", reject);
    function inspect() {
      try {
        const data = readFileSync(file, "utf8");
        const rows = data.slice(0, data.lastIndexOf("\n") + 1).trim().split("\n").filter(Boolean).map(JSON.parse);
        const history = rows.filter((row) => ["user", "assistant"].includes(row.type));
        const has = (type, key) => history.some((row) => Array.isArray(row.message?.content)
          && row.message.content.some((b) => b.type === type && b[key] === callId));
        assert(!has("tool_result", "tool_use_id"), "copy already holds a result for the call");
        if (!has("tool_use", "id")) return;
        const tail = history.at(-1);
        assert.equal(tail.type, "assistant");
        assert(tail.message.content.some((b) => b.type === "tool_use" && b.id === callId));
        listener.close();
        resolve({ file, sha256: sha(data), tail: shape(tail.message.content) });
      } catch (error) {
        if (error.code === "ENOENT") return;
        listener.close();
        reject(error);
      }
    }
    inspect();
  });
}

function toolServer(label, dispatch) {
  let callbacks = 0;
  const catalog = [{ name: "read", description: spec.tool_description, input_schema: spec.tool_schema }];
  return createEvorchServer({ catalog, async onCall({ toolUseId, name, input: args }) {
    // Even when MCP converts the rejection to a JSON-RPC error, Rust must see the attempt.
    trace.push({ type: "callback", label, toolUseId, name, args });
    assert.equal(++callbacks, 1, "unexpected MCP callback");
    return dispatch({ toolUseId, name, args });
  }});
}

async function replayAfterNewCallback() {
  // Inject only MCP requests, not a second inference or a fabricated SDK observation.
  const originalId = "toolu_mock2a";
  const newId = "toolu_mock3a";
  for (const [label, ids] of [["original", [originalId]], ["resumed", [newId, originalId]]]) {
    let dispatched = 0;
    const server = toolServer(label, () => {
      dispatched++;
      return { content: [] };
    });
    let reply;
    const transport = { send: (response) => reply(response) };
    await server.connect(transport);
    for (const [id, toolUseId] of ids.entries()) {
      const response = Promise.withResolvers();
      reply = response.resolve;
      transport.onmessage({ jsonrpc: "2.0", id, method: "tools/call", params: {
        name: "read", arguments: { path: "fixture" }, _meta: { "claudecode/toolUseId": toolUseId },
      } });
      const result = await response.promise;
      if (id === 0) assert.deepEqual(result.result, { content: [] });
      else assert.equal(result.error?.code, -32603);
    }
    assert.equal(dispatched, 1);
    await server.close();
  }
}

function session({ label, model = spec.sonnet, prompt = spec.old_prompt, resume, auto = false, noSlash = false,
    unsnapshotted = false, interrupted = false, onTool }) {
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
  let queued;
  const server = toolServer(label, async ({ toolUseId, name, args }) => {
    if (onTool) return onTool({ toolUseId, name, args });
    trace.push({ type: "host-dispatch", label, toolUseId });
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
  });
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
    ...(spec.mode.startsWith("switch") ? { ANTHROPIC_DEFAULT_OPUS_MODEL: spec.opus } : {}),
    ...(interrupted ? { CLAUDE_CODE_RESUME_INTERRUPTED_TURN: "1", CLAUDE_CODE_RESUME_REASON: "checkpoint_restore" } : {}),
    ...(rawPressure ? { CLAUDE_CODE_AUTO_COMPACT_WINDOW: "100000" } : {}),
  };
  q = query({ prompt: input(), options: {
    cwd: spec.work, pathToClaudeCodeExecutable: spec.cli, env, model,
    systemPrompt: unsnapshotted ? { type: "custom", prompt, snapshot: false } : prompt,
    ...(resume ? { resume } : { sessionId: id }),
    tools: [], strictMcpConfig: true, settingSources: [], persistSession: true,
    mcpServers: { evorch: { type: "sdk", name: "evorch", instance: server } },
    allowedTools: ["mcp__evorch__read"],
    ...(rawPressure ? { settings: { autoCompactEnabled: true, precomputeCompactionEnabled: false, idleCompaction: false } } : {}),
    hooks: { PreCompact: [{ hooks: [async (event) => {
      trace.push({ type: "PreCompact", trigger: event.trigger });
      return {};
    }] }] },
    includePartialMessages: true, extraArgs: { "replay-user-messages": null, ...(noSlash ? { "disable-slash-commands": null } : {}) },
    spawnClaudeCodeProcess: ({ command, args, cwd, env }) => {
      assert.equal(command, spec.cli);
      if (interrupted) {
        assert.equal(env.CLAUDE_CODE_RESUME_INTERRUPTED_TURN, "1");
        assert.equal(env.CLAUDE_CODE_RESUME_REASON, "checkpoint_restore");
        trace.push({ type: "resume-environment", reason: env.CLAUDE_CODE_RESUME_REASON });
      }
      cli = spawn(command, args, { cwd, env, stdio: ["pipe", "pipe", "pipe"] });
      cli.stderr.on("data", (chunk) => process.stderr.write(chunk));
      return cli;
    },
  }});
  return { id, send, async turn(stage, content) {
    if (content !== undefined) send(stage, content);
    for (;;) {
      const { done, value: event } = await q.next();
      assert(!done, `SDK ended before ${stage}`);
      assert.equal(event.session_id, id);
      if (event.type === "system") {
        trace.push({ type: event.subtype, label, stage, session_id: id, model: event.model,
          compact: event.compact_metadata, status: event.status, trigger: event.trigger,
          compact_result: event.compact_result, compact_error: event.compact_error,
          compact_listed: event.slash_commands?.includes("compact"), slash_commands: event.slash_commands, tools: event.tools,
          resume_held_for_plan: event.resume_held_for_plan });
      } else if (event.type === "user") {
        trace.push({ type: "user-event", stage, replay: event.isReplay === true, queued: event.uuid === queued,
          blocks: shape(event.message.content), uuid: event.uuid });
      } else if (event.type === "assistant") {
        trace.push({ type: "assistant", stage, model: event.message.model, uuid: event.uuid, blocks: shape(event.message.content),
          resume_reason: event.resume_reason, user_message_uuid: event.user_message_uuid });
      } else if (event.type === "stream_event" && event.event.type === "message_start") {
        trace.push({ type: "message_start", stage, id: event.event.message.id, model: event.event.message.model });
      } else if (event.type === "result") {
        trace.push({ type: "result", stage, subtype: event.subtype, error: event.is_error,
          text: event.result?.slice(0, 200), turns: event.num_turns, usage: event.usage,
          resume_reason: event.resume_reason, user_message_uuid: event.user_message_uuid });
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

async function crash() {
  const exit = new Promise((resolve) => cli.once("exit", resolve));
  assert(cli.kill("SIGKILL"));
  await exit;
}

// The sample as the string a text-only client sends, or as ordered blocks: alone, beside an
// image or another text, first or last.
function slashContent() {
  switch (spec.shape) {
    case "string": return spec.sample;
    case "blocks": return [text(spec.sample)];
    case "text-image": return [text(spec.sample), image(spec.png)];
    case "image-text": return [image(spec.png), text(spec.sample)];
    case "text-text": return [text(spec.sample), text("TAIL-after")];
    case "lead-text": return [text("LEAD-before"), text(spec.sample)];
    default: throw new Error(`no such shape: ${spec.shape}`);
  }
}

// What the stream says about one event, for the slash observations: which events exist,
// not what they mean. Streamed deltas are left out; message_start marks one model request.
function describeEvent(stage, event) {
  const row = { type: "sdk-event", stage, kind: event.type, subtype: event.subtype, session_id: event.session_id };
  if (event.type === "command_lifecycle") {
    Object.assign(row, { command_uuid: event.command_uuid, state: event.state });
  } else if (event.type === "user") {
    Object.assign(row, { replay: event.isReplay === true, synthetic: event.isSynthetic === true,
      uuid: event.uuid, parent: event.parent_tool_use_id, blocks: shape(event.message.content) });
  } else if (event.type === "assistant") {
    Object.assign(row, { model: event.message.model, blocks: shape(event.message.content) });
  } else if (event.type === "result") {
    Object.assign(row, { result_subtype: event.subtype, error: event.is_error, text: event.result?.slice(0, 300), turns: event.num_turns });
  } else if (event.type === "system") {
    Object.assign(row, { state: event.state, status: event.status, compact: event.compact_metadata, trigger: event.trigger,
      content: typeof event.content === "string" ? event.content.slice(0, 300) : undefined, keys: Object.keys(event) });
  } else if (event.type === "stream_event") {
    if (event.event.type !== "message_start") return undefined;
    row.message_id = event.event.message.id;
  }
  return row;
}

// Read events until the CLI reports `completed` for every input the caller waits on: the end
// of whatever each input did. `required` is evaluated again after every event.
async function drainEvents(stage, required) {
  const completed = new Set();
  for (;;) {
    const { done, value: event } = await q.next();
    assert(!done, `SDK ended during ${stage}`);
    if (spec.debug) process.stderr.write(`event ${stage}: ${JSON.stringify(event).slice(0, 600)}\n`);
    const row = describeEvent(stage, event);
    if (row) trace.push(row);
    if (event.type === "command_lifecycle" && event.state === "completed") completed.add(event.command_uuid);
    if (required().every((uuid) => completed.has(uuid))) return;
  }
}

try {
  const toolCall = ' [call-tool:read:{"path":"fixture"}]';
  const held = Promise.withResolvers();
  let s;
  let queuedSample;
  const slashQueued = spec.mode === "slash" && spec.delivery === "queue";
  s = ["interrupted-callback-mutation", "kill-new"].includes(spec.mode) ? null : session({
    label: "original", auto: spec.mode === "pressure-enabled" || spec.mode === "pressure-product-enabled", noSlash: spec.mode === "compact-literal",
    unsnapshotted: spec.mode === "switch-snapshot-start",
    onTool: ["interrupted", "kill-old"].includes(spec.mode) ? (call) => {
      held.resolve(call);
      return new Promise(() => {}); // No host result, not even an error, before the interruption.
    } : slashQueued ? async ({ toolUseId, args }) => {
      trace.push({ type: "host-dispatch", label: "original", toolUseId });
      // The SDK writer must take the queued sample before the tool result is released.
      const input = s.send("sample", slashContent(), "next");
      queuedSample = input.uuid;
      await input.promise;
      return { content: [text("tool-output:" + args.path)] };
    } : undefined });
  switch (spec.mode) {
    case "interrupted-callback-mutation":
      await replayAfterNewCallback();
      break;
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
    case "pressure-product-disabled":
    case "pressure-product-enabled":
      // The product bridge's own environment and options, with the automatic compaction as the
      // product sets it (disabled) or as the CLI defaults (enabled): the same inputs the product
      // test sends, then two small ones.
      for (const [n, repeats] of spec.repeats.entries())
        await s.turn(`pressure-${n}`, `PRESSURE-input-${n} ` + "synthetic context usage. ".repeat(repeats + (n === 0 ? spec.padding : 0)));
      await s.turn("after-pressure-1", "PRESSURE-follow-up-1");
      await s.turn("after-pressure-2", "PRESSURE-follow-up-2");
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
    case "switch-snapshot-resume":
    case "switch-snapshot-start":
    case "switch-snapshot-control": {
      await s.turn("O", "SNAP-opening-" + "old member session content. ".repeat(100) + toolCall);
      await close();
      const control = spec.mode === "switch-snapshot-control";
      const resumed = session({ label: "resumed", resume: s.id,
        model: control ? spec.sonnet : spec.opus, prompt: spec.new_prompt, unsnapshotted: true });
      if (control) {
        await q.initializationResult();
        await q.setModel("opus");
        trace.push({ type: "setModel", alias: "opus", session_id: s.id });
      }
      for (const stage of ["B", "F", "N"]) {
        await resumed.turn(stage, `SNAP-${stage}-` + "new member session content. ".repeat(100));
      }
      break;
    }
    case "interrupted": {
      await s.turn("baseline", "INT-baseline-" + "opened session content. ".repeat(100));
      const pending = s.turn("pending", "INT-pending-" + "pending call session content. ".repeat(100) + toolCall);
      const call = await Promise.race([held.promise, pending.then(() => { throw new Error("turn completed before hold"); })]);
      const copy = await pendingOnDisk(s.id, call.toolUseId);
      await checkpoint("held-copy");
      await crash();
      await pending.catch(() => {});
      q.close();
      assert.equal(sha(readFileSync(copy.file)), copy.sha256);
      trace.push({ type: "pending-copy", session_id: s.id, tail: copy.tail, sha256: copy.sha256 });
      const restarted = Promise.withResolvers();
      const answer = Promise.withResolvers();
      const resumed = session({ label: "resumed", resume: s.id, interrupted: true, async onTool(reissued) {
        await checkpoint("before-host-result");
        restarted.resolve(reissued);
        return answer.promise;
      } });
      await q.initializationResult();
      await checkpoint("resume-initialized");
      // With this pin the spontaneous resume can send its request before MCP is
      // reflected in the catalog. Don't let the offline model's tool_use race
      // registration as well: release only its response after effective readiness.
      // P2 still can't be used in the product: the old call is not reissued.
      await waitForResumeCatalog(q);
      await checkpoint("resume-catalog-ready");
      const resumingTurn = resumed.turn("R");
      const reissued = await Promise.race([restarted.promise, resumingTurn.then(() => null)]);
      if (!reissued || reissued.toolUseId !== call.toolUseId || reissued.name !== call.name
          || JSON.stringify(reissued.args) !== JSON.stringify(call.args)) {
        // A caught callback error or graceful shutdown can make the CLI send a
        // synthetic tool result. Stop without supplying any answer.
        trace.push({ type: "refused-pending-resume", expected: call, actual: reissued });
        await crash();
        await resumingTurn.catch(() => {});
        q.close();
        break;
      }
      trace.push({ type: "saved-result-reply", toolUseId: call.toolUseId });
      answer.resolve({ content: [text("INT-host-confirmed-result")] });
      await resumingTurn;
      await checkpoint("before-host-user-input");
      await resumed.turn("N", "INT-authorized-next-turn");
      break;
    }
    case "kill-old": {
      await s.turn("baseline", "KILL-baseline-" + "opened session content. ".repeat(100));
      const pending = s.turn("pending", "KILL-pending-" + "pending call session content. ".repeat(100) + toolCall);
      const call = await Promise.race([held.promise, pending.then(() => { throw new Error("turn completed before hold"); })]);
      const copy = await pendingOnDisk(s.id, call.toolUseId);
      // The harness kills this whole process group here; nothing below this line runs.
      await checkpoint("held", { session_id: s.id, cli_pid: cli.pid, tool_use_id: call.toolUseId, sha256: copy.sha256, tail: copy.tail });
      throw new Error("the harness did not kill the old session");
    }
    case "kill-new": {
      const fresh = session({ label: "new" });
      assert.notEqual(fresh.id, spec.old_session_id);
      await q.initializationResult();
      // Ready: initialized and idle, with no input yet.
      trace.push({ type: "ready", session_id: fresh.id, requests: await checkpoint("ready", { session_id: fresh.id }) });
      await fresh.turn("B", spec.boundary_text);
      await checkpoint("after-B");
      await fresh.turn("N", spec.next_text);
      await checkpoint("after-N");
      const old = readFileSync(join(spec.config, "projects/-work", `${spec.old_session_id}.jsonl`));
      trace.push({ type: "old-copy", sha256: sha(old) });
      break;
    }
    case "slash-list": {
      const init = await q.initializationResult();
      trace.push({ type: "slash-list", commands: init.commands.map((c) => ({ name: c.name, argumentHint: c.argumentHint, aliases: c.aliases ?? [] })) });
      break;
    }
    case "slash": {
      const old = s.send("old", "SLASH-old-" + "history of the session before the sample. ".repeat(20));
      await drainEvents("old", () => [old.uuid]);
      trace.push({ type: "requests", at: "before-sample", n: await checkpoint("before-sample") });
      // Queued: the sample is sent from inside the tool call, as a user message sent mid-turn.
      const sample = slashQueued ? s.send("open", "SLASH-open" + toolCall) : s.send("sample", slashContent());
      await drainEvents("sample", () => [sample.uuid, ...(queuedSample ? [queuedSample] : [])]);
      trace.push({ type: "requests", at: "after-sample", n: await checkpoint("after-sample") });
      const after = s.send("after", "SLASH-after-ordinary-follow-up");
      await drainEvents("after", () => [after.uuid]);
      trace.push({ type: "requests", at: "after-follow-up", n: await checkpoint("after-follow-up") });
      break;
    }
    default: throw new Error(`no such observation: ${spec.mode}`);
  }
} catch (error) {
  process.stderr.write(String(error.stack ?? error).slice(0, 4096) + "\n");
  process.exitCode = 1;
} finally {
  checkpointReader?.close();
  process.stdin.pause();
  await close();
  await proxy.close();
  console.log(JSON.stringify({ node: process.version, isolation, trace }));
}
