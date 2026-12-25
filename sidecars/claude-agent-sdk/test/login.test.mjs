import assert from "node:assert/strict";
import test from "node:test";
import { checkAuthorizeUrl, checkCode, classifyLoginEnd, findUrl } from "../login.mjs";

// What the CLI of the first shape (2.1.329) printed for `auth login --claudeai`, with a synthetic challenge and state.
const STATE = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
const CHALLENGE = "04FsnwUsYNxfMdx4qrg0frsx9-0Keqmf1DdBLmjTkns";
const official = (extra = "", overrides = {}) => {
  const params = {
    code: "true",
    client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
    response_type: "code",
    redirect_uri: "https://platform.claude.com/oauth/code/callback",
    scope: "org:create_api_key user:profile user:inference",
    code_challenge: CHALLENGE,
    code_challenge_method: "S256",
    state: STATE,
    ...overrides,
  };
  const query = Object.entries(params).map(([k, v]) => `${k}=${encodeURIComponent(v)}`).join("&");
  return `https://claude.com/cai/oauth/authorize?${query}${extra}`;
};

test("the official authorization URL passes and yields its state", () => {
  const checked = checkAuthorizeUrl(official());
  assert.equal(checked.state, STATE);
  assert.ok(checked.url.startsWith("https://claude.com/cai/oauth/authorize?"));
});

test("anything but the official page of the official client with the fixed redirect is refused", () => {
  const refused = [
    official().replace("https://", "http://"),
    official().replace("claude.com", "claude.com.evil.example"),
    official().replace("https://claude.com", "https://user@claude.com"),
    official().replace("https://claude.com", "https://claude.com:8443"),
    official().replace("/cai/oauth/authorize", "/cai/oauth/other"),
    official("#fragment"),
    official("&extra=1"),
    official("&state=another"),
    official("", { redirect_uri: "http://localhost:1234/callback" }),
    official("", { response_type: "token" }),
    official("", { code_challenge_method: "plain" }),
    official("", { client_id: "not-a-uuid" }),
    official("", { state: "short" }),
    official("", { code_challenge: "bad challenge" }),
    "not a url",
    "",
    `${official()}${"a".repeat(5000)}`,
  ];
  for (const text of refused) assert.equal(checkAuthorizeUrl(text), null, text.slice(0, 80));
  assert.equal(checkAuthorizeUrl(undefined), null);
});

// What the pinned CLI (2.1.355) prints: one opaque token, no key (synthetic value).
const TOKEN = "z-mmBeI_sVrrHvAbCdEfGhIjKlMnOpQrStUvWx012345";
const opaque = (token = TOKEN, base = "https://claude.ai/oauth/authorize") => `${base}?${token}`;

test("the second shape of the page (one opaque token on claude.ai) passes with no state", () => {
  const checked = checkAuthorizeUrl(opaque());
  assert.deepEqual(checked, { url: opaque(), state: null });
  assert.deepEqual(checkAuthorizeUrl(opaque("a".repeat(16))), { url: opaque("a".repeat(16)), state: null });
  assert.deepEqual(checkAuthorizeUrl(opaque("a".repeat(128))), { url: opaque("a".repeat(128)), state: null });
});

test("everything near the second shape but not exactly it is refused", () => {
  const refused = [
    opaque(TOKEN, "http://claude.ai/oauth/authorize"),
    opaque(TOKEN, "https://claude.com/oauth/authorize"),
    opaque(TOKEN, "https://claude.ai.evil.example/oauth/authorize"),
    opaque(TOKEN, "https://www.claude.ai/oauth/authorize"),
    opaque(TOKEN, "https://claude.ai/cai/oauth/authorize"),
    opaque(TOKEN, "https://claude.ai/oauth/authorize/"),
    opaque(TOKEN, "https://claude.ai/oauth/other"),
    opaque(TOKEN, "https://user@claude.ai/oauth/authorize"),
    opaque(TOKEN, "https://claude.ai:8443/oauth/authorize"),
    `${opaque()}#fragment`,
    `${opaque()}#`,
    `${opaque()}&extra=1`,
    `${opaque()}=1`,
    `https://claude.ai/oauth/authorize?code=true&state=${TOKEN}`,
    "https://claude.ai/oauth/authorize",
    "https://claude.ai/oauth/authorize?",
    opaque("a".repeat(15)),
    opaque("a".repeat(129)),
    opaque("tok.en0123456789abcdef"),
    opaque("tok%20en0123456789abcdef"),
    // the first shape's page on the second shape's host, and the second shape's token on the first's
    official().replace("https://claude.com/cai/oauth/authorize", "https://claude.ai/oauth/authorize"),
    official().replace("https://claude.com/cai/oauth/authorize", "https://claude.ai/cai/oauth/authorize"),
    opaque(TOKEN, "https://claude.com/cai/oauth/authorize"),
  ];
  for (const text of refused) assert.equal(checkAuthorizeUrl(text), null, text.slice(0, 80));
});

test("the URL is found in the CLI's own wording", () => {
  const url = official();
  assert.equal(findUrl(`Opening browser to sign in…\nIf the browser didn't open, visit: ${url}\nPaste code here if prompted > `), url);
  assert.equal(findUrl("nothing to see"), null);
});

test("only `<code>#<state>` in one line of plain characters is a code", () => {
  assert.equal(checkCode("c0de-_.~#state-_"), true);
  for (const bad of ["", "nohash", "#", "a#", "#b", "a#b#c", "a b#c", "a\nb#c", "a\u0000#b", "é#b", 5, null, `${"a".repeat(2048)}#b`]) {
    assert.equal(checkCode(bad), false, String(bad).slice(0, 20));
  }
});

test("the end of the CLI is one of four codes", () => {
  assert.equal(classifyLoginEnd(0, null, ""), "signed_in");
  assert.equal(classifyLoginEnd(1, null, "Login failed: Request failed with status code 400"), "rejected");
  assert.equal(classifyLoginEnd(1, null, "Error: invalid_grant"), "rejected");
  assert.equal(classifyLoginEnd(1, null, "getaddrinfo ENOTFOUND platform.claude.com"), "network");
  assert.equal(classifyLoginEnd(1, null, "something else broke"), "cli_failed");
  assert.equal(classifyLoginEnd(null, "SIGKILL", ""), "cli_failed");
  assert.equal(classifyLoginEnd(0, "SIGTERM", ""), "cli_failed");
});
