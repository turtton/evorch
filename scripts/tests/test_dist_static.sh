#!/usr/bin/env bash
# Static tests of the distribution scripts (scripts/dist/): no build, no network. The license
# fixtures are recorded inputs of check-licenses.py; the launchers run with stub programs.
# Parts that need python3 or /usr/bin/readlink are skipped where those are absent, except in CI.
set -euo pipefail
cd "$(dirname "$0")/../.."
repo=$PWD
# shellcheck source=scripts/dist/lib.sh
source scripts/dist/lib.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

ok() { echo "ok: $1"; }
bad() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}
unavailable() { # <what>
  [[ -z ${CI:-} ]] || { bad "$1 is required in CI"; return; }
  echo "skip: $1 is not available"
}
expect_equal() { # <description> <expected> <actual>
  if [[ $2 == "$3" ]]; then ok "$1"; else bad "$1: expected '$2', got '$3'"; fi
}

# ---- the recipe words are flake.nix's (the guard accepts only these)
nix_string() { sed -n "s/^ *$1 = .*\"\(.*\)\";\$/\1/p" flake.nix; }
guard_package=$(nix_string guardPackageArgs)
guard_bin=$(nix_string guardBinArgs)
shipped=$(nix_string shippedPackageArgs)
shipped=${shipped//'${guardPackageArgs}'/$guard_package}
shipped=${shipped//'${guardBinArgs}'/$guard_bin}
expect_equal 'the shipped recipe is Nix shippedCargoArgs' \
  "build --locked --release $shipped" "${DIST_SHIPPED_ARGS[*]}"
expect_equal 'the GUI recipe is Nix guiPackageArgs and guiBinArgs' \
  "build --locked --release $(nix_string guiPackageArgs) $(nix_string guiBinArgs)" "${DIST_GUI_ARGS[*]}"

# ---- README.md installs exactly the host package list
readme_packages=$(awk '/^ *sudo apt install / { on = 1; sub(/^ *sudo apt install /, "") }
  on { more = /\\$/; sub(/\\$/, ""); print; if (!more) exit }' README.md | tr -s ' ' '\n' | sed '/^$/d' | sort)
expect_equal 'README.md lists the host packages of the baseline' \
  "$(dist_host_packages | sort)" "$readme_packages"

# ---- glibc ceiling
mkdir -p "$work/elf"
cp "$(type -P true)" "$work/elf/program"
if scripts/dist/glibc-ceiling.sh 99.0 "$work/elf" > /dev/null; then ok 'an ELF below the ceiling passes'; else bad 'an ELF below the ceiling fails'; fi
if scripts/dist/glibc-ceiling.sh 2.0 "$work/elf" > /dev/null 2>&1; then bad 'an ELF above the ceiling passes'; else ok 'an ELF above the ceiling fails'; fi

# ---- which files are programs (mode 0555): binary data may start with null bytes
printf '#!/bin/sh\n' > "$work/script"
printf '\0\0\0\0data' > "$work/data"
if dist_is_program "$work/script" && dist_is_program "$work/elf/program"; then ok 'a script and an ELF are programs'; else bad 'a script or an ELF is not a program'; fi
expect_equal 'binary data is not a program, without a warning' '1:' \
  "$( { dist_is_program "$work/data" 2>&1 && status=0 || status=$?; echo "$status:"; } )"

# ---- the launchers
if [[ -x /usr/bin/readlink && -x /usr/bin/dirname ]]; then
  tree=$work/tree
  mkdir -p "$tree/usr/bin" "$tree/usr/lib/evorch-gui" "$work/links"
  cp scripts/dist/appdir/AppRun "$tree/AppRun"
  cp scripts/dist/appdir/gui-evorch-core.in "$tree/usr/lib/evorch-gui/evorch-core"
  for program in usr/bin/evorch usr/bin/evorch-core usr/lib/evorch-gui/evorch-gui; do
    cat > "$tree/$program" << 'STUB'
#!/bin/sh
printf '%s|%s|%s|%s|%s\n' "${0##*/}" "$*" "$EVORCH_RENDERER_EXEC" "${EVORCH_WRAPPER_APPENDED_PATH-unset}" "$PATH"
STUB
  done
  chmod +x "$tree/AppRun" "$tree/usr/bin/"* "$tree/usr/lib/evorch-gui/"*
  ln -s "$tree/AppRun" "$work/links/evorch"
  ln -s "$tree/AppRun" "$work/links/evorch-gui"
  renderer=$tree/usr/lib/evorch-gui/evorch-renderer
  run_entry() { env -u APPDIR -u ARGV0 -u EVORCH_RENDERER_EXEC PATH=/u/bin "$@" 2> /dev/null; }
  # The program and its arguments only.
  entry() { run_entry "$@" | cut -d'|' -f1,2; }

  expect_equal 'AppRun without arguments starts the GUI' 'evorch-gui|' "$(entry "$tree/AppRun")"
  expect_equal 'AppRun --help is the command line' 'evorch|--help' "$(entry "$tree/AppRun" --help)"
  expect_equal 'AppRun gui consumes gui' 'evorch-gui|--help' "$(entry "$tree/AppRun" gui --help)"
  expect_equal 'AppRun run is the command line' 'evorch|run x' "$(entry "$tree/AppRun" run x)"
  expect_equal 'the name evorch is the command line' 'evorch|' "$(entry "$work/links/evorch")"
  expect_equal 'the name evorch-gui is the GUI' 'evorch-gui|gui' "$(entry "$work/links/evorch-gui" gui)"
  expect_equal "the AppImage's ARGV0 names the mode" 'evorch-gui|--help' \
    "$(entry APPDIR="$tree" ARGV0=/x/evorch-gui "$tree/AppRun" --help)"
  expect_equal "another AppImage's ARGV0 is ignored" 'evorch|--help' \
    "$(entry APPDIR=/other ARGV0=evorch-gui "$tree/AppRun" --help)"
  expect_equal 'usr/bin is appended to PATH and marked' \
    "evorch||$renderer|$tree/usr/bin|/u/bin:$tree/usr/bin" "$(run_entry "$work/links/evorch")"
  expect_equal 'an entry already in PATH is not marked, and a stale mark is cleared' \
    "evorch||$renderer|unset|$tree/usr/bin" \
    "$(run_entry PATH="$tree/usr/bin" EVORCH_WRAPPER_APPENDED_PATH=stale "$work/links/evorch")"
  expect_equal 'an explicit renderer is kept' 'evorch||/explicit|' \
    "$(run_entry EVORCH_RENDERER_EXEC=/explicit "$work/links/evorch" | cut -d'|' -f1-3)|"
  expect_equal 'a symlink called by its path needs no PATH' 'evorch|maintenance' \
    "$(entry PATH=/nonexistent "$work/links/evorch" maintenance)"
  expect_equal 'the GUI core launcher runs the real core with its renderer and PATH' \
    "evorch-core|--x|$renderer|unset|/nonexistent:$tree/usr/bin" \
    "$(run_entry PATH=/nonexistent "$tree/usr/lib/evorch-gui/evorch-core" --x)"
else
  unavailable '/usr/bin/readlink and /usr/bin/dirname'
fi

# ---- license fixtures
if ! command -v python3 > /dev/null; then
  unavailable python3
else
  fixture=$work/fixture
  build_fixture() {
    rm -rf "$fixture"
    local src=$fixture/repo out=$fixture/licenses graphs=$fixture/graphs
    mkdir -p "$src" "$out/quickjs" "$out/cef" "$graphs" "$fixture/cef" "$fixture/registry/rquickjs-sys-0.14.0/quickjs"
    echo 'MIT License, Copyright (c) evorch' > "$src/LICENSE-MIT"
    printf '# Third-party notices\n\n## Inter (SIL Open Font License 1.1)\n\n## CEF / Chromium\n' > "$src/THIRD_PARTY_NOTICES.md"
    echo 'Copyright (c) 2017 Fabrice Bellard' > "$fixture/registry/rquickjs-sys-0.14.0/quickjs/LICENSE"
    echo 'CEF license' > "$fixture/cef/LICENSE.txt"
    echo '<p>Chromium credits</p>' > "$fixture/cef/CREDITS.html"
    cp "$src/LICENSE-MIT" "$src/THIRD_PARTY_NOTICES.md" "$out/"
    cp "$fixture/registry/rquickjs-sys-0.14.0/quickjs/LICENSE" "$out/quickjs/"
    cp "$fixture/cef/LICENSE.txt" "$fixture/cef/CREDITS.html" "$out/cef/"
    cat > "$fixture/files.txt" << 'FILES'
repo LICENSE-MIT -> LICENSE-MIT
repo THIRD_PARTY_NOTICES.md -> THIRD_PARTY_NOTICES.md
dep rquickjs-sys@0.14.0 quickjs/LICENSE -> quickjs/LICENSE
cef LICENSE.txt -> cef/LICENSE.txt
cef CREDITS.html -> cef/CREDITS.html
FILES
    echo 'accepted = ["MIT", "Apache-2.0", "OFL-1.1", "Ubuntu-font-1.0"]' > "$fixture/about.toml"
    jq -n --arg registry "$fixture/registry" '
      def package($name; $version; $license):
        {id: "\($name)#\($version)", name: $name, version: $version, license: $license,
         manifest_path: "\($registry)/\($name)-\($version)/Cargo.toml"};
      {workspace_members: ["evorch#0.1.0", "gui#0.1.0", "evorch-renderer#0.1.0"],
       packages: [
         package("evorch"; "0.1.0"; "MIT"), package("gui"; "0.1.0"; "MIT"),
         package("evorch-renderer"; "0.1.0"; "MIT"),
         package("serde"; "1.0.0"; "MIT OR Apache-2.0"), package("rquickjs-sys"; "0.14.0"; "MIT"),
         package("derive"; "1.0.0"; "MIT/Apache-2.0"), package("cc"; "1.0.0"; "MIT"),
         package("cef-dll-sys"; "1.0.0"; "Apache-2.0"), package("egui-winit"; "0.38.0"; "MIT OR Apache-2.0"),
         package("epaint_default_fonts"; "0.38.0"; "(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0")
       ]}' > "$graphs/metadata.json"
    # Recorded `cargo tree` lines: path sources, proc-macro and (*) marks, blank lines between roots.
    printf 'evorch v0.1.0 (/src/crates/evorch)\nserde v1.0.0\nrquickjs-sys v0.14.0\nderive v1.0.0 (proc-macro)\n\nserde v1.0.0 (*)\n' > "$graphs/native.tree"
    printf 'gui v0.1.0 (/src/crates/gui)\nserde v1.0.0\negui-winit v0.38.0 (/src/vendor/egui-winit)\nepaint_default_fonts v0.38.0\n\nevorch-renderer v0.1.0 (/src/crates/evorch-renderer)\ncef-dll-sys v1.0.0\n' > "$graphs/gui.tree"
    printf 'gui v0.1.0 (/src/crates/gui)\nepaint_default_fonts v0.38.0\n' > "$graphs/web.tree"
    document native 'MIT|serde@1.0.0 rquickjs-sys@0.14.0 derive@1.0.0'
    document gui 'MIT|serde@1.0.0 egui-winit@0.38.0 epaint_default_fonts@0.38.0' 'Apache-2.0|cef-dll-sys@1.0.0' \
      'OFL-1.1|epaint_default_fonts@0.38.0' 'Ubuntu-font-1.0|epaint_default_fonts@0.38.0'
    document web 'MIT|epaint_default_fonts@0.38.0' 'OFL-1.1|epaint_default_fonts@0.38.0' \
      'Ubuntu-font-1.0|epaint_default_fonts@0.38.0'
  }
  document() { # <graph> "<license>|<name@version> ..."...
    local graph=$1 block
    shift
    for block in "$@"; do
      printf '<section data-license="%s" data-used-by="%s ">\n<pre>text of %s &amp; notice</pre>\n</section>\n' \
        "${block%%|*}" "${block#*|}" "${block%%|*}"
    done > "$fixture/licenses/THIRD_PARTY_LICENSES-$graph.html"
  }
  check() {
    python3 -I "$repo/scripts/dist/check-licenses.py" --licenses "$fixture/licenses" --repo "$fixture/repo" \
      --files "$fixture/files.txt" --about "$fixture/about.toml" \
      --metadata "$fixture/graphs/metadata.json" --graphs "$fixture/graphs" --cef "$fixture/cef"
  }
  mutant() { # <description> <expected message> <mutation command>
    build_fixture
    eval "$3"
    local out status=0
    out=$(check 2>&1) || status=$?
    if [[ $status == 1 ]] && grep -qF -- "$2" <<< "$out"; then ok "$1"; else bad "$1: exit $status: $out"; fi
  }
  licenses=$fixture/licenses
  metadata=$fixture/graphs/metadata.json
  set_license() { # <package> <expression>
    jq --arg name "$1" --arg license "$2" '(.packages[] | select(.name == $name) | .license) = $license' \
      "$metadata" > "$metadata.new" && mv "$metadata.new" "$metadata"
  }

  build_fixture
  if out=$(check 2>&1); then ok 'the recorded tree passes (an OR is met by one alternative)'; else bad "the recorded tree fails: $out"; fi

  mutant 'an empty license file' 'LICENSE-MIT is missing or empty' ': > "$licenses/LICENSE-MIT"'
  mutant 'a license file that differs from its source' 'LICENSE-MIT differs' 'echo more >> "$licenses/LICENSE-MIT"'
  mutant 'no Inter section' 'has no Inter section' \
    'sed -i /Inter/d "$fixture/repo/THIRD_PARTY_NOTICES.md"; cp "$fixture/repo/THIRD_PARTY_NOTICES.md" "$licenses/"'
  mutant 'no CEF section' 'has no CEF / Chromium section' \
    'sed -i /CEF/d "$fixture/repo/THIRD_PARTY_NOTICES.md"; cp "$fixture/repo/THIRD_PARTY_NOTICES.md" "$licenses/"'
  mutant 'a native package is missing' 'native: derive@1.0.0 is missing' \
    "document native 'MIT|serde@1.0.0 rquickjs-sys@0.14.0'"
  mutant 'a gui package is missing' 'gui: cef-dll-sys@1.0.0 is missing' \
    'sed -i s/cef-dll-sys@1.0.0// "$licenses/THIRD_PARTY_LICENSES-gui.html"'
  mutant 'a web package is missing' 'web: epaint_default_fonts@0.38.0 is missing' \
    ': > "$licenses/THIRD_PARTY_LICENSES-web.html"'
  mutant 'a build-only package in a document' 'cc@1.0.0 is not in the graph' \
    "document native 'MIT|serde@1.0.0 rquickjs-sys@0.14.0 derive@1.0.0 cc@1.0.0'"
  mutant 'a package of an unshipped root' 'native: cef-dll-sys@1.0.0 is not in the graph' \
    "document native 'MIT|serde@1.0.0 rquickjs-sys@0.14.0 derive@1.0.0 cef-dll-sys@1.0.0'"
  mutant 'the shipped roots in place of the gui set' 'gui: cef-dll-sys@1.0.0 is missing' \
    'cp "$licenses/THIRD_PARTY_LICENSES-native.html" "$licenses/THIRD_PARTY_LICENSES-gui.html"'
  mutant 'an AND operand without its text (OFL)' 'web: epaint_default_fonts@0.38.0' \
    "document web 'MIT|epaint_default_fonts@0.38.0' 'Ubuntu-font-1.0|epaint_default_fonts@0.38.0'"
  mutant 'an AND operand without its text (Ubuntu font)' 'is not covered by the texts MIT, OFL-1.1' \
    "document web 'MIT|epaint_default_fonts@0.38.0' 'OFL-1.1|epaint_default_fonts@0.38.0'"
  mutant 'an empty license text' 'has an empty text' \
    'sed -i "s|<pre>text of MIT &amp; notice</pre>|<pre> </pre>|" "$licenses/THIRD_PARTY_LICENSES-native.html"'
  mutant 'a missing QuickJS license' 'quickjs/LICENSE is missing or empty' 'rm "$licenses/quickjs/LICENSE"'
  mutant 'a changed QuickJS copyright line' 'quickjs/LICENSE differs' 'sed -i s/2017/2018/ "$licenses/quickjs/LICENSE"'
  mutant 'a dep entry outside the native and gui graphs' 'rquickjs-sys@0.13.0 of license-files.txt is not in' \
    'sed -i s/rquickjs-sys@0.14.0/rquickjs-sys@0.13.0/ "$fixture/files.txt"'
  mutant 'an expression that cannot be parsed' 'cannot parse the license expression' "set_license serde 'MIT OR (Apache-2.0'"
  mutant 'an unknown license' 'unknown license Foo-1.0' \
    "document web 'Foo-1.0|epaint_default_fonts@0.38.0'"
  mutant 'a GPL family license' 'stop and ask the user' "document web 'GPL-2.0-only|epaint_default_fonts@0.38.0'"
  mutant 'no CEF credits' 'cef/CREDITS.html is missing or empty' 'rm "$licenses/cef/CREDITS.html"'
  mutant 'a changed CEF license' 'cef/LICENSE.txt differs' 'echo x >> "$licenses/cef/LICENSE.txt"'
fi

if ((failures > 0)); then
  echo "test_dist_static: $failures failure(s)" >&2
  exit 1
fi
echo 'test_dist_static: all tests passed'
