import assert from "node:assert/strict";
import test from "node:test";

import { apiRetryFrame, modelUsageEntries, rateLimitFrame, searchResultFrame } from "../signals.mjs";

test("a rate limit frame carries the overage fields as they were reported, and null when not", () => {
  const reported = rateLimitFrame({
    status: "allowed_warning",
    resetsAt: 12,
    rateLimitType: "five_hour",
    utilization: 0.5,
    isUsingOverage: false,
    overageInUse: true,
    overageEnabled: false,
    overageStatus: "rejected",
    overageDisabledReason: "free text that must not travel",
  });
  assert.deepEqual(reported, {
    type: "rate_limit",
    status: "allowed_warning",
    resets_at: 12,
    rate_limit_type: "five_hour",
    utilization: 0.5,
    is_using_overage: false,
    overage_in_use: true,
    overage_enabled: false,
    overage_status: "rejected",
  });
  const silent = rateLimitFrame({ status: "allowed" });
  for (const key of ["is_using_overage", "overage_in_use", "overage_enabled", "overage_status"]) {
    assert.equal(silent[key], null, `${key}: not reported is not false`);
  }
  assert.equal(rateLimitFrame(undefined).status, null);
});

test("an overage value outside the closed set is reported as present, never as absent or off", () => {
  const frame = rateLimitFrame({ overageStatus: "totally-new", isUsingOverage: "yes", overageEnabled: 1 });
  assert.equal(frame.overage_status, "other");
  assert.equal(frame.is_using_overage, null);
  assert.equal(frame.overage_enabled, null);
});

test("an api_retry frame is numbers only", () => {
  assert.deepEqual(apiRetryFrame({ attempt: 2, max_retries: 5, error_status: 529, error: "secret text", retry_delay_ms: 10 }), {
    type: "api_retry",
    attempt: 2,
    max_retries: 5,
    error_status: 529,
  });
  assert.equal(apiRetryFrame({ error_status: null }).error_status, null);
  assert.equal(apiRetryFrame({ attempt: -1 }).attempt, null);
});

test("model usage lists each model with its counts, null counts when missing, and nothing when absent", () => {
  assert.equal(modelUsageEntries(undefined), null);
  assert.equal(modelUsageEntries([]), null);
  assert.deepEqual(modelUsageEntries({}), []);
  const entries = modelUsageEntries({
    "claude-sonnet-4-6": { inputTokens: 3, outputTokens: 4, cacheReadInputTokens: 5, cacheCreationInputTokens: 6, costUSD: 1 },
    "bad name with spaces": { inputTokens: 1 },
  });
  assert.deepEqual(entries[0], {
    model: "claude-sonnet-4-6",
    input_tokens: 3,
    output_tokens: 4,
    cache_read_input_tokens: 5,
    cache_creation_input_tokens: 6,
  });
  assert.equal(entries[1].model, "?");
  assert.equal(entries[1].output_tokens, null);
  const many = Object.fromEntries(Array.from({ length: 12 }, (_, n) => [`m${n}`, { inputTokens: n }]));
  assert.equal(modelUsageEntries(many).length, 8);
});

test("a search result frame carries the query and the title and URL of each hit, and nothing else", () => {
  const frame = searchResultFrame({
    query: "rust async",
    durationSeconds: 1.5,
    results: [
      "commentary text that must not travel",
      {
        tool_use_id: "srvtoolu_1",
        content: [
          { title: "Async book", url: "https://example.test/a", page_age: "1 day", encrypted_content: "secret" },
          { title: "no url" },
          { title: "Tokio", url: "https://example.test/b" },
        ],
      },
    ],
  });
  assert.deepEqual(frame, {
    type: "search_result",
    query: "rust async",
    hits: [
      { title: "Async book", url: "https://example.test/a" },
      { title: "Tokio", url: "https://example.test/b" },
    ],
  });
});

test("a search result of another shape has no hits and no query, and the hits are bounded", () => {
  assert.deepEqual(searchResultFrame(undefined), { type: "search_result", query: null, hits: [] });
  assert.deepEqual(searchResultFrame({ results: "text" }).hits, []);
  const many = { results: [{ content: Array.from({ length: 50 }, (_, i) => ({ title: `t${i}`, url: `https://e.test/${i}` })) }] };
  assert.equal(searchResultFrame(many).hits.length, 20);
});

test("a long title is cut between characters, and a URL over the bound is left out, not cut", () => {
  const emoji = "😀";
  const title = emoji.repeat(600);
  const frame = searchResultFrame({
    results: [
      {
        content: [
          { title, url: "https://e.test/ok" },
          { title: "too long", url: `https://e.test/${"a".repeat(2100)}` },
        ],
      },
    ],
  });
  assert.equal(frame.hits.length, 1);
  assert.equal(frame.hits[0].title, emoji.repeat(512));
  assert.equal(frame.hits[0].url, "https://e.test/ok");
});
