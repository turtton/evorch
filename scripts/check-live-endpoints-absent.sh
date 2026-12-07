#!/usr/bin/env bash
# The `live-test-endpoints` feature of `providers` redirects the live Claude Agent SDK launch
# to a loopback stand-in of the official hosts (ADR 0048, stage 1C). It exists for tests only:
# no product binary may enable it. This resolves the feature set of every product binary
# without dev-dependencies and fails when `providers` carries it. `--workspace --all-features`
# builds do enable it, so they are not product builds.
#
# Usage: scripts/check-live-endpoints-absent.sh [--self-test]
set -euo pipefail
cd "$(dirname "$0")/.."

feature="live-test-endpoints"
check() {
  local tree="$1" package="$2"
  if grep -E "^[^ ]*providers v[^ ]* .*[ ,]${feature}([ ,]|$)" <<<"$tree" >/dev/null; then
    echo "error: ${package} enables providers/${feature}; it is for tests only" >&2
    return 1
  fi
}

if [ "${1:-}" = "--self-test" ]; then
  if check "providers v0.1.0 (/x) live-test-endpoints,default" probe 2>/dev/null; then
    echo "self-test failed: a featured tree was accepted" >&2
    exit 1
  fi
  check "providers v0.1.0 (/x) default" probe
  echo "ok"
  exit 0
fi

status=0
for package in evorch evorch-core core-launcher; do
  tree=$(cargo tree --locked -p "$package" -e normal,build -f '{p} {f}' --prefix none)
  check "$tree" "$package" || status=1
done
exit $status
