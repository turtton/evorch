#!/usr/bin/env bash
# Regression and mutation tests of scripts/cloud-env-bundle.sh against a built
# environment bundle (its musl guard helper seals the mutated copies).
#
# Usage: scripts/tests/test_cloud_env_bundle.sh <bundle-dir>
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd -P)
tool="$repo/scripts/cloud-env-bundle.sh"
guard="$repo/scripts/guard-artifact.sh"
good=$(cd "${1:?usage: test_cloud_env_bundle.sh BUNDLE_DIR}" && pwd -P)
sha=$(jq -r .source_sha "$good/guard-bundle.json")
recipe=$(jq -c .helper.build_args "$good/guard-bundle.json")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() { echo "test_cloud_env_bundle: $*" >&2; exit 1; }

# A writable-directory copy of the good bundle, modes included.
copy() { # <name>
  local dir="$tmp/$1"
  mkdir "$dir"
  cp -p "$good/evorch-tool-executor" "$good/evorch-process-guard" "$good/guard-bundle.json" "$dir/"
  echo "$dir"
}

# <dir> with <file> as the executor, sealed again so that every receipt matches.
reseal_with() { # <name> <file>
  local dir="$tmp/$1"
  mkdir "$dir"
  install -m 0555 "$2" "$dir/evorch-tool-executor"
  GITHUB_SHA=$sha bash "$guard" seal "$good/evorch-process-guard" "$dir" distribution release \
    "$recipe" "executor:$dir/evorch-tool-executor" > /dev/null
  echo "$dir"
}

edit_manifest() { # <dir> <jq filter>
  jq "$2" "$1/guard-bundle.json" > "$1/manifest.new"
  chmod 0444 "$1/manifest.new"
  mv -f "$1/manifest.new" "$1/guard-bundle.json"
}

# The command fails, and for the stated reason.
refused() { # <reason> <command...>
  local reason=$1 output
  shift
  if output=$("$@" 2>&1); then fail "accepted, expected '$reason': $*"; fi
  grep -qF -- "$reason" <<< "$output" || fail "expected '$reason', got: $output"
}

bwrap=$(command -v bwrap || true)
bash "$tool" verify "$good"
if [[ -n "$bwrap" ]]; then bash "$tool" verify --empty-root "$bwrap" "$good"; fi
env_line=$(bash "$tool" install --source-sha "$sha" "$good" "$tmp/installed")
[[ "$env_line" == "EVORCH_CLOUD_ENV_BUNDLE=$tmp/installed" ]] || fail "unexpected env line: $env_line"

dynamic=$(readlink -f "$(command -v bash)")
dir=$(reseal_with dynamic "$dynamic")
refused 'needs an interpreter' bash "$tool" verify "$dir"
printf 'not an ELF\n' > "$tmp/plain-text"
dir=$(reseal_with not-elf "$tmp/plain-text")
refused 'readelf -h failed' bash "$tool" verify "$dir"

mkdir "$tmp/fake-path"
printf '#!/bin/sh\nexit 0\n' > "$tmp/fake-path/readelf"
chmod 0755 "$tmp/fake-path/readelf"
refused 'is not an x86-64 ELF64' env PATH="$tmp/fake-path:$PATH" bash "$tool" verify "$good"

dir=$(copy writable-executor)
chmod 0755 "$dir/evorch-tool-executor"
refused 'needs a 0444 manifest and 0555 programs' bash "$tool" verify "$dir"

for mutation in \
  'gnu-target:.helper.build_args |= map(if . == "x86_64-unknown-linux-musl" then "x86_64-unknown-linux-gnu" else . end)' \
  'extra-role:.callers += [.callers[0] | .role = "core"]' \
  'extra-package:.helper.build_args += ["-p", "evorch-core"]'; do
  dir=$(copy "${mutation%%:*}")
  edit_manifest "$dir" "${mutation#*:}"
  refused "is not the environment bundle's manifest" bash "$tool" verify "$dir"
done

dir=$(copy symlink-executor)
mv "$dir/evorch-tool-executor" "$dir/real-executor"
ln -s real-executor "$dir/evorch-tool-executor"
refused 'is not a regular file' bash "$tool" verify "$dir"

# Another well-formed commit: refused before the destination exists.
other=0${sha:1}
[[ "$other" != "$sha" ]] || other=1${sha:1}
refused 'was not built from' bash "$tool" install --source-sha "$other" "$good" "$tmp/other-source"
[[ ! -e "$tmp/other-source" ]] || fail 'a bundle of another commit was installed'

# The control of --empty-root: a dynamic program does not start in that root.
if [[ -n "$bwrap" ]]; then
  mkdir "$tmp/control"
  install -m 0555 "$dynamic" "$tmp/control/program"
  if "$bwrap" --unshare-all --die-with-parent --ro-bind "$tmp/control" /bundle --clearenv \
    /bundle/program -c : 2> /dev/null; then
    fail 'the empty root ran a dynamic program'
  fi
else
  echo 'test_cloud_env_bundle: no bwrap, the empty-root checks were skipped' >&2
fi
echo 'test_cloud_env_bundle: ok'
