// The login mode of the bridge (ADR 0048, sign-in): what the bridge accepts from the official
// `claude auth login --claudeai` and what it lets leave. Kept apart from bridge.mjs so that the
// rules are tested without a CLI.
//
// Nothing the CLI prints leaves the bridge as text: the one thing the host gets is the
// authorization URL, after it passed the closed rule below, and the end is one of four codes.
// The code the person pastes goes the other way, into the CLI's stdin, and is never echoed,
// logged or put in an error.

export const LOGIN_OUTCOMES = ["signed_in", "rejected", "network", "cli_failed"];

const AUTHORIZE_HOST = "claude.com";
const AUTHORIZE_PATH = "/cai/oauth/authorize";
const REDIRECT_URI = "https://platform.claude.com/oauth/code/callback";
// The keys the CLI of the first shape (2.1.329) puts on its URL, in this closed set and nowhere else.
const QUERY_KEYS = new Set(["code", "client_id", "response_type", "redirect_uri", "scope", "code_challenge", "code_challenge_method", "state"]);
// The second, separate shape of the page: what the pinned CLI (2.1.355) prints is
// `https://claude.ai/oauth/authorize?<one opaque token>`, with no key, no redirect and no state
// in the URL (user decision question-f1be97248255cada769c9d39432d5a70-0). Nothing of the first
// rule is relaxed for it; the two shapes do not overlap.
const OPAQUE_HOST = "claude.ai";
const OPAQUE_PATH = "/oauth/authorize";
const OPAQUE_TOKEN = /^[A-Za-z0-9_-]{16,128}$/;
const MAX_URL_BYTES = 4096;
const MAX_CODE_BYTES = 2048;

// The authorization URL of the person's browser, or `null` for anything that is not exactly the
// official page of the official client with the fixed redirect. `state` is what the CLI will
// compare the pasted code against: the host checks the code's second half against it first.
export function checkAuthorizeUrl(text) {
  if (typeof text !== "string" || text.length === 0 || Buffer.byteLength(text) > MAX_URL_BYTES) return null;
  let url;
  try {
    url = new URL(text);
  } catch {
    return null;
  }
  if (url.protocol !== "https:") return null;
  if (url.hostname === OPAQUE_HOST) return checkOpaqueUrl(url);
  if (url.hostname !== AUTHORIZE_HOST || url.port !== "" || url.username !== "" || url.password !== "") return null;
  if (url.pathname !== AUTHORIZE_PATH || url.hash !== "") return null;
  const seen = new Set();
  for (const key of url.searchParams.keys()) {
    if (!QUERY_KEYS.has(key) || seen.has(key)) return null;
    seen.add(key);
  }
  const get = (key) => url.searchParams.get(key);
  if (get("redirect_uri") !== REDIRECT_URI || get("response_type") !== "code" || get("code_challenge_method") !== "S256") return null;
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(get("client_id") ?? "")) return null;
  const state = get("state") ?? "";
  if (!/^[A-Za-z0-9_-]{16,128}$/.test(state) || !/^[A-Za-z0-9_-]{16,128}$/.test(get("code_challenge") ?? "")) return null;
  return { url: url.href, state };
}

// The page of the second shape. Its `state` is `null`: the URL carries none, so the host has no
// state to pre-check the pasted code against (the CLI still verifies `<code>#<state>` itself).
function checkOpaqueUrl(url) {
  if (url.port !== "" || url.username !== "" || url.password !== "" || url.hash !== "" || url.href.includes("#") || url.pathname !== OPAQUE_PATH) return null;
  // `search` is `?` and the token; a token that holds `=`, `&` or anything else is no token.
  if (!url.search.startsWith("?") || !OPAQUE_TOKEN.test(url.search.slice(1))) return null;
  return { url: url.href, state: null };
}

// The first `https://` token of what the CLI printed, if any (the URL line has no spaces).
export function findUrl(output) {
  const match = /https:\/\/[^\s"'<>]+/.exec(output);
  return match === null ? null : match[0];
}

// The pasted authorization code as the CLI wants it: `<code>#<state>`, one line, no whitespace
// or control character, bounded.
export function checkCode(code) {
  if (typeof code !== "string" || code.length === 0 || Buffer.byteLength(code) > MAX_CODE_BYTES) return false;
  return /^[\x21-\x7e]+$/.test(code) && /^[^#]+#[^#]+$/.test(code);
}

// How the CLI ended, as one closed code. Its text is read here and goes no further.
export function classifyLoginEnd(exitCode, signal, output) {
  if (exitCode === 0 && signal === null) return "signed_in";
  const text = String(output ?? "");
  if (/status code (400|401|403)|invalid[_ ]grant|invalid[_ ]code|authentication failed|expired/i.test(text)) return "rejected";
  if (/ENOTFOUND|ECONNREFUSED|ECONNRESET|ETIMEDOUT|EAI_AGAIN|EHOSTUNREACH|ENETUNREACH|getaddrinfo|network|socket|proxy|timeout|timed out|unable to connect|fetch failed/i.test(text)) return "network";
  return "cli_failed";
}
