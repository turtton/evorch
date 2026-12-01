#!/usr/bin/env bash
# Delivery tests use an already-built, sealed helper. Never build from a test.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
bundle=${EVORCH_PROCESS_GUARD_BUNDLE:?prepare a guard bundle first}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail() { echo "test_guard_artifact: $*" >&2; exit 1; }
must_reject() { if "$@" >"$work/rejected.log" 2>&1; then fail "unexpected success: $*"; fi; }
"$repo/scripts/guard-artifact.sh" verify "$bundle"
"$repo/scripts/guard-artifact.sh" smoke "$bundle"
helper="$(dirname "$bundle")/$(jq -r .helper.file "$bundle")"
mkdir -p "$work/fixture/scripts" "$work/fixture/bin" "$work/fixture/target/debug"
cp "$repo/scripts/guard-artifact.sh" "$repo/scripts/guard-cargo.sh" "$work/fixture/scripts/"
app="$work/fixture/target/debug/evorch-core"
cp "$helper" "$app"
printf '%s\n' cargo-owned-sentinel >"$work/fixture/target/debug/evorch-process-guard"
jq -n --arg target "$work/fixture/target" '{
  "rust-build-meta": {
    "target-directory": $target,
    "non-test-binaries": {
      "core-id": [{"name":"evorch-core","kind":"bin-exe","path":"debug/evorch-core"}]
    }
  }
}' >"$work/binaries.json"
export FIXTURE_WORK="$work"
cat >"$work/fixture/bin/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[[ "${CARGO_BUILD_GC_ENABLED:-}" == false ]]
printf '%s\n' "$*" >>"$FIXTURE_WORK/cargo-calls"
case "$1 $2" in
  "tree --color") printf '%s\n' "$EXPECTED_TREE" | tr ' ' '\n' | sed 's/@/ v/';;
  "metadata --locked") printf '{}\n';;
  "nextest list") cat "$FIXTURE_WORK/binaries.json";;
  "nextest run")
    [[ "$*" == *--cargo-metadata* && "$*" == *--binaries-metadata* ]]
    [[ -f "$FIXTURE_WORK/fixture/target/debug/guard-bundle.json" ]]
    ;;
  *) echo 'unexpected Cargo invocation' >&2;exit 1;;
esac
SH
chmod +x "$work/fixture/bin/cargo"
mkdir -p "$work/fixture/crates/process-guard"
cp "$repo/crates/process-guard/Cargo.toml" "$work/fixture/crates/process-guard/"
export EXPECTED_TREE
EXPECTED_TREE=$(sed -n 's/^dependency-receipt = "\(.*\)"$/\1/p' "$repo/crates/process-guard/Cargo.toml")
PATH="$work/fixture/bin:$PATH" "$work/fixture/scripts/guard-artifact.sh" check-dependencies
must_reject env PATH="$work/fixture/bin:$PATH" EXPECTED_TREE=libc@0.0.0 "$work/fixture/scripts/guard-artifact.sh" check-dependencies
rm "$work/cargo-calls"
PATH="$work/fixture/bin:$PATH" "$work/fixture/scripts/guard-cargo.sh" run \
  --locked -p evorch-core --test fixture --run-ignored only --test-threads 1 --no-tests fail
[[ "$(wc -l <"$work/cargo-calls")" == 3 ]] || fail 'metadata must be reused without a second build'
[[ "$(tail -n1 "$work/cargo-calls")" == nextest\ run* ]] || fail 'binding must precede execution'
[[ "$(cat "$work/fixture/target/debug/evorch-process-guard")" == cargo-owned-sentinel ]] || fail 'Cargo helper was overwritten'
manifest="$work/fixture/target/debug/guard-bundle.json"
"$repo/scripts/guard-artifact.sh" verify "$manifest"
jq -e '.purpose=="development" and .callers[0].role=="core"
  and .callers[0].file=="evorch-core" and (.helper.file|startswith(".evorch-guard/"))' "$manifest" >/dev/null
# Compiler-artifact JSON-lines bind the exact same executable path too.
jq -cn --arg app "$app" '{reason:"compiler-artifact",target:{name:"evorch-core",kind:["bin"]},profile:{test:false},executable:$app}' >"$work/compiler.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/compiler.json"
"$repo/scripts/guard-artifact.sh" verify "$manifest"
# The real GUI is a caller too (role gui), and binding it later into the same directory keeps the
# callers bound before (and a later bind of only the core keeps the GUI).
gui_app="$work/fixture/target/debug/evorch-gui"
cp "$helper" "$gui_app"
jq -cn --arg app "$gui_app" '{reason:"compiler-artifact",target:{name:"evorch-gui",kind:["bin"]},profile:{test:false},executable:$app}' >"$work/compiler-gui.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/compiler-gui.json"
"$repo/scripts/guard-artifact.sh" verify "$manifest"
jq -e '[.callers[] | [.role,.file]] | sort == [["core","evorch-core"],["gui","evorch-gui"]]' "$manifest" >/dev/null
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/compiler.json"
"$repo/scripts/guard-artifact.sh" verify "$manifest"
jq -e '[.callers[] | [.role,.file]] | sort == [["core","evorch-core"],["gui","evorch-gui"]]' "$manifest" >/dev/null
# The core and the GUI ship different guard helpers (other build, same compat identity): binding
# the GUI after the core into one directory keeps the core, because the helper is identified by its
# compat ID, not its file hash. An earlier manifest of an incompatible helper is never overwritten
# when that would drop a bound caller.
alt="$work/alt"; mkdir "$alt"
cp "$helper" "$alt/evorch-process-guard"; chmod u+w "$alt/evorch-process-guard"; printf x >>"$alt/evorch-process-guard"; chmod 0555 "$alt/evorch-process-guard"
jq --arg sha "$(sha256sum "$alt/evorch-process-guard" | cut -d' ' -f1)" --argjson size "$(wc -c <"$alt/evorch-process-guard" | tr -d ' ')" '.helper.sha256=$sha | .helper.size_bytes=$size' "$bundle" >"$alt/guard-bundle.json"
chmod 0444 "$alt/guard-bundle.json"
"$repo/scripts/guard-artifact.sh" verify "$alt/guard-bundle.json"
[[ "$(jq -r .helper.sha256 "$alt/guard-bundle.json")" != "$(jq -r .helper.sha256 "$bundle")" ]] || fail 'second helper must differ'
two="$work/fixture/target/two"; mkdir -p "$two"
cp "$helper" "$two/evorch-core"; cp "$helper" "$two/evorch-gui"
jq -cn --arg app "$two/evorch-core" '{reason:"compiler-artifact",target:{name:"evorch-core",kind:["bin"]},profile:{test:false},executable:$app}' >"$work/two-core.json"
jq -cn --arg app "$two/evorch-gui" '{reason:"compiler-artifact",target:{name:"evorch-gui",kind:["bin"]},profile:{test:false},executable:$app}' >"$work/two-gui.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/two-core.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$alt/guard-bundle.json" --build-metadata "$work/two-gui.json"
"$repo/scripts/guard-artifact.sh" verify "$two/guard-bundle.json"
jq -e --arg sha "$(jq -r .helper.sha256 "$alt/guard-bundle.json")" '([.callers[] | [.role,.file]] | sort) == [["core","evorch-core"],["gui","evorch-gui"]] and .helper.sha256 == $sha' "$two/guard-bundle.json" >/dev/null
# Incompatible earlier manifest: refused when a bound caller would be lost, untouched.
jq '.guard_compat_id = ("f" * 64)' "$two/guard-bundle.json" >"$work/incompatible.json"
chmod 0444 "$work/incompatible.json"; mv -f "$work/incompatible.json" "$two/guard-bundle.json"
before=$(sha256sum "$two/guard-bundle.json")
must_reject "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/two-gui.json"
grep -q 'incompatible guard helper' "$work/rejected.log" || fail 'incompatible rebind must say why'
[[ "$before" == "$(sha256sum "$two/guard-bundle.json")" ]] || fail 'incompatible manifest was overwritten'
# Binding every caller again replaces it: nothing is lost.
cat "$work/two-core.json" "$work/two-gui.json" >"$work/two-both.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$bundle" --build-metadata "$work/two-both.json"
"$repo/scripts/guard-artifact.sh" verify "$two/guard-bundle.json"
jq -e '[.callers[] | [.role,.file]] | sort == [["core","evorch-core"],["gui","evorch-gui"]]' "$two/guard-bundle.json" >/dev/null
# CI binds against the sealed product's distribution bundle, whose recipe names
# the application packages. The development bundle is a different purpose with
# the process-guard-only recipe, so binding must rewrite the recipe too.
dist="$work/dist"
mkdir "$dist"
cp "$helper" "$dist/evorch-process-guard"
cp "$app" "$dist/evorch-core"
jq --arg sha "$(sha256sum "$app" | cut -d' ' -f1)" --argjson size "$(wc -c <"$app" | tr -d ' ')" '
  .purpose = "distribution" | .helper.file = "evorch-process-guard"
  | .helper.build_args = ["build","--locked","--release","-p","evorch-core","-p","process-guard","--bin","evorch-core","--bin","evorch-process-guard"]
  | .callers = [{role:"core",file:"evorch-core",size_bytes:$size,sha256:$sha}]' "$bundle" >"$dist/guard-bundle.json"
chmod 0444 "$dist/guard-bundle.json"
"$repo/scripts/guard-artifact.sh" verify "$dist/guard-bundle.json"
"$repo/scripts/guard-artifact.sh" bind-callers --bundle "$dist/guard-bundle.json" --build-metadata "$work/compiler.json"
"$repo/scripts/guard-artifact.sh" verify "$manifest"
jq -e '.purpose=="development" and .helper.build_args==["build","--locked","--release","-p","process-guard","--bin","evorch-process-guard"]' "$manifest" >/dev/null
chmod u+w "$app"
printf x >>"$app"
must_reject "$repo/scripts/guard-artifact.sh" verify "$manifest"
must_reject env -u EVORCH_PROCESS_GUARD_BUNDLE "$repo/scripts/guard-cargo.sh" run --locked -p tools
must_reject "$repo/scripts/guard-artifact.sh" verify "$work/absent.json"
# Keep the pre-existing ignored-selection requirement when recognizing our wrapper.
definition=$(sed -n '/^ci_selects_ignored()/,/^}/p' "$repo/scripts/tests/test_check_central_files.sh")
eval "$definition"
ci="$work/ci.yml"
printf '%s\n' 'scripts/guard-cargo.sh run -p evorch-core --test fixture --run-ignored only --no-tests fail' >"$ci"
ci_selects_ignored fixture || fail 'wrapper ignored selection was not recognized'
printf '%s\n' 'scripts/guard-cargo.sh run -p evorch-core --test fixture --no-tests fail' >"$ci"
must_reject ci_selects_ignored fixture
printf '%s\n' 'scripts/guard-cargo.sh run -p evorch-core --test fixture --run-ignored only' >"$ci"
must_reject ci_selects_ignored fixture
printf '%s\n' 'scripts/guard-cargo.sh run -p evorch-core --test other --run-ignored only --no-tests fail' >"$ci"
must_reject ci_selects_ignored fixture
echo 'guard delivery, receipt drift, metadata reuse and ignored-selection negatives: passed'
