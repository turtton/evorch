#!/usr/bin/env bash
# Fail when an ELF below <dir> needs a glibc symbol version newer than <ceiling> (e.g. 2.35).
#
# Usage: scripts/dist/glibc-ceiling.sh <ceiling> <dir>
set -euo pipefail
ceiling=${1:?usage: glibc-ceiling.sh <ceiling> <dir>}
dir=${2:?usage: glibc-ceiling.sh <ceiling> <dir>}
# shellcheck source=scripts/dist/lib.sh
source "$(dirname "$0")/lib.sh"
checked=0
failed=0
while IFS= read -r -d '' file; do
  dist_is_elf "$file" || continue
  checked=$((checked + 1))
  max=$(readelf -W --version-info "$file" | { grep -o 'GLIBC_[0-9][0-9.]*' || true; } \
    | sed 's/^GLIBC_//' | sort -uV | tail -n 1)
  [[ -n $max ]] || continue
  if [[ $(printf '%s\n%s\n' "$max" "$ceiling" | sort -V | tail -n 1) != "$ceiling" ]]; then
    echo "glibc-ceiling: $file needs GLIBC_$max, above $ceiling" >&2
    failed=1
  fi
done < <(find "$dir" -type f -print0)
((checked > 0)) || dist_die "no ELF below $dir"
((failed == 0)) || exit 1
echo "glibc-ceiling: $checked ELF files need at most GLIBC_$ceiling"
