// What a live (profile) session may put on the pipe or on stderr, and the proof of the account
// the CLI recorded. Kept apart from bridge.mjs so that both are tested without a CLI.

// Only these closed codes leave a live bridge, each with a fixed message: the CLI's and the
// SDK's own text can carry credentials or account data.
export const SAFE_MESSAGES = {
  protocol: "the host sent a frame the bridge does not accept",
  catalog_rejected: "the tool catalog was rejected",
  cli_exit: "Claude Code exited",
  sdk_error: "the SDK reported an error",
  sdk_stream_ended: "the SDK output ended without a shutdown request",
  mcp_tool_timeout: "an unanswered MCP call timed out",
  mcp_tool_failed: "an unanswered MCP call failed",
  host_closed: "the host closed the pipe",
  isolation_failed: "network namespace is not loopback-only",
  auth_store_changed: "the credential store that is mounted is not the one that was checked",
  login_url_invalid: "the sign-in page address was not the official one",
  rejection_gate: "a tool batch outside the host catalog was not continued",
};
const SAFE_FALLBACK = "the bridge stopped";

export function fatalFrame(redact, code, message, detail) {
  if (redact) return { type: "fatal", code, message: SAFE_MESSAGES[code] ?? SAFE_FALLBACK };
  return { type: "fatal", code, message, ...(detail === undefined ? {} : { detail }) };
}

// What the bridge writes to its own stderr (which the host may keep) about a fatal stop.
export function diagFatal(redact, code, message) {
  return redact ? `fatal ${code}` : `fatal ${code}: ${message}`;
}

// The fatal arguments for a Claude Code process that ended without being asked to.
export function cliExit(exitCode, signal, stderrTail) {
  return ["cli_exit", `Claude Code exited (code ${exitCode}, signal ${signal})`, { stderr_tail: stderrTail }];
}

// The fatal arguments for an MCP call the host never answered.
export function unansweredCall(toolUseId, timeout, error) {
  return [
    timeout ? "mcp_tool_timeout" : "mcp_tool_failed",
    `unanswered MCP call ${toolUseId} failed`,
    { tool_use_id: toolUseId, error: String(error ?? "").slice(0, 512) },
  ];
}

export function turnErrorText(redact, result) {
  if (redact || !result.is_error || typeof result.result !== "string") return null;
  return result.result.slice(0, 512);
}

const ACCOUNT_FIELDS = ["email", "organization", "subscriptionType", "tokenSource", "apiKeySource", "apiProvider"];

// What the CLI says about the signed-in account, bounded and without anything else.
export function accountReport(account) {
  const report = {};
  for (const field of ACCOUNT_FIELDS) {
    const value = account?.[field];
    if (typeof value === "string" && value.length > 0 && value.length <= 256) report[field] = value;
  }
  return report;
}

const MODEL_ID = /^claude-[A-Za-z0-9._:\[\]-]{0,121}$/;
const MAX_MODEL_ROWS = 64;

// The model ids the CLI offers, from its initialize answer: the resolved id of a row when it has
// one, else its value. Only ids of the Claude family in a closed alphabet pass, the first
// `MAX_MODEL_ROWS` rows are read, and nothing else of a row (display names, descriptions) is
// kept or sent.
export function modelIds(models) {
  if (!Array.isArray(models)) return [];
  const ids = [];
  for (const row of models.slice(0, MAX_MODEL_ROWS)) {
    const id = typeof row?.resolvedModel === "string" ? row.resolvedModel : row?.value;
    if (typeof id === "string" && MODEL_ID.test(id) && !ids.includes(id)) ids.push(id);
  }
  return ids;
}

const MODEL_VALUE = /^[A-Za-z0-9._:\[\]-]{1,128}$/;
const EFFORT_LEVELS = ["low", "medium", "high", "xhigh", "max"];

// What one row of the CLI's model list says about reasoning effort: `null` when it says nothing
// (neither `supportsEffort` nor `supportedEffortLevels`), `{ supports, levels }` (a field the row
// omits is `null`) when it does, and `{ invalid: true }` when a field is of another type.
function effortOf(row) {
  const supports = row?.supportsEffort;
  const levels = row?.supportedEffortLevels;
  const supportsAbsent = supports === undefined || supports === null;
  const levelsAbsent = levels === undefined || levels === null;
  if (supportsAbsent && levelsAbsent) return null;
  if (!supportsAbsent && typeof supports !== "boolean") return { invalid: true };
  let kept = null;
  if (!levelsAbsent) {
    if (!Array.isArray(levels) || levels.some((level) => typeof level !== "string")) return { invalid: true };
    kept = EFFORT_LEVELS.filter((level) => levels.includes(level));
  }
  return { supports: supportsAbsent ? null : supports, levels: kept };
}

// What the CLI says about reasoning effort per model, from its initialize answer: for each of the
// first `MAX_MODEL_ROWS` rows whose value is in a closed alphabet, the value, the id it resolves
// to (a Claude id, else `null`) and the effort data. The host matches the model it launched with
// against these rows. Nothing else of a row (display names, descriptions) is kept or sent.
export function modelEfforts(models) {
  if (!Array.isArray(models)) return [];
  const rows = [];
  for (const row of models.slice(0, MAX_MODEL_ROWS)) {
    const value = row?.value;
    if (typeof value !== "string" || !MODEL_VALUE.test(value)) continue;
    const resolved = typeof row.resolvedModel === "string" && MODEL_ID.test(row.resolvedModel) ? row.resolvedModel : null;
    rows.push({ value, resolved, effort: effortOf(row) });
  }
  return rows;
}

// The service's answer for the credential, as the CLI wrote it into its global configuration
// after its own `GET /api/oauth/profile`. A record that was not written after `notBeforeMs`
// (the bridge's start) proves nothing about this launch and yields `null`, as does anything
// that is not exactly the expected shape.
export function accountProof(document, notBeforeMs) {
  const record = document?.oauthAccount;
  if (!record || typeof record !== "object") return null;
  const id = (value) => (typeof value === "string" && value.length > 0 && value.length <= 128 ? value : null);
  const accountUuid = id(record.accountUuid);
  const organizationUuid = id(record.organizationUuid);
  const fetchedAt = record.profileFetchedAt;
  if (!accountUuid || !organizationUuid) return null;
  if (!Number.isSafeInteger(fetchedAt) || fetchedAt < notBeforeMs) return null;
  return {
    account_uuid: accountUuid,
    organization_uuid: organizationUuid,
    has_extra_usage_enabled: typeof record.hasExtraUsageEnabled === "boolean" ? record.hasExtraUsageEnabled : null,
    billing_type: typeof record.billingType === "string" && record.billingType.length <= 64 ? record.billingType : null,
    fetched_at_ms: fetchedAt,
  };
}
