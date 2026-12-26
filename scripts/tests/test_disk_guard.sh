#!/usr/bin/env bash
# Tests for scripts/disk-guard.sh. Everything written lives in one temporary
# directory: HOME, the XDG directories, the install prefix, the pool and the
# scratch parent are fixtures, and systemctl and the notification command are
# recording stubs. No systemd, no network.
# shellcheck disable=SC2016 # stub bodies are single-quoted on purpose
set -euo pipefail
cd "$(dirname "$0")/../.."
script=$PWD/scripts/disk-guard.sh

work=$(mktemp -d "${TMPDIR:-/tmp}/test-disk-guard.XXXXXXXX")
cleanup() {
    chmod -R u+rwX "$work" 2>/dev/null || true
    rm -rf -- "$work"
}
trap cleanup EXIT

gib=$((1024 * 1024 * 1024))
uid=$(id -u)
stubs=$work/stubs
fake=$work/fake
mkdir -p "$stubs" "$fake" "$work/home" "$work/pool" "$work/runtime" "$work/empty-parent"

printf '#!/usr/bin/env bash\necho "$*" >>"$SYSTEMCTL_LOG"\n[[ $* != *"${SYSTEMCTL_FAIL:-never}"* ]]\n' >"$stubs/systemctl"
printf '#!/usr/bin/env bash\necho "$*" >>"$NOTIFY_LOG"\nexit "${NOTIFY_STATUS:-0}"\n' >"$stubs/notify"
# Deterministic free space and file system identity, used by putting $fake first
# on PATH: FAKE_OTHER is a path on "another file system".
cat >"$fake/df" <<'EOF'
#!/usr/bin/env bash
[[ -z ${FAKE_DF_FAIL:-} ]] || exit 1
echo Avail
if [[ ${!#} == "${FAKE_OTHER:-}" ]]; then echo "$FAKE_OTHER_AVAIL"; else echo "$FAKE_AVAIL"; fi
EOF
cat >"$fake/stat" <<'EOF'
#!/usr/bin/env bash
if [[ " $* " == *" %d "* ]]; then
    if [[ ${!#} == "${FAKE_OTHER:-}" ]]; then echo 2; else echo 1; fi
    exit 0
fi
PATH=$REAL_PATH exec stat "$@"
EOF
chmod +x "$stubs"/* "$fake"/*

unset CARGO_HOME DISK_GUARD_WARN_GIB DISK_GUARD_CRIT_GIB
export REAL_PATH=$PATH
export HOME=$work/home XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/runtime
export DISK_GUARD_POOL=$work/pool DISK_GUARD_SCRATCH_PARENT=$work/empty-parent
export DISK_GUARD_PREFIX=$work/prefix
export DISK_GUARD_SYSTEMCTL=$stubs/systemctl DISK_GUARD_NOTIFY=$stubs/notify
export SYSTEMCTL_LOG=$work/systemctl.log NOTIFY_LOG=$work/notify.log
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=fixture GIT_COMMITTER_EMAIL=fixture@example.invalid

out="" rc=0
run() {
    rc=0
    out=$("$@" 2>&1) || rc=$?
}
fail() {
    printf 'FAIL: %s\n--- output (exit %s):\n%s\n' "$*" "$rc" "$out" >&2
    exit 1
}
pass() { printf 'ok - %s\n' "$*"; }
expect_rc() { [[ $rc == "$1" ]] || fail "exit $rc, expected $1"; }
expect_line() { grep -qxF -- "$1" <<<"$out" || fail "missing line: $1"; }
expect_match() { grep -qE -- "$1" <<<"$out" || fail "missing match: $1"; }
expect_no_match() { ! grep -qE -- "$1" <<<"$out" || fail "unexpected match: $1"; }
expect_eq() { [[ $1 == "$2" ]] || fail "$3: got '$1', expected '$2'"; }
calls() { if [[ -f $1 ]]; then wc -l <"$1"; else echo 0; fi; }
sha() { sha256sum <"$1" | cut -d' ' -f1; }
# Names, modes, links, file identities and contents below <dir>.
snapshot() {
    (
        cd "$1"
        find . -printf '%y %m %p %l\n' | sort
        find . ! -type d -printf '%p %T@ %i\n' | sort
        find . -type f -print0 | sort -z | xargs -0r sha256sum
    )
}

# ---- space ---------------------------------------------------------------

avail_gib=$(($(df -B1 --output=avail "$work/pool" | tail -n 1) / gib))
space_case() { # <warn> <crit> <priority> <level>
    run env DISK_GUARD_WARN_GIB="$1" DISK_GUARD_CRIT_GIB="$2" XDG_RUNTIME_DIR= "$script" space
    expect_rc 0
    expect_match "^<$3>space: level=$4 path=$work/pool avail=[0-9]+\$"
    expect_eq "$(wc -l <<<"$out")" 1 "lines for one file system"
    local seen=${out##*avail=} now
    now=$(df -B1 --output=avail "$work/pool" | tail -n 1)
    ((seen >= now / 2 && seen <= now * 2 + gib)) || fail "avail $seen is not the free space $now"
}
space_case "$((avail_gib / 2))" "$((avail_gib / 4))" 6 ok
space_case "$((avail_gib * 2 + 2))" "$((avail_gib / 2))" 4 warn
space_case "$((avail_gib * 4 + 4))" "$((avail_gib * 2 + 2))" 2 critical
pass "space: ok, warn and critical against the real free space, with priority, path= and avail="

boundary_case() { # <avail bytes> <priority> <level>
    run env PATH="$fake:$PATH" FAKE_AVAIL="$1" XDG_RUNTIME_DIR= "$script" space
    expect_rc 0
    expect_line "<$2>space: level=$3 path=$work/pool avail=$1"
}
boundary_case $((200 * gib)) 6 ok
boundary_case $((200 * gib - 1)) 4 warn
boundary_case $((100 * gib)) 4 warn
boundary_case $((100 * gib - 1)) 2 critical
pass "space: default thresholds are below 200 GiB (warn) and below 100 GiB (critical)"

run env DISK_GUARD_POOL="$work/no-pool" DISK_GUARD_WARN_GIB=0 DISK_GUARD_CRIT_GIB=0 XDG_RUNTIME_DIR= "$script" space
expect_rc 0
expect_match "^<4>space: level=warn path=$work/home avail=[0-9]+ \(pool $work/no-pool is missing\)\$"
run env PATH="$fake:$PATH" FAKE_AVAIL=0 DISK_GUARD_POOL="$work/no-pool" XDG_RUNTIME_DIR= "$script" space
expect_match "^<2>space: level=critical path=$work/home avail=0 "
pass "space: a missing pool measures HOME and warns at least"

mkdir -p "$work/other-fs"
run env PATH="$fake:$PATH" FAKE_AVAIL=$((500 * gib)) FAKE_OTHER="$work/other-fs" FAKE_OTHER_AVAIL=$gib \
    DISK_GUARD_SCRATCH_PARENT="$work/other-fs" XDG_RUNTIME_DIR= "$script" space
expect_rc 0
expect_line "<6>space: level=ok path=$work/pool avail=$((500 * gib))"
expect_line "<2>space: level=critical path=$work/other-fs avail=$gib"
pass "space: a scratch parent on another file system is measured too"

run env PATH="$fake:$PATH" FAKE_DF_FAIL=1 XDG_RUNTIME_DIR= "$script" space
expect_rc 1
expect_line "<3>space failed path=$work/pool"
run env DISK_GUARD_WARN_GIB=lots "$script" space
expect_rc 1
expect_match '^<3>space failed: '
pass "space: a failing df or a bad threshold is an error"

# ---- notifications -------------------------------------------------------

runtime=$work/runtime-notify
state=$runtime/evorch-disk-guard
mkdir "$runtime"
notify_space() { # <free GiB>
    run env PATH="$fake:$PATH" FAKE_AVAIL=$(($1 * gib)) XDG_RUNTIME_DIR="$runtime" "$script" space
    expect_rc 0
}
: >"$NOTIFY_LOG"
notify_space 150
expect_eq "$(stat -c %a "$state")" 700 "state directory mode"
expect_eq "$(calls "$NOTIFY_LOG")" 1 "first run"
notify_space 150
expect_eq "$(calls "$NOTIFY_LOG")" 1 "same level again"
pass "notify: the first run creates a 0700 state directory and notifies once per level"

notify_space 50
expect_eq "$(calls "$NOTIFY_LOG")" 2 "level change"
tail -n 1 "$NOTIFY_LOG" | grep -q -- '--urgency=critical' || fail "critical urgency"
notify_space 50
expect_eq "$(calls "$NOTIFY_LOG")" 2 "critical within 30 minutes"
touch -d '31 minutes ago' "$state/level-pool"
notify_space 50
expect_eq "$(calls "$NOTIFY_LOG")" 3 "critical after 30 minutes"
notify_space 50
expect_eq "$(calls "$NOTIFY_LOG")" 3 "reminder restarts the 30 minutes"
notify_space 500
expect_eq "$(calls "$NOTIFY_LOG")" 4 "back to ok"
pass "notify: on every level change, and every 30 minutes while critical"

: >"$NOTIFY_LOG"
run env NOTIFY_STATUS=1 PATH="$fake:$PATH" FAKE_AVAIL=$((50 * gib)) XDG_RUNTIME_DIR="$runtime" "$script" space
expect_rc 0
notify_space 50
expect_eq "$(calls "$NOTIFY_LOG")" 2 "undelivered notification"
pass "notify: an undelivered notification is retried"

: >"$NOTIFY_LOG"
run env -u XDG_RUNTIME_DIR PATH="$fake:$PATH" FAKE_AVAIL=0 "$script" space
expect_rc 0
expect_line "<2>space: level=critical path=$work/pool avail=0"
run env XDG_RUNTIME_DIR="$work/no-runtime" PATH="$fake:$PATH" FAKE_AVAIL=0 "$script" space
expect_rc 0
expect_line "<2>space: level=critical path=$work/pool avail=0"
expect_eq "$(calls "$NOTIFY_LOG")" 0 "no runtime directory"
[[ ! -e $work/no-runtime ]] || fail "created a missing runtime directory"
pass "notify: without a runtime directory only the journal line is written"

# ---- scan ----------------------------------------------------------------

parent=$work/parent
a=$parent/evo-$uid-a
b=$parent/evo-$uid-b
c=$parent/evo-$uid-c
pool_a=$a/lane-x/dg-probe/targets
pool_b=$b/y/targets
make_pool() { # <targets dir>
    mkdir -p "$1/probe-0/debug/build/x/y"
    : >"$1/probe-0/CACHEDIR.TAG"
    head -c 5000 /dev/zero >"$1/probe-0/debug/build/x/y/f"
}
usage() { du -s -B1 -x -P -- "$1" | cut -f1; }
scan() { run env DISK_GUARD_SCRATCH_PARENT="$parent" XDG_RUNTIME_DIR= "$@" "$script" scan; }
expect_a_and_b() {
    local bytes_a bytes_b
    bytes_a=$(usage "$pool_a")
    bytes_b=$(usage "$pool_b")
    expect_rc 0
    expect_line "<4>private-pool path=$pool_a bytes=$bytes_a"
    expect_line "<4>private-pool path=$pool_b bytes=$bytes_b"
    expect_line "<6>scan: roots=3 pools=2 bytes=$((bytes_a + bytes_b))"
    expect_eq "$(wc -l <<<"$out")" 3 "output lines"
}

make_pool "$pool_a"
mkdir -p "$pool_b/shared-deps/unit" "$c"
scan
expect_a_and_b
pass "scan: private pools in several scratch directories are reported with their size"

# An empty mount point, a pool without build output, one without CACHEDIR.TAG, an
# empty shared-deps.
mkdir -p "$c/home/.cargo/targets" "$c/unbuilt/targets/p/debug/build" "$c/untagged/targets/p/debug/build/x" \
    "$c/bare/targets/shared-deps"
: >"$c/unbuilt/targets/p/CACHEDIR.TAG"
# Symlinks: to a pool outside, a project directory that is a link, and a
# CACHEDIR.TAG that is one.
make_pool "$work/outside/targets"
mkdir -p "$c/link" "$c/linked-project/targets" "$c/linked-tag/targets/p/debug/build/x"
ln -s "$work/outside/targets" "$c/link/targets"
ln -s "$work/outside/targets/probe-0" "$c/linked-project/targets/p"
ln -s "$work/outside/targets/probe-0/CACHEDIR.TAG" "$c/linked-tag/targets/p/CACHEDIR.TAG"
# Pruned directories, and one level too deep.
make_pool "$c/target/targets"
make_pool "$c/.git/targets"
make_pool "$c/node_modules/targets"
make_pool "$c/1/2/3/4/5/6/targets"
# Not this user's scratch, or no scratch at all.
make_pool "$parent/evo-999999999-z/targets"
make_pool "$parent/unrelated/targets"
: >"$parent/evo-$uid-file"
scan
expect_a_and_b
pass "scan: mount residue, empty pools, symlinks, pruned, too deep and foreign directories are excluded"

make_pool "$c/1/2/3/4/5/targets"
scan
expect_line "<4>private-pool path=$c/1/2/3/4/5/targets bytes=$(usage "$c/1/2/3/4/5/targets")"
expect_match ' pools=3 '
rm -r "$c/1/2/3/4/5/targets"
pass "scan: a pool at depth 6 is still found"

scan DISK_GUARD_POOL="$pool_b"
expect_match ' pools=1 '
expect_no_match "path=$pool_b "
ln -s "$pool_b" "$work/pool-link"
scan DISK_GUARD_POOL="$work/pool-link"
expect_no_match "path=$pool_b "
pass "scan: the shared pool itself (same device and inode) is excluded"

run env DISK_GUARD_SCRATCH_PARENT="$work/empty-parent" "$script" scan
expect_rc 0
expect_eq "$out" '<6>scan: no scratch dirs' "no scratch"
pass "scan: no scratch directory is not a failure"

run env DISK_GUARD_SCRATCH_PARENT="$work/no-parent" "$script" scan
expect_rc 1
expect_line "<3>scan failed: cannot list $work/no-parent"
if ((uid != 0)); then
    mkdir "$work/locked-parent"
    chmod 0 "$work/locked-parent"
    run env DISK_GUARD_SCRATCH_PARENT="$work/locked-parent" "$script" scan
    expect_rc 1
    expect_line "<3>scan failed: cannot list $work/locked-parent"
    chmod 700 "$work/locked-parent"
    pass "scan: a missing or unreadable parent fails"

    mkdir "$c/locked"
    chmod 0 "$c/locked"
    scan
    expect_rc 0
    expect_line "<4>scan incomplete: $c"
    expect_match ' pools=2 '
    chmod 700 "$c/locked"
    rmdir "$c/locked"
    pass "scan: an unreadable directory in a scratch is reported and the scan goes on"
else
    echo "skip - unreadable directory cases (running as root)"
fi

forged=$c/$'x\n<2>forged'
make_pool "$forged/targets"
scan
expect_no_match '^<2>'
expect_match 'private-pool path=.*x\?<2>forged/targets '
rm -r "$forged"
pass "scan: a newline in a path cannot forge a journal line"

: >"$NOTIFY_LOG"
runtime=$work/runtime-scan
mkdir "$runtime"
scan XDG_RUNTIME_DIR="$runtime"
expect_eq "$(calls "$NOTIFY_LOG")" 2 "two new pools"
scan XDG_RUNTIME_DIR="$runtime"
expect_eq "$(calls "$NOTIFY_LOG")" 2 "known pools"
make_pool "$c/new/targets"
scan XDG_RUNTIME_DIR="$runtime"
expect_eq "$(calls "$NOTIFY_LOG")" 3 "one more pool"
rm -r "$c/new"
pass "scan: each newly found pool is notified once"

if ((uid != 0)); then
    : >"$NOTIFY_LOG"
    readonly_runtime=$work/runtime-readonly
    mkdir -p "$readonly_runtime/evorch-disk-guard"
    chmod 500 "$readonly_runtime/evorch-disk-guard"
    scan XDG_RUNTIME_DIR="$readonly_runtime"
    expect_rc 0
    expect_match "^<4>notification state not saved: $readonly_runtime/evorch-disk-guard/pool-"
    expect_match '^<6>scan: roots=3 pools=2 '
    expect_eq "$(calls "$NOTIFY_LOG")" 2 "both pools notified"
    run env PATH="$fake:$PATH" FAKE_AVAIL=0 XDG_RUNTIME_DIR="$readonly_runtime" "$script" space
    expect_rc 0
    expect_line "<4>notification state not saved: $readonly_runtime/evorch-disk-guard/level-pool"
    chmod 700 "$readonly_runtime/evorch-disk-guard"
    pass "notify: a state that cannot be saved is reported and space and scan go on"
else
    echo "skip - unwritable notification state (running as root)"
fi

make_pool "$work/pool"
before=$(snapshot "$parent" && snapshot "$work/pool" && snapshot "$work/outside")
scan XDG_RUNTIME_DIR="$runtime"
expect_rc 0
run env DISK_GUARD_SCRATCH_PARENT="$parent" "$script" space
expect_rc 0
expect_eq "$(snapshot "$parent" && snapshot "$work/pool" && snapshot "$work/outside")" "$before" "watched data"
pass "space and scan change nothing in what they watch"

# ---- install and uninstall -----------------------------------------------

repo=$work/repo
git init -q -b main "$repo"
mkdir "$repo/scripts"
cp "$script" "$repo/scripts/disk-guard.sh"
git -C "$repo" add scripts
git -C "$repo" commit -q -m base
base=$(git -C "$repo" rev-parse HEAD)
# The reviewed head H on a branch, and its squash merge M: same content.
git -C "$repo" checkout -q -b feature
echo '# reviewed change' >>"$repo/scripts/disk-guard.sh"
git -C "$repo" commit -qam reviewed
H=$(git -C "$repo" rev-parse HEAD)
git -C "$repo" checkout -q main
git -C "$repo" merge -q --squash feature >/dev/null
git -C "$repo" commit -qm squash
M=$(git -C "$repo" rev-parse HEAD)
D=$(git -C "$repo" show "$H:scripts/disk-guard.sh" | sha256sum | cut -d' ' -f1)
echo '# later change' >>"$repo/scripts/disk-guard.sh"
git -C "$repo" commit -qam later
M2=$(git -C "$repo" rev-parse HEAD)
D2=$(sha "$repo/scripts/disk-guard.sh")
git -C "$repo" update-ref refs/remotes/origin/main "$M2"
# A commit origin/main does not have.
git -C "$repo" checkout -q -b side "$base"
echo '# not merged' >>"$repo/scripts/disk-guard.sh"
git -C "$repo" commit -qam side
side=$(git -C "$repo" rev-parse HEAD)
D_side=$(sha "$repo/scripts/disk-guard.sh")
git -C "$repo" checkout -q main

envs=0
new_env() {
    envs=$((envs + 1))
    env_dir=$work/env-$envs
    mkdir "$env_dir"
    export DISK_GUARD_PREFIX=$env_dir/prefix XDG_CONFIG_HOME=$env_dir/config
    copy=$DISK_GUARD_PREFIX/libexec/evorch/disk-guard.sh
    record=$DISK_GUARD_PREFIX/libexec/evorch/disk-guard.install
    units=$XDG_CONFIG_HOME/systemd/user
    : >"$SYSTEMCTL_LOG"
}
install_guard() { # <commit> <digest> [review head]
    run env -C "$repo" "$script" install --commit "$1" --review-head "${3:-$H}" --sha256 "$2"
}
unit_names=(evorch-disk-guard-{space,scan}.{service,timer})
installed_log=$'--user daemon-reload\n--user enable --now evorch-disk-guard-space.timer evorch-disk-guard-scan.timer'
expect_refused() { # <commit> <digest> <what>: nothing changes, no systemctl
    local before
    before=$(snapshot "$env_dir")
    : >"$SYSTEMCTL_LOG"
    install_guard "$1" "$2"
    expect_rc 1
    expect_match '^<3>install refused: '
    expect_eq "$(snapshot "$env_dir")" "$before" "$3: files"
    expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "$3: systemctl calls"
}

new_env
[[ $M != "$H" ]] || fail "fixture: M must differ from H"
install_guard "$M" "$D"
expect_rc 0
expect_eq "$(sha "$copy")" "$D" "installed copy"
expect_eq "$(stat -c %a "$copy")" 555 "copy mode"
expect_eq "$(head -n 1 "$record")" '# evorch-disk-guard install record v1' "record header"
for line in "commit=$M" "review_head=$H" "sha256=$D" "file $D $copy"; do
    grep -qxF -- "$line" "$record" || fail "record misses: $line"
done
grep -qE '^installed_at=[0-9-]+T[0-9:]+Z$' "$record" || fail "record misses the date"
for unit in "${unit_names[@]}"; do
    grep -qxF -- "file $(sha "$units/$unit") $units/$unit" "$record" || fail "record misses $unit"
done
expect_eq "$(<"$SYSTEMCTL_LOG")" "$installed_log" "systemctl calls"
expect_eq "$(find "$env_dir" -name '.install.*' -o -name '.disk-guard.*')" "" "temporary files"
run env XDG_RUNTIME_DIR= "$copy" space
expect_rc 0
pass "install (a)(g): a squash commit with the reviewed content installs copy, units and record"

unit_has() { # <unit> <line>...
    local unit=$1 line
    shift
    expect_eq "$(head -n 2 "$units/$unit")" $'# managed-by: evorch disk-guard\n# commit: '"$M" "$unit header"
    for line in "$@"; do
        grep -qxF -- "$line" "$units/$unit" || fail "$unit misses: $line"
    done
}
for job in space scan; do
    unit_has "evorch-disk-guard-$job.service" '[Service]' Type=oneshot \
        'Environment=DISK_GUARD_POOL=%h/.cargo/targets' "ExecStart=$copy $job"
done
unit_has evorch-disk-guard-scan.service Nice=19 IOSchedulingClass=idle
! grep -qE '^(Nice|IOSchedulingClass)=' "$units/evorch-disk-guard-space.service" || fail "space is not niced"
unit_has evorch-disk-guard-space.timer '[Timer]' OnActiveSec=30s OnUnitActiveSec=1min AccuracySec=1s \
    '[Install]' WantedBy=timers.target
unit_has evorch-disk-guard-scan.timer '[Timer]' OnActiveSec=2min OnUnitActiveSec=15min AccuracySec=1s \
    '[Install]' WantedBy=timers.target
pass "install: unit contents (pool, absolute ExecStart, intervals, accuracy, WantedBy)"

echo '# tampered working tree' >>"$repo/scripts/disk-guard.sh"
expect_eq "$(sha "$copy")" "$D" "copy after editing the working tree"
install_guard "$M" "$D"
expect_rc 0
expect_eq "$(sha "$copy")" "$D" "copy installed from a dirty working tree"
git -C "$repo" checkout -q -- scripts/disk-guard.sh
pass "install (b): the working tree does not reach the installed copy"

install_guard "$M2" "$D2"
expect_rc 0
expect_eq "$(sha "$copy")" "$D2" "replaced copy"
grep -qxF "commit=$M2" "$record" || fail "record keeps the old commit"
grep -qxF "# commit: $M2" "$units/evorch-disk-guard-space.timer" || fail "unit keeps the old commit"
pass "install (d): an own installation is replaced and recorded"

expect_refused "$side" "$D_side" "not in origin/main"
expect_match 'is not part of origin/main'
pass "install (e): a commit outside origin/main changes nothing"

expect_refused "$M2" "$D" "other content"
expect_match 'does not match the reviewed SHA-256'
new_env
expect_refused "$M2" "$D" "other content, clean host"
expect_eq "$(find "$env_dir" -mindepth 1)" "" "clean host"
install_guard "${M:0:12}" "$D"
expect_rc 1
run env -C "$repo" DISK_GUARD_PREFIX="$env_dir/with space" "$script" install \
    --commit "$M" --review-head "$H" --sha256 "$D"
expect_rc 1
expect_line "<3>unsupported install path: $env_dir/with space"
expect_eq "$(find "$env_dir" -mindepth 1)" "" "refused arguments"
pass "install (g): other content than the digest, a short SHA or an unsupported prefix is refused"

foreign() { # <path>
    mkdir -p "$(dirname "$1")"
    printf '[Unit]\nDescription=someone else\n' >"$1"
}
for case in timer service libexec record modified-copy linked-unit; do
    new_env
    case $case in
        timer) foreign "$units/evorch-disk-guard-scan.timer" ;;
        service) foreign "$units/evorch-disk-guard-space.service" ;;
        libexec) foreign "$copy" ;;
        record) foreign "$record" ;;
        modified-copy)
            install_guard "$M" "$D"
            expect_rc 0
            chmod u+w "$copy"
            echo '# edited' >>"$copy"
            ;;
        linked-unit)
            mkdir -p "$units"
            printf '# managed-by: evorch disk-guard\n' >"$env_dir/elsewhere"
            ln -s "$env_dir/elsewhere" "$units/evorch-disk-guard-space.timer"
            ;;
    esac
    expect_refused "$M2" "$D2" "$case"
    expect_match '^<3>not ours: '
done
pass "install (c): foreign timer, service, libexec file, record, edited copy or linked unit: nothing changes"

# A first line that differs from the marker or header only by a NUL byte is not
# it: install refuses, uninstall neither disables nor removes.
for file in "${unit_names[@]}" record; do
    new_env
    install_guard "$M" "$D"
    expect_rc 0
    if [[ $file == record ]]; then path=$record; else path=$units/$file; fi
    first=$(head -n 1 "$path")
    sed -i '1s/guard/\x00guard/' "$path"
    expect_eq "$(head -n 1 "$path" | tr -d '\0')" "$first" "$file: fixture"
    expect_eq "$(head -n 1 "$path" | wc -c)" "$((${#first} + 2))" "$file: fixture NUL"
    hash=$(sha "$path")
    expect_refused "$M2" "$D2" "NUL in $file"
    expect_line "<3>not ours: $path"
    : >"$SYSTEMCTL_LOG"
    run "$script" uninstall
    expect_rc 2
    expect_line "<4>left (not ours): $path"
    expect_eq "$(sha "$path")" "$hash" "$file: file"
    expected=""
    for timer in evorch-disk-guard-{space,scan}.timer; do
        [[ $timer == "$file" ]] || expected+="--user disable --now $timer"$'\n'
    done
    expect_eq "$(<"$SYSTEMCTL_LOG")" "$expected--user daemon-reload" "$file: systemctl calls"
    # Without its header the record proves nothing about the copy either.
    [[ $file != record ]] || expect_line "<4>left (not ours): $copy"
done
pass "install and uninstall: a NUL in the first line of a unit or the record makes it not ours"

new_env
install_guard "$M" "$D"
expect_rc 0
sed -i '/^file .*\/disk-guard\.sh$/s/disk-/disk-\x00/' "$record"
expect_refused "$M2" "$D2" "NUL in the record entry"
expect_line "<3>not ours: $copy"
run "$script" uninstall
expect_rc 2
expect_line "<4>left (not ours): $copy"
[[ -e $copy ]] || fail "removed a copy the record does not list"
pass "install and uninstall: a NUL in the record's copy entry leaves the copy alone"

# ---- failing commands ----------------------------------------------------
# Nothing a failed command printed may make a file ours or publish one. The stubs
# are on the PATH of the script under test only.

inject=$work/inject
fault_dir=$work/fault
mkdir -p "$inject"/{sha,head,date,mktemp}
# Prints FAULT_OUT and exits FAULT_RC when the condition FAULT_IF holds for its
# input ($input); otherwise the real digest.
cat >"$inject/sha/sha256sum" <<'EOF'
#!/usr/bin/env bash
PATH=$REAL_PATH
input=$FAULT_DIR/input
cat >"$input"
if eval "$FAULT_IF"; then
    printf '%s' "$FAULT_OUT"
    exit "$FAULT_RC"
fi
sha256sum <"$input"
EOF
# The expected marker or header, from a head that failed.
cat >"$inject/head/head" <<'EOF'
#!/usr/bin/env bash
case ${!#} in
    *.install) echo '# evorch-disk-guard install record v1' ;;
    *) echo '# managed-by: evorch disk-guard' ;;
esac
exit 1
EOF
printf '#!/usr/bin/env bash\nprintf %%s "$FAULT_OUT"\nexit "$FAULT_RC"\n' >"$inject/date/date"
cat >"$inject/mktemp/mktemp" <<'EOF'
#!/usr/bin/env bash
if [[ ${!#} == *"$FAULT_TEMPLATE"* ]]; then
    printf '%s\n' "$FAULT_OUT"
    exit "$FAULT_RC"
fi
PATH=$REAL_PATH exec mktemp "$@"
EOF
chmod +x "$inject"/*/*

faulty() { # <stub set> <FAULT_IF> <FAULT_OUT> <FAULT_RC> <script args>...
    rm -rf -- "$fault_dir"
    mkdir "$fault_dir"
    run env -C "$repo" PATH="$inject/$1:$PATH" FAULT_DIR="$fault_dir" FAULT_IF="$2" \
        FAULT_OUT="$3" FAULT_RC="$4" "$script" "${@:5}"
}
# A refused install of M2: nothing changes, no systemctl.
refused_with_fault() { # <what> <stub set> <FAULT_IF> <FAULT_OUT> <FAULT_RC>
    local before
    before=$(snapshot "$env_dir")
    : >"$SYSTEMCTL_LOG"
    faulty "$2" "$3" "$4" "$5" install --commit "$M2" --review-head "$H" --sha256 "$D2"
    expect_rc 1
    expect_match '^<3>install refused: '
    expect_eq "$(snapshot "$env_dir")" "$before" "$1: files"
    expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "$1: systemctl calls"
}
input_is() { # <digest>: the condition "the input has this digest"
    printf '[[ $(sha256sum <"$input") == "%s  -" ]]' "$1"
}
line_digest() { printf '%s\n' "$1" | sha256sum | cut -d' ' -f1; }
marker='# managed-by: evorch disk-guard'
a63=$(printf 'a%.0s' {1..63})
z64=$(printf 'z%.0s' {1..64})

# No usable digest at all: nothing is ours.
for case in missing empty short non-hex; do
    new_env
    install_guard "$M" "$D"
    expect_rc 0
    foreign "$units/evorch-disk-guard-scan.timer"
    case $case in
        missing) out_stub="" rc_stub=127 ;;
        empty) out_stub="" rc_stub=0 ;;
        short) out_stub="$a63  -" rc_stub=0 ;;
        non-hex) out_stub="$z64  -" rc_stub=0 ;;
    esac
    refused_with_fault "sha256sum $case" sha true "$out_stub" "$rc_stub"
    before=$(snapshot "$env_dir")
    : >"$SYSTEMCTL_LOG"
    faulty sha true "$out_stub" "$rc_stub" uninstall
    expect_rc 2
    expect_line "<4>left (not ours): $units/evorch-disk-guard-scan.timer"
    expect_eq "$(snapshot "$env_dir")" "$before" "sha256sum $case: files"
    expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "sha256sum $case: systemctl calls"
done
pass "a missing, empty or malformed sha256sum output: install refuses, uninstall touches nothing"

# A matching digest, or a matching first line, from a command that failed.
for case in actual-digest expected-digest head; do
    new_env
    install_guard "$M" "$D"
    expect_rc 0
    path=$units/evorch-disk-guard-scan.timer
    foreign "$path"
    hash=$(sha "$path")
    case $case in
        actual-digest) stub=(sha '[[ $(<"$input") == "[Unit]" ]]' "$(line_digest "$marker")  -" 1) ;;
        expected-digest) stub=(sha "$(input_is "$(line_digest "$marker")")" "$(line_digest '[Unit]')  -" 1) ;;
        head) stub=(head true "" 1) ;;
    esac
    [[ $case == head ]] || refused_with_fault "failed $case" "${stub[@]}"
    : >"$SYSTEMCTL_LOG"
    faulty "${stub[@]}" uninstall
    expect_rc 2
    expect_line "<4>left (not ours): $path"
    expect_eq "$(sha "$path")" "$hash" "failed $case: foreign timer"
    ! grep -q 'disable --now evorch-disk-guard-scan.timer' "$SYSTEMCTL_LOG" ||
        fail "failed $case: disabled the foreign timer"
done
pass "a matching digest or first line from a failed command does not make a foreign unit ours"

new_env
install_guard "$M" "$D"
expect_rc 0
sed -i "s|^file $D $copy\$|file  $copy|" "$record"
grep -qxF "file  $copy" "$record" || fail "fixture: empty digest entry"
refused_with_fault "copy hash" sha "$(input_is "$D")" "" 1
expect_line "<3>not ours: $copy"
faulty sha "$(input_is "$D")" "" 1 uninstall
expect_rc 2
expect_line "<4>left (not ours): $copy"
expect_eq "$(sha "$copy")" "$D" "copy whose hash failed"
pass "a failed copy hash does not match a record entry without a digest"

new_env
install_guard "$M" "$D"
expect_rc 0
chmod u+w "$copy"
echo '# edited' >>"$copy"
edited=$(sha "$copy")
refused_with_fault "edited copy" sha "$(input_is "$edited")" "$D  -" 1
expect_line "<3>not ours: $copy"
faulty sha "$(input_is "$edited")" "$D  -" 1 uninstall
expect_rc 2
expect_line "<4>left (not ours): $copy"
expect_eq "$(sha "$copy")" "$edited" "edited copy"
pass "an edited copy stays when hashing it fails with the recorded digest"

new_env
install_guard "$M" "$D"
expect_rc 0
refused_with_fault "new script hash" sha "$(input_is "$D2")" "$D2  -" 1
expect_match 'cannot hash scripts/disk-guard.sh'
refused_with_fault "unit hash" sha 'grep -qxF "[Unit]" "$input" && (($(wc -l <"$input") > 1))' \
    "$(line_digest unit)  -" 1
expect_match 'cannot hash evorch-disk-guard-space.service'
refused_with_fault "date" date "" 2000-01-01T00:00:00Z 1
expect_match 'cannot read the date'
refused_with_fault "empty date" date "" "" 0
expect_match 'cannot read the date'
pass "install: a failing hash of the script or a unit, or a failing date, changes nothing"

new_env
: >"$SYSTEMCTL_LOG"
# Passes the first hash of the new script (before it is placed), fails the next.
faulty sha "$(input_is "$D2")"' && ! mkdir "$FAULT_DIR/once" 2>/dev/null' "$D2  -" 1 \
    install --commit "$M2" --review-head "$H" --sha256 "$D2"
expect_rc 1
expect_line "<3>install failed: cannot hash $copy"
for path in "$record" "${unit_names[@]/#/$units/}"; do
    [[ ! -e $path ]] || fail "published $path after a failed hash"
done
expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "systemctl after a failed hash of the placed copy"
pass "install: a failing hash of the placed copy publishes no record or unit"

# A mktemp that names an existing directory: the cleanup must not empty it.
for template in .install. .disk-guard.; do
    for status in 1 0; do
        new_env
        victim=$env_dir/victim
        for name in disk-guard.sh disk-guard.install "${unit_names[@]}"; do
            foreign "$victim/$name"
        done
        before=$(snapshot "$env_dir")
        : >"$SYSTEMCTL_LOG"
        run env -C "$repo" PATH="$inject/mktemp:$PATH" FAULT_TEMPLATE="$template" FAULT_OUT="$victim" \
            FAULT_RC="$status" "$script" install --commit "$M2" --review-head "$H" --sha256 "$D2"
        expect_eq "$(snapshot "$env_dir")" "$before" "mktemp $template exit $status: files"
        expect_rc 1
        expect_match '^<3>install refused: cannot create a temporary directory'
        expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "mktemp $template exit $status: systemctl calls"
    done
done
pass "install: a directory that mktemp did not create is not cleaned up"

new_env
install_guard "$M" "$D"
expect_rc 0
: >"$SYSTEMCTL_LOG"
# Only the first hash fails: the ownership check before stopping the space timer.
faulty sha 'mkdir "$FAULT_DIR/once" 2>/dev/null' "" 1 uninstall
expect_rc 2
expect_line "<4>left (not ours): $units/evorch-disk-guard-space.timer"
[[ -e $units/evorch-disk-guard-space.timer ]] || fail "removed a timer that was not stopped"
expect_eq "$(<"$SYSTEMCTL_LOG")" $'--user disable --now evorch-disk-guard-scan.timer\n--user daemon-reload' "systemctl calls"
pass "uninstall: a timer that was not stopped is not removed"

new_env
run env -C "$repo" SYSTEMCTL_FAIL=enable "$script" install --commit "$M" --review-head "$H" --sha256 "$D"
expect_rc 1
expect_line '<3>install failed: enable --now'
install_guard "$M" "$D"
expect_rc 0
pass "install: a failing systemctl is an error and a second install succeeds"

: >"$SYSTEMCTL_LOG"
run "$copy" uninstall
expect_rc 0
for path in "$copy" "$record" "${unit_names[@]/#/$units/}"; do
    [[ ! -e $path ]] || fail "uninstall left $path"
done
expect_eq "$(<"$SYSTEMCTL_LOG")" $'--user disable --now evorch-disk-guard-space.timer\n--user disable --now evorch-disk-guard-scan.timer\n--user daemon-reload' "systemctl calls"
: >"$SYSTEMCTL_LOG"
run "$script" uninstall
expect_rc 0
expect_eq "$(calls "$SYSTEMCTL_LOG")" 0 "nothing installed"
pass "uninstall (f): the own files are removed by the installed copy, only the own timers are disabled"

new_env
install_guard "$M" "$D"
expect_rc 0
foreign "$units/evorch-disk-guard-scan.timer"
foreign_hash=$(sha "$units/evorch-disk-guard-scan.timer")
: >"$SYSTEMCTL_LOG"
run "$script" uninstall
expect_rc 2
expect_line "<4>left (not ours): $units/evorch-disk-guard-scan.timer"
expect_eq "$(sha "$units/evorch-disk-guard-scan.timer")" "$foreign_hash" "foreign timer"
expect_eq "$(<"$SYSTEMCTL_LOG")" $'--user disable --now evorch-disk-guard-space.timer\n--user daemon-reload' "systemctl calls"
[[ ! -e $copy && ! -e $record ]] || fail "own files remain"
pass "uninstall (f): a foreign timer of the same name is neither disabled nor removed"

new_env
install_guard "$M" "$D"
expect_rc 0
chmod u+w "$copy"
echo '# edited' >>"$copy"
foreign "$record"
run "$script" uninstall
expect_rc 2
expect_line "<4>left (not ours): $copy"
expect_line "<4>left (not ours): $record"
[[ -e $copy && -e $record && ! -e $units/evorch-disk-guard-space.timer ]] || fail "wrong files removed"
pass "uninstall (f): an edited copy and an unknown record stay and are listed"

echo "all disk-guard tests passed"
