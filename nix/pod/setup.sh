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

# ---- what the config says --------------------------------------------------
# The one place that reads the config is the evaluator below: the TOML is parsed
# by Nix (`builtins.fromTOML`), so comments, inline tables, quoted keys and
# sub-tables all give the values the core will see. The same verdict decides
# whether a login may be accepted and what configure writes. It is a *failure*
# (never an empty value or "no profile") when the file cannot be read, parsed or
# typed.
#
#   create  no `providers.claude`; no other profile uses this store; the store is
#           absent or empty
#   reuse   `providers.claude` is a live SDK profile whose store and
#           expected_account are exactly this store and the account of the login
#   refuse  anything else (reason given); nothing is changed
# shellcheck disable=SC2016
verdict_expr='
{ cfg, store, account, bridge, roles, storeState }:
let
  c = builtins.fromTOML (builtins.readFile cfg);
  asAttrs = x: if builtins.isAttrs x then x else { };
  strOf = x: if builtins.isString x && x != "" then x else null;
  providers = asAttrs (c.providers or { });
  has = providers ? claude;
  p = asAttrs (providers.claude or { });
  sl = p.sdk_live or null;
  live = asAttrs sl;
  storesOf = q:
    let
      s = asAttrs ((asAttrs q).sdk_live or { });
      b = asAttrs (asAttrs ((asAttrs q).backend or { })).live or { };
    in
    builtins.filter (x: x != null) [ (strOf (s.store or null)) (strOf (b.store or null)) ];
  others = builtins.removeAttrs providers [ "claude" ];
  shared = builtins.filter (n: builtins.elem store (storesOf others.${n})) (builtins.attrNames others);
  routing = asAttrs (c.routing or { });
  routes = asAttrs (routing.routes or { });
  roleList = builtins.filter builtins.isString (builtins.split " " roles);
  verdict =
    if (c.include or [ ]) != [ ] then
      { decision = "refuse"; reason = "the config uses include, which setup does not read"; }
    else if shared != [ ] then
      { decision = "refuse"; reason = "profile ${builtins.concatStringsSep ", " shared} also uses the store ${store}; two profiles must not share credentials"; }
    else if has then
      (if !((p.type or null) == "anthropic-subscription" && !(p ? backend) && builtins.isAttrs sl
        && (live.store or null) == store && strOf (live.expected_account or null) != null
        && strOf (live.bundle or null) != null)
      then { decision = "refuse"; reason = "[providers.claude] exists but is not a live SDK profile for this store (type anthropic-subscription, sdk_live with bundle, store and expected_account)"; }
      else if live.expected_account != account
      then { decision = "refuse"; reason = "this login is another account than expected_account of [providers.claude]"; }
      else { decision = "reuse"; reason = ""; })
    else if storeState == "empty" then
      { decision = "create"; reason = ""; }
    else
      { decision = "refuse"; reason = "the store ${store} already holds files but the config has no [providers.claude] to bind them to"; };
in
verdict // {
  bundle = if builtins.isAttrs sl then (live.bundle or null) else null;
  missing_routes = builtins.filter (r: !(routes ? ${r})) roleList;
  rest = (builtins.removeAttrs c [ "providers" "routing" ]) // {
    providers = others;
    routing = builtins.removeAttrs routing [ "routes" ];
  };
  routes = routes;
  claude_wo_bundle = if has then p // { sdk_live = builtins.removeAttrs live [ "bundle" ]; } else null;
}
'

# store_state: "empty" (absent, or listed and holding nothing) or "used". Fails
# when the directory cannot be listed: an unreadable store is not an empty one.
store_state() {
  local listing
  if [[ ! -e "$store" ]]; then
    echo empty
  elif [[ ! -d "$store" ]]; then
    echo used
  else
    listing="$(ls -A "$store")" || return 1
    if [[ -z "$listing" ]]; then echo empty; else echo used; fi
  fi
}

# verdict_of <file> <account>: the verdict as JSON; fails when the file cannot
# be evaluated or the store cannot be inspected.
verdict_of() {
  local state
  state="$(store_state)" || {
    echo "evorch-pod-setup: cannot list $store" >&2
    return 1
  }
  nix-instantiate --store dummy:// --eval --strict --json --expr "$verdict_expr" \
    --argstr cfg "$1" --argstr store "$store" --argstr account "$2" --argstr bridge "$bridge" \
    --argstr roles "${roles[*]}" --argstr storeState "$state"
}

# decide <file> <account>: the verdict when it is create or reuse; otherwise it
# says why on stderr and fails, with nothing changed.
decide() {
  local out decision
  out="$(verdict_of "$1" "$2")" || {
    echo "evorch-pod-setup: $1 cannot be read as a configuration, or the store cannot be listed; nothing was changed" >&2
    return 1
  }
  decision="$(jq -er .decision <<< "$out")" || return 1
  if [[ "$decision" != create && "$decision" != reuse ]]; then
    echo "evorch-pod-setup: $(jq -r .reason <<< "$out"); nothing was changed" >&2
    return 1
  fi
  printf '%s\n' "$out"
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

# adopt_login <scratch>: check the account against the config, then move only the finished
# credentials into the store. The temporary file is a sibling of the store, not
# inside it: the Agent SDK backend refuses anything it does not allow in the
# store, and an interrupted run leaves the previous file (or no file) there.
adopt_login() {
  local scratch=$1 account
  [[ -f "$scratch/.credentials.json" && -f "$scratch/.claude.json" ]] ||
    die "no finished login in $scratch (.credentials.json and .claude.json are needed)"
  account="$(account_of "$scratch/.claude.json")" || die "the login has no account (is /login finished?)"
  if ! decide "$config" "$account" > /dev/null; then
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

# replace_literal <file> <old> <new>: every occurrence of the exact text.
replace_literal() {
  awk -v old="$2" -v new="$3" '{
    out = ""; rest = $0
    while ((i = index(rest, old)) > 0) { out = out substr(rest, 1, i - 1) new; rest = substr(rest, i + length(old)) }
    print out rest
  }' "$1"
}

# configure <account>: the Claude profile and one route per role. An existing
# profile is only reused when it is this account and this store; only its
# bundle path (when it differs from this image) and missing routes are
# written, and the candidate is read back before it replaces the config.
# Credentials are never written to the config.
configure() {
  local account=$1 next verdict check role bundle
  [[ -f "$config" ]] || die "$config is missing"
  verdict="$(decide "$config" "$account")" || exit 1
  next="$config_dir/.config.toml.setup-tmp"
  cp "$config" "$next"
  if [[ "$(jq -r .decision <<< "$verdict")" == create ]]; then
    cat >> "$next" << EOF

[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-6"]
default_model = "claude-sonnet-4-6"
sdk_live = { bundle = "$bridge", store = "$store", expected_account = "$account" }
EOF
  else
    bundle="$(jq -r .bundle <<< "$verdict")"
    if [[ "$bundle" != "$bridge" ]]; then
      replace_literal "$next" "\"$bundle\"" "\"$bridge\"" > "$next.edit"
      mv -T "$next.edit" "$next"
    fi
  fi
  for role in $(jq -r '.missing_routes[]' <<< "$verdict"); do
    printf '\n[[routing.routes.%s]]\nprofile = "claude"\n' "$role" >> "$next"
  done
  check="$(decide "$next" "$account")" || {
    rm -f "$next"
    exit 1
  }
  # What the candidate may differ in: the claude profile (created, or only its
  # bundle) and the routes added; nothing else.
  if ! jq -e --argjson before "$verdict" --arg bridge "$bridge" '
    .decision == "reuse" and .bundle == $bridge and (.missing_routes | length) == 0
    and .rest == $before.rest
    and (if $before.claude_wo_bundle == null then true else .claude_wo_bundle == $before.claude_wo_bundle end)
    and (. as $c | $before.routes | to_entries | all(.[]; $c.routes[.key] == .value))' <<< "$check" > /dev/null; then
    rm -f "$next"
    die "the new configuration would change more than the Claude profile and its routes; nothing was changed"
  fi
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
