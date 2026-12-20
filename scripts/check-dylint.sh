#!/usr/bin/env bash
# The dylint checks of evorch (docs/dev/dylint.md). One entry for the laptop and CI:
#
#   scripts/check-dylint.sh [command...]       (default: all)
#
#   bootstrap          link the pinned nightly into a private rustup, install
#                      cargo-dylint, clone rust-clippy for the driver, build the
#                      driver; record and verify every identity
#   ui [--bless]       the UI tests of lints/ (the lints' own detection power;
#                      no baseline), plus the real-Tokio UI and baseline
#                      regression test; --bless rewrites the UI snapshots
#   baseline-test      the tests of the baseline gate (scripts/dylint-baseline.sh)
#   site-keys          the real lints on a small package in five variants, compared by the
#                      baseline gate (scripts/tests/test_dylint_site_keys.sh)
#   check [-p PKG]...  the lints over the product workspace, then the baseline
#                      gate; -p narrows the run to a package (investigation: the
#                      gate then checks violations only)
#   shrink-baseline    full check, then delete the baseline entries that are gone
#   bootstrap-baseline LINT   freeze the sites of a lint that is just introduced
#   all                bootstrap, ui, baseline-test, site-keys, check
#
# Everything the nightly needs lives under $EVORCH_DYLINT_HOME/<pin> (default
# ~/.cache/evorch-dylint/<pin>): rustup, cargo home, cargo-dylint, the driver,
# the rust-clippy clone and the target directory. Nothing is written to the
# default rustup/cargo homes, to the shared pool of the turtton/cargo fork or to
# the product's target/. Delete the directory to start cold.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

die() { echo "check-dylint: $*" >&2; exit 1; }

# The pinned nightly comes from the dev shell: flake.nix builds it from
# lints/rust-toolchain.toml, verified by the SHA-256 of that day's dist manifest.
if [[ -z "${EVORCH_DYLINT_TOOLCHAIN_DIR:-}" ]]; then
  command -v nix >/dev/null || die "run this inside 'nix develop .#dylint' (nix is not on PATH)"
  exec nix develop .#dylint -c "$0" "$@"
fi
[[ -x "$EVORCH_DYLINT_TOOLCHAIN_DIR/bin/rustc" ]] || die "EVORCH_DYLINT_TOOLCHAIN_DIR has no bin/rustc: $EVORCH_DYLINT_TOOLCHAIN_DIR"

DYLINT_VERSION=6.4.0
channel=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' lints/rust-toolchain.toml)
[[ -n "$channel" ]] || die "no channel in lints/rust-toolchain.toml"
host=$("$EVORCH_DYLINT_TOOLCHAIN_DIR/bin/rustc" -vV | sed -n 's/^host: //p')
TC="$channel-$host"
pin_key="$(basename "$EVORCH_DYLINT_TOOLCHAIN_DIR" | cut -c1-12)-dylint$DYLINT_VERSION"
H="${EVORCH_DYLINT_HOME:-${XDG_CACHE_HOME:-$HOME/.cache}/evorch-dylint}/$pin_key"
# What one run writes (JSON, stderr, target list, timings, UI temp files) lives in a
# directory of its own, so runs in parallel (two worktrees, one pin) never read or
# truncate each other's. Only the bootstrap assets under $H are shared, and those
# are built under a lock.
mkdir -p "$H/runs"
find "$H/runs" -mindepth 1 -maxdepth 1 -name 'run.*' -mmin +1440 -exec rm -rf {} + 2>/dev/null || true
OUT=$(mktemp -d "$H/runs/run.XXXXXX")
holding=0
trap 'if [[ "$holding" == 1 ]]; then rm -rf "$H/bootstrap.lock"; fi; if [[ "${EVORCH_DYLINT_KEEP_OUT:-0}" != 1 ]]; then rm -rf "$OUT"; fi' EXIT

# The rustup proxies of the dev shell, a rustup home that holds the one
# toolchain, and no download: a missing toolchain is an error, never a
# different compiler.
export RUSTUP_HOME="$H/rustup" CARGO_HOME="$H/cargo" RUSTUP_AUTO_INSTALL=0 RUSTUP_TOOLCHAIN="$TC"
export DYLINT_DRIVER_PATH="$H/drivers" DYLINT_CLIPPY_REPO="$H/clippy" CARGO_TARGET_DIR="$H/target"
export PATH="$H/prefix/bin:$PATH"
export RUSTC_WRAPPER=
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS RUSTC_WORKSPACE_WRAPPER CARGO RUSTC RUSTDOC CARGO_BUILD_TARGET_DIR DYLINT_RUSTFLAGS DYLINT_LIBRARY_PATH

mkdir -p "$H/rustup/toolchains" "$H/cargo" "$H/prefix" "$H/drivers"
ln -sfn "$EVORCH_DYLINT_TOOLCHAIN_DIR" "$H/rustup/toolchains/$TC"

timings="$OUT/timings.tsv"
: > "$timings"

# stage <name> <command...>: run, and record the seconds it took.
stage() {
  local name=$1 start status=0
  shift
  echo "==> $name"
  start=$(date +%s)
  "$@" || status=$?
  printf '%s\t%s\t%s\n' "$name" "$(($(date +%s) - start))" "$status" >> "$timings"
  return "$status"
}

# Record which compiler answers in $1 and fail unless it is the pinned nightly
# behind rustup's proxy, and the cargo is the upstream one (not the fork).
identity() {
  local label=$1 dir=$2 proxy sysroot want cargo_line
  proxy=$(command -v cargo) || die "no cargo on PATH"
  [[ "$(basename "$(readlink -f "$proxy")")" == rustup ]] || die "[$label] cargo on PATH is not a rustup proxy: $proxy -> $(readlink -f "$proxy")"
  cargo_line=$(cd "$dir" && cargo -vV | head -1)
  sysroot=$(cd "$dir" && rustc --print sysroot)
  want=$(readlink -f "$EVORCH_DYLINT_TOOLCHAIN_DIR")
  [[ "$cargo_line" != *turtton* ]] || die "[$label] the turtton/cargo fork answered ($cargo_line); the lints need upstream cargo"
  [[ "$(readlink -f "$sysroot")" == "$want" ]] || die "[$label] sysroot is $sysroot, not the pinned nightly $want"
  echo "[identity:$label] $(cd "$dir" && rustc -vV | sed -n '1p;3p;4p;5p' | tr '\n' ' ')"
  echo "[identity:$label] $cargo_line; sysroot=$sysroot"
}

clippy_pin() { sed -n 's/^clippy_utils *=.*rev *= *"\([0-9a-f]*\)".*/\1/p' lints/Cargo.toml; }

ensure_clippy_clone() {
  if [[ ! -d "$DYLINT_CLIPPY_REPO/.git" ]]; then
    stage clone-rust-clippy git clone --quiet https://github.com/rust-lang/rust-clippy "$DYLINT_CLIPPY_REPO"
  fi
  local pin
  pin=$(clippy_pin)
  [[ -n "$pin" ]] || die "no clippy_utils rev in lints/Cargo.toml"
  git -C "$DYLINT_CLIPPY_REPO" cat-file -e "$pin^{commit}" 2>/dev/null \
    || stage fetch-rust-clippy git -C "$DYLINT_CLIPPY_REPO" fetch --quiet origin
  git -C "$DYLINT_CLIPPY_REPO" cat-file -e "$pin^{commit}" || die "rust-clippy has no commit $pin"
}

# The driver generates EXTRA_SYMBOLS (clippy_utils::sym) at its build from the rust-clippy
# commit that introduced the newest channel at or before the pinned nightly. The lint
# library's clippy_utils must have the same sym.rs, or its symbol numbers disagree with the
# driver's table. This repeats the driver's choice (dylint_internal revs_no_preinstall.rs).
check_clippy_symbols() {
  local pin chosen c ch best_ch="" want_ch="$channel" sym_pin sym_chosen
  pin=$(clippy_pin)
  while read -r c; do
    ch=$(git -C "$DYLINT_CLIPPY_REPO" show "$c:rust-toolchain.toml" 2>/dev/null | sed -n 's/^channel *= *"\(.*\)"/\1/p')
    [[ -n "$ch" ]] || continue
    if [[ -z "$best_ch" ]]; then
      [[ "$ch" > "$want_ch" ]] && continue
      best_ch=$ch
    elif [[ "$ch" != "$best_ch" ]]; then
      break
    fi
    chosen=$c
  done < <(git -C "$DYLINT_CLIPPY_REPO" log --first-parent --format=%H origin/master -- rust-toolchain.toml 2>/dev/null || git -C "$DYLINT_CLIPPY_REPO" log --first-parent --format=%H -- rust-toolchain.toml)
  [[ -n "${chosen:-}" ]] || die "no rust-clippy commit for channel <= $want_ch"
  sym_pin=$(git -C "$DYLINT_CLIPPY_REPO" show "$pin:clippy_utils/src/sym.rs" | sha256sum | cut -c1-16)
  sym_chosen=$(git -C "$DYLINT_CLIPPY_REPO" show "$chosen:clippy_utils/src/sym.rs" | sha256sum | cut -c1-16)
  echo "[clippy] driver takes EXTRA_SYMBOLS from ${chosen:0:12} (channel $best_ch); lints/Cargo.toml pins ${pin:0:12}"
  echo "[clippy] sym.rs sha256: driver $sym_chosen, lints $sym_pin; extra symbols: $(git -C "$DYLINT_CLIPPY_REPO" show "$chosen:clippy_utils/src/sym.rs" | awk '/^generate! \{/ {on=1; next} on && /^\}/ {on=0} on && /^    [A-Za-z_]/ {n++} END {print n+0}')"
  [[ "$sym_pin" == "$sym_chosen" ]] || die "clippy_utils::sym of the lint pin differs from the one the driver is built with: update the rev in lints/Cargo.toml (docs/dev/dylint.md, \"Updating the pin\")"
}

# The bootstrap assets (cargo-dylint, the rust-clippy clone, the driver) are shared by every
# run with this pin, so building them is exclusive. A directory is the lock (portable; `flock`
# is not on every system); it names its owner, and a lock whose owner is gone is taken over.
lock_dir="$H/bootstrap.lock"
try_lock() {
  if mkdir "$lock_dir" 2>/dev/null; then echo $$ > "$lock_dir/pid"; return 0; fi
  local owner
  owner=$(cat "$lock_dir/pid" 2>/dev/null || true)
  if [[ -n "$owner" ]] && ! kill -0 "$owner" 2>/dev/null; then
    rm -rf "$lock_dir"
    mkdir "$lock_dir" 2>/dev/null && { echo $$ > "$lock_dir/pid"; return 0; }
  fi
  return 1
}
lock() {
  until try_lock; do sleep 2; done
}
unlock() { rm -rf "$lock_dir"; }

cargo_dylint_installed() {
  [[ -x "$H/prefix/bin/cargo-dylint" && -x "$H/prefix/bin/dylint-link" && -f "$H/prefix/.crates.toml" ]] \
    && grep -q "\"cargo-dylint $DYLINT_VERSION " "$H/prefix/.crates.toml" \
    && grep -q "\"dylint-link $DYLINT_VERSION " "$H/prefix/.crates.toml"
}

bootstrap_locked() {
  identity root "$root"
  identity lints "$root/lints"
  echo "[identity:rustup] lints/: $(cd lints && env -u RUSTUP_TOOLCHAIN rustup show active-toolchain | head -1)"
  if ! cargo_dylint_installed; then
    stage install-cargo-dylint bash -c "cd '$H' && cargo install --locked --version '=$DYLINT_VERSION' --root '$H/prefix' cargo-dylint dylint-link"
  fi
  ensure_clippy_clone
  check_clippy_symbols
  stage build-lib-and-driver bash -c "cargo dylint list --path lints | tee '$OUT/dylint-list.txt'"
  grep -qx evorch_lints "$OUT/dylint-list.txt" || die "cargo dylint did not list evorch_lints: the library is not loaded"
  local driver="$H/drivers/$TC/dylint-driver"
  [[ -x "$driver" ]] || die "no driver for $TC under $H/drivers"
  echo "[driver] $driver sha256=$(sha256sum "$driver" | cut -c1-16) size=$(stat -c %s "$driver")"
  touch "$H/bootstrap.ok"
}

cmd_bootstrap() {
  local status=0
  lock
  holding=1
  bootstrap_locked || status=$?
  holding=0
  unlock
  return "$status"
}

# What a run needs: the shared assets exist (built by whoever got there first).
ensure_bootstrapped() { [[ -f "$H/bootstrap.ok" ]] || cmd_bootstrap; }

cmd_ui() {
  local bless=0 tmp="$OUT/tmp-ui" status=0 f rel
  [[ "${1:-}" == --bless ]] && bless=1
  ensure_bootstrapped
  identity lints "$root/lints"
  rm -rf "$tmp"
  mkdir -p "$tmp"
  stage ui-tests bash -c "cd lints && TMPDIR='$tmp' cargo test --locked" || status=$?
  if [[ "$bless" == 1 ]]; then
    while IFS= read -r f; do
      rel=${f#"$tmp"/}
      cp "$f" "lints/ui/${rel%.stage-id.stderr}.stderr"
      echo "blessed lints/ui/${rel%.stage-id.stderr}.stderr"
    done < <(find "$tmp" -name '*.stage-id.stderr' | sort)
    status=0
    stage tokio-test-policy scripts/tests/test_tokio_test_policy.sh --bless || status=$?
    echo "re-run 'scripts/check-dylint.sh ui' and review the changes to *.stderr"
  elif [[ "$status" == 0 ]]; then
    stage tokio-test-policy scripts/tests/test_tokio_test_policy.sh || status=$?
    stage error-cause scripts/tests/test_error_cause.sh || status=$?
  fi
  return "$status"
}

cmd_site_keys() {
  ensure_bootstrapped
  identity lints "$root/lints"
  stage site-keys scripts/tests/test_dylint_site_keys.sh
}

cmd_baseline_test() {
  stage baseline-tests bash -c "scripts/tests/test_dylint_baseline.sh && scripts/tests/test_check_dylint_runs.sh"
}

# The passes mirror the stable Clippy job of CI (default workspace, the handoff fixtures,
# the OTLP exporter) and add the features of the packages whose targets need them; the
# gate checks that no target of the workspace was left out.
passes=(
  "--workspace"
  "-p core-instance -p core-launcher -- --features core-instance/recovery-test-support,core-launcher/handoff-test-support"
  "-p event-bus -- --features otel-exporter"
  "-p evorch-core -- --features evorch-core/bootstrap-test-support,evorch-core/renderer-test-helper,evorch-core/windows-handoff-test"
  "-p windows-security -- --features diff-worker"
)

run_check() { # <json out> [-p PKG...]
  local json=$1 pass dargs cargs status=0 packages=()
  shift
  : > "$json"
  : > "$OUT/dylint.stderr"
  identity root "$root"
  ensure_bootstrapped
  if [[ $# -gt 0 ]]; then
    stage "check ${*}" bash -c "cargo dylint --path lints $* -- --locked --all-targets --message-format=json >> '$json' 2>> '$OUT/dylint.stderr'" || status=$?
  else
    for pass in "${passes[@]}"; do
      dargs=$pass cargs=""
      if [[ "$pass" == *" -- "* ]]; then dargs=${pass%% -- *}; cargs=${pass#* -- }; fi
      stage "check $pass" bash -c "cargo dylint --path lints $dargs -- $cargs --locked --all-targets --message-format=json >> '$json' 2>> '$OUT/dylint.stderr'" || status=$?
    done
  fi
  if [[ "$status" -ne 0 ]]; then
    echo "check-dylint: cargo dylint failed (status $status); the last lines of its stderr:" >&2
    tail -40 "$OUT/dylint.stderr" >&2
  fi
  git diff --quiet -- Cargo.toml Cargo.lock rust-toolchain.toml || die "the run changed the root Cargo.toml, Cargo.lock or rust-toolchain.toml"
  return "$status"
}

workspace_targets() { # <out file>: every target of every member that --all-targets must check
  # Package, name, kind and source file: a lib and an integration test of the same name,
  # or two tests of one name, are different targets, and one reported does not stand for the other.
  cargo metadata --no-deps --locked --format-version 1 \
    | jq -r --arg root "$root/" '.packages[] | .id as $id | .targets[] | select((.kind | index("custom-build")) | not)
        | [$id, .name, (.kind | join(",")), (.src_path | ltrimstr($root))] | @tsv' > "$1"
  [[ -s "$1" ]] || die "cargo metadata listed no targets"
}

cmd_check() {
  local packages=() mode=compare lint_name="" json="$OUT/dylint.json" targets="$OUT/targets.tsv" status=0 gate_args
  if [[ "${1:-}" == --mode ]]; then
    mode=$2
    shift 2
    if [[ "$mode" == bootstrap ]]; then lint_name=$1; shift; fi
  fi
  while [[ $# -gt 0 ]]; do
    [[ "$1" == -p ]] || die "check takes only -p PKG"
    packages+=(-p "${2:?-p needs a package}")
    shift 2
  done
  run_check "$json" "${packages[@]}" || status=$?
  gate_args=(--json "$json" --baselines lints/baselines --root "$root")
  if [[ ${#packages[@]} -eq 0 ]]; then
    workspace_targets "$targets"
    gate_args+=(--targets "$targets")
  else
    gate_args+=(--partial)
    echo "check-dylint: a package-only run: new sites are checked, coverage and shrinkable entries are not"
  fi
  case "$mode" in
    compare) stage baseline-gate scripts/dylint-baseline.sh compare "${gate_args[@]}" || status=$? ;;
    shrink) [[ "$status" -eq 0 ]] || die "not shrinking after a failed run"
            [[ ${#packages[@]} -eq 0 ]] || die "shrink needs the full run"
            scripts/dylint-baseline.sh shrink "${gate_args[@]}" ;;
    bootstrap) [[ "$status" -eq 0 ]] || die "not freezing after a failed run"
               [[ ${#packages[@]} -eq 0 ]] || die "bootstrap needs the full run"
               scripts/dylint-baseline.sh bootstrap "${gate_args[@]}" --lint "$lint_name" ;;
  esac
  return "$status"
}

summary() {
  echo "==> timings (seconds; status)"
  awk -F'\t' '{ printf "  %-60s %6s  %s\n", $1, $2, ($3 == 0 ? "ok" : "FAILED " $3) }' "$timings"
  echo "==> disk (MiB)"
  local d
  for d in rustup cargo prefix drivers clippy target; do
    [[ -e "$H/$d" ]] && printf '  %-10s %8s\n' "$d" "$(($(du -sk "$H/$d" | cut -f1) / 1024))"
  done
  echo "  home: $H"
}

# Test hooks of scripts/tests/test_check_dylint_runs.sh: lock-probe try | hold READY RELEASE.
lock_probe() {
  case "${1:-}" in
    try) if try_lock; then unlock; echo acquired; else echo busy; return 1; fi ;;
    hold) lock; holding=1; echo held > "$2"; read -r _ < "$3"; holding=0; unlock ;;
    *) die "lock-probe try | hold READY RELEASE" ;;
  esac
}

cmds=("$@")
[[ ${#cmds[@]} -gt 0 ]] || cmds=(all)
status=0
i=0
while [[ $i -lt ${#cmds[@]} ]]; do
  c=${cmds[$i]}
  i=$((i + 1))
  case "$c" in
    bootstrap) cmd_bootstrap || status=$? ;;
    ui)
      if [[ "${cmds[$i]:-}" == --bless ]]; then i=$((i + 1)); cmd_ui --bless || status=$?; else cmd_ui || status=$?; fi ;;
    baseline-test) cmd_baseline_test || status=$? ;;
    site-keys) cmd_site_keys || status=$? ;;
    check)
      args=()
      while [[ $i -lt ${#cmds[@]} && "${cmds[$i]}" == -p ]]; do args+=(-p "${cmds[$((i + 1))]}"); i=$((i + 2)); done
      cmd_check "${args[@]}" || status=$? ;;
    shrink-baseline) cmd_check --mode shrink || status=$? ;;
    bootstrap-baseline) cmd_check --mode bootstrap "${cmds[$i]:?bootstrap-baseline needs a lint name}" || status=$?; i=$((i + 1)) ;;
    all) cmd_bootstrap && cmd_ui && cmd_baseline_test && cmd_site_keys && cmd_check || status=$? ;;
    run-dir) echo "$OUT"; quiet=1 ;; # for scripts/tests/test_check_dylint_runs.sh
    lock-probe) lock_probe "${cmds[@]:$i}" || status=$?; i=${#cmds[@]}; quiet=1 ;;
    *) die "unknown command: $c (see the top of this script)" ;;
  esac
  [[ "$status" -eq 0 ]] || break
done
[[ "${quiet:-0}" == 1 ]] || summary
exit "$status"
