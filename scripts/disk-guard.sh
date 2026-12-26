#!/usr/bin/env bash
# Disk guard: warns before the shared cargo pool's file system fills up and
# reports private cargo pools left in evorch scratch directories.
#
# `space` and `scan` only read what they watch: nothing is ever removed there.
# They print syslog-prefixed lines for the journal and, when a notification
# service is reachable, send a desktop notification.
#
# `install` puts a copy of this script, taken from a commit of origin/main and
# matching the reviewed SHA-256, under $DISK_GUARD_PREFIX and runs it from
# systemd user timers. `install` and `uninstall` change or remove only files they
# can prove are their own.
set -euo pipefail

readonly UNIT_MARKER='# managed-by: evorch disk-guard'
readonly RECORD_HEADER='# evorch-disk-guard install record v1'
readonly SOURCE_PATH=scripts/disk-guard.sh
readonly GIB=$((1024 * 1024 * 1024))
readonly REMIND_SECONDS=1800
readonly TIMERS=(evorch-disk-guard-space.timer evorch-disk-guard-scan.timer)
readonly UNITS=(
    evorch-disk-guard-space.service evorch-disk-guard-space.timer
    evorch-disk-guard-scan.service evorch-disk-guard-scan.timer
)

usage() {
    cat <<'EOF'
Usage: disk-guard.sh space
       disk-guard.sh scan
       disk-guard.sh install --commit <SHA> --review-head <SHA> --sha256 <digest>
       disk-guard.sh uninstall

space      Free space of the cargo pool's file system (and of the scratch
           parent when it is another file system).
scan       Private cargo pools inside the scratch directories of this user.
install    Install the script of <commit> (an ancestor of origin/main, run from
           a clone) and enable its systemd user timers.
uninstall  Disable the timers and remove the installed files.

Environment:
  DISK_GUARD_POOL            default ${CARGO_HOME:-$HOME/.cargo}/targets
  DISK_GUARD_SCRATCH_PARENT  default /var/tmp
  DISK_GUARD_WARN_GIB        default 200
  DISK_GUARD_CRIT_GIB        default 100
  DISK_GUARD_PREFIX          default $HOME/.local
  DISK_GUARD_SYSTEMCTL       default systemctl
  DISK_GUARD_NOTIFY          default notify-send
EOF
}

# say <syslog priority> <message>: one journal line. Control characters (a path
# may hold a newline) are replaced so that they cannot start another line.
say() {
    printf '<%s>%s\n' "$1" "${2//[[:cntrl:]]/?}"
}

die() {
    say 3 "$*"
    exit 1
}

pool_path() {
    printf '%s' "${DISK_GUARD_POOL:-${CARGO_HOME:-$HOME/.cargo}/targets}"
}

# ---- notifications -------------------------------------------------------

# Prints the directory holding the notification state; fails when nothing can be
# notified (no runtime directory of our own, or no notification command).
notify_state_dir() {
    local runtime=${XDG_RUNTIME_DIR:-} dir
    [[ -n $runtime && -d $runtime && -O $runtime ]] || return 1
    command -v -- "${DISK_GUARD_NOTIFY:-notify-send}" >/dev/null 2>&1 || return 1
    dir=$runtime/evorch-disk-guard
    if [[ ! -d $dir ]]; then
        mkdir -m 0700 -- "$dir" 2>/dev/null || [[ -d $dir ]] || return 1
    fi
    [[ ! -L $dir && -O $dir ]] || return 1
    printf '%s' "$dir"
}

send_notification() { # <urgency> <body>
    "${DISK_GUARD_NOTIFY:-notify-send}" --urgency="$1" --app-name="evorch disk guard" \
        "evorch disk guard" "$2" >/dev/null 2>&1
}

# Notifies when the level of <key> changed (no state yet counts as ok), and every
# 30 minutes while it stays critical. The state file's mtime is the time of the
# last delivered notification; an undelivered one is retried on the next run.
notify_level() { # <state dir> <key> <level> <body>
    local file=$1/level-$2 level=$3 last=ok due=0 urgency=normal
    [[ ! -f $file ]] || last=$(<"$file")
    if [[ $level != "$last" ]]; then
        due=1
    elif [[ $level == critical ]] && (($(date +%s) - $(stat -c %Y -- "$file") >= REMIND_SECONDS)); then
        due=1
    fi
    ((due)) || return 0
    [[ $level != critical ]] || urgency=critical
    if send_notification "$urgency" "$4"; then
        printf '%s\n' "$level" 2>/dev/null >"$file" ||
            say 4 "notification state not saved: $file"
    fi
}

# Notifies once per newly found private pool.
notify_pool() { # <state dir> <path> <bytes>
    local key
    key=$(printf '%s' "$2" | sha256sum)
    key=$1/pool-${key%% *}
    [[ ! -e $key ]] || return 0
    if send_notification normal "private cargo pool: $2 ($(($3 / 1024 / 1024)) MiB)"; then
        printf '' 2>/dev/null >"$key" || say 4 "notification state not saved: $key"
    fi
}

# ---- space ---------------------------------------------------------------

# check_space <key> <path> <lowest level> <line suffix>
check_space() {
    local key=$1 path=$2 level=$3 suffix=$4 avail prio=6 state
    if ! avail=$(df -B1 --output=avail -- "$path" | tail -n 1) ||
        ! [[ ${avail//[[:space:]]/} =~ ^[0-9]+$ ]]; then
        say 3 "space failed path=$path"
        return 1
    fi
    avail=${avail//[[:space:]]/}
    if ((avail < crit_gib * GIB)); then
        level=critical
    elif ((avail < warn_gib * GIB)) && [[ $level == ok ]]; then
        level=warn
    fi
    case $level in
        warn) prio=4 ;;
        critical) prio=2 ;;
    esac
    say "$prio" "space: level=$level path=$path avail=$avail$suffix"
    if state=$(notify_state_dir); then
        notify_level "$state" "$key" "$level" \
            "$level: $((avail / GIB)) GiB free on $path$suffix"
    fi
}

cmd_space() {
    local warn=${DISK_GUARD_WARN_GIB:-200} crit=${DISK_GUARD_CRIT_GIB:-100}
    local parent=${DISK_GUARD_SCRATCH_PARENT:-/var/tmp}
    local pool measured pool_dev parent_dev status=0 warn_gib crit_gib
    [[ $warn =~ ^[0-9]+$ && $crit =~ ^[0-9]+$ ]] ||
        die "space failed: DISK_GUARD_WARN_GIB and DISK_GUARD_CRIT_GIB must be whole numbers"
    warn_gib=$((10#$warn))
    crit_gib=$((10#$crit))
    pool=$(pool_path)
    if [[ -d $pool ]]; then
        measured=$pool
        check_space pool "$measured" ok "" || status=1
    else
        measured=$HOME
        check_space pool "$measured" warn " (pool $pool is missing)" || status=1
    fi
    if parent_dev=$(stat -L -c %d -- "$parent" 2>/dev/null) &&
        pool_dev=$(stat -L -c %d -- "$measured" 2>/dev/null) &&
        [[ $parent_dev != "$pool_dev" ]]; then
        check_space scratch "$parent" ok "" || status=1
    fi
    return "$status"
}

# ---- scan ----------------------------------------------------------------

has_entries() {
    [[ -d $1 && ! -L $1 && -n $(find -P "$1" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null) ]]
}

# A pool holds build output: a non-empty shared-deps, or a project directory with
# CACHEDIR.TAG and a non-empty <profile>/build. An empty mount point left behind
# by a sandbox has neither.
is_pool() {
    local project build
    ! has_entries "$1/shared-deps" || return 0
    for project in "$1"/*/; do
        project=${project%/}
        [[ ! -L $project && ! -L $project/CACHEDIR.TAG && -f $project/CACHEDIR.TAG ]] || continue
        for build in "$project"/*/build; do
            if [[ ! -L ${build%/build} ]] && has_entries "$build"; then
                return 0
            fi
        done
    done
    return 1
}

cmd_scan() {
    local parent=${DISK_GUARD_SCRATCH_PARENT:-/var/tmp}
    local roots=() candidates=() root candidate pool_id id size bytes state=""
    local found=0 total=0
    # -ignore_readdir_race: other users' files come and go in the parent; a
    # missing or unreadable parent is still an error.
    mapfile -d '' -t roots < <(find -H "$parent" -ignore_readdir_race \
        -mindepth 1 -maxdepth 1 -type d -name "evo-$(id -u)-*" -print0)
    wait "$!" || die "scan failed: cannot list $parent"
    if ((${#roots[@]} == 0)); then
        say 6 "scan: no scratch dirs"
        return 0
    fi
    pool_id=$(stat -L -c %d:%i -- "$(pool_path)" 2>/dev/null) || pool_id=""
    state=$(notify_state_dir) || state=""
    for root in "${roots[@]}"; do
        mapfile -d '' -t candidates < <(find -P "$root" -maxdepth 6 \
            \( -name target -o -name .git -o -name node_modules \) -prune \
            -o -type d -name targets -print0)
        wait "$!" || say 4 "scan incomplete: $root"
        for candidate in "${candidates[@]}"; do
            id=$(stat -c %d:%i -- "$candidate" 2>/dev/null) || continue
            [[ $id != "$pool_id" ]] || continue
            is_pool "$candidate" || continue
            size=$(du -s -B1 -x -P -- "$candidate") || say 4 "scan incomplete: $candidate"
            bytes=${size%%[[:space:]]*}
            [[ $bytes =~ ^[0-9]+$ ]] || bytes=0
            found=$((found + 1))
            total=$((total + bytes))
            say 4 "private-pool path=$candidate bytes=$bytes"
            [[ -z $state ]] || notify_pool "$state" "$candidate" "$bytes"
        done
    done
    say 6 "scan: roots=${#roots[@]} pools=$found bytes=$total"
}

# ---- install and uninstall -----------------------------------------------

# Sets libexec, copy, record and unit_dir.
install_paths() {
    local prefix=${DISK_GUARD_PREFIX:-$HOME/.local}
    local config=${XDG_CONFIG_HOME:-$HOME/.config} path
    for path in "$prefix" "$config"; do
        # They end up in ExecStart and in the record: no characters that systemd
        # would split or expand.
        [[ $path == /* && $path != *[[:space:][:cntrl:]\"\'\\%\$\;]* ]] ||
            die "unsupported install path: $path"
    done
    libexec=$prefix/libexec/evorch
    copy=$libexec/disk-guard.sh
    record=$libexec/disk-guard.install
    unit_dir=$config/systemd/user
}

exists() {
    [[ -e $1 || -L $1 ]]
}

# Ownership, publishing and removal never rest on the output of a command that
# failed. These paths run inside `if`, `!` and `&&`, where errexit is off: every
# status is checked explicitly.

# Prints the SHA-256 of stdin; fails unless sha256sum succeeded and printed one.
digest_stdin() {
    local raw hash
    raw=$(sha256sum) || return 1
    hash=${raw%% *}
    [[ $hash =~ ^[0-9a-f]{64}$ && $raw == "$hash  -" ]] || return 1
    printf '%s' "$hash"
}

file_hash() {
    digest_stdin <"$1"
}

# A regular file (not a link) whose first line is exactly <line>. Compared by
# digest: putting the line itself into a variable would drop its NUL bytes.
starts_with() { # <file> <line>
    local actual expected
    [[ -f $1 && ! -L $1 ]] || return 1
    actual=$(head -n 1 -- "$1" | digest_stdin) || return 1
    expected=$(printf '%s\n' "$2" | digest_stdin) || return 1
    [[ $actual == "$expected" ]]
}

# The copy carries no marker (it is byte-identical to the reviewed script): it is
# ours only if our record lists it with its current SHA-256.
copy_is_ours() {
    local current
    [[ -f $copy && ! -L $copy ]] && starts_with "$record" "$RECORD_HEADER" || return 1
    current=$(file_hash "$copy") || return 1
    # A whole line, NUL bytes included (`read` would drop them). Without -q, so
    # that a read error is not a match.
    grep -a -xF -- "file $current $copy" "$record" >/dev/null
}

unit_content() { # <unit name> <commit>
    local name=${1#evorch-disk-guard-}
    local job=${name%.*}
    printf '%s\n# commit: %s\n[Unit]\nDescription=evorch disk guard (%s)\n\n' \
        "$UNIT_MARKER" "$2" "$job"
    case $1 in
        *.service)
            printf '[Service]\nType=oneshot\n'
            # Fixed here: an inherited CARGO_HOME must not move what is watched.
            printf 'Environment=DISK_GUARD_POOL=%%h/.cargo/targets\n'
            printf 'ExecStart=%s %s\n' "$copy" "$job"
            [[ $job != scan ]] || printf 'Nice=19\nIOSchedulingClass=idle\n'
            ;;
        *.timer)
            printf '[Timer]\n'
            case $job in
                space) printf 'OnActiveSec=30s\nOnUnitActiveSec=1min\n' ;;
                scan) printf 'OnActiveSec=2min\nOnUnitActiveSec=15min\n' ;;
            esac
            printf 'AccuracySec=1s\n\n[Install]\nWantedBy=timers.target\n'
            ;;
    esac
}

tmp_libexec=""
tmp_units=""
created_dirs=()
installing=0

# Removes this run's temporary files; a refused install also removes the
# directories it created, leaving everything as it was.
install_cleanup() {
    local dir
    if [[ -n $tmp_libexec ]]; then
        rm -f -- "$tmp_libexec/disk-guard.sh" "$tmp_libexec/disk-guard.install"
        rmdir -- "$tmp_libexec" || true
    fi
    if [[ -n $tmp_units ]]; then
        for dir in "${UNITS[@]}"; do rm -f -- "$tmp_units/$dir"; done
        rmdir -- "$tmp_units" || true
    fi
    if ((!installing)); then
        for dir in "${created_dirs[@]}"; do
            rmdir -- "$dir" 2>/dev/null || true
        done
    fi
}

# mkdir -p that records what it created, deepest first.
ensure_dir() {
    local dir=$1 missing=()
    while [[ ! -d $dir ]]; do
        missing=("$dir" "${missing[@]}")
        dir=$(dirname -- "$dir") && [[ -n $dir ]] || die "install refused: cannot resolve $1"
    done
    for dir in "${missing[@]}"; do
        mkdir -- "$dir" || die "install refused: cannot create $dir"
        created_dirs=("$dir" "${created_dirs[@]}")
    done
}

# Prints a new directory <parent>/<prefix>XXXXXXXX; fails unless mktemp succeeded
# and printed such a directory. What it prints is later emptied and removed.
make_tmp_dir() { # <parent> <prefix>
    local dir
    dir=$(mktemp -d "$1/${2}XXXXXXXX") || return 1
    [[ $dir == "$1/$2"???????? && ${dir#"$1/"} != */* && -d $dir && ! -L $dir ]] || return 1
    printf '%s' "$dir"
}

cmd_install() {
    local commit="" review_head="" digest="" libexec copy record unit_dir
    local unit path systemctl=${DISK_GUARD_SYSTEMCTL:-systemctl} conflicts=()
    local tmp actual installed_at unit_hash entries=()
    while (($#)); do
        (($# >= 2)) || die "install: $1 needs a value"
        case $1 in
            --commit) commit=$2 ;;
            --review-head) review_head=$2 ;;
            --sha256) digest=$2 ;;
            *) die "install: unknown option $1" ;;
        esac
        shift 2
    done
    [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "install: --commit needs a full commit SHA"
    [[ $review_head =~ ^[0-9a-f]{40}$ ]] || die "install: --review-head needs a full commit SHA"
    [[ $digest =~ ^[0-9a-f]{64}$ ]] || die "install: --sha256 needs a SHA-256 digest"
    install_paths

    # Checks only: a failure here changes nothing and calls no systemctl.
    git merge-base --is-ancestor "$commit" refs/remotes/origin/main ||
        die "install refused: $commit is not part of origin/main"
    trap install_cleanup EXIT
    ensure_dir "$libexec"
    tmp=$(make_tmp_dir "$libexec" .install.) ||
        die "install refused: cannot create a temporary directory in $libexec"
    tmp_libexec=$tmp
    git show "$commit:$SOURCE_PATH" >"$tmp_libexec/disk-guard.sh" ||
        die "install refused: cannot read $SOURCE_PATH of $commit"
    actual=$(file_hash "$tmp_libexec/disk-guard.sh") ||
        die "install refused: cannot hash $SOURCE_PATH of $commit"
    [[ $actual == "$digest" ]] ||
        die "install refused: $SOURCE_PATH of $commit does not match the reviewed SHA-256"
    for unit in "${UNITS[@]}"; do
        path=$unit_dir/$unit
        if exists "$path" && ! starts_with "$path" "$UNIT_MARKER"; then
            conflicts+=("$path")
        fi
    done
    if exists "$copy" && ! copy_is_ours; then conflicts+=("$copy"); fi
    if exists "$record" && ! starts_with "$record" "$RECORD_HEADER"; then
        conflicts+=("$record")
    fi
    if ((${#conflicts[@]})); then
        for path in "${conflicts[@]}"; do say 3 "not ours: $path"; done
        die "install refused: files that are not ours are in the way"
    fi

    # Prepare every file before the first one is replaced.
    ensure_dir "$unit_dir"
    tmp=$(make_tmp_dir "$unit_dir" .disk-guard.) ||
        die "install refused: cannot create a temporary directory in $unit_dir"
    tmp_units=$tmp
    installed_at=$(date -u +%Y-%m-%dT%H:%M:%SZ) && [[ -n $installed_at ]] ||
        die "install refused: cannot read the date"
    for unit in "${UNITS[@]}"; do
        unit_content "$unit" "$commit" >"$tmp_units/$unit"
        unit_hash=$(file_hash "$tmp_units/$unit") ||
            die "install refused: cannot hash $unit"
        entries+=("file $unit_hash $unit_dir/$unit")
    done
    {
        printf '%s\ncommit=%s\nreview_head=%s\nsha256=%s\ninstalled_at=%s\n' \
            "$RECORD_HEADER" "$commit" "$review_head" "$digest" "$installed_at"
        printf 'file %s %s\n' "$digest" "$copy"
        printf '%s\n' "${entries[@]}"
    } >"$tmp_libexec/disk-guard.install"
    chmod 0555 "$tmp_libexec/disk-guard.sh"

    installing=1
    mv -fT -- "$tmp_libexec/disk-guard.sh" "$copy"
    actual=$(file_hash "$copy") || die "install failed: cannot hash $copy"
    [[ $actual == "$digest" ]] ||
        die "install failed: $copy does not match the reviewed SHA-256"
    # The record directly after the copy: it is what proves the copy is ours.
    mv -fT -- "$tmp_libexec/disk-guard.install" "$record"
    for unit in "${UNITS[@]}"; do
        mv -fT -- "$tmp_units/$unit" "$unit_dir/$unit"
    done

    "$systemctl" --user daemon-reload || die "install failed: daemon-reload"
    "$systemctl" --user enable --now "${TIMERS[@]}" || die "install failed: enable --now"
    say 6 "installed commit=$commit review_head=$review_head sha256=$digest"
    say 6 "installed copy=$copy record=$record"
    for unit in "${UNITS[@]}"; do say 6 "installed unit=$unit_dir/$unit"; done
}

cmd_uninstall() {
    local libexec copy record unit_dir unit timer path removed=0 left=()
    local systemctl=${DISK_GUARD_SYSTEMCTL:-systemctl} stopped=" "
    install_paths
    for timer in "${TIMERS[@]}"; do
        if starts_with "$unit_dir/$timer" "$UNIT_MARKER"; then
            "$systemctl" --user disable --now "$timer" ||
                die "uninstall failed: disable --now $timer (nothing removed)"
            stopped+="$timer "
        fi
    done
    # Units, then the copy, then the record that proves the copy is ours.
    for unit in "${UNITS[@]}"; do
        path=$unit_dir/$unit
        # A timer goes only after it was stopped here.
        if [[ $unit != *.timer || $stopped == *" $unit "* ]] &&
            starts_with "$path" "$UNIT_MARKER"; then
            rm -f -- "$path"
            removed=1
            say 6 "removed $path"
        elif exists "$path"; then
            left+=("$path")
        fi
    done
    if copy_is_ours; then
        rm -f -- "$copy"
        removed=1
        say 6 "removed $copy"
    elif exists "$copy"; then
        left+=("$copy")
    fi
    if starts_with "$record" "$RECORD_HEADER"; then
        rm -f -- "$record"
        removed=1
        say 6 "removed $record"
    elif exists "$record"; then
        left+=("$record")
    fi
    if ((removed)); then
        "$systemctl" --user daemon-reload || die "uninstall failed: daemon-reload"
    fi
    if ((${#left[@]})); then
        for path in "${left[@]}"; do say 4 "left (not ours): $path"; done
        exit 2
    fi
}

case ${1:-} in
    space | scan | uninstall)
        (($# == 1)) || { usage >&2; exit 2; }
        "cmd_$1"
        ;;
    install)
        shift
        cmd_install "$@"
        ;;
    -h | --help) usage ;;
    *)
        usage >&2
        exit 2
        ;;
esac
