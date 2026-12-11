#!/usr/bin/env bash
# Fixture tests for the shared dev shell cache of
# .agents/skills/sandbox-build/scripts/with-dev-env.sh. A throwaway git
# repository and a fake `nix` stand in for the flake, so nothing is built.
set -euo pipefail

script=$(cd "$(dirname "$0")/../.." && pwd)/.agents/skills/sandbox-build/scripts/with-dev-env.sh
work=$(mktemp -d)
trap 'chmod -R u+w "$work" 2> /dev/null || true; rm -rf "$work"' EXIT
failures=0

fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

repo="$work/repo"
mkdir -p "$repo" "$work/bin" "$work/tmp"
git -C "$repo" init -q
echo 'flake' > "$repo/flake.nix"
echo 'lock' > "$repo/flake.lock"
echo 'toolchain' > "$repo/rust-toolchain.toml"
key=$(cat "$repo/flake.nix" "$repo/flake.lock" "$repo/rust-toolchain.toml" | sha256sum | cut -c1-16)

# Fake nix: records every call, fails when FAKE_NIX_FAIL is set, and otherwise
# prints an environment that exports LIBCLANG_PATH=/generated.
cat > "$work/bin/nix" << 'EOF'
#!/usr/bin/env bash
echo "$*" >> "$FAKE_NIX_LOG"
if [[ -n "${FAKE_NIX_FAIL:-}" ]]; then
  exit 7
fi
echo 'export LIBCLANG_PATH=/generated'
EOF
chmod +x "$work/bin/nix"

run() {
  # run <shared-dir> <args...>; stdout is the command output, stderr is kept.
  local shared=$1
  shift
  (cd "$repo" && PATH="$work/bin:$PATH" TMPDIR="$work/tmp" FAKE_NIX_LOG="$work/nix.log" \
    EVORCH_DEVENV_SHARED_DIR="$shared" EVORCH_PROCESS_GUARD_BUNDLE=/fixture EVORCH_BUILD_NICE=0 \
    "$script" "$@" 2> "$work/stderr")
}

reset() {
  : > "$work/nix.log"
  rm -f "$work/tmp"/*
}

# 1. A shared cache with the same key is used without calling nix, even when
#    no nix is found at all.
reset
mkdir -p "$work/shared"
echo 'export LIBCLANG_PATH=/shared' > "$work/shared/$key.sh"
out=$(run "$work/shared" printenv LIBCLANG_PATH) || fail "shared hit exited non-zero"
[[ "$out" == "/shared" ]] || fail "shared hit used '$out'"
[[ ! -s "$work/nix.log" ]] || fail "shared hit called nix: $(cat "$work/nix.log")"
(cd "$repo" && PATH="$(dirname "$(command -v git)"):$(dirname "$(command -v sha256sum)"):$(dirname "$(command -v bash)")" TMPDIR="$work/tmp" \
  EVORCH_DEVENV_SHARED_DIR="$work/shared" EVORCH_PROCESS_GUARD_BUNDLE=/fixture EVORCH_BUILD_NICE=0 \
  "$script" "$(command -v printenv)" LIBCLANG_PATH > "$work/out2" 2> "$work/stderr2") ||
  fail "shared hit without nix on PATH exited non-zero: $(cat "$work/stderr2")"
[[ "$(cat "$work/out2")" == "/shared" ]] || fail "shared hit without nix: '$(cat "$work/out2")'"

# 2. A different key falls back to the local generation.
reset
mkdir -p "$work/other"
echo 'export LIBCLANG_PATH=/other' > "$work/other/0000000000000000.sh"
out=$(run "$work/other" printenv LIBCLANG_PATH) || fail "key mismatch exited non-zero"
[[ "$out" == "/generated" ]] || fail "key mismatch used '$out'"
grep -q 'print-dev-env --offline' "$work/nix.log" || fail "key mismatch did not run print-dev-env --offline"
[[ ! -s "$work/stderr" ]] || fail "key mismatch wrote to stderr: $(cat "$work/stderr")"

# 3. No shared directory at all (the local case) behaves the same way.
reset
out=$(run "$work/does-not-exist/devenv" printenv LIBCLANG_PATH) || fail "local case exited non-zero"
[[ "$out" == "/generated" ]] || fail "local case used '$out'"
[[ ! -e "$work/does-not-exist" ]] || fail "local case created the shared directory"
[[ ! -s "$work/stderr" ]] || fail "local case wrote to stderr: $(cat "$work/stderr")"

# 4. A failed generation keeps nix's exit code and leaves no partial cache. The
#    hint appears only when the shared directory's parent exists (the pod).
reset
rc=0
FAKE_NIX_FAIL=1 run "$work/does-not-exist/devenv" printenv LIBCLANG_PATH > /dev/null || rc=$?
[[ $rc -eq 7 ]] || fail "failed generation exited $rc, expected 7"
[[ -z "$(ls "$work/tmp")" ]] || fail "failed generation left $(ls "$work/tmp")"
grep -q -- '--publish' "$work/stderr" && fail "hint printed without a shared directory parent"
mkdir -p "$work/pod/nix-var-evorch"
rc=0
FAKE_NIX_FAIL=1 run "$work/pod/nix-var-evorch/devenv" printenv LIBCLANG_PATH > /dev/null || rc=$?
[[ $rc -eq 7 ]] || fail "failed generation in pod layout exited $rc"
grep -q -- "with-dev-env.sh --publish" "$work/stderr" || fail "pod layout printed no --publish hint"

# 5. --publish into an unwritable location fails explicitly and writes nothing.
reset
rc=0
run /dev/null/devenv --publish > /dev/null || rc=$?
[[ $rc -eq 1 ]] || fail "publish to a non-directory exited $rc"
grep -q 'cannot write' "$work/stderr" || fail "publish failure was silent: $(cat "$work/stderr")"
mkdir -p "$work/ro"
chmod 555 "$work/ro"
rc=0
run "$work/ro" --publish > /dev/null || rc=$?
if [[ "$(id -u)" != 0 ]]; then
  [[ $rc -eq 1 ]] || fail "publish to a read-only directory exited $rc"
  [[ -z "$(ls "$work/ro")" ]] || fail "read-only publish left $(ls "$work/ro")"
fi
[[ ! -s "$work/nix.log" ]] || fail "unwritable publish still called nix"

# 6. --publish writes <key>.sh atomically, registers the profile root, and the
#    result is then used by a normal run.
reset
rc=0
run "$work/pub" --publish || rc=$?
[[ $rc -eq 0 ]] || fail "publish exited $rc: $(cat "$work/stderr")"
[[ "$(cat "$work/pub/$key.sh")" == "export LIBCLANG_PATH=/generated" ]] || fail "published content differs"
compgen -G "$work/pub/*.tmp*" > /dev/null && fail "publish left a temporary file"
grep -q -- "print-dev-env --profile $work/pub/$key.profile" "$work/nix.log" || fail "publish did not register the profile root"
grep -q -- '--offline' "$work/nix.log" && fail "publish ran offline"
: > "$work/nix.log"
out=$(run "$work/pub" printenv LIBCLANG_PATH) || fail "run after publish exited non-zero"
[[ "$out" == "/generated" ]] || fail "run after publish used '$out'"
[[ ! -s "$work/nix.log" ]] || fail "run after publish called nix"

# 7. A failed publish leaves neither the script nor a temporary file.
reset
rm -rf "$work/pub2"
rc=0
FAKE_NIX_FAIL=1 run "$work/pub2" --publish > /dev/null || rc=$?
[[ $rc -eq 7 ]] || fail "failed publish exited $rc, expected 7"
[[ -z "$(ls "$work/pub2")" ]] || fail "failed publish left $(ls "$work/pub2")"

# 8. --publish takes no command.
rc=0
run "$work/pub" --publish true > /dev/null || rc=$?
[[ $rc -eq 2 ]] || fail "publish with a command exited $rc, expected 2"

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
