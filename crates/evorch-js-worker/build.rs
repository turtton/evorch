use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-env-changed=EVORCH_JS_GUEST_WASM");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dest = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("worker.wasm");
    if let Some(path) = env::var_os("EVORCH_JS_GUEST_WASM") {
        let path = PathBuf::from(path);
        assert!(path.is_absolute());
        println!("cargo:rerun-if-changed={}", path.display());
        fs::copy(path, dest).expect("copy JS guest");
    } else {
        // Allow cargo check without a guest, but never a native QuickJS fallback.
        fs::write(dest, []).unwrap();
    }
}
