# evorch-pod-setup: one-time (and repeatable) setup of the core in this pod.
#
#   kubectl exec -it evorch-0 -c aux -- evorch-pod-setup
#
# Every step can be run again with the same result. Subcommands run one step:
#   login | adopt-login <dir> | configure <account> | restart-core | bootstrap-thread
# The login is made by the person, in this pod, with the pinned Claude Code of
# the bridge bundle; nothing is copied from a local machine.
web="${EVORCH_POD_WEB:-http://127.0.0.1:7878}"
bridge="${EVORCH_SDK_BRIDGE:?}"
cli="${EVORCH_POD_CLI:-evorch-pod-cli}"
config_dir="${SETUP_CONFIG_DIR:-$HOME/.config/evorch}"
config="$config_dir/config.toml"
store="${SETUP_STORE:-$HOME/.local/share/evorch/claude-profile}"
project_root="${SETUP_PROJECT_ROOT:-$HOME/src/evorch}"
pending="$pod_state_dir/bootstrap.pending"
recorded="$pod_state_dir/bootstrap-thread"
session_id="s-setup-$(cat /proc/sys/kernel/random/uuid)"
roles=(orchestrator worker explorer reviewer planner advisor web_researcher)

die() {
  echo "evorch-pod-setup: $*" >&2
  exit 1
}

# ---- the Web API of the core (loopback, same as the browser) -----------------

# web_request <kind> <namespace> <operation> [payload-json]: the whole reply.
web_request() {
  local body
  body="$(jq -cn --arg rid "req-$(cat /proc/sys/kernel/random/uuid)" --arg sid "$session_id" \
    --arg kind "$1" --arg ns "$2" --arg op "$3" --argjson p "${4:-null}" \
    '{request_id: $rid, session_id: $sid, kind: $kind,
      payload: {type: $ns, payload: (if $p == null then {type: $op} else {type: $op, payload: $p} end)}}')"
  curl -sS --max-time 30 -H 'content-type: application/json' -d "$body" "$web/api/v1/request"
}

core_health() {
  curl -fsS --max-time 5 "$web/api/v1/health"
}

core_ready() {
  core_health 2> /dev/null | jq -e '.status == "ok" and .hello.status.state == "ready"' > /dev/null 2>&1
}

# ---- login, account, config ------------------------------------------------

account_of() {
  local file=$1 account organization
  account="$(jq -er '.oauthAccount.accountUuid | ascii_downcase' "$file")" || return 1
  organization="$(jq -er '.oauthAccount.organizationUuid | ascii_downcase' "$file")" || return 1
  printf 'acct-%s\n' "$(printf '%s\0%s' "$account" "$organization" | sha256sum | cut -c1-32)"
}

current_expected_account() {
  claude_profile_value expected_account
}

# claude_profile_value <key>: the value of `key = "..."` in the [providers.claude]
# profile (its table, its sdk_live table or an inline sdk_live), and only there:
# another profile's account must never decide what this store may hold.
claude_profile_value() {
  [[ -f "$config" ]] || return 0
  awk -v key="$1" '
    /^[ \t]*#/ { next }
    /^[ \t]*\[/ { section = $0; sub(/[ \t]*(#.*)?$/, "", section); sub(/^[ \t]*/, "", section) }
    section == "[providers.claude]" || section == "[providers.claude.sdk_live]" {
      if (match($0, key "[ \t]*=[ \t]*\"[^\"]*\"")) {
        value = substr($0, RSTART, RLENGTH)
        sub(/^[^"]*"/, "", value)
        sub(/"$/, "", value)
        print value
        exit
      }
    }' "$config"
}

# Sections of other profiles that name this store: two profiles must not share
# one set of credentials.
other_profiles_using_store() {
  [[ -f "$config" ]] || return 0
  awk -v store="$store" '
    /^[ \t]*#/ { next }
    /^[ \t]*\[/ { section = $0; sub(/[ \t]*(#.*)?$/, "", section); sub(/^[ \t]*/, "", section) }
    section != "[providers.claude]" && section != "[providers.claude.sdk_live]" && index($0, "store = \"" store "\"") { print section; exit }
  ' "$config"
}

# check_binding <account>: before anything is replaced, the store must belong to
# the profile this setup writes, and that profile must be the account being
# signed in. When that cannot be told, nothing is changed.
check_binding() {
  local account=$1 expected profile_store other
  other="$(other_profiles_using_store)"
  [[ -z "$other" ]] || die "$other also names $store; two profiles must not share credentials. Nothing was changed"
  profile_store="$(claude_profile_value store)"
  if [[ -n "$profile_store" && "$profile_store" != "$store" ]]; then
    die "[providers.claude] names the store $profile_store, not $store. Nothing was changed"
  fi
  expected="$(current_expected_account)"
  if [[ -n "$expected" && "$expected" != "$account" ]]; then
    die "this login is another account than expected_account of [providers.claude]; nothing was changed"
  fi
  if [[ -z "$expected" && -e "$store/.credentials.json" ]]; then
    die "the store already holds credentials but [providers.claude] has no expected_account to compare with; nothing was changed"
  fi
}

confirm_extra_usage() {
  local answer
  if [[ "${SETUP_EXTRA_USAGE_OFF:-}" == "yes" ]]; then
    return 0
  fi
  read -r -p "Is Extra Usage turned OFF for the Claude account you will sign in with? [yes/NO] " answer
  [[ "$answer" == "yes" ]] || die "turn Extra Usage off for the account first (docs/providers.md, Billing and Extra Usage)"
}

# login: the person signs in with the pinned Claude Code, into a scratch
# directory next to (not inside) the store.
login() {
  local scratch loader library cli_elf
  loader="$(jq -er .loader "$bridge/bundle.json")"
  library="$(jq -er .library_path "$bridge/bundle.json")"
  cli_elf="$(jq -er .cli "$bridge/bundle.json")"
  mkdir -p "$pod_state_dir"
  scratch="$(mktemp -d "$pod_state_dir/login-XXXXXX")"
  echo "In the Claude Code that opens: type /login, open the URL on your own device, paste the code, then /exit."
  CLAUDE_CONFIG_DIR="$scratch" DISABLE_AUTOUPDATER=1 "$loader" --library-path "$library" "$cli_elf" || true
  adopt_login "$scratch"
}

# adopt_login <scratch>: check the account, then move only the finished
# credentials file into the store with one rename. The store never holds
# anything the Agent SDK backend does not allow, and an interrupted run leaves
# the previous file (or no file) there.
adopt_login() {
  local scratch=$1 account
  [[ -f "$scratch/.credentials.json" && -f "$scratch/.claude.json" ]] ||
    die "no finished login in $scratch (.credentials.json and .claude.json are needed)"
  account="$(account_of "$scratch/.claude.json")" || die "the login has no account (is /login finished?)"
  if ! (check_binding "$account"); then
    rm -rf "$scratch"
    exit 1
  fi
  mkdir -p "$(dirname "$store")"
  [[ -d "$store" ]] || mkdir -m 0700 "$store"
  if [[ "$(stat -c %d "$scratch")" != "$(stat -c %d "$store")" ]]; then
    die "$scratch and $store are on different filesystems; the credentials cannot be renamed into place"
  fi
  # The profile (with expected_account) comes first: a stop between the two
  # steps leaves a profile that names the account, never credentials without one.
  configure "$account"
  chmod 0600 "$scratch/.credentials.json"
  mv -f "$scratch/.credentials.json" "$store/.credentials.json"
  rm -rf "$scratch"
}

# configure <account>: the Claude profile and one route per role. Existing
# settings are kept; only a bundle path that differs from this image is
# rewritten. Credentials are never written to the config.
configure() {
  local account=$1 next role
  [[ -f "$config" ]] || die "$config is missing"
  next="$config_dir/.config.toml.setup-tmp"
  cp "$config" "$next"
  if grep -q '^\[providers\.claude\]' "$next"; then
    awk -v bridge="$bridge" '
      /^[ \t]*\[/ { section = $0; sub(/[ \t]*(#.*)?$/, "", section); sub(/^[ \t]*/, "", section) }
      section == "[providers.claude]" || section == "[providers.claude.sdk_live]" {
        gsub(/\/nix\/store\/[^"]*-evorch-claude-agent-sdk-bridge[^"]*/, bridge)
      }
      { print }
    ' "$next" > "$next.awk"
    mv -T "$next.awk" "$next"
  else
    cat >> "$next" << EOF

[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-6"]
default_model = "claude-sonnet-4-6"
sdk_live = { bundle = "$bridge", store = "$store", expected_account = "$account" }
EOF
  fi
  for role in "${roles[@]}"; do
    if ! grep -q "^\[\[routing\.routes\.$role\]\]" "$next"; then
      printf '\n[[routing.routes.%s]]\nprofile = "claude"\n' "$role" >> "$next"
    fi
  done
  if cmp -s "$config" "$next"; then
    rm -f "$next"
  else
    mv -T "$next" "$config"
  fi
}

# ---- restart ---------------------------------------------------------------

restart_core() {
  local before after output deadline
  before="$(core_health | jq -r '.hello.instance_epoch')" || die "the core does not answer"
  output="$("$cli" core stop --yes --user-config "$config_dir" 2>&1)" || die "core stop failed: $output"
  printf '%s\n' "$output"
  grep -q 'Seal confirmed' <<< "$output" || die "the core did not confirm its seal; not waiting for a restart"
  deadline=$((SECONDS + 180))
  while ((SECONDS < deadline)); do
    sleep 2
    if core_ready; then
      after="$(core_health | jq -r '.hello.instance_epoch')"
      if [[ "$after" != "$before" ]]; then
        echo "the core is ready again (epoch $before -> $after)"
        return 0
      fi
    fi
  done
  die "the core was not ready again within 3 minutes; look at 'kubectl get pod evorch-0' and the core log"
}

# ---- the first thread --------------------------------------------------------
#
# The core's committed history is the only record of whether the thread of an
# attempt exists. A pending nonce is written (and synced) before the CLI runs
# and is kept until a thread with that nonce in its first input is recorded.
# Anything not provably "no thread was created" stops here instead of running
# the CLI again.

# Sets $found_thread and returns 0 (one thread carries a pending nonce),
# 10 (provably none exists), or 1 (unknown: an error, several matches, or a
# thread whose first input is not committed yet).
found_thread=""
reconcile() {
  local reply project cursor page payload nonces first_ms ids matches undecided id updated text
  [[ -s "$pending" ]] || return 10
  nonces="$(cut -d' ' -f1 "$pending")"
  first_ms="$(head -n 1 "$pending" | cut -d' ' -f2)"

  reply="$(web_request command conversation resolve_project "$(jq -cn --arg r "$project_root" '{root: $r}')")" || return 1
  if [[ "$(jq -r '.status' <<< "$reply")" == "error" ]]; then
    if [[ "$(jq -r '.payload.code' <<< "$reply")" == "not_found" ]]; then
      return 10
    fi
    return 1
  fi
  project="$(jq -r '[.. | objects | select(.type? == "project_resolved") | .payload.project][0] // empty' <<< "$reply")"
  [[ -n "$project" ]] || return 1

  ids=""
  cursor=""
  local pages=0
  while :; do
    ((pages += 1))
    ((pages <= 1000)) || return 1
    payload="$(jq -cn --arg p "$project" --arg c "$cursor" \
      '{project: $p, page: ({limit: 100} + (if $c == "" then {} else {cursor: $c} end))}')"
    page="$(web_request query workspace list_threads "$payload")" || return 1
    [[ "$(jq -r '.status' <<< "$page")" == "success" ]] || return 1
    ids+="$(jq -r '.payload.payload.payload.payload.items[] | "\(.id) \(.updated_at)"' <<< "$page")"$'\n'
    cursor="$(jq -r '.payload.payload.payload.payload.next_cursor // ""' <<< "$page")"
    [[ -n "$cursor" ]] || break
  done

  matches=""
  undecided=0
  while read -r id updated; do
    [[ -n "$id" ]] || continue
    text="$(user_text_of_thread "$id")" || return 1
    if [[ -n "$text" ]]; then
      local nonce
      while read -r nonce; do
        if grep -qF -- "$nonce" <<< "$text"; then
          matches+="$id"$'\n'
        fi
      done <<< "$nonces"
    elif ((updated + 60000 >= first_ms)); then
      undecided=$((undecided + 1))
    fi
  done <<< "$ids"

  matches="$(printf '%s' "$matches" | sort -u | sed '/^$/d')"
  if [[ -n "$matches" ]]; then
    [[ "$(wc -l <<< "$matches")" -eq 1 ]] || return 1
    found_thread="$matches"
    return 0
  fi
  ((undecided == 0)) || return 1
  return 10
}

# The committed user text of the first pages of a thread (empty when none).
user_text_of_thread() {
  local thread=$1 cursor="" page payload text="" pages=0
  while :; do
    ((pages += 1))
    payload="$(jq -cn --arg t "$thread" --arg c "$cursor" \
      '{thread: $t, direction: "forward", page: ({limit: 50} + (if $c == "" then {} else {cursor: $c} end))}')"
    page="$(web_request query conversation read_committed_history "$payload")" || return 1
    [[ "$(jq -r '.status' <<< "$page")" == "success" ]] || return 1
    text+="$(jq -r '.payload.payload.payload.payload.items[] | select(.role == "user") | tojson' <<< "$page")"
    cursor="$(jq -r '.payload.payload.payload.payload.next_cursor // ""' <<< "$page")"
    if [[ -n "$text" || -z "$cursor" || $pages -ge 4 ]]; then
      break
    fi
  done
  printf '%s' "$text"
}

record_thread() {
  printf '%s\n' "$1" > "$recorded.tmp"
  mv -T "$recorded.tmp" "$recorded"
  rm -f "$pending"
  echo "first thread: $1 (open it in the Web UI at #/t/$1)"
}

bootstrap_thread() {
  local rc nonce
  mkdir -p "$pod_state_dir"
  if [[ -s "$recorded" ]]; then
    echo "first thread already recorded: $(cat "$recorded")"
    return 0
  fi
  rc=0
  reconcile || rc=$?
  if [[ $rc -eq 0 ]]; then
    record_thread "$found_thread"
    return 0
  fi
  [[ $rc -eq 10 ]] || die "cannot tell whether an earlier attempt created the first thread; $pending is kept. Look at the thread list in the Web UI, then run this again"

  nonce="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
  {
    [[ -f "$pending" ]] && cat "$pending"
    printf '%s %s\n' "$nonce" "$(($(date +%s) * 1000))"
  } > "$pending.tmp"
  sync "$pending.tmp"
  mv -T "$pending.tmp" "$pending"

  "$cli" run --user-config "$config_dir" --project "$project_root" --role orchestrator \
    --prompt "bootstrap $nonce: reply 'ready' only; use no tools; start no lanes" || true

  rc=0
  reconcile || rc=$?
  if [[ $rc -eq 0 ]]; then
    record_thread "$found_thread"
    return 0
  fi
  die "the first thread could not be confirmed; $pending is kept and the next run starts by looking for it"
}

# ---- main ------------------------------------------------------------------

case "${1:-all}" in
  all)
    core_ready || die "the core is not ready (kubectl logs evorch-0 -c core)"
    confirm_extra_usage
    login
    restart_core
    bootstrap_thread
    ;;
  login) login ;;
  adopt-login) adopt_login "${2:?usage: evorch-pod-setup adopt-login <scratch-dir>}" ;;
  configure) configure "${2:?usage: evorch-pod-setup configure <account>}" ;;
  restart-core) restart_core ;;
  bootstrap-thread) bootstrap_thread ;;
  *) die "usage: evorch-pod-setup [all | login | adopt-login <dir> | configure <account> | restart-core | bootstrap-thread]" ;;
esac
