#!/usr/bin/env bash
# The shutdown signal mask (ADR 0054, gap 2; owner decision 3).
#
# The core blocks SIGINT and SIGTERM on its only thread at entry, and every
# later thread inherits that mask. Linux can read every thread's mask before an
# exec; macOS cannot, so the guarantee rests on no code unblocking them. This
# check does not parse Rust. It matches raw lines of product sources under
# crates/ (test trees excluded) and refuses every line that can change a signal
# mask unless it is listed with its reason in scripts/signal-mask-allowlist.txt
# as `path<TAB>exact trimmed line`. Unlisted, a line passes only when it holds
# one recognised `pthread_sigmask`/`sigprocmask` call that only blocks
# (`SIG_BLOCK` and two plain arguments) or only reads (a null new set, then
# `&mut name`), and nothing else on it matches. A form it does not recognise
# is refused, never skipped. A listed line that no longer exists is refused
# too, so the list stays exact.
#
# Only a whole line that starts with `//` is exempt. It catches accidental and
# ordinary changes, not deliberate evasion (a macro or a raw syscall).
set -euo pipefail
root=${1:-$(cd "$(dirname "$0")/.." && pwd)}
cd "$root"
allowlist=scripts/signal-mask-allowlist.txt

pattern='SIG_UNBLOCK|SIG_SETMASK|sigprocmask|pthread_sigmask|sigsuspend|sigrelse|pselect|SETSIGMASK|setsigmask|thread_unblock|thread_set_mask|thread_swap_mask|SigmaskHow'

call='(^|[^A-Za-z0-9_])(libc::)?(pthread_sigmask|sigprocmask)\('
arg='[[:space:]]*(&(mut[[:space:]]+)?)?[A-Za-z_][A-Za-z0-9_:.]*(\(\))?[[:space:]]*'
null='[[:space:]]*(std::)?(ptr::)?null(_mut)?\(\)[[:space:]]*'
blocks="${call}[[:space:]]*(libc::)?SIG_BLOCK[[:space:]]*,${arg},${arg}\)"
reads="${call}[[:space:]]*[A-Za-z0-9_:]+[[:space:]]*,${null},[[:space:]]*&mut[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]*\)"

found=$(mktemp "${TMPDIR:-/tmp}/signal-mask.XXXXXX")
trap 'rm -f "$found"' EXIT
{ grep -rnE --include='*.rs' -e "$pattern" crates 2>/dev/null || true; } | awk '
  {
    file = $0; sub(/:.*/, "", file)
    if (file ~ /\/(tests|harness|benches|examples)\// || file ~ /\/shared-test-support\//) next
    text = $0; sub(/^[^:]*:[0-9]+:/, "", text)
    sub(/^[[:space:]]+/, "", text); sub(/[[:space:]]+$/, "", text)
    if (text ~ /^\/\//) next
    print file "\t" text
  }' > "$found"

violations=()
while IFS=$'\t' read -r file text; do
  [[ -n $file ]] || continue
  for form in "$blocks" "$reads"; do
    if [[ $text =~ $form ]]; then
      rest=${text/"${BASH_REMATCH[0]}"/}
      [[ $rest =~ $pattern ]] || continue 2
    fi
  done
  if ! grep -qxF "$file"$'\t'"$text" "$allowlist"; then
    violations+=("VIOLATION: a signal mask change outside the allowlist: $file: $text")
  fi
done < "$found"

while IFS= read -r entry; do
  [[ -z $entry || $entry == \#* ]] && continue
  if ! grep -qxF "$entry" "$found"; then
    violations+=("VIOLATION: stale allowlist entry (no such line): ${entry/$'\t'/: }")
  fi
done < "$allowlist"

if ((${#violations[@]})); then printf '%s\n' "${violations[@]}"; exit 1; fi
echo 'Signal mask boundaries passed'
