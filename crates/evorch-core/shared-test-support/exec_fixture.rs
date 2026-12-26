//! Preflight, describe and exec always use this same copy. The debug product
//! ELF is ~565 MB. Strip debug and unneeded static symbols, asserting executable
//! text/data remain byte-identical, to fit the mandatory 60-second watchdog.
//! Cargo's original/shared artifacts are NEVER rewritten.
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
#[cfg(target_os = "linux")]
const SECTIONS: [&str; 4] = [".text", ".data", ".rodata", ".data.rel.ro"];
#[cfg(target_os = "linux")]
fn dump_sections(binary: &Path, label: &str) {
    let mut command = Command::new("objcopy");
    for section in SECTIONS {
        command.arg("--dump-section").arg(format!(
            "{section}={}",
            binary.with_extension(format!("{label}{section}")).display()
        ));
    }
    // objcopy rewrites only our private copy, never the Cargo source artifact.
    assert!(command.arg(binary).status().unwrap().success());
}
#[cfg(target_os = "linux")]
pub fn stripped_copy(source: &Path, destination: &Path) -> PathBuf {
    std::fs::copy(source, destination).unwrap();
    dump_sections(destination, "before");
    assert!(
        Command::new("objcopy")
            .args(["--strip-debug", "--strip-unneeded"])
            .arg(destination)
            .status()
            .unwrap()
            .success()
    );
    dump_sections(destination, "after");
    for section in SECTIONS {
        let before = destination.with_extension(format!("before{section}"));
        let after = destination.with_extension(format!("after{section}"));
        assert!(
            std::fs::read(&before).unwrap() == std::fs::read(&after).unwrap(),
            "stripping changed {section}"
        );
        std::fs::remove_file(before).unwrap();
        std::fs::remove_file(after).unwrap();
    }
    eprintln!(
        "D3B ELF copy: {} -> {} bytes",
        std::fs::metadata(source).unwrap().len(),
        std::fs::metadata(destination).unwrap().len()
    );
    destination.to_path_buf()
}
#[cfg(target_os = "linux")]
pub fn product_copy(directory: &Path) -> PathBuf {
    let product = stripped_copy(
        Path::new(&std::env::var("CARGO_BIN_EXE_evorch-core").unwrap()),
        &directory.join("product-core"),
    );
    test_support::guard_bundle::bind_copy(&product, "core").unwrap();
    product
}

/// The darwin counterpart of [`stripped_copy`]: a plain copy, checked to be a thin arm64 Mach-O.
/// The copy keeps the linker's ad-hoc code signature, which arm64 macOS requires to run it; a
/// rewritten image (Apple `strip`) would need signing again. Nothing needs to be dropped either:
/// the debug information of a darwin build stays in the object files, not in the executable.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn mach_o_copy(source: &Path, destination: &Path) -> PathBuf {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    std::fs::copy(source, destination).unwrap();
    let mut header = [0_u8; 8];
    std::io::Read::read_exact(&mut std::fs::File::open(destination).unwrap(), &mut header).unwrap();
    let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    assert_eq!(
        (word(0), word(4)),
        (MH_MAGIC_64, CPU_TYPE_ARM64),
        "{} is not a thin arm64 Mach-O",
        source.display()
    );
    destination.to_path_buf()
}
