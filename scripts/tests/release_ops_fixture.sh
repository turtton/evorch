#!/usr/bin/env bash
# Shared fixture of the scripts/tests/test_release_ops_*.sh tests (sourced, not run).
#
# Everything is local: a bare repository stands in for the GitHub remote (the work
# clone keeps the github.com URL as its raw origin and a url.<bare>.insteadOf entry
# redirects it), keys live in a temporary GNUPGHOME, and `nix`, `gh` and `date` are
# stubs on PATH. No network, no cargo, no real nix build.
#
# Stubs (calls are appended to $FX_CALLS):
#   nix   prints a fake store path (NIX_OUT=one|zero|two, NIX_FAIL=1); NIX_HOOK runs
#         before it prints; NIX_BARRIER=<dir with a fifo "fifo"> is a rendezvous of two
#         concurrent callers.
#   gh    `gh api repos/turtton/evorch/git/tags/<oid>` answered from the bare repository
#         (GH_FAIL=1, GH_VERIFIED=false, GH_REASON, GH_SIG_HEADER, GH_MSG_MODE=with-sig|no-sig).
#   date  `date -u +%s` answers $FAKE_NOW when it is set; everything else is the real date.
#   git   the real git; GIT_WRAP_PUSH_LOSE=1 does the push but reports failure,
#         GIT_WRAP_LSREMOTE_FAIL=1 / GIT_WRAP_LSREMOTE_FAIL_AFTER_PUSH=1 fail ls-remote.

# shellcheck disable=SC2034 # the variables are read by the tests that source this file
FX_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
FX_EMAIL='top.gear7509@turtton.net'
FX_NOW=1800000000
FX_BUILT=$((FX_NOW - 2 * 86400))
fails=0

fail() {
  echo "FAIL: $*" >&2
  fails=$((fails + 1))
}
eq() { # <description> <actual> <expected>
  [[ $2 == "$3" ]] || fail "$1: expected [$3], got [$2]"
}
has() { # <description> <haystack> <needle>
  [[ $2 == *"$3"* ]] || fail "$1: [$3] not found in [$2]"
}
lacks() { # <description> <haystack> <needle>
  [[ $2 != *"$3"* ]] || fail "$1: [$3] found in [$2]"
}
finish() {
  if ((fails > 0)); then
    echo "$fails check(s) failed" >&2
    exit 1
  fi
  echo "ok: $(basename "$0")"
}

fx_cleanup() {
  if [[ -n ${FX_GNUPG:-} && -d $FX_GNUPG ]]; then
    GNUPGHOME=$FX_GNUPG gpgconf --kill gpg-agent 2>/dev/null || true
    rm -rf -- "$FX_GNUPG"
  fi
  [[ -n ${FX_WORK:-} && -d $FX_WORK ]] || return 0
  rm -rf -- "$FX_WORK"
}

fx_ts() { "$FX_REAL_DATE" -u -d "@$1" +%Y%m%dT%H%M%SZ; }

fx_init() {
  # Nothing is written or deleted unless the temporary directory exists: an empty
  # FX_WORK would turn the paths below into /bin, /work, ... (checked by L7).
  FX_WORK=$(mktemp -d "${TMPDIR:-/tmp}/test-release-ops.XXXXXXXX") || exit 1
  [[ -n $FX_WORK && -d $FX_WORK ]] || exit 1
  trap fx_cleanup EXIT
  FX_REAL_GIT=$(command -v git)
  FX_REAL_DATE=$(command -v date)
  unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL \
    GIT_COMMITTER_DATE GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_AUTHOR_DATE
  export HOME=$FX_WORK/home GIT_CONFIG_GLOBAL=$FX_WORK/gitconfig GIT_CONFIG_NOSYSTEM=1
  # Short path: the agent sockets inside GNUPGHOME have a path length limit.
  FX_GNUPG=$(mktemp -d "${TMPDIR:-/tmp}/gpg.XXXXXX") || exit 1
  [[ -n $FX_GNUPG && -d $FX_GNUPG ]] || exit 1
  export GNUPGHOME=$FX_GNUPG
  export FX_WORK FX_REAL_GIT FX_REAL_DATE
  export FX_BARE=$FX_WORK/remote.git FX_STATE=$FX_WORK/state FX_CALLS=$FX_WORK/calls.log
  mkdir -p "$HOME" "$FX_WORK/bin" || exit 1
  chmod 700 "$GNUPGHOME" || exit 1
  gpg --batch --quiet --pinentry-mode loopback --passphrase '' \
    --quick-generate-key "Release Test <$FX_EMAIL>" ed25519 sign never ||
    { echo 'fixture: generating the test key failed' >&2; exit 1; }
  FX_FPR=$(gpg --list-secret-keys --with-colons 2>/dev/null | awk -F: '/^fpr/ { print $10; exit }')
  [[ -n $FX_FPR ]] || { echo 'fixture: no test key' >&2; exit 1; }
  cat >"$GIT_CONFIG_GLOBAL" <<EOF
[user]
	name = Release Test
	email = $FX_EMAIL
	signingkey = $FX_FPR
[init]
	defaultBranch = main
[commit]
	gpgsign = false
[tag]
	gpgSign = false
[push]
	followTags = true
[url "$FX_BARE"]
	insteadOf = https://github.com/turtton/evorch.git
EOF
  fx_write_stubs || exit 1
  export PATH=$FX_WORK/bin:$PATH
  export FAKE_NOW=$FX_NOW
}

fx_write_stubs() {
  local b=$FX_WORK/bin
  [[ -n ${FX_WORK:-} && -d $b ]] || return 1
  cat >"$b/date" <<'EOF'
#!/usr/bin/env bash
[[ -x ${FX_REAL_DATE:-} ]] || exit 99
if [[ "$*" == "-u +%s" && -n ${FAKE_NOW:-} ]]; then
  echo "$FAKE_NOW"
else
  exec "$FX_REAL_DATE" "$@"
fi
EOF
  cat >"$b/git" <<'EOF'
#!/usr/bin/env bash
[[ -x ${FX_REAL_GIT:-} ]] || exit 99
case ${1:-} in
  push)
    echo "git $*" >>"$FX_CALLS"
    "$FX_REAL_GIT" "$@"
    rc=$?
    : >"$FX_STATE/pushed"
    if [[ ${GIT_WRAP_PUSH_LOSE:-} == 1 && $rc == 0 ]]; then
      echo 'simulated: the push response was lost' >&2
      exit 1
    fi
    exit "$rc"
    ;;
  ls-remote)
    echo "git $*" >>"$FX_CALLS"
    [[ ${GIT_WRAP_LSREMOTE_FAIL:-} == 1 ]] && { echo 'simulated: ls-remote failed' >&2; exit 128; }
    if [[ ${GIT_WRAP_LSREMOTE_FAIL_AFTER_PUSH:-} == 1 && -e $FX_STATE/pushed ]]; then
      echo 'simulated: ls-remote failed' >&2
      exit 128
    fi
    ;;
esac
exec "$FX_REAL_GIT" "$@"
EOF
  cat >"$b/nix" <<'EOF'
#!/usr/bin/env bash
echo "nix $*" >>"$FX_CALLS"
if [[ -n ${NIX_BARRIER:-} ]]; then
  # A rendezvous of two callers; the timeout is only a safety valve against a hang.
  if mkdir "$NIX_BARRIER/first" 2>/dev/null; then
    timeout 120 cat "$NIX_BARRIER/fifo" >/dev/null
  else
    timeout 120 sh -c 'echo go >"$1"' _ "$NIX_BARRIER/fifo"
  fi
fi
[[ -n ${NIX_HOOK:-} ]] && "$NIX_HOOK"
[[ ${NIX_FAIL:-} == 1 ]] && { echo 'simulated: nix build failed' >&2; exit 1; }
if [[ " $* " == *'#evorch'* ]]; then
  [[ ${NIX_EVORCH_FAIL:-} != 1 ]] || { echo 'simulated: #evorch nix build failed' >&2; exit 1; }
  case ${NIX_EVORCH_OUT:-one} in
    one) echo /nix/store/abcdefghijklmnopqrstuvwxyz0123456789abcd-evorch ;;
    two) printf '%s\n' /nix/store/abcdefghijklmnopqrstuvwxyz0123456789abcd-evorch /nix/store/0123456789abcdfghijklmnpqrsvwxyz-other ;;
    zero) ;;
  esac
  exit 0
fi
case ${NIX_OUT:-one} in
  one) echo /nix/store/0123456789abcdfghijklmnpqrsvwxyz-evorch ;;
  two) printf '%s\n' /nix/store/0123456789abcdfghijklmnpqrsvwxyz-evorch /nix/store/0123456789abcdfghijklmnpqrsvwxyz-other ;;
  zero) ;;
esac
EOF
  cat >"$b/gh" <<'EOF'
#!/usr/bin/env bash
echo "gh $*" >>"$FX_CALLS"
[[ ${GH_FAIL:-} == 1 ]] && { echo 'simulated: gh failed' >&2; exit 1; }
[[ ${1:-} == api && ${2:-} == repos/turtton/evorch/git/tags/* ]] || { echo "gh stub: unexpected: $*" >&2; exit 64; }
o=${2#repos/turtton/evorch/git/tags/}
d=$(mktemp -d "${TMPDIR:-/tmp}/gh-stub.XXXXXXXX") || exit 1
[[ -n $d && -d $d ]] || exit 1
trap 'rm -rf -- "$d"' EXIT
"$FX_REAL_GIT" --git-dir="$FX_BARE" cat-file tag "$o" >"$d/raw" 2>/dev/null || { echo '{"message":"Not Found"}'; exit 1; }
awk 'NF == 0 { exit } { print }' "$d/raw" >"$d/hdr"
awk 'f { print } NF == 0 && !f { f = 1 }' "$d/raw" >"$d/rest"
n=$(grep -nE '^-----BEGIN (PGP|SSH) SIGNATURE-----$' "$d/rest" | tail -n 1 | cut -d: -f1)
if [[ -n $n ]]; then
  head -n "$((n - 1))" "$d/rest" >"$d/body"
  tail -n "+$n" "$d/rest" >"$d/sig"
else
  cp "$d/rest" "$d/body"
  : >"$d/sig"
fi
if [[ -n ${GH_SIG_HEADER:-} && -s $d/sig ]]; then
  { echo "$GH_SIG_HEADER"; tail -n +2 "$d/sig"; } >"$d/sig2"
  mv "$d/sig2" "$d/sig"
fi
tagger=$(grep '^tagger ' "$d/hdr")
re='^tagger (.*) <(.*)> ([0-9]+) ([+-][0-9]{4})$'
[[ $tagger =~ $re ]] || { echo 'gh stub: bad tagger' >&2; exit 65; }
tname=${BASH_REMATCH[1]} temail=${BASH_REMATCH[2]} tepoch=${BASH_REMATCH[3]}
tdate=$("$FX_REAL_DATE" -u -d "@$tepoch" +%Y-%m-%dT%H:%M:%SZ)
if [[ -s $d/sig ]]; then
  verified=${GH_VERIFIED:-true}
  reason=${GH_REASON:-valid}
else
  verified=false
  reason=${GH_REASON:-unsigned}
fi
jq -n --arg o "$o" --arg tag "$(sed -n 's/^tag //p' "$d/hdr")" --arg ot "$(sed -n 's/^type //p' "$d/hdr")" \
  --arg os "$(sed -n 's/^object //p' "$d/hdr")" --arg tn "$tname" --arg te "$temail" --arg td "$tdate" \
  --rawfile body "$d/body" --rawfile sig "$d/sig" --argjson verified "$verified" --arg reason "$reason" \
  --arg mode "${GH_MSG_MODE:-with-sig}" '{
    sha: $o, tag: $tag, object: {type: $ot, sha: $os},
    tagger: {name: $tn, email: $te, date: $td},
    message: (if $mode == "with-sig" then $body + $sig else $body end),
    verification: {verified: $verified, reason: $reason,
      signature: (if $sig == "" then null else $sig end), payload: null}}'
EOF
  chmod +x "$b/date" "$b/git" "$b/nix" "$b/gh"
}

# A fresh remote, work clone (main with two commits) and second clone; empty state.
fx_reset() {
  [[ -n ${FX_WORK:-} && -d $FX_WORK ]] || exit 1
  rm -rf -- "$FX_WORK/remote.git" "$FX_WORK/work" "$FX_WORK/other" "$FX_STATE" "$FX_WORK/msgs"
  mkdir -p "$FX_STATE" "$FX_WORK/msgs"
  : >"$FX_CALLS"
  export FAKE_NOW=$FX_NOW
  unset GH_FAIL GH_VERIFIED GH_REASON GH_SIG_HEADER GH_MSG_MODE NIX_OUT NIX_FAIL NIX_EVORCH_OUT NIX_EVORCH_FAIL NIX_HOOK NIX_BARRIER \
    GIT_WRAP_PUSH_LOSE GIT_WRAP_LSREMOTE_FAIL GIT_WRAP_LSREMOTE_FAIL_AFTER_PUSH
  "$FX_REAL_GIT" init -q --bare -b main "$FX_BARE"
  cat >"$FX_BARE/hooks/pre-receive" <<'EOF'
#!/bin/sh
if [ -e "$FX_STATE/reject" ]; then
  echo 'simulated: the remote rejects pushes' >&2
  exit 1
fi
EOF
  # After a push, the named ref is replaced by another (already present) object.
  cat >"$FX_BARE/hooks/post-receive" <<'EOF'
#!/bin/sh
[ -e "$FX_STATE/swap" ] || exit 0
read -r swap_ref swap_oid <"$FX_STATE/swap"
while read -r old new ref; do
  if [ "$ref" = "$swap_ref" ]; then
    "$FX_REAL_GIT" update-ref "$swap_ref" "$swap_oid"
  fi
done
EOF
  chmod +x "$FX_BARE/hooks/pre-receive" "$FX_BARE/hooks/post-receive"
  "$FX_REAL_GIT" init -q -b main "$FX_WORK/work"
  (
    cd "$FX_WORK/work" || exit 1
    "$FX_REAL_GIT" remote add origin https://github.com/turtton/evorch.git
    echo one >file
    "$FX_REAL_GIT" add file
    "$FX_REAL_GIT" commit -q -m 'first commit'
    echo two >>file
    "$FX_REAL_GIT" commit -q -am 'second commit'
    "$FX_REAL_GIT" push -q origin main
    "$FX_REAL_GIT" checkout -q -b side
    echo three >>file
    "$FX_REAL_GIT" commit -q -am 'side commit'
    "$FX_REAL_GIT" checkout -q main
  ) || exit 1
  FX_S=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse main)
  FX_FIRST=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse main~1)
  FX_SIDE=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse side)
  FX_TREE=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse 'main^{tree}')
  "$FX_REAL_GIT" clone -q https://github.com/turtton/evorch.git "$FX_WORK/other"
  : >"$FX_CALLS"
}

# The message file of a run tag or a candidate tag.
fx_run_msg() { # <sha> <built-at TS> [out path] -> path
  local f=$FX_WORK/msgs/run.$RANDOM$RANDOM
  printf 'evorch run\nsha %s\nbuilt-at %s\nout %s\n' "$1" "$2" "${3:-/nix/store/0123456789abcdfghijklmnpqrsvwxyz-evorch}" >"$f"
  printf '%s\n' "$f"
}
fx_candidate_msg() { # <sha> <built-at TS> -> path
  local f=$FX_WORK/msgs/cand.$RANDOM$RANDOM
  printf 'evorch candidate\nsha %s\nbuilt-at %s\n' "$1" "$2" >"$f"
  printf '%s\n' "$f"
}

# Create a signed tag in the work clone and push the object to a ref of the remote.
# Sets FX_OID. The local tag is removed again (the object stays in the remote).
fx_plant() { # <tag name> <target> <message file> <epoch> [committer email] [remote ref]
  local name=$1 target=$2 msg=$3 epoch=$4 email=${5:-$FX_EMAIL} dest=${6:-refs/tags/$1}
  (
    cd "$FX_WORK/work" || exit 1
    GIT_COMMITTER_DATE="@$epoch +0000" GIT_COMMITTER_EMAIL=$email \
      "$FX_REAL_GIT" tag -s -F "$msg" "$name" "$target" 2>/dev/null || exit 1
    o=$("$FX_REAL_GIT" rev-parse "refs/tags/$name")
    "$FX_REAL_GIT" push -q --no-follow-tags origin "$o:$dest" 2>/dev/null || exit 1
    "$FX_REAL_GIT" tag -d "$name" >/dev/null
    printf '%s\n' "$o" >"$FX_STATE/oid"
  ) || fail "fx_plant $name"
  FX_OID=$(<"$FX_STATE/oid")
}
fx_plant_unsigned() { # <tag name> <target>
  (
    cd "$FX_WORK/work" || exit 1
    GIT_COMMITTER_DATE="@$FX_BUILT +0000" "$FX_REAL_GIT" tag -a -m unsigned "$1" "$2" || exit 1
    o=$("$FX_REAL_GIT" rev-parse "refs/tags/$1")
    "$FX_REAL_GIT" push -q --no-follow-tags origin "$o:refs/tags/$1" 2>/dev/null || exit 1
    "$FX_REAL_GIT" tag -d "$1" >/dev/null
    printf '%s\n' "$o" >"$FX_STATE/oid"
  ) || fail "fx_plant_unsigned $1"
  FX_OID=$(<"$FX_STATE/oid")
}
fx_plant_lightweight() { # <tag name> <target>
  "$FX_REAL_GIT" -C "$FX_WORK/work" push -q origin "$2:refs/tags/$1" 2>/dev/null || fail "fx_plant_lightweight $1"
  FX_OID=$2
}
# A signed local tag that the remote does not have.
fx_local_tag() { # <tag name> <target> <message file> <epoch>
  GIT_COMMITTER_DATE="@$4 +0000" "$FX_REAL_GIT" -C "$FX_WORK/work" tag -s -F "$3" "$1" "$2" 2>/dev/null || fail "fx_local_tag $1"
  FX_OID=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse "refs/tags/$1")
}

fx_remote_oid() { "$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse -q --verify "refs/tags/$1" || true; }
fx_local_oid() { "$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse -q --verify "refs/tags/$1" || true; }
fx_remote_tags() { "$FX_REAL_GIT" --git-dir="$FX_BARE" for-each-ref --format='%(refname)' refs/tags; }
fx_calls() { cat "$FX_CALLS"; }
fx_count_calls() { grep -c -- "^$1" "$FX_CALLS" || true; }

# Run a command in the work clone; sets rc, out (stdout) and err (stderr).
fx_in_work() {
  local errfile=$FX_WORK/err
  out=$(cd "$FX_WORK/work" && "$@" 2>"$errfile")
  rc=$?
  err=$(<"$errfile")
}
fx_script() { # <script name> [args...]
  local script=$FX_ROOT/scripts/release/$1
  shift
  fx_in_work "$script" "$@"
}
