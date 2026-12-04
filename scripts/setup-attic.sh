#!/usr/bin/env bash
# Log in to the attic server and decide which cache this run may push to.
#
# The Nix jobs of ci.yml call this once after installing Nix. Environment:
#   EVENT_NAME      github.event_name
#   SAME_REPO       "true" when a pull request's head is in this repository
#   ATTIC_TOKEN     token of the main cache (read and push); may be empty
#   ATTIC_PR_CACHE  name of the PR cache; empty or unset means home-pr
#   ATTIC_PR_TOKEN  token of the short-retention PR cache: push on it only, pull
#                   on both caches; may be empty
#
# Read side (every run): the main cache `home`, so a PR build still substitutes
# the dependency derivations main built. Pull requests that can use ATTIC_PR_TOKEN
# also read the PR cache (`home-pr` by default), so a rerun of the same PR reuses its paths.
#
# Write side: ATTIC_PUSH_CACHE is exported to later steps through GITHUB_ENV
# (scripts/push-attic.sh pushes to it; an empty value means "do not push").
#   not a pull request   home (the existing main behaviour; the push steps
#                        themselves still run on main only)
#   pull request         the PR cache, only with ATTIC_PR_TOKEN on a same-repository
#                        PR and a reachable PR cache that is not `home`; otherwise
#                        empty. A
#                        pull request never pushes to `home`.
# Without ATTIC_PR_TOKEN a pull request logs in with ATTIC_TOKEN (read only
# use), as before; a fork's pull request has neither and keeps working as it did.
# The maintainer-side setup (cache, retention, token) is in docs/development.md.
set -euo pipefail

url=https://attic.taile2777.ts.net
main_cache=home
pr_cache=${ATTIC_PR_CACHE:-home-pr}

attic() {
  nix run --inputs-from . nixpkgs#attic-client -- "$@"
}

token=${ATTIC_TOKEN:-}
push_cache=$main_cache
use_pr_cache=false

if [ "${EVENT_NAME:-}" = pull_request ]; then
  push_cache=
  if [ -n "${ATTIC_PR_TOKEN:-}" ] && [ "${SAME_REPO:-}" = true ]; then
    token=$ATTIC_PR_TOKEN
    use_pr_cache=true
  else
    echo "::notice::Pull request without ATTIC_PR_TOKEN (or from a fork): reading the main attic cache only, nothing is pushed"
  fi
fi

attic login --set-default home "$url" "$token"
attic use "$main_cache"

if [ "$use_pr_cache" = true ]; then
  if [ "$pr_cache" = "$main_cache" ]; then
    echo "::warning::ATTIC_PR_CACHE names the main cache $main_cache; refusing to push pull request paths to it"
  elif attic use "$pr_cache"; then
    push_cache=$pr_cache
  else
    echo "::warning::attic cache $pr_cache is not usable with ATTIC_PR_TOKEN; reading the main cache only, nothing is pushed"
  fi
fi

echo "ATTIC_PUSH_CACHE=$push_cache" >> "${GITHUB_ENV:-/dev/stdout}"
