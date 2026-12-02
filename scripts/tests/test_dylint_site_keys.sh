#!/usr/bin/env bash
# The key of a site, end to end: the real lints run on a small package (lints/fixtures/site-keys) in
# five variants, and the baseline gate compares each with a baseline made from the first.
#
#   before     the sites that get frozen
#   inserted   only lines and statements added: the gate passes
#   changed    a wait moved to another loop / closure of its item, a loop replaced by one that
#              ends differently: the gate fails and names the items
#   boundary   what the key does not see, which is documented: the gate passes
#   prepended  a structure of the same name added before: the key changes, the gate fails
#
# Needs the dylint environment (scripts/check-dylint.sh site-keys sets it up). EVORCH_DYLINT_LINTS
# names another lints directory (used to see the test fail on an older library).
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
gate="$root/scripts/dylint-baseline.sh"
lints=${EVORCH_DYLINT_LINTS:-$root/lints}
fixture="$root/lints/fixtures/site-keys"
lint=evorch_std_thread_sleep

work=$(mktemp -d "${TMPDIR:-/tmp}/dylint-site-keys.XXXXXX")
trap 'rm -rf "$work"' EXIT
# All variants use one package identity. A private target also prevents a
# different checkout's same-named library/fixture from replaying its diagnostics.
export CARGO_TARGET_DIR="$work/target"
fails=0

fail() { echo "FAIL: $1" >&2; fails=$((fails + 1)); }

# run_variant <variant>: the lints over the package with this variant as its integration test,
# the cargo JSON in $work/<variant>.json. The package path is the same for every variant (only
# the repository-relative path is part of a key; it is tests/waits.rs).
run_variant() { # <variant>
  local v=$1 dir="$work/pkg"
  mkdir -p "$dir/src" "$dir/tests"
  cp "$fixture/Cargo.toml" "$dir/Cargo.toml"
  cp "$fixture/src/lib.rs" "$dir/src/lib.rs"
  cp "$fixture/variants/$v.rs" "$dir/tests/waits.rs"
  compile_variant "$v"
}

compile_variant() {
  local v=$1 dir="$work/pkg"
  (cd "$dir" && cargo dylint --path "$lints" -- --all-targets --message-format=json > "$work/$v.json" 2> "$work/$v.err") \
    || { fail "cargo dylint failed on $v"; sed 's/^/    /' "$work/$v.err" | tail -20 >&2; return 1; }
}

# compare <variant> <status>: the gate against the baseline of `before`; leaves the report in $work/<variant>.out.
compare() {
  local v=$1 want=$2 got=0
  "$gate" compare --json "$work/$v.json" --baselines "$work/baseline" --root "$work/pkg" > "$work/$v.out" 2>&1 || got=$?
  if [[ "$got" -ne "$want" ]]; then
    fail "$v: the gate exited $got, wanted $want"
    sed 's/^/    /' "$work/$v.out" >&2
    return 1
  fi
  echo "ok: $v: the gate exits $want"
}

expect_in() { # <variant> <text>: the report names it
  grep -qF -- "$2" "$work/$1.out" && echo "ok: $1: the report names $2" || fail "$1: the report does not name $2"
}
# Inspect only violation headers, not the baseline's notes of gone entries.
expect_violation() {
  grep '^violation:' "$work/$1.out" | grep -qF -- "in \`$2\`" \
    && echo "ok: $1: violation in $2" || fail "$1: no violation in $2"
}
expect_no_violation() {
  if grep '^violation:' "$work/$1.out" | grep -qF -- "in \`$2\`"; then
    fail "$1: unrelated violation in $2"
  else echo "ok: $1: no violation in $2"; fi
}

for v in before inserted changed boundary prepended; do run_variant "$v" || true; done
[[ "$fails" -eq 0 ]] || exit 1
jq -es 'any(.[]; .reason == "compiler-artifact" and (.target.kind | index("test")) and (.fresh | not))' "$work/before.json" >/dev/null \
  && echo "ok: cargo compiled the cold test target" || fail "the cold test target was already fresh"

mkdir "$work/baseline"
"$gate" bootstrap --json "$work/before.json" --baselines "$work/baseline" --lint "$lint" --root "$work/pkg" > "$work/bootstrap.out" 2>&1 \
  || { fail "the baseline of before was not made"; cat "$work/bootstrap.out" >&2; exit 1; }
frozen=$(grep -vc '^#' "$work/baseline/$lint.tsv")
[[ "$frozen" -eq 10 ]] && echo "ok: before freezes the 10 sites of its 10 items" || fail "before froze $frozen site groups, wanted 10"
if grep -v '^#' "$work/baseline/$lint.tsv" | grep -q "two_loops"; then
  grep -v '^#' "$work/baseline/$lint.tsv" | grep "two_loops" | grep -q "exits: break in if done(): then" \
    && echo "ok: the key of a loop names how it ends" || fail "the key of the loop in two_loops does not name its exit"
fi

compare before 0 || true
expect_in before "10 site group(s) found, all frozen; 0 shrinkable"

compare inserted 0 || true
expect_in inserted "10 site group(s) found, all frozen; 0 shrinkable"

compare changed 1 || true
for item in two_loops replaced_loop sibling_closures same_label_loops sibling_ifs sibling_arms; do expect_violation changed "$item"; done
for item in same_block rebuilt_closure rebuilt_loop prepend_target; do expect_no_violation changed "$item"; done
headers=$(grep -c '^violation:' "$work/changed.out" || true)
[[ "$headers" -eq 6 ]] || fail "changed: $headers violation groups, wanted exactly 6"

compare boundary 0 || true
expect_in boundary "10 site group(s) found, all frozen; 0 shrinkable"

compare prepended 1 || true
expect_violation prepended prepend_target
expect_in prepended "closure #2"
headers=$(grep -c '^violation:' "$work/prepended.out" || true)
[[ "$headers" -eq 1 ]] || fail "prepended: $headers violation groups, wanted exactly 1"

# Restore the first source, then leave it untouched for a genuine cargo replay.
run_variant before || true
cp "$work/before.json" "$work/before_cold.json"
compile_variant before || true
jq -es 'any(.[]; .reason == "compiler-artifact" and (.target.kind | index("test")) and .fresh)' "$work/before.json" >/dev/null \
  && echo "ok: cargo replays the unchanged test target" || fail "the warm test target was rebuilt"
keys() { jq -r 'select(.reason == "compiler-message") | .message | select((.code.code // "") | startswith("evorch_")) | [.children[] | select(.message | startswith("evorch-")) | .message] | join(" | ")' "$1" | LC_ALL=C sort -u; }
if [[ "$(keys "$work/before.json")" == "$(keys "$work/before_cold.json")" && -n "$(keys "$work/before.json")" ]]; then
  echo "ok: a second run writes the same keys"
else
  fail "a second run writes other keys"
  echo "--- cold keys" >&2
  keys "$work/before_cold.json" >&2
  echo "--- warm keys" >&2
  keys "$work/before.json" >&2
  echo "--- warm cargo stderr" >&2
  cat "$work/before.err" >&2
fi

du -sm "$work/target" | awk '{ print "site-key temporary target: " $1 " MiB (removed on exit)" }'
if [[ "$fails" -ne 0 ]]; then
  echo "$fails site-key test(s) failed" >&2
  exit 1
fi
echo "all site-key tests passed"
