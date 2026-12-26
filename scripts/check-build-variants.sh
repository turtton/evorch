#!/usr/bin/env bash
# Cargo builds a crate again for every distinct feature set it is asked for, so
# the test-only features of `storage` and `runtime` decide how often they are
# compiled. This compares the feature sets cargo resolves for them, per
# invocation, with the baseline below, and checks that no product build has any
# of them. Manifests only (`cargo tree --locked`): nothing is compiled.
#
# A dylint lint sees one crate of one compilation; this question spans several
# cargo invocations and the CI test groups.
#
# When this fails: .agents/skills/test-policy/SKILL.md,
# "Test-only features and build variants".
#
# Usage: scripts/check-build-variants.sh [invocation...]
#        Without arguments every invocation of the table is checked (CI); the
#        negative tests name the one they break.
set -euo pipefail
cd "$(dirname "$0")/.."
selected=" $* "
groups_file=scripts/ci-test-groups.json
linux=x86_64-unknown-linux-gnu

all=admin-audit-fault,goal-usage-test-support,plan-write-gate,recovery-test-support,test-support,unchecked-open
runtime_all=idle-test-support,recovery-test-support,test-support

# Invocation -> the features of storage and of runtime. `none` is the crate
# without features, `absent` a graph without the crate. Change a row only with
# the reason in the PR.
declare -A expected=(
  [workspace]="$all $runtime_all"
  [group:runtime]="goal-usage-test-support,plan-write-gate,recovery-test-support,test-support,unchecked-open $runtime_all"
  [group:gui]="recovery-test-support,test-support $runtime_all"
  [group:storage-tools]="admin-audit-fault,plan-write-gate,recovery-test-support,test-support,unchecked-open absent"
  [group:support]="recovery-test-support,test-support,unchecked-open $runtime_all"
  [runtime]="goal-usage-test-support,plan-write-gate,recovery-test-support,test-support,unchecked-open none"
  [runtime+recovery]="goal-usage-test-support,plan-write-gate,recovery-test-support,test-support,unchecked-open recovery-test-support"
  # Normal and build dependencies of every member, for every target: what a
  # product build can reach.
  [production]="none none"
)

# The feature set of a crate in `cargo tree --format '{p}|{f}'` output; more
# than one set (host and target builds differ) is joined with `+`.
feature_sets() { # <crate> <tree output>
  local sets
  sets=$(awk -F'|' -v crate="$1" '
    { split($1, name, " "); if (name[1] != crate) next; f = $2; sub(/ \(\*\)$/, "", f); print (f == "" ? "none" : f) }
  ' <<< "$2" | LC_ALL=C sort -u | paste -sd+ -)
  echo "${sets:-absent}"
}

fails=0
checked=0
check() { # <invocation> <target> <cargo tree arguments...>
  local name=$1 target=$2 tree crate want got want_storage want_runtime
  shift 2
  [[ "$selected" == "  " || "$selected" == *" $name "* ]] || return 0
  checked=$((checked + 1))
  if [[ -z "${expected[$name]:-}" ]]; then
    echo "check-build-variants: no baseline for $name; add its row to the table in $0" >&2
    fails=$((fails + 1))
    return
  fi
  read -r want_storage want_runtime <<< "${expected[$name]}"
  # CI sets CARGO_TERM_COLOR=always, which would wrap the `(*)` in escape codes.
  tree=$(cargo tree --color never --locked --target "$target" --prefix none --format '{p}|{f}' "$@")
  for crate in storage runtime; do
    want=$want_storage
    [[ "$crate" == storage ]] || want=$want_runtime
    got=$(feature_sets "$crate" "$tree")
    if [[ "$got" != "$want" ]]; then
      {
        echo "check-build-variants: $name: features of $crate changed"
        echo "  expected: $want"
        echo "  resolved: $got"
        echo "  find the requester: cargo tree -e features -i $crate --locked --target $target $*"
      } >&2
      fails=$((fails + 1))
    fi
  done
}

check workspace "$linux" --workspace

# The groups CI builds and tests, read from their definition.
group_names=$(jq -r '.groups | keys[]' "$groups_file")
for group in $group_names; do
  selection=$(jq -r --arg g "$group" \
    '.groups[$g] | (.packages[] | "-p \(.)"), "--features \(.features // [] | join(","))"' "$groups_file")
  # shellcheck disable=SC2086 # package and feature names hold no spaces
  check "group:$group" "$linux" $selection
done
for name in "${!expected[@]}"; do
  [[ "$name" != group:* ]] || grep -qxF -- "${name#group:}" <<< "$group_names" || {
    echo "check-build-variants: the baseline names a group that $groups_file lacks: ${name#group:}" >&2
    fails=$((fails + 1))
  }
done

check runtime "$linux" -p runtime
check runtime+recovery "$linux" -p runtime --features recovery-test-support

check production all --workspace -e normal,build

if ((checked == 0)); then
  echo "check-build-variants: no invocation is named$selected" >&2
  exit 1
fi

if ((fails > 0)); then
  echo "check-build-variants: $fails failure(s)" >&2
  exit 1
fi
echo "check-build-variants: passed"
