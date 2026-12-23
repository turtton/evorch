// G0 only. BridgeSession still launches the product bridge and the audited
// CLI under its normal namespace, guard, proxy, dummy credential and frames.
// This entry point interposes only at the SDK query boundary; it is not bundled.
import { appendFileSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { pathToFileURL } from "node:url";

const probe = JSON.parse(readFileSync(new URL("./probe.json", import.meta.url)));
const entry = pathToFileURL(probe.entry).href;
const sdkUrl = new URL("./node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs", entry).href;
const sdk = await import(sdkUrl);
const configDir = probe.config_dir ?? "/session/config";
const audit = (kind, value) => appendFileSync(`${configDir}/g0-audit.jsonl`, JSON.stringify({ kind, value }) + "\n");

let forkId;
if (probe.fork) {
  process.env.CLAUDE_CONFIG_DIR = configDir;
  const result = await sdk.forkSession(probe.fork, { dir: process.cwd() });
  forkId = result.sessionId;
  audit("fork", { from: probe.fork, to: forkId });
}

export function query({ prompt, options }) {
  if (probe.noSnapshot) {
    options.systemPrompt = { type: "custom", prompt: options.systemPrompt, snapshot: false };
  }
  if (forkId) options.resume = forkId;

  const server = options.mcpServers.evorch.instance;
  const connect = server.connect.bind(server);
  server.connect = (transport) => {
    const send = transport.send.bind(transport);
    transport.send = (message) => {
      if (message.result?.tools) audit("mcp_catalog", message.result.tools);
      return send(message);
    };
    const connected = connect(transport);
    const receive = transport.onmessage;
    transport.onmessage = (message) => {
      if (message.method === "tools/call") audit("mcp_call", message.params);
      return receive(message);
    };
    return connected;
  };

  async function* input() {
    for await (const envelope of prompt) {
      const text = envelope.message.content;
      if (probe.userWithImage?.marker === text) envelope.message.content = probe.userWithImage.blocks;
      if (probe.resumeResults && text === probe.resumeResults) envelope.message.content = [];
      audit("sdk_input", envelope.message);
      yield envelope;
    }
  }
  return sdk.query({ prompt: input(), options });
}

registerHooks({
  resolve(specifier, context, next) {
    if (context.parentURL === entry && specifier === sdkUrl) {
      return { url: import.meta.url, shortCircuit: true };
    }
    return next(specifier, context);
  },
});
await import(entry);
