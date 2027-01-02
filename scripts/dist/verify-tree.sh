#!/usr/bin/env bash
# Verify the tarball of the GUI+CEF tree, extracted the documented way.
#
# Usage: scripts/dist/verify-tree.sh <mode> <tarball> <workdir>
#   host       the full check on the CI VM, without Nix: steps 1-13
#   container  in one of VERIFY_IMAGES, non-root, only the host packages: steps 1-5 and the
#              library resolution of step 7
#   baseline   in the baseline image, non-root, the host packages plus Xvfb and Mesa: the GUI
#              start (step 10) and the CEF probe (step 11)
# Environment:
#   DIST_SOURCE_SHA  the source commit S (host, container)
#   DIST_PROBES      directory with the probe executables shipped_hello and run_js_e2e
#                    (host, baseline)
#   DIST_WEB_DIST    the web UI the core was built with (host)
#
# Time limits below are safety valves against a hang, except the ones of the GUI start and the
# clean stops, which the distribution is required to meet.
set -euo pipefail
source_repo=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/dist/lib.sh
source "$source_repo/scripts/dist/lib.sh"

mode=${1:?usage: verify-tree.sh host|container|baseline <tarball> <workdir>}
tarball=${2:?usage: verify-tree.sh <mode> <tarball> <workdir>}
work=${3:?usage: verify-tree.sh <mode> <tarball> <workdir>}

fail() {
  echo "verify-tree: FAIL: $*" >&2
  exit 1
}

step() {
  echo "== verify-tree ($mode): $*"
}

# Processes whose executable is <path> (the pid, one per line).
pids_of() {
  local process
  for process in /proc/[0-9]*; do
    if [[ $(readlink "$process/exe" 2> /dev/null) == "$1" ]]; then echo "${process#/proc/}"; fi
  done
}

count_of() {
  pids_of "$1" | wc -l
}

# Polls <command> until it succeeds, for at most <seconds>.
wait_until() {
  local deadline=$((SECONDS + $1))
  shift
  until "$@"; do
    ((SECONDS < deadline)) || return 1
    sleep 0.2
  done
}

none_of() {
  [[ $(count_of "$1") == 0 ]]
}

one_of() {
  [[ $(count_of "$1") == 1 ]]
}

environ_has() { # <pid> <NAME=value>
  tr '\0' '\n' < "/proc/$1/environ" | grep -qxF "$2"
}

# What the checks started: stopped on every exit, after they have already judged leftovers.
cores=()
background=()
cleanup() {
  local exe pid
  for exe in "${cores[@]}"; do
    for pid in $(pids_of "$exe"); do kill -KILL "$pid" 2> /dev/null || true; done
  done
  for pid in "${background[@]}"; do kill -KILL "$pid" 2> /dev/null || true; done
}
trap cleanup EXIT

rm -rf "$work/extract"
(umask 022; mkdir -p "$work/extract" && tar -xpzf "$tarball" -C "$work/extract")
name=$(basename "$tarball" .tar.gz)
[[ -d $work/extract/$name ]] || fail "the tarball does not hold $name/"
root=$(cd "$work/extract/$name" && pwd -P)
bin=$root/usr/bin
gui=$root/usr/lib/evorch-gui
links=$work/links
mkdir -p "$links"
ln -sfn "$root/AppRun" "$links/evorch"

check_modes() {
  step '1: modes'
  local odd file mode_bits want
  odd=$(find "$root" -type d ! -perm 0755 -print)
  [[ -z $odd ]] || fail "directories not 0755: $odd"
  while IFS= read -r -d '' file; do
    want=444
    if dist_is_elf "$file" || [[ $(head -c 2 "$file") == '#!' ]]; then want=555; fi
    mode_bits=$(stat -c %a "$file")
    [[ $mode_bits == "$want" ]] || fail "$file has mode $mode_bits, not $want"
  done < <(find "$root" -type f -print0)
  odd=$(find "$root" ! -type l -perm /022 -print)
  [[ -z $odd ]] || fail "group or other writable: $odd"
  odd=$(find "$root" -xtype l -print)
  [[ -z $odd ]] || fail "dangling symlinks: $odd"
  [[ -f $gui/evorch-core && ! -L $gui/evorch-core ]] || fail 'the GUI evorch-core is not a regular file'
}

check_help() {
  step '2: help'
  local command out
  for command in "$root/AppRun" "$links/evorch" "$bin/evorch"; do
    out=$("$command" --help) || fail "$command --help failed"
    grep -q '^usage: evorch ' <<< "$out" || fail "$command --help printed no usage: $out"
  done
  out=$("$root/AppRun" gui --help) || fail 'AppRun gui --help failed'
  grep -q '^Usage: evorch-gui ' <<< "$out" || fail "AppRun gui --help is not the GUI's help: $out"
}

expect_offline_usage() { # <command>...
  local status=0 out
  out=$("$@" 2>&1) || status=$?
  [[ $status == 1 ]] || fail "$* exited $status: $out"
  grep -q '^usage: evorch maintenance' <<< "$out" || fail "$* printed no maintenance usage: $out"
}

check_offline() {
  step '3: offline tool without PATH'
  expect_offline_usage env PATH=/nonexistent "$bin/evorch" maintenance
  expect_offline_usage env PATH=/nonexistent "$links/evorch" maintenance
}

check_js_worker() {
  step '4: JS worker'
  local worker out
  local request='{"type":"run","code":"return 6 * 7;","timeout_ms":5000,"memory_limit_bytes":67108864,"tools":[]}'
  for worker in "$bin/evorch-js-worker" "$gui/evorch-js-worker"; do
    out=$(printf '%s\n' "$request" | "$worker") || fail "$worker failed"
    grep -q '"type":"done".*"value":42' <<< "$out" || fail "$worker answered $out"
  done
}

check_bundles() {
  step '5: guard bundles'
  : "${DIST_SOURCE_SHA:?}"
  local dir bundle callers recipe
  for dir in "$bin" "$gui"; do
    bundle=$dir/guard-bundle.json
    "$source_repo/scripts/guard-artifact.sh" verify "$bundle"
    "$source_repo/scripts/guard-artifact.sh" smoke "$bundle"
    if [[ $dir == "$bin" ]]; then
      callers='[["core","evorch-core"],["offline","evorch-offline"]]'
      recipe=$(dist_recipe "${DIST_SHIPPED_ARGS[@]}")
    else
      callers='[["gui","evorch-gui"]]'
      recipe=$(dist_recipe "${DIST_GUI_ARGS[@]}")
    fi
    jq -e --argjson callers "$callers" '[.callers[] | [.role, .file]] | sort == $callers' "$bundle" > /dev/null ||
      fail "$bundle has other callers"
    jq -e --arg sha "$DIST_SOURCE_SHA" '.source_sha == $sha' "$bundle" > /dev/null ||
      fail "$bundle was not sealed for $DIST_SOURCE_SHA"
    jq -e --argjson recipe "$recipe" '.helper.build_args == $recipe' "$bundle" > /dev/null ||
      fail "$bundle records another build recipe"
  done
}

check_renderer_path() {
  step '6: renderer helper of the GUI core launcher'
  local out
  out=$(env -u EVORCH_RENDERER_EXEC "$gui/evorch-core" --print-renderer-helper)
  [[ $out == "$gui/evorch-renderer" ]] || fail "default renderer is $out"
  out=$(EVORCH_RENDERER_EXEC=/explicit/user/renderer "$gui/evorch-core" --print-renderer-helper)
  [[ $out == /explicit/user/renderer ]] || fail "an explicit renderer was replaced by $out"
}

check_loader() {
  step '7: libraries resolve on this system'
  local file out count=0
  while IFS= read -r -d '' file; do
    dist_is_elf "$file" || continue
    out=$(env -u LD_LIBRARY_PATH /lib64/ld-linux-x86-64.so.2 --list "$file" 2>&1) ||
      fail "$file does not load: $out"
    ! grep -q 'not found' <<< "$out" || fail "$file misses libraries: $(grep 'not found' <<< "$out")"
    count=$((count + 1))
  done < <(find "$root" -type f -print0)
  echo "resolved $count ELF files"
}

check_elf_layout() {
  step '7: RUNPATH, CEF files and glibc ceiling'
  local file dynamic paths want
  while IFS= read -r -d '' file; do
    dist_is_elf "$file" || continue
    dynamic=$(readelf -dW "$file")
    paths=$(sed -n 's/.*(\(RPATH\|RUNPATH\)).*\[\(.*\)\]/\1=\2/p' <<< "$dynamic")
    want=''
    if grep -q 'NEEDED.*\[libcef\.so\]' <<< "$dynamic"; then want='RUNPATH=$ORIGIN'; fi
    # The one exception: upstream CEF ships libcef.so with this RUNPATH, and it is not modified.
    if [[ $file == "$gui/libcef.so" ]]; then want='RUNPATH=$ORIGIN'; fi
    [[ $paths == "$want" ]] || fail "$file has '$paths', expected '$want'"
  done < <(find "$root" -type f -print0)
  [[ -z $(find "$root" -name chrome-sandbox -print) ]] || fail 'the tree holds chrome-sandbox'
  # Only CEF's own libraries: no host GPU or driver library.
  local libraries expected_libraries
  libraries=$(cd "$root" && find . -name '*.so*' | LC_ALL=C sort)
  expected_libraries=$'./usr/lib/evorch-gui/libcef.so\n./usr/lib/evorch-gui/libvk_swiftshader.so\n./usr/lib/evorch-gui/libvulkan.so.1'
  [[ $libraries == "$expected_libraries" ]] || fail "unexpected shared libraries: $libraries"
  "$source_repo/scripts/dist/glibc-ceiling.sh" "$GLIBC_CEILING" "$root"
}

check_sdk_and_web_ui() {
  step '8: Claude SDK bundle and web UI'
  : "${DIST_WEB_DIST:?}"
  [[ $("$bin/evorch-core" --print-claude-agent-sdk-bundle) == none ]] || fail 'an SDK bundle is named'
  "$source_repo/scripts/web-ui-check.sh" digest "$bin/evorch-core" "$DIST_WEB_DIST"
  "$source_repo/scripts/web-ui-check.sh" published "$bin/evorch-core" "$DIST_WEB_DIST"
}

check_licenses() {
  step '9: licenses'
  local licenses=$root/usr/share/licenses/evorch
  dist_license_inputs "$source_repo" "$work/license-inputs"
  "$source_repo/scripts/setup-cef.sh" --licenses-check "$licenses/cef"
  python3 -I "$source_repo/scripts/dist/check-licenses.py" \
    --licenses "$licenses" --repo "$source_repo" \
    --files "$source_repo/scripts/dist/license-files.txt" --about "$source_repo/about.toml" \
    --metadata "$work/license-inputs/metadata.json" --graphs "$work/license-inputs"
}

check_gui_start() {
  step '10: the GUI starts its core'
  local home core display gui_pid xvfb_pid core_pid started
  home=$(mktemp -d)
  mkdir -p "$home/config" "$home/data" "$home/state" "$home/cache"
  mkdir -m 700 "$home/run"
  local environment=(HOME="$home" XDG_CONFIG_HOME="$home/config" XDG_DATA_HOME="$home/data"
    XDG_STATE_HOME="$home/state" XDG_CACHE_HOME="$home/cache" XDG_RUNTIME_DIR="$home/run")
  core=$bin/evorch-core
  cores+=("$core")
  Xvfb -displayfd 3 -screen 0 1280x800x24 -nolisten tcp 3> "$home/display" > "$home/xvfb.log" 2>&1 &
  xvfb_pid=$!
  background+=("$xvfb_pid")
  wait_until 60 test -s "$home/display" || fail "Xvfb did not start: $(cat "$home/xvfb.log")"
  display=$(< "$home/display")
  none_of "$core" || fail 'a core of this tree is already running'
  env -u WAYLAND_DISPLAY -u LD_LIBRARY_PATH -u DBUS_SESSION_BUS_ADDRESS -u EVORCH_RENDERER_EXEC \
    "${environment[@]}" DISPLAY=":$display" "$root/AppRun" > "$home/gui.log" 2>&1 &
  gui_pid=$!
  background+=("$gui_pid")
  started=$SECONDS
  wait_until 30 one_of "$core" || fail "no core within 30 s: $(cat "$home/gui.log")"
  while ((SECONDS - started < 20)); do sleep 0.5; done
  kill -0 "$gui_pid" 2> /dev/null || fail "the GUI ended within 20 s: $(cat "$home/gui.log")"
  one_of "$core" || fail 'the core is not running 20 s after the start'
  core_pid=$(pids_of "$core")
  environ_has "$core_pid" "EVORCH_RENDERER_EXEC=$gui/evorch-renderer" ||
    fail "the core did not get the tree's renderer helper"
  kill -TERM "$gui_pid"
  wait "$gui_pid" || true
  env "${environment[@]}" "$bin/evorch" core stop --yes || fail 'core stop failed'
  wait_until 90 none_of "$core" || fail 'a core remains 90 s after core stop'
  kill "$xvfb_pid"
  wait "$xvfb_pid" || true
  rm -rf "$home"
}

# One named ignored test of a probe executable: it must be the one that ran, and it must pass.
run_probe() { # <test name> <env arguments>... <probe>
  local name=$1 status=0 out directory
  shift
  directory=$(mktemp -d)
  out=$(cd "$directory" && env -u LD_LIBRARY_PATH -u EVORCH_CEF_NO_SANDBOX "$@" --ignored --exact "$name" 2>&1) ||
    status=$?
  printf '%s\n' "$out"
  rm -rf "$directory"
  [[ $status == 0 ]] || fail "probe $name exited $status"
  grep -q '^test result: ok\. 1 passed; 0 failed' <<< "$out" || fail "probe $name did not run exactly one test"
}

check_cef_probe() {
  step '11: CEF initialises with the sandbox on'
  : "${DIST_PROBES:?}"
  run_probe shipped_renderer_answers_hello \
    EVORCH_SHIPPED_RENDERER_EXE="$gui/evorch-renderer" "$DIST_PROBES/shipped_hello"
}

check_production_sandbox() {
  step '12: run_js in the production sandbox'
  : "${DIST_PROBES:?}"
  run_probe production_worker_runs_without_workspace_or_environment \
    "CARGO_BIN_EXE_evorch-js-worker=$bin/evorch-js-worker" \
    "EVORCH_PROCESS_GUARD_BUNDLE=$bin/guard-bundle.json" "$DIST_PROBES/run_js_e2e"
}

check_move_and_start() {
  step '13: moved tree starts its core'
  local base moved core cfg home core_pid
  base=$(mktemp -d /tmp/evorch-move.XXXXXX)
  mkdir "$base/pathbin"
  mv "$root" "$base/"
  moved=$base/$name
  ln -s "$moved/AppRun" "$base/pathbin/evorch"
  expect_offline_usage env PATH=/nonexistent "$moved/usr/bin/evorch" maintenance
  expect_offline_usage env PATH=/nonexistent "$base/pathbin/evorch" maintenance
  cfg=$(mktemp -d)
  home=$(mktemp -d)
  mkdir -m 700 "$home/run"
  local environment=(PATH="$base/pathbin:/usr/bin:/bin" HOME="$home" XDG_RUNTIME_DIR="$home/run"
    XDG_STATE_HOME="$home/state" XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="$home/cache")
  core=$moved/usr/bin/evorch-core
  cores+=("$core")
  none_of "$core" || fail 'a core of the moved tree is already running'
  env -u EVORCH_RENDERER_EXEC "${environment[@]}" evorch maintenance backfill-events --user-config "$cfg" --max-rows 1 ||
    fail 'backfill-events through the PATH symlink failed'
  one_of "$core" || fail "expected one core of the moved tree, found $(count_of "$core")"
  core_pid=$(pids_of "$core")
  environ_has "$core_pid" "EVORCH_RENDERER_EXEC=$moved/usr/lib/evorch-gui/evorch-renderer" ||
    fail "the core did not get the moved tree's renderer helper"
  env "${environment[@]}" evorch core stop --yes --user-config "$cfg" || fail 'core stop failed'
  wait_until 90 none_of "$core" || fail 'a core remains 90 s after core stop'
  rm -rf "$base" "$cfg" "$home"
}

case $mode in
  host)
    check_modes
    check_help
    check_offline
    check_js_worker
    check_bundles
    check_renderer_path
    check_loader
    check_elf_layout
    check_sdk_and_web_ui
    check_licenses
    check_gui_start
    check_cef_probe
    check_production_sandbox
    check_move_and_start
    ;;
  container)
    check_modes
    check_help
    check_offline
    check_js_worker
    check_bundles
    check_loader
    ;;
  baseline)
    check_gui_start
    check_cef_probe
    ;;
  *) fail "unknown mode $mode" ;;
esac
echo "verify-tree ($mode): all checks passed"
