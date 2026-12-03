#!/usr/bin/env bash
# Exercise the real lint and thiserror, then compare the same Cargo JSON with
# the ordinary baseline gate. No synthetic diagnostics or product edits.
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
gate="$root/scripts/dylint-baseline.sh"
lint=evorch_error_cause_stringified
work=$(mktemp -d "${TMPDIR:-/tmp}/dylint-error-cause.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/pkg" "$work/baselines"
cp lints/fixtures/error-cause/{Cargo.toml,errors.rs} Cargo.lock "$work/pkg/"

compile() {
  local variant=$1
  shift
  (cd "$work/pkg" && cargo dylint --path "$root/lints" -- --color=never --message-format=json "$@") \
    > "$work/$variant.json" 2> "$work/$variant.err"
}

baseline() {
  "$gate" "$1" --json "$work/$2.json" --root "$work/pkg" --baselines "$work/baselines" "${@:3}"
}

compile before || { cat "$work/before.err" >&2; exit 1; }
# Exact set: no warnings for #[source], #[from], the exception, Display-only
# types, logs, an existing String, a DTO, or an inherent to_string.
jq -ers --arg lint "$lint" '
  [.[] | select(.reason == "compiler-message" and ((.message.code.code // "") | startswith("evorch_")))
    | .message | select(.code.code == $lint) | .children[].message
    | select(startswith("evorch-item: ")) | ltrimstr("evorch-item: ")] | sort
  | . == ["capture","distinct_causes","dynamic","explicit","generic","method"]
' "$work/before.json" >/dev/null || {
  cat "$work/before.err" >&2
  jq -r 'select(.reason == "compiler-message") | .message.rendered' "$work/before.json" >&2
  exit 1
}
echo 'ok: typed stringification is detected; #[source], #[from] and the ERR-04 exception pass'
baseline bootstrap before --lint "$lint"
baseline compare before
compile warm || { cat "$work/warm.err" >&2; exit 1; }
jq -es 'any(.[]; .reason == "compiler-artifact" and .target.name == "evorch_error_cause_fixture" and .fresh)' \
  "$work/warm.json" >/dev/null
baseline compare warm

# Add another copy of a frozen construction within the same item.
sed -i '/^fn capture(err: io::Error) -> Upper {/a\    let _ = Upper::Named { reason: format!("bad input: {err:?}") };' "$work/pkg/errors.rs"
compile new || { cat "$work/new.err" >&2; exit 1; }
status=0
baseline compare new > "$work/new.out" 2>&1 || status=$?
if [[ "$status" != 1 ]] || ! grep -qE "^violation: $lint: .*in \`capture\`" "$work/new.out"; then
  cat "$work/new.out" >&2
  echo 'FAIL: the gate accepted the new stringified cause' >&2
  exit 1
fi
echo 'ok: the baseline gate rejected a new construction in an existing item'

if compile invalid --features invalid-suppression || ! jq -es '
  [.[] | select(.reason == "compiler-message" and .message.code.code == "evorch_unjustified_suppression")
    | .message] as $suppression
  | ($suppression | length) == 8
    and ([$suppression[].message | select(contains("has no reason"))] | length) == 1
    and ([$suppression[].message | select(contains("immediately before the constructor"))] | length) == 4
    and ([$suppression[].message | select(contains("requires both"))] | length) == 2
    and ([$suppression[].message | select(contains("inside `cfg_attr"))] | length) == 1
' "$work/invalid.json" >/dev/null; then
  cat "$work/invalid.err" >&2
  jq -r 'select(.reason == "compiler-message") | .message.rendered' "$work/invalid.json" >&2
  echo 'FAIL: a missing or invalid ERR-04/allow condition was accepted' >&2
  exit 1
fi
echo 'ok: reasonless or unguarded allow, missing/malformed marker, marker only, and expect are rejected'
