#!/usr/bin/env bash
# Fixture tests for nix/pod/seed.sh (the nix-seed init container) and the gate
# of nix/pod/lib.sh. The "image" is a few small real store paths copied into a
# directory; the /nix volume is a chroot store in a temporary directory, checked
# with the real nix-store. Interrupted runs are made with PATH shims that kill
# the script at a chosen point.
#
# Needs nix-store, jq and git on PATH (or NIX_BIN_DIR).
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
pod="$here/nix/pod"
[[ -z "${NIX_BIN_DIR:-}" ]] || PATH="$NIX_BIN_DIR:$PATH"
work=$(mktemp -d)
trap 'chmod -R u+w "$work" 2> /dev/null || true; rm -rf "$work"' EXIT
failures=0

fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# ---- the fixture image ------------------------------------------------------
etc="$work/image-etc"
src="$work/image-store"
mkdir -p "$etc" "$src" "$work/seed-config" "$work/shims"

# Small store paths that exist on every machine that built this repository's
# dev shell: the closure of one fake-nss output and one nix.conf.
fake_nss=$(compgen -G '/nix/store/*-fake-nss' | head -n 1)
nix_conf=$(compgen -G '/nix/store/*-nix.conf' | head -n 1)
[[ -n "$fake_nss" && -n "$nix_conf" ]] || {
  echo "SKIP: no small fixture store paths found"
  exit 0
}
{
  nix-store -qR "$fake_nss"
  nix-store -qR "$nix_conf"
} | sort -u > "$etc/store-paths"
# closureInfo's registration: the dump of the database without the deriver.
# shellcheck disable=SC2046
nix-store --dump-db $(cat "$etc/store-paths") |
  awk 'BEGIN { n = 0 }
       { line[++n] = $0 }
       END {
         i = 1
         while (i <= n) {
           print line[i++]; print line[i++]; print line[i++]
           i++; print ""
           count = line[i]; print line[i++]
           for (j = 0; j < count; j++) print line[i++]
         }
       }' > "$etc/registration"
while read -r path; do
  cp -a "$path" "$src/"
done < "$etc/store-paths"
printf '%s\n' "env $nix_conf" "bridge $fake_nss" > "$etc/roots"
printf 'fixturegen1\n' > "$etc/generation"
printf 'version = 3\n' > "$work/seed-config/config.toml"
base_nix_conf=$(basename "$nix_conf")

# A local "remote" for the clone of the evorch checkout.
git init -q "$work/remote"
git -C "$work/remote" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m init

# ---- shims that interrupt the script ----------------------------------------
cat > "$work/shims/nix-store" << EOF
#!/usr/bin/env bash
real=\$(PATH="\${REAL_PATH}" command -v nix-store)
case " \$* " in
  *" --check-validity "*) [[ -z "\${FAIL_CHECK_VALIDITY:-}" ]] || { echo "error: cannot open the database" >&2; exit 1; } ;;
esac
"\$real" "\$@"
rc=\$?
case " \$* " in
  *" --load-db "*) [[ -z "\${KILL_AFTER_LOAD_DB:-}" ]] || kill -KILL "\$PPID" ;;
esac
exit \$rc
EOF
cat > "$work/shims/mv" << EOF
#!/usr/bin/env bash
real=\$(PATH="\${REAL_PATH}" command -v mv)
if [[ -n "\${KILL_BEFORE_FIRST_MV:-}" && ! -e "\$KILL_BEFORE_FIRST_MV" ]]; then
  : > "\$KILL_BEFORE_FIRST_MV"
  kill -KILL "\$PPID"
  exit 1
fi
if [[ -n "\${KILL_AFTER_MARKER:-}" && "\$*" == *"/evorch/verified/"* ]]; then
  "\$real" "\$@"
  kill -KILL "\$PPID"
  exit 1
fi
exec "\$real" "\$@"
EOF
chmod +x "$work/shims/nix-store" "$work/shims/mv"

seed() {
  # seed <root> [env...]: runs the script as the image would.
  local root=$1
  shift
  env "$@" REAL_PATH="$PATH" PATH="$work/shims:$PATH" \
    EVORCH_POD_ETC="$etc" SEED_NIX_ROOT="$root" SEED_HOME_ROOT="$root/home" \
    SEED_SRC_STORE="$src" SEED_CONFIG_DIR="$work/seed-config" SEED_REPO_URL="$work/remote" \
    bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh" "$pod/seed.sh")" > "$root.log" 2>&1
}

marker() { echo "$1/nix/var/evorch/verified/fixturegen1"; }

gate() {
  local root=$1
  EVORCH_POD_ETC="$etc" EVORCH_POD_VERIFIED_DIR="$root/nix/var/evorch/verified" \
    bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh"); pod_gate" > /dev/null 2>&1
}

mkdir -p "$work/mnt-a/home"

# (a) first run: marker, roots, store mode, home contents.
seed "$work/mnt-a" || fail "(a) first run failed: $(cat "$work/mnt-a.log")"
[[ -f "$(marker "$work/mnt-a")" ]] || fail "(a) no marker after the first run"
gate "$work/mnt-a" || fail "(a) the gate refuses a verified volume"
[[ "$(stat -c '%a %u' "$work/mnt-a/nix/store")" == "755 $(id -u)" ]] || fail "(h) /nix/store is $(stat -c '%a %u' "$work/mnt-a/nix/store")"
[[ -L "$work/mnt-a/nix/var/nix/gcroots/evorch-pod/env" ]] || fail "(a) no gcroot for env"
[[ -d "$work/mnt-a/home/.config/evorch" && "$(stat -c %a "$work/mnt-a/home/.config/evorch")" == 700 ]] || fail "(a) config dir missing or not 0700"
[[ -f "$work/mnt-a/home/.config/evorch/config.toml" && -d "$work/mnt-a/home/src/evorch/.git" ]] || fail "(a) config or clone missing"
[[ -d "$work/mnt-a/home/.local/state/evorch-pod" ]] || fail "(a) no state directory"
compgen -G "$work/mnt-a/nix/store/.seed-tmp-*" > /dev/null && fail "(a) left a .seed-tmp"

# (b) second run takes the fast path and copies nothing.
seed "$work/mnt-a" || fail "(b) second run failed"
grep -q 'already verified' "$work/mnt-a.log" || fail "(b) second run did not take the fast path"
grep -q 'copying' "$work/mnt-a.log" && fail "(b) second run copied"

# (c) killed in the middle of a copy (before the rename into place).
mkdir -p "$work/mnt-c/home"
seed "$work/mnt-c" KILL_BEFORE_FIRST_MV="$work/kill-mv-flag" && fail "(c) the interrupted run did not die"
[[ ! -f "$(marker "$work/mnt-c")" ]] || fail "(c) marker after an interrupted copy"
gate "$work/mnt-c" && fail "(c) the gate accepts an unverified volume"
seed "$work/mnt-c" || fail "(c) rerun failed: $(cat "$work/mnt-c.log")"
[[ -f "$(marker "$work/mnt-c")" ]] || fail "(c) no marker after the rerun"
compgen -G "$work/mnt-c/nix/store/.seed-tmp-*" > /dev/null && fail "(c) rerun left a .seed-tmp"

# (d) killed after load-db and before the verification.
mkdir -p "$work/mnt-d/home"
seed "$work/mnt-d" KILL_AFTER_LOAD_DB=1 && fail "(d) the interrupted run did not die"
[[ ! -f "$(marker "$work/mnt-d")" ]] || fail "(d) marker after load-db without verification"
gate "$work/mnt-d" && fail "(d) the gate accepts a volume that was never verified"
seed "$work/mnt-d" || fail "(d) rerun failed"
[[ -f "$(marker "$work/mnt-d")" ]] || fail "(d) no marker after the rerun"

# (e) marker removed and a registered path modified by one byte.
rm -f "$(marker "$work/mnt-a")"
victim="$work/mnt-a/nix/store/$base_nix_conf"
chmod -R u+w "$victim"
file=$(find "$victim" -type f | head -n 1)
printf 'X' | dd of="$file" bs=1 count=1 conv=notrunc status=none
seed "$work/mnt-a" || fail "(e) rerun failed: $(cat "$work/mnt-a.log")"
grep -q 'differs from its registration' "$work/mnt-a.log" || fail "(e) the modified path was not noticed"
[[ -f "$(marker "$work/mnt-a")" ]] || fail "(e) no marker after repair"
nix-store --store "local?root=$work/mnt-a" --verify-path "$nix_conf" > /dev/null 2>&1 || fail "(e) repaired path does not verify"

# (f) an unregistered path with other content is replaced.
mkdir -p "$work/mnt-f/home" "$work/mnt-f/nix/store/$base_nix_conf"
echo junk > "$work/mnt-f/nix/store/$base_nix_conf/junk"
chmod 555 "$work/mnt-f/nix/store/$base_nix_conf"
seed "$work/mnt-f" || fail "(f) failed: $(cat "$work/mnt-f.log")"
[[ ! -e "$work/mnt-f/nix/store/$base_nix_conf/junk" ]] || fail "(f) the unregistered path was kept"

# (g) a registration that cannot be satisfied: exit 1, no marker.
mkdir -p "$work/mnt-g/home"
cp "$etc/registration" "$etc/registration.good"
sed -i "0,/^[0-9a-f]\{64\}\$/s//$(printf '0%.0s' {1..64})/" "$etc/registration"
seed "$work/mnt-g" && fail "(g) a wrong registration was accepted"
[[ ! -f "$(marker "$work/mnt-g")" ]] || fail "(g) marker for a path that cannot verify"
gate "$work/mnt-g" && fail "(g) the gate accepts a path that cannot verify"
cp "$etc/registration.good" "$etc/registration"

# Home volume empty while the nix volume is already verified: the fast path
# still creates what the core needs, and never touches what exists.
mkdir -p "$work/mnt-h/home"
seed "$work/mnt-h" || fail "(i) setup run failed"
rm -rf "$work/mnt-h/home"
mkdir -p "$work/mnt-h/home"
seed "$work/mnt-h" || fail "(i) run with an empty home failed: $(cat "$work/mnt-h.log")"
grep -q 'already verified' "$work/mnt-h.log" || fail "(i) did not use the fast path"
[[ -f "$work/mnt-h/home/.config/evorch/config.toml" && -d "$work/mnt-h/home/src/evorch/.git" ]] ||
  fail "(i) the fast path left the empty home volume uninitialised"
echo 'version = 3 # edited' > "$work/mnt-h/home/.config/evorch/config.toml"
seed "$work/mnt-h" || fail "(i) third run failed"
[[ "$(cat "$work/mnt-h/home/.config/evorch/config.toml")" == 'version = 3 # edited' ]] || fail "(i) existing config was overwritten"

# Really interrupted right after the marker was renamed into place, before any
# of the home volume exists: the next run still creates it.
mkdir -p "$work/mnt-j/home"
seed "$work/mnt-j" KILL_AFTER_MARKER=1 && fail "(j) the interrupted run did not die"
[[ -f "$(marker "$work/mnt-j")" ]] || fail "(j) the interruption came before the marker"
[[ ! -e "$work/mnt-j/home/src/evorch" && ! -e "$work/mnt-j/home/.config/evorch/config.toml" ]] ||
  fail "(j) the home volume was initialised before the interruption"
seed "$work/mnt-j" || fail "(j) rerun failed: $(cat "$work/mnt-j.log")"
grep -q 'already verified' "$work/mnt-j.log" || fail "(j) rerun did not take the fast path"
[[ -d "$work/mnt-j/home/src/evorch/.git" && -f "$work/mnt-j/home/.config/evorch/config.toml" ]] || fail "(j) home not finished"

# (k) the store database cannot be read: the fast path must not pass, the
# marker is withdrawn, the script fails and the gate refuses.
seed "$work/mnt-j" FAIL_CHECK_VALIDITY=1 && fail "(k) seed succeeded although the store could not be checked"
[[ ! -f "$(marker "$work/mnt-j")" ]] || fail "(k) the marker survived an unreadable store database"
gate "$work/mnt-j" && fail "(k) the gate accepts a store that could not be checked"
seed "$work/mnt-j" || fail "(k) rerun failed: $(cat "$work/mnt-j.log")"
[[ -f "$(marker "$work/mnt-j")" ]] || fail "(k) no marker after the rerun"

# (l) a store directory that others can write is put back to 0755 on the fast
# path as well (the CLI refuses a core binary below it otherwise).
chmod 0775 "$work/mnt-j/nix/store"
seed "$work/mnt-j" || fail "(l) run failed: $(cat "$work/mnt-j.log")"
[[ "$(stat -c '%a %u' "$work/mnt-j/nix/store")" == "755 $(id -u)" ]] || fail "(l) /nix/store stayed $(stat -c '%a' "$work/mnt-j/nix/store")"
grep -q 'already verified' "$work/mnt-j.log" || fail "(l) did not take the fast path"

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
