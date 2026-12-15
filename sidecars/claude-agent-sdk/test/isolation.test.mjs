import assert from "node:assert/strict";
import test from "node:test";

import { checkIsolation } from "../isolation.mjs";

const DEV_HEADER =
  "Inter-|   Receive\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n";
const ROUTE_HEADER = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";

function dev(...names) {
  return DEV_HEADER + names.map((name) => `${name.padStart(6)}: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n`).join("");
}

async function check({ interfaces = ["lo"], routes = [], outcomes = {} }) {
  const files = {
    "/proc/net/dev": dev(...interfaces),
    "/proc/net/route": ROUTE_HEADER + routes.map((route) => `${route}\n`).join(""),
  };
  const probe = async (host) => outcomes[host] ?? "ENETUNREACH";
  return checkIsolation({ read: (path) => files[path], probe });
}

test("a loopback-only namespace passes", async () => {
  assert.equal((await check({})).ok, true);
});

test("the kernel's fallback tunnel devices do not fail an otherwise isolated namespace", async () => {
  const result = await check({ interfaces: ["lo", "tunl0", "sit0", "ip6tnl0"] });
  assert.equal(result.ok, true);
  assert.deepEqual(result.interfaces, ["lo", "tunl0", "sit0", "ip6tnl0"]);
  assert.equal(result.ipv4Routes, 0);
});

test("an IPv4 route fails the check, with or without extra interfaces", async () => {
  const route = "eth0\t00000000\t0102A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0";
  assert.equal((await check({ routes: [route] })).ok, false);
  assert.equal((await check({ interfaces: ["lo", "tunl0"], routes: [route] })).ok, false);
});

test("a direct connect that does not end in ENETUNREACH fails the check", async () => {
  for (const host of ["192.0.2.1", "2001:db8::1"]) {
    for (const outcome of ["CONNECTED", "TIMEOUT", "ECONNREFUSED"]) {
      const result = await check({ interfaces: ["lo", "sit0"], outcomes: { [host]: outcome } });
      assert.equal(result.ok, false, `${host} ${outcome}`);
    }
  }
});
