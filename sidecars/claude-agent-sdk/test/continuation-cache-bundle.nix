# A test-only store bundle so the *unmodified* runtime cache E2E can launch
# the normal bridge with G0's initial snapshot:false option.
{ flake, system }:
let
  pkgs = flake.inputs.nixpkgs.legacyPackages.${system};
  original = flake.packages.${system}.claude-agent-sdk-bridge;
  options = pkgs.writeText "probe.json" (builtins.toJSON {
    entry = "${original}/bridge/bridge.mjs";
    noSnapshot = true;
  });
in
pkgs.runCommand "evorch-g0-offline-cache-probe" { nativeBuildInputs = [ pkgs.jq ]; } ''
  mkdir -p "$out"
  cp ${./continuation-probe.mjs} "$out/probe.mjs"
  cp ${options} "$out/probe.json"
  cp "$(jq -r .cli ${original}/bundle.json)" "$out/claude"
  jq --arg dir "$out" \
    '.entry = ($dir + "/probe.mjs") | .cli = ($dir + "/claude") | .ro_paths += [$dir]' \
    ${original}/bundle.json > "$out/bundle.json"
''
