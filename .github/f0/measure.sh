set -euo pipefail
base=ubuntu:22.04@sha256:f8094bc50f643efc04935a4bc01e4050c7e117cfaefc6653c8215aa876f7762f
sample() { df -B1 / | tail -1 >> disk; }
sample
while sleep 30; do sample; done &
monitor=$!
finish() {
  result=$?
  set +e
  kill "$monitor"
  sample
  cat disk
  {
    echo '```'
    awk 'NR==1 {free=min=$4} $4<min {min=$4} END {printf "F0-2 %s free=%.0f peak_delta=%.0f remaining=%.0f B\n",min>=5000000000?"PASS":"FAIL",free,free-min,min}' disk
    du -s target
    stat -c '%n %s B' evorch.AppImage evorch.tar.gz
    awk 'NR>1 {print name,$2-t,"s"} {name=$1;t=$2}' stages
    if [[ -f cef-files ]]; then
      grep -iE '/(LICENSE.txt|CREDITS.html)$' cef-files
      if grep -q '/LICENSE.txt$' cef-files && grep -q '/CREDITS.html$' cef-files; then echo F0-4 PASS; else echo F0-4 FAIL; fi
    fi
    grep '^F0-' verify.log
    if [[ -n ${verify:-} ]]; then echo verification $((SECONDS-verify)) s; fi
    if ((result==0 && SECONDS<=7200)); then echo F0-1 PASS; else echo F0-1 FAIL/incomplete; fi
    echo total "$SECONDS" s
    echo '```'
  } | tee -a "$GITHUB_STEP_SUMMARY" >&3
}
exec 3>&1
trap finish EXIT
docker run --rm -v "$PWD:/src" -w /src -e GITHUB_SHA "$base" bash .github/f0/build.sh
verify=$SECONDS
{
packages='xvfb xauth libxkbcommon-x11-0 libx11-xcb1 libxcb-xfixes0 libxi6 libxrandr2 libxcursor1 mesa-vulkan-drivers libvulkan1 libegl1 libgl1-mesa-dri libnss3 libgbm1 fonts-dejavu-core bubblewrap python3'
test_os() {
  docker run --rm -v "$PWD:/src:ro" -w /src -e DEBIAN_FRONTEND=noninteractive "$1" bash -ec "
    apt-get update -qq
    apt-get install -yq --no-install-recommends $packages $2
    useradd -m spike
    cp -a AppDir /opt/
    cd /opt
    if runuser -u spike -- unshare -Ur true; then echo F0-3 userns PASS; else echo F0-3 userns FAIL; fi
    runuser -u spike -- xvfb-run -a python3 /src/.github/f0/probe.py smoke
  " || { echo "F0-3 $1 FAIL"; return 1; }
  echo "F0-3 $1 PASS"
}
test_os "$base" 'libgtk-3-0 libasound2' || test_os ubuntu:24.04 'libgtk-3-0t64 libasound2t64' || :
sudo apt-get update -qq
sudo apt-get install -y $packages fuse3 squashfs-tools
if ./evorch.AppImage --appimage-extract >extract.log; then
  echo "F0-6 extract rc=0 $(stat -c 'uid=%u mode=%a' squashfs-root/bin/evorch-core)"
else echo "F0-6 extract rc=$?"; fi
vm_smoke() {
  echo "F0-3 VM $1 $(sysctl kernel.apparmor_restrict_unprivileged_userns)"
  if unshare -Ur true; then echo F0-3 VM userns PASS; else echo F0-3 VM userns FAIL; fi
  if xvfb-run -a python3 -u .github/f0/probe.py smoke squashfs-root; then
    echo "F0-3 VM extracted $1 PASS"
  else echo "F0-3 VM extracted $1 FAIL"; fi
}
vm_smoke before
original=$(sysctl -n kernel.apparmor_restrict_unprivileged_userns)
trap 'sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns="$original"' EXIT
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
vm_smoke after
offset=$(./evorch.AppImage --appimage-offset)
unsquashfs -offset "$offset" -lln evorch.AppImage >owners
awk 'NF {split($2,a,"/");if(a[1]!="0")bad++} END {print "F0-6 uid=0",NR,"entries",bad+0,"exceptions",NR&&!bad?"PASS":"FAIL"}' owners
tar -xzf evorch.tar.gz -C "$RUNNER_TEMP"
mv "$RUNNER_TEMP/AppDir" "$RUNNER_TEMP/moved"
cli=$RUNNER_TEMP/moved/bin/evorch
cfg=$(mktemp -d)
if timeout 60 "$cli" maintenance backfill-events --user-config "$cfg" &&
   timeout 60 "$cli" core stop --yes --user-config "$cfg"; then
  echo 'F0-tar PASS moved backfill-events + clean stop'
else echo 'F0-tar FAIL'; fi
xvfb-run -a python3 -u .github/f0/probe.py mount
} 2>&1 | tee verify.log
