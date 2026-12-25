#!/usr/bin/env bash
# SPIKE ONLY (never merged): make one crate see the Unix names of spike/facade on Windows, so
# that the errors behind the missing Unix API become visible. Run it in a throwaway checkout
# (CI); it edits the crate in place:
#   * the facade crates become Windows dependencies and shadow std, rustix, libc and tokio;
#   * what is cfg(unix) is compiled on Windows too.
# Usage: scripts/spike-facade.sh <crate>
set -euo pipefail
crate=$1
dir=crates/$crate
{
  echo
  echo "[target.'cfg(windows)'.dependencies.spike-std]"
  echo 'path = "../../spike/facade/std"'
  for name in rustix libc tokio; do
    echo "[target.'cfg(windows)'.dependencies.spike-$name]"
    echo "path = \"../../spike/facade/$name\""
  done
} >>"$dir/Cargo.toml"

shadow() { # <crate root>
  awk '
    !done && open == 0 && !/^[[:space:]]*(\/\/|#!\[|$)/ {
      for (i = split("std rustix libc tokio", name, " "); i > 0; i--)
        print "#[cfg(windows)]\n#[allow(unused_extern_crates)]\nextern crate spike_" name[i] " as " name[i] ";"
      done = 1
    }
    !done && (open || /^#!\[/) { open += gsub(/\[/, "[") - gsub(/\]/, "]") }
    { print }
  ' "$1" >"$1.spike"
  mv "$1.spike" "$1"
}
shadow "$dir/src/lib.rs"

# In every cfg predicate, "unix" now includes Windows. core-instance and the other crates that
# have a real Windows branch are never given to this script.
find "$dir/src" -name '*.rs' -print0 |
  xargs -0 sed -i -E '/cfg(_attr)?!?\(/ s/([(, ])unix([,)])/\1any(unix, windows)\2/g'
