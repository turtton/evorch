#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
repo=$PWD
gate="$repo/scripts/check-signal-mask.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/signal-mask-check.XXXXXX")
trap 'rm -rf "$work"' EXIT
src="$work/crates/core/src"
list="$work/scripts/signal-mask-allowlist.txt"

reset() {
  rm -rf "$work/crates" "$work/scripts"
  mkdir -p "$src" "$work/crates/core/tests" "$work/scripts"
  printf 'unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &saved, std::ptr::null_mut()) };\n' > "$src/allowed.rs"
  printf '# reason\ncrates/core/src/allowed.rs\tunsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &saved, std::ptr::null_mut()) };\n' > "$list"
}
accepts() {
  if ! bash "$gate" "$work" >/dev/null; then echo "$1 refused"; bash "$gate" "$work" || true; exit 1; fi
}
rejects() {
  if bash "$gate" "$work" >/dev/null; then echo "$1 accepted"; exit 1; fi
}
extra() { printf '%s\n' "$1" > "$src/extra.rs"; }

reset
accepts 'the baseline'

reset; extra 'libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());'
accepts 'a block'
reset; extra 'libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut current);'
accepts 'a read'
reset; extra 'libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut current);'
accepts 'a read through SIG_BLOCK'
reset; extra '// libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());'
accepts 'a whole-line comment'
reset; printf 'libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());\n' > "$work/crates/core/tests/t.rs"
accepts 'a test tree'

reset; extra 'libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());'
rejects 'an unblock'
reset; extra 'libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());'
rejects 'a new mask'
reset; extra 'libc::pthread_sigmask(2, &set, std::ptr::null_mut());'
rejects 'a raw how'
reset; extra 'libc::pthread_sigmask('
rejects 'a call split over lines'
reset; extra 'libc::sigsuspend(&empty);'
rejects 'sigsuspend'
reset; extra 'flags |= libc::POSIX_SPAWN_SETSIGMASK;'
rejects 'a spawn mask'
reset; extra 'SigSet::all().thread_unblock()?;'
rejects 'nix thread_unblock'
reset; extra 'libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()); libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());'
rejects 'an unblock next to a block'
reset; extra 'libc::pselect(n, &mut read, ptr::null_mut(), &mut exc, timeout, &empty);'
rejects 'a pselect with a temporary mask'
reset; extra 'libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut old); libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());'
rejects 'an unblock next to a read'
reset; extra 'libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()); libc::sigsuspend(&empty);'
rejects 'a sigsuspend next to a block'
reset; extra 'libc::posix_spawnattr_setsigmask(&mut attributes, &empty);'
rejects 'a spawn mask setter'
reset; extra 'libc::pthread_sigmask(how, &set, std::ptr::null_mut());'
rejects 'a variable how'
reset; printf 'unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &saved, std::ptr::null_mut()) };\n' > "$src/other.rs"
rejects 'an allowlisted line in another file'
reset; : > "$src/allowed.rs"
rejects 'a stale allowlist entry'

echo 'signal mask check tests passed'
