# Init container (uid 1000): bring the /nix volume to the store of this image
# generation, prove it, and make sure the home volume has what the core needs.
#
# The volume is mounted at $nix_root/nix and the home volume at $home_root, so
# the image's own /nix stays visible as the copy source. The store of a
# generation is trusted only after every path passed `nix-store --verify-path`;
# only then is the marker written, and every other container refuses to start
# without it (pod_gate). The home part always runs and only creates what is
# missing, so an interrupted first start finishes on the next one.
nix_root="${SEED_NIX_ROOT:-/mnt}"
home_root="${SEED_HOME_ROOT:-/mnt/home}"
src_store="${SEED_SRC_STORE:-/nix/store}"
seed_dir="${SEED_CONFIG_DIR:-/seed}"
repo_url="${SEED_REPO_URL:-https://github.com/turtton/evorch.git}"

store_uri="local?root=$nix_root"
store_dir="$nix_root/nix/store"
verified_dir="$nix_root/nix/var/evorch/verified"
gcroot_dir="$nix_root/nix/var/nix/gcroots/evorch-pod"
generation="$(cat "$pod_etc/generation")"
marker="$verified_dir/$generation"
mapfile -t closure < "$pod_etc/store-paths"

nixstore() { nix-store --store "$store_uri" "$@"; }

make_writable_and_remove() {
  if [[ -e "$1" || -L "$1" ]]; then
    chmod -R u+w "$1" 2> /dev/null || true
    rm -rf "$1"
  fi
}

# Paths that are registered and present. Registered but modified paths are the
# business of modified_paths, not of this check.
invalid_paths() {
  local path
  for path in "${closure[@]}"; do
    [[ -e "$nix_root$path" ]] || printf '%s\n' "$path"
  done
  nixstore --check-validity --print-invalid "${closure[@]}"
}

copy_path() {
  local path=$1 base tmp
  base="${path##*/}"
  tmp="$store_dir/.seed-tmp-$base"
  make_writable_and_remove "$tmp"
  make_writable_and_remove "$store_dir/$base"
  cp -a "$src_store/$base" "$tmp"
  mv -T "$tmp" "$store_dir/$base"
}

# Paths whose content differs from the registered NAR hash, one per line.
modified_paths() {
  local path
  if nixstore --verify-path "${closure[@]}" > /dev/null 2>&1; then
    return 0
  fi
  for path in "${closure[@]}"; do
    nixstore --verify-path "$path" > /dev/null 2>&1 || printf '%s\n' "$path"
  done
}

link_roots() {
  local name path
  mkdir -p "$gcroot_dir"
  while read -r name path; do
    ln -sfn "$path" "$gcroot_dir/$name"
  done < "$pod_etc/roots"
}

# The CLI refuses a core binary below a directory others can write, so the store
# directory is exactly 0755 and ours. A wrong mode of our own directory is put
# right; another owner stops the pod.
ensure_store_dir() {
  local before=""
  [[ ! -d "$store_dir" ]] || before="$(stat -c %a "$store_dir")"
  install -d -m 0755 "$store_dir" "$nix_root/nix/var/nix/builds"
  if [[ -n "$before" && "$before" != 755 ]]; then
    echo "nix-seed: $store_dir had mode $before; set it to 755"
  fi
  if [[ "$(stat -c '%a %u' "$store_dir")" != "755 $(id -u)" ]]; then
    echo "nix-seed: $store_dir must be mode 755 and owned by uid $(id -u)" >&2
    exit 1
  fi
}

seed_store() {
  local invalid path
  mkdir -p "$verified_dir"
  ensure_store_dir
  if [[ -f "$marker" ]] && invalid="$(invalid_paths)" && [[ -z "$invalid" ]]; then
    link_roots
    echo "nix-seed: store of generation $generation already verified"
    return 0
  fi

  rm -f "$marker"
  for path in "$store_dir"/.seed-tmp-*; do
    make_writable_and_remove "$path"
  done

  invalid="$(invalid_paths)"
  while IFS= read -r path; do
    [[ -n "$path" ]] || continue
    echo "nix-seed: copying $path"
    copy_path "$path"
  done <<< "$invalid"

  nixstore --load-db < "$pod_etc/registration"

  local bad
  mapfile -t bad < <(modified_paths)
  for path in "${bad[@]}"; do
    [[ -n "$path" ]] || continue
    echo "nix-seed: $path differs from its registration; copying it again"
    copy_path "$path"
  done
  if [[ ${#bad[@]} -gt 0 && -n "${bad[0]}" ]]; then
    mapfile -t bad < <(modified_paths)
    if [[ ${#bad[@]} -gt 0 && -n "${bad[0]}" ]]; then
      printf 'nix-seed: still modified after copying again: %s\n' "${bad[@]}" >&2
      exit 1
    fi
  fi

  link_roots
  sync -f "$store_dir"
  printf '%s\n' "$generation" > "$marker.tmp"
  mv -T "$marker.tmp" "$marker"
  echo "nix-seed: verified store of generation $generation"
}

# What the core needs on the home volume. Existing data is never touched.
seed_home() {
  local config="$home_root/.config/evorch" repo="$home_root/src/evorch" tmp
  mkdir -p "$home_root/.config" "$home_root/src" "$home_root/.local/state"
  [[ -d "$config" ]] || mkdir -m 0700 "$config"
  if [[ ! -e "$config/config.toml" ]]; then
    cp "$seed_dir/config.toml" "$config/.config.toml.seed-tmp"
    mv -T "$config/.config.toml.seed-tmp" "$config/config.toml"
  fi
  [[ -d "$home_root/.local/state/evorch-pod" ]] || mkdir -m 0700 "$home_root/.local/state/evorch-pod"
  if [[ ! -e "$repo/.git" ]]; then
    rm -rf "$home_root"/src/.evorch-clone-tmp-*
    tmp="$(mktemp -d "$home_root/src/.evorch-clone-tmp-XXXXXX")"
    git clone --quiet "$repo_url" "$tmp/evorch"
    mv -T "$tmp/evorch" "$repo"
    rmdir "$tmp"
  fi
}

seed_store
seed_home
