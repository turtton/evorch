#!/usr/bin/env bash
# The cloud environment bundle (ADR 0056): the static x86_64-unknown-linux-musl
# tool executor, the guard helper built by the same cargo invocation and the
# guard manifest (scripts/guard-artifact.sh) that binds them. The reader is
# `ExecutorBundle::load` of crates/remote-exec/src/install.rs.
#
# Usage:
#   scripts/cloud-env-bundle.sh build <outdir>                 build, then seal into <outdir>
#   scripts/cloud-env-bundle.sh verify [--empty-root BWRAP] <dir>
#   scripts/cloud-env-bundle.sh install --source-sha SHA [--empty-root BWRAP] <srcdir> <dir>
#
# `build` needs the x86_64-unknown-linux-musl standard library and `musl-gcc`
# for the C dependencies. `verify` with --empty-root also starts both programs
# in a root that holds nothing but the bundle. `install` exists because
# upload-artifact drops file modes: it executes nothing of <srcdir> before the
# manifest's receipts and source commit match, then restores the modes into the
# new directory <dir>. `build` and `install` print EVORCH_CLOUD_ENV_BUNDLE=<dir>
# (the format of $GITHUB_ENV); progress goes to stderr.
set -euo pipefail
# The Nix package keeps this script and guard-artifact.sh in one tools tree and
# starts them through bash, so neither needs a shebang nor an execute bit there.
here=$(cd "$(dirname "$0")" && pwd -P)
guard_tool="$here/guard-artifact.sh"

executor_name=evorch-tool-executor
helper_name=evorch-process-guard
manifest_name=guard-bundle.json
env_target=x86_64-unknown-linux-musl
build_args='["build","--locked","--release","--target","x86_64-unknown-linux-musl","-p","process-guard","-p","remote-exec","--bin","evorch-process-guard","--bin","evorch-tool-executor"]'
bundle_env=EVORCH_CLOUD_ENV_BUNDLE

die() { echo "cloud-env-bundle: $*" >&2; exit 1; }
sha256_of() { sha256sum "$1" | cut -d' ' -f1; }
size_of() { wc -c < "$1" | tr -d ' '; }
mode_of() { stat -c %a "$1"; }
regular() { [[ -f "$1" && ! -L "$1" ]] || die "$1 is not a regular file"; }

# The manifest is the environment recipe and describes the two programs beside
# it. Reads only: nothing of <dir> is executed.
contract() { # <dir>
  local dir=$1 manifest="$1/$manifest_name" file receipt
  regular "$manifest"
  regular "$dir/$helper_name"
  regular "$dir/$executor_name"
  (($(size_of "$manifest") <= 65536)) || die "$manifest is larger than 64 KiB"
  jq -e --arg target "$env_target" --argjson build "$build_args" \
    --arg helper "$helper_name" --arg executor "$executor_name" '
      .purpose == "distribution" and .target == $target
      and .helper.file == $helper and .helper.build_args == $build
      and (.callers | map([.role, .file])) == [["executor", $executor]]' \
    "$manifest" > /dev/null || die "$manifest is not the environment bundle's manifest"
  for file in "$helper_name:.helper" "$executor_name:.callers[0]"; do
    receipt=${file#*:}
    file=${file%%:*}
    [[ "$(sha256_of "$dir/$file")" == "$(jq -r "$receipt.sha256" "$manifest")" &&
      "$(size_of "$dir/$file")" == "$(jq -r "$receipt.size_bytes" "$manifest")" ]] ||
      die "$dir/$file does not match its receipt"
  done
}

# A 64-bit x86-64 program that needs neither an interpreter nor a shared
# library. A readelf that fails or does not print what is expected refuses the
# file: absence of a line is never taken from missing output.
elf_static() { # <file>
  local header segments dynamic
  header=$(LC_ALL=C readelf -hW "$1") || die "readelf -h failed on $1"
  segments=$(LC_ALL=C readelf -lW "$1") || die "readelf -l failed on $1"
  dynamic=$(LC_ALL=C readelf -dW "$1") || die "readelf -d failed on $1"
  grep -Eq '^ *Class: +ELF64$' <<< "$header" || die "$1 is not an x86-64 ELF64"
  grep -Eq '^ *Machine: +Advanced Micro Devices X86-64$' <<< "$header" || die "$1 is not an x86-64 ELF64"
  grep -q '^Program Headers:' <<< "$segments" || die "readelf lists no program headers for $1"
  ! grep -Eq '^ *INTERP ' <<< "$segments" || die "$1 needs an interpreter"
  grep -Eq '^(Dynamic section at offset|There is no dynamic section)' <<< "$dynamic" ||
    die "readelf does not describe the dynamic section of $1"
  ! grep -q '(NEEDED)' <<< "$dynamic" || die "$1 needs a shared library"
}

empty_root() { # <bwrap> <dir>
  local run=("$1" --unshare-all --die-with-parent --ro-bind "$2" /bundle --clearenv) info
  info=$("${run[@]}" "/bundle/$executor_name" --build-info) ||
    die 'the executor does not start in an empty root'
  [[ "$info" == fault_injection=false ]] || die "unexpected build info in an empty root: $info"
  "${run[@]}" "/bundle/$helper_name" --describe |
    jq -e --arg target "$env_target" '.target == $target' > /dev/null ||
    die 'the guard helper does not describe itself in an empty root'
}

verify() { # [--empty-root BWRAP] <dir>
  local bwrap='' dir info
  if [[ "${1:-}" == --empty-root ]]; then
    bwrap=${2:?--empty-root needs bwrap}
    shift 2
  fi
  dir=$(cd "${1:?verify [--empty-root BWRAP] DIR}" && pwd -P)
  contract "$dir"
  [[ "$(mode_of "$dir/$manifest_name")" == 444 && "$(mode_of "$dir/$helper_name")" == 555 &&
    "$(mode_of "$dir/$executor_name")" == 555 ]] ||
    die "$dir needs a 0444 manifest and 0555 programs"
  elf_static "$dir/$helper_name"
  elf_static "$dir/$executor_name"
  bash "$guard_tool" verify "$dir/$manifest_name" || die "the guard bundle in $dir is refused"
  info=$(env -i "$dir/$executor_name" --build-info) || die 'the executor does not start'
  [[ "$info" == fault_injection=false ]] || die "unexpected build info: $info"
  if [[ -n "$bwrap" ]]; then empty_root "$bwrap" "$dir"; fi
}

build() { # <outdir>
  local out=${1:?build OUTDIR} repo listing executor helper
  repo=$(dirname "$here")
  mkdir -p "$out"
  out=$(cd "$out" && pwd -P)
  case "$out/" in */target/*) die "$out is inside a target directory" ;; esac
  listing=$(mktemp)
  trap 'rm -f "$listing"' RETURN
  bash "$guard_tool" check-dependencies
  # The recipe the bundle records is this command line: no RUSTFLAGS, no feature.
  # shellcheck disable=SC2046 # the arguments are fixed words
  (cd "$repo" && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_GC_ENABLED=false \
    CC_x86_64_unknown_linux_musl=musl-gcc \
    cargo $(jq -r '.[]' <<< "$build_args") --message-format=json-render-diagnostics) > "$listing"
  executor=$(jq -r --arg name "$executor_name" 'select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable' "$listing" | tail -n1)
  helper=$(jq -r --arg name "$helper_name" 'select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable' "$listing" | tail -n1)
  [[ -n "$executor" && -n "$helper" ]] || die 'Cargo did not report both executables'
  rm -f "$out/$executor_name" "$out/$helper_name" "$out/$manifest_name"
  install -m 0555 "$executor" "$out/$executor_name"
  bash "$guard_tool" seal "$helper" "$out" distribution release "$build_args" \
    "executor:$out/$executor_name" > /dev/null
  verify "$out"
  echo "$bundle_env=$out"
}

install_bundle() { # --source-sha SHA [--empty-root BWRAP] <srcdir> <dir>
  local sha='' empty=() src dir
  while [[ "${1:-}" == --* ]]; do
    case "$1" in
      --source-sha) sha=${2:?--source-sha needs a commit} ;;
      --empty-root) empty=(--empty-root "${2:?--empty-root needs bwrap}") ;;
      *) die "unknown install argument $1" ;;
    esac
    shift 2
  done
  [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || die 'install needs --source-sha with a 40-digit commit'
  src=${1:?install SRCDIR DIR}
  dir=${2:?install SRCDIR DIR}
  contract "$src"
  [[ "$(jq -r .source_sha "$src/$manifest_name")" == "$sha" ]] ||
    die "the bundle in $src was not built from $sha"
  mkdir "$dir" || die "$dir must not exist yet"
  install -m 0555 "$src/$executor_name" "$dir/$executor_name"
  install -m 0555 "$src/$helper_name" "$dir/$helper_name"
  install -m 0444 "$src/$manifest_name" "$dir/$manifest_name"
  verify ${empty[@]+"${empty[@]}"} "$dir"
  echo "$bundle_env=$(cd "$dir" && pwd -P)"
}

case "${1:-}" in
  build) shift; build "$@" ;;
  verify) shift; verify "$@" ;;
  install) shift; install_bundle "$@" ;;
  *) die 'build OUTDIR | verify [--empty-root BWRAP] DIR | install --source-sha SHA [--empty-root BWRAP] SRCDIR DIR' ;;
esac
