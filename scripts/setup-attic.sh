#!/usr/bin/env bash
# Log in to the attic server and decide which cache this run may push to.
#
# The Nix jobs of ci.yml call this once after installing Nix. Environment:
#   EVENT_NAME      github.event_name
#   SAME_REPO       "true" when a pull request's head is in this repository
#   ATTIC_TOKEN     token of the main cache `evorch`: pull and push on it. ci.yml
#                   passes it to non-pull-request events only; a pull request
#                   never receives it, because it can push to `evorch` and a pull
#                   request runs the pull request's own scripts.
#   ATTIC_PR_CACHE  name of the PR cache, without a server prefix; empty or unset
#                   means evorch-pr
#   ATTIC_PR_TOKEN  token of the private PR cache: push on it only, pull on it and
#                   on `evorch`. ci.yml passes it to pull requests only.
#
# Premise: same-repository pull requests are trusted (their authors can push).
# Keeping their paths in a separate cache keeps unmerged builds out of `evorch`,
# which the flake and the pod image trust. Fork pull requests get no secrets.
#
# Read side: every run reads the main cache `evorch` (a failure there fails the
# job: a silent cold build is worse). On top of that, only a pull request that
# will push (same repository, with ATTIC_PR_TOKEN) also tries to read the PR
# cache (`evorch-pr` by default), so a PR reuses what an earlier run of a PR
# built. That read is best effort: a missing cache or a token without pull
# permission on it only produces a warning and the run keeps using `evorch`
# alone. main, the pod image and a pull request without a token never read the
# PR cache.
#
# Write side: ATTIC_PUSH_CACHE is exported to later steps through GITHUB_ENV
# (scripts/push-attic.sh pushes to it; an empty value means "do not push").
#   not a pull request   evorch (the push steps themselves still run on main
#                        only). main never pushes to the PR cache.
#   pull request         the PR cache, only with ATTIC_PR_TOKEN on a same-repository
#                        PR and a usable PR cache name; otherwise empty. A pull
#                        request never pushes to `evorch`.
# A pull request without ATTIC_PR_TOKEN (and a fork's, which has no secrets)
# logs in without a token: it reads what `evorch` serves anonymously and pushes
# nothing.
# The maintainer-side setup (caches, retention, tokens) is in docs/dev/development.md.
set -euo pipefail

url=https://attic.taile2777.ts.net
main_cache=evorch
pr_cache=${ATTIC_PR_CACHE:-evorch-pr}

attic() {
  nix run --inputs-from . nixpkgs#attic-client -- "$@"
}

push_cache=$main_cache
pr_push=false

if [ "${EVENT_NAME:-}" = pull_request ]; then
  # Whatever the environment holds, a pull request never uses ATTIC_TOKEN.
  token=
  push_cache=
  if [ -n "${ATTIC_PR_TOKEN:-}" ] && [ "${SAME_REPO:-}" = true ]; then
    token=$ATTIC_PR_TOKEN
    pr_push=true
  else
    echo "::notice::Pull request without ATTIC_PR_TOKEN (or from a fork): no token, nothing is pushed"
  fi
else
  token=${ATTIC_TOKEN:-}
fi

# `home` is the client's name for the server, not a cache.
attic login --set-default home "$url" "$token"
attic use "$main_cache"

# Only a same-repository pull request with ATTIC_PR_TOKEN uses the PR cache.
# Only a bare cache name is accepted: `server:cache` would address another
# server's cache, and the main cache's own name is refused.
if [ "$pr_push" != true ]; then
  : # main, the pod image and a PR without the PR token read the main cache only
elif ! [[ $pr_cache =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
  echo "::warning::ATTIC_PR_CACHE '$pr_cache' is not a plain cache name; the PR cache is not used, nothing is pushed"
elif [ "$pr_cache" = "$main_cache" ]; then
  echo "::warning::ATTIC_PR_CACHE names the main cache $main_cache; refusing to push pull request paths to it"
elif attic use "$pr_cache"; then
  push_cache=$pr_cache
else
  echo "::warning::attic cache $pr_cache is not readable with this token (missing cache or no pull permission); using the main cache only, nothing is pushed"
fi

echo "ATTIC_PUSH_CACHE=$push_cache" >> "${GITHUB_ENV:-/dev/stdout}"
