#!/usr/bin/env bash
# Compile the actual Tokio proc macro and timer APIs, compare the diagnostics
# without a baseline (UI), then send the same Cargo JSON through the real gate.
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
fixture="$root/lints/fixtures/tokio-test-policy"
gate="$root/scripts/dylint-baseline.sh"
sleep_lint=evorch_tokio_real_time_sleep
timeout_lint=evorch_tokio_fixed_completion_timeout
work=$(mktemp -d "${TMPDIR:-/tmp}/dylint-tokio-policy.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/pkg" "$work/baselines"
cp "$fixture/"{Cargo.toml,waits.rs} "$work/pkg/"
# Keep the existing versions; Cargo removes unused packages and inserts the
# fixture package in this temporary copy. No dependency or lockfile is added
# to the product or lint workspaces.
cp Cargo.lock "$work/pkg/"

compile() {
  (cd "$work/pkg" && cargo dylint --path "$root/lints" -- --all-targets --color=never --message-format=json) \
    > "$work/$1.json" 2> "$work/$1.err" || { cat "$work/$1.err" >&2; return 1; }
}

compile before
jq -rs '[.[] | select(.reason == "compiler-message") | .message
  | select((.code.code // "") | startswith("evorch_")) | .rendered] | join("") | sub("\n+$"; "")' \
  "$work/before.json" > "$work/waits.stderr"
if [[ "${1:-}" == --bless ]]; then
  cp "$work/waits.stderr" "$fixture/waits.stderr"
  exit 0
fi
diff -u "$fixture/waits.stderr" "$work/waits.stderr"
echo "ok: Tokio UI matches (including virtual clocks and the reasoned exception)"

baseline() {
  "$gate" "$1" --json "$work/$2.json" --root "$work/pkg" --baselines "$work/baselines" "${@:3}"
}
baseline bootstrap before --lint "$sleep_lint"
baseline bootstrap before --lint "$timeout_lint"
baseline compare before
compile warm
jq -es 'any(.[]; .reason == "compiler-artifact" and .target.name == "runtime" and .fresh)' "$work/warm.json" >/dev/null
baseline compare warm

# Identical calls in the same items must not be hidden by the frozen entries.
sed -i '/^async fn fixed_wait() {/a\    nap(ONE).await;' "$work/pkg/waits.rs"
sed -i '/^async fn fixed_completion_wait() {/a\    timeout(ONE, task()).await.expect("task must finish").unwrap();' "$work/pkg/waits.rs"
compile new
status=0
baseline compare new > "$work/new.out" 2>&1 || status=$?
if [[ "$status" -ne 1 ]] \
  || ! grep -qF "violation: $sleep_lint: 2 site(s) in waits.rs, in \`fixed_wait\`, but the baseline freezes 1:" "$work/new.out" \
  || ! grep -qF "violation: $timeout_lint: 2 site(s) in waits.rs, in \`fixed_completion_wait\`, but the baseline freezes 1:" "$work/new.out"; then
  cat "$work/new.out" >&2
  echo "FAIL: the new Tokio wait did not exceed its frozen site count" >&2
  exit 1
fi
echo "ok: the baseline gate rejected both new Tokio waits in existing items"

sed -i '/^async fn local_fixed_duration() {/i #[cfg_attr(dylint_lib = "evorch_lints", allow(evorch_tokio_fixed_completion_timeout))]' "$work/pkg/waits.rs"
if compile no_reason > "$work/no_reason.out" 2>&1 \
  || ! jq -es 'any(.[]; .reason == "compiler-message" and .message.code.code == "evorch_unjustified_suppression")' \
    "$work/no_reason.json" >/dev/null; then
  cat "$work/no_reason.out" >&2
  echo "FAIL: the Tokio timeout lint accepted a reasonless exception" >&2
  exit 1
fi
echo "ok: the Tokio timeout lint rejected a reasonless exception"
