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
printf '%s|%s|%s|%s\n' "$1 $2" "${CARGO_FORK_GC_PIN_OWNER:-none}" "$PPID" "$$" >>"$FIXTURE_WORK/pin-calls"
case "$1 $2" in
  "tree --color") printf '%s\n' "$EXPECTED_TREE" | tr ' ' '\n' | sed 's/@/ v/';;
  "metadata --locked") printf '{}\n';;
  "nextest list") cat "$FIXTURE_WORK/binaries.json";;
  "nextest run")
    [[ "$*" == *--cargo-metadata* && "$*" == *--binaries-metadata* ]]
    [[ -f "$FIXTURE_WORK/fixture/target/debug/guard-bundle.json" ]]
    # Lifetime cases: report this pid, then wait for the test (fds 8 and 9).
    if [[ -n "${FIXTURE_RUN_BLOCKS:-}" ]]; then
      printf '%s\n' "$$" >&8
      read -r _ <&9
      echo done >&8
    fi
    exit "${FIXTURE_RUN_EXIT:-0}"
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

# GC pin owner hint (turtton cargo fork): which process the guard names, on
# which command, and that this process becomes the test runner.
unset CARGO_FORK_GC_PIN_OWNER __CARGO_FORK_DEFAULTS_OPT_OUT
mkdir -p "$work/home-on/targets" "$work/home-off/targets" "$work/darwin-bin" "$work/guard-tmp"
touch "$work/home-on/targets/.cargo-gc-early-release"
printf '#!/usr/bin/env bash\necho Darwin\n' >"$work/darwin-bin/uname"
chmod +x "$work/darwin-bin/uname"
guard="$work/fixture/scripts/guard-cargo.sh"
guard_run=("$guard" run --locked -p evorch-core --test fixture)
# Runs `env <args...>` in the background so that the pid of the guard is known.
guard_call() {
  : >"$work/pin-calls"
  local status=0
  env TMPDIR="$work/guard-tmp" PATH="$work/fixture/bin:$PATH" "$@" &
  guard_pid=$!
  wait "$guard_pid" || status=$?
  return "$status"
}
# call <command> <field>: 2 = hint, 3 = parent pid, 4 = pid
call() { awk -F'|' -v command="$1" -v field="$2" '$1 == command { print $field }' "$work/pin-calls"; }
calls() { cut -d'|' -f1 "$work/pin-calls" | paste -sd,; }
hints() { cut -d'|' -f2 "$work/pin-calls" | paste -sd,; }
run_calls='metadata --locked,nextest list,nextest run'
# The runner is the guard's direct child that listed: the listing was its child
# and the run has its pid.
assert_runner() {
  local runner
  runner=$(call 'nextest list' 3)
  [[ "$(calls)" == "$run_calls" ]] || fail "unexpected calls: $(calls)"
  [[ "$runner" != "$guard_pid" && "$(call 'nextest run' 4)" == "$runner" && "$(call 'nextest run' 3)" == "$guard_pid" ]] ||
    fail 'the listing shell must exec the runner under the guard'
}
# The fork decides about the opt-out; the guard passes the same hint for any value.
for opt_out in unset 0 1; do
  setting=()
  [[ $opt_out == unset ]] || setting=("__CARGO_FORK_DEFAULTS_OPT_OUT=$opt_out")
  guard_call CARGO_HOME="$work/home-on" "${setting[@]}" "${guard_run[@]}"
  assert_runner
  [[ "$(hints)" == "none,$(call 'nextest list' 3),none" ]] ||
    fail "the hint must name the runner, on the listing only (opt-out $opt_out): $(hints)"
done
[[ -z "$(ls -A "$work/guard-tmp")" ]] || fail 'the guard left its temporary metadata behind'
# Without the marker, or off Linux: no hint.
guard_call CARGO_HOME="$work/home-off" "${guard_run[@]}"
assert_runner
[[ "$(hints)" == none,none,none ]] || fail "hint without the marker: $(hints)"
guard_call CARGO_HOME="$work/home-on" PATH="$work/darwin-bin:$work/fixture/bin:$PATH" "${guard_run[@]}"
assert_runner
[[ "$(hints)" == none,none,none ]] || fail "hint off Linux: $(hints)"
# The status of the runner is the status of the guard.
status=0
guard_call CARGO_HOME="$work/home-on" FIXTURE_RUN_EXIT=100 "${guard_run[@]}" || status=$?
[[ $status == 100 ]] || fail "runner status was not passed on: $status"
# A lone prepare and caller-provided metadata stay in the guard's shell, without
# a hint (also when the environment has a variable of the guard's own name).
guard_call CARGO_HOME="$work/home-on" pin_owner=1 "$guard" prepare "$work/prepared" --locked -p evorch-core
[[ "$(calls)" == 'metadata --locked,nextest list' && "$(hints)" == none,none ]] || fail "prepare changed: $(calls) $(hints)"
[[ "$(call 'nextest list' 3)" == "$guard_pid" ]] || fail 'prepare must list from the guard shell'
guard_call CARGO_HOME="$work/home-on" pin_owner=1 "$guard" run \
  --cargo-metadata "$work/prepared/cargo.json" --binaries-metadata "$work/prepared/default-binaries.json"
[[ "$(calls)" == 'nextest run' && "$(hints)" == none ]] || fail "external metadata path changed: $(calls) $(hints)"
[[ "$(call 'nextest run' 3)" == "$guard_pid" ]] || fail 'external metadata must not replace the guard shell'

# Lifetime: the runner outlives a killed guard, and a kill of the whole job ends
# everything. Every process below the guard holds fd 8, so its end of file means
# that they are all gone.
mkfifo "$work/runner-out" "$work/runner-in"
start_blocked_run() { # start_blocked_run [setsid]
  : >"$work/pin-calls"
  env TMPDIR="$work/guard-tmp" PATH="$work/fixture/bin:$PATH" CARGO_HOME="$work/home-on" FIXTURE_RUN_BLOCKS=1 \
    "$@" "${guard_run[@]}" >/dev/null 8>"$work/runner-out" 9<"$work/runner-in" &
  guard_pid=$!
  exec 6<"$work/runner-out" 7>"$work/runner-in"
  read -r runner <&6 || fail 'the guard ended before the run'
  [[ "$runner" == "$(call 'nextest list' 2)" ]] || fail 'the runner is not the process named to the listing'
}
kill_and_reap() { # kill_and_reap <kill target>
  kill -KILL -- "$1"
  local status=0
  wait "$guard_pid" 2>/dev/null || status=$? # bash reports the kill on stderr
  [[ $status == 137 ]] || fail "guard was not killed: $status"
}
start_blocked_run
kill_and_reap "$guard_pid"
echo go >&7
read -r word <&6 && [[ $word == done ]] || fail 'the runner did not survive the guard'
if read -r _ <&6; then fail 'a process outlived the run'; fi
exec 6<&- 7>&-
start_blocked_run setsid
kill_and_reap "-$guard_pid"
if read -r _ <&6; then fail 'the runner survived the kill of its job'; fi
exec 6<&- 7>&-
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
# bind-callers rules (the table is in scripts/guard-artifact.sh): every combination of an earlier
# manifest (compatible helper of another build / incompatible), its recorded caller (valid /
# rebuilt / missing) and whether this bind names that caller again, for each input bundle.
bind_rules() {
  local input=$1 tag=$2 src alt="$work/alt-$2" before
  src="$(dirname "$input")/$(jq -r .helper.file "$input")"
  # The helper of another build: same compat identity, other file; a plain test-helper bundle
  # without callers, whatever kind of bundle `input` is.
  mkdir "$alt"
  cp "$src" "$alt/evorch-process-guard"; chmod u+w "$alt/evorch-process-guard"
  printf x >>"$alt/evorch-process-guard"; chmod 0555 "$alt/evorch-process-guard"
  jq --arg sha "$(sha256sum "$alt/evorch-process-guard" | cut -d' ' -f1)" --argjson size "$(wc -c <"$alt/evorch-process-guard" | tr -d ' ')" \
    '.purpose = "test-helper" | .callers = [] | .helper.file = "evorch-process-guard" | .helper.sha256 = $sha | .helper.size_bytes = $size
     | .helper.build_args = (if .helper.profile == "release" then ["build","--locked","--release","-p","process-guard","--bin","evorch-process-guard"] else ["build","--locked","-p","process-guard","--bin","evorch-process-guard"] end)' "$input" >"$alt/guard-bundle.json"
  chmod 0444 "$alt/guard-bundle.json"
  "$repo/scripts/guard-artifact.sh" verify "$alt/guard-bundle.json"
  [[ "$(jq -r .helper.sha256 "$alt/guard-bundle.json")" != "$(jq -r .helper.sha256 "$input")" ]] || fail 'second helper must differ'
  local d meta_core meta_gui meta_both
  meta_core="$work/$tag-core.json"; meta_gui="$work/$tag-gui.json"; meta_both="$work/$tag-both.json"
  # <dir>: the directory of the case; the core was bound with the input helper first.
  fresh_case() {
    d="$work/fixture/target/$tag-$1"; mkdir -p "$d"
    cp "$src" "$d/evorch-core"; cp "$src" "$d/evorch-gui"
    jq -cn --arg app "$d/evorch-core" '{reason:"compiler-artifact",target:{name:"evorch-core",kind:["bin"]},profile:{test:false},executable:$app}' >"$meta_core"
    jq -cn --arg app "$d/evorch-gui" '{reason:"compiler-artifact",target:{name:"evorch-gui",kind:["bin"]},profile:{test:false},executable:$app}' >"$meta_gui"
    cat "$meta_core" "$meta_gui" >"$meta_both"
    "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$input" --build-metadata "$meta_core"
  }
  roles() { jq -c '[.callers[].role] | sort' "$d/guard-bundle.json"; }
  incompatible() {
    jq '.guard_compat_id = ("f" * 64)' "$d/guard-bundle.json" >"$work/incompatible.json"
    chmod 0444 "$work/incompatible.json"; mv -f "$work/incompatible.json" "$d/guard-bundle.json"
  }
  rebuilt() { chmod u+w "$d/evorch-core"; printf x >>"$d/evorch-core"; }
  refused() { # <metadata> <bundle>
    before=$(sha256sum "$d/guard-bundle.json")
    must_reject "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$2" --build-metadata "$1"
    grep -q 'incompatible guard helper' "$work/rejected.log" || fail "refusal must say why ($tag $d)"
    [[ "$before" == "$(sha256sum "$d/guard-bundle.json")" ]] || fail "refused bind changed the manifest ($tag $d)"
  }
  # compatible | valid | not named again: kept, under the new helper.
  fresh_case compat-keep
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$alt/guard-bundle.json" --build-metadata "$meta_gui"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["core","gui"]' ]] || fail "compatible valid caller was dropped ($tag)"
  [[ "$(jq -r .helper.sha256 "$d/guard-bundle.json")" == "$(jq -r .helper.sha256 "$alt/guard-bundle.json")" ]] || fail 'helper not switched'
  # compatible | valid | named again: replaced by the new record.
  fresh_case compat-again
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$alt/guard-bundle.json" --build-metadata "$meta_both"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["core","gui"]' ]] || fail "compatible rebind lost a caller ($tag)"
  # compatible | rebuilt: dropped.
  fresh_case compat-rebuilt; rebuilt
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$alt/guard-bundle.json" --build-metadata "$meta_gui"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["gui"]' ]] || fail "rebuilt caller was kept ($tag)"
  # compatible | missing: dropped.
  fresh_case compat-missing; rm -f "$d/evorch-core"
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$alt/guard-bundle.json" --build-metadata "$meta_gui"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["gui"]' ]] || fail "missing caller was kept ($tag)"
  # incompatible | valid | not named again, and named again (the unchanged ELF): refused, untouched.
  fresh_case incompat-valid; incompatible
  refused "$meta_gui" "$input"
  refused "$meta_both" "$input"
  refused "$meta_core" "$input"
  # incompatible | rebuilt: dropped, replaced (the rebuilt ELF named again is the normal flow).
  fresh_case incompat-rebuilt; incompatible; rebuilt
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$input" --build-metadata "$meta_both"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["core","gui"]' ]] || fail "rebuilt callers not rebound over an incompatible manifest ($tag)"
  # incompatible | missing: dropped, replaced.
  fresh_case incompat-missing; incompatible; rm -f "$d/evorch-core"
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$input" --build-metadata "$meta_gui"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["gui"]' ]] || fail "missing caller was kept over an incompatible manifest ($tag)"
  # unreadable earlier manifest: nothing recorded, replaced.
  fresh_case unreadable; printf 'not json' >"$d/guard-bundle.json.new"; chmod 0444 "$d/guard-bundle.json.new"; mv -f "$d/guard-bundle.json.new" "$d/guard-bundle.json"
  "$repo/scripts/guard-artifact.sh" bind-callers --bundle "$input" --build-metadata "$meta_gui"
  "$repo/scripts/guard-artifact.sh" verify "$d/guard-bundle.json"
  [[ "$(roles)" == '["gui"]' ]] || fail "unreadable manifest was not replaced ($tag)"
}
bind_rules "$bundle" test-helper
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
bind_rules "$dist/guard-bundle.json" dist-core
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
echo 'guard delivery, receipt drift, metadata reuse, GC pin owner and ignored-selection negatives: passed'
