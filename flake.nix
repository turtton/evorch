{
  description = "A basic flake with a shell";

  nixConfig = {
    extra-substituters = [ "https://attic.taile2777.ts.net/evorch" ];
    extra-trusted-public-keys = [ "evorch:3SVh1bZasXKr2msvXipPMDhIMbfWHCncCRLK1ovZwyQ=" ];
  };

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.systems.url = "github:nix-systems/default";
  inputs.flake-utils = {
    url = "github:numtide/flake-utils";
    inputs.systems.follows = "systems";
  };
  inputs.crane.url = "github:ipetkov/crane";
  inputs.fenix = {
    url = "github:nix-community/fenix";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  # No `follows`: it keeps its own nixpkgs / fenix / crane so that the cargo
  # package is the derivation turtton/cargo pushes to attic.
  inputs.turtton-cargo.url = "github:turtton/cargo/v0.103.0-9-turtton.10";

  outputs =
    { self, nixpkgs, flake-utils, crane, fenix, ... }@inputs:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        productLicense = with pkgs.lib.licenses; [ mit asl20 ];
        fenixPkgs = fenix.packages.${system};
        rustToolchainManifestHash = "sha256-zm3dyIY2T414ZRR3EhLOvptzG6gta4WZUcawzMUWtqI=";
        # Darwin takes the `minimal` profile plus the file's components rather
        # than the `default` profile: the default adds rust-docs, tens of
        # thousands of HTML files whose copy into the store on-access malware
        # scanners on macOS stall for hours. Linux keeps the file as is.
        rustToolchainSpec = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
        rustToolchain =
          if pkgs.stdenv.hostPlatform.isDarwin then
            let
              channel = fenixPkgs.toolchainOf {
                channel = rustToolchainSpec.channel;
                sha256 = rustToolchainManifestHash;
              };
              names = pkgs.lib.unique (channel.manifest.profiles.minimal ++ rustToolchainSpec.components or [ ]);
            in
            fenixPkgs.combine (map (name: channel.${name}) (builtins.filter (name: channel ? ${name}) names))
          else
            fenixPkgs.fromToolchainFile {
              file = ./rust-toolchain.toml;
              sha256 = rustToolchainManifestHash;
            };
        # The nightly of the dylint lints (lints/, docs/dev/dylint.md): a separate
        # toolchain pinned by lints/rust-toolchain.toml and the SHA-256 of that
        # day's dist manifest. Only devShells.dylint reads it.
        dylintToolchain = fenixPkgs.fromToolchainFile {
          file = ./lints/rust-toolchain.toml;
          sha256 = "8ccaced09f209becc9c732ff86e5ec3373cc4b45e3ccd80c1cfb06bbabd88807";
        };
        lefthookHooked = pkgs.writeShellScriptBin "lefthook" ''
          export TERM=dumb
          exec ${pkgs.lefthook}/bin/lefthook "$@"
        '';
        craneLib = (crane.mkLib pkgs).overrideToolchain (_p: rustToolchain);
        # Only the two product deps builds (cargoArtifacts, cefCargoArtifacts) use
        # this scope. Those builds neither run nor compile tests, benches or
        # examples (`cargoCheckCommand = "true"`, `doCheck = false`), so their
        # `[[test]]`, `[[bench]]` and `[[example]]` tables must not be inputs of the
        # dummy source: adding, moving or renaming a test target would otherwise
        # change the deps derivation and rebuild every dependency from scratch.
        # Only the exact top-level tables are dropped (`features.test`,
        # `profile.test` and `[[bin]]` stay), on top of crane's default clean-up.
        # testCargoArtifacts keeps the unmodified `craneLib`: it builds the tests.
        productCraneLib = craneLib.overrideScope (final: prev: {
          mkDummySrc = args: prev.mkDummySrc (args // {
            cleanCargoTomlFilter = path:
              final.filters.cargoTomlDefault path
              && !(builtins.elem path [ [ "test" ] [ "bench" ] [ "example" ] ]);
          });
        });
        # Loaded by winit and wgpu at runtime; the GUI wrappers and the dev
        # shell put them on LD_LIBRARY_PATH. Linux only: on Darwin winit and
        # wgpu use AppKit and Metal from the SDK, and nixpkgs has no wayland.
        guiLibraries = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
          pkgs.wayland
          pkgs.libxkbcommon
          pkgs.vulkan-loader
          pkgs.libx11
          pkgs.libxcursor
          pkgs.libxi
          pkgs.libxrandr
        ];
        # The Wayland protocol XML of the Linux GUI stack; nothing reads it on Darwin.
        guiBuildData = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.wayland-protocols ];
        # mesa supplies lavapipe, the software Vulkan driver the dev shell's
        # headless captures render with: mkShell puts mesa/share on
        # XDG_DATA_DIRS, where the Vulkan loader finds its ICD.
        #
        # The packages leave mesa out, which keeps mesa, LLVM and Python
        # (~0.9 GiB) out of their closures. Their wrappers set no
        # XDG_DATA_DIRS, so the Vulkan loader never found mesa's drivers, and
        # NixOS and nixGL name libEGL_mesa in their EGL vendor files by
        # absolute path. The one setup found to load mesa from LD_LIBRARY_PATH
        # no longer starts: a non-NixOS host without a usable Vulkan driver,
        # where the user's LD_LIBRARY_PATH carries libglvnd's libEGL and the
        # host's vendor file names libEGL_mesa.so.0 without a path, as
        # Debian/Ubuntu's /usr/share/glvnd/egl_vendor.d/50_mesa.json does.
        # Use nixGL there, or a mesa from the nixpkgs of the installed evorch
        # revision (lvp is lavapipe; radeon_icd, intel_icd, ... use the GPU):
        #   mesa=$(nix build --inputs-from github:turtton/evorch/<rev> nixpkgs#mesa --no-link --print-out-paths)
        #   VK_DRIVER_FILES=$mesa/share/vulkan/icd.d/lvp_icd.x86_64.json evorch-gui
        #   __EGL_VENDOR_LIBRARY_FILENAMES=$mesa/share/glvnd/egl_vendor.d/50_mesa.json evorch-gui
        devShellGuiLibraries = guiLibraries ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.mesa ];
        runtimeLibraries = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
          pkgs.stdenv.cc.cc.lib
        ];
        # CEF is hashed for x86_64-linux only (see cefDist below).
        isCefSystem = system == "x86_64-linux";
        isLinux = pkgs.stdenv.hostPlatform.isLinux;
        # The exec-type process guard (D-7, crates/process-guard): Linux only. It
        # is built by the same cargo invocation as the programs that start it
        # (so the same release profile, toolchain and source), installed beside
        # their real ELFs and sealed there with a guard-bundle.json that binds
        # the callers (scripts/guard-artifact.sh seal). `cargo` does not build
        # the helper because a package depends on its library, so every
        # selection below names the package and the bin explicitly.
        guardPackageArgs = pkgs.lib.optionalString isLinux " -p process-guard";
        guardBinArgs = pkgs.lib.optionalString isLinux " --bin evorch-process-guard";
        # `source_sha` of a bundle must be a 40-digit hex commit. A build from
        # a tree without a git revision (dirty, or a plain path) records the
        # all-zero value, which is how the bundle says the commit is unknown.
        guardSourceSha = self.rev or "0000000000000000000000000000000000000000";
        # The recipe a bundle records is the cargo invocation the package
        # really ran: crane runs `cargo build --profile release` with these
        # arguments, which is `--release`, and `--locked` is in each
        # cargoExtraArgs below.
        guardBuildRecipe = args: builtins.toJSON (
          [ "build" "--locked" "--release" ]
          ++ builtins.filter (a: a != "") (pkgs.lib.splitString " " args)
        );
        # Seals the helper cargo installed beside its callers: `dir` holds the
        # real ELFs (no PATH wrapper), `callers` are `role:path`. Run it after
        # autoPatchelf and the wrappers, because the bundle pins the SHA-256 of
        # every caller as shipped. autoPatchelf runs as a postFixupHook, which
        # follows the `postFixup` string, so this is registered as a hook from
        # `preFixup` (see guardSealHook).
        guardSealCommand = { dir, args, callers }: ''
          PATH=${pkgs.lib.makeBinPath [ pkgs.jq pkgs.coreutils pkgs.bash ]}:$PATH \
            GITHUB_SHA=${guardSourceSha} \
            bash ${./scripts/guard-artifact.sh} seal \
              "${dir}/evorch-process-guard" "${dir}" distribution release \
              '${guardBuildRecipe args}' ${pkgs.lib.concatStringsSep " " callers} > /dev/null
        '';
        guardSealHook = seal: pkgs.lib.optionalString isLinux ''
          evorchSealGuardBundle() {
            ${seal}
          }
          postFixupHooks+=(evorchSealGuardBundle)
        '';
        # install check of a sealed bundle: manifest, helper and caller hashes,
        # the helper's own check, and a child started through the pinned image
        # (the helper executes itself with --describe, no shell is involved).
        guardInstallCheck = manifest: pkgs.lib.optionalString isLinux ''
          bash ${./scripts/guard-artifact.sh} verify "${manifest}"
          bash ${./scripts/guard-artifact.sh} smoke "${manifest}"
        '';
        # The resident Claude Agent SDK bridge of ADR 0048 (sidecars/claude-agent-sdk):
        # one verification unit of Node (nixpkgs), the SDK and the Claude Code CLI it
        # pins. The tarballs come from package-lock.json (resolved URL + integrity);
        # the CLI's own SHA-256 and the SDK entry point's are checked against
        # pin.json, so a changed upstream artifact fails the build. Nothing is
        # installed, downloaded or updated at run time and no `node`/`claude` is
        # looked up on PATH: bundle.json names absolute store paths. The CLI is
        # deliberately left unpatched (its hash is the pinned one). On Linux the ELF
        # runs through the store's glibc loader bound by the sandbox launcher; on
        # aarch64-darwin (ADR 0053 D1) the Mach-O keeps Anthropic's signature and
        # links only system libraries, so there is no loader, and the bundle carries
        # the `security` stand-in of ADR 0053 D2 alone in its own directory.
        sdkPin = builtins.fromJSON (builtins.readFile ./sidecars/claude-agent-sdk/pin.json);
        sdkPlatform = sdkPin.platforms.${system} or null;
        # Only a `verified` pin is embedded in the products (ADR 0053 D1); a `candidate`
        # bridge is still a flake output that development and CI build and test.
        sdkEmbedded = sdkPlatform != null && sdkPlatform.status == "verified";
        securityStandin = pkgs.stdenv.mkDerivation {
          pname = "evorch-claude-agent-sdk-security-standin";
          version = "1";
          src = ./sidecars/claude-agent-sdk/security-standin;
          buildPhase = ''
            $CC -O2 -Wall -Wextra -Werror -o security security.c
          '';
          installPhase = ''
            install -Dm0555 security $out/bin/security
          '';
          meta.platforms = [ "aarch64-darwin" ];
        };
        claudeAgentSdkBridge =
          let
            dir = ./sidecars/claude-agent-sdk;
            lock = builtins.fromJSON (builtins.readFile (dir + "/package-lock.json"));
            pin = sdkPin;
            platform = sdkPlatform;
            tarball = name: pkgs.fetchurl {
              url = lock.packages."node_modules/${name}".resolved;
              hash = lock.packages."node_modules/${name}".integrity;
            };
            node = pkgs.nodejs-slim_24;
            closure = pkgs.closureInfo { rootPaths = [ node ] ++ pkgs.lib.optionals isLinux [ pkgs.glibc ]; };
            # The platform part of bundle.json (schema 2): a loader and library path on Linux,
            # the stand-in on darwin; the core refuses the other platform's shape.
            platformArgs =
              if isLinux then ''
                --arg loader "${pkgs.glibc}/lib/${platform.loader}" \
                --arg libraryPath "${pkgs.glibc}/lib" \
              '' else ''
                --arg standin "$out/standin/security" \
              '';
            platformFields =
              if isLinux then "loader: $loader, library_path: $libraryPath,"
              else "security_standin: $standin,";
          in
          pkgs.stdenvNoCC.mkDerivation {
            pname = "evorch-claude-agent-sdk-bridge";
            version = pin.sdk.version;
            src = pkgs.lib.fileset.toSource {
              root = dir;
              fileset = pkgs.lib.fileset.unions [
                (dir + "/bridge.mjs")
                (dir + "/frames.mjs")
                (dir + "/result-stream.mjs")
                (dir + "/signals.mjs")
                (dir + "/mcp.mjs")
                (dir + "/isolation.mjs")
                (dir + "/boundary.mjs")
                (dir + "/egress-forwarder.mjs")
                (dir + "/redact.mjs")
                (dir + "/rejection.mjs")
                (dir + "/login.mjs")
                (dir + "/pin.json")
                (dir + "/test")
              ];
            };
            nativeBuildInputs = [ pkgs.jq ];
            # The CLI must stay byte-identical to the pinned artifact: no RPATH shrinking, patching
            # or re-signing.
            dontFixup = true;
            doCheck = true;
            checkPhase = ''
              ${node}/bin/node --test test/*.test.mjs
            '';
            installPhase = ''
              runHook preInstall
              bridge=$out/bridge
              mkdir -p $bridge/node_modules/@anthropic-ai/claude-agent-sdk \
                       $bridge/node_modules/${platform.package}
              cp bridge.mjs frames.mjs result-stream.mjs signals.mjs mcp.mjs isolation.mjs boundary.mjs egress-forwarder.mjs redact.mjs rejection.mjs login.mjs $bridge/
              cp pin.json $out/pin.json
              tar -xzf ${tarball "@anthropic-ai/claude-agent-sdk"} --strip-components=1 \
                -C $bridge/node_modules/@anthropic-ai/claude-agent-sdk
              tar -xzf ${tarball platform.package} --strip-components=1 \
                -C $bridge/node_modules/${platform.package}
              sdk=$bridge/node_modules/@anthropic-ai/claude-agent-sdk
              cli=$bridge/node_modules/${platform.package}/claude
              test "$(jq -r .version $sdk/package.json)" = ${pin.sdk.version}
              test "$(jq -r .claudeCodeVersion $sdk/package.json)" = ${pin.sdk.claudeCodeVersion}
              echo "${pin.sdk.sdkMjsSha256}  $sdk/sdk.mjs" | sha256sum -c -
              echo "${platform.cliSha256}  $cli" | sha256sum -c -
              test -x "$cli"
              ${pkgs.lib.optionalString (!isLinux) ''
                install -Dm0555 ${securityStandin}/bin/security $out/standin/security
              ''}
              jq -n \
                --arg entry "$bridge/bridge.mjs" \
                --arg node "${node}/bin/node" \
                --arg nodeVersion "${node.version}" \
                --arg cli "$cli" \
                ${platformArgs} \
                --arg bundle "$out" \
                --arg sdkVersion ${pin.sdk.version} \
                --arg claudeCodeVersion ${pin.sdk.claudeCodeVersion} \
                --arg cliSha256 ${platform.cliSha256} \
                --rawfile closure ${closure}/store-paths \
                '{schema: 2, entry: $entry, node: $node, node_version: $nodeVersion, cli: $cli,
                  ${platformFields}
                  sdk_version: $sdkVersion, claude_code_version: $claudeCodeVersion,
                  cli_sha256: $cliSha256,
                  ro_paths: (($closure | split("\n") | map(select(. != ""))) + [$bundle])}' \
                > $out/bundle.json
              runHook postInstall
            '';
            meta.platforms = [ "x86_64-linux" "aarch64-darwin" ];
          };
        # scripts/product-artifact.sh seals through scripts/guard-artifact.sh in
        # the same scripts/ directory, and runs it directly, so the two sit in
        # one tree with their shebangs resolved (the Nix sandbox has no
        # /usr/bin/env). scripts/cloud-env-bundle.sh starts its sibling
        # guard-artifact.sh the same way round, from this tree.
        productArtifactTools = pkgs.runCommand "evorch-product-artifact-tools" { } ''
          mkdir -p $out/scripts
          cp ${./scripts/product-artifact.sh} $out/scripts/product-artifact.sh
          cp ${./scripts/guard-artifact.sh} $out/scripts/guard-artifact.sh
          cp ${./scripts/cloud-env-bundle.sh} $out/scripts/cloud-env-bundle.sh
          chmod 0755 $out/scripts/*.sh
          patchShebangs $out/scripts
          chmod 0555 $out/scripts/*.sh
        '';
        commonArgs = {
          pname = "evorch";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          # lints/ is an independent workspace on another toolchain (docs/dev/dylint.md):
          # keeping it out of the product source keeps its lockfile, its git
          # dependency and its UI fixtures out of the deps vendoring, and a change
          # to a lint from rebuilding the product.
          src = pkgs.lib.cleanSourceWith {
            src = pkgs.lib.cleanSource ./.;
            filter = path: _type:
              let
                lints = "${toString ./.}/lints";
              in
              path != lints && !(pkgs.lib.hasPrefix "${lints}/" path);
          };
          cargoExtraArgs = "--workspace";
          strictDeps = true;
          # reproducible-builds.sh derives -frandom-seed from each derivation's
          # out path, and bindgenHook copies NIX_CFLAGS_COMPILE into
          # BINDGEN_EXTRA_CLANG_ARGS, which bindgen's build script tracks. A
          # per-derivation seed therefore rebuilt bindgen and btls-sys
          # (BoringSSL) on top of the cached deps; one seed keeps them fresh.
          NIX_OUTPATH_USED_AS_RANDOM_SEED = "evorch-cargo";
          # Keep every input of the packages here, not only in buildPackage:
          # buildInputs feed NIX_CFLAGS_COMPILE / BINDGEN_EXTRA_CLANG_ARGS /
          # PKG_CONFIG_PATH, which build scripts track as well.
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.makeWrapper
            pkgs.cmake
            pkgs.perl
            pkgs.git
            pkgs.rustPlatform.bindgenHook
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
          dontUseCmakeConfigure = true;
          # BoringSSL's C++ runtime must remain resolvable outside the build shell.
          buildInputs = guiLibraries ++ guiBuildData ++ runtimeLibraries;
        };
        # The vendor/ tree as the deps builds need it: the patched path
        # dependencies without what cargo never reads to compile them, so a
        # change to a README or a vendored lockfile does not rebuild the deps
        # (the product build still sees the whole tree). These are path
        # dependencies, not a `cargo vendor` directory, so there is no
        # .cargo-checksum.json to keep. Only the vendor/ root files and the
        # crate roots are trimmed, never src/ (an include_str! may read a
        # document from there):
        #  - vendor/*: files (README.md);
        #  - vendor/<crate>/: *.md, LICENSE*, COPYING*, Cargo.toml.orig,
        #    Cargo.lock (ignored for a path dependency), .cargo_vcs_info.json,
        #    and the tests, benches, examples, docs and .github directories.
        # Cargo.toml, src/ and anything else stay. This is only valid while the
        # manifests declare no explicit [[test]], [[bench]], [[example]] or
        # [[bin]] target and keep autotests, autobenches and autoexamples off,
        # since cargo checks that declared target files exist (vendor/README.md).
        vendorDepsSrc =
          let
            root = "${toString ./vendor}/";
          in
          pkgs.lib.cleanSourceWith {
            name = "vendor";
            src = ./vendor;
            filter = path: type:
              let
                rel = pkgs.lib.removePrefix root (toString path);
                depth = builtins.length (pkgs.lib.splitString "/" rel);
                name = baseNameOf path;
                upper = pkgs.lib.toUpper name;
              in
              if depth == 1 then
                type == "directory"
              else if depth == 2 then
                if type == "directory" then
                  !(builtins.elem name [ "tests" "benches" "examples" "docs" ".github" ])
                else
                  !(
                    pkgs.lib.hasSuffix ".MD" upper
                    || pkgs.lib.hasPrefix "LICENSE" upper
                    || pkgs.lib.hasPrefix "COPYING" upper
                    || builtins.elem name [ "Cargo.toml.orig" "Cargo.lock" ".cargo_vcs_info.json" ]
                  )
              else
                true;
          };
        # The deps build only feeds `cargo build` / `cargo test` derivations, so
        # the default `cargo check --all-targets` pass would only add minutes
        # and metadata-only artifacts to the cached (and attic-pushed) output.
        depsOnlyArgs = {
          # crane discovers manifests recursively, so every independent crate
          # left in this source adds its (cleaned) Cargo.toml and stubs to the
          # dummy source, and with them a deps rebuild whenever it changes.
          # Left out, none of them contributes to the product deps:
          #  - scripts/measure-renderer, an independent crate outside the
          #    workspace with its own lockfile (a developer measurement tool);
          #  - vendor/, which extraDummyScript below copies in, trimmed.
          src = pkgs.lib.cleanSourceWith {
            src = commonArgs.src;
            filter = path: _type:
              let
                excluded = map (dir: "${toString ./.}/${dir}") [
                  "scripts/measure-renderer"
                  "vendor"
                ];
              in
              !(pkgs.lib.any (dir: path == dir || pkgs.lib.hasPrefix "${dir}/" path) excluded);
          };
          # Registry crates (eframe) consume the public API of patched path
          # dependencies. Crane must not replace these vendor crates with empty
          # workspace stubs while compiling the registry dependencies.
          extraDummyScript = ''
            rm -rf "$out/vendor"
            cp -r ${vendorDepsSrc} "$out/vendor"
          '';
          cargoCheckCommand = "true";
          # Trade a little cold-build CPU for smaller cached dependency downloads.
          zstdCompressionExtraArgs = "-9";
          # Keep vendored sources in the cache closure independently of how the
          # cargo artifacts happen to be compressed.
          postInstall = ''
            mkdir -p "$out"
            printf '%s\n' "''${cargoVendorDir:?}" > "$out/cargo-vendor-dir"
          '';
        };
        # No non-CEF GUI is built on any system: it compiled the whole gui crate
        # a second time next to evorch-gui-cef (about five minutes of the CI
        # nix-build job). The only GUI package is the CEF build below, on
        # x86_64-linux; other systems get the CLI and evorch-core.
        # The CLI is a thin client; the local tools and the JS worker it used to link are
        # packages of their own (ADR 0045 19b-C), installed beside it: `evorch` replaces itself
        # with `evorch-offline`, and the core and the offline tool start `evorch-js-worker`.
        # Only the real core ELF and `evorch-offline` bind themselves to the guard bundle.
        shippedPackageArgs = "-p evorch -p evorch-core -p evorch-offline -p evorch-js-worker${guardPackageArgs} --bin evorch --bin evorch-core --bin evorch-offline --bin evorch-js-worker${guardBinArgs}";
        # The recipe of the I0 sealed product (scripts/product-artifact.sh), which
        # seals this package's core and helper: it must stay these exact words.
        coreCargoArgs = "-p evorch-core${guardPackageArgs} --bin evorch-core${guardBinArgs}";
        shippedCargoArgs = "--locked ${shippedPackageArgs}";
        cargoArtifacts = productCraneLib.buildDepsOnly (commonArgs // depsOnlyArgs // {
          cargoExtraArgs = shippedCargoArgs;
          doCheck = false;
        });
        # The workspace builds evorch-renderer, which enables browser-cef's `cef`
        # feature, so the test builds read the fixed CEF distribution (cefDist,
        # below) through CEF_PATH and link its runtime libraries. The renderer
        # helper is CEF-only and Nix has no CEF build elsewhere, so the other
        # systems test the workspace without it.
        workspaceCefArgs =
          if isCefSystem then
            {
              cargoExtraArgs = "--workspace";
              CEF_PATH = cefDist;
              buildInputs = commonArgs.buildInputs ++ cefRuntimeLibraries;
            }
          else
            { cargoExtraArgs = "--workspace --exclude gui"; };
        # Only libcef.so, so the test binaries load: the distribution's own
        # Vulkan loader would shadow the system one. No test starts CEF.
        cefLibcefOnly = pkgs.runCommand "libcef-only" { } ''
          mkdir -p $out/lib
          ln -s ${cefDist}/libcef.so $out/lib/libcef.so
        '';
        testCargoArtifacts = craneLib.buildDepsOnly (commonArgs // depsOnlyArgs // workspaceCefArgs);
        # The sealed product artifact the product tests of the workspace read
        # (crates/test-support/src/product_artifact.rs): the existing evorch-core
        # package (`-p evorch-core --bin evorch-core`, release, no feature), so no
        # new build derivation, taken without its PATH wrapper and described by the
        # same sealing code as the CI product-artifact job (scripts/product-artifact.sh
        # seal). GITHUB_SHA is how that script learns the source identity.
        evorch-core-product = pkgs.runCommand "evorch-core-product"
          {
            nativeBuildInputs = [ pkgs.jq rustToolchain ];
            GITHUB_SHA = guardSourceSha;
          }
          ''
            bash ${productArtifactTools}/scripts/product-artifact.sh seal \
              ${evorch-core}/bin/.evorch-core-wrapped \
              ${pkgs.lib.optionalString isLinux "${evorch-core}/bin/evorch-process-guard"} \
              "$out" > /dev/null
          '';
        # These tests hard-code /bin/sh or need what the Nix sandbox lacks (see each
        # reason). The guarded Linux run below skips them with a nextest filter;
        # `test(~name)` is a substring match, as libtest's `--skip=name` was.
        linuxTestSkips = [
          "pty::tests::pty_echo_roundtrip"
          "pty::tests::pty_resize_succeeds"
          # Async refresh can outlast the UI harness's four-frame limit in the sandbox.
          "refresh_button_triggers_force_refresh"
          # Passes cargo test in the devShell; the UI pin harness fails in the Nix sandbox.
          "create_switch_pin_thread_via_ui_clicks"
          # Local capability_enforcement passes; sandbox DNS initialization fails.
          "explorer_web_fetch_is_denied_without_tool_started"
          # Local capability_enforcement passes; sandbox DNS initialization fails.
          "web_researcher_web_search_reaches_executor"
          # Local capability_enforcement passes; sandbox DNS initialization fails.
          "orchestrator_web_search_is_denied_without_tool_started"
        ];
        tests = craneLib.cargoTest (commonArgs // workspaceCefArgs // {
          cargoArtifacts = testCargoArtifacts;
          nativeCheckInputs = [ pkgs.git pkgs.ripgrep ]
            # strace: process-guard lifecycle cells; cargo-nextest and jq: the
            # guarded run below (scripts/guard-cargo.sh).
            ++ pkgs.lib.optionals isLinux [ pkgs.strace pkgs.cargo-nextest pkgs.jq ];
          preCheck = ''
            export EVORCH_PRODUCT_CORE_EXE=${evorch-core-product}/evorch-core
            export EVORCH_PRODUCT_MANIFEST=${evorch-core-product}/product-manifest.json
          '' + pkgs.lib.optionalString isLinux ''
            # The helper bundle of the same sealed product, for library and test
            # code that starts guarded children (the test binaries themselves
            # are bound to the helper by scripts/guard-cargo.sh below).
            export EVORCH_PROCESS_GUARD_BUNDLE=${evorch-core-product}/guard-bundle.json
            # The Nix sandbox has no /bin/sh; fixtures start this shell instead.
            export EVORCH_TEST_SHELL=${pkgs.runtimeShell}
            export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath (runtimeLibraries ++ pkgs.lib.optionals isCefSystem [ cefLibcefOnly ])}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
          '';
        } // (if isLinux then {
          # Linux: build the test and application binaries once and list them,
          # bind every application ELF to the helper (guard-artifact.sh
          # bind-callers, development bundle beside the ELF), then run the same
          # nextest metadata, so nothing is rebuilt after binding. nextest does
          # not run doctests: they follow as a separate `cargo test --doc` run,
          # which keeps the coverage of the former single `cargo test`. Other
          # systems keep `cargo test` as it was.
          checkPhase = ''
            runHook preCheck
            # The Nix sandbox has no /usr/bin/env for the scripts' shebangs.
            patchShebangs scripts
            # The helper's dependency graph must still be the receipt its compat
            # identity hashes (scripts/guard-artifact.sh check-dependencies).
            bash scripts/guard-artifact.sh check-dependencies
            bash scripts/guard-cargo.sh run ${workspaceCefArgs.cargoExtraArgs} \
              ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} \
              --no-tests fail \
              -E '${"not (" + pkgs.lib.concatMapStringsSep " | " (name: "test(~${name})") linuxTestSkips + ")"}'
            cargoWithProfile test --doc ${workspaceCefArgs.cargoExtraArgs}
            runHook postCheck
          '';
        } else {
          cargoTestExtraArgs = "--";
        }));
        # The wasm web UI (ADR 0045 plan v3 §2.6): scripts/build-web-ui.sh run on the toolchain
        # of rust-toolchain.toml plus the wasm32 standard library of the same release, and the
        # wasm-bindgen CLI of the version Cargo.lock pins for the crate (K7; the nixpkgs one is
        # another version). The core packages below embed this dist (EVORCH_WEB_DIST).
        wasmBindgenCli =
          let
            src = pkgs.fetchCrate {
              pname = "wasm-bindgen-cli";
              version = "0.2.127";
              hash = "sha256-di+qBAdd7pENLiIB9CoZoab+W5xeDoByMREcCGTSzWo=";
            };
          in
          pkgs.buildWasmBindgenCli {
            inherit src;
            cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
              inherit src;
              inherit (src) pname version;
              hash = "sha256-FTv2GZIAQs0ePdIZXIXil7JbZ6kIT05VG6vqC1qNFxQ=";
            };
          };
        wasmToolchain = fenixPkgs.combine [
          rustToolchain
          (fenixPkgs.targets.wasm32-unknown-unknown.toolchainOf {
            channel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
            sha256 = rustToolchainManifestHash;
          }).rust-std
        ];
        webUiDist = (craneLib.overrideToolchain (_p: wasmToolchain)).mkCargoDerivation {
          pname = "evorch-web-ui-dist";
          inherit (commonArgs) version src;
          cargoArtifacts = null;
          doInstallCargoArtifacts = false;
          dontFixup = true;
          strictDeps = true;
          nativeBuildInputs = [ wasmBindgenCli pkgs.binaryen pkgs.brotli pkgs.jq pkgs.gzip pkgs.gawk pkgs.findutils ];
          buildPhaseCargoCommand = ''
            # Store paths must not end up in the wasm (panic locations carry the path of the
            # vendored sources): the core packages are rewritten by crane to drop their
            # references to those sources, and a rewritten copy would no longer be the dist.
            export EVORCH_WEB_RUSTFLAGS="--remap-path-prefix=$cargoVendorDir=/vendor --remap-path-prefix=$PWD=/source"
            bash scripts/build-web-ui.sh "$out" > /dev/null
          '';
          installPhaseCommand = ''
            test -f "$out/dist-manifest.json"
            if grep -aq /nix/store "$out"/*.wasm "$out"/*.js; then
              echo "the dist carries a store path" >&2
              exit 1
            fi
          '';
          meta.license = productLicense;
        };
        # What a finished core carries of the dist, read from the very table it would serve
        # (`--print-web-ui-digest`), against the dist it was built from; and that its Web
        # listener serves the wasm UI at / (every file of the manifest, sha256 as listed; K14).
        # The core is started on loopback, which the Linux
        # build sandbox allows.
        webUiCarriesCheck = core: ''
          env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS bash ${./scripts/web-ui-check.sh} digest ${core} ${webUiDist}
        '' + pkgs.lib.optionalString isLinux ''
          env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS bash ${./scripts/web-ui-check.sh} published ${core} ${webUiDist}
        '';
        # The bridge of ADR 0048 reaches the shipped core by its store path, compiled in
        # (`providers::provider::claude_agent_sdk::bundled_bundle`): that reference is what keeps
        # the bundle in the closure of `.#default` and `.#evorch-core` and moves it with them. It
        # is on the two final packages only, so the shared deps build stays cached. Only a system
        # whose pin entry is `verified` carries one (ADR 0053 D1); the others print `none`.
        bundledSdkEnv = pkgs.lib.optionalAttrs sdkEmbedded {
          EVORCH_BUNDLED_CLAUDE_AGENT_SDK = "${claudeAgentSdkBridge}";
        };
        # What the finished core prints (`--print-claude-agent-sdk-bundle`) is the bundle of this
        # flake, and the core's own ELF names it: a reference that the build dropped (a rewrite of
        # the binary, a changed lookup) fails here, before the closure could lose the bundle.
        bundledSdkCheck = core: pkgs.lib.optionalString sdkEmbedded ''
          test "$(env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS ${core} --print-claude-agent-sdk-bundle)" = "${claudeAgentSdkBridge}"
          test -f "${claudeAgentSdkBridge}/bundle.json"
          grep -aqF "${claudeAgentSdkBridge}" "$out/bin/.evorch-core-wrapped"
        '' + pkgs.lib.optionalString (!sdkEmbedded) ''
          test "$(env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS ${core} --print-claude-agent-sdk-bundle)" = none
        '';
        webUiInstallCheckInputs = [ pkgs.jq ] ++ pkgs.lib.optionals isLinux [ pkgs.curl ];
        evorch = craneLib.buildPackage (commonArgs // bundledSdkEnv // {
          inherit cargoArtifacts;
          # Only the shipped programs.
          cargoExtraArgs = shippedCargoArgs;
          doCheck = false;
          EVORCH_WEB_DIST = webUiDist;
          # Recorded in self-improvement evidence; kept out of commonArgs so deps stay cached.
          EVORCH_BUILD_REV = self.shortRev or self.dirtyShortRev or "unknown revision";
          postFixup = ''
            wrapProgram "$out/bin/evorch-core" \
              --prefix PATH : "${pkgs.lib.makeBinPath ([ pkgs.which pkgs.git pkgs.coreutils ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.bubblewrap ])}"
          '';
          # The real core ELF behind the evorch-core wrapper and evorch-offline are the
          # callers of the helper installed beside them. The CLI (it starts no guarded child)
          # and the JS worker (a target, not an owner) are not.
          preFixup = guardSealHook (guardSealCommand {
            dir = "$out/bin";
            args = shippedPackageArgs;
            callers = [ ''offline:"$out/bin/evorch-offline"'' ''core:"$out/bin/.evorch-core-wrapped"'' ];
          });
          doInstallCheck = true;
          installCheckPhase = ''
            runHook preInstallCheck
            # Top-level help is printed successfully, without starting a guarded child.
            helpStatus=0
            env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS "$out/bin/evorch" --help \
              > evorch-help.txt 2> evorch-help.err || helpStatus=$?
            cat evorch-help.txt
            cat evorch-help.err >&2
            test "$helpStatus" -eq 0
            grep -q '^usage: evorch ' evorch-help.txt
            test ! -s evorch-help.err
            for program in evorch evorch-offline evorch-js-worker; do
              test -f "$out/bin/$program"
              test -x "$out/bin/$program"
            done
            ${cloudEnvInstallCheck}
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              for program in evorch evorch-offline evorch-js-worker; do
                env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS \
                  ${pkgs.stdenv.cc.bintools.dynamicLinker} --list "$out/bin/$program" > /dev/null
              done
              # Exactly the core and the offline tool are callers of the guard bundle: the CLI
              # and the JS worker are not.
              jq -e '[.callers[] | [.role, .file]] | sort == [["core", ".evorch-core-wrapped"], ["offline", "evorch-offline"]]' \
                "$out/bin/guard-bundle.json"
            ''}
            # The CLI hands a local tool to the helper installed beside it, with no PATH to find
            # one on: `maintenance` without a command is the helper's usage, exit 1. On Linux the
            # helper binds itself to the installed guard bundle first, so a bundle that does not
            # match it would answer with the bundle error instead.
            toolStatus=0
            env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS PATH=/nonexistent \
              "$out/bin/evorch" maintenance > evorch-maintenance.txt 2>&1 || toolStatus=$?
            cat evorch-maintenance.txt
            test "$toolStatus" -eq 1
            grep -q '^usage: evorch maintenance' evorch-maintenance.txt
            # The JS worker speaks JSON Lines on its own, with no argument and no bundle.
            printf '%s\n' '{"type":"run","code":"return 6 * 7;","timeout_ms":5000,"memory_limit_bytes":67108864,"tools":[]}' \
              | env -u LD_LIBRARY_PATH -u LIBSQLITE3_FLAGS "$out/bin/evorch-js-worker" > js-worker.out
            cat js-worker.out
            grep -q '"type":"done".*"value":42' js-worker.out
            ${guardInstallCheck "$out/bin/guard-bundle.json"}
            ${bundledSdkCheck "$out/bin/evorch-core"}
            ${webUiCarriesCheck "$out/bin/evorch-core"}
            runHook postInstallCheck
          '';
          nativeInstallCheckInputs = webUiInstallCheckInputs;
          meta.mainProgram = "evorch";
          meta.license = productLicense;
        } // cloudEnvShipped);
        evorch-core = craneLib.buildPackage (commonArgs // bundledSdkEnv // {
          pname = "evorch-core";
          inherit cargoArtifacts;
          cargoExtraArgs = "--locked ${coreCargoArgs}";
          doCheck = false;
          EVORCH_WEB_DIST = webUiDist;
          postFixup = ''
            wrapProgram "$out/bin/evorch-core" \
              --prefix PATH : "${pkgs.lib.makeBinPath ([ pkgs.which pkgs.git pkgs.coreutils ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.bubblewrap ])}"
          '';
          preFixup = guardSealHook (guardSealCommand {
            dir = "$out/bin";
            args = coreCargoArgs;
            callers = [ ''core:"$out/bin/.evorch-core-wrapped"'' ];
          });
          doInstallCheck = true;
          nativeInstallCheckInputs = webUiInstallCheckInputs;
          installCheckPhase = ''
            "$out/bin/evorch-core" --help | grep '^usage: evorch-core '
            ${guardInstallCheck "$out/bin/guard-bundle.json"}
            ${webUiCarriesCheck "$out/bin/evorch-core"}
            ${bundledSdkCheck "$out/bin/evorch-core"}
            ${cloudEnvInstallCheck}
          '';
          meta.mainProgram = "evorch-core";
          meta.license = productLicense;
        } // cloudEnvShipped);
        # ADR 0056: what a cloud lane's environment runs, as it is distributed: the static musl
        # tool executor, its own guard helper and the manifest that binds them, built by one
        # cargo invocation with the musl std of the pinned toolchain and musl-gcc. x86_64-linux
        # only; `evorch` and `evorch-core` carry it as libexec/evorch-cloud-env, and nothing of
        # the product reads it yet.
        cloudEnvSystem = system == "x86_64-linux";
        cloudEnvTarget = "x86_64-unknown-linux-musl";
        cloudEnvToolchain = fenixPkgs.combine [
          rustToolchain
          (fenixPkgs.targets.${cloudEnvTarget}.toolchainOf {
            channel = rustToolchainSpec.channel;
            sha256 = rustToolchainManifestHash;
          }).rust-std
        ];
        cloudEnvCraneLib = productCraneLib.overrideToolchain (_p: cloudEnvToolchain);
        cloudEnvArgs = "--target ${cloudEnvTarget} -p process-guard -p remote-exec --bin evorch-process-guard --bin evorch-tool-executor";
        cloudEnvCommon = {
          pname = "evorch-cloud-env";
          inherit (commonArgs) version src strictDeps NIX_OUTPATH_USED_AS_RANDOM_SEED;
          cargoExtraArgs = "--locked ${cloudEnvArgs}";
          # No autoPatchelfHook and no wrapper: nothing in the output names the store.
          nativeBuildInputs = [ pkgs.cmake pkgs.perl pkgs.git ];
          dontUseCmakeConfigure = true;
          CC_x86_64_unknown_linux_musl = "${pkgs.musl.dev}/bin/musl-gcc";
        };
        cloudEnvCargoArtifacts = cloudEnvCraneLib.buildDepsOnly (cloudEnvCommon // depsOnlyArgs // {
          doCheck = false;
        });
        evorch-cloud-env = cloudEnvCraneLib.buildPackage (cloudEnvCommon // {
          cargoArtifacts = cloudEnvCargoArtifacts;
          doCheck = false;
          dontPatchELF = true;
          stripDebugList = [ "." ];
          allowedReferences = [ ];
          postInstall = ''
            mv $out/bin/evorch-tool-executor $out/bin/evorch-process-guard $out/
            rmdir $out/bin
          '';
          # Sealed after strip (guardSealHook), with the modes an environment receives.
          preFixup = guardSealHook (''
            chmod 0555 "$out/evorch-tool-executor" "$out/evorch-process-guard"
          '' + guardSealCommand {
            dir = "$out";
            args = cloudEnvArgs;
            callers = [ ''executor:"$out/evorch-tool-executor"'' ];
          });
          doInstallCheck = true;
          nativeInstallCheckInputs = [ pkgs.jq pkgs.binutils ];
          installCheckPhase = ''
            bash ${productArtifactTools}/scripts/cloud-env-bundle.sh verify "$out"
            ${guardInstallCheck "$out/guard-bundle.json"}
          '';
          meta.platforms = [ "x86_64-linux" ];
          meta.license = productLicense;
        });
        # Nothing is added on another system, not even an empty phase.
        cloudEnvShipped = pkgs.lib.optionalAttrs cloudEnvSystem {
          postInstall = ''
            mkdir -p $out/libexec
            ln -s ${evorch-cloud-env} $out/libexec/evorch-cloud-env
          '';
        };
        cloudEnvInstallCheck = pkgs.lib.optionalString cloudEnvSystem ''
          test "$(readlink -f "$out/libexec/evorch-cloud-env")" = "${evorch-cloud-env}"
          for program in evorch-tool-executor evorch-process-guard; do
            test -x "$out/libexec/evorch-cloud-env/$program"
          done
          test -f "$out/libexec/evorch-cloud-env/guard-bundle.json"
        '';
        # CEF for the in-app HTML preview (ADR 0034 B), pinned to the build cef-rs
        # 154.5.0 binds. cef-dll-sys reads it through CEF_PATH instead of
        # downloading; x86_64-linux only because only that archive is hashed.
        cefArchive = "cef_binary_154.0.34+g14c5a08+chromium-154.0.8037.98_linux64_minimal.tar.bz2";
        cefRuntimeLibraries = [
          pkgs.glib
          pkgs.nss
          pkgs.nspr
          pkgs.at-spi2-core
          pkgs.dbus
          pkgs.cups
          pkgs.libx11
          pkgs.libxcomposite
          pkgs.libxdamage
          pkgs.libxext
          pkgs.libxfixes
          pkgs.libxrandr
          pkgs.libxcb
          pkgs.libxkbcommon
          pkgs.libgbm
          pkgs.expat
          pkgs.cairo
          pkgs.pango
          pkgs.systemdLibs
          pkgs.alsa-lib
          pkgs.stdenv.cc.cc.lib
        ];
        cefDist = pkgs.stdenv.mkDerivation {
          pname = "cef-minimal";
          version = "154.0.34";
          src = pkgs.fetchurl {
            url = "https://cef-builds.spotifycdn.com/${cefArchive}";
            hash = "sha256-6H4sdjBDct0ouJnOtu+ks1P1JwBZTdw1ioI37AfsZJI=";
          };
          nativeBuildInputs = [ pkgs.autoPatchelfHook ];
          buildInputs = cefRuntimeLibraries;
          dontConfigure = true;
          dontBuild = true;
          # The flat layout download-cef extracts: runtime files beside the
          # headers cef-dll-sys reads for the API version. The SUID
          # chrome-sandbox is dropped (the user-namespace sandbox is used) and
          # only the locales the GUI ships remain.
          installPhase = ''
            runHook preInstall
            mkdir -p $out
            cp -r Release/. Resources/. $out/
            cp -r include $out/
            rm $out/chrome-sandbox
            find $out/locales -name '*.pak' ! -name en-US.pak ! -name ja.pak -delete
            # The package links these files rather than copying them under
            # libexec, so its strip pass no longer reaches them.
            $STRIP --strip-debug $out/libcef.so $out/libvk_swiftshader.so $out/libvulkan.so.1
            cat > $out/archive.json <<EOF
            {"type":"minimal","name":"${cefArchive}","sha1":"15c91ad767097217b2e82ba8b933fe30b134be69"}
            EOF
            runHook postInstall
          '';
          meta.platforms = [ "x86_64-linux" ];
        };
        # CEF systems are x86_64 Linux, so the helper is always part of this build.
        # The GUI binds itself to the guard bundle sealed beside it (role gui), and the guard is
        # built by the same invocation (a package depending on process-guard does not build its bin).
        guiPackageArgs = "-p gui -p browser-cef -p evorch-renderer -p process-guard --features browser-cef/cef";
        guiBinArgs = "--bin evorch-gui --bin evorch-cef-helper --bin evorch-renderer --bin evorch-process-guard";
        cefArgs = commonArgs // {
          pname = "evorch-gui-cef";
          cargoExtraArgs = "--locked ${guiPackageArgs}";
          CEF_PATH = cefDist;
          # Shared with the deps build so build-script fingerprints (pkg-config
          # for x11-dl/winit, bindgen) match and the cached deps are reused.
          buildInputs = commonArgs.buildInputs ++ cefRuntimeLibraries;
        };
        # No derivation runs the CEF tests, so dev-dependencies are not cached.
        cefCargoArtifacts = productCraneLib.buildDepsOnly (cefArgs // depsOnlyArgs // {
          doCheck = false;
          # cef-dll-sys copies the CEF runtime (~0.5 GB, libcef.so alone 444 MB)
          # beside the binaries for `cargo run`. Linking reads libcef.so from
          # CEF_PATH and the package links cefDist, so the copy only bloated the
          # archive CI pushes to attic.
          postBuild = ''
            for entry in ${cefDist}/* ${cefDist}/locales/*; do
              copy="''${CARGO_TARGET_DIR:-target}/release/''${entry#${cefDist}/}"
              if [ -f "$entry" ] && [ -f "$copy" ]; then rm "$copy"; fi
            done
          '';
        });
        # The GUI wrapper appends the store's `${evorch}/bin` to PATH (`--suffix`).
        # An update starts the next build from this process, and core-launcher's
        # EnvPolicy must then take that one directory out again without touching
        # a CLI the caller put on PATH. makeWrapper does not append a directory
        # that PATH already holds, so the wrapper records what it did: it clears
        # any mark it inherited, and sets the mark to the appended directory only
        # when PATH really changed. EnvPolicy removes the last PATH entry only
        # when the mark names it. Both the wrapper and the check below use this.
        guiWrapperPathMark = "EVORCH_WRAPPER_APPENDED_PATH";
        guiPathWrapperFlags = evorchBin:
          "--unset ${guiWrapperPathMark}"
          + " --run 'evorch_path_before=\"\${PATH-}\"'"
          + " --suffix PATH : \"${evorchBin}\""
          + " --run '[ \"\${PATH-}\" = \"\$evorch_path_before\" ] || export ${guiWrapperPathMark}=\"${evorchBin}\"'";
        # The libexec evorch-core wrapper keeps the caller's PATH first and falls
        # back to the package's own CLI.
        coreWrapperPathFlags = evorchBin: "--suffix PATH : \"${evorchBin}\"";
        # The real makeWrapper with the production flags around a program that
        # reports what it sees; no GUI or CEF involved.
        guiWrapperPathCheck =
          let
            oldBin = "/nonexistent/old-evorch/bin";
          in
          pkgs.runCommand "evorch-gui-wrapper-path-check" { nativeBuildInputs = [ pkgs.makeWrapper ]; } ''
            cat > observe <<'OBSERVE'
            #!${pkgs.runtimeShell}
            printf 'PATH=%s\n' "$PATH"
            printf 'MARK=%s\n' "''${${guiWrapperPathMark}-unset}"
            OBSERVE
            chmod +x observe
            makeWrapper "$PWD/observe" gui ${guiPathWrapperFlags oldBin}
            makeWrapper "$PWD/observe" core ${coreWrapperPathFlags oldBin}
            field() { printf '%s\n' "$1" | sed -n "s/^$2=//p"; }
            # The caller has no evorch CLI: the wrapper appends and says so.
            seen="$(env -i PATH=/u/bin ./gui)"
            test "$(field "$seen" PATH)" = "/u/bin:${oldBin}"
            test "$(field "$seen" MARK)" = "${oldBin}"
            # The caller already has this directory. Whatever makeWrapper does with
            # it, the mark must agree with PATH, and a mark inherited from an older
            # wrapper (here "stale") must not survive.
            before="/u/bin:${oldBin}"
            seen="$(env -i PATH="$before" ${guiWrapperPathMark}=stale ./gui)"
            if [ "$(field "$seen" MARK)" = unset ]; then
              test "$(field "$seen" PATH)" = "$before"
            else
              test "$(field "$seen" MARK)" = "${oldBin}"
              test "$(field "$seen" PATH)" = "$before:${oldBin}"
            fi
            # A stale mark is replaced when the directory really is appended.
            seen="$(env -i PATH=/c/bin:/u/bin ${guiWrapperPathMark}=stale ./gui)"
            test "$(field "$seen" PATH)" = "/c/bin:/u/bin:${oldBin}"
            test "$(field "$seen" MARK)" = "${oldBin}"
            # The core wrapper keeps the caller's entries first.
            seen="$(env -i PATH=/c/bin:/u/bin ./core)"
            test "$(field "$seen" PATH)" = "/c/bin:/u/bin:${oldBin}"
            touch $out
          '';
        evorch-gui-cef = craneLib.buildPackage (cefArgs // {
          cargoArtifacts = cefCargoArtifacts;
          cargoExtraArgs = "${cefArgs.cargoExtraArgs} ${guiBinArgs}";
          doCheck = false;
          EVORCH_BUILD_REV = self.shortRev or self.dirtyShortRev or "unknown revision";
          # The GUI starts the helper beside its executable and CEF reads its
          # paks and locales beside libcef.so, so everything shares one libexec
          # directory behind the wrapper. The CEF files are symlinks into
          # cefDist rather than copies: the 0.5 GB distribution stays one store
          # path that attic receives once per CEF version instead of inside
          # every build of this package. autoPatchelf resolves the libcef.so
          # link, so both binaries load libcef.so and its resources from cefDist.
          postInstall = ''
            app=$out/libexec/evorch-gui-cef
            mkdir -p $app
            mv $out/bin/evorch-gui $out/bin/evorch-cef-helper $out/bin/evorch-renderer $out/bin/evorch-process-guard $app/
            rm -rf $out/bin
            for entry in ${cefDist}/*; do
              case "''${entry##*/}" in
                include | archive.json) ;;
                *) ln -s "$entry" $app/ ;;
              esac
            done
            # run_js starts the evorch-js-worker beside the running executable (ADR 0039,
            # ADR 0045 19b-C), so the worker is linked next to the GUI. The worker's
            # sandbox mounts the link's target, the store's evorch-js-worker.
            ln -s ${evorch}/bin/evorch-js-worker $app/evorch-js-worker
            # With no option evorch-gui is a client of the single core (stage 19a):
            # its launcher starts the evorch-core beside the running executable and
            # refuses a symlink there. A wrapper is a regular file; it runs the
            # store's evorch-core, whose process guard sits beside that real ELF, and
            # keeps the renderer helper of this libexec for the core's own children.
            makeWrapper ${evorch}/bin/evorch-core $app/evorch-core \
              --set-default EVORCH_RENDERER_EXEC "$app/evorch-renderer" \
              ${coreWrapperPathFlags "${evorch}/bin"}
            # The Evaluator starts `evorch eval run`, which this build leaves out.
            makeWrapper $app/evorch-gui $out/bin/evorch-gui-cef \
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath guiLibraries}" \
              --set-default EVORCH_RENDERER_EXEC "$app/evorch-renderer" \
              ${guiPathWrapperFlags "${evorch}/bin"}
          '';
          # The real GUI ELF is the caller of the guard installed beside it; the renderer and the
          # CEF helper are not callers. Sealed after strip and autoPatchelf (guardSealHook), so the
          # bundle pins the ELFs as shipped. The CEF symlinks and the wrappers are not part of it.
          preFixup = guardSealHook (guardSealCommand {
            dir = "$out/libexec/evorch-gui-cef";
            args = "${guiPackageArgs} ${guiBinArgs}";
            callers = [ ''gui:"$out/libexec/evorch-gui-cef/evorch-gui"'' ];
          });
          doInstallCheck = true;
          nativeInstallCheckInputs = [ pkgs.jq ];
          installCheckPhase = ''
            runHook preInstallCheck
            # Every CEF symlink must resolve into cefDist.
            test -z "$(find "$out/libexec/evorch-gui-cef" -xtype l)"
            # The run_js worker is the evorch-js-worker beside the GUI executable. Start
            # it as that path resolves (the Nix build sandbox has no bubblewrap) and
            # run a program through it.
            worker="$(readlink -f "$out/libexec/evorch-gui-cef/evorch-js-worker")"
            test -f "$worker"
            test "$worker" = "${evorch}/bin/evorch-js-worker"
            # The GUI's core launcher needs a regular executable named evorch-core
            # beside evorch-gui, and the core behind it must exist and print its help.
            test -f "$out/libexec/evorch-gui-cef/evorch-core"
            test ! -L "$out/libexec/evorch-gui-cef/evorch-core"
            test -x "$out/libexec/evorch-gui-cef/evorch-core"
            env -u LD_LIBRARY_PATH "$out/libexec/evorch-gui-cef/evorch-core" --help \
              | grep -q '^usage: evorch-core '
            printf '%s\n' '{"type":"run","code":"return 6 * 7;","timeout_ms":5000,"memory_limit_bytes":67108864,"tools":[]}' \
              | env -u LD_LIBRARY_PATH "$out/libexec/evorch-gui-cef/evorch-js-worker" > js-worker.out
            cat js-worker.out
            grep -q '"type":"done".*"value":42' js-worker.out
            # The renderer helper (ADR 0045) finds the CEF helper beside itself, so
            # both sit in this directory and the CEF files resolve beside them.
            # Nothing starts it yet; the check only proves it is delivered whole.
            test -x "$out/libexec/evorch-gui-cef/evorch-renderer"
            test -x "$out/libexec/evorch-gui-cef/evorch-cef-helper"
            for binary in evorch-gui evorch-cef-helper evorch-renderer libcef.so; do
              env -u LD_LIBRARY_PATH ${pkgs.stdenv.cc.bintools.dynamicLinker} --list \
                "$out/libexec/evorch-gui-cef/$binary" > /dev/null
            done
            # Exactly the real GUI is a caller of the guard bundle sealed beside it, and the guard is
            # that bundle's regular helper (not a symlink).
            jq -e '[.callers[] | [.role, .file]] == [["gui", "evorch-gui"]]' \
              "$out/libexec/evorch-gui-cef/guard-bundle.json"
            test -f "$out/libexec/evorch-gui-cef/evorch-process-guard"
            test ! -L "$out/libexec/evorch-gui-cef/evorch-process-guard"
            ${guardInstallCheck "$out/libexec/evorch-gui-cef/guard-bundle.json"}
            runHook postInstallCheck
          '';
          meta.mainProgram = "evorch-gui-cef";
          meta.license = productLicense;
          meta.platforms = [ "x86_64-linux" ];
        });
        # The default package on CEF systems: the CLI and tools from `evorch`,
        # with `evorch-gui` launching the CEF build so presented HTML opens in
        # the app (ADR 0034 B). Other systems fall back to `evorch`.
        evorch-with-cef = pkgs.runCommand "evorch-with-cef-${commonArgs.version}" {
          nativeBuildInputs = [ pkgs.makeWrapper ];
          meta.mainProgram = "evorch-gui";
          meta.license = productLicense;
          meta.platforms = [ "x86_64-linux" ];
        } ''
          # The wrapper PATH contract that core-launcher's EnvPolicy relies on, checked
          # with the real makeWrapper (see guiWrapperPathCheck).
          test -e ${guiWrapperPathCheck}
          test -x ${evorch-gui-cef}/libexec/evorch-gui-cef/evorch-renderer
          mkdir -p $out/bin
          # current_exe resolves symlinks to the CLI/core-only derivation.
          # Pass the separate helper as startup configuration, not PATH lookup.
          renderer=${evorch-gui-cef}/libexec/evorch-gui-cef/evorch-renderer
          makeWrapper ${evorch}/bin/evorch $out/bin/evorch \
            --set-default EVORCH_RENDERER_EXEC "$renderer"
          makeWrapper ${evorch}/bin/evorch-core $out/bin/evorch-core \
            --set-default EVORCH_RENDERER_EXEC "$renderer"
          ln -s ${evorch-gui-cef}/bin/evorch-gui-cef $out/bin/evorch-gui
          ln -s ${evorch-gui-cef}/bin/evorch-gui-cef $out/bin/evorch-gui-cef
          # Exercise the installed core's SAME default resolver through its
          # real wrapper, without bootstrap, a helper process or ambient CEF.
          resolved="$(env -u EVORCH_RENDERER_EXEC -u LD_LIBRARY_PATH \
            "$out/bin/evorch-core" --print-renderer-helper)"
          test "$resolved" = "$renderer"
          test -f "$resolved"
          test -x "$resolved"
          env -u LD_LIBRARY_PATH ${pkgs.stdenv.cc.bintools.dynamicLinker} --list \
            "$resolved" > /dev/null
          # Explicit user settings must survive all wrapper defaults.
          override="$(EVORCH_RENDERER_EXEC=/explicit/user/renderer \
            "$out/bin/evorch-core" --print-renderer-helper)"
          test "$override" = /explicit/user/renderer
          # The CLI of this package hands a local tool to the evorch-offline installed beside
          # the real CLI (the wrapper runs the store's evorch, whose helper is there), with
          # no PATH to find one on.
          toolStatus=0
          result="$(env -u LD_LIBRARY_PATH PATH=/nonexistent \
            "$out/bin/evorch" maintenance 2>&1)" || toolStatus=$?
          test "$toolStatus" -eq 1
          grep -q '^usage: evorch maintenance' <<< "$result"
        '';
        defaultPackage = if isCefSystem then evorch-with-cef else evorch;
        # The client CI pushes to attic with. attic builds its HTTP client with
        # reqwest 0.13, whose Linux default TCP_USER_TIMEOUT is 30 s, so the
        # kernel drops an upload as soon as atticd leaves the body unread for
        # 30 s while it stores earlier chunks: every failed main push ended in
        # "Connection timed out (os error 110)" that way. Five minutes rides out
        # those stalls and still ends an upload whose peer is gone. attic offers
        # no setting for it, and --replace-fail stops the build once upstream
        # changes this builder. reqwest has the option on Linux only.
        atticClient = pkgs.attic-client.overrideAttrs (old: {
          postPatch = (old.postPatch or "") + ''
            substituteInPlace client/src/api/mod.rs --replace-fail \
              '.default_headers(headers)' \
              '.default_headers(headers).tcp_user_timeout(std::time::Duration::from_secs(300))'
          '';
        });
        # turtton/cargo (https://github.com/turtton/cargo, flake input
        # `turtton-cargo`): a Cargo fork, originally huacnlee/cargo, that keeps
        # intermediate artifacts under ~/.cargo/targets and shares dependency
        # builds across checkouts. Trial only: the default dev shell resolves
        # `cargo` to it, and `nix develop .#upstream-cargo` restores the fenix
        # toolchain's cargo. rustc, rustfmt, clippy and rust-analyzer stay with
        # fenix, and crane (packages / checks) keeps the upstream cargo.
        #
        # The input is pinned to a tag and does not follow this flake's
        # nixpkgs / fenix / crane, so the package is the one turtton/cargo
        # builds and pushes to attic. Bump the tag in `inputs` to update.
        # turtton/cargo outputs packages for x86_64-linux and aarch64-darwin; a
        # system without the package gets no fork and its default dev shell
        # keeps the upstream cargo.
        cargoFork = inputs.turtton-cargo.packages.${system}.cargo or null;
        # Dev shell with the fenix toolchain's own cargo; the fork shell is built from it.
        # `rustcWrapperDefault` is RUSTC_WRAPPER when the caller leaves it unset.
        mkCargoDevShell = rustcWrapperDefault: pkgs.mkShell ({
          nativeBuildInputs = [ pkgs.rustPlatform.bindgenHook ];
          packages = [
            pkgs.bashInteractive
            rustToolchain
            pkgs.cargo-nextest
            lefthookHooked
            # GUI (evorch-gui / winit+wgpu) が dev shell から起動できるようにする動的ライブラリ群
            pkgs.pkg-config
            pkgs.cmake
            pkgs.perl
            pkgs.git
            # worktree ごとの target/ をまたいで依存 crate のコンパイル結果を再利用する
            pkgs.sccache
          ] ++ guiBuildData ++ devShellGuiLibraries ++ runtimeLibraries ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.util-linux
            # mold は ELF リンカのため Linux のみ(Darwin の Mach-O ビルドを壊さない)
            pkgs.mold
            # process-guard の lifecycle 試験が system call の順序を観測する(Linux のみ)
            pkgs.strace
            # the video tests run the real ffmpeg/ffprobe (a `read` of a video needs them on PATH)
            pkgs.ffmpeg-headless
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
            # No fixed CEF distribution here: cef-dll-sys downloads one and builds its
            # wrapper with CMake's Ninja generator.
            pkgs.ninja
          ];
          shellHook = ''
            export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath (devShellGuiLibraries ++ runtimeLibraries)}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
            ${pkgs.lib.optionalString isCefSystem ''
              # CEF finds its resources beside the libcef.so it loads. The
              # distribution goes last so the Nix Vulkan loader above wins over
              # the one it bundles.
              export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:${cefDist}"
            ''}
            # devShell 内だけ mold でリンクする(nix 外のビルドには影響しない)。
            # 呼び出し元の既存 RUSTFLAGS(sanitizer 等)は保持して追記する。
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              # evorch:mold-rustflags:begin (run by scripts/tests/test_ci_workflow_config.sh)
              # リンカの指定(CI の mold 指定や別のリンカ)が既にあれば追記しない:
              # RUSTFLAGS が1文字でも違うと同じソースを再び check / build する。
              case "''${RUSTFLAGS-}" in
                *-fuse-ld=* | *--ld-path=*) ;;
                *) export RUSTFLAGS="''${RUSTFLAGS:+$RUSTFLAGS }-C link-args=-fuse-ld=mold" ;;
              esac
              # evorch:mold-rustflags:end
            ''}
            # 各 worktree は自分の target/ を使い、コンパイル結果は sccache で共有する
            # (場所と容量は sccache の既定値: Linux は ~/.cache/sccache、10 GiB)。
            # incremental な workspace crate はキャッシュされず、依存 crate が再利用される。
            # 呼び出し元の RUSTC_WRAPPER を優先し、空文字(RUSTC_WRAPPER=)なら無効のままにする。
            # 未設定のときの既定値は rustcWrapperDefault(upstream は sccache、フォークは空)。
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-${rustcWrapperDefault}}"
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
              # macOS の /tmp と /var は /private 配下への symlink。製品コードは
              # パスを正規化して返すので、テストが一時ディレクトリの正規形と
              # 比べられるように TMPDIR を実体のパスにしておく。
              if [ -n "''${TMPDIR:-}" ] && [ -d "$TMPDIR" ]; then
                TMPDIR="$(cd "$TMPDIR" && pwd -P)"
                export TMPDIR
              fi
            ''}
            if [ -e .git ]; then
              lefthook install >/dev/null 2>&1 || echo "evorch: lefthook install failed (non-fatal)" >&2
            fi
          '';
          # `evorch-renderer` and `browser-cef`'s `cef` feature link CEF (`gui`
          # does not), so cargo reads the fixed distribution instead of
          # downloading one.
        } // pkgs.lib.optionalAttrs isCefSystem { CEF_PATH = cefDist; });
        upstreamCargoDevShell = mkCargoDevShell "sccache";
        # The fork goes first in PATH, ahead of the fenix toolchain's cargo. It
        # shares dependency builds across checkouts itself, so sccache is off
        # by default here: an empty RUSTC_WRAPPER also overrides a
        # `build.rustc-wrapper` in the user's Cargo config, and a non-empty
        # value set by the caller is still kept.
        devShell =
          if cargoFork == null then
            upstreamCargoDevShell
          else
            (mkCargoDevShell "").overrideAttrs (old: {
              nativeBuildInputs = [ cargoFork ] ++ old.nativeBuildInputs;
            });
        # The dylint lints (lints/, docs/dev/dylint.md): a dev shell of its own, not
        # derived from mkCargoDevShell, so it carries neither the turtton/cargo
        # fork (whose shared pool must not hold nightly artifacts), nor sccache,
        # nor the lefthook install hook. scripts/check-dylint.sh builds
        # everything else (cargo-dylint, the driver) in a private prefix.
        dylintDevShell = pkgs.mkShell ({
          nativeBuildInputs = [ pkgs.rustPlatform.bindgenHook ];
          packages = [
            pkgs.bashInteractive
            # cargo-dylint drives the toolchain through rustup (it runs
            # `rustup show active-toolchain` and builds libraries and the
            # driver through the `cargo` proxy), so the `cargo`/`rustc` on PATH
            # are rustup's proxies. The nightly itself is not on PATH:
            # scripts/check-dylint.sh links it into a private RUSTUP_HOME.
            pkgs.rustup
            pkgs.pkg-config
            pkgs.cmake
            pkgs.perl
            pkgs.git
            pkgs.jq
            pkgs.cacert
          ] ++ guiBuildData ++ devShellGuiLibraries ++ runtimeLibraries;
          shellHook = ''
            export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath (devShellGuiLibraries ++ runtimeLibraries)}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
            ${pkgs.lib.optionalString isCefSystem ''
              export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:${cefDist}"
            ''}
            export EVORCH_DYLINT_TOOLCHAIN_DIR=${dylintToolchain}
            export SSL_CERT_FILE="''${SSL_CERT_FILE:-${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt}"
            export GIT_SSL_CAINFO="''${GIT_SSL_CAINFO:-$SSL_CERT_FILE}"
          '';
        } // pkgs.lib.optionalAttrs isCefSystem { CEF_PATH = cefDist; });
      in
      {
        packages = {
          default = defaultPackage;
          # The CLI and evorch-core, without any GUI, on every system.
          inherit evorch evorch-core;
          # The dist of the wasm web UI the core packages embed.
          web-ui-dist = webUiDist;
          # cargoArtifacts (crane buildDepsOnly) を attic に push するための専用出力。
          # Cargo manifests/config、lockfile、toolchain とビルド設定が同じなら
          # 再利用できる。製品ソース本文の変更だけでは deps を再ビルドしない。
          evorch-deps = cargoArtifacts;
        } // pkgs.lib.optionalAttrs (sdkPlatform != null) {
          # ADR 0048: the pinned Node + Claude Agent SDK + Claude Code bridge, on every system of
          # pin.json, `candidate` ones included (ADR 0053 D1).
          claude-agent-sdk-bridge = claudeAgentSdkBridge;
          # Test only: the same bridge behind a loader hook that records the MCP server's
          # `tools/list` replies (sidecars/claude-agent-sdk/test/mcp-observed-bundle.nix).
          claude-agent-sdk-bridge-mcp-observed = import ./sidecars/claude-agent-sdk/test/mcp-observed-bundle.nix {
            inherit pkgs;
            original = claudeAgentSdkBridge;
          };
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # The OCI image of the cluster pod (docs/dev/cluster-pod.md), as an OCI image layout.
          evorch-pod-image = import ./nix/pod-image.nix {
            inherit pkgs evorch;
            bridge = claudeAgentSdkBridge;
          };
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # CI only: the attic client for the push step (see atticClient).
          attic-client = atticClient;
        } // pkgs.lib.optionalAttrs cloudEnvSystem {
          # ADR 0056: the cloud environment bundle, and its dependency build for attic.
          inherit evorch-cloud-env;
          evorch-cloud-env-deps = cloudEnvCargoArtifacts;
        } // pkgs.lib.optionalAttrs isCefSystem {
          inherit evorch-gui-cef evorch-with-cef cefDist;
          # The default package, named for the GUI it launches.
          evorch-gui = defaultPackage;
          # The CEF build's cargoArtifacts, pushed to attic like evorch-deps.
          evorch-gui-cef-deps = cefCargoArtifacts;
        };
        checks.tests = tests;
        checks.gui-wrapper-path = guiWrapperPathCheck;
        apps = {
          # CEF systems launch the GUI; the others have only the CLI.
          default = {
            type = "app";
            program = if isCefSystem then "${defaultPackage}/bin/evorch-gui" else "${evorch}/bin/evorch";
          };
          evorch = {
            type = "app";
            program = "${evorch}/bin/evorch";
          };
        # `if` rather than pkgs.lib.optionalAttrs: apps stays evaluable on a
        # system nixpkgs no longer supports, as before.
        } // (if isCefSystem then {
          evorch-gui = {
            type = "app";
            program = "${defaultPackage}/bin/evorch-gui";
          };
        } else { });
        devShells = {
          default = devShell;
          upstream-cargo = upstreamCargoDevShell;
          dylint = dylintDevShell;
        } // pkgs.lib.optionalAttrs isCefSystem {
          # The default shell builds CEF too now; this name stays for scripts
          # that entered `nix develop .#cef`.
          cef = devShell;
        };
      }
    );
}
