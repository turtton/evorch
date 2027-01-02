#!/usr/bin/env bash
# Build the GUI+CEF tree that the tarball archives (and an AppImage packages as its AppDir), and
# seal both guard bundles after the last byte change. Runs inside the baseline build container
# (scripts/dist/ci-build-verify.sh).
#
# Usage: scripts/dist/build-tree.sh <outdir>
# Environment:
#   GITHUB_SHA       the source commit S (required; recorded in both guard bundles)
#   EVORCH_WEB_DIST  the web UI built by scripts/build-web-ui.sh (required)
#   DIST_VERSION     the release version V (default: the workspace version)
#   CARGO_ABOUT      the pinned cargo-about executable (required)
#   CARGO_TARGET_DIR optional
# Output: <outdir>/evorch-<V>-x86_64-unknown-linux-gnu/; its path is the only line on stdout.
set -euo pipefail
exec 3>&1 1>&2
repo=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/dist/lib.sh
source "$repo/scripts/dist/lib.sh"

out=${1:?usage: build-tree.sh <outdir>}
: "${GITHUB_SHA:?}" "${EVORCH_WEB_DIST:?}" "${CARGO_ABOUT:?}"
version=$(dist_version "$repo")
mkdir -p "$out"
tree=$(cd "$out" && pwd -P)/$(dist_name "$version")
[[ ! -e $tree ]] || dist_die "$tree already exists"
cd "$repo"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

scripts/guard-artifact.sh check-dependencies

export CEF_PATH=$work/cef
scripts/setup-cef.sh "$CEF_PATH"
scripts/setup-cef.sh --licenses "$work/cef-licenses"

export EVORCH_BUILD_REV=${GITHUB_SHA:0:7}
target=$(cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory)
bin=$tree/usr/bin
gui=$tree/usr/lib/evorch-gui
licenses=$tree/usr/share/licenses/evorch
mkdir -p "$bin" "$gui" "$licenses"

install_elf() { # <name> <dir>
  install -m 0755 "$target/release/$1" "$2/$1"
  strip --strip-debug "$2/$1"
}

seal() { # <dir> <recipe> <role:caller>...
  local dir=$1 recipe=$2
  shift 2
  scripts/guard-artifact.sh seal "$dir/evorch-process-guard" "$dir" distribution release "$recipe" "$@"
}

echo "build-tree: shipped set"
cargo "${DIST_SHIPPED_ARGS[@]}"
for program in evorch evorch-core evorch-offline evorch-js-worker evorch-process-guard; do
  install_elf "$program" "$bin"
  chmod 0555 "$bin/$program"
done
seal "$bin" "$(dist_recipe "${DIST_SHIPPED_ARGS[@]}")" \
  "offline:$bin/evorch-offline" "core:$bin/evorch-core"

# Builds another evorch-process-guard into the same target directory, so it follows the seal above.
echo "build-tree: GUI set"
cargo "${DIST_GUI_ARGS[@]}"
for program in evorch-gui evorch-renderer evorch-cef-helper evorch-process-guard; do
  install_elf "$program" "$gui"
  # Only a program that links libcef.so gets a RUNPATH, to load it from its own directory: on
  # any other, CEF's bundled Vulkan loader would shadow the system's.
  if readelf -d "$gui/$program" | grep -q 'NEEDED.*\[libcef\.so\]'; then
    patchelf --set-rpath '$ORIGIN' "$gui/$program"
  fi
  chmod 0555 "$gui/$program"
done
seal "$gui" "$(dist_recipe "${DIST_GUI_ARGS[@]}")" "gui:$gui/evorch-gui"

echo "build-tree: runtime files, launchers and licenses"
for entry in "$CEF_PATH"/*; do
  case ${entry##*/} in
    include | archive.json) ;;
    *) cp -R "$entry" "$gui/" ;;
  esac
done
# run_js starts the evorch-js-worker beside the running executable.
ln -s ../../bin/evorch-js-worker "$gui/evorch-js-worker"
cp scripts/dist/appdir/gui-evorch-core.in "$gui/evorch-core"
cp scripts/dist/appdir/AppRun scripts/dist/appdir/evorch.desktop "$tree/"
cp crates/gui/web/icon.svg "$tree/evorch.svg"
ln -s evorch.svg "$tree/.DirIcon"
packages=$(dist_host_packages | tr '\n' ' ')
sed "s|@HOST_PACKAGES@|${packages% }|" scripts/dist/appdir/README.txt.in > "$tree/README.txt"

dist_license_inputs "$repo" "$work/license-inputs"
dist_license_files "$repo" "$licenses" "$work/cef-licenses" "$work/license-inputs/metadata.json"
dist_license_documents "$repo" "$CARGO_ABOUT" "$licenses"

# Directory and file modes: extraction with `tar -p` restores them, and the core refuses to start
# from a directory that the group or others can write.
find "$tree" -type d -exec chmod 0755 {} +
while IFS= read -r -d '' file; do
  if dist_is_elf "$file" || [[ $(head -c 2 "$file") == '#!' ]]; then
    chmod 0555 "$file"
  else
    chmod 0444 "$file"
  fi
done < <(find "$tree" -type f -print0)
[[ -z $(find "$tree" ! -type l -perm /022 -print -quit) ]] || dist_die "a path is group or other writable"
[[ -z $(find "$tree" -xtype l -print -quit) ]] || dist_die "the tree has a dangling symlink"

printf '%s\n' "$tree" >&3
