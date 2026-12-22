# A test-only store bundle for the Claude Agent SDK restart E2E: the normal bridge, started
# through a module loader hook (mcp-observer-hooks.mjs) that records every `tools/list` reply of
# the bridge's MCP server in the run's own config directory. The product bridge, its protocol
# and the pinned SDK and CLI are untouched; only the test reads what the hook wrote.
{ pkgs, original }:
pkgs.runCommand "evorch-claude-agent-sdk-mcp-observed" { nativeBuildInputs = [ pkgs.jq ]; } ''
  mkdir -p "$out"
  cp ${./mcp-observer-hooks.mjs} "$out/hooks.mjs"
  cat > "$out/observe.mjs" <<'JS'
  import { register } from "node:module";
  register(new URL("./hooks.mjs", import.meta.url));
  await import("file://${original}/bridge/bridge.mjs");
  JS
  # The CLI and, on darwin, the `security` stand-in (ADR 0053 D2) must live inside the bundle
  # directory; their bytes (and so the CLI's pinned hash) are the original's.
  cp "$(jq -r .cli ${original}/bundle.json)" "$out/claude"
  if jq -e .security_standin ${original}/bundle.json > /dev/null; then
    mkdir -p "$out/standin"
    cp "$(jq -r .security_standin ${original}/bundle.json)" "$out/standin/security"
  fi
  jq --arg dir "$out" \
    '.entry = ($dir + "/observe.mjs") | .cli = ($dir + "/claude") | .ro_paths += [$dir]
     | if .security_standin then .security_standin = ($dir + "/standin/security") else . end' \
    ${original}/bundle.json > "$out/bundle.json"
  cp ${original}/pin.json "$out/pin.json"
''
