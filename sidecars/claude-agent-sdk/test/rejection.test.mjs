import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { END, MAX_BYTES, PREFIX, checkLaunch, decideBatch, isCliRejection } from "../rejection.mjs";

const fixtures = JSON.parse(readFileSync(new URL("./rejection-fixtures.json", import.meta.url), "utf8"));
const catalogNames = new Set(["read_file", "write_file"]);
const initTools = ["mcp__evorch__read_file", "mcp__evorch__write_file"];

// A batch of calls outside the catalog the way the CLI reports it, built from the pinned texts.
function batch(...names) {
  const uses = names.map((name, index) => ({ id: `toolu_${index}`, name, input: { n: index } }));
  const texts = names.map((name) => fixtures.find((fixture) => fixture.name === name)?.content ?? `${PREFIX}${name}${END}`);
  return {
    initTools,
    catalogNames,
    finalized: { stop_reason: "tool_use", uses },
    hookCalls: uses.map((use, index) => ({ tool_use_id: use.id, tool_name: use.name, tool_input: use.input, tool_response: texts[index] })),
    results: new Map(
      uses.map((use, index) => [
        use.id,
        [{ content: texts[index], is_error: true, tool_use_result: texts[index].slice("<tool_use_error>".length, -END.length) }],
      ]),
    ),
    received: 0,
    failureSeen: new Set(),
  };
}

const die = (input) => decideBatch(input).kind === "die";

test("the pinned CLI texts are accepted, one call and several", () => {
  for (const fixture of fixtures) {
    const verdict = decideBatch(batch(fixture.name));
    assert.equal(verdict.kind, "foreign", fixture.name);
    assert.deepEqual(verdict.calls.map((call) => call.content), [fixture.content]);
  }
  const several = decideBatch(batch(...fixtures.map((fixture) => fixture.name)));
  assert.deepEqual(several.calls.map((call) => call.name), fixtures.map((fixture) => fixture.name));
  assert.ok(several.calls.every((call) => call.is_error === true));
});

test("a batch of host calls passes with no further check", () => {
  const input = {
    initTools: null,
    catalogNames,
    finalized: null,
    hookCalls: [{ tool_use_id: "t", tool_name: "mcp__evorch__read_file", tool_input: {}, tool_response: "x" }],
    results: new Map(),
    received: 3,
    failureSeen: new Set(["t"]),
  };
  assert.equal(decideBatch(input).kind, "pass");
  assert.equal(decideBatch({ ...input, hookCalls: [], finalized: null }).kind, "pass");
});

test("a batch that mixes host calls with others stops the session", () => {
  const input = batch("Zork");
  input.hookCalls.push({ tool_use_id: "h", tool_name: "mcp__evorch__read_file", tool_input: {}, tool_response: "x" });
  assert.deepEqual(decideBatch(input), { kind: "die", code: "mixed_batch" });
  const finalizedOnly = batch("Zork");
  finalizedOnly.finalized.uses.push({ id: "h", name: "mcp__evorch__read_file", input: {} });
  assert.equal(die(finalizedOnly), true);
});

test("each broken piece of evidence stops the session", () => {
  const broken = {
    "no finalized batch": (input) => (input.finalized = null),
    "stop reason is not tool_use": (input) => (input.finalized.stop_reason = "end_turn"),
    "init tools differ": (input) => (input.initTools = [...initTools, "Bash"]),
    "init tools are missing": (input) => (input.initTools = null),
    "an MCP request was received": (input) => (input.received = 1),
    "a failure hook fired": (input) => input.failureSeen.add("toolu_0"),
    "a result is missing": (input) => input.results.clear(),
    "a result came twice": (input) => input.results.get("toolu_0").push(input.results.get("toolu_0")[0]),
    "the result is not an error": (input) => (input.results.get("toolu_0")[0].is_error = false),
    "the result is not the CLI's text": (input) => (input.results.get("toolu_0")[0].content = "<tool_use_error>nothing</tool_use_error>"),
    "the structured result differs": (input) => (input.results.get("toolu_0")[0].tool_use_result = "other"),
    "the structured result is missing": (input) => delete input.results.get("toolu_0")[0].tool_use_result,
    "the hook saw other text": (input) => (input.hookCalls[0].tool_response = "other"),
    "the hook call has another ID": (input) => (input.hookCalls[0].tool_use_id = "toolu_x"),
    "the hook call has another name": (input) => (input.hookCalls[0].tool_name = "Other"),
    "the hook call has another input": (input) => (input.hookCalls[0].tool_input = { n: 9 }),
    "the input is not an object": (input) => {
      input.finalized.uses[0].input = [1];
      input.hookCalls[0].tool_input = [1];
    },
    "the batch has no call": (input) => {
      input.finalized.uses = [];
      input.hookCalls = [];
    },
  };
  for (const [what, change] of Object.entries(broken)) {
    const input = batch("Zork");
    change(input);
    // A batch with no call at all is a plain pass, not a foreign one.
    const verdict = decideBatch(input).kind;
    assert.equal(verdict, what === "the batch has no call" ? "pass" : "die", what);
  }
});

test("order, repeated IDs and the size limit are held", () => {
  const swapped = batch("Zork", "Bash");
  swapped.hookCalls.reverse();
  assert.equal(die(swapped), true);
  const repeated = batch("Zork", "Bash");
  repeated.finalized.uses[1].id = "toolu_0";
  repeated.hookCalls[1].tool_use_id = "toolu_0";
  assert.equal(die(repeated), true);
  const large = batch("Zork");
  const text = `${PREFIX}Zork. ${"x".repeat(MAX_BYTES)}${END}`;
  large.results.get("toolu_0")[0] = { content: text, is_error: true, tool_use_result: text.slice("<tool_use_error>".length, -END.length) };
  large.hookCalls[0].tool_response = text;
  assert.equal(die(large), true);
});

test("only the CLI's own shape is a rejection", () => {
  assert.equal(isCliRejection("Zork", `${PREFIX}Zork${END}`), true);
  assert.equal(isCliRejection("Zork", `${PREFIX}Zork. A hint.${END}`), true);
  for (const text of [`${PREFIX}Zork`, `${PREFIX}ZorkX${END}`, `${PREFIX}Zork: hint${END}`, `${PREFIX}Zork. a${END}${END}`, "未知のツールが指定されました: Zork", 7]) {
    assert.equal(isCliRejection("Zork", text), false, String(text));
  }
});

test("a launch with a forbidden effective variable or argument is refused", () => {
  assert.equal(checkLaunch({ HOME: "/h" }, ["--print"]), null);
  assert.equal(checkLaunch({ CLAUDE_CODE_SIMPLE: "1" }, []).code, "launch_env");
  assert.equal(checkLaunch({ CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES: "" }, []).code, "launch_env");
  assert.equal(checkLaunch({}, ["--bare"]).code, "launch_args");
  assert.equal(checkLaunch({}, ["--await-claim=1"]).code, "launch_args");
});

test("a rejected bare name of a catalog tool is answered with the exact name to call", () => {
  const verdict = decideBatch(batch("read_file", "Zork", "read_file", "write_file"));
  assert.equal(
    verdict.hint,
    "Tool names here carry the `mcp__evorch__` prefix. Call the exact name: " +
      "`mcp__evorch__read_file` (not `read_file`), `mcp__evorch__write_file` (not `write_file`).",
  );
  // The hint is beside the CLI's results, which stay as they were.
  assert.deepEqual(verdict.calls.map((call) => call.content), ["read_file", "Zork", "read_file", "write_file"].map((name) => (name === "Zork" ? fixtures[0].content : `${PREFIX}${name}${END}`)));
});

test("a name that is not exactly a catalog tool gets no hint", () => {
  for (const name of ["Zork", "Bash", "Read_File", "read_file ", "mcp__evorch__nothere"]) {
    assert.equal(decideBatch(batch(name)).hint, null, name);
  }
});
