#!/usr/bin/env bash
# What a finished core carries of the wasm web UI, and that it does not serve it yet (ADR 0045 plan
# v3 §2.6, K14). Two checks, each on the core binary as it is shipped:
#
#   web-ui-check.sh digest <core> <dist>
#       (b) the core carries this dist. `<core> --print-web-ui-digest` reads the files from the
#       very table the router would serve and prints their digest; it must be the digest that
#       scripts/build-web-ui.sh wrote into <dist>/dist-manifest.json, and that digest must be the
#       one of the files in <dist> (recomputed here, not read). A core built without the dist
#       prints `none` and fails.
#   web-ui-check.sh none <core>
#       the core carries no dist (`none`), as a plain `cargo build` does.
#   web-ui-check.sh private <core> [<dist>]
#       (a) the core's Web listener serves the old web workbench and not the wasm UI: `/` is the
#       old index and its script is served; `/next/`, `/next` and every file of <dist> (and the
#       manifest) under `/next/` and `/` answer 404. The core is started on a loopback port in a
#       temporary directory and stopped afterwards. EVORCH_PROCESS_GUARD_BUNDLE, when the core
#       needs one, is taken from the environment.
set -euo pipefail
die() { echo "web-ui-check: $*" >&2; exit 1; }

sha256_of_listing() { sha256sum | cut -d' ' -f1; }

# The digest of <dist>: the SHA-256 of `<sha256>  <path>` lines of every file but the manifest.
recompute() { # <dist>
  (cd "$1" && find . -type f ! -name dist-manifest.json | sed 's|^\./||' | LC_ALL=C sort \
    | while read -r path; do printf '%s  %s\n' "$(sha256sum "$path" | cut -d' ' -f1)" "$path"; done \
    | sha256_of_listing)
}

printed() { # <core>
  local line
  line=$("$1" --print-web-ui-digest) || die "$1 --print-web-ui-digest failed"
  printf '%s\n' "$line"
}

cmd_digest() { # <core> <dist>
  local core=$1 dist=$2 manifest recomputed carried
  [[ -x "$core" ]] || die "$core is not an executable"
  manifest="$dist/dist-manifest.json"
  [[ -f "$manifest" ]] || die "no $manifest"
  recomputed="sha256:$(recompute "$dist")"
  [[ "$(jq -r .digest "$manifest")" == "$recomputed" ]] \
    || die "the manifest of $dist does not describe its files (manifest $(jq -r .digest "$manifest"), files $recomputed)"
  carried=$(printed "$core")
  [[ "$carried" != none ]] || die "$core carries no web UI files, but $dist has them"
  [[ "$carried" == "$recomputed" ]] \
    || die "$core carries other web UI files than $dist (core $carried, dist $recomputed)"
  echo "web-ui-check: $core carries the dist $recomputed" >&2
}

cmd_none() { # <core>
  local carried
  carried=$(printed "$1")
  [[ "$carried" == none ]] || die "$1 carries web UI files ($carried), but none were expected"
}

status_of() { # <url>
  curl -s -o /dev/null -w '%{http_code}' --max-time 20 "$1"
}

cmd_private() { # <core> [<dist>]
  local core=$1 dist=${2:-} address path status index
  # Not local: the EXIT trap runs after this function has returned.
  dir="" pid=""
  command -v curl > /dev/null || die "curl is required"
  [[ -x "$core" ]] || die "$core is not an executable"
  dir=$(mktemp -d)
  chmod 700 "$dir"
  mkdir -p "$dir/runtime" "$dir/state"
  chmod 700 "$dir/runtime" "$dir/state"
  trap '[[ -z "${pid:-}" ]] || { kill "$pid" 2> /dev/null || true; wait "$pid" 2> /dev/null || true; }; rm -rf "$dir"' EXIT
  printf 'version = 3\n[web]\nenabled = true\nport = 0\n[core]\nidle_grace_secs = 3600\n' > "$dir/config.toml"
  XDG_RUNTIME_DIR="$dir/runtime" XDG_STATE_HOME="$dir/state" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$dir/runtime/absent-user-bus.sock" \
    "$core" --config-dir "$dir" --foreground --web > "$dir/stdout" 2> "$dir/stderr" &
  pid=$!
  for _ in $(seq 1 300); do
    [[ -s "$dir/stdout" ]] && break
    kill -0 "$pid" 2> /dev/null || { cat "$dir/stderr" >&2; die "the core exited before it was ready"; }
    sleep 0.1
  done
  [[ -s "$dir/stdout" ]] || die "the core was not ready in 30 s"
  address=$(head -n 1 "$dir/stdout" | jq -r '.web // empty')
  [[ -n "$address" ]] || die "the core's readiness line names no web address: $(head -n 1 "$dir/stdout")"

  # The old web workbench, as before.
  index=$(curl -s --max-time 20 "http://$address/")
  grep -q '/js/app.js' <<< "$index" || die "/ is not the old web workbench's index"
  for path in /js/app.js /app.css /api/v1/health; do
    status=$(status_of "http://$address$path")
    [[ "$status" == 200 ]] || die "$path answered $status, not 200"
  done
  # Nothing of the wasm UI.
  local paths=(/next /next/ /next/index.html /dist-manifest.json /next/dist-manifest.json)
  if [[ -n "$dist" ]]; then
    listed=$(jq -r '.files[].path' "$dist/dist-manifest.json") || die "cannot list the files of $dist/dist-manifest.json"
    [[ -n "$listed" ]] || die "$dist/dist-manifest.json lists no file"
    while read -r path; do
      paths+=("/$path" "/next/$path")
    done <<< "$listed"
  fi
  for path in "${paths[@]}"; do
    status=$(status_of "http://$address$path")
    if [[ "$path" == /index.html && "$status" == 200 && -n "$dist" ]]; then
      # The old workbench also answers its own page there: it must not be the one of the dist.
      curl -s --max-time 20 "http://$address$path" | cmp -s - "$dist/index.html" \
        && die "$path is the page of the wasm UI (the wasm UI is not public yet)"
      continue
    fi
    [[ "$status" == 404 ]] || die "$path answered $status, not 404 (the wasm UI is not public yet)"
  done
  echo "web-ui-check: $core serves the old web workbench and none of the ${#paths[@]} wasm UI paths" >&2
}

case "${1:-}" in
  digest) cmd_digest "${2:?digest needs <core>}" "${3:?digest needs <dist>}" ;;
  none) cmd_none "${2:?none needs <core>}" ;;
  private) cmd_private "${2:?private needs <core>}" "${3:-}" ;;
  *) echo "usage: $0 digest <core> <dist> | none <core> | private <core> [<dist>]" >&2; exit 2 ;;
esac
