#!/usr/bin/env bash
# Shared functions of the local release scripts (build-and-tag.sh, mark-candidate.sh).
# Sourced, never executed; the caller chooses the shell options. Later units may add
# functions, but the meaning of the existing ones (the tag contract D1 and the trust
# rule of rel_validate_tag, D2) does not change.
#
# Tag contract (D1). Signed annotated tags only; the message is exactly these lines:
#   run/<40-hex SHA>     "evorch run" / "sha <S>" / "built-at <TS>" / "out <store path>"
#   candidate/<TS>       "evorch candidate" / "sha <S>" / "built-at <TS of the run tag>"
# <TS> is YYYYMMDDTHHMMSSZ (UTC). The tagger date equals the TS of the tag (run: the
# built-at, candidate: its own name).
#
# Local refs are never overwritten, forced or fetched. The only deletion is of the
# object this run created, by value (`update-ref -d <ref> <oid>`).

# shellcheck disable=SC2034 # read by the scripts that source this file
REL_REPO='turtton/evorch'
REL_TRUSTED_EMAIL='top.gear7509@turtton.net'
REL_SOAK_SECONDS=86400
REL_SIGNED_OID=''

rel_err() { printf 'error: %s\n' "$*" >&2; }
# The manual fixes F1..F7 are described in docs/dev/release.md ("Manual fixes").
rel_fix() { printf 'error: %s: %s (see docs/dev/release.md, Manual fixes)\n' "$1" "$2" >&2; }

# The raw remote.origin.url (not rewritten by url.*.insteadOf) must point at the
# project repository on github.com.
rel_check_origin() {
  local url re
  url=$(git config --get remote.origin.url) || { rel_err 'remote "origin" is not configured'; return 2; }
  re='^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)turtton/evorch(\.git)?$'
  if [[ $url =~ $re ]]; then return 0; fi
  rel_err "remote.origin.url is not github.com/$REL_REPO: $url"
  return 2
}

# The committer identity is the trusted email and the signature format is GPG or SSH.
# Checked before anything is built so that a wrong setup stops early.
rel_check_signer() {
  local ident email fmt
  ident=$(git var GIT_COMMITTER_IDENT) || { rel_err 'no committer identity'; return 2; }
  email=${ident#*<}
  email=${email%%>*}
  if [[ $email != "$REL_TRUSTED_EMAIL" ]]; then
    rel_err "the committer email is not $REL_TRUSTED_EMAIL"
    return 2
  fi
  fmt=$(git config --get gpg.format || true)
  case $fmt in
    '' | openpgp | ssh) return 0 ;;
    *) rel_err "gpg.format=$fmt is not accepted (openpgp or ssh)"; return 2 ;;
  esac
}

# The current time is the real clock and nothing else (tests put a `date` stub on PATH).
rel_now_epoch() { date -u +%s; }
rel_ts() { # EPOCH -> TS
  [[ ${1:-} =~ ^[0-9]+$ ]] || return 1
  date -u -d "@$1" +%Y%m%dT%H%M%SZ
}
rel_ts_epoch() { # TS -> EPOCH; the TS must survive the round trip
  local ts=${1:-} e
  [[ $ts =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || return 1
  e=$(date -u -d "${ts:0:4}-${ts:4:2}-${ts:6:2} ${ts:9:2}:${ts:11:2}:${ts:13:2} UTC" +%s 2>/dev/null) || return 1
  [[ $(rel_ts "$e") == "$ts" ]] || return 1
  printf '%s\n' "$e"
}

# `--refmap=` turns off the configured remote.origin.fetch mappings: only the explicit
# refspec applies, so a configured mapping can never touch a local (signed) tag.
rel_fetch_main() {
  git fetch --quiet --no-tags --no-write-fetch-head --refmap= origin '+refs/heads/main:refs/remotes/origin/main' ||
    { rel_err 'fetching origin/main failed'; return 2; }
}
rel_resolve_rev() { # REV -> 40-hex commit SHA
  local rev=$1 s
  s=$(git rev-parse --verify --end-of-options "$rev^{commit}" 2>/dev/null) || { rel_err "not a commit: $rev"; return 2; }
  [[ $s =~ ^[0-9a-f]{40}$ ]] || { rel_err "not a 40-hex commit: $rev"; return 2; }
  printf '%s\n' "$s"
}
rel_on_main() { # S
  git merge-base --is-ancestor "$1" refs/remotes/origin/main 2>/dev/null
}

# What the remote has for the tag NAME. A ref name must match exactly (ls-remote
# patterns match the tail of a name). 0: both lines, prints "<tag oid> <peeled oid>";
# 3: only the ref itself (lightweight, prints "<oid>"); 1: none; 2: the query failed
# or the answer is not a clean one.
rel_remote_ref() {
  local name=$1 out o r parent='' peeled='' np=0 nq=0
  out=$(git ls-remote origin "refs/tags/$name" "refs/tags/$name^{}") || return 2
  while IFS=$'\t' read -r o r; do
    [[ -n $o ]] || continue
    if [[ $r == "refs/tags/$name" ]]; then
      parent=$o
      np=$((np + 1))
    elif [[ $r == "refs/tags/$name^{}" ]]; then
      peeled=$o
      nq=$((nq + 1))
    fi
  done <<<"$out"
  ((np <= 1 && nq <= 1)) || return 2
  if ((np == 1 && nq == 1)); then
    printf '%s %s\n' "$parent" "$peeled"
    return 0
  elif ((np == 1)); then
    printf '%s\n' "$parent"
    return 3
  elif ((nq == 1)); then
    return 2
  fi
  return 1
}

# Field `$2` of the JSON `$1`, raw, or empty when absent.
rel__jf() { printf '%s' "$1" | jq -r "$2 // empty"; }
# Exact (trailing newlines kept) string value of the field `$3` of the JSON `$2` into the variable named `$1`.
rel__jraw() { # VAR JSON FILTER
  local v
  v=$(printf '%s' "$2" | jq -j "$3 // \"\""; printf x) || return 1
  printf -v "$1" '%s' "${v%x}"
}

# Trust decision for the remote tag REF of kind KIND (run|candidate) on commit S.
# 0: accepted, prints "<tag oid> <built-at TS>"; 1: rejected; 2: the query failed.
# Accepted only when the remote has the annotated tag, GitHub verifies its signature
# (GPG or SSH), the tagger email is REL_TRUSTED_EMAIL, and the tag object matches the
# tag contract (names, message lines, tagger date, times).
rel_validate_tag() {
  local ref=$1 s=$2 kind=$3
  local rr rc o p json reason sig sigline msg tdate tepoch now
  local -a L
  [[ $s =~ ^[0-9a-f]{40}$ ]] || return 1
  rr=$(rel_remote_ref "$ref"); rc=$?
  case $rc in
    0) ;;
    2) rel_err "querying the remote tag $ref failed"; return 2 ;;
    *) return 1 ;;
  esac
  read -r o p <<<"$rr"
  [[ $p == "$s" ]] || return 1
  json=$(gh api "repos/$REL_REPO/git/tags/$o") || { rel_err "gh api failed for the tag object $o"; return 2; }
  printf '%s' "$json" | jq -e . >/dev/null 2>&1 || { rel_err 'gh api returned no JSON'; return 2; }
  [[ $(rel__jf "$json" .sha) == "$o" ]] || return 1
  [[ $(rel__jf "$json" .tag) == "$ref" ]] || return 1
  [[ $(rel__jf "$json" .object.type) == commit ]] || return 1
  [[ $(rel__jf "$json" .object.sha) == "$s" ]] || return 1
  reason=$(rel__jf "$json" .verification.reason)
  if ! printf '%s' "$json" | jq -e '.verification.verified == true' >/dev/null; then
    case $reason in
      gpgverify_error | gpgverify_unavailable) rel_err "GitHub could not verify the signature ($reason)"; return 2 ;;
    esac
    return 1
  fi
  rel__jraw sig "$json" .verification.signature || return 2
  sigline=${sig%%$'\n'*}
  case $sigline in
    '-----BEGIN PGP SIGNATURE-----' | '-----BEGIN SSH SIGNATURE-----') ;;
    *) return 1 ;;
  esac
  printf '%s' "$json" | jq -e --arg e "$REL_TRUSTED_EMAIL" '.tagger.email == $e' >/dev/null || return 1

  # Message: only the trailing part equal to the verified signature may be removed.
  rel__jraw msg "$json" .message || return 2
  if [[ -n $sig && $msg == *"$sig" ]]; then msg=${msg%"$sig"}; fi
  [[ $msg == *$'\n' ]] || return 1
  mapfile -t L <<<"${msg%$'\n'}"
  tdate=$(rel__jf "$json" .tagger.date)
  [[ -n ${tdate//[[:space:]]/} ]] || return 1
  tepoch=$(date -u -d "$tdate" +%s 2>/dev/null) || return 1
  now=$(rel_now_epoch) || return 2
  local built_ts built_epoch name_ts name_epoch
  case $kind in
    run)
      [[ $ref == "run/$s" && ${#L[@]} -eq 4 ]] || return 1
      [[ ${L[0]} == 'evorch run' && ${L[1]} == "sha $s" ]] || return 1
      [[ ${L[2]} == built-at\ * && ${L[3]} =~ ^out\ /nix/store/[^[:space:]]+$ ]] || return 1
      built_ts=${L[2]#built-at }
      built_epoch=$(rel_ts_epoch "$built_ts") || return 1
      ((tepoch == built_epoch && built_epoch <= now)) || return 1
      ;;
    candidate)
      [[ $ref == candidate/* && ${#L[@]} -eq 3 ]] || return 1
      [[ ${L[0]} == 'evorch candidate' && ${L[1]} == "sha $s" && ${L[2]} == built-at\ * ]] || return 1
      built_ts=${L[2]#built-at }
      built_epoch=$(rel_ts_epoch "$built_ts") || return 1
      name_ts=${ref#candidate/}
      name_epoch=$(rel_ts_epoch "$name_ts") || return 1
      ((tepoch == name_epoch && built_epoch + REL_SOAK_SECONDS <= name_epoch && name_epoch <= now)) || return 1
      ;;
    *) return 1 ;;
  esac
  printf '%s %s\n' "$o" "$built_ts"
}

# Delete the object this run created, only while the ref still has that value.
rel__drop_own() { # NAME OID
  local name=$1 oid=$2
  git update-ref -d "refs/tags/$name" "$oid"
}

# Create the signed annotated tag NAME on S with the message file MSG and tagger date
# E (epoch), and push exactly that object. The tag is created without -f, so an
# existing local ref makes it fail and stay untouched. On success REL_SIGNED_OID is
# the object. 0: pushed (or the push response was lost and the remote has our
# object); 3: the remote has another tag of that name (our object is dropped);
# 1: failure (nothing of ours is left behind, except what a failed own-check keeps).
rel_sign_push() {
  local name=$1 s=$2 msg=$3 e=$4 o rr rc p raw tagger_re
  local -a H
  REL_SIGNED_OID=''
  if git rev-parse -q --verify "refs/tags/$name" >/dev/null; then
    rel_fix F4 "the local tag $name exists (a parallel run?)"
    return 1
  fi
  if ! GIT_COMMITTER_DATE="@$e +0000" git tag -s -F "$msg" "$name" "$s"; then
    if git rev-parse -q --verify "refs/tags/$name" >/dev/null; then
      rel_fix F4 "the local tag $name appeared while signing (a parallel run?)"
    else
      rel_err "signing the tag $name failed; no tag was created"
    fi
    return 1
  fi
  o=$(git rev-parse -q --verify "refs/tags/$name") || { rel_err "the tag $name is missing after signing"; return 1; }
  REL_SIGNED_OID=$o
  # Is it the object this run asked for?
  raw=$(git cat-file tag "$o") || { rel_err "cannot read the tag object $o"; return 1; }
  mapfile -t H <<<"${raw%%$'\n\n'*}"
  tagger_re="^tagger .* <.*> $e \\+0000\$"
  if [[ $(git cat-file -t "$o") != tag || ${#H[@]} -ne 4 || ${H[0]} != "object $s" ||
    ${H[1]} != 'type commit' || ${H[2]} != "tag $name" || ! ${H[3]} =~ $tagger_re ]] ||
    ! printf '%s\n' "${raw#*$'\n\n'}" |
      awk '/^-----BEGIN (PGP|SSH) SIGNATURE-----$/ { exit } { print }' |
      cmp -s - "$msg"; then
    rel_err "the tag $name is not the object this run created; left as it is"
    return 1
  fi
  if [[ $raw != *$'\n-----BEGIN PGP SIGNATURE-----\n'* && $raw != *$'\n-----BEGIN SSH SIGNATURE-----\n'* ]]; then
    rel_err "the tag $name carries no PGP or SSH signature"
    rel__drop_own "$name" "$o"
    return 1
  fi
  # stdout of the script is its result: the output of push and of its hooks goes to stderr.
  if git push --no-follow-tags origin "$o:refs/tags/$name" >&2; then return 0; fi
  # The push failed. The response may have been lost, so ask the remote once.
  rr=$(rel_remote_ref "$name"); rc=$?
  case $rc in
    0)
      read -r p _ <<<"$rr"
      if [[ $p == "$o" ]]; then return 0; fi
      rel__drop_own "$name" "$o"
      return 3
      ;;
    3)
      rel__drop_own "$name" "$o"
      return 3
      ;;
    *)
      rel_fix F3 "pushing $name failed and the remote state is unknown"
      rel__drop_own "$name" "$o"
      return 1
      ;;
  esac
}
