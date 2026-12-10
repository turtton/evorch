#!/usr/bin/env bash
# Tests for scripts/dylint-baseline.sh, the baseline gate of the dylint lints.
# No compiler is involved: the runs are hand-written cargo JSON messages. They
# are the required cases of docs/dev/dylint.md, "Baseline": what the gate must let
# through and, as important, every way a changed run must still fail.
set -euo pipefail
cd "$(dirname "$0")/../.."
gate="$PWD/scripts/dylint-baseline.sh"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root="$work/repo"
mkdir -p "$root"

L=evorch_std_thread_sleep
fails=0

# diag <lint> <path> <item> <site> <line>: one diagnostic as cargo prints it.
diag() {
  jq -nc --arg lint "$1" --arg path "$2" --arg item "$3" --arg site "$4" --argjson line "$5" '
    {reason: "compiler-message", package_id: "path+file:///repo/crates/a#a@0.1.0",
     message: {message: "a message that may be reworded", code: {code: $lint}, level: "warning",
       spans: [{file_name: $path, line_start: $line, column_start: 5, is_primary: true}],
       children: [{message: ("evorch-item: " + $item)}, {message: ("evorch-site: " + $site)}]}}'
}
finished() { echo '{"reason":"build-finished","success":true}'; }
# artifact <package id> <name> <kind> <source file>: a unit cargo built.
artifact() { jq -nc --arg id "$1" --arg t "$2" --arg k "$3" --arg src "$4" --arg root "$root" '{reason: "compiler-artifact", package_id: $id, target: {name: $t, kind: ($k | split(",")), src_path: ($root + "/" + $src)}}'; }

# run <name> <baseline-lines...>: a baseline dir whose one file has these lines.
mkbase() {
  local dir=$1
  shift
  rm -rf "$dir"
  mkdir -p "$dir"
  { echo "# test"; printf '%s\n' "$@"; } | sed 's/ TAB /\t/g' > "$dir/$L.tsv"
}

# expect <name> <status> <command...>
expect() {
  local name=$1 want=$2 got=0
  shift 2
  "$@" > "$work/out" 2>&1 || got=$?
  if [[ "$got" -ne "$want" ]]; then
    echo "FAIL: $name (exit $got, wanted $want)" >&2
    sed 's/^/    /' "$work/out" >&2
    fails=$((fails + 1))
  else
    echo "ok: $name"
  fi
}
cmp_run() { "$gate" compare --json "$1" --baselines "$2" --root "$root" "${@:3}"; }

P=crates/a/src/lib.rs
SLEEP='stmt: std::thread::sleep(ms(1))'
OTHER='stmt: std::thread::sleep(ms(2))'

base="$work/base"
mkbase "$base" "$L TAB $P TAB tests::one TAB $SLEEP TAB 1" "$L TAB $P TAB tests::two TAB $SLEEP TAB 1"

{ diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::two "$SLEEP" 20; finished; } > "$work/existing.json"
expect "the frozen sites alone pass" 0 cmp_run "$work/existing.json" "$base"

# Inserting lines moves every site; the key has no line number.
{ diag $L $P tests::one "$SLEEP" 110; diag $L $P tests::two "$SLEEP" 120; finished; } > "$work/moved.json"
expect "inserting lines above the sites passes" 0 cmp_run "$work/moved.json" "$base"

# A rewording of the message is not part of the key either.
sed 's/may be reworded/was reworded/' "$work/existing.json" > "$work/reworded.json"
expect "a reworded message passes" 0 cmp_run "$work/reworded.json" "$base"

# The same wait moved to the other branch of the function: the key names the
# branch, so it is another site (lints/ui/std_thread_sleep_structure.stderr shows
# the key the lint writes for each branch, arm, loop and closure).
THEN='stmt: sleep(ms(1)) [in if flag: then]'
ELSE='stmt: sleep(ms(1)) [in if flag: else]'
branchbase="$work/branchbase"
mkbase "$branchbase" "$L TAB $P TAB tests::one TAB $THEN TAB 1"
{ diag $L $P tests::one "$THEN" 10; finished; } > "$work/then.json"
expect "the frozen branch alone passes" 0 cmp_run "$work/then.json" "$branchbase"
{ diag $L $P tests::one "$THEN" 40; finished; } > "$work/then-moved.json"
expect "inserting lines above the branch passes" 0 cmp_run "$work/then-moved.json" "$branchbase"
{ diag $L $P tests::one "$ELSE" 12; finished; } > "$work/else.json"
expect "the same wait moved to the other branch fails" 1 cmp_run "$work/else.json" "$branchbase"
grep -q 'if flag: else' "$work/out" || { echo "FAIL: the new branch is not named in the report" >&2; fails=$((fails + 1)); }
{ diag $L $P tests::one "$THEN" 10; diag $L $P tests::one "$ELSE" 12; finished; } > "$work/both.json"
expect "the same wait added to the other branch fails" 1 cmp_run "$work/both.json" "$branchbase"

# One site fixed and another added in the same file: a per-file count would pass.
{ diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::three "$SLEEP" 30; finished; } > "$work/swap.json"
expect "one site removed and a different one added in the same file fails" 1 cmp_run "$work/swap.json" "$base"
grep -q 'tests::three' "$work/out" || { echo "FAIL: the new site is not named in the report" >&2; fails=$((fails + 1)); }

# The same call copied within an item: same key, one more.
{ diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::one "$SLEEP" 11; diag $L $P tests::two "$SLEEP" 20; finished; } > "$work/dup.json"
expect "the same call duplicated in an item fails" 1 cmp_run "$work/dup.json" "$base"

# A different call in a frozen item is a new site.
{ diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::one "$OTHER" 12; diag $L $P tests::two "$SLEEP" 20; finished; } > "$work/other.json"
expect "another call in a frozen item fails" 1 cmp_run "$work/other.json" "$base"

# A frozen site that moved to another file is new at the new path.
{ diag $L crates/b/src/lib.rs tests::one "$SLEEP" 10; diag $L $P tests::two "$SLEEP" 20; finished; } > "$work/moved-file.json"
expect "a site moved to another file fails" 1 cmp_run "$work/moved-file.json" "$base"

# The same source site seen by several targets (or replayed from cargo's
# cache) is one site.
{ diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::one "$SLEEP" 10; diag $L $P tests::two "$SLEEP" 20; diag $L $P tests::two "$SLEEP" 20; finished; } > "$work/twice.json"
expect "one site reported by two targets passes" 0 cmp_run "$work/twice.json" "$base"

# Cold and warm runs differ only in the order and repetition of the messages.
{ finished; diag $L $P tests::two "$SLEEP" 20; diag $L $P tests::one "$SLEEP" 10; } > "$work/reordered.json"
cmp_run "$work/existing.json" "$base" > "$work/cold.out" 2>&1 || true
cmp_run "$work/twice.json" "$base" > "$work/warm.out" 2>&1 || true
if ! cmp -s "$work/cold.out" "$work/warm.out"; then
  echo "FAIL: the cold and the warm run are reported differently" >&2
  fails=$((fails + 1))
else
  echo "ok: the cold and the warm run give the same result"
fi
expect "the same messages in another order pass" 0 cmp_run "$work/reordered.json" "$base"

# Fix a site, shrink, bring it back.
{ diag $L $P tests::one "$SLEEP" 10; finished; } > "$work/fixed.json"
expect "a fixed site passes and is listed as shrinkable" 0 cmp_run "$work/fixed.json" "$base"
grep -q 'tests::two' "$work/out" || { echo "FAIL: the resolved site is not listed" >&2; fails=$((fails + 1)); }
expect "shrinking after the fix" 0 "$gate" shrink --json "$work/fixed.json" --baselines "$base" --root "$root"
if grep -q 'tests::two' "$base/$L.tsv" || ! grep -q 'tests::one' "$base/$L.tsv"; then
  echo "FAIL: shrink did not drop exactly the resolved entry" >&2
  fails=$((fails + 1))
fi
expect "the site that was fixed and comes back fails" 1 cmp_run "$work/existing.json" "$base"

# Shrinking never adds or raises.
mkbase "$base" "$L TAB $P TAB tests::one TAB $SLEEP TAB 1"
expect "shrink refuses a run with a new site" 2 "$gate" shrink --json "$work/swap.json" --baselines "$base" --root "$root"
grep -q 'tests::three' "$base/$L.tsv" && { echo "FAIL: shrink added a site" >&2; fails=$((fails + 1)); }

# No baseline: everything is new.
mkdir -p "$work/empty"
expect "an empty baseline directory freezes nothing" 1 cmp_run "$work/existing.json" "$work/empty"
{ finished; } > "$work/clean.json"
expect "a complete run with no site passes" 0 cmp_run "$work/clean.json" "$work/empty"

# The unjustified suppression is never frozen.
mkbase "$base" "$L TAB $P TAB tests::one TAB $SLEEP TAB 1"
{ diag $L $P tests::one "$SLEEP" 10; diag evorch_unjustified_suppression $P tests::one "x" 11; finished; } > "$work/unjust.json"
expect "an unjustified suppression fails" 1 cmp_run "$work/unjust.json" "$base"
mkbase "$work/base-unjust" "evorch_unjustified_suppression TAB $P TAB tests::one TAB $SLEEP TAB 1"
expect "a baseline may not freeze an unjustified suppression" 2 cmp_run "$work/unjust.json" "$work/base-unjust"

# A run that did not complete is never "no violations".
{ diag $L $P tests::one "$SLEEP" 10; } > "$work/unfinished.json"
expect "a run without build-finished fails" 1 cmp_run "$work/unfinished.json" "$base"
{ echo '{"reason":"build-finished","success":false}'; } > "$work/failed.json"
expect "a failed build fails" 1 cmp_run "$work/failed.json" "$work/empty"
{ finished; echo '{"reason":"compiler-mess'; } > "$work/garbled.json"
expect "a truncated message stream fails" 1 cmp_run "$work/garbled.json" "$work/empty"

# A diagnostic that does not name its site cannot be keyed.
{ jq -nc '{reason: "compiler-message", package_id: "p", message: {message: "m", code: {code: "evorch_std_thread_sleep"}, level: "warning", spans: [{file_name: "crates/a/src/lib.rs", line_start: 1, column_start: 1, is_primary: true}], children: []}}'; finished; } > "$work/nosite.json"
expect "a diagnostic without item and site notes fails" 1 cmp_run "$work/nosite.json" "$work/empty"

# Every target must be reported, or a part of the workspace was never checked.
A=path+file:///repo/crates/a#a@0.1.0
printf '%s\t%s\t%s\t%s\n' "$A" a lib crates/a/src/lib.rs "$A" a_test test crates/a/tests/a_test.rs > "$work/targets"
{ artifact "$A" a lib crates/a/src/lib.rs; finished; } > "$work/one-target.json"
expect "a target the run never reported fails" 1 cmp_run "$work/one-target.json" "$work/empty" --targets "$work/targets"
{ artifact "$A" a lib crates/a/src/lib.rs; artifact "$A" a_test test crates/a/tests/a_test.rs; finished; } > "$work/all-targets.json"
expect "every target reported passes" 0 cmp_run "$work/all-targets.json" "$work/empty" --targets "$work/targets"

# A lib and an integration test of the same name are two targets: the lib being
# reported does not stand for the test that needs a feature the run did not enable.
printf '%s\t%s\t%s\t%s\n' "$A" a lib crates/a/src/lib.rs "$A" a test crates/a/tests/a.rs > "$work/same-name-targets"
{ artifact "$A" a lib crates/a/src/lib.rs; finished; } > "$work/lib-only.json"
expect "a lib reported for a same-named test that was not fails" 1 cmp_run "$work/lib-only.json" "$work/empty" --targets "$work/same-name-targets"
grep -q 'crates/a/tests/a.rs' "$work/out" || { echo "FAIL: the missing test is not named in the report" >&2; fails=$((fails + 1)); }
{ artifact "$A" a lib crates/a/src/lib.rs; artifact "$A" a test crates/a/tests/a.rs; finished; } > "$work/lib-and-test.json"
expect "a lib and a same-named test both reported pass" 0 cmp_run "$work/lib-and-test.json" "$work/empty" --targets "$work/same-name-targets"

# The same name and kind from another source file (a second [[test]] of one name
# cannot exist, but a moved or replaced file is another target).
printf '%s\t%s\t%s\t%s\n' "$A" a test crates/a/src/other_test.rs > "$work/moved-target"
{ artifact "$A" a test crates/a/tests/a.rs; finished; } > "$work/old-source.json"
expect "a target reported from another source file fails" 1 cmp_run "$work/old-source.json" "$work/empty" --targets "$work/moved-target"

# Bootstrap creates a baseline once, and only from the lint named.
rm -rf "$work/new" && mkdir "$work/new"
expect "bootstrap writes a baseline" 0 "$gate" bootstrap --json "$work/existing.json" --baselines "$work/new" --lint $L --root "$root"
expect "the bootstrapped baseline accepts its own run" 0 cmp_run "$work/existing.json" "$work/new"
expect "bootstrap does not overwrite" 2 "$gate" bootstrap --json "$work/existing.json" --baselines "$work/new" --lint $L --root "$root"
expect "bootstrap does not freeze an unjustified suppression" 2 "$gate" bootstrap --json "$work/existing.json" --baselines "$work/new" --lint evorch_unjustified_suppression --root "$root"

# Absolute paths in a run (a crate outside the repository) are not keyed.
{ diag $L /elsewhere/src/lib.rs tests::one "$SLEEP" 10; finished; } > "$work/abs.json"
expect "a diagnostic outside the repository fails" 1 cmp_run "$work/abs.json" "$work/empty"
# ...and the repository's own absolute paths are made relative.
{ diag $L "$root/$P" tests::one "$SLEEP" 10; diag $L "$root/$P" tests::two "$SLEEP" 20; finished; } > "$work/rooted.json"
mkbase "$base" "$L TAB $P TAB tests::one TAB $SLEEP TAB 1" "$L TAB $P TAB tests::two TAB $SLEEP TAB 1"
expect "an absolute path under the root is made relative" 0 cmp_run "$work/rooted.json" "$base"

if [[ "$fails" -ne 0 ]]; then
  echo "$fails dylint-baseline test(s) failed" >&2
  exit 1
fi
echo "all dylint-baseline tests passed"
