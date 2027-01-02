#!/usr/bin/env bash
# Shared parameters and helpers of the distribution scripts (scripts/dist/). Sourced, not run.

dist_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

# The glibc baseline of every artifact. It decides the build image, the ceiling, the images the
# artifacts are verified in and the host package list. 22.04 is the baseline; 24.04 is the only
# alternative, and moving to it also needs a host-packages-24.04.txt measured there.
DIST_BASELINE=22.04
case $DIST_BASELINE in
  22.04)
    DIST_BASE=ubuntu:22.04@sha256:f8094bc50f643efc04935a4bc01e4050c7e117cfaefc6653c8215aa876f7762f
    GLIBC_CEILING=2.35
    VERIFY_IMAGES=("$DIST_BASE" debian:12@sha256:b67460dbc208490b4a9bc304fbf64bdbba683ac535343686e2fe5639eeffd9e6)
    ;;
  24.04)
    DIST_BASE=ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09
    GLIBC_CEILING=2.39
    VERIFY_IMAGES=("$DIST_BASE" debian:13@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c)
    ;;
  *)
    echo "dist: unknown baseline $DIST_BASELINE" >&2
    exit 1
    ;;
esac
HOST_PACKAGES=$dist_dir/host-packages-$DIST_BASELINE.txt

DIST_TARGET=x86_64-unknown-linux-gnu

# The cargo words of the two sealed directories. They are flake.nix's shippedCargoArgs and
# guiPackageArgs/guiBinArgs (scripts/tests/test_dist_static.sh keeps them equal): the guard
# accepts a distribution bundle only for these exact selections.
DIST_SHIPPED_ARGS=(build --locked --release
  -p evorch -p evorch-core -p evorch-offline -p evorch-js-worker -p process-guard
  --bin evorch --bin evorch-core --bin evorch-offline --bin evorch-js-worker --bin evorch-process-guard)
DIST_GUI_ARGS=(build --locked --release
  -p gui -p browser-cef -p evorch-renderer -p process-guard --features browser-cef/cef
  --bin evorch-gui --bin evorch-cef-helper --bin evorch-renderer --bin evorch-process-guard)

# The dependency graphs of the three license documents.
DIST_NATIVE_ROOTS=(evorch evorch-core evorch-offline evorch-js-worker process-guard)
DIST_GUI_ROOTS=(gui browser-cef evorch-renderer process-guard)

# Build tools, pinned with their SHA-256.
DIST_RUSTUP_VERSION=1.29.4
DIST_RUSTUP_SHA256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13
DIST_WASM_BINDGEN_VERSION=0.2.127
DIST_WASM_BINDGEN_SHA256=61d4a7dc85acfa0d2354ccc0b8361928c7e52a746d17f28ebaa795ed3dc1614a
DIST_CARGO_ABOUT_VERSION=0.9.3
DIST_CARGO_ABOUT_SHA256=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4

dist_die() {
  echo "dist: $*" >&2
  exit 1
}

# The release version V: DIST_VERSION, else the workspace version of the checkout.
dist_version() { # <repo>
  local version=${DIST_VERSION:-}
  if [[ -z $version ]]; then
    version=$(awk '/^\[workspace\.package\]$/ { s = 1; next } /^\[/ { s = 0 }
      s && $1 == "version" { gsub(/"/, "", $3); print $3; exit }' "$1/Cargo.toml")
  fi
  [[ $version =~ ^[0-9A-Za-z][0-9A-Za-z._-]*$ ]] || dist_die "bad version '$version'"
  printf '%s\n' "$version"
}

dist_name() { # <version>
  printf 'evorch-%s-%s\n' "$1" "$DIST_TARGET"
}

# The build recipe a guard bundle records: the cargo words as a JSON array.
dist_recipe() { # <word>...
  jq -cn '$ARGS.positional' --args -- "$@"
}

# The package names of a host package list (comments and blank lines removed).
dist_host_packages() {
  [[ -f $HOST_PACKAGES ]] || dist_die "no host package list $HOST_PACKAGES"
  sed -e 's/#.*//' -e '/^[[:space:]]*$/d' "$HOST_PACKAGES"
}

dist_is_elf() { # <file>
  [[ $(head -c 4 "$1" | od -An -tx1 | tr -d ' \n') == 7f454c46 ]]
}

dist_is_script() { # <file>
  [[ $(head -c 2 "$1" | od -An -tx1 | tr -d ' \n') == 2321 ]]
}

# What the tree holds as executable: its files have mode 0555, every other file 0444.
dist_is_program() { # <file>
  dist_is_elf "$1" || dist_is_script "$1"
}

dist_fetch() { # <url> <sha256> <out>
  curl --fail --silent --show-error --location --retry 5 --retry-all-errors --output "$3" "$1"
  echo "$2  $3" | sha256sum -c - > /dev/null || dist_die "sha256 mismatch for $1"
}

# What the license checks compare the documents with: the `cargo tree` output of each graph and
# the cargo metadata that names the workspace members and locates the package sources.
dist_license_inputs() { # <repo> <outdir>
  local repo=$1 out=$2 root
  local native=() gui=()
  for root in "${DIST_NATIVE_ROOTS[@]}"; do native+=(-p "$root"); done
  for root in "${DIST_GUI_ROOTS[@]}"; do gui+=(-p "$root"); done
  mkdir -p "$out"
  (
    cd "$repo"
    cargo tree --locked --target "$DIST_TARGET" -e normal --prefix none --format '{p}' "${native[@]}" > "$out/native.tree"
    cargo tree --locked --target "$DIST_TARGET" -e normal --prefix none --format '{p}' "${gui[@]}" \
      --features browser-cef/cef > "$out/gui.tree"
    cargo tree --locked --target wasm32-unknown-unknown -e normal --prefix none --format '{p}' -p gui > "$out/web.tree"
    cargo metadata --locked --format-version 1 > "$out/metadata.json"
  )
}

# One cargo-about run per root (it selects a single package), concatenated into one document per
# graph. check-licenses.py decides whether the union is the graph.
dist_license_documents() { # <repo> <cargo-about> <outdir>
  local repo=$1 about=$2 out=$3 graph root
  # Fetches every locked package once, so that cargo-about runs offline afterwards.
  (cd "$repo" && cargo fetch --locked --quiet)
  for graph in native gui web; do
    {
      printf '<!doctype html>\n<meta charset="utf-8">\n<title>evorch third-party licenses (%s)</title>\n' "$graph"
      case $graph in
        native)
          for root in "${DIST_NATIVE_ROOTS[@]}"; do
            dist_cargo_about "$repo" "$about" "$DIST_TARGET" "$root"
          done
          ;;
        gui)
          for root in "${DIST_GUI_ROOTS[@]}"; do
            if [[ $root == browser-cef ]]; then
              dist_cargo_about "$repo" "$about" "$DIST_TARGET" "$root" --features cef
            else
              dist_cargo_about "$repo" "$about" "$DIST_TARGET" "$root"
            fi
          done
          ;;
        web) dist_cargo_about "$repo" "$about" wasm32-unknown-unknown gui ;;
      esac
    } > "$out/THIRD_PARTY_LICENSES-$graph.html"
  done
}

dist_cargo_about() { # <repo> <cargo-about> <target> <root> [<cargo-about option>...]
  local repo=$1 about=$2 target=$3 root=$4
  shift 4
  (cd "$repo" && "$about" generate --frozen --fail --target "$target" \
    --manifest-path "crates/$root/Cargo.toml" --config about.toml "$@" about.hbs)
}

# The probes verify-tree.sh runs against a built tree, built as test executables (never run
# here) into <outdir>/shipped_hello and <outdir>/run_js_e2e. Run after build-tree.sh: the test
# build rebuilds evorch-js-worker in the shared target directory.
dist_build_probes() { # <repo> <outdir>
  local repo=$1 out=$2 spec package test executable
  mkdir -p "$out"
  for spec in renderer-ipc:shipped_hello evorch-js-worker:run_js_e2e; do
    package=${spec%%:*} test=${spec#*:}
    executable=$(cd "$repo" && cargo test --locked --release -p "$package" --test "$test" --no-run \
      --message-format=json-render-diagnostics |
      jq -r --arg test "$test" 'select(.reason == "compiler-artifact" and .target.name == $test)
        | .executable // empty')
    [[ -n $executable ]] || dist_die "cargo reported no executable for $test"
    install -m 0755 "$executable" "$out/$test"
  done
}

# Copies the fixed license files of license-files.txt into <dest>.
dist_license_files() { # <repo> <dest> <cef-licenses-dir> <metadata.json>
  local repo=$1 dest=$2 cef=$3 metadata=$4 kind a b arrow target source dir
  while read -r kind a b arrow target; do
    case $kind in
      '' | '#'*) continue ;;
      repo) source=$repo/$a target=$arrow ;;
      cef) source=$cef/$a target=$arrow ;;
      dep)
        [[ $arrow == '->' ]] || dist_die "bad dep entry: $a $b"
        dir=$(jq -r --arg pv "$a" '[.packages[] | select("\(.name)@\(.version)" == $pv) | .manifest_path]
          | if length == 1 then .[0] else empty end' "$metadata")
        [[ -n $dir ]] || dist_die "license-files.txt names $a, which the metadata does not have once"
        source=${dir%/*}/$b
        ;;
      *) dist_die "unknown license-files.txt entry kind '$kind'" ;;
    esac
    [[ $kind == dep || $b == '->' ]] || dist_die "bad entry: $kind $a"
    [[ -s $source ]] || dist_die "missing or empty license source: $source"
    mkdir -p "$dest/$(dirname "$target")"
    cp "$source" "$dest/$target"
  done < "$dist_dir/license-files.txt"
}
