#!/usr/bin/env bash
# Fixture tests for nix/pod/setup.sh: the account check of the login, the
# config it writes, and the creation of the first thread against a mock of the
# core's Web API (socat + jq; the replies have the shape of
# crates/workbench-protocol/tests/golden).
#
# Needs jq, socat, curl and nix-instantiate on PATH (or NIX_BIN_DIR).
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
pod="$here/nix/pod"
[[ -z "${NIX_BIN_DIR:-}" ]] || PATH="$NIX_BIN_DIR:$PATH"
work=$(mktemp -d)
mock_pid=""
cleanup() {
  [[ -z "$mock_pid" ]] || kill "$mock_pid" 2> /dev/null || true
  chmod -R u+w "$work" 2> /dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

bridge="/nix/store/00000000000000000000000000000000-evorch-claude-agent-sdk-bridge-0.0.1"
home="$work/home"
mkdir -p "$home/.config/evorch" "$home/.local/state/evorch-pod" "$home/src/evorch" "$work/mock"
chmod 700 "$home/.config/evorch"
printf 'version = 3\n[core]\nidle_grace_secs = 315360000\n' > "$home/.config/evorch/config.toml"
project="$home/src/evorch"

# ---- the mock of the Web API -----------------------------------------------
# State: $work/mock/threads.json  [{id, submission}], the sends in $work/mock/sends.log,
# the project registered when $work/mock/project exists, $work/mock/fail makes
# resolve_project answer `internal`, $work/mock/send-mode steers send_chat.
cat > "$work/mock/handler.sh" << 'HANDLER'
#!/usr/bin/env bash
dir=$MOCK_DIR
read -r _ path _
length=0
while IFS= read -r line; do
  line=${line%$'\r'}
  [[ -n "$line" ]] || break
  case "${line,,}" in content-length:*) length=${line#*:} ;; esac
done
reply() {
  printf 'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#1}" "$1"
}
if [[ "$path" == /api/v1/health ]]; then
  reply '{"status":"ok","hello":{"instance_epoch":"'"$(cat "$dir/epoch" 2> /dev/null || echo 1)"'","status":{"state":"ready"}}}'
  exit 0
fi
body=$(head -c "${length// /}")
rid=$(jq -r .request_id <<< "$body")
op=$(jq -r .payload.payload.type <<< "$body")
echo "$op" >> "$dir/requests.log"
envelope() { jq -cn --arg rid "$rid" --argjson p "$1" '{request_id: $rid, status: "success", payload: $p}'; }
case "$op" in
  resolve_project)
    if [[ -e "$dir/fail" ]]; then
      reply "$(jq -cn --arg rid "$rid" '{request_id: $rid, status: "error", payload: {code: "internal", message: "boom", retry: "same_request"}}')"
    elif [[ -e "$dir/project" ]]; then
      reply "$(envelope '{"type":"command","payload":{"disposition":"accepted","result":{"type":"conversation","payload":{"type":"project_resolved","payload":{"project":"proj-1"}}}}}')"
    else
      reply "$(jq -cn --arg rid "$rid" '{request_id: $rid, status: "error", payload: {code: "not_found", message: "project is not registered with this core", retry: "never"}}')"
    fi
    ;;
  send_chat)
    payload=$(jq -c '.payload.payload.payload' <<< "$body")
    echo "$payload" >> "$dir/sends.log"
    thread=$(jq -r .thread <<< "$payload")
    submission=$(jq -r .submission_id <<< "$payload")
    mode=$(cat "$dir/send-mode" 2> /dev/null || echo ok)
    if [[ "$mode" == refuse ]]; then
      reply "$(jq -cn --arg rid "$rid" '{request_id: $rid, status: "error", payload: {code: "invalid_request", message: "refused", retry: "never"}}')"
      exit 0
    fi
    # A repeat of a submission that was applied changes nothing.
    disposition=already_applied
    if ! jq -e --arg s "$submission" 'any(.[]; .submission == $s)' "$dir/threads.json" > /dev/null; then
      jq --arg t "$thread" --arg s "$submission" '. + [{id: $t, submission: $s}]' "$dir/threads.json" > "$dir/threads.tmp"
      mv "$dir/threads.tmp" "$dir/threads.json"
      disposition=accepted
    fi
    if [[ "$mode" == lose-reply ]]; then
      rm -f "$dir/send-mode"
      reply "$(jq -cn --arg rid "$rid" '{request_id: $rid, status: "error", payload: {code: "internal", message: "reply lost", retry: "same_request"}}')"
      exit 0
    fi
    reply "$(envelope "$(jq -cn --arg d "$disposition" --arg s "$submission" '{type: "command", payload: {disposition: $d, run_id: "run-1", submission_id: $s}}')")"
    ;;
  *)
    reply "$(jq -cn --arg rid "$rid" '{request_id: $rid, status: "error", payload: {code: "invalid_request", message: "unknown", retry: "never"}}')"
    ;;
esac
HANDLER
chmod +x "$work/mock/handler.sh"

port=$((20000 + RANDOM % 20000))
MOCK_DIR="$work/mock" socat TCP-LISTEN:"$port",bind=127.0.0.1,reuseaddr,fork EXEC:"$work/mock/handler.sh" &
mock_pid=$!
for _ in $(seq 50); do
  curl -fsS "http://127.0.0.1:$port/api/v1/health" > /dev/null 2>&1 && break
  sleep 0.1
done

# The CLI of the pod: the first thread must not go through it (a run it starts
# ends when it returns), so a call is recorded and fails the test.
cat > "$work/fake-cli" << 'CLI'
#!/usr/bin/env bash
echo "$*" >> "$MOCK_DIR/cli.log"
exit 1
CLI
chmod +x "$work/fake-cli"

run_setup() {
  env HOME="$home" EVORCH_POD_ETC="$work/etc" EVORCH_POD_STATE_DIR="$home/.local/state/evorch-pod" \
    EVORCH_POD_WEB="http://127.0.0.1:$port" EVORCH_SDK_BRIDGE="$bridge" EVORCH_POD_CLI="$work/fake-cli" \
    SETUP_CONFIG_DIR="$home/.config/evorch" SETUP_STORE="$home/.local/share/evorch/claude-profile" \
    SETUP_PROJECT_ROOT="$project" MOCK_DIR="$work/mock" \
    bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh" "$pod/setup.sh")" bash "$@"
}

reset_mock() {
  rm -f "$work/mock"/{project,fail,cli.log,send-mode,sends.log,requests.log} "$home/.local/state/evorch-pod"/{bootstrap.attempt,bootstrap.pending,bootstrap-thread}
  echo '[]' > "$work/mock/threads.json"
}
cli_calls() { { cat "$work/mock/cli.log" 2> /dev/null || true; } | wc -l; }
state="$home/.local/state/evorch-pod"

# ---- the account and the store ----------------------------------------------
digest() { printf 'acct-%s\n' "$(printf '%s\0%s' "$1" "$2" | sha256sum | cut -c1-32)"; }
make_login() {
  # make_login <dir> <account-uuid> <organization-uuid>
  mkdir -p "$1"
  chmod 700 "$1"
  echo '{"claudeAiOauth":{"accessToken":"zq-synthetic-7731"}}' > "$1/.credentials.json"
  jq -cn --arg a "$2" --arg o "$3" '{oauthAccount: {accountUuid: $a, organizationUuid: $o}}' > "$1/.claude.json"
}
store="$home/.local/share/evorch/claude-profile"

make_login "$state/login-1" AAAA-1111 ORG-2222
run_setup adopt-login "$state/login-1" > "$work/out" 2>&1 || fail "first login failed: $(cat "$work/out")"
want=$(digest aaaa-1111 org-2222)
grep -q "expected_account = \"$want\"" "$home/.config/evorch/config.toml" || fail "expected_account is not $want"
grep -q "bundle = \"$bridge\"" "$home/.config/evorch/config.toml" || fail "bundle path not written"
for role in orchestrator worker explorer reviewer planner advisor web_researcher; do
  grep -q "^\[\[routing.routes.$role\]\]" "$home/.config/evorch/config.toml" || fail "no route for $role"
done
[[ "$(stat -c %a "$store")" == 700 ]] || fail "store mode is $(stat -c %a "$store")"
[[ "$(ls -A "$store")" == ".credentials.json" ]] || fail "store holds: $(ls -A "$store")"
[[ "$(stat -c %a "$store/.credentials.json")" == 600 ]] || fail "credentials mode is $(stat -c %a "$store/.credentials.json")"
[[ ! -e "$state/login-1" ]] || fail "scratch kept after adoption"
grep -rq zq-synthetic-7731 "$home/.config/evorch" && fail "credentials leaked into the config directory"

config_before=$(cat "$home/.config/evorch/config.toml")
creds_before=$(cat "$store/.credentials.json")
make_login "$state/login-2" bbbb-3333 org-2222
echo '{"claudeAiOauth":{"accessToken":"another"}}' > "$state/login-2/.credentials.json"
if run_setup adopt-login "$state/login-2" > "$work/out" 2>&1; then fail "another account was adopted"; fi
grep -q "another account" "$work/out" || fail "no explanation for the refused account: $(cat "$work/out")"
[[ "$(cat "$home/.config/evorch/config.toml")" == "$config_before" ]] || fail "config changed by a refused login"
[[ "$(cat "$store/.credentials.json")" == "$creds_before" ]] || fail "store changed by a refused login"
[[ ! -e "$state/login-2" ]] || fail "scratch of the refused login kept"

make_login "$state/login-3" AAAA-1111 ORG-2222
echo '{"claudeAiOauth":{"accessToken":"refreshed"}}' > "$state/login-3/.credentials.json"
run_setup adopt-login "$state/login-3" > "$work/out" 2>&1 || fail "same-account login refused: $(cat "$work/out")"
grep -q refreshed "$store/.credentials.json" || fail "same-account login did not replace the credentials"
[[ "$(cat "$home/.config/evorch/config.toml")" == "$config_before" ]] || fail "config changed by a same-account login"
[[ "$(ls -A "$store")" == ".credentials.json" ]] || fail "store holds: $(ls -A "$store")"

# Another profile that comes first in the config and names a different account
# (or the same store) must never decide what the Claude store may hold.
cp "$home/.config/evorch/config.toml" "$work/config.single"
cp "$store/.credentials.json" "$work/creds.single"
other=$(digest bbbb-3333 org-2222)
{
  printf 'version = 3\n[providers.other]\ntype = "anthropic-subscription"\n'
  printf 'sdk_live = { bundle = "/nix/store/x-bridge", store = "/elsewhere", expected_account = "%s" }\n' "$other"
  cat "$work/config.single"
} > "$home/.config/evorch/config.toml"
config_multi=$(cat "$home/.config/evorch/config.toml")
make_login "$state/login-4" bbbb-3333 org-2222
echo '{"claudeAiOauth":{"accessToken":"intruder"}}' > "$state/login-4/.credentials.json"
if run_setup adopt-login "$state/login-4" > "$work/out" 2>&1; then fail "(m) another account was adopted next to a profile naming it"; fi
[[ "$(cat "$store/.credentials.json")" == "$(cat "$work/creds.single")" ]] || fail "(m) the store was replaced"
[[ "$(cat "$home/.config/evorch/config.toml")" == "$config_multi" ]] || fail "(m) the config changed"
[[ ! -e "$state/login-4" ]] || fail "(m) scratch of the refused login kept"

# No Claude profile to compare with, but the store already holds credentials.
printf 'version = 3\n[providers.other]\nsdk_live = { bundle = "b", store = "/elsewhere", expected_account = "%s" }\n' "$other" > "$home/.config/evorch/config.toml"
config_noclaude=$(cat "$home/.config/evorch/config.toml")
make_login "$state/login-5" bbbb-3333 org-2222
if run_setup adopt-login "$state/login-5" > "$work/out" 2>&1; then fail "(m) credentials replaced without a binding to check"; fi
[[ "$(cat "$store/.credentials.json")" == "$(cat "$work/creds.single")" ]] || fail "(m) the store was replaced without a binding"
[[ "$(cat "$home/.config/evorch/config.toml")" == "$config_noclaude" ]] || fail "(m) the config changed without a binding"

# Another profile that names this very store.
{
  printf 'version = 3\n[providers.other]\nsdk_live = { bundle = "b", store = "%s", expected_account = "%s" }\n' "$store" "$other"
  cat "$work/config.single"
} > "$home/.config/evorch/config.toml"
make_login "$state/login-6" AAAA-1111 ORG-2222
if run_setup adopt-login "$state/login-6" > "$work/out" 2>&1; then fail "(m) a store shared with another profile was accepted"; fi
cp "$work/config.single" "$home/.config/evorch/config.toml"
rm -rf "$state/login-6"

# (n) interrupted just before the credentials are renamed into the store: the old
# file stays, and nothing the backend does not allow appears in the store.
mkdir -p "$work/shims"
cat > "$work/shims/mv" << SHIM
#!/usr/bin/env bash
real=\$(PATH="\$REAL_PATH" command -v mv)
case "\$*" in
  *"/claude-profile/.credentials.json"*) kill -KILL "\$PPID"; exit 1 ;;
esac
exec "\$real" "\$@"
SHIM
chmod +x "$work/shims/mv"
make_login "$state/login-7" AAAA-1111 ORG-2222
echo '{"claudeAiOauth":{"accessToken":"never-lands"}}' > "$state/login-7/.credentials.json"
( export REAL_PATH="$PATH" PATH="$work/shims:$PATH"; run_setup adopt-login "$state/login-7" ) > "$work/out" 2>&1 && fail "(n) the interrupted run did not die"
[[ "$(cat "$store/.credentials.json")" == "$(cat "$work/creds.single")" ]] || fail "(n) the old credentials changed"
[[ "$(ls -A "$store")" == ".credentials.json" ]] || fail "(n) the store holds: $(ls -A "$store")"
run_setup adopt-login "$state/login-7" > "$work/out" 2>&1 || fail "(n) rerun failed: $(cat "$work/out")"
grep -q never-lands "$store/.credentials.json" || fail "(n) rerun did not install the credentials"
[[ "$(ls -A "$store")" == ".credentials.json" ]] || fail "(n) the store holds: $(ls -A "$store")"
cp "$work/creds.single" "$store/.credentials.json"

# ---- the config is read as TOML, not as text ---------------------------------
adopt_n=0
adopt() {
  # adopt <account-uuid> <organization-uuid>: a login with a token of its own
  adopt_n=$((adopt_n + 1))
  make_login "$state/login-x$adopt_n" "$1" "$2"
  echo "{\"claudeAiOauth\":{\"accessToken\":\"tok-$adopt_n\"}}" > "$state/login-x$adopt_n/.credentials.json"
  run_setup adopt-login "$state/login-x$adopt_n" > "$work/out" 2>&1
}
cfg="$home/.config/evorch/config.toml"
empty_store() {
  rm -rf "$store"
  mkdir -p "$(dirname "$store")"
  mkdir -m 700 "$store"
}
old_store() {
  empty_store
  echo '{"claudeAiOauth":{"accessToken":"old"}}' > "$store/.credentials.json"
}
toml_json() {
  nix-instantiate --store dummy:// --eval --strict --json --argstr cfg "$cfg" \
    --expr '{ cfg }: builtins.fromTOML (builtins.readFile cfg)'
}
other=$(digest bbbb-3333 org-2222)
claude_live() { printf '[providers.claude]\ntype = "anthropic-subscription"\nsdk_live = { bundle = "%s", store = "%s", expected_account = "%s" }\n' "$bridge" "$store" "$1"; }

# (o) an existing profile without sdk_live next to an empty store is not a first
# login: refused, config and store untouched. The same empty store with a
# properly bound profile is accepted.
printf 'version = 3\n[providers.claude]\ntype = "anthropic-subscription"\nmodels = ["m"]\ndefault_model = "m"\n' > "$cfg"
cp "$cfg" "$work/cfg.before"
empty_store
adopt aaaa-1111 org-2222 && fail "(o) a profile without sdk_live took a login"
cmp -s "$cfg" "$work/cfg.before" || fail "(o) the config changed"
[[ -z "$(ls -A "$store")" ]] || fail "(o) the store holds: $(ls -A "$store")"
{ printf 'version = 3\n'; claude_live "$want"; } > "$cfg"
empty_store
adopt aaaa-1111 org-2222 || fail "(o) a bound profile with an empty store was refused: $(cat "$work/out")"
grep -q "tok-" "$store/.credentials.json" || fail "(o) the credentials were not stored"
[[ "$(toml_json | jq -r .providers.claude.sdk_live.expected_account)" == "$want" ]] || fail "(o) expected_account changed"

# (p) comments never decide: the real value is A with B in a trailing comment, and
# the other way round; another profile's comment naming the store is no sharing.
{
  printf 'version = 3\n# expected_account = "%s"\n' "$other"
  printf '[providers.claude]\ntype = "anthropic-subscription"\n'
  printf 'sdk_live = { bundle = "%s", store = "%s", expected_account = "%s" } # expected_account = "%s"\n' "$bridge" "$store" "$want" "$other"
  printf '[providers.side]\ntype = "openai"\n# store = "%s"\n' "$store"
} > "$cfg"
old_store
adopt bbbb-3333 org-2222 && fail "(p) the account in the comment was taken as the binding"
grep -q old "$store/.credentials.json" || fail "(p) the old credentials were replaced"
adopt aaaa-1111 org-2222 || fail "(p) the real account was refused: $(cat "$work/out")"
grep -q tok- "$store/.credentials.json" || fail "(p) credentials of the real account not stored"
{
  printf 'version = 3\n# expected_account = "%s"\n' "$want"
  printf '[providers.claude]\ntype = "anthropic-subscription"\n'
  printf 'sdk_live = { bundle = "%s", store = "%s", expected_account = "%s" } # expected_account = "%s"\n' "$bridge" "$store" "$other" "$want"
} > "$cfg"
old_store
adopt aaaa-1111 org-2222 && fail "(p) the account of a comment was accepted"
grep -q old "$store/.credentials.json" || fail "(p) the old credentials were replaced (comment case)"

# (q) a first login creates the profile; the values are read back from the TOML.
printf 'version = 3\n[core]\nidle_grace_secs = 315360000\n' > "$cfg"
empty_store
adopt aaaa-1111 org-2222 || fail "(q) first login refused: $(cat "$work/out")"
[[ "$(toml_json | jq -r '[.providers.claude.sdk_live.store, .providers.claude.sdk_live.expected_account, .providers.claude.sdk_live.bundle] | join(" ")')" == "$store $want $bridge" ]] ||
  fail "(q) the created profile has other values: $(toml_json | jq -c .providers.claude)"
adopt aaaa-1111 org-2222 || fail "(q) the same account was refused a second time: $(cat "$work/out")"
adopt bbbb-3333 org-2222 && fail "(q) another account replaced the created binding"

# (r) the same binding written as sub-tables with a quoted key.
{
  printf 'version = 3\n[providers."claude"]\ntype = "anthropic-subscription"\n[providers."claude".sdk_live]\n'
  printf 'bundle = "%s"\nstore = "%s"\nexpected_account = "%s"\n' "$bridge" "$store" "$want"
} > "$cfg"
old_store
adopt bbbb-3333 org-2222 && fail "(r) another account was accepted (sub-tables)"
adopt aaaa-1111 org-2222 || fail "(r) the bound account was refused (sub-tables): $(cat "$work/out")"

# (s) not a configuration setup can read: refused, nothing changed.
for bad in 'version = 3\n[providers.claude\n' 'version = 3\nversion = 4\n' 'version = 3\ninclude = ["more.toml"]\n'; do
  printf '%b' "$bad" > "$cfg"
  cp "$cfg" "$work/cfg.before"
  empty_store
  adopt aaaa-1111 org-2222 && fail "(s) accepted: $bad"
  cmp -s "$cfg" "$work/cfg.before" || fail "(s) config changed: $bad"
  [[ -z "$(ls -A "$store")" ]] || fail "(s) store changed: $bad"
done

# (t) an explicit backend on the Claude profile, or another profile whose
# backend.live uses this store.
{ printf 'version = 3\n[providers.claude]\ntype = "anthropic-subscription"\nbackend = { type = "agent-sdk" }\n'
  printf 'sdk_live = { bundle = "%s", store = "%s", expected_account = "%s" }\n' "$bridge" "$store" "$want"; } > "$cfg"
old_store
adopt aaaa-1111 org-2222 && fail "(t) an explicit backend was accepted"
{ printf 'version = 3\n'; claude_live "$want"
  printf '[providers.side]\ntype = "anthropic-subscription"\nbackend = { type = "agent-sdk", live = { bundle = "b", store = "%s", expected_account = "x" } }\n' "$store"; } > "$cfg"
adopt aaaa-1111 org-2222 && fail "(t) a store shared through backend.live was accepted"
grep -q old "$store/.credentials.json" || fail "(t) the old credentials were replaced"

# (u) configure alone passes the same check.
{ printf 'version = 3\n'; claude_live "$want"; } > "$cfg"
cp "$cfg" "$work/cfg.before"
run_setup configure "$other" > "$work/out" 2>&1 && fail "(u) configure accepted another account"
cmp -s "$cfg" "$work/cfg.before" || fail "(u) configure changed the config"
run_setup configure "$want" > "$work/out" 2>&1 || fail "(u) configure of the bound account failed: $(cat "$work/out")"
cp "$cfg" "$work/cfg.once"
run_setup configure "$want" > "$work/out" 2>&1 || fail "(u) second configure failed"
cmp -s "$cfg" "$work/cfg.once" || fail "(u) configure is not idempotent"
for role in orchestrator worker explorer reviewer planner advisor web_researcher; do
  [[ "$(toml_json | jq -r --arg r "$role" '.routing.routes[$r][0].profile')" == claude ]] || fail "(u) no route for $role"
done

# (v) a store that can be written to but not listed is not an empty store: with
# no profile to bind to, setup stops before it changes the config or the store.
printf 'version = 3\n[core]\nidle_grace_secs = 315360000\n' > "$cfg"
cp "$cfg" "$work/cfg.before"
empty_store
chmod 0300 "$store"
if touch "$store/probe"; then rm -f "$store/probe"; else fail "(v) the fixture store is not writable"; fi
if ls -A "$store" > /dev/null 2>&1; then
  echo "SKIP (v): the store can be listed here (running as root?)"
else
  adopt aaaa-1111 org-2222 && fail "(v) a store that cannot be listed took a login"
  grep -q 'cannot list' "$work/out" || fail "(v) no explanation: $(cat "$work/out")"
  cmp -s "$cfg" "$work/cfg.before" || fail "(v) the config changed"
  [[ "$(stat -c %a "$store")" == 300 ]] || fail "(v) the store mode changed"
  run_setup configure "$want" > "$work/out" 2>&1 && fail "(v) configure went on with a store that cannot be listed"
  cmp -s "$cfg" "$work/cfg.before" || fail "(v) configure changed the config"
  chmod 0700 "$store"
  [[ -z "$(ls -A "$store")" ]] || fail "(v) the store holds: $(ls -A "$store")"
fi
chmod 0700 "$store"

# Put the single-profile config back for the tests below.
cp "$work/config.single" "$cfg"
old_store
cp "$work/creds.single" "$store/.credentials.json"

# A bundle path of an older image is the only thing configure rewrites.
sed -i "s#bundle = \"$bridge\"#bundle = \"/nix/store/11111111111111111111111111111111-evorch-claude-agent-sdk-bridge-0.0.0\"#" "$home/.config/evorch/config.toml"
run_setup configure "$want" > "$work/out" 2>&1 || fail "configure failed"
[[ "$(cat "$home/.config/evorch/config.toml")" == "$config_before" ]] || fail "configure did not restore the bundle path"

# The old bundle path also stands in another profile (as its bundle and as a
# store) and in a comment: only [providers.claude].sdk_live.bundle changes, for
# the inline form and for the sub-table form.
old_bundle="/nix/store/11111111111111111111111111111111-evorch-claude-agent-sdk-bridge-0.0.0"
others_of_old() {
  printf '# bundle = "%s"\n[providers.side]\ntype = "anthropic-subscription"\n' "$old_bundle"
  printf 'sdk_live = { bundle = "%s", store = "%s", expected_account = "x" }\n' "$old_bundle" "$old_bundle"
  printf '[providers.third]\ntype = "openai"\nnote = "%s"\n' "$old_bundle"
}
for form in inline subtable; do
  if [[ "$form" == inline ]]; then
    { printf 'version = 3\n'; others_of_old; printf '[providers.claude]\ntype = "anthropic-subscription"\n'
      printf 'sdk_live = { bundle = "%s", store = "%s", expected_account = "%s" }\n' "$old_bundle" "$store" "$want"; } > "$cfg"
  else
    { printf 'version = 3\n[providers.claude]\ntype = "anthropic-subscription"\n[providers.claude.sdk_live]\n'
      printf 'bundle = "%s"\nstore = "%s"\nexpected_account = "%s"\n' "$old_bundle" "$store" "$want"; others_of_old; } > "$cfg"
  fi
  toml_json | jq -S 'del(.providers.claude)' > "$work/others.before"
  grep -c "\"$old_bundle\"" "$cfg" > "$work/count.before"
  run_setup configure "$want" > "$work/out" 2>&1 || fail "($form) configure refused with the old path elsewhere: $(cat "$work/out")"
  [[ "$(toml_json | jq -r .providers.claude.sdk_live.bundle)" == "$bridge" ]] || fail "($form) the claude bundle was not replaced"
  [[ "$(toml_json | jq -S 'del(.providers.claude) | del(.routing)')" == "$(jq 'del(.routing)' "$work/others.before")" ]] || fail "($form) something besides the claude bundle changed"
  [[ "$(grep -c "\"$old_bundle\"" "$cfg")" == "$(($(cat "$work/count.before") - 1))" ]] || fail "($form) the old path was not kept everywhere else"
  grep -q "^# bundle = \"$old_bundle\"" "$cfg" || fail "($form) the comment changed"
done
cp "$work/config.single" "$cfg"

# ---- the first thread -------------------------------------------------------
sends() { { cat "$work/mock/sends.log" 2> /dev/null || true; } | wc -l; }
thread_count() { jq length "$work/mock/threads.json"; }

# (1) The thread is made by send_chat on the resolved project, with a new thread
#     id and a submission id, the CLI is not called, and the id is recorded.
reset_mock
touch "$work/mock/project"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(1) bootstrap failed: $(cat "$work/out")"
[[ "$(sends)" == 1 && "$(thread_count)" == 1 ]] || fail "(1) sends=$(sends) threads=$(thread_count)"
[[ "$(cli_calls)" == 0 ]] || fail "(1) the CLI was called"
sent=$(jq -c . "$work/mock/sends.log")
jq -e '.project == "proj-1" and .composer_role == "orchestrator" and (.thread | startswith("pod-")) and (.submission_id | startswith("sub-")) and (.text | contains("use no tools"))' <<< "$sent" > /dev/null || fail "(1) the send is wrong: $sent"
[[ "$(cat "$state/bootstrap-thread")" == "$(jq -r .thread <<< "$sent")" ]] || fail "(1) recorded '$(cat "$state/bootstrap-thread" 2> /dev/null)'"
[[ ! -e "$state/bootstrap.attempt" ]] || fail "(1) the attempt file was kept after success"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(1) second run failed"
[[ "$(sends)" == 1 ]] || fail "(1) the second run sent again"

# (2) The reply is lost after the core applied the send: the same ids are sent
#     again, the core applies it once (already_applied), one thread exists.
reset_mock
touch "$work/mock/project"
echo lose-reply > "$work/mock/send-mode"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(2) failed: $(cat "$work/out")"
[[ "$(sends)" == 2 && "$(thread_count)" == 1 ]] || fail "(2) sends=$(sends) threads=$(thread_count)"
[[ "$(jq -sr '[.[].thread] | unique | length' "$work/mock/sends.log")" == 1 && "$(jq -sr '[.[].submission_id] | unique | length' "$work/mock/sends.log")" == 1 ]] || fail "(2) the second send used other ids"
[[ "$(cat "$state/bootstrap-thread")" == "$(jq -r '.[0].id' "$work/mock/threads.json")" ]] || fail "(2) recorded '$(cat "$state/bootstrap-thread" 2> /dev/null)'"
[[ "$(cli_calls)" == 0 ]] || fail "(2) the CLI was called"

# (3) The core refuses for good: exit 1 after one send, the ids are kept, nothing
#     is recorded; when the core accepts later, the same ids are used.
reset_mock
touch "$work/mock/project"
echo refuse > "$work/mock/send-mode"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(3) succeeded although the core refused"; fi
[[ "$(sends)" == 1 && -s "$state/bootstrap.attempt" && ! -e "$state/bootstrap-thread" ]] || fail "(3) sends=$(sends), attempt file or record wrong"
kept=$(cat "$state/bootstrap.attempt")
rm -f "$work/mock/send-mode"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(3) retry failed: $(cat "$work/out")"
[[ "$(jq -sr '.[-1] | .thread + " " + .submission_id' "$work/mock/sends.log")" == "$kept" ]] || fail "(3) the retry did not use the kept ids"
[[ "$(cat "$state/bootstrap-thread")" == "${kept%% *}" && ! -e "$state/bootstrap.attempt" ]] || fail "(3) not recorded after the retry"

# (4) The project is not registered with the core: nothing is sent, nothing is kept.
reset_mock
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(4) succeeded without a project"; fi
grep -q 'not registered' "$work/out" || fail "(4) no explanation: $(cat "$work/out")"
[[ "$(sends)" == 0 && ! -e "$state/bootstrap.attempt" && ! -e "$state/bootstrap-thread" ]] || fail "(4) sent or kept something"

# (5) The core fails to resolve the project: stop before sending anything.
reset_mock
touch "$work/mock/project" "$work/mock/fail"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(5) went on after an error"; fi
[[ "$(sends)" == 0 && ! -e "$state/bootstrap.attempt" ]] || fail "(5) sent or kept something"

# (6) An earlier version made the thread with the CLI and was interrupted before it
#     recorded it: its bootstrap.pending is left and the thread exists in the core.
#     Nothing is sent (no second thread); the message says what to do, and doing it
#     either way lets the next run finish.
reset_mock
touch "$work/mock/project"
echo '[{"id": "cli-made-by-the-old-version", "submission": "none"}]' > "$work/mock/threads.json"
printf 'deadbeefdeadbeefdeadbeefdeadbeef 1797000000000\n' > "$state/bootstrap.pending"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(6) went on although an old marker was left"; fi
[[ "$(sends)" == 0 && "$(thread_count)" == 1 ]] || fail "(6) sends=$(sends) threads=$(thread_count)"
[[ ! -e "$state/bootstrap.attempt" && ! -e "$state/bootstrap-thread" && -e "$state/bootstrap.pending" ]] || fail "(6) the state changed"
grep -q 'bootstrap.pending' "$work/out" && grep -q 'bootstrap-thread' "$work/out" || fail "(6) no instructions: $(cat "$work/out")"
# the person records the thread that exists
printf 'cli-made-by-the-old-version\n' > "$state/bootstrap-thread"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(6) the recorded thread was not accepted: $(cat "$work/out")"
[[ "$(sends)" == 0 && "$(thread_count)" == 1 ]] || fail "(6) a thread was made after it was recorded"
# or removes the marker because no thread exists
reset_mock
touch "$work/mock/project"
printf 'deadbeefdeadbeefdeadbeefdeadbeef 1797000000000\n' > "$state/bootstrap.pending"
rm "$state/bootstrap.pending"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(6) not accepted after the marker was removed: $(cat "$work/out")"
[[ "$(sends)" == 1 && "$(thread_count)" == 1 ]] || fail "(6) sends=$(sends) threads=$(thread_count) after removing the marker"

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
