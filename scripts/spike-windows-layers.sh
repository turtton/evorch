#!/usr/bin/env bash
# SPIKE ONLY (never merged): climb the dependency graph on Windows. The crates are given in
# dependency order. For each one:
#   raw     cargo check --lib of the crate as it is: its own first errors
#   facade  the same after scripts/spike-facade.sh and spike/patches/<crate>-*.patch: what is
#           left when the Unix API is only a set of names
# and, once every lib has been through that, for each crate:
#   facade-tests  cargo check --tests: what the tests themselves need from Unix
#   facade-bins   cargo build --bins
# Two more stages measure the boundary of the Claude Agent SDK backend (providers' module
# claude_agent_sdk is cfg(unix), its users are not):
#   sdk-raw     providers with the module compiled on Windows as it is
#   sdk-absent  providers, routing and runtime with everything else in place but the module
# Edits the checkout in place, so run it in CI or in a copy.
# Usage: scripts/spike-windows-layers.sh <out-dir> <crate>...
set -uo pipefail
out=$1
shift
mkdir -p "$out/logs"
export SPIKE_CARGO_FLAGS=--offline
here=$(dirname "$0")
: >"$out/results.tsv"
: >"$out/errors.tsv"

probe() { # <stage name> <crate> <probe stage>
  "$here/spike-windows-probe.sh" "$out/$1-$2" "$3" "$2" | grep -vE '^\| (crate|---)|^\| '
  sed "s/\t$3\t/\t$1\t/" "$out/$1-$2/results.tsv" >>"$out/results.tsv"
  sed "s/\t$3\t/\t$1\t/" "$out/$1-$2/errors.tsv" >>"$out/errors.tsv"
  [[ ! -e $out/$1-$2/logs/$2.$3.log ]] || cp "$out/$1-$2/logs/$2.$3.log" "$out/logs/$2.$1.log"
  rm -rf "${out:?}/$1-$2"
}

for crate in "$@"; do
  probe raw "$crate" lib
  if [[ $crate == providers ]]; then
    sed -i '/^#\[cfg(unix)\]$/{N;/pub mod claude_agent_sdk;/s/^[^\n]*\n//}' crates/providers/src/provider/mod.rs
    probe sdk-raw providers lib
    git checkout -q crates/providers/src/provider/mod.rs
  fi
  "$here/spike-facade.sh" "$crate"
  for patch in spike/patches/"$crate"-*.patch; do
    [[ ! -e $patch ]] || git apply --verbose "$patch"
  done
  probe facade "$crate" lib
done
for crate in "$@"; do
  probe facade-tests "$crate" tests
  probe facade-bins "$crate" bins
done
if git apply --verbose spike/patches/sdk-absent.patch; then
  for crate in providers routing runtime; do probe sdk-absent "$crate" lib; done
fi

{
  echo '| crate | stage | result | time | detail |'
  echo '| --- | --- | --- | --- | --- |'
  awk -F'\t' '{print "| " $1 " | " $2 " | " $3 " | " $4 " | " $5 " |"}' "$out/results.tsv"
} | tee "$out/table.md"
[[ -z ${GITHUB_STEP_SUMMARY:-} ]] || cat "$out/table.md" >>"$GITHUB_STEP_SUMMARY"
! awk -F'\t' '$3 != "pass"' "$out/results.tsv" | grep -q .
