#!/usr/bin/env bash
# Redraws the README screenshots from the committed fixtures and either writes them to
# docs/assets/screenshots/ or checks that the committed ones are what the fixtures draw.
#
# Usage: scripts/readme-screenshots/capture.sh [--check]
#
# Prerequisites (docs/assets/screenshots/README.md):
#   P1  Nix with flakes. The executable is $NIX, else `nix` on PATH, else the newest
#       /nix/store/*-nix-<version>/bin/nix.
#   P2  The repository's dev shell (cargo, bash, coreutils, git), for example through
#       .agents/skills/sandbox-build/scripts/with-dev-env.sh.
#   P3  The first run fetches the pinned IPA font if the Nix store does not have it yet
#       (one network access).
# Everything else (jq, fontconfig, the IPA font, the software Vulkan driver) comes from the
# nixpkgs revision pinned by flake.lock; a jq on PATH is not used.
#
# Environment (all optional): NIX, JQ, FC_MATCH_DIR, FONT_FILE, VK_DRIVER_FILES and
# CAPTURE_BIN replace what the script resolves. With --check, FONT_FILE and CAPTURE_BIN are
# refused: the check must draw with the pinned font and with a binary built from this tree.
# KEEP_WORK=1 keeps the work directory.
#
# Every run uses its own directory made by mktemp; only that directory is removed.
# --check never writes to the repository.
set -euo pipefail

# SHA-256 of the pinned font file (ipafont's ipag.ttf).
IPAG_SHA256=503af4a8b84d1079b8e2e358dc7f7a7fb8cb7a1f212f35eaef6782dbfc75a55e
EXPECTED_IDS=(subagents-and-lanes cache-tps-ttft plan role-agents usage overview)

check=false
case "${1:-}" in
  "") ;;
  --check) check=true ;;
  *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac
if "$check"; then
  for name in FONT_FILE CAPTURE_BIN; do
    if [[ -n "${!name:-}" ]]; then
      echo "$name cannot be set with --check" >&2
      exit 2
    fi
  done
fi

root=$(git rev-parse --show-toplevel)
cd "$root"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/evorch-readme-shots.XXXXXXXX")
if [[ "${KEEP_WORK:-0}" != 1 ]]; then
  trap 'rm -rf -- "$tmp"' EXIT
else
  echo "work directory kept: $tmp" >&2
fi

find_nix() {
  if [[ -n "${NIX:-}" ]]; then printf '%s\n' "$NIX"; return; fi
  if command -v nix >/dev/null 2>&1; then command -v nix; return; fi
  local candidate
  candidate=$(printf '%s\n' /nix/store/*-nix-[0-9]*/bin/nix | sort -V | tail -1)
  [[ -x "$candidate" ]] && printf '%s\n' "$candidate"
}

# The output of a pinned nixpkgs package; the first line that holds $2 when it is given.
nix_out() { # package [file]
  local lines
  lines=$("$NIX" --extra-experimental-features 'nix-command flakes' --option flake-registry '' \
    build --no-link --print-out-paths --inputs-from "$root" "nixpkgs#$1") || return 1
  if [[ -n "${2:-}" ]]; then
    while read -r path; do
      [[ -e "$path/$2" ]] && { printf '%s\n' "$path"; return; }
    done <<< "$lines"
    return 1
  fi
  printf '%s\n' "$lines" | head -1
}

need_nix=false
for name in JQ FC_MATCH_DIR FONT_FILE VK_DRIVER_FILES; do
  if "$check" || [[ -z "${!name:-}" ]]; then need_nix=true; fi
done
if "$need_nix"; then
  NIX=$(find_nix) || { echo "P1: no nix found (set NIX)" >&2; exit 2; }
  [[ -x "$NIX" ]] || { echo "P1: $NIX is not executable" >&2; exit 2; }
fi

if "$check" || [[ -z "${JQ:-}" ]]; then
  JQ=$(nix_out jq.bin bin/jq)/bin/jq
fi
if "$check" || [[ -z "${FC_MATCH_DIR:-}" ]]; then
  FC_MATCH_DIR=$(nix_out fontconfig.bin bin/fc-match)/bin
fi
if "$check" || [[ -z "${FONT_FILE:-}" ]]; then
  FONT_FILE=$(nix_out ipafont share/fonts/truetype/ipag.ttf)/share/fonts/truetype/ipag.ttf
fi
if [[ -z "${VK_DRIVER_FILES:-}" ]]; then
  VK_DRIVER_FILES=$(nix_out mesa share/vulkan/icd.d/lvp_icd.x86_64.json)/share/vulkan/icd.d/lvp_icd.x86_64.json
fi
[[ -x "$JQ" ]] || { echo "jq is not executable: $JQ" >&2; exit 2; }
[[ -x "$FC_MATCH_DIR/fc-match" ]] || { echo "no fc-match in $FC_MATCH_DIR" >&2; exit 2; }
[[ -r "$VK_DRIVER_FILES" ]] || { echo "Vulkan driver file not readable: $VK_DRIVER_FILES" >&2; exit 2; }
[[ -r "$FONT_FILE" ]] || { echo "font not readable: $FONT_FILE" >&2; exit 2; }
font_sha=$(sha256sum "$FONT_FILE" | cut -d' ' -f1)
if [[ "$font_sha" != "$IPAG_SHA256" ]]; then
  echo "font SHA-256 is $font_sha, expected $IPAG_SHA256" >&2
  exit 2
fi
export VISUAL_PATH="$FC_MATCH_DIR:/usr/bin:/bin"
export VK_DRIVER_FILES

bin=${CAPTURE_BIN:-}
if [[ -z "$bin" ]]; then
  bin=$(nice -n 10 cargo build --locked -p gui --bin core_client_capture \
    --message-format=json-render-diagnostics \
    | "$JQ" -r 'select(.reason=="compiler-artifact" and .target.name=="core_client_capture") | .executable // empty' \
    | tail -1)
fi
[[ -x "$bin" ]] || { echo "no core_client_capture binary: '$bin'" >&2; exit 2; }

for n in 1 2; do
  scripts/core-gui-visual/run-capture.sh "$bin" "$tmp/run$n" "$tmp/scratch$n" "$FONT_FILE" --set readme
done
"$bin" identical --first "$tmp/run1" --second "$tmp/run2"

expected=$(printf '%s\n' "${EXPECTED_IDS[@]}" | sort | paste -sd,)
listed=$("$bin" list --set readme | sort | paste -sd,)
[[ "$listed" == "$expected" ]] || { echo "scenarios are $listed, expected $expected" >&2; exit 1; }
actual=$("$JQ" -r '[.scenarios[].id] | sort | join(",")' "$tmp/run1/manifest.json")
[[ "$actual" == "$expected" ]] || { echo "manifest has $actual, expected $expected" >&2; exit 1; }
# overview is the whole window; the others are crops of it.
"$JQ" -e '.dpi == 2 and (.scenarios | all(.width <= 2560 and .height <= 1600))
  and (.scenarios[] | select(.id == "overview") | .width == 2560 and .height == 1600)' \
  "$tmp/run1/manifest.json" >/dev/null || { echo "the shots are not a 2560x1600 window at DPI 2 or crops of it" >&2; exit 1; }

shots=docs/assets/screenshots
if "$check"; then
  for id in "${EXPECTED_IDS[@]}"; do
    cmp "$tmp/run1/$id.png" "$shots/$id.png" || { echo "$id.png differs from the committed shot" >&2; exit 1; }
  done
  echo "the committed shots are what the fixtures draw"
else
  for id in "${EXPECTED_IDS[@]}"; do cp "$tmp/run1/$id.png" "$shots/$id.png"; done
  echo "font sha256: $font_sha"
  "$JQ" -r '.scenarios[] | "\(.id) rgba_sha256 \(.rgba_sha256)"' "$tmp/run1/manifest.json"
  git status --short -- "$shots"
fi
