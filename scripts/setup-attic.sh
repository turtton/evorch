#!/usr/bin/env bash
# Log in to the attic server and decide whether this run pushes to the cache.
#
# The Nix jobs of ci.yml call this once after installing Nix. Environment:
#   EVENT_NAME      github.event_name
#   SAME_REPO       "true" when a pull request's head is in this repository
#   ATTIC_TOKEN     token of the cache `evorch` (pull and push). ci.yml passes it
#                   to non-pull-request events only: a pull request runs the pull
#                   request's own scripts, so it never receives this one.
#   ATTIC_PR_TOKEN  token for pull requests (pull and push on `evorch`). ci.yml
#                   passes it to pull requests only.
#
# There is one cache, `evorch`, for main and for same-repository pull requests.
# Premise: same-repository pull requests are trusted (their authors can push to
# the repository), so their builds may be pushed to the cache the flake and the
# pod image trust. Fork pull requests get no secrets: they log in without a
# token, read what `evorch` serves anonymously and push nothing.
#
# Every run reads `evorch`; a failure there fails the job (a silent cold build
# is worse).
#
# ATTIC_PUSH_CACHE is exported to later steps through GITHUB_ENV
# (scripts/push-attic.sh pushes to it; an empty value means "do not push").
#   not a pull request   evorch (the push steps themselves still run on main
#                        only)
#   pull request         evorch, only with ATTIC_PR_TOKEN on a same-repository
#                        PR; otherwise empty
# The maintainer-side setup (cache, retention, tokens) is in docs/dev/development.md.
set -euo pipefail

url=https://attic.taile2777.ts.net
cache=evorch

attic() {
  nix run --inputs-from . nixpkgs#attic-client -- "$@"
}

push_cache=$cache

if [ "${EVENT_NAME:-}" = pull_request ]; then
  # Whatever the environment holds, a pull request never uses ATTIC_TOKEN.
  token=
  push_cache=
  if [ -n "${ATTIC_PR_TOKEN:-}" ] && [ "${SAME_REPO:-}" = true ]; then
    token=$ATTIC_PR_TOKEN
    push_cache=$cache
  else
    echo "::notice::Pull request without ATTIC_PR_TOKEN (or from a fork): no token, nothing is pushed"
  fi
else
  token=${ATTIC_TOKEN:-}
fi

# `home` is the client's name for the server, not a cache.
attic login --set-default home "$url" "$token"
attic use "$cache"

echo "ATTIC_PUSH_CACHE=$push_cache" >> "${GITHUB_ENV:-/dev/stdout}"
