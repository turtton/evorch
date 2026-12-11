// What the host is told of the signals the SDK reports about billing, retries and models
// (ADR 0048, stage 2). Each is cut down to booleans, a short closed set of words and numbers;
// no free text and no part of an SDK message is passed on. A field the SDK did not report is
// `null`, never `false` or `0`: the host must be able to tell "not observed" from "off".

const WINDOW_STATUS = new Set(["allowed", "allowed_warning", "rejected"]);
const MAX_MODELS = 8;
const MAX_MODEL_NAME = 80;

const bool = (value) => (typeof value === "boolean" ? value : null);
const count = (value) => (Number.isSafeInteger(value) && value >= 0 ? value : null);
// A word of the closed set, `other` for a word outside it that the SDK did report, `null` for
// none at all. An unknown word is reported as present so that the host does not read it as absent.
const word = (value, allowed) => (typeof value === "string" ? (allowed.has(value) ? value : "other") : value == null ? null : "other");

// The plan window the CLI reports (5h/7d) and the overflow ("overage") fields next to it.
export function rateLimitFrame(info) {
  const i = info !== null && typeof info === "object" ? info : {};
  return {
    type: "rate_limit",
    status: typeof i.status === "string" ? i.status : null,
    resets_at: Number.isFinite(i.resetsAt) ? i.resetsAt : null,
    rate_limit_type: typeof i.rateLimitType === "string" ? i.rateLimitType : null,
    utilization: Number.isFinite(i.utilization) ? i.utilization : null,
    is_using_overage: bool(i.isUsingOverage),
    overage_in_use: bool(i.overageInUse),
    overage_enabled: bool(i.overageEnabled),
    overage_status: word(i.overageStatus, WINDOW_STATUS),
  };
}

// The CLI's notice that it will send an API request again.
export function apiRetryFrame(message) {
  const m = message !== null && typeof message === "object" ? message : {};
  return {
    type: "api_retry",
    attempt: count(m.attempt),
    max_retries: count(m.max_retries),
    error_status: count(m.error_status),
  };
}

// The per-model totals of a result: every model the turn called, including the auxiliary ones the
// top-level usage leaves out. `null` when the result carries none (not the same as an empty list).
export function modelUsageEntries(modelUsage) {
  if (modelUsage === null || typeof modelUsage !== "object" || Array.isArray(modelUsage)) return null;
  const entries = [];
  for (const [name, usage] of Object.entries(modelUsage)) {
    const u = usage !== null && typeof usage === "object" ? usage : {};
    const safe = /^[A-Za-z0-9._:/\[\]-]+$/.test(name) && name.length <= MAX_MODEL_NAME ? name : "?";
    entries.push({
      model: safe,
      input_tokens: count(u.inputTokens),
      output_tokens: count(u.outputTokens),
      cache_read_input_tokens: count(u.cacheReadInputTokens),
      cache_creation_input_tokens: count(u.cacheCreationInputTokens),
    });
    // A result with more models than this is itself the signal: the rest is not listed.
    if (entries.length === MAX_MODELS) break;
  }
  return entries;
}

const MAX_SEARCH_HITS = 20;
const MAX_HIT_TITLE = 512;
const MAX_HIT_URL = 2048;
const MAX_QUERY = 1024;

// A text cut to at most `max` characters, never inside a surrogate pair.
function clip(text, max) {
  return Array.from(text).slice(0, max).join("");
}

// What the CLI's WebSearch found, from the tool result the SDK reports: the query and the title
// and URL of each hit, bounded. Nothing else of the result (page text, encrypted content) is passed
// on. A URL over the bound is not cut (a cut URL points elsewhere): its hit is left out. A result
// of another shape gives no hits, which the host reads as "nothing was found".
export function searchResultFrame(output) {
  const o = output !== null && typeof output === "object" ? output : {};
  const hits = [];
  for (const group of Array.isArray(o.results) ? o.results : []) {
    for (const item of Array.isArray(group?.content) ? group.content : []) {
      if (hits.length === MAX_SEARCH_HITS) break;
      if (typeof item?.url === "string" && typeof item?.title === "string" && item.url !== "" && item.url.length <= MAX_HIT_URL) {
        hits.push({ title: clip(item.title, MAX_HIT_TITLE), url: item.url });
      }
    }
  }
  return { type: "search_result", query: typeof o.query === "string" ? clip(o.query, MAX_QUERY) : null, hits };
}
