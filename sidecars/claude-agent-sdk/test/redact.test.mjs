import assert from "node:assert/strict";
import test from "node:test";
import { accountProof, accountReport, modelEfforts, modelIds, cliExit, diagFatal, fatalFrame, turnErrorText, unansweredCall } from "../redact.mjs";

// An identifying value of the kind a CLI's stderr or an error body could carry.
const marker = `marker-${process.pid}-${Date.now().toString(16)}`;

test("a live fatal frame carries a fixed message and no detail, whatever the CLI said", () => {
  const frame = fatalFrame(true, "cli_exit", `Claude Code exited: ${marker}`, { stderr_tail: marker, error: marker });
  assert.deepEqual(frame, { type: "fatal", code: "cli_exit", message: "Claude Code exited" });
  assert.ok(!JSON.stringify(frame).includes(marker));
  const unknown = fatalFrame(true, "something_new", marker, { marker });
  assert.deepEqual(unknown, { type: "fatal", code: "something_new", message: "the bridge stopped" });
});

test("an offline fatal frame keeps the diagnosis (the redaction is the live mode only)", () => {
  const frame = fatalFrame(false, "cli_exit", "exited", { stderr_tail: marker });
  assert.equal(frame.detail.stderr_tail, marker);
});

test("the bridge's own stderr line names only the code in a live session", () => {
  assert.equal(diagFatal(true, "sdk_error", marker), "fatal sdk_error");
  assert.ok(diagFatal(false, "sdk_error", marker).includes(marker));
});

test("a live turn failure carries no text of the CLI's result", () => {
  const failed = { is_error: true, result: `Invalid key ${marker}` };
  assert.equal(turnErrorText(true, failed), null);
  assert.equal(turnErrorText(false, failed), `Invalid key ${marker}`);
  assert.equal(turnErrorText(false, { is_error: false, result: "fine" }), null);
});

test("the account report keeps only bounded strings of the known fields", () => {
  const report = accountReport({ email: "a@example.invalid", token: marker, subscriptionType: "x".repeat(300), tokenSource: "none" });
  assert.deepEqual(report, { email: "a@example.invalid", tokenSource: "none" });
});

const fetched = Date.now();
const record = (extra = {}) => ({
  oauthAccount: { accountUuid: "a-1", organizationUuid: "o-1", hasExtraUsageEnabled: false, billingType: "stripe_subscription", profileFetchedAt: fetched, ...extra },
});

test("a proof needs both UUIDs and a record newer than the bridge's start", () => {
  assert.deepEqual(accountProof(record(), fetched), {
    account_uuid: "a-1",
    organization_uuid: "o-1",
    has_extra_usage_enabled: false,
    billing_type: "stripe_subscription",
    fetched_at_ms: fetched,
  });
  assert.equal(accountProof(record(), fetched + 1), null);
  assert.equal(accountProof(record({ accountUuid: undefined }), 0), null);
  assert.equal(accountProof(record({ organizationUuid: "" }), 0), null);
  assert.equal(accountProof(record({ accountUuid: "x".repeat(129) }), 0), null);
  assert.equal(accountProof(record({ profileFetchedAt: undefined }), 0), null);
  assert.equal(accountProof(record({ profileFetchedAt: "1" }), 0), null);
  assert.equal(accountProof({}, 0), null);
  assert.equal(accountProof(null, 0), null);
});

test("Extra Usage is reported as on, off or unknown, never guessed", () => {
  assert.equal(accountProof(record({ hasExtraUsageEnabled: true }), 0).has_extra_usage_enabled, true);
  assert.equal(accountProof(record({ hasExtraUsageEnabled: "no" }), 0).has_extra_usage_enabled, null);
  assert.equal(accountProof(record({ hasExtraUsageEnabled: undefined }), 0).has_extra_usage_enabled, null);
});

test("a Claude Code exit with an identifying stderr tail reaches the pipe as the fixed code only", () => {
  const ring = `Error: token ${marker} rejected\n`;
  const live = fatalFrame(true, ...cliExit(1, null, ring));
  assert.deepEqual(live, { type: "fatal", code: "cli_exit", message: "Claude Code exited" });
  assert.ok(!JSON.stringify(live).includes(marker));
  assert.ok(JSON.stringify(fatalFrame(false, ...cliExit(1, null, ring))).includes(marker));
});

test("an unanswered MCP call's error text never reaches a live pipe", () => {
  for (const [timeout, code] of [[true, "mcp_tool_timeout"], [false, "mcp_tool_failed"]]) {
    const live = fatalFrame(true, ...unansweredCall("call-1", timeout, `401 ${marker}`));
    assert.deepEqual(live, { type: "fatal", code, message: live.message });
    assert.ok(!JSON.stringify(live).includes(marker) && !JSON.stringify(live).includes("call-1"));
  }
  assert.ok(JSON.stringify(fatalFrame(false, ...unansweredCall("call-1", false, marker))).includes(marker));
});

test("a field of the CLI's record that the proof does not name never travels with it", () => {
  const proof = accountProof(record({ apiKey: marker, nested: { token: marker }, emailAddress: marker }), 0);
  assert.ok(proof !== null);
  assert.ok(!JSON.stringify(proof).includes(marker));
  assert.deepEqual(Object.keys(proof).sort(), ["account_uuid", "billing_type", "fetched_at_ms", "has_extra_usage_enabled", "organization_uuid"]);
});

test("the model ids are the resolved ids of the Claude family, in a closed alphabet and a bounded number", () => {
  const marker = "DISPLAY-SENTINEL";
  const rows = [
    { value: "default", resolvedModel: "claude-opus-5-5", displayName: marker },
    { value: "opus", resolvedModel: "claude-opus-5-5", description: marker },
    { value: "claude-fable-5-2", displayName: marker },
    { value: "sonnet[1m]", resolvedModel: "claude-sonnet-5-5[1m]" },
    { value: "haiku" },
    { value: "claude-ev\nil" },
    { value: "claude-" + "x".repeat(122) },
    { value: 7 },
    null,
  ];
  const ids = modelIds(rows);
  assert.deepEqual(ids, ["claude-opus-5-5", "claude-fable-5-2", "claude-sonnet-5-5[1m]"]);
  assert.ok(!JSON.stringify(ids).includes(marker));
  const many = Array.from({ length: 200 }, (_, n) => ({ value: `claude-m-${n}` }));
  assert.equal(modelIds(many).length, 64);
  assert.deepEqual(modelIds(undefined), []);
  assert.deepEqual(modelIds({ models: rows }), []);
});

test("the model efforts are the bounded effort data of each listed model and nothing of its display text", () => {
  const rows = [
    { value: "default", resolvedModel: "claude-opus-5-5", displayName: marker, supportsEffort: true, supportedEffortLevels: ["low", "high", "max", "high", "ultra"] },
    { value: "sonnet[1m]", resolvedModel: "claude-sonnet-5-5[1m]", description: marker, supportsEffort: false },
    { value: "claude-fable-5-2", supportedEffortLevels: ["medium"] },
    { value: "haiku", displayName: marker },
    { value: "opus", resolvedModel: "not-claude", supportsEffort: "yes" },
    { value: "x", supportedEffortLevels: "high" },
    { value: "y", supportedEffortLevels: [1] },
    { value: "bad value" },
    { value: 7 },
    null,
  ];
  const result = modelEfforts(rows);
  assert.deepEqual(result, [
    { value: "default", resolved: "claude-opus-5-5", effort: { supports: true, levels: ["low", "high", "max"] } },
    { value: "sonnet[1m]", resolved: "claude-sonnet-5-5[1m]", effort: { supports: false, levels: null } },
    { value: "claude-fable-5-2", resolved: null, effort: { supports: null, levels: ["medium"] } },
    { value: "haiku", resolved: null, effort: null },
    { value: "opus", resolved: null, effort: { invalid: true } },
    { value: "x", resolved: null, effort: { invalid: true } },
    { value: "y", resolved: null, effort: { invalid: true } },
  ]);
  assert.ok(!JSON.stringify(result).includes(marker));
  const many = Array.from({ length: 200 }, (_, n) => ({ value: `m-${n}` }));
  assert.equal(modelEfforts(many).length, 64);
  assert.equal(modelEfforts([{ value: "a".repeat(129) }]).length, 0);
  assert.equal(modelEfforts([{ value: "a".repeat(128) }]).length, 1);
  assert.deepEqual(modelEfforts(undefined), []);
  assert.deepEqual(modelEfforts({ models: rows }), []);
});
