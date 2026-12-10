#!/usr/bin/env bash
# The baseline gate of the dylint lints (docs/dev/dylint.md, "Baseline").
#
# A baseline freezes the sites that existed when a lint was introduced, so that
# only a new site fails. This script compares the JSON messages of one
# `cargo dylint ... -- --message-format=json` run with the baselines and never
# turns a failed or incomplete run into "no violations".
#
#   dylint-baseline.sh compare   --json FILE --baselines DIR [--targets FILE] [--root DIR]
#   dylint-baseline.sh shrink    --json FILE --baselines DIR [--targets FILE] [--root DIR]
#   dylint-baseline.sh bootstrap --json FILE --baselines DIR --lint NAME [--targets FILE] [--root DIR]
#
# compare    exits 0 only when the run completed, covered every target, and no
#            site is new (a site that no longer exists is only listed).
# shrink     lowers the counts of DIR/*.tsv to what the run found, and deletes
#            the entries that are gone. It never adds a site or raises a count.
# bootstrap  writes DIR/<lint>.tsv from the run. It is the one way to freeze new
#            sites, for a lint that is introduced; it refuses to overwrite.
#
# A baseline is DIR/<lint>.tsv: `#` comment lines, then one line per site group
#   <lint> TAB <repo-relative path> TAB <owning item> TAB <site> TAB <count>
# The key is the diagnostic's own `evorch-item:` and `evorch-site:` notes (see
# lints/src/site.rs): no line number, no absolute path, no message text.
# `evorch_unjustified_suppression` is never frozen: it fails whenever it appears.
#
#   --partial  the run covered part of the workspace: do not list entries as gone
#
# Exit status: 0 pass, 1 the run violates the baseline, 2 usage or bad input.
set -euo pipefail

die() { echo "dylint-baseline: $*" >&2; exit 2; }

command -v jq >/dev/null || die "jq is required"

mode=${1:-}
[[ -n "$mode" ]] || die "usage: $0 compare|shrink|bootstrap --json FILE --baselines DIR [--targets FILE] [--root DIR] [--lint NAME]"
shift

json="" baselines="" targets="" partial=0 root="" lint=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --json) json=${2:?--json needs a file}; shift 2 ;;
    --baselines) baselines=${2:?--baselines needs a directory}; shift 2 ;;
    --targets) targets=${2:?--targets needs a file}; shift 2 ;;
    --root) root=${2:?--root needs a directory}; shift 2 ;;
    --partial) partial=1; shift ;;
    --lint) lint=${2:?--lint needs a name}; shift 2 ;;
    *) die "unknown option: $1" ;;
  esac
done
[[ -f "$json" ]] || die "--json: no such file: $json"
[[ -d "$baselines" ]] || die "--baselines: no such directory: $baselines"
[[ -z "$targets" || -f "$targets" ]] || die "--targets: no such file: $targets"
[[ -n "$root" ]] || root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
root=${root%/}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# --- the run itself must be complete -----------------------------------------
# Every line must be JSON: a truncated or garbled run is not "no violations".
if ! jq -e . "$json" >/dev/null 2>"$work/jq.err"; then
  echo "dylint-baseline: $json is not a stream of JSON messages: $(head -1 "$work/jq.err")" >&2
  exit 1
fi
# cargo ends a build with `build-finished`; only success=true counts.
finished=$(jq -rs '[.[] | select(.reason == "build-finished")] | if length == 0 then "missing" else (map(.success) | if all then "ok" else "failed" end) end' "$json")
case "$finished" in
  ok) ;;
  missing) echo "dylint-baseline: no build-finished message: the run did not complete" >&2; exit 1 ;;
  *) echo "dylint-baseline: cargo reported a failed build" >&2; exit 1 ;;
esac
if [[ -n "$targets" ]]; then
  jq -r --arg root "$root/" 'select(.reason == "compiler-artifact") | [.package_id, .target.name, (.target.kind | join(",")), (.target.src_path | ltrimstr($root))] | @tsv' "$json" | LC_ALL=C sort -u > "$work/seen-targets"
  grep -v '^$' "$targets" | LC_ALL=C sort -u > "$work/want-targets"
  missing=$(LC_ALL=C comm -13 "$work/seen-targets" "$work/want-targets")
  if [[ -n "$missing" ]]; then
    echo "dylint-baseline: targets of the workspace the run never reported (not checked; <package id> <name> <kind> <source file>):" >&2
    sed 's/^/  /' <<< "$missing" >&2
    exit 1
  fi
fi

# --- what the run found ------------------------------------------------------
# lint, path, item, site, line, column, level; one line per distinct source
# site (several targets of a package check the same file, and cargo replays
# the diagnostics of a unit that is up to date, so a site repeats).
jq -r --arg root "$root/" '
  select(.reason == "compiler-message") | .message
  | select((.code.code // "") | startswith("evorch_"))
  | . as $m
  | ([$m.spans[] | select(.is_primary)][0]) as $s
  | ([$m.children[] | select(.message | startswith("evorch-item: ")) | .message | ltrimstr("evorch-item: ")][0] // "") as $item
  | ([$m.children[] | select(.message | startswith("evorch-site: ")) | .message | ltrimstr("evorch-site: ")][0] // "") as $site
  | [$m.code.code, (($s.file_name // "") | ltrimstr($root)), $item, $site, (($s.line_start // 0) | tostring), (($s.column_start // 0) | tostring), $m.level]
  | @tsv' "$json" | LC_ALL=C sort -u > "$work/found.tsv"

# A diagnostic of an evorch lint that does not name its site cannot be keyed.
if awk -F'\t' '$1 != "evorch_unjustified_suppression" && ($3 == "" || $4 == "" || $2 == "")' "$work/found.tsv" | grep -q .; then
  echo "dylint-baseline: a diagnostic carries no evorch-item/evorch-site note or no file:" >&2
  awk -F'\t' '$1 != "evorch_unjustified_suppression" && ($3 == "" || $4 == "" || $2 == "")' "$work/found.tsv" >&2
  exit 1
fi
case "$(awk -F'\t' '$2 ~ /^\// {print "abs"}' "$work/found.tsv" | head -1)" in
  abs) echo "dylint-baseline: a diagnostic is outside the repository (absolute path):" >&2
       awk -F'\t' '$2 ~ /^\//' "$work/found.tsv" >&2; exit 1 ;;
esac

# found-counts.tsv: lint, path, item, site, count
awk -F'\t' '$1 != "evorch_unjustified_suppression" { k = $1 "\t" $2 "\t" $3 "\t" $4; n[k]++ }
  END { for (k in n) print k "\t" n[k] }' "$work/found.tsv" | LC_ALL=C sort > "$work/found-counts.tsv"

# --- the baselines -----------------------------------------------------------
read_baselines() { # prints every baseline line (without comments) on stdout
  local f
  shopt -s nullglob
  for f in "$baselines"/*.tsv; do
    awk -F'\t' -v file="$f" '
      /^#/ || /^[[:space:]]*$/ { next }
      NF != 5 || $5 !~ /^[1-9][0-9]*$/ || $1 == "" || $2 == "" || $3 == "" || $4 == "" {
        print "dylint-baseline: " file ":" NR ": need <lint> <path> <item> <site> <count>, count >= 1" > "/dev/stderr"; bad = 1; next }
      $1 == "evorch_unjustified_suppression" {
        print "dylint-baseline: " file ":" NR ": evorch_unjustified_suppression is never frozen" > "/dev/stderr"; bad = 1; next }
      { print }
      END { exit bad }' "$f" || return 1
  done
}
read_baselines | LC_ALL=C sort > "$work/base.tsv" || die "bad baseline"
if [[ -n "$(cut -f1-4 "$work/base.tsv" | uniq -d)" ]]; then
  die "a baseline names the same site group twice: $(cut -f1-4 "$work/base.tsv" | uniq -d | head -1)"
fi

# --- compare -----------------------------------------------------------------
# new.tsv: groups that have more sites than the baseline allows (all of them,
# since which of the equal-looking sites is the new one cannot be told).
join_groups() {
  awk -F'\t' -v OFS='\t' '
    FILENAME == ARGV[1] { allowed[$1 FS $2 FS $3 FS $4] = $5; next }
    { k = $1 FS $2 FS $3 FS $4; a = (k in allowed) ? allowed[k] : 0; print $0, a }' \
    "$work/base.tsv" "$work/found-counts.tsv"
}
join_groups | awk -F'\t' '$5 > $6' > "$work/over.tsv"
# gone.tsv: baseline groups with fewer sites now than frozen.
awk -F'\t' -v OFS='\t' '
  FILENAME == ARGV[1] { found[$1 FS $2 FS $3 FS $4] = $5; next }
  { k = $1 FS $2 FS $3 FS $4; f = (k in found) ? found[k] : 0; if (f < $5) print $0, f }' \
  "$work/found-counts.tsv" "$work/base.tsv" > "$work/gone.tsv"
awk -F'\t' '$1 == "evorch_unjustified_suppression"' "$work/found.tsv" > "$work/unjustified.tsv"

report() {
  local status=0
  if [[ -s "$work/unjustified.tsv" ]]; then
    status=1
    echo "violation: an evorch lint is suppressed without a reason, or in a scope wider than one item/statement:"
    awk -F'\t' '{ printf "  %s:%s:%s\n", $2, $5, $6 }' "$work/unjustified.tsv"
    echo "  fix: #[cfg_attr(dylint_lib = \"evorch_lints\", allow(<lint>, reason = \"...\"))] on the item or statement (docs/dev/dylint.md)"
  fi
  if [[ -s "$work/over.tsv" ]]; then
    status=1
    while IFS=$'\t' read -r l p item site n allowed; do
      echo "violation: $l: $n site(s) in $p, in \`$item\`, but the baseline freezes $allowed:"
      echo "  site: $site"
      awk -F'\t' -v l="$l" -v p="$p" -v item="$item" -v site="$site" \
        '$1 == l && $2 == p && $3 == item && $4 == site { printf "  at %s:%s:%s\n", $2, $5, $6 }' "$work/found.tsv"
      echo "  fix: remove the site (preferred), or except the smallest item/statement with a reason (docs/dev/dylint.md); the baseline is not extended"
    done < "$work/over.tsv"
  fi
  if [[ "$partial" == 0 && -s "$work/gone.tsv" ]]; then
    echo "note: baseline entries with fewer sites than frozen (shrink them in this PR: scripts/check-dylint.sh shrink-baseline):"
    awk -F'\t' '{ printf "  %s %s `%s` frozen %s, now %s\n", $1, $2, $3, $5, $6 }' "$work/gone.tsv"
  fi
  return "$status"
}

case "$mode" in
  compare)
    if report; then
      echo "dylint baseline: ok ($(wc -l < "$work/found-counts.tsv") site group(s) found, all frozen; $([[ "$partial" == 1 ]] && echo "partial run" || echo "$(wc -l < "$work/gone.tsv") shrinkable"))"
    else
      exit 1
    fi
    ;;
  shrink)
    if [[ -s "$work/over.tsv" || -s "$work/unjustified.tsv" ]]; then
      report || true
      die "refusing to shrink: the run has violations (shrink only removes entries)"
    fi
    shopt -s nullglob
    for f in "$baselines"/*.tsv; do
      awk -F'\t' -v OFS='\t' '
        FILENAME == ARGV[1] { found[$1 FS $2 FS $3 FS $4] = $5; next }
        /^#/ || /^[[:space:]]*$/ { print; next }
        { k = $1 FS $2 FS $3 FS $4; f = (k in found) ? found[k] : 0
          if (f > $5) f = $5
          if (f > 0) print $1, $2, $3, $4, f }' "$work/found-counts.tsv" "$f" > "$work/shrunk.tsv"
      cat "$work/shrunk.tsv" > "$f"
    done
    echo "dylint baseline: shrunk to the sites that remain"
    ;;
  bootstrap)
    [[ -n "$lint" ]] || die "bootstrap needs --lint NAME"
    [[ "$lint" != evorch_unjustified_suppression ]] || die "evorch_unjustified_suppression is never frozen"
    out="$baselines/$lint.tsv"
    [[ ! -e "$out" ]] || die "$out exists; bootstrap only creates a baseline"
    {
      echo "# Sites of $lint that existed when the lint was introduced (docs/dev/dylint.md, \"Baseline\")."
      echo "# lint, path, owning item, site, count. Only ever shrunk: scripts/check-dylint.sh shrink-baseline."
      awk -F'\t' -v OFS='\t' -v l="$lint" '$1 == l' "$work/found-counts.tsv"
    } > "$out"
    echo "dylint baseline: wrote $out ($(awk -F'\t' -v l="$lint" '$1 == l' "$work/found-counts.tsv" | wc -l) group(s)); review before committing"
    ;;
  *) die "unknown mode: $mode" ;;
esac
