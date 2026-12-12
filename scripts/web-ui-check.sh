#!/usr/bin/env bash
# What a finished core carries of the wasm web UI, and that it serves it under `/next/` and the old
# web workbench at `/` (ADR 0045 plan v3 §2.6, K14). Each check runs on the core binary as it is
# shipped:
#
#   web-ui-check.sh digest <core> <dist>
#       (b) the core carries this dist. `<core> --print-web-ui-digest` reads the files from the
#       very table the router would serve and prints their digest; it must be the digest that
#       scripts/build-web-ui.sh wrote into <dist>/dist-manifest.json, and that digest must be the
#       one of the files in <dist> (recomputed here, not read). A core built without the dist
#       prints `none` and fails.
#   web-ui-check.sh none <core>
#       the core carries no dist (`none`), as a plain `cargo build` does.
#   web-ui-check.sh published <core> <dist>
#       (a) the core's Web listener serves the wasm UI under `/next/` and the old web workbench at
#       `/`. The core is started on a loopback port in a temporary directory and stopped
#       afterwards (EVORCH_PROCESS_GUARD_BUNDLE, when the core needs one, is taken from the
#       environment). `/` is the old index, its script and API are served, and neither the page nor
#       any file of <dist> is served at `/`. `/next/` is the dist's index.html, under the policy of
#       the wasm UI (`'wasm-unsafe-eval'`; `/` has none); every file the manifest of <dist> lists
#       is returned under `/next/` with the SHA-256 it lists (the compressed forms by asking for
#       the plain path with `Accept-Encoding`, the forms themselves are not addressable); `/next`,
#       the manifest and what is no file of the dist answer 404.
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

# Asks <url> with `Accept-Encoding: <coding>` and prints the status: the bytes as sent (not decoded)
# go to $dir/body, the headers to $dir/headers.
fetch() { # <url> <coding>
  curl -s --max-time 20 -D "$dir/headers" -o "$dir/body" -H "Accept-Encoding: $2" -w '%{http_code}' "$1"
}

header_of() { # <name>: the value of that header of the last fetch, lower-cased, CR removed
  { grep -i "^$1:" "$dir/headers" || true; } | head -n 1 | cut -d: -f2- | tr -d '\r' | sed 's/^ *//' | tr '[:upper:]' '[:lower:]'
}

cmd_published() { # <core> <dist>
  local core=$1 dist=$2 address path status index plain coding sum listed count=0 want
  # Not local: the EXIT trap runs after this function has returned.
  dir="" pid=""
  command -v curl > /dev/null || die "curl is required"
  [[ -x "$core" ]] || die "$core is not an executable"
  [[ -f "$dist/dist-manifest.json" ]] || die "no $dist/dist-manifest.json"
  listed=$(jq -r '.files[] | "\(.sha256) \(.path)"' "$dist/dist-manifest.json") || die "cannot list the files of $dist/dist-manifest.json"
  [[ -n "$listed" ]] || die "$dist/dist-manifest.json lists no file"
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

  # `/` is the old web workbench, as before, under a policy without `'wasm-unsafe-eval'`.
  index=$(curl -s --max-time 20 -D "$dir/headers" "http://$address/")
  grep -q '/js/app.js' <<< "$index" || die "/ is not the old web workbench's index"
  grep -qi "^content-security-policy:.*wasm-unsafe-eval" "$dir/headers" && die "/ carries the policy of the wasm UI"
  for path in /js/app.js /app.css /api/v1/health; do
    status=$(status_of "http://$address$path")
    [[ "$status" == 200 ]] || die "$path answered $status, not 200"
  done

  # `/next/` is the page of the dist, under the policy of the wasm UI and revalidated.
  status=$(fetch "http://$address/next/" identity)
  [[ "$status" == 200 ]] || die "/next/ answered $status, not 200"
  cmp -s "$dir/body" "$dist/index.html" || die "/next/ is not the index.html of the dist"
  grep -qi "^content-security-policy:.*script-src 'self' 'wasm-unsafe-eval'" "$dir/headers" \
    || die "/next/ does not carry the policy of the wasm UI"
  [[ "$(header_of cache-control)" == no-cache ]] || die "/next/ is not revalidated (cache-control $(header_of cache-control))"

  # Every file of the manifest is returned under `/next/`, with the SHA-256 it lists. A compressed
  # form is the answer to a request for the plain path that accepts it; it is no path of its own.
  while read -r want path; do
    plain=$path coding=identity
    case "$path" in
      *.br) plain=${path%.br} coding=br ;;
      *.gz) plain=${path%.gz} coding=gzip ;;
    esac
    status=$(fetch "http://$address/next/$plain" "$coding")
    [[ "$status" == 200 ]] || die "/next/$plain ($coding) answered $status, not 200"
    sum=$(sha256sum "$dir/body" | cut -d' ' -f1)
    [[ "$sum" == "$want" ]] || die "/next/$plain ($coding) is not the file $path of the manifest (sha256 $sum, manifest $want)"
    if [[ "$coding" == identity ]]; then
      [[ -z "$(header_of content-encoding)" ]] || die "/next/$plain is encoded without being asked for"
    else
      [[ "$(header_of content-encoding)" == "$coding" ]] || die "/next/$plain ($coding) answered content-encoding $(header_of content-encoding)"
    fi
    if [[ "$path" != "$plain" ]]; then
      status=$(status_of "http://$address/next/$path")
      [[ "$status" == 404 ]] || die "/next/$path answered $status, not 404 (a compressed form is no path)"
    fi
    count=$((count + 1))
  done <<< "$listed"

  # What is not a file of the dist, and nothing of the dist at `/`.
  local missing=(/next /next/dist-manifest.json /next/absent.js /dist-manifest.json)
  while read -r want path; do
    [[ "$path" == index.html* ]] || missing+=("/$path")
  done <<< "$listed"
  for path in "${missing[@]}"; do
    status=$(status_of "http://$address$path")
    [[ "$status" == 404 ]] || die "$path answered $status, not 404"
  done
  echo "web-ui-check: $core serves the wasm UI under /next/ (index and all $count files of the manifest, sha256 as listed), the old web workbench at / and ${#missing[@]} paths answer 404" >&2
}

case "${1:-}" in
  digest) cmd_digest "${2:?digest needs <core>}" "${3:?digest needs <dist>}" ;;
  none) cmd_none "${2:?none needs <core>}" ;;
  published) cmd_published "${2:?published needs <core>}" "${3:?published needs <dist>}" ;;
  *) echo "usage: $0 digest <core> <dist> | none <core> | published <core> <dist>" >&2; exit 2 ;;
esac
