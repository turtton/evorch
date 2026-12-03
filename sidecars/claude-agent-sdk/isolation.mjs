// Start-up self-check run inside the product bwrap namespace, before the SDK is
// imported: the only reachable network is loopback. The host launcher is the
// enforcement; this proves it held in the namespace we actually run in, and the
// bridge refuses to start otherwise (ADR 0048, decision 4). No fallback exists.

import { readFileSync } from "node:fs";
import { createConnection } from "node:net";

// Documentation-only addresses: nothing legitimately listens there.
const PROBES = [
  { family: "ipv4", host: "192.0.2.1" },
  { family: "ipv6", host: "2001:db8::1" },
];

function connectOutcome(host) {
  return new Promise((resolve) => {
    const socket = createConnection({ host, port: 443 });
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

export async function checkIsolation() {
  const interfaces = readFileSync("/proc/net/dev", "utf8")
    .split("\n")
    .slice(2)
    .map((line) => line.split(":")[0].trim())
    .filter(Boolean);
  const ipv4Routes = readFileSync("/proc/net/route", "utf8").split("\n").slice(1).filter((l) => l.trim()).length;
  const direct = {};
  for (const { family, host } of PROBES) direct[family] = await connectOutcome(host);
  const ok =
    interfaces.length === 1 &&
    interfaces[0] === "lo" &&
    ipv4Routes === 0 &&
    Object.values(direct).every((outcome) => outcome === "ENETUNREACH");
  return { ok, interfaces, ipv4Routes, direct };
}
