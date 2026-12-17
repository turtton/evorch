#!/usr/bin/env bash
# Build the wasm web UI (ADR 0045 plan v3 §2.6): the page, its script and style, the glue and the
# wasm of `gui`'s `evorch-web`, plus the install manifest and icon. Canvas scripts and styles
# are hashed, all files have both compressed forms, and `dist-manifest.json` lists every file
# with its SHA-256 and one digest of them all.
#
# Usage: scripts/build-web-ui.sh <outdir>
#   <outdir> is emptied and becomes the dist. Its absolute path is the only line on stdout:
#   `EVORCH_WEB_DIST=<dir>`, the variable workbench-web's build.rs embeds the dist from.
#
# Tools (found on PATH unless the variable names them):
#   WASM_BINDGEN  wasm-bindgen CLI, exactly the version of the `wasm-bindgen` crate in Cargo.lock
#   WASM_OPT      wasm-opt (binaryen); `skip` runs none (a development build, larger output)
#   BROTLI        brotli
#   CARGO         cargo
# The build needs the `wasm32-unknown-unknown` standard library (`rustup target add
# wasm32-unknown-unknown`). EVORCH_WEB_RUSTFLAGS are the only RUSTFLAGS of the wasm build: the
# flags of a native build (a linker) do not apply to it.
#
# The manifest's `digest` is the SHA-256 of the listing `<sha256>  <path>\n` of every file of the
# dist except the manifest, in path order: what `evorch-core --print-web-ui-digest` computes from
# the files a core carries (scripts/web-ui-check.sh compares the two).
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
die() { echo "build-web-ui: $*" >&2; exit 1; }

out=${1:?usage: build-web-ui.sh <outdir>}
cargo=${CARGO:-cargo}
wasm_bindgen=${WASM_BINDGEN:-wasm-bindgen}
wasm_opt=${WASM_OPT:-wasm-opt}
brotli=${BROTLI:-brotli}
for tool in jq sha256sum gzip "$cargo" "$wasm_bindgen" "$brotli"; do
  command -v "$tool" > /dev/null || die "$tool is required"
done
if [[ "$wasm_opt" != skip ]]; then
  command -v "$wasm_opt" > /dev/null || die "wasm-opt is required (WASM_OPT=skip builds without it)"
fi

# K7: the CLI and the crate must be the same version, or the glue and the wasm do not fit.
crate_version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/[version =\042]/, ""); print; exit }' "$repo/Cargo.lock")
[[ -n "$crate_version" ]] || die "no wasm-bindgen in Cargo.lock"
cli_version=$("$wasm_bindgen" --version | awk '{ print $2 }')
[[ "$cli_version" == "$crate_version" ]] \
  || die "wasm-bindgen CLI $cli_version does not match the crate $crate_version in Cargo.lock"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

echo "build-web-ui: cargo build (profile web-release, wasm32-unknown-unknown)" >&2
(
  cd "$repo"
  # Only EVORCH_WEB_RUSTFLAGS reach the wasm build.
  unset CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS
  RUSTFLAGS="${EVORCH_WEB_RUSTFLAGS:-}" "$cargo" build --locked --profile web-release \
    -p gui --bin evorch-web --target wasm32-unknown-unknown >&2
)
target_dir=$(cd "$repo" && "$cargo" metadata --format-version 1 --no-deps --locked | jq -r '.target_directory')
wasm="$target_dir/wasm32-unknown-unknown/web-release/evorch-web.wasm"
[[ -f "$wasm" ]] || die "cargo did not produce $wasm"

echo "build-web-ui: wasm-bindgen" >&2
"$wasm_bindgen" --target web --no-typescript --out-dir "$work/bindgen" --out-name evorch-web "$wasm" >&2
[[ -f "$work/bindgen/evorch-web.js" && -f "$work/bindgen/evorch-web_bg.wasm" ]] \
  || die "wasm-bindgen did not write evorch-web.js and evorch-web_bg.wasm"
extra=$(cd "$work/bindgen" && find . -type f ! -name evorch-web.js ! -name evorch-web_bg.wasm)
[[ -z "$extra" ]] || die "wasm-bindgen wrote files this script does not carry: $extra"

if [[ "$wasm_opt" != skip ]]; then
  echo "build-web-ui: wasm-opt -Oz" >&2
  # The features rustc emits for wasm32-unknown-unknown.
  "$wasm_opt" -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-reference-types --enable-mutable-globals --enable-multivalue \
    "$work/bindgen/evorch-web_bg.wasm" -o "$work/bindgen/evorch-web_bg.opt.wasm" >&2
  mv "$work/bindgen/evorch-web_bg.opt.wasm" "$work/bindgen/evorch-web_bg.wasm"
fi

rm -rf "$out"
mkdir -p "$out"
out=$(cd "$out" && pwd -P)

hash12() { sha256sum "$1" | cut -c1-12; }
# <source> <stem> <extension>: copy to <stem>.<hash>.<extension> in the dist, print the name.
place() {
  local name hash
  hash=$(hash12 "$1")
  name="$2.$hash.$3"
  cp "$1" "$out/$name"
  echo "$name"
}

glue=$(place "$work/bindgen/evorch-web.js" evorch-web js)
wasm_name=$(place "$work/bindgen/evorch-web_bg.wasm" evorch-web_bg wasm)
app_css=$(place "$repo/crates/gui/web/app.css" app css)
app_js=$(place "$repo/crates/gui/web/app.js" app js)
sed -e "s|@GLUE@|$glue|g" -e "s|@WASM@|$wasm_name|g" "$repo/crates/gui/web/boot.js.in" > "$work/boot.js"
boot_js=$(place "$work/boot.js" boot js)
sed -e "s|@APP_CSS@|$app_css|g" -e "s|@APP_JS@|$app_js|g" -e "s|@BOOT_JS@|$boot_js|g" \
  "$repo/crates/gui/web/index.html" > "$out/index.html"
# Existing installed shortcuts keep the same manifest, id (start URL) and icon URLs.
cp "$repo/crates/gui/web/manifest.webmanifest" "$repo/crates/gui/web/icon.svg" "$out/"
if grep -q '@[A-Z_]*@' "$out/index.html" "$out/$boot_js"; then
  die "a placeholder was left in the page"
fi

# The compressed forms. brotli and gzip are asked for the best they do; `-n` keeps the file name
# and the time out of the gzip header, so the same input is the same bytes.
echo "build-web-ui: brotli and gzip" >&2
for file in "$out"/*; do
  "$brotli" -q 11 -c "$file" > "$file.br"
  gzip -9 -n -c "$file" > "$file.gz"
done

# The manifest: every file but the manifest, in path order.
listing=$(cd "$out" && find . -type f ! -name dist-manifest.json | sed 's|^\./||' | LC_ALL=C sort \
  | while read -r path; do printf '%s  %s\n' "$(sha256sum "$path" | cut -d' ' -f1)" "$path"; done)
digest=$(printf '%s\n' "$listing" | sha256sum | cut -d' ' -f1)
{
  printf '%s\n' "$listing" | while read -r sha path; do
    printf '%s\t%s\t%s\n' "$sha" "$(wc -c < "$out/$path" | tr -d ' ')" "$path"
  done
} | jq -Rn --arg digest "sha256:$digest" '{
    schema: 1,
    digest: $digest,
    files: [inputs | split("\t") | {sha256: .[0], size: (.[1] | tonumber), path: .[2]}]
  }' > "$out/dist-manifest.json"

{
  echo "build-web-ui: $(printf '%s\n' "$listing" | wc -l) files, digest sha256:$digest"
  for path in "$wasm_name" "$glue" index.html; do
    printf '  %-40s %9s plain %9s gzip %9s brotli\n' "$path" "$(wc -c < "$out/$path")" \
      "$(wc -c < "$out/$path.gz")" "$(wc -c < "$out/$path.br")"
  done
} >&2
echo "EVORCH_WEB_DIST=$out"
