#!/usr/bin/env bash
# SPIKE ONLY (never merged): the products that do not depend on the sandbox crate (the CLI and
# the window), without the facade:
#   raw    as they are
#   ashpd  gui with its Unix-only dependency moved to cfg(unix): gui's own first errors
#   stubs  gui with spike/patches/gui-2-stubs.patch: can the binary be linked at all?
# Edits the checkout in place, so run it in CI or in a copy.
# Usage: scripts/spike-windows-products.sh <out-dir>
set -uo pipefail
out=$1
here=$(dirname "$0")
export SPIKE_CARGO_FLAGS=--offline
rc=0
"$here/spike-windows-probe.sh" "$out/raw" lib,tests,bins evorch gui browser-cef || rc=1
git apply --verbose spike/patches/gui-1-ashpd.patch || exit 2
"$here/spike-windows-probe.sh" "$out/ashpd" lib gui || rc=1
git apply --verbose spike/patches/gui-2-stubs.patch || exit 2
"$here/spike-windows-probe.sh" "$out/stubs" lib,tests,bins gui || rc=1
if [[ -x target/debug/evorch.exe ]]; then
  echo "--- evorch.exe --version"
  target/debug/evorch.exe --version 2>&1 | tee "$out/evorch-version.log"
fi
exit $rc
