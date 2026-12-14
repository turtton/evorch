# The OCI image of the S1 cluster pod (docs/dev/cluster-pod.md): one evorch core
# with its Web UI, the pinned Agent SDK bridge, nix and git, run as uid 1000.
#
# The image carries a whole /nix/store closure. A pod mounts a volume over /nix,
# so evorch-pod-seed (an init container) copies the closure listed in
# /etc/evorch-pod from the image into the volume and registers and verifies it
# there; the containers refuse to start without that verification.
{ pkgs, evorch, bridge }:
let
  inherit (pkgs) lib;
  uid = 1000;

  # `evorch` (the CLI) with a stub evorch-core beside it. The CLI starts the
  # evorch-core next to its own executable when no core answers; here that is
  # a file that only explains that the StatefulSet owns the core, so a CLI
  # call can never start a second core. The real evorch-core is never on PATH.
  podClient = pkgs.runCommand "evorch-pod-client" { } ''
    mkdir -p $out/bin
    cp ${evorch}/bin/evorch $out/bin/evorch
    cat > $out/bin/evorch-core <<'EOF'
    #!${pkgs.runtimeShell}
    echo "evorch-core is managed by the StatefulSet; not starting another core" >&2
    exit 1
    EOF
    chmod 0555 $out/bin/evorch $out/bin/evorch-core
    # The local tools (`evorch inspect`, `evorch maintenance`) run in the evorch-offline
    # beside the CLI. A link keeps it with its guard bundle and helper in the evorch store
    # (it binds itself to the bundle beside its own, resolved, path) and copies nothing.
    ln -s ${evorch}/bin/evorch-offline $out/bin/evorch-offline
  '';

  scriptEnv = {
    EVORCH_POD_CORE = "${evorch}/bin/evorch-core";
    EVORCH_POD_CLIENT = "${podClient}/bin/evorch";
    EVORCH_POD_INIT = "${pkgs.tini}/bin/tini";
    EVORCH_SDK_BRIDGE = "${bridge}";
  };

  script = name: runtimeInputs: files: pkgs.writeShellApplication {
    name = "evorch-pod-${name}";
    inherit runtimeInputs;
    runtimeEnv = scriptEnv;
    text = lib.concatMapStrings builtins.readFile ([ ./pod/lib.sh ] ++ files);
  };

  tools = with pkgs; [ coreutils util-linux gnugrep gnused gawk findutils jq curl git nix socat procps ];
  podScripts = [
    (script "volume-owner" [ pkgs.coreutils ] [ ./pod/volume-owner.sh ])
    (script "seed" tools [ ./pod/seed.sh ])
    (script "core" tools [ ./pod/core.sh ])
    (script "aux" tools [ ./pod/aux.sh ])
    (script "cli" tools [ ./pod/cli.sh ])
    (script "setup" tools [ ./pod/setup.sh ])
    (script "devenv-warm" tools [ ./pod/devenv-warm.sh ])
  ];

  nixConf = pkgs.writeTextDir "etc/nix/nix.conf" ''
    sandbox = false
    build-users-group =
    experimental-features = nix-command flakes
    build-dir = /nix/var/nix/builds
    substituters = https://cache.nixos.org https://attic.taile2777.ts.net/home https://attic.taile2777.ts.net/evorch
    trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY= home:00byWMpTTw/3xTntv8EF6LQmlWlR9RU5Tl0GVG5Vwn8= evorch:3SVh1bZasXKr2msvXipPMDhIMbfWHCncCRLK1ovZwyQ=
  '';

  # Names the store paths that belong to the image but that no program in /bin
  # points at (the bridge bundle and the CLI), so the closure includes them.
  roots = pkgs.writeTextDir "share/evorch-pod/roots" ''
    bridge ${bridge}
    client ${podClient}
  '';

  fakeNss = pkgs.dockerTools.fakeNss.override {
    extraPasswdLines = [ "evorch:x:${toString uid}:${toString uid}::/home/evorch:/bin/bash" ];
    extraGroupLines = [ "evorch:x:${toString uid}:" ];
  };

  rootEnv = pkgs.buildEnv {
    name = "evorch-pod-root";
    paths = (with pkgs; [
      bashInteractive coreutils findutils gnugrep gnused gawk gnutar gzip xz diffutils which
      git nix jq curl socat procps iproute2 util-linux tini
      dockerTools.usrBinEnv dockerTools.caCertificates
    ]) ++ podScripts ++ [ nixConf roots fakeNss ];
    pathsToLink = [ "/bin" "/etc" "/share" "/usr" ];
  };

  seedInfo = pkgs.closureInfo { rootPaths = [ rootEnv bridge podClient ]; };
  generation = builtins.substring 0 32 (builtins.baseNameOf seedInfo.outPath);

  podStream = pkgs.dockerTools.streamLayeredImage {
    name = "evorch-pod";
    tag = "latest";
    maxLayers = 64;
    contents = [ rootEnv ];
    fakeRootCommands = ''
      mkdir -p tmp var/tmp home/evorch nix mnt/nix mnt/home run/evorch etc/evorch-pod
      chmod 1777 tmp var/tmp
      chown ${toString uid}:${toString uid} home/evorch
      cp ${seedInfo}/store-paths ${seedInfo}/registration etc/evorch-pod/
      printf '%s\n' ${generation} > etc/evorch-pod/generation
      printf '%s\n' "env ${rootEnv}" "bridge ${bridge}" "client ${podClient}" > etc/evorch-pod/roots
    '';
    config = {
      User = "${toString uid}:${toString uid}";
      WorkingDir = "/home/evorch";
      Env = [
        "PATH=/bin:/usr/bin"
        "HOME=/home/evorch"
        "LANG=C.UTF-8"
        "SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt"
        "EVORCH_SDK_BRIDGE=${bridge}"
        "XDG_RUNTIME_DIR=/run/evorch/xdg"
      ];
      Cmd = [ "/bin/evorch-pod-core" ];
    };
  };
in
# An OCI image layout directory (oci-layout, index.json, blobs/sha256): the
# artifact that is pushed with `skopeo copy oci:<out>:latest docker://...`.
pkgs.runCommand "evorch-pod-image"
  {
    nativeBuildInputs = [ pkgs.skopeo pkgs.jq pkgs.coreutils ];
    passthru = { inherit podStream podClient rootEnv seedInfo generation; };
  }
  ''
    export HOME=$TMPDIR
    ${podStream} > image.tar
    mkdir -p $out
    skopeo --insecure-policy copy --dest-compress-format gzip \
      docker-archive:image.tar oci:$out:latest

    test "$(jq -r .imageLayoutVersion $out/oci-layout)" = 1.0.0
    manifest=$(jq -r '.manifests[0].digest' $out/index.json)
    test "$(jq -r '.manifests | length' $out/index.json)" = 1
    blob() { echo "$out/blobs/sha256/''${1#sha256:}"; }
    test "$(jq -r .mediaType $(blob $manifest))" = application/vnd.oci.image.manifest.v1+json
    test "$(jq -r .config.mediaType $(blob $manifest))" = application/vnd.oci.image.config.v1+json
    test "$(jq -r '[.layers[].mediaType] | unique | join(",")' $(blob $manifest))" = application/vnd.oci.image.layer.v1.tar+gzip
    for f in $out/blobs/sha256/*; do
      test "$(sha256sum $f | cut -d' ' -f1)" = "$(basename $f)"
    done
    config=$(skopeo inspect --config oci:$out:latest)
    test "$(jq -r .config.User <<< "$config")" = ${toString uid}:${toString uid}
    test "$(jq -r '.config.Cmd | join(" ")' <<< "$config")" = /bin/evorch-pod-core
    jq -e '.config.Env | index("EVORCH_SDK_BRIDGE=${bridge}") and index("HOME=/home/evorch") and index("PATH=/bin:/usr/bin")' <<< "$config" > /dev/null

    # The core is not started as PID 1 by itself: the manifest runs /bin/evorch-pod-core
    # (it overrides Cmd), and that script runs the core under tini.
    test -x ${rootEnv}/bin/tini
    core=${rootEnv}/bin/evorch-pod-core
    grep -qF '${pkgs.tini}/bin/tini' $core
    grep -qF 'exec "''${EVORCH_POD_INIT:?}" -g -- "''${EVORCH_POD_CORE:?}"' $core
    # `evorch inspect` and the other local tools need the offline tool beside the CLI.
    test "$(readlink ${podClient}/bin/evorch-offline)" = ${evorch}/bin/evorch-offline
    test -x ${podClient}/bin/evorch-offline
  ''
