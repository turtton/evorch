# Init container as root: make the root of each volume given as an argument
# owned by the pod user. The root directory only, never recursively: the data
# inside is the pod user's already.
uid=1000
for dir in "$@"; do
  if [[ "$(stat -c '%u:%g %a' "$dir")" != "$uid:$uid 755" ]]; then
    chown "$uid:$uid" "$dir"
    chmod 0755 "$dir"
  fi
done
