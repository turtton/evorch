#!/usr/bin/env bash
# Verify what a finished core carries and serves of the wasm UI (plan v3 §2.6, F1, K14).
#
#   web-ui-check.sh digest <core> <dist>
#       compare the digest read from the core's embedded files to the manifest and to the
#       digest recomputed from the files in <dist>.
#   web-ui-check.sh none <core>
#       check that a plain core carries no dist.
#   web-ui-check.sh published <core> <dist>
#       start the core on temporary loopback and compare / and each manifest file to <dist>.
#       Check the wasm CSP, content encoding and types, the preview redirect, and 404s for
#       removed assets and paths that are not served directly.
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
  local core=$1 dist=$2 address path status plain coding sum listed count=0 want type cache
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

  status=$(fetch "http://$address/" identity)
  [[ "$status" == 200 ]] || die "/ answered $status, not 200"
  cmp -s "$dir/body" "$dist/index.html" || die "/ is not the index.html of the dist"
  grep -qi "^content-security-policy:.*script-src 'self' 'wasm-unsafe-eval'" "$dir/headers" \
    || die "/ does not carry the policy of the wasm UI"
  [[ "$(header_of cache-control)" == no-cache ]] || die "/ is not revalidated (cache-control $(header_of cache-control))"
  status=$(status_of "http://$address/api/v1/health")
  [[ "$status" == 200 ]] || die "/api/v1/health answered $status, not 200"
  for path in /next /next/; do
    status=$(fetch "http://$address$path" identity)
    [[ "$status" == 307 && "$(header_of location)" == / ]] || die "$path does not redirect to / (status $status)"
  done

  # Every file of the manifest is returned under `/`, with the SHA-256 it lists. A compressed
  # form is the answer to a request for the plain path that accepts it; it is no path of its own.
  while read -r want path; do
    plain=$path coding=identity
    case "$path" in
      *.br) plain=${path%.br} coding=br ;;
      *.gz) plain=${path%.gz} coding=gzip ;;
    esac
    status=$(fetch "http://$address/$plain" "$coding")
    [[ "$status" == 200 ]] || die "/$plain ($coding) answered $status, not 200"
    case "$plain" in
      *.html) type='text/html; charset=utf-8' ;;
      *.js) type='text/javascript; charset=utf-8' ;;
      *.css) type='text/css; charset=utf-8' ;;
      *.wasm) type='application/wasm' ;;
      *.webmanifest) type='application/manifest+json' ;;
      *.svg) type='image/svg+xml' ;;
      *) die "no expected content type for $plain" ;;
    esac
    [[ "$(header_of content-type)" == "$type" ]] || die "/$plain did not answer with $type"
    case "$plain" in
      index.html | manifest.webmanifest | icon.svg) cache=no-cache ;;
      *) cache='public, max-age=31536000, immutable' ;;
    esac
    [[ "$(header_of cache-control)" == "$cache" ]] || die "/$plain did not answer with cache-control $cache"
    sum=$(sha256sum "$dir/body" | cut -d' ' -f1)
    [[ "$sum" == "$want" ]] || die "/$plain ($coding) is not the file $path of the manifest (sha256 $sum, manifest $want)"
    if [[ "$coding" == identity ]]; then
      [[ -z "$(header_of content-encoding)" ]] || die "/$plain is encoded without being asked for"
    else
      [[ "$(header_of content-encoding)" == "$coding" ]] || die "/$plain ($coding) answered content-encoding $(header_of content-encoding)"
    fi
    if [[ "$path" != "$plain" ]]; then
      status=$(status_of "http://$address/$path")
      [[ "$status" == 404 ]] || die "/$path answered $status, not 404 (a compressed form is no path)"
    fi
    count=$((count + 1))
  done <<< "$listed"

  local missing=(/next/dist-manifest.json /next/absent.js /dist-manifest.json /js/app.js /app.css)
  for path in "${missing[@]}"; do
    status=$(status_of "http://$address$path")
    [[ "$status" == 404 ]] || die "$path answered $status, not 404"
  done
  echo "web-ui-check: $core serves the wasm UI at / (index and all $count files of the manifest, sha256 as listed); ${#missing[@]} paths answer 404" >&2
}

case "${1:-}" in
  digest) cmd_digest "${2:?digest needs <core>}" "${3:?digest needs <dist>}" ;;
  none) cmd_none "${2:?none needs <core>}" ;;
  published) cmd_published "${2:?published needs <core>}" "${3:?published needs <dist>}" ;;
  *) echo "usage: $0 digest <core> <dist> | none <core> | published <core> <dist>" >&2; exit 2 ;;
esac
