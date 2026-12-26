#!/usr/bin/env bash
# Negative tests of scripts/check-build-variants.sh: each breaks one manifest or
# group definition in a copy of the workspace and expects the real cargo to
# report it. Needs the workspace's dependencies in the cargo home; nothing is
# compiled.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d "${TMPDIR:-/tmp}/test-check-build-variants.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

fresh_copy() { # <name>
  local dir="$work/$1"
  mkdir -p "$dir/scripts"
  cp -a Cargo.toml Cargo.lock rust-toolchain.toml .cargo crates vendor "$dir/"
  cp -a scripts/check-build-variants.sh scripts/ci-test-groups.json "$dir/scripts/"
  echo "$dir"
}

fails=0
rejects() { # <description> <copy> <invocation> <expected message>
  local what=$1 dir=$2 invocation=$3 message=$4
  if "$dir/scripts/check-build-variants.sh" "$invocation" > "$work/out" 2>&1; then
    echo "FAIL: $what was accepted" >&2
    fails=$((fails + 1))
  elif ! grep -qF -- "$message" "$work/out"; then
    echo "FAIL: $what was rejected without '$message'" >&2
    sed 's/^/  | /' "$work/out" >&2
    fails=$((fails + 1))
  else
    echo "rejected $what:"
    sed 's/^/  | /' "$work/out"
  fi
}

# Replaces one whole line; fails when the manifest no longer has it.
replace_line() { # <file> <line> <replacement>
  grep -qxF -- "$2" "$1" || { echo "no line '$2' in $1" >&2; exit 1; }
  awk -v from="$2" -v to="$3" '$0 == from { $0 = to } { print }' "$1" > "$work/replaced"
  cp "$work/replaced" "$1"
}

edit_groups() { # <copy> <jq filter>
  jq "$2" "$1/scripts/ci-test-groups.json" > "$work/groups.json"
  cp "$work/groups.json" "$1/scripts/ci-test-groups.json"
}

# The control: an intact copy passes, also with the colour setting of CI. A check
# that rejects everything would pass every test below.
dir=$(fresh_copy intact)
if ! CARGO_TERM_COLOR=always "$dir/scripts/check-build-variants.sh" > "$work/out" 2>&1; then
  echo "FAIL: an intact copy was rejected" >&2
  sed 's/^/  | /' "$work/out" >&2
  fails=$((fails + 1))
fi

# A CI group that asks for one more feature: a variant no other group builds.
dir=$(fresh_copy more)
edit_groups "$dir" '.groups.gui.features += ["storage/plan-write-gate"]'
rejects "a group with another storage feature" "$dir" group:gui "group:gui: features of storage changed"

# Fewer features: the tests behind them would silently stop being built.
dir=$(fresh_copy fewer)
edit_groups "$dir" '.groups.support.features -= ["storage/unchecked-open"]'
rejects "a group that lost a storage feature" "$dir" group:support "group:support: features of storage changed"

dir=$(fresh_copy group)
edit_groups "$dir" '.groups.extra = { shards: 1, packages: ["model"], features: [], allow_empty_suites: [] }'
rejects "a CI group without a baseline" "$dir" group:extra "no baseline for group:extra"

dir=$(fresh_copy removed)
edit_groups "$dir" 'del(.groups."storage-tools")'
rejects "a baseline group CI no longer defines" "$dir" group:gui "the baseline names a group that"

dir=$(fresh_copy standalone)
replace_line "$dir/crates/runtime/Cargo.toml" 'idle-test-support = []' $'idle-test-support = []\ndefault = ["idle-test-support"]'
rejects "a runtime test feature on by default" "$dir" runtime "runtime: features of runtime changed"

# A normal dependency that carries a test feature into the product.
dir=$(fresh_copy product)
replace_line "$dir/crates/runtime/Cargo.toml" 'storage = { path = "../storage" }' \
  'storage = { path = "../storage", features = ["test-support"] }'
rejects "a test feature in the product graph" "$dir" production "production: features of storage changed"

if ((fails > 0)); then
  echo "$fails failure(s)" >&2
  exit 1
fi
echo "check-build-variants negative tests: passed"
