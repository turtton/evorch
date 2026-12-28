#!/usr/bin/env bash
# Run a command inside the flake's default dev shell environment, from a sandbox
# that has no `nix` on PATH and does not inherit LIBCLANG_PATH, CEF_PATH or
# LD_LIBRARY_PATH.
#
# Usage (from the checkout or worktree to build):
#   with-dev-env.sh <command> [args...]
#   with-dev-env.sh cargo nextest run -p providers
#   with-dev-env.sh --publish
#
# The dev shell environment is generated once per flake revision with
# `nix print-dev-env --offline` and cached under $TMPDIR. A shared cache
# (/nix/var/evorch/devenv/<key>.sh, present only on the cluster pod's /nix
# volume) is used first when it holds the same key. It is read-only from a
# lane's isolated shell, so `--publish` creates it from a shell that has network
# and may write /nix (the pod's unsandboxed path or its init container). The
# shared directory can be overridden with EVORCH_DEVENV_SHARED_DIR, for tests.
# When
# EVORCH_PROCESS_GUARD_BUNDLE is unset, the process-guard helper bundle that
# tests starting guarded children need is prepared once per helper source
# revision under $TMPDIR (scripts/guard-artifact.sh prepare) and reused.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

publish=0
if [[ "${1:-}" == "--publish" ]]; then
  publish=1
  shift
  if [[ $# -gt 0 ]]; then
    echo "with-dev-env: --publish takes no command" >&2
    exit 2
  fi
fi

key="$(cat flake.nix flake.lock rust-toolchain.toml | sha256sum | cut -c1-16)"
shared_dir="${EVORCH_DEVENV_SHARED_DIR:-/nix/var/evorch/devenv}"
shared="$shared_dir/$key.sh"

find_nix() {
  nix_bin="$(command -v nix || true)"
  if [[ -z "$nix_bin" ]]; then
    # The sandbox hides the host profile, but /nix/store is readable and the
    # daemon socket works: use the newest nix in the store.
    nix_bin="$(printf '%s\n' /nix/store/*-nix-[0-9]*/bin/nix |
      awk '{ v = $0; sub(/.*-nix-/, "", v); sub(/\/bin\/nix$/, "", v); print v, $0 }' |
      sort -V | tail -n1 | cut -d' ' -f2)"
  fi
  if [[ ! -x "$nix_bin" ]]; then
    echo "with-dev-env: no nix binary found" >&2
    exit 2
  fi
}

if [[ $publish -eq 1 ]]; then
  # Needs network (no --offline) and a writable $shared_dir. The profile is the
  # GC root that keeps the environment's closure. The script is moved into place
  # last, so a reader never sees a partial file and an interrupted run leaves
  # nothing that looks published.
  find_nix
  if ! mkdir -p "$shared_dir" 2> /dev/null || [[ ! -w "$shared_dir" ]]; then
    echo "with-dev-env: cannot write $shared_dir; --publish needs a shell that may write /nix" >&2
    exit 1
  fi
  tmp="$shared_dir/$key.sh.tmp.$$"
  trap 'rm -f "$tmp"' EXIT
  "$nix_bin" --extra-experimental-features 'nix-command flakes' \
    print-dev-env --profile "$shared_dir/$key.profile" "$root" > "$tmp"
  if [[ ! -s "$tmp" ]]; then
    echo "with-dev-env: empty dev shell environment" >&2
    exit 1
  fi
  mv -T "$tmp" "$shared"
  echo "with-dev-env: published $shared" >&2
  exit 0
fi

if [[ -s "$shared" && -r "$shared" ]]; then
  cache="$shared"
else
  cache="${TMPDIR:-/tmp}/evorch-devenv-$key.sh"
  if [[ ! -s "$cache" ]]; then
    find_nix
    rc=0
    "$nix_bin" --extra-experimental-features 'nix-command flakes' \
      print-dev-env --offline "$root" > "$cache.tmp" || rc=$?
    if [[ $rc -ne 0 ]]; then
      rm -f "$cache.tmp"
      if [[ -d "$(dirname "$shared_dir")" ]]; then
        echo "with-dev-env: no shared dev shell environment for key $key in $shared_dir; ask for an unsandboxed shell and run 'with-dev-env.sh --publish'" >&2
      fi
      exit "$rc"
    fi
    mv "$cache.tmp" "$cache"
  fi
fi

# Source from a directory without `.git`, so the shellHook skips `lefthook
# install`, and keep our TMPDIR: the script points it at a fresh mktemp dir.
saved_tmpdir="${TMPDIR:-/tmp}"
set +eu
cd "$saved_tmpdir"
# shellcheck disable=SC1090
. "$cache" > /dev/null 2>&1
set -eu
export TMPDIR="$saved_tmpdir"
cd "$root"

if [[ -z "${LIBCLANG_PATH:-}" ]]; then
  echo "with-dev-env: dev shell environment did not load ($cache)" >&2
  exit 2
fi

# The shared cargo target pool may use unit-pin markers only understood by the
# newer fork. Check the exact cargo that the requested command will resolve to,
# before preparing helpers or running the command.
decimal_gt() {
  local left=$1 right=$2
  while [[ ${#left} -gt 1 && "$left" == 0* ]]; do left=${left#0}; done
  while [[ ${#right} -gt 1 && "$right" == 0* ]]; do right=${right#0}; done
  if [[ ${#left} -gt ${#right} ]]; then return 0; fi
  if [[ ${#left} -lt ${#right} ]]; then return 1; fi
  [[ "$left" > "$right" ]]
}

cargo_fork_version_is_supported() {
  local version=$1 i
  local pattern='\(turtton/cargo[[:space:]]+([0-9]+)\.([0-9]+)\.([0-9]+)-([0-9]+)-turtton\.([0-9]+)([,)]|[[:space:]])'
  local -a actual minimum=(0 103 0 9 9)
  # cargo -V currently reports:
  #   cargo 1.102.0 (...) (turtton/cargo 0.103.0-9-turtton.9, ...)
  # Compare the numeric fork version tuple, so .10 is newer than .9, and a
  # numerically newer base version remains acceptable even if its suffix resets.
  if [[ "$version" =~ $pattern ]]; then
    actual=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}" "${BASH_REMATCH[4]}" "${BASH_REMATCH[5]}")
    for i in "${!actual[@]}"; do
      if decimal_gt "${actual[$i]}" "${minimum[$i]}"; then return 0; fi
      if decimal_gt "${minimum[$i]}" "${actual[$i]}"; then return 1; fi
    done
    return 0
  fi
  return 1
}

if [[ "${1:-}" == cargo || "${1:-}" == */cargo ]]; then
  cargo_version_status=0
  cargo_version="$("$1" -V 2>&1)" || cargo_version_status=$?
  if [[ $cargo_version_status -ne 0 ]] || ! cargo_fork_version_is_supported "$cargo_version"; then
    found_version="${cargo_version:-<no version output>}"
    echo "with-dev-env: refusing cargo: found '$found_version' (cargo -V exit $cargo_version_status); requires turtton cargo fork 0.103.0-9-turtton.9 or later. Run from an up-to-date checkout of origin/main and update flake.lock." >&2
    exit 1
  fi
fi

# Process-guard helper bundle (what CI and flake.nix export). An already set
# EVORCH_PROCESS_GUARD_BUNDLE is never overwritten. Otherwise the bundle lives
# in a directory keyed by the content of everything the helper is built from
# (a deleted or renamed file counts as a change), so a changed helper source
# gets a fresh bundle. An existing bundle is re-verified (manifest, helper hash
# and ABI) and replaced when broken or without a manifest. It is prepared in a
# private directory and moved into place, so concurrent invocations never see
# a half-written bundle. Everything runs in a subshell that only reports the
# manifest path on stdout: whatever goes wrong there only warns, and the
# requested command always runs.
prepare_guard_bundle() {
  local script="$root/scripts/guard-artifact.sh" key dir f
  if [[ ! -x "$script" ]]; then
    echo "with-dev-env: $script not found" >&2
    return 1
  fi
  key="$({
    git ls-files -z --cached --others --exclude-standard -- crates/process-guard \
      Cargo.toml Cargo.lock rust-toolchain.toml scripts/guard-artifact.sh | sort -zu |
      while IFS= read -r -d '' f; do
        if [[ -f "$f" ]]; then sha256sum -- "$f"; else printf 'missing  %s\n' "$f"; fi
      done
  } | sha256sum | cut -c1-16)"
  dir="$TMPDIR/evorch-guard-$key"
  if [[ -e "$dir" ]] && ! "$script" verify "$dir/guard-bundle.json" > /dev/null 2>&1; then
    echo "with-dev-env: guard bundle $dir is broken, rebuilding" >&2
    rm -rf "$dir"
  fi
  if [[ ! -e "$dir" ]]; then
    guard_tmp="$(mktemp -d "$TMPDIR/evorch-guard-$key.tmp.XXXXXX")"
    trap 'rm -rf "$guard_tmp"' EXIT
    "$script" prepare --profile release --out "$guard_tmp/bundle" > /dev/null
    # Another invocation may have finished first; then its bundle stays.
    mv -T "$guard_tmp/bundle" "$dir" 2> /dev/null || true
  fi
  [[ -e "$dir/guard-bundle.json" ]] || return 1
  printf '%s\n' "$dir/guard-bundle.json"
}
# The helper exists on Linux only (crates/process-guard); elsewhere there is
# nothing to prepare.
if [[ -z "${EVORCH_PROCESS_GUARD_BUNDLE:-}" && "$(uname -s)" == "Linux" ]]; then
  if guard_bundle="$(prepare_guard_bundle)" && [[ -n "$guard_bundle" ]]; then
    export EVORCH_PROCESS_GUARD_BUNDLE="$guard_bundle"
  else
    echo "with-dev-env: EVORCH_PROCESS_GUARD_BUNDLE not set (process-guard bundle unavailable)" >&2
  fi
fi
# Apply each scheduler setting independently when available and permitted.
prio=()
if [[ "${EVORCH_BUILD_NICE:-1}" != "0" ]]; then
  if command -v nice >/dev/null 2>&1; then
    prio+=(nice -n 10)
  fi
  if command -v ionice >/dev/null 2>&1 && ionice -c 3 true >/dev/null 2>&1; then
    prio+=(ionice -c 3)
  fi
fi
exec ${prio[@]+"${prio[@]}"} "$@"
