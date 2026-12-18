#!/usr/bin/env bash
# Tests of the pre-push job (H1-H3): scripts/pre-push-clippy.sh skips the workspace clippy
# only when every pushed ref is a tag, and lefthook.yml feeds it the stdin of the hook.
# A fake `cargo` on PATH; no real cargo.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.." || exit 1
root=$PWD
# Nothing below may run (let alone write or delete) when the temporary directory cannot
# be made: an empty $work would turn the paths into /bin/cargo and the real cargo.
work=$(mktemp -d "${TMPDIR:-/tmp}/test-release-ops-prepush.XXXXXXXX") || exit 1
[[ -n $work && -d $work ]] || exit 1
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/bin" || exit 1
cat >"$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
echo "cargo $*" >>"$CARGO_LOG"
exit "${FAKE_CARGO_RC:-0}"
EOF
chmod +x "$work/bin/cargo" || exit 1
export PATH=$work/bin:$PATH CARGO_LOG=$work/cargo.log
fails=0
fail() {
  echo "FAIL: $*" >&2
  fails=$((fails + 1))
}
Z=0000000000000000000000000000000000000000
A=1111111111111111111111111111111111111111
CLIPPY='cargo clippy --workspace --all-targets -- -D warnings'

# run <stdin text> -> rc; the cargo calls are in $calls
run() {
  : >"$CARGO_LOG"
  printf '%s' "$1" | "$root/scripts/pre-push-clippy.sh" >/dev/null 2>&1
  rc=$?
  calls=$(<"$CARGO_LOG")
}
skips() {
  run "$2"
  [[ $rc == 0 && -z $calls ]] || fail "$1: expected a skip with 0, got rc=$rc calls=[$calls]"
}
lints() {
  run "$2"
  [[ $rc == "${3:-0}" && $calls == "$CLIPPY" ]] || fail "$1: expected clippy with rc ${3:-0}, got rc=$rc calls=[$calls]"
}

# H1: tags only
skips 'H1 create a tag' "refs/tags/run/x $A refs/tags/run/x $Z
"
skips 'H1 delete a tag' "(delete) $Z refs/tags/run/x $A
"
skips 'H1 several tags' "refs/tags/a $A refs/tags/a $Z
refs/tags/b $A refs/tags/b $Z
"
skips 'H1 the last line without a newline' "refs/tags/a $A refs/tags/a $Z"

# H2: anything else runs the same clippy; its failure is the hook's failure
lints 'H2 a branch push' "refs/heads/x $A refs/heads/x $Z
"
lints 'H2 a tag with a branch' "refs/tags/a $A refs/tags/a $Z
refs/heads/x $A refs/heads/x $Z
"
lints 'H2 the branch first, then a tag' "refs/heads/x $A refs/heads/x $Z
refs/tags/a $A refs/tags/a $Z
"
lints 'H2 empty stdin (up to date)' ''
lints 'H2 a blank line' '
'
lints 'H2 the remote ref decides, not the local one' "refs/tags/a $A refs/heads/y $Z
"
lints 'H2 a name that only starts like tags' "refs/tagsx/a $A refs/tagsx/a $Z
"
FAKE_CARGO_RC=101 run "refs/heads/x $A refs/heads/x $Z
"
[[ $rc == 101 && $calls == "$CLIPPY" ]] || fail "H2 clippy failure: rc=$rc calls=[$calls]"
FAKE_CARGO_RC=101 run "refs/tags/a $A refs/tags/a $Z
"
[[ $rc == 0 && -z $calls ]] || fail "H2 a tag push must not fail on clippy: rc=$rc calls=[$calls]"

# H3: lefthook.yml runs the wrapper with the stdin of the hook
block=$(awk '/^pre-push:/ { f = 1; next } /^[^[:space:]]/ { f = 0 } f' lefthook.yml)
grep -qE '^[[:space:]]+use_stdin: true$' <<<"$block" || fail 'H3 the pre-push job has no use_stdin: true'
grep -qE '^[[:space:]]+run: scripts/pre-push-clippy\.sh$' <<<"$block" || fail 'H3 the pre-push job does not run the wrapper'
if grep -q 'cargo clippy' <<<"$block"; then fail 'H3 clippy is still called directly by the hook'; fi
[[ -x scripts/pre-push-clippy.sh ]] || fail 'H3 the wrapper is not executable'

if ((fails > 0)); then
  echo "$fails check(s) failed" >&2
  exit 1
fi
echo "ok: $(basename "$0")"
