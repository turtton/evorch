#!/usr/bin/env bash
# Fixture tests for nix/pod/setup.sh: the account check of the login, the
# config it writes, and the first-thread reconciliation against a mock of the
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
# State: $work/mock/threads.json  [{id, updated_at, users: [text]}], page size
# in $work/mock/page_size, the project registered when $work/mock/project
# exists, and $work/mock/fail makes resolve_project answer `internal`.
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
  list_threads)
    size=$(cat "$dir/page_size")
    offset=$(jq -r '.payload.payload.payload.page.cursor // "c0" | ltrimstr("c") | tonumber' <<< "$body")
    page=$(jq -c --argjson o "$offset" --argjson s "$size" '
      . as $all | ($all[$o:$o + $s]) as $items
      | {items: [$items[] | {id, project: "proj-1", title: "t", state: "idle", revision: "1", updated_at}],
         snapshot_revision: "1"}
        + (if ($o + $s) < ($all | length) then {next_cursor: "c\($o + $s)"} else {} end)' "$dir/threads.json")
    reply "$(envelope "$(jq -cn --argjson p "$page" '{type: "query", payload: {type: "workspace", payload: {type: "threads", payload: $p}}}')")"
    ;;
  read_committed_history)
    thread=$(jq -r '.payload.payload.payload.thread' <<< "$body")
    items=$(jq -c --arg t "$thread" '
      [.[] | select(.id == $t)][0].users // []
      | to_entries | map({thread: $t, run: "run-1", index: (.key | tostring), role: "user",
                          content: {type: "inline", payload: {text: .value}}})' "$dir/threads.json")
    page=$(jq -cn --argjson i "$items" '{items: $i, snapshot_revision: "1"}')
    reply "$(envelope "$(jq -cn --argjson p "$page" '{type: "query", payload: {type: "conversation", payload: {type: "committed_history", payload: $p}}}')")"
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

# The CLI: counts its calls and, in the mode the test sets, creates a thread
# whose first user input is the prompt.
cat > "$work/fake-cli" << 'CLI'
#!/usr/bin/env bash
echo "$*" >> "$MOCK_DIR/cli.log"
mode=$(cat "$MOCK_DIR/cli-mode" 2> /dev/null || echo create)
prompt=""
while [[ $# -gt 0 ]]; do
  [[ "$1" != --prompt ]] || prompt=$2
  shift
done
case "$mode" in
  create | create-then-fail)
    touch "$MOCK_DIR/project"
    jq --arg p "$prompt" --arg id "thr-$(wc -l < "$MOCK_DIR/cli.log")" \
      '. + [{id: $id, updated_at: ((now * 1000) | floor | tostring), users: [$p]}]' "$MOCK_DIR/threads.json" > "$MOCK_DIR/threads.tmp"
    mv "$MOCK_DIR/threads.tmp" "$MOCK_DIR/threads.json"
    [[ "$mode" == create ]] || exit 1
    ;;
  nothing) exit 1 ;;
esac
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
  rm -f "$work/mock"/{project,fail,cli.log,cli-mode,requests.log} "$home/.local/state/evorch-pod"/{bootstrap.pending,bootstrap-thread}
  echo '[]' > "$work/mock/threads.json"
  echo 2 > "$work/mock/page_size"
}
cli_calls() { { cat "$work/mock/cli.log" 2> /dev/null || true; } | wc -l; }
state="$home/.local/state/evorch-pod"
now_ms=$(($(date +%s) * 1000))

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
{ printf 'version = 3\n[providers.claude]\ntype = "anthropic-subscription"\nbackend = { type = "native" }\n'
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

# ---- the first thread -------------------------------------------------------
reset_mock
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(1) bootstrap failed: $(cat "$work/out")"
[[ "$(cli_calls)" == 1 ]] || fail "(1) CLI called $(cli_calls) times"
[[ "$(cat "$state/bootstrap-thread")" == thr-1 ]] || fail "(1) recorded '$(cat "$state/bootstrap-thread" 2> /dev/null)'"
[[ ! -e "$state/bootstrap.pending" ]] || fail "(1) pending kept after success"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(1) second run failed"
[[ "$(cli_calls)" == 1 ]] || fail "(1) second run called the CLI"

# A pending nonce whose thread exists on a later page: recorded without the CLI.
reset_mock
touch "$work/mock/project"
printf 'nonce-aaa %s\n' "$now_ms" > "$state/bootstrap.pending"
echo '[{"id":"thr-a","updated_at":"1","users":["old"]},{"id":"thr-b","updated_at":"1","users":["old"]},{"id":"thr-c","updated_at":"1","users":["old"]},{"id":"thr-d","updated_at":"1","users":["old"]},{"id":"thr-e","updated_at":"1","users":["bootstrap nonce-aaa: reply ready"]}]' > "$work/mock/threads.json"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(2) failed: $(cat "$work/out")"
[[ "$(cli_calls)" == 0 ]] || fail "(2) the CLI was called although the thread exists"
[[ "$(cat "$state/bootstrap-thread")" == thr-e ]] || fail "(2) recorded '$(cat "$state/bootstrap-thread" 2> /dev/null)'"

# The CLI created the thread and then failed: found by the nonce, once.
reset_mock
echo create-then-fail > "$work/mock/cli-mode"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(3) failed: $(cat "$work/out")"
[[ "$(cli_calls)" == 1 && "$(cat "$state/bootstrap-thread")" == thr-1 ]] || fail "(3) calls=$(cli_calls)"

# The CLI created nothing: exit 1 and a pending nonce; the next run proves
# that nothing exists and tries once more with a new nonce.
reset_mock
echo nothing > "$work/mock/cli-mode"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(4) succeeded without a thread"; fi
[[ -s "$state/bootstrap.pending" && ! -e "$state/bootstrap-thread" ]] || fail "(4) pending missing or thread recorded"
echo create > "$work/mock/cli-mode"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(4) retry failed: $(cat "$work/out")"
[[ "$(cli_calls)" == 2 ]] || fail "(4) CLI called $(cli_calls) times, expected 2"

# A thread whose first input is not committed yet: not proof of "none".
reset_mock
touch "$work/mock/project"
printf 'nonce-bbb %s\n' "$now_ms" > "$state/bootstrap.pending"
echo "[{\"id\":\"thr-x\",\"updated_at\":\"$((now_ms + 1000))\",\"users\":[]}]" > "$work/mock/threads.json"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(5) went on with an undecided thread"; fi
[[ "$(cli_calls)" == 0 && -s "$state/bootstrap.pending" ]] || fail "(5) CLI called or pending dropped"

# An error while looking: stop, keep pending, no CLI.
reset_mock
touch "$work/mock/project" "$work/mock/fail"
printf 'nonce-ccc %s\n' "$now_ms" > "$state/bootstrap.pending"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(6) went on after an error"; fi
[[ "$(cli_calls)" == 0 && -s "$state/bootstrap.pending" ]] || fail "(6) CLI called or pending dropped"

# Two threads with pending nonces: ambiguous.
reset_mock
touch "$work/mock/project"
printf 'nonce-ddd %s\nnonce-eee %s\n' "$now_ms" "$now_ms" > "$state/bootstrap.pending"
echo '[{"id":"thr-1","updated_at":"1","users":["bootstrap nonce-ddd"]},{"id":"thr-2","updated_at":"1","users":["bootstrap nonce-eee"]}]' > "$work/mock/threads.json"
if run_setup bootstrap-thread > "$work/out" 2>&1; then fail "(7) adopted one of two matches"; fi
[[ "$(cli_calls)" == 0 && ! -e "$state/bootstrap-thread" ]] || fail "(7) CLI called or a thread recorded"

# Project not registered with a pending nonce: nothing can exist, so go on.
reset_mock
printf 'nonce-fff %s\n' "$now_ms" > "$state/bootstrap.pending"
run_setup bootstrap-thread > "$work/out" 2>&1 || fail "(8) failed: $(cat "$work/out")"
[[ "$(cli_calls)" == 1 ]] || fail "(8) CLI called $(cli_calls) times"

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
