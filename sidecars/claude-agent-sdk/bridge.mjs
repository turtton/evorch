// Resident Claude Agent SDK bridge (ADR 0048). One process per evorch run, started
// by the Rust core inside the product bwrap namespace. It keeps one `query()` and
// its input stream alive, so every turn goes to the same session, and it never
// executes a tool: each MCP call is held until the host sends the result for that
// Claude tool-use ID, after the host has run its own approval and agent loop.
//
// stdin/stdout carry versioned frames only (frames.mjs); stderr is diagnostics.
//
// The CLI child is managed here (`spawnClaudeCodeProcess`) so that it can be
// SIGKILLed *before* the SDK is answered whenever it is about to continue on a
// result the host did not provide. `abort()` cannot do this: it sends EOF first
// and the CLI then issues one more inference (sidecars/claude-agent-sdk/GATE.md).

import { spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { lstatSync, readFileSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { boundaryEnv, checkBoundary, launchEnvHolds, parseBoundary } from "./boundary.mjs";
import { startEgressForwarder } from "./egress-forwarder.mjs";
import { FrameDecoder, PROTOCOL_VERSION, ProtocolError, encodeFrame } from "./frames.mjs";
import { checkIsolation } from "./isolation.mjs";
import { checkAuthorizeUrl, checkCode, classifyLoginEnd, findUrl } from "./login.mjs";
import { apiRetryFrame, modelUsageEntries, rateLimitFrame, searchResultFrame } from "./signals.mjs";
import { accountProof, accountReport, modelEfforts, modelIds, cliExit, diagFatal, fatalFrame, turnErrorText, unansweredCall } from "./redact.mjs";
import { CatalogError, SERVER_NAME, TOOL_PREFIX, createEvorchServer } from "./mcp.mjs";
import { checkLaunch, decideBatch } from "./rejection.mjs";
import {
  InputAssembler,
  ToolResultAssembler,
  protectSlashInput,
  slashCommandNames,
  summarizeBlocks,
  summarizeReplay,
  userContent,
} from "./result-stream.mjs";

const BRIDGE_VERSION = "1";
// The CLI's record of the service's answer about the credential only counts when it is newer than this.
const BRIDGE_STARTED_AT = Date.now();
const PROOF_WAIT_MS = 15_000;
// The CLI's own default (`Im=1e8` in 2.1.329; the bytecode of 2.1.355 has no readable source),
// written out so that no ambient environment variable can change it. The host may lower it for
// tests.
const DEFAULT_MCP_TIMEOUT_MS = 100_000_000;
// The PostToolBatch hook of a rejected batch waits for the host's release for as long as an MCP
// call waits for its result. The unit is seconds (the same 1e8 ms). It is a safety valve only:
// the verdict never depends on it (a timeout would end the turn with no further request).
const BATCH_HOOK_TIMEOUT_SECONDS = 100_000;
const READY_TIMEOUT_MS = 60_000;
const QUEUE_TIMEOUT_MS = 10_000;
const STDERR_RING_BYTES = 8192;
const NO_INTERNAL_RETRY_ENV = {
  CLAUDE_CODE_MAX_RETRIES: "0",
  CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK: "1",
  CLAUDE_CODE_NONSTREAMING_TIMEOUT_RETRIES: "0",
  CLAUDE_CODE_NO_MODEL_FALLBACK: "1",
  CLAUDE_CODE_DISABLE_MODEL_ACCESS_FALLBACK: "1",
  CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK: "1",
  CLAUDE_CODE_DISABLE_REFUSAL_RETRY: "1",
};
const EFFORT_LEVELS = new Set(["low", "medium", "high", "xhigh", "max"]);

// Nothing but frames may reach stdout.
for (const method of ["log", "info", "debug", "warn"]) console[method] = (...args) => console.error(...args);

const here = dirname(fileURLToPath(import.meta.url));
const diag = (message) => process.stderr.write(`[bridge] ${message}\n`);

let cli;
let stopping = false;
let started = false;
let sdkInfo;
// A live (profile) session never puts free text of the CLI or the SDK on the pipe: stderr,
// authentication error bodies and the like can carry credentials or account data. Only the
// closed codes below leave the bridge, each with a fixed message.
let redact = false;
function send(frame) {
  process.stdout.write(encodeFrame(frame));
}

function flush(frame) {
  return new Promise((resolve) => process.stdout.write(encodeFrame(frame), () => resolve()));
}

function killCli() {
  if (cli && cli.exitCode === null && cli.signalCode === null) cli.kill("SIGKILL");
}

// Kill first, report second, exit last. The caller never answers the SDK.
async function die(code, message, detail) {
  if (stopping) return new Promise(() => {});
  stopping = true;
  killCli();
  diag(diagFatal(redact, code, message));
  await flush(fatalFrame(redact, code, message, detail));
  process.exit(code === "isolation_failed" ? 71 : 70);
}

const never = () => new Promise(() => {});

// On macOS the first host frame is `boundary` (ADR 0053 D3); elsewhere there is none.
const DARWIN = process.platform === "darwin";
let boundary = null;

async function main() {
  const decoder = new FrameDecoder();
  let session;
  let query = null;
  let boundaryArrived;
  const boundaryFrame = new Promise((resolve) => {
    boundaryArrived = resolve;
  });
  const handleHostFrame = async (frame) => {
    if (frame.type === "boundary") {
      if (!DARWIN || boundary) throw new ProtocolError("unexpected boundary frame");
      boundary = parseBoundary(frame, PROTOCOL_VERSION);
      boundaryArrived();
      return;
    }
    if (DARWIN && !boundary) throw new ProtocolError(`${frame.type} before boundary`);
    if (frame.type === "start" || frame.type === "login") {
      if (started) throw new ProtocolError("second start frame");
      if (query === null) throw new ProtocolError(`${frame.type} before hello`);
      started = true;
      session = frame.type === "start" ? await startSession(query, frame) : await startLogin(frame);
      return;
    }
    if (!session) throw new ProtocolError(`${frame.type} before start`);
    await session.handle(frame);
  };
  let chain = Promise.resolve();
  process.stdin.on("data", (chunk) => {
    try {
      for (const frame of decoder.push(chunk)) {
        chain = chain.then(() => handleHostFrame(frame)).catch((error) => failFromError(error));
      }
    } catch (error) {
      void failFromError(error);
    }
  });
  // The host went away: nothing can answer a pending call any more.
  process.stdin.on("end", () => {
    if (!stopping) {
      const where = decoder.pending ? "mid-frame" : session?.streamOpen ? "mid-stream" : null;
      void die("host_closed", where ? `host closed ${where}` : "host closed the pipe");
    }
  });

  if (DARWIN) await boundaryFrame;
  const isolation = DARWIN ? await checkBoundary(boundary) : await checkIsolation();
  if (!isolation.ok) {
    await die(
      "isolation_failed",
      DARWIN ? "the macOS boundary does not hold" : "network namespace is not loopback-only",
      isolation,
    );
    return;
  }
  const sdkDir = join(here, "node_modules", "@anthropic-ai", "claude-agent-sdk");
  const sdkPackage = JSON.parse(readFileSync(join(sdkDir, "package.json"), "utf8"));
  // The hash is of the very bytes that are imported: the host judges the pin by it.
  const sdkMjs = join(sdkDir, "sdk.mjs");
  const sdkSha256 = createHash("sha256").update(readFileSync(sdkMjs)).digest("hex");
  ({ query } = await import(pathToFileURL(sdkMjs).href));
  sdkInfo = { sdk: sdkPackage.version, claude_code: sdkPackage.claudeCodeVersion, sdk_sha256: sdkSha256 };
  send({
    type: "hello",
    protocol: PROTOCOL_VERSION,
    bridge: BRIDGE_VERSION,
    node: process.version,
    ...sdkInfo,
    isolation: { interfaces: isolation.interfaces, direct: isolation.direct },
  });
}

// The CLI's way to the relay: on macOS the host's loopback port itself; elsewhere a forwarder on
// the namespace's private loopback that hands each connection to the relay socket.
async function openEgress(relaySocket) {
  if (boundary) return { port: boundary.proxyPort, close: () => {} };
  return startEgressForwarder(relaySocket);
}

// The fields a `start` or `login` frame must carry as non-empty strings: the relay socket only
// where there is no boundary.
function requiredPaths(...keys) {
  return boundary ? keys : [...keys, "relay_socket"];
}

function failFromError(error) {
  const code = error instanceof ProtocolError ? "protocol" : error instanceof CatalogError ? "catalog_rejected" : "bridge_error";
  return die(code, String(error?.message ?? error));
}

// What is mounted at `auth.dir` must be the very directory the host checked, before the CLI exists.
function mountedStoreIsChecked(auth) {
  let mounted;
  try {
    mounted = statSync(auth.dir, { bigint: true });
  } catch {
    return false;
  }
  return mounted.isDirectory() && String(mounted.dev) === auth.dev && String(mounted.ino) === auth.ino;
}

const LOGIN_OUTPUT_BYTES = 16384;

// The sign-in mode (ADR 0048): the bridge runs the pinned CLI's own `auth login --claudeai` over
// the staging store the host mounted, and relays two things: the authorization URL (after the
// closed rule of login.mjs) to the host, and the code the person pasted to the CLI's stdin. It
// reports the end as one of four codes. Nothing the CLI prints leaves as text, and no session,
// SDK query or MCP server exists: the host judges the account afterwards, over its own launch.
async function startLogin(login) {
  if (login.protocol !== PROTOCOL_VERSION) throw new ProtocolError(`unsupported protocol ${login.protocol}`);
  for (const key of requiredPaths("cwd", "config_dir", "home", "tmp_dir")) {
    if (typeof login[key] !== "string" || login[key] === "") throw new ProtocolError(`login.${key} is missing`);
  }
  const cliConfig = login.cli;
  if (!cliConfig || typeof cliConfig.path !== "string" || !cliConfig.path.startsWith("/")) {
    throw new ProtocolError("login.cli.path must be an absolute path");
  }
  const auth = login.auth;
  if (!auth || auth.kind !== "profile" || typeof auth.dir !== "string" || !auth.dir.startsWith("/")) {
    throw new ProtocolError("login.auth must name the staging store");
  }
  if (typeof auth.dev !== "string" || typeof auth.ino !== "string" || !/^[0-9]+$/.test(auth.dev) || !/^[0-9]+$/.test(auth.ino)) {
    throw new ProtocolError("login.auth must name the checked store");
  }
  redact = true;
  if (!mountedStoreIsChecked(auth)) {
    await die("auth_store_changed", "the mounted credential store is not the checked one");
    return never();
  }
  const forwarder = await openEgress(login.relay_socket);
  const proxy = `http://127.0.0.1:${forwarder.port}`;
  // Allowlisted environment only, as a live session has it (no model, no MCP, no max output).
  const env = {
    HOME: login.home,
    TMPDIR: login.tmp_dir,
    CLAUDE_CONFIG_DIR: login.config_dir,
    CLAUDE_SECURESTORAGE_CONFIG_DIR: auth.dir,
    LANG: "C.UTF-8",
    ...boundaryEnv(boundary, login.tmp_dir),
    HTTPS_PROXY: proxy,
    https_proxy: proxy,
    NO_PROXY: "",
    DISABLE_AUTOUPDATER: "1",
    DISABLE_TELEMETRY: "1",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    ...(cliConfig.library_path ? { LD_LIBRARY_PATH: cliConfig.library_path } : {}),
    ...(process.env.NODE_EXTRA_CA_CERTS ? { NODE_EXTRA_CA_CERTS: process.env.NODE_EXTRA_CA_CERTS } : {}),
  };
  let output = "";
  let urlSent = false;
  let codeTaken = false;
  const onOutput = (chunk) => {
    output = (output + chunk.toString("utf8")).slice(-LOGIN_OUTPUT_BYTES);
    if (urlSent || stopping) return;
    // The URL is complete once the line that holds it ended.
    const line = output.split("\n").find((candidate) => findUrl(candidate) !== null && output.includes(`${candidate}\n`));
    if (line === undefined) return;
    const checked = checkAuthorizeUrl(findUrl(line));
    if (checked === null) {
      void die("login_url_invalid", "the CLI printed an authorization URL the bridge does not accept");
      return;
    }
    urlSent = true;
    send({ type: "login_url", url: checked.url });
  };
  if (!launchEnvHolds(boundary, env, login.tmp_dir)) {
    await die("isolation_failed", "the sign-in CLI would not run with the stand-in on its PATH");
    return never();
  }
  cli = spawn(cliConfig.path, ["auth", "login", "--claudeai"], { cwd: login.cwd, env, stdio: ["pipe", "pipe", "pipe"] });
  cli.stdout.on("data", onOutput);
  cli.stderr.on("data", onOutput);
  // A write to a CLI that already ended is the CLI's end, not an error of the pipe.
  cli.stdin.on("error", () => {});
  cli.once("exit", (exitCode, signal) => {
    if (stopping) return;
    stopping = true;
    forwarder.close();
    void flush({ type: "login_done", outcome: classifyLoginEnd(exitCode, signal, output) }).then(() => process.exit(0));
  });
  return {
    streamOpen: false,
    async handle(frame) {
      switch (frame.type) {
        case "login_code": {
          if (!urlSent) throw new ProtocolError("login_code before login_url");
          if (codeTaken) throw new ProtocolError("second login_code");
          if (!checkCode(frame.code)) throw new ProtocolError("login_code is malformed");
          codeTaken = true;
          cli.stdin.write(`${frame.code}\n`);
          return;
        }
        case "shutdown": {
          stopping = true;
          forwarder.close();
          if (cli && cli.exitCode === null && cli.signalCode === null) killCli();
          await flush({ type: "bye" });
          process.exit(0);
          return;
        }
        default:
          throw new ProtocolError(`unknown host frame ${frame.type}`);
      }
    },
  };
}

async function startSession(query, start) {
  if (start.protocol !== PROTOCOL_VERSION) throw new ProtocolError(`unsupported protocol ${start.protocol}`);
  for (const key of requiredPaths("model", "system_prompt", "cwd", "config_dir", "home", "tmp_dir")) {
    if (typeof start[key] !== "string" || start[key] === "") throw new ProtocolError(`start.${key} is missing`);
  }
  if (typeof start.session_id !== "string" || !/^[0-9a-f-]{36}$/.test(start.session_id)) throw new ProtocolError("start.session_id must be a UUID");
  if (typeof start.resume !== "boolean") throw new ProtocolError("start.resume is missing");
  if (typeof start.system_snapshot !== "boolean") throw new ProtocolError("start.system_snapshot is missing");
  // A new session has no saved prompt or catalog to opt out of.
  if (!start.system_snapshot && !start.resume) throw new ProtocolError("start.system_snapshot=false needs start.resume");
  const cliConfig = start.cli;
  if (!cliConfig || typeof cliConfig.path !== "string" || !cliConfig.path.startsWith("/")) {
    throw new ProtocolError("start.cli.path must be an absolute path");
  }
  const mcpTimeout = start.mcp_timeout_ms ?? DEFAULT_MCP_TIMEOUT_MS;
  const auth = start.auth;
  // A closed set: anything but these two shapes is refused, so a launch can be neither
  // both nor neither.
  if (!auth || typeof auth !== "object") throw new ProtocolError("start.auth is missing");
  if (auth.kind === "profile") {
    if (typeof auth.dir !== "string" || !auth.dir.startsWith("/")) throw new ProtocolError("start.auth.dir must be an absolute path");
    if (typeof auth.dev !== "string" || typeof auth.ino !== "string" || !/^[0-9]+$/.test(auth.dev) || !/^[0-9]+$/.test(auth.ino)) {
      throw new ProtocolError("start.auth must name the checked store");
    }
    redact = true;
    // What is mounted here must be the very directory the host checked, before the CLI exists.
    let mounted;
    try {
      mounted = statSync(auth.dir, { bigint: true });
    } catch {
      mounted = null;
    }
    if (!mounted || !mounted.isDirectory() || String(mounted.dev) !== auth.dev || String(mounted.ino) !== auth.ino) {
      await die("auth_store_changed", "the mounted credential store is not the checked one");
      return never();
    }
  } else if (auth.kind !== "offline_dummy") {
    throw new ProtocolError("start.auth.kind is not a known kind");
  }
  const live = auth.kind === "profile";
  if (!Number.isSafeInteger(mcpTimeout) || mcpTimeout < 1000) throw new ProtocolError("start.mcp_timeout_ms is invalid");
  // An auxiliary session answers one request and ends: no resume, no MCP server and no host
  // tool. `output_schema` makes it the structured-output session of an escalation review (the
  // CLI's own `StructuredOutput` tool, with no retry); without one it is a plain single answer.
  const aux = start.auxiliary ?? null;
  if (aux !== null) {
    if (typeof aux !== "object" || Array.isArray(aux)) throw new ProtocolError("start.auxiliary is invalid");
    if (aux.output_schema != null && (typeof aux.output_schema !== "object" || Array.isArray(aux.output_schema))) {
      throw new ProtocolError("start.auxiliary.output_schema is invalid");
    }
    if (aux.search != null && typeof aux.search !== "boolean") throw new ProtocolError("start.auxiliary.search is invalid");
    if (aux.search === true && aux.output_schema != null) throw new ProtocolError("a search session has no output schema");
    if (aux.fork_of != null && (typeof aux.fork_of !== "string" || aux.fork_of === "")) throw new ProtocolError("start.auxiliary.fork_of is invalid");
    if (aux.fork_of != null && (aux.search === true || aux.output_schema != null)) throw new ProtocolError("a fork has no search and no output schema");
    if (start.resume) throw new ProtocolError("an auxiliary session is never resumed");
    // Only a fork carries the host's catalog (so that its tools are the parent's); it answers none of it.
    if (!Array.isArray(start.catalog) || (aux.fork_of == null && start.catalog.length !== 0)) throw new ProtocolError("an auxiliary session has no tool catalog");
  }
  const auxSchema = aux?.output_schema ?? null;
  // The one session that may use a built-in tool: the web search of ADR 0048 §4 (WebSearch only).
  const auxSearch = aux?.search === true;
  // A fork of a run's confirmed session (ADR 0048 §1, `/btw` only): one answer to one question from the
  // parent's conversation, on a session ID of its own. A tool it asks for is never answered.
  const auxFork = typeof aux?.fork_of === "string" ? aux.fork_of : null;
  const maxOutput = start.max_output_tokens ?? null;
  if (maxOutput !== null && (!Number.isSafeInteger(maxOutput) || maxOutput < 1)) throw new ProtocolError("start.max_output_tokens is invalid");
  const effort = start.effort ?? null;
  if (effort !== null && !EFFORT_LEVELS.has(effort)) throw new ProtocolError("start.effort is invalid");
  const startedAt = performance.now();

  // ---- turn, batch and call bookkeeping --------------------------------------
  let turn = null; // { id }
  let message = null; // the assistant message being streamed
  const finalized = new Map(); // tool_use id -> { name, input }
  const waiting = new Map(); // tool_use id -> resolve, calls that arrived before their batch
  const held = new Map(); // tool_use id -> resolve(result), calls the host has not answered
  const hostAnswered = new Set();
  const assembler = new ToolResultAssembler();
  const inputs = new InputAssembler();
  const queued = new Map(); // uuid of a queued user message -> the host's input_id
  const observing = new Map(); // uuid of a turn input with an image -> { id, sent }, until the CLI replays it
  const seenCalls = new Set();

  const sameInput = (a, b) => JSON.stringify(a) === JSON.stringify(b);

  // ---- the rejected-batch gate (a run session only; see rejection.mjs) --------------
  // What the CLI did since the last assistant message began. A batch whose calls are all outside
  // the catalog is rejected by the CLI itself, with no MCP request and no failure hook; it is held
  // at the PostToolBatch hook until the host releases it. Any other unusual batch stops the session.
  const gated = aux === null;
  const catalogNames = new Set((start.catalog ?? []).map((entry) => entry.name));
  let initTools = null;
  let lastBatch = null; // { stop_reason, uses } of the last assistant message that asked for tools
  let batchWindow = { received: 0, failureSeen: new Set(), results: new Map() };
  let holding = null; // { message_id, resolve } while a rejected batch waits for the host
  let deciding = false;
  const resetWindow = () => {
    batchWindow = { received: 0, failureSeen: new Set(), results: new Map() };
  };
  const hostName = (name) => typeof name === "string" && name.startsWith(TOOL_PREFIX) && catalogNames.has(name.slice(TOOL_PREFIX.length));
  // A non-replay tool_result of the CLI: the content only of a call outside the catalog.
  function observeToolResults(message) {
    for (const block of Array.isArray(message?.message?.content) ? message.message.content : []) {
      if (block?.type !== "tool_result" || typeof block.tool_use_id !== "string") continue;
      const outside = !hostName(finalized.get(block.tool_use_id)?.name);
      const seen = batchWindow.results.get(block.tool_use_id) ?? [];
      seen.push(outside ? { content: block.content, is_error: block.is_error === true, tool_use_result: message.tool_use_result } : {});
      batchWindow.results.set(block.tool_use_id, seen);
    }
  }

  async function gate(hook) {
    try {
      deciding = true;
      // The CLI wrote its result messages before it asked for this hook; let the stream loop take them.
      await new Promise((resolve) => setImmediate(resolve));
      const hookCalls = Array.isArray(hook.tool_calls) ? hook.tool_calls : [];
      const verdict = decideBatch({
        initTools,
        catalogNames,
        finalized: lastBatch,
        hookCalls,
        results: batchWindow.results,
        received: batchWindow.received,
        failureSeen: batchWindow.failureSeen,
      });
      // One decision per batch.
      lastBatch = null;
      resetWindow();
      if (verdict.kind === "pass") return {};
      if (verdict.kind === "die") {
        await die("rejection_gate", `a tool batch was not continued (${verdict.code})`);
        return never();
      }
      const messageId = lastBatchMessageId;
      await new Promise((resolve) => {
        holding = { message_id: messageId, resolve };
        send({ type: "foreign_rejected", turn_id: turn?.id ?? null, message_id: messageId, calls: verdict.calls });
      });
      return verdict.hint ? { hookSpecificOutput: { hookEventName: "PostToolBatch", additionalContext: verdict.hint } } : {};
    } catch (error) {
      await die("rejection_gate", `the batch gate failed: ${String(error?.message ?? error)}`);
      return never();
    } finally {
      deciding = false;
    }
  }
  let lastBatchMessageId = null;

  async function onCall({ toolUseId, name, input }) {
    if (auxFork !== null) {
      // A fork answers no tool call: kill first, report second.
      await die("fork_tool_request", "a fork asked for a tool");
      return never();
    }
    if (seenCalls.has(toolUseId)) throw new ProtocolError(`duplicate MCP call for ${toolUseId}`);
    seenCalls.add(toolUseId);
    if (!finalized.has(toolUseId)) {
      // The CLI may call before the SDK stream finished the batch: wait for it.
      await new Promise((resolve) => waiting.set(toolUseId, resolve));
    }
    const block = finalized.get(toolUseId);
    if (!block || block.name !== `${TOOL_PREFIX}${name}` || !sameInput(block.input, input)) {
      await die("protocol", `MCP call ${toolUseId} does not match its finalized tool_use block`);
      return never();
    }
    send({ type: "tool_call", turn_id: turn?.id ?? null, call_id: toolUseId, name: block.name, input: block.input });
    return new Promise((resolve) => held.set(toolUseId, resolve));
  }

  // ---- SDK stream -> frames ---------------------------------------------------
  function onStreamEvent(event) {
    send({ type: "stream_event", turn_id: turn?.id ?? null, event });
    switch (event.type) {
      case "message_start":
        message = { id: event.message.id, usage: { ...event.message.usage }, stop_reason: null, blocks: [] };
        if (gated) {
          lastBatch = null;
          resetWindow();
        }
        break;
      case "content_block_start":
        message.blocks[event.index] = { ...event.content_block, ...(event.content_block.type === "tool_use" ? { json: "" } : {}) };
        break;
      case "content_block_delta": {
        const block = message.blocks[event.index];
        const delta = event.delta;
        if (delta.type === "text_delta") block.text += delta.text;
        else if (delta.type === "thinking_delta") block.thinking += delta.thinking;
        else if (delta.type === "signature_delta") block.signature = delta.signature;
        else if (delta.type === "input_json_delta") block.json += delta.partial_json;
        break;
      }
      case "message_delta":
        message.stop_reason = event.delta.stop_reason ?? message.stop_reason;
        Object.assign(message.usage, event.usage);
        break;
      case "message_stop":
        finishMessage();
        break;
      default:
    }
  }

  function finishMessage() {
    const content = message.blocks.map((block) => {
      if (block.type !== "tool_use") return block;
      const { json, ...rest } = block;
      return { ...rest, input: json === "" ? {} : JSON.parse(json) };
    });
    const uses = content.filter((block) => block.type === "tool_use");
    for (const use of uses) finalized.set(use.id, { name: use.name, input: use.input });
    if (gated && message.stop_reason === "tool_use") {
      lastBatch = { stop_reason: message.stop_reason, uses: uses.map((use) => ({ id: use.id, name: use.name, input: use.input })) };
      lastBatchMessageId = message.id;
    }
    send({
      type: "completed",
      turn_id: turn?.id ?? null,
      message_id: message.id,
      stop_reason: message.stop_reason,
      content,
      usage: message.usage,
    });
    // A fork that was asked for a tool stops here, before the CLI can reject or run it and infer again.
    if (auxFork !== null && uses.length > 0) void die("fork_tool_request", "a fork asked for a tool");
    // Only now may the held MCP calls proceed to tool_call frames.
    for (const [id, resolve] of [...waiting]) {
      if (finalized.has(id)) {
        waiting.delete(id);
        resolve();
      }
    }
    if (waiting.size) {
      void die("protocol", `MCP call ${[...waiting.keys()][0]} is not in the finalized assistant batch`);
    }
    message = null;
  }

  // ---- the SDK query ----------------------------------------------------------
  const inbox = [];
  let wake = () => {};
  async function* input() {
    for (;;) {
      while (inbox.length) {
        const item = inbox.shift();
        yield item.message;
        // The SDK asks for the next input only after it wrote this one.
        item.taken?.();
      }
      await new Promise((resolve) => {
        wake = resolve;
      });
    }
  }

  const forwarder = await openEgress(start.relay_socket);
  const proxy = `http://127.0.0.1:${forwarder.port}`;
  // Allowlisted environment only; nothing is inherited wholesale.
  const env = {
    HOME: start.home,
    TMPDIR: start.tmp_dir,
    CLAUDE_CONFIG_DIR: start.config_dir,
    LANG: "C.UTF-8",
    ...boundaryEnv(boundary, start.tmp_dir),
    HTTPS_PROXY: proxy,
    https_proxy: proxy,
    NO_PROXY: "",
    DISABLE_AUTOUPDATER: "1",
    DISABLE_AUTO_COMPACT: "1",
    ...(maxOutput === null ? {} : { CLAUDE_CODE_MAX_OUTPUT_TOKENS: String(maxOutput) }),
    DISABLE_TELEMETRY: "1",
    // One inference attempt per host permission (K11): the CLI neither retries a failed request
    // (5xx, 429, a dropped connection), nor repeats a cut stream as a non-streaming request, nor
    // falls back to another model. What it still does by itself, and the host therefore watches
    // for, is its one token-refresh retry of a 401 (sidecars/claude-agent-sdk/GATE.md, "段階 2").
    ...NO_INTERNAL_RETRY_ENV,
    // The CLI would otherwise ask the model again for a structured output that did not fit.
    ...(auxSchema === null ? {} : { MAX_STRUCTURED_OUTPUT_RETRIES: "0" }),
    ENABLE_TOOL_SEARCH: "false",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    ...(cliConfig.library_path ? { LD_LIBRARY_PATH: cliConfig.library_path } : {}),
    ...(live ? { CLAUDE_SECURESTORAGE_CONFIG_DIR: auth.dir } : {}),
    ...(!live && process.env.CLAUDE_CODE_OAUTH_TOKEN ? { CLAUDE_CODE_OAUTH_TOKEN: process.env.CLAUDE_CODE_OAUTH_TOKEN } : {}),
    ...(process.env.NODE_EXTRA_CA_CERTS ? { NODE_EXTRA_CA_CERTS: process.env.NODE_EXTRA_CA_CERTS } : {}),
  };

  const catalog = start.catalog;
  const onReceive = () => {
    batchWindow.received += 1;
  };
  const server = aux === null || (auxFork !== null && catalog.length > 0) ? createEvorchServer({ catalog, onCall, onReceive }) : null;
  const stderrRing = [];
  let stderrBytes = 0;

  const hooks = {
    ...(gated
      ? {
          // Every batch passes the gate. `onFailure: "block"`: a hook that fails ends the turn with no
          // further request (without it the CLI would send the next one). The callback never rejects
          // by itself; an internal failure stops the session first.
          PostToolBatch: [{ hooks: [gate], onFailure: "block", timeout: BATCH_HOOK_TIMEOUT_SECONDS }],
        }
      : {}),
    PostToolUseFailure: [{
      hooks: [async (hook) => {
        batchWindow.failureSeen.add(hook.tool_use_id);
        if (typeof hook.tool_name === "string" && hook.tool_name.startsWith(TOOL_PREFIX) && !hostAnswered.has(hook.tool_use_id)) {
          // A result the host never provided (timeout, interrupt, CLI error) is
          // about to become model input. Do not reply: kill the CLI first.
          const timeout = /timed out|MCP tool timeout/i.test(hook.error ?? "");
          await die(...unansweredCall(hook.tool_use_id, timeout, hook.error));
          return never();
        }
        return {};
      }],
    }],
  };

  const q = query({
    prompt: input(),
    options: {
      cwd: start.cwd,
      pathToClaudeCodeExecutable: cliConfig.path,
      env,
      model: start.model,
      ...(effort === null ? {} : { effort }),
      // A resume that must carry a changed catalog hands the CLI the current prompt instead of
      // the one saved in the transcript copy (`snapshot: false`); everything else keeps the default.
      systemPrompt: start.system_snapshot
        ? start.system_prompt
        : { type: "custom", prompt: start.system_prompt, snapshot: false },
      // No built-in tool, no ambient settings, exactly one MCP server (ADR 0048 §4). The exception is
      // the disposable search session, which has the CLI's own WebSearch and nothing else.
      tools: auxSearch ? ["WebSearch"] : [],
      strictMcpConfig: true,
      settingSources: [],
      persistSession: true,
      // A new session is created under the ID the host chose; a resumed one continues the
      // transcript copy that holds it. Either way the host knows the ID before anything runs.
      ...(auxFork !== null
        ? { resume: auxFork, forkSession: true, sessionId: start.session_id }
        : start.resume ? { resume: start.session_id } : { sessionId: start.session_id }),
      mcpServers: server === null ? {} : { [SERVER_NAME]: { type: "sdk", name: SERVER_NAME, instance: server, timeout: mcpTimeout } },
      allowedTools: auxSearch ? ["WebSearch"] : auxFork !== null ? [] : catalog.map((entry) => `${TOOL_PREFIX}${entry.name}`),
      ...(auxSchema === null ? {} : { outputFormat: { type: "json_schema", schema: auxSchema } }),
      // One answer: a plain auxiliary session never runs a second model turn; a search is one call
      // of WebSearch and the answer after it.
      ...(aux !== null && auxSchema === null ? { maxTurns: auxSearch ? 2 : 1 } : {}),
      includePartialMessages: true,
      extraArgs: { "replay-user-messages": null },
      hooks,
      spawnClaudeCodeProcess: ({ command, args, cwd, env: spawnEnv }) => {
        if (command !== cliConfig.path) throw new Error("SDK asked for an unexpected executable");
        if (!launchEnvHolds(boundary, spawnEnv, start.tmp_dir)) {
          void die("isolation_failed", "the CLI would not run with the stand-in on its PATH");
          throw new Error("the CLI launch was refused");
        }
        if (gated) {
          // The effective launch must not change how a rejected batch is treated.
          const refused = checkLaunch(spawnEnv, args);
          if (refused !== null) {
            void die("rejection_gate", `the CLI launch was refused (${refused.code})`);
            throw new Error("the CLI launch was refused");
          }
        }
        cli = spawn(command, args, { cwd, env: spawnEnv, stdio: ["pipe", "pipe", "pipe"] });
        cli.stderr.on("data", (chunk) => {
          stderrRing.push(chunk);
          stderrBytes += chunk.length;
          while (stderrBytes - stderrRing[0].length >= STDERR_RING_BYTES) stderrBytes -= stderrRing.shift().length;
        });
        cli.once("exit", (exitCode, signal) => {
          if (!stopping) {
            const tail = Buffer.concat(stderrRing).toString("utf8").slice(-STDERR_RING_BYTES);
            void die(...cliExit(exitCode, signal, tail));
          }
        });
        return cli;
      },
    },
  });

  let initSent = false;
  (async () => {
    try {
      for await (const m of q) {
        if (m.type === "system" && m.subtype === "init" && !initSent) {
          initSent = true;
          initTools = Array.isArray(m.tools) ? m.tools : null;
          send({ type: "session_init", session_id: m.session_id, model: m.model, tools: m.tools, mcp_servers: m.mcp_servers });
        } else if (m.type === "stream_event") {
          onStreamEvent(m.event);
        } else if (m.type === "user" && m.isReplay === true && (queued.has(m.uuid) || observing.has(m.uuid))) {
          // The replay of an input the host handed over is the evidence that the SDK took it, and
          // the one observation of what the CLI recorded of its images. An input can be both
          // (a queued input with an image); the observation goes first, so the host has it
          // by the time it sees the input taken.
          if (observing.has(m.uuid)) {
            const { id, sent } = observing.get(m.uuid);
            observing.delete(m.uuid);
            send({ type: "input_observed", input_id: id, uuid: m.uuid, sent, replayed: summarizeReplay(m.message?.content) });
          }
          if (queued.has(m.uuid)) {
            send({ type: "input_consumed", input_id: queued.get(m.uuid) });
            queued.delete(m.uuid);
          }
        } else if (gated && m.type === "user" && m.isReplay !== true) {
          observeToolResults(m);
        } else if (auxSearch && m.type === "user" && m.isReplay !== true && m.tool_use_result !== undefined) {
          // What the CLI's WebSearch found, as the model is about to be given it (title and URL only).
          send(searchResultFrame(m.tool_use_result));
        } else if (m.type === "result") {
          const finished = turn;
          turn = null;
          send({
            type: "turn_result",
            turn_id: finished?.id ?? null,
            subtype: m.subtype,
            is_error: m.is_error,
            num_turns: m.num_turns,
            duration_ms: m.duration_ms,
            usage: m.usage,
            // Why a failed turn failed: the HTTP status the CLI saw (429 and friends)
            // and its own short message. Nothing else of the result body is forwarded.
            api_error_status: m.is_error && Number.isInteger(m.api_error_status) ? m.api_error_status : null,
            error_text: turnErrorText(redact, m),
            // Every model the turn called, auxiliary ones included; `usage` above is the main loop only.
            model_usage: modelUsageEntries(m.modelUsage),
            // What the CLI validated against the session's output schema (an auxiliary review only).
            ...(aux === null ? {} : { structured_output: m.structured_output ?? null }),
          });
        } else if (m.type === "rate_limit_event") {
          // The plan's 5h/7d window as the CLI reports it; the host decides what it means.
          send(rateLimitFrame(m.rate_limit_info));
        } else if (m.type === "system" && m.subtype === "api_retry") {
          // The CLI will send an API request again: the host stops on it (numbers only).
          send(apiRetryFrame(m));
        }
        // `assistant`/`user` echoes are not host history and are never forwarded.
      }
      if (!stopping) await die("sdk_stream_ended", "SDK output ended without a shutdown request");
    } catch (error) {
      if (!stopping) await die("sdk_error", String(error?.message ?? error));
    }
  })();

  // The command list is read once, before any input: an input that begins like one of these
  // would otherwise run as a CLI command (summary, new session, model change) and not reach the model.
  let commandNames;
  let account = {};
  let models = [];
  let modelEffortRows = [];
  const init = await Promise.race([
    q.initializationResult().then((result) => {
      commandNames = slashCommandNames(result.commands);
      account = accountReport(result.account);
      models = modelIds(result.models);
      modelEffortRows = modelEfforts(result.models);
      return q.mcpServerStatus();
    }),
    new Promise((_, reject) => setTimeout(() => reject(new Error("session did not become ready")), READY_TIMEOUT_MS).unref()),
  ]);
  // The record the CLI made of the service's answer for the credential it sends. The launcher
  // removed the run's old record, so the CLI has to ask; wait for that answer, never for ever.
  let proof = null;
  if (live) {
    const deadline = Date.now() + PROOF_WAIT_MS;
    for (;;) {
      proof = readProof();
      if (proof !== null || Date.now() >= deadline) break;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
  const servers = init.map((s) => ({ name: s.name, status: s.status, tools: (s.tools ?? []).map((t) => t.name) }));
  send({
    type: "ready",
    ready_ms: Math.round(performance.now() - startedAt),
    cli_pid: cli?.pid ?? null,
    mcp_timeout_ms: mcpTimeout,
    mcp_servers: servers,
    account,
    models,
    model_efforts: modelEffortRows,
    proof,
  });

  function readProof() {
    const path = join(start.config_dir, ".claude.json");
    try {
      const meta = lstatSync(path);
      if (!meta.isFile() || meta.size > 1024 * 1024) return null;
      return accountProof(JSON.parse(readFileSync(path, "utf8")), BRIDGE_STARTED_AT);
    } catch {
      return null;
    }
  }

  // One stream at a time: a begin while another stream is open is a protocol error.
  function assertNoOpenStream(type) {
    const open = assembler.callId ?? inputs.openId;
    if (open !== null) throw new ProtocolError(`${type} while the stream of ${open} is open`);
  }

  return {
    // True while a stream of blocks has begun and not yet ended.
    get streamOpen() {
      return (assembler.callId ?? inputs.openId) !== null;
    },
    async handle(frame) {
      switch (frame.type) {
        case "input_begin":
          assertNoOpenStream(frame.type);
          inputs.begin(frame);
          return;
        case "input_chunk":
          inputs.chunk(frame);
          return;
        case "input_end": {
          // Nothing reaches the SDK before every declared byte of every block has arrived.
          const input = inputs.end(frame);
          // `input.content` stays what the host sent: the delivery record compares against it.
          const content = userContent(protectSlashInput(input.content, commandNames));
          if (input.kind === "turn") {
            if (turn) {
              send({ type: "rejected", turn_id: input.id, reason: "turn_in_progress" });
              return;
            }
            turn = { id: input.id };
            // The CLI replays the message under this uuid (`replay-user-messages`): what it
            // recorded of an image is what the host is told it became.
            const uuid = randomUUID();
            if (input.content.some((block) => block.type === "image")) {
              observing.set(uuid, { id: input.id, sent: summarizeBlocks(input.content) });
            }
            inbox.push({ message: { type: "user", message: { role: "user", content }, parent_tool_use_id: null, session_id: "", uuid } });
            wake();
            return;
          }
          if (!turn) {
            send({ type: "rejected", turn_id: null, reason: "no_turn_in_progress" });
            return;
          }
          if (input.content.every((block) => block.type === "text" && block.text === "")) throw new ProtocolError("malformed queue_input");
          // `next`: the CLI folds it into its next inference, after the tool results it
          // waits for. The CLI echoes the message (isReplay, same uuid) when it folds it in:
          // that echo is the evidence that the SDK took the input.
          const uuid = randomUUID();
          queued.set(uuid, input.id);
          if (input.content.some((block) => block.type === "image")) {
            observing.set(uuid, { id: input.id, sent: summarizeBlocks(input.content) });
          }
          const written = new Promise((resolve) => {
            inbox.push({
              message: { type: "user", message: { role: "user", content }, parent_tool_use_id: null, session_id: "", priority: "next", uuid },
              taken: resolve,
            });
          });
          wake();
          // Nothing that follows (the tool results) overtakes the input on the CLI's stdin.
          await Promise.race([
            written,
            new Promise((_, reject) => setTimeout(() => reject(new ProtocolError("the SDK did not take the queued input")), QUEUE_TIMEOUT_MS).unref()),
          ]);
          return;
        }
        case "tool_result_begin": {
          assertNoOpenStream(frame.type);
          if (!held.has(frame.call_id)) throw new ProtocolError(`tool_result_begin for unknown or answered call ${frame.call_id}`);
          assembler.begin(frame);
          return;
        }
        case "tool_result_chunk":
          assembler.chunk(frame);
          return;
        case "tool_result_end": {
          // The call is answered only once every byte of its result has arrived.
          const result = assembler.end(frame);
          const resolve = held.get(result.callId);
          held.delete(result.callId);
          hostAnswered.add(result.callId);
          resolve({ content: result.content, isError: result.isError });
          return;
        }
        case "release_batch": {
          if (!holding || frame.message_id !== holding.message_id) throw new ProtocolError("release_batch does not name the held batch");
          const { resolve } = holding;
          holding = null;
          resolve();
          return;
        }
        case "shutdown": {
          stopping = true;
          forwarder.close();
          // Held or deciding: the CLI may not see EOF (it would infer once more), so kill it first.
          if (holding || deciding) killCli();
          if (cli && cli.exitCode === null && cli.signalCode === null) {
            cli.kill("SIGTERM");
            await Promise.race([new Promise((resolve) => cli.once("exit", resolve)), new Promise((resolve) => setTimeout(resolve, 3000))]);
            killCli();
          }
          await flush({ type: "bye" });
          process.exit(0);
          return;
        }
        default:
          throw new ProtocolError(`unknown host frame ${frame.type}`);
      }
    },
  };
}

main().catch((error) => void die("bridge_error", String(error?.stack ?? error)));
