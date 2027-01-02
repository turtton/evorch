set -euo pipefail
export DEBIAN_FRONTEND=noninteractive PATH=/root/.cargo/bin:$PATH
apt-get update -qq
apt-get install -yq --no-install-recommends build-essential curl git cmake clang libclang-dev ninja-build pkg-config libssl-dev jq ca-certificates brotli bzip2 xz-utils file desktop-file-utils zsync python3 libglib2.0-0
curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.0 --target wasm32-unknown-unknown
export RUSTUP_TOOLCHAIN=1.99.0
export EVORCH_WEB_DIST=/tmp/dist CEF_PATH=/tmp/cef
export CARGO_BUILD_JOBS=$(nproc)
stage() {
  echo "$1 $SECONDS" | tee -a stages
}
stage web-ui
curl -fsSL --retry 4 https://github.com/wasm-bindgen/wasm-bindgen/releases/download/0.2.127/wasm-bindgen-0.2.127-x86_64-unknown-linux-musl.tar.gz | tar -xz -C /usr/local/bin --strip-components=1 --wildcards '*/wasm-bindgen'
curl -fsSL --retry 4 https://github.com/WebAssembly/binaryen/releases/download/version_125/binaryen-version_125-x86_64-linux.tar.gz | tar -xz -C /usr/local --strip-components=1
ldconfig
scripts/build-web-ui.sh "$EVORCH_WEB_DIST" >/dev/null
stage shipped
bin=$PWD/AppDir/bin
gui=$PWD/AppDir/gui
mkdir -p "$bin" "$gui"
build() {
  args=(build --locked --release "$@")
  cargo "${args[@]}"
  recipe=$(jq -cn '$ARGS.positional' --args -- "${args[@]}")
}
seal() {
  dir=$1; shift
  scripts/guard-artifact.sh seal target/release/evorch-process-guard "$dir" distribution release "$recipe" "$@"
}
build -p evorch -p evorch-core -p evorch-offline -p evorch-js-worker -p process-guard \
  --bin evorch --bin evorch-core --bin evorch-offline --bin evorch-js-worker --bin evorch-process-guard
install -m555 target/release/evorch{,-core,-offline,-js-worker} "$bin"
seal "$bin" core:"$bin/evorch-core" offline:"$bin/evorch-offline"
scripts/web-ui-check.sh digest "$bin/evorch-core" "$EVORCH_WEB_DIST"
stage CEF-fetch
# Inspect the complete, hash-checked archive before setup-cef discards it.
sed '/^  mkdir "\$1"$/i\  tar -tjf "$work/cef.tar.bz2" > cef-files' scripts/setup-cef.sh > scripts/f0-cef.sh
bash scripts/f0-cef.sh "$CEF_PATH"
test -s cef-files
stage GUI
build -p gui -p browser-cef -p evorch-renderer -p process-guard --features browser-cef/cef \
  --bin evorch-gui --bin evorch-cef-helper --bin evorch-renderer --bin evorch-process-guard
install -m555 target/release/evorch-{gui,renderer,cef-helper} "$gui"
seal "$gui" gui:"$gui/evorch-gui"
stage pack
mv "$CEF_PATH"/include /tmp/include
mv "$CEF_PATH"/* "$gui/"
ln -s ../bin/evorch-js-worker "$gui/"
printf '%s\n' '#!/bin/sh' 'exec "${0%/*}/../bin/evorch-core" "$@"' > "$gui/evorch-core"
cat > AppDir/AppRun <<'EOF'
#!/bin/sh
export LD_LIBRARY_PATH="$APPDIR/gui${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export EVORCH_RENDERER_EXEC="$APPDIR/gui/evorch-renderer"
export PATH="$APPDIR/bin:$PATH"
exec "$APPDIR/gui/evorch-gui" "$@"
EOF
chmod 555 AppDir/AppRun "$gui/evorch-core"
printf '%s\n' '[Desktop Entry]' 'Name=Evorch' 'Type=Application' 'Exec=evorch-gui' 'Icon=evorch' 'Categories=Development;' > AppDir/evorch.desktop
echo '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><circle cx="32" cy="32" r="30"/></svg>' > AppDir/evorch.svg
curl -fsSL --retry 4 https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage -o tool
curl -fsSL --retry 4 https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64 -o runtime
sha256sum -c <<'EOF'
e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03  tool
617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46  runtime
EOF
chmod +x tool
ARCH=x86_64 ./tool --appimage-extract-and-run --runtime-file runtime --comp zstd AppDir evorch.AppImage
tar -czf evorch.tar.gz AppDir
stage end
