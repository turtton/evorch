#!/usr/bin/env bash
# Build and verify the release assets from the checked-out source, on an ubuntu-latest runner.
# It installs packages with sudo, lifts the runner's AppArmor user-namespace restriction and
# needs docker and rustup: run it only on a CI VM.
#
# Usage: scripts/dist/ci-build-verify.sh --assets "<kinds>" <outdir>
#   <kinds>  the assets to build and verify, space separated. Only "tarball" is supported.
# Environment:
#   GITHUB_SHA    the source commit S (default HEAD; must be the checked-out commit)
#   DIST_VERSION  the release version V (default: the workspace version)
# Results:
#   <outdir>/assets/<file>  each asset
#   <outdir>/result.env     V=<V>, S=<S>, then one "<name> <size> <sha256>" line per asset
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/dist/lib.sh
source "$repo/scripts/dist/lib.sh"

usage='usage: ci-build-verify.sh --assets "<kinds>" <outdir>'
[[ $# == 3 && $1 == --assets ]] || dist_die "$usage"
read -r -a kinds <<< "$2"
((${#kinds[@]} > 0)) || dist_die "$usage"
for kind in "${kinds[@]}"; do
  [[ $kind == tarball ]] || dist_die "unsupported asset kind '$kind'"
done
[[ ${#kinds[@]} == 1 ]] || dist_die "an asset kind is named twice"
mkdir -p "$3/assets"
out=$(cd "$3" && pwd -P)
[[ -z $(ls -A "$out/assets") ]] || dist_die "$out/assets is not empty"

head=$(git -C "$repo" rev-parse HEAD)
sha=${GITHUB_SHA:-$head}
[[ $sha == "$head" ]] || dist_die "GITHUB_SHA $sha is not the checked-out commit $head"
version=$(dist_version "$repo")
name=$(dist_name "$version")
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/evorch-dist.XXXXXXXX")
chmod 0755 "$work"
channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$repo/rust-toolchain.toml")
[[ -n $channel ]] || dist_die "no toolchain channel in rust-toolchain.toml"

summary=${GITHUB_STEP_SUMMARY:-/dev/null}
stage_name='' stage_start=0
stage() { # <name>
  if [[ -n $stage_name ]]; then
    local line="$stage_name: $((SECONDS - stage_start)) s, $(df -B1 --output=avail "$work" | tail -n 1 | tr -d ' ') B free"
    echo "dist: $line"
    echo "- $line" >> "$summary"
  fi
  stage_name=$1 stage_start=$SECONDS
  [[ -z $1 ]] || echo "dist: == $1"
}
echo "### Distribution $version ($sha)" >> "$summary"
echo "- start: $(df -B1 --output=avail "$work" | tail -n 1 | tr -d ' ') B free" >> "$summary"

# The host package list names the baseline's packages; the runner is a newer Ubuntu, where some
# of them carry the t64 suffix.
host_names() { # <name>...
  local package
  for package in "$@"; do
    if apt-cache show "${package}t64" > /dev/null 2>&1; then echo "${package}t64"; else echo "$package"; fi
  done
}

stage 'host tools'
mapfile -t packages < <(dist_host_packages)
sudo apt-get update -qq
mapfile -t resolved < <(host_names "${packages[@]}")
sudo apt-get install -y -qq --no-install-recommends "${resolved[@]}" \
  xvfb xauth mesa-vulkan-drivers binaryen brotli jq
# As ci.yml does: the CEF and agent sandboxes need unprivileged user namespaces.
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
export RUSTUP_TOOLCHAIN=$channel
rustup toolchain install "$channel" --profile minimal --target wasm32-unknown-unknown
tools=$work/tools
mkdir -p "$tools"
dist_fetch "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/$DIST_WASM_BINDGEN_VERSION/wasm-bindgen-$DIST_WASM_BINDGEN_VERSION-x86_64-unknown-linux-musl.tar.gz" \
  "$DIST_WASM_BINDGEN_SHA256" "$work/wasm-bindgen.tar.gz"
tar -xzf "$work/wasm-bindgen.tar.gz" -C "$tools" --strip-components=1 --wildcards '*/wasm-bindgen'
dist_fetch "https://github.com/EmbarkStudios/cargo-about/releases/download/$DIST_CARGO_ABOUT_VERSION/cargo-about-$DIST_CARGO_ABOUT_VERSION-x86_64-unknown-linux-musl.tar.gz" \
  "$DIST_CARGO_ABOUT_SHA256" "$work/cargo-about.tar.gz"
tar -xzf "$work/cargo-about.tar.gz" -C "$tools" --strip-components=1 --wildcards '*/cargo-about'
dist_fetch "https://static.rust-lang.org/rustup/archive/$DIST_RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init" \
  "$DIST_RUSTUP_SHA256" "$tools/rustup-init"
chmod 0755 "$tools/rustup-init"

stage 'web UI'
WASM_BINDGEN=$tools/wasm-bindgen CARGO_TARGET_DIR=$work/web-target \
  "$repo/scripts/build-web-ui.sh" "$work/web-ui-dist" > /dev/null

stage 'build container (tree, licenses, probes)'
docker run --rm -v "$repo:/src:ro" -v "$work:/work" \
  -e GITHUB_SHA="$sha" -e DIST_VERSION="$version" -e CHANNEL="$channel" \
  "$DIST_BASE" bash -euo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends build-essential curl ca-certificates git \
      cmake clang libclang-dev ninja-build pkg-config jq bzip2 patchelf libglib2.0-0
    /work/tools/rustup-init -y --no-modify-path --profile minimal --default-toolchain "$CHANNEL"
    export PATH=/root/.cargo/bin:$PATH RUSTUP_TOOLCHAIN=$CHANNEL
    export CARGO_TARGET_DIR=/work/target CARGO_BUILD_JOBS=$(nproc)
    EVORCH_WEB_DIST=/work/web-ui-dist CARGO_ABOUT=/work/tools/cargo-about \
      /src/scripts/dist/build-tree.sh /work/tree
    source /src/scripts/dist/lib.sh
    dist_build_probes /src /work/probes
  '

stage 'tarball'
SOURCE_DATE_EPOCH=$(git -C "$repo" log -1 --format=%ct "$sha") \
  "$repo/scripts/dist/pack-tarball.sh" "$work/tree/$name" "$out/assets"
asset=$out/assets/$name.tar.gz

digest() { # <file>
  printf '%s %s %s\n' "$(basename "$1")" "$(stat -c %s "$1")" "$(sha256sum "$1" | cut -d' ' -f1)"
}
before=$(digest "$asset")
echo "dist: asset (name, bytes, sha256): $before"

stage 'verify on the host'
DIST_SOURCE_SHA=$sha DIST_PROBES=$work/probes DIST_WEB_DIST=$work/web-ui-dist \
  "$repo/scripts/dist/verify-tree.sh" host "$asset" "$work/verify-host"

# verify-tree.sh <mode> as a non-root user in a container that gets the docker options and, besides
# the host package list, the named packages.
in_container() { # <image> <mode> <docker option>... -- <package>...
  local image=$1 mode=$2
  shift 2
  local options=()
  while [[ $1 != -- ]]; do
    options+=("$1")
    shift
  done
  shift
  docker run --rm "${options[@]}" -v "$repo:/src:ro" -v "$out/assets:/assets:ro" -v "$work/probes:/probes:ro" \
    -e DEBIAN_FRONTEND=noninteractive -e DIST_SOURCE_SHA="$sha" -e DIST_PROBES=/probes \
    -e PACKAGES="${packages[*]} $*" "$image" bash -euo pipefail -c '
      apt-get update -qq
      apt-get install -y -qq --no-install-recommends $PACKAGES
      useradd -m tester
      install -d -m 1777 /tmp/.X11-unix
      runuser -u tester -- /src/scripts/dist/verify-tree.sh "$1" "/assets/$2" /home/tester/verify
    ' verify "$mode" "$name.tar.gz"
}

for image in "${VERIFY_IMAGES[@]}"; do
  stage "verify in ${image%@*}"
  # jq reads the guard bundles.
  in_container "$image" container -- jq
done

stage 'GUI start and CEF in the baseline image'
# As a host that allows unprivileged user namespaces; Xvfb and Mesa's software Vulkan are the
# only additions to the host packages.
in_container "$DIST_BASE" baseline --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
  -- xvfb xauth mesa-vulkan-drivers

stage ''
after=$(digest "$asset")
[[ $after == "$before" ]] || dist_die "the tarball changed during verification: $before -> $after"
{
  printf 'V=%s\nS=%s\n' "$version" "$sha"
  printf '%s\n' "$after"
} > "$out/result.env"
echo "- asset (name, bytes, sha256): $after" >> "$summary"
cat "$out/result.env"
