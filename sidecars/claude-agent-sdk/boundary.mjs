// Start-up self-check on macOS (ADR 0053 D3), run before the SDK is imported. Seatbelt gives the
// child no private loopback, so the values the check needs are the launch's own: the host sends
// them in a `boundary` frame, which on macOS is the first frame the bridge reads. The host's
// profile is the enforcement; this proves it held in the process that actually runs, and the
// bridge refuses to start otherwise, as `isolation.mjs` does on Linux. No fallback exists.

import { accessSync, constants, realpathSync } from "node:fs";
import { createConnection } from "node:net";
import { delimiter, dirname, isAbsolute, join } from "node:path";

import { ProtocolError } from "./frames.mjs";

// Documentation-only addresses: nothing legitimately listens there.
const DIRECT = [
  { name: "ipv4", host: "192.0.2.1", port: 443 },
  { name: "ipv6", host: "2001:db8::1", port: 443 },
];

function outcomeOf(options) {
  return new Promise((resolve) => {
    const socket = createConnection(options);
    socket.setTimeout(1500, () => {
      socket.destroy();
      resolve("TIMEOUT");
    });
    socket.once("error", (error) => resolve(error.code ?? "ERROR"));
    socket.once("connect", () => {
      socket.destroy();
      resolve("CONNECTED");
    });
  });
}

const tcpOutcome = (host, port) => outcomeOf({ host, port });
const unixOutcome = (path) => outcomeOf({ path });

function port(value, name) {
  if (!Number.isSafeInteger(value) || value < 1 || value > 65535) throw new ProtocolError(`boundary.${name} is not a port`);
  return value;
}

function absolute(value, name) {
  if (typeof value !== "string" || !isAbsolute(value)) throw new ProtocolError(`boundary.${name} must be an absolute path`);
  return value;
}

// The `boundary` frame: the relay's loopback port, a canary port on which the host listens for
// this check alone, a Unix socket outside the boundary on which the host listens too, and the
// `security` stand-in of the bundle.
export function parseBoundary(frame, protocol) {
  if (frame.protocol !== protocol) throw new ProtocolError(`unsupported protocol ${frame.protocol}`);
  const boundary = {
    proxyPort: port(frame.proxy_port, "proxy_port"),
    canaryPort: port(frame.canary_port, "canary_port"),
    unixProbe: absolute(frame.unix_probe, "unix_probe"),
    standin: absolute(frame.standin, "standin"),
  };
  if (boundary.proxyPort === boundary.canaryPort) throw new ProtocolError("boundary.canary_port is the proxy port");
  return boundary;
}

// The environment both CLI launches (`login` and `start`) take from the boundary: `PATH` holds
// the stand-in's directory and nothing else, so `security` resolves to the stand-in, and the
// CLI's own temporary directory is the launch's `TMPDIR` (it would otherwise use the shared
// `/tmp/claude-<uid>`, which the profile keeps closed).
export function boundaryEnv(boundary, tmpDir) {
  return boundary ? { PATH: dirname(boundary.standin), CLAUDE_CODE_TMPDIR: tmpDir } : {};
}

// The program `PATH` resolves `name` to, as a shell's lookup would: the first directory that
// holds an executable of that name. `null` when none does.
export function resolveOnPath(name, path, { executable = isExecutable } = {}) {
  for (const directory of (path ?? "").split(delimiter)) {
    if (!isAbsolute(directory)) continue;
    const candidate = join(directory, name);
    if (executable(candidate)) return candidate;
  }
  return null;
}

function isExecutable(path) {
  try {
    accessSync(path, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function sameFile(a, b, real) {
  try {
    return real(a) === real(b);
  } catch {
    return false;
  }
}

// Every condition of ADR 0053 D3: direct IPv4, IPv6 and the canary port fail with EPERM, the Unix
// socket outside the boundary is refused with EPERM, the relay's port answers, and `security` on
// the CLI's PATH is the stand-in. `probe`, `probeUnix`, `executable` and `real` are injectable
// for tests.
export async function checkBoundary(
  boundary,
  { probe = tcpOutcome, probeUnix = unixOutcome, executable = isExecutable, real = realpathSync } = {},
) {
  const direct = {};
  for (const { name, host, port: target } of DIRECT) direct[name] = await probe(host, target);
  direct.canary = await probe("127.0.0.1", boundary.canaryPort);
  direct.unix = await probeUnix(boundary.unixProbe);
  const proxy = await probe("127.0.0.1", boundary.proxyPort);
  const resolved = resolveOnPath("security", boundaryEnv(boundary).PATH, { executable });
  const security = resolved !== null && sameFile(resolved, boundary.standin, real) ? "standin" : "other";
  const ok =
    ["ipv4", "ipv6", "canary", "unix"].every((name) => direct[name] === "EPERM") &&
    proxy === "CONNECTED" &&
    security === "standin";
  return { ok, interfaces: [], direct: { ...direct, proxy, security } };
}

// Whether the effective environment of a CLI launch keeps the boundary's `PATH` and the frame's
// temporary directory (`tmpDir`) as both `TMPDIR` and `CLAUDE_CODE_TMPDIR`. Checked at both spawns
// (`login` and the SDK's `start`), right before the CLI is executed.
export function launchEnvHolds(boundary, env, tmpDir) {
  if (!boundary) return true;
  const expected = boundaryEnv(boundary, tmpDir);
  return (
    typeof tmpDir === "string" &&
    env?.PATH === expected.PATH &&
    env?.TMPDIR === tmpDir &&
    env?.CLAUDE_CODE_TMPDIR === tmpDir
  );
}
