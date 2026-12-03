// Loopback listener inside the sandbox that hands every connection to the host's
// egress relay socket. The relay, not this process, decides which destinations
// exist; the namespace has no other route (ADR 0048, decision 4).

import { createConnection, createServer } from "node:net";

const MAX_CONNECTIONS = 32;

export async function startEgressForwarder(relaySocket) {
  const live = new Set();
  const server = createServer((client) => {
    if (live.size >= MAX_CONNECTIONS) {
      client.destroy();
      return;
    }
    const upstream = createConnection({ path: relaySocket });
    live.add(client);
    const close = () => {
      live.delete(client);
      client.destroy();
      upstream.destroy();
    };
    client.once("error", close);
    upstream.once("error", close);
    client.once("close", close);
    upstream.once("close", close);
    client.pipe(upstream);
    upstream.pipe(client);
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  return { port: server.address().port, close: () => server.close() };
}
