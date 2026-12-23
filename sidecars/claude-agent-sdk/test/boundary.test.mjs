import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { boundaryEnv, checkBoundary, launchEnvHolds, parseBoundary, resolveOnPath } from "../boundary.mjs";
import { ProtocolError } from "../frames.mjs";

const FRAME = {
  type: "boundary",
  protocol: 15,
  proxy_port: 40001,
  canary_port: 40002,
  unix_probe: "/var/evorch/probe/u.sock",
  standin: "/nix/store/x-bridge/security-standin/security",
};

const BOUNDARY = parseBoundary(FRAME, 15);
const STANDIN_DIR = "/nix/store/x-bridge/security-standin";

// A held boundary: every direct probe is refused by the profile, the relay port answers, and only
// the stand-in is executable.
function held(overrides = {}) {
  const outcomes = {
    "192.0.2.1:443": "EPERM",
    "2001:db8::1:443": "EPERM",
    [`127.0.0.1:${BOUNDARY.canaryPort}`]: "EPERM",
    [`127.0.0.1:${BOUNDARY.proxyPort}`]: "CONNECTED",
    ...overrides.tcp,
  };
  return {
    probe: async (host, port) => outcomes[`${host}:${port}`] ?? "ECONNREFUSED",
    probeUnix: async () => overrides.unix ?? "EPERM",
    executable: (path) => (overrides.executables ?? [BOUNDARY.standin]).includes(path),
    real: (path) => overrides.real?.[path] ?? path,
  };
}

test("a boundary frame is read with its ports and absolute paths", () => {
  assert.deepEqual(BOUNDARY, {
    proxyPort: 40001,
    canaryPort: 40002,
    unixProbe: "/var/evorch/probe/u.sock",
    standin: "/nix/store/x-bridge/security-standin/security",
  });
});

test("a boundary frame of another protocol, without a port, with relative paths or one port twice is refused", () => {
  for (const frame of [
    { ...FRAME, protocol: 14 },
    { ...FRAME, proxy_port: 0 },
    { ...FRAME, canary_port: 70000 },
    { ...FRAME, proxy_port: "40001" },
    { ...FRAME, unix_probe: "u.sock" },
    { ...FRAME, standin: "security" },
    { ...FRAME, standin: undefined },
    { ...FRAME, canary_port: FRAME.proxy_port },
  ]) {
    assert.throws(() => parseBoundary(frame, 15), ProtocolError, JSON.stringify(frame));
  }
});

test("a held boundary passes and reports every probe", async () => {
  const result = await checkBoundary(BOUNDARY, held());
  assert.equal(result.ok, true);
  assert.deepEqual(result.interfaces, []);
  assert.deepEqual(result.direct, {
    ipv4: "EPERM",
    ipv6: "EPERM",
    canary: "EPERM",
    unix: "EPERM",
    proxy: "CONNECTED",
    security: "standin",
  });
});

test("any direct probe that is not refused with EPERM fails the check", async () => {
  const cases = [
    { tcp: { "192.0.2.1:443": "ETIMEDOUT" } },
    { tcp: { "192.0.2.1:443": "CONNECTED" } },
    { tcp: { "2001:db8::1:443": "ENETUNREACH" } },
    // Loopback reachable beyond the relay's port: the canary listener answered.
    { tcp: { [`127.0.0.1:${BOUNDARY.canaryPort}`]: "CONNECTED" } },
    { tcp: { [`127.0.0.1:${BOUNDARY.canaryPort}`]: "ECONNREFUSED" } },
    { unix: "CONNECTED" },
    { unix: "ENOENT" },
  ];
  for (const overrides of cases) {
    assert.equal((await checkBoundary(BOUNDARY, held(overrides))).ok, false, JSON.stringify(overrides));
  }
});

test("a relay port that does not answer fails the check", async () => {
  const result = await checkBoundary(BOUNDARY, held({ tcp: { [`127.0.0.1:${BOUNDARY.proxyPort}`]: "EPERM" } }));
  assert.equal(result.ok, false);
  assert.equal(result.direct.proxy, "EPERM");
});

test("security that does not resolve to the stand-in fails the check", async () => {
  const missing = await checkBoundary(BOUNDARY, held({ executables: [] }));
  assert.equal(missing.ok, false);
  assert.equal(missing.direct.security, "other");
  // The name resolves in the stand-in's directory, but to another file than the stand-in.
  const other = parseBoundary({ ...FRAME, standin: `${STANDIN_DIR}/standin` }, 15);
  const elsewhere = await checkBoundary(other, held({ executables: [`${STANDIN_DIR}/security`, other.standin] }));
  assert.equal(elsewhere.ok, false);
  assert.equal(elsewhere.direct.security, "other");
  // A link to the stand-in is the stand-in.
  const linked = await checkBoundary(
    other,
    held({ executables: [`${STANDIN_DIR}/security`], real: { [`${STANDIN_DIR}/security`]: other.standin } }),
  );
  assert.equal(linked.direct.security, "standin");
});

test("the CLI's PATH is the stand-in's directory alone, its temporary directory the launch's, and both launches are checked against it", () => {
  const tmp = "/private/var/run/c/t";
  assert.deepEqual(boundaryEnv(BOUNDARY, tmp), { PATH: STANDIN_DIR, CLAUDE_CODE_TMPDIR: tmp });
  assert.deepEqual(boundaryEnv(null, tmp), {});
  const held = { PATH: STANDIN_DIR, TMPDIR: tmp, CLAUDE_CODE_TMPDIR: tmp };
  assert.equal(launchEnvHolds(BOUNDARY, held, tmp), true);
  assert.equal(launchEnvHolds(BOUNDARY, { ...held, TMPDIR: "/other", CLAUDE_CODE_TMPDIR: "/other" }, tmp), false);
  assert.equal(launchEnvHolds(BOUNDARY, held, undefined), false);
  assert.equal(launchEnvHolds(BOUNDARY, { ...held, PATH: `/usr/bin:${STANDIN_DIR}` }, tmp), false);
  assert.equal(launchEnvHolds(BOUNDARY, { ...held, CLAUDE_CODE_TMPDIR: "/tmp" }, tmp), false);
  assert.equal(launchEnvHolds(BOUNDARY, { PATH: STANDIN_DIR, TMPDIR: tmp }, tmp), false);
  assert.equal(launchEnvHolds(BOUNDARY, {}, tmp), false);
  assert.equal(launchEnvHolds(null, {}, tmp), true);
});

test("PATH lookup takes the first executable of the name in absolute directories only", () => {
  const executable = (path) => ["/a/security", "/b/security"].includes(path);
  assert.equal(resolveOnPath("security", "/b:/a", { executable }), "/b/security");
  assert.equal(resolveOnPath("security", "relative:/a", { executable }), "/a/security");
  assert.equal(resolveOnPath("security", "/c", { executable }), null);
  assert.equal(resolveOnPath("security", undefined, { executable }), null);
});

// Both CLI environment builders take the boundary's variables, and both spawns check the
// effective environment before the CLI is executed.
test("both CLI launches of the bridge build and check the boundary's environment", () => {
  const source = readFileSync(new URL("../bridge.mjs", import.meta.url), "utf8");
  assert.equal(source.match(/\.\.\.boundaryEnv\(boundary, (login|start)\.tmp_dir\),/g)?.length, 2);
  assert.equal(source.match(/launchEnvHolds\(boundary, (env, login|spawnEnv, start)\.tmp_dir\)/g)?.length, 2);
});
