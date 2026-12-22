//! The libraries a Mach-O executable links, read from its load commands
//! without running anything (ADR 0052, step 10).
//!
//! The run_js sandbox shows the worker only its own file and these libraries.
//! A library missing on disk is one of the dyld shared cache, whose own
//! dependencies dyld resolves inside the cache; a library on disk (a Nix store
//! path, say) has its own load commands read too. A name relative to the
//! loader (`@rpath`, `@loader_path`, `@executable_path`) is refused, since the
//! sandbox would have to guess what dyld resolves it to.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const LC_REQ_DYLD: u32 = 0x8000_0000;
const LC_LOAD_DYLIB: u32 = 0xc;
const LC_LAZY_LOAD_DYLIB: u32 = 0x20;
const LC_LOAD_WEAK_DYLIB: u32 = 0x18 | LC_REQ_DYLD;
const LC_REEXPORT_DYLIB: u32 = 0x1f | LC_REQ_DYLD;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x23 | LC_REQ_DYLD;

#[cfg(target_arch = "aarch64")]
const CPU_TYPE: u32 = 0x0100_000c;
#[cfg(target_arch = "x86_64")]
const CPU_TYPE: u32 = 0x0100_0007;

/// Every library `executable` needs, transitively through the libraries on disk.
pub(crate) fn linked_closure(executable: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut found = BTreeSet::new();
    let mut pending = vec![executable.to_path_buf()];
    while let Some(image) = pending.pop() {
        let bytes =
            std::fs::read(&image).map_err(|error| format!("{}: {error}", image.display()))?;
        for library in linked(&bytes).map_err(|error| format!("{}: {error}", image.display()))? {
            if found.insert(library.clone()) && library.is_file() {
                pending.push(library);
            }
        }
    }
    Ok(found)
}

/// The libraries named by the load commands of a thin or universal Mach-O image.
fn linked(bytes: &[u8]) -> Result<Vec<PathBuf>, String> {
    let image = slice(bytes)?;
    let u32_at = |offset: usize| -> Result<u32, String> {
        image
            .get(offset..offset + 4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .ok_or_else(|| "truncated Mach-O header".to_owned())
    };
    if u32_at(0)? != MH_MAGIC_64 {
        return Err("not a 64-bit Mach-O image".to_owned());
    }
    let count = u32_at(16)? as usize;
    let mut offset = 32;
    let mut libraries = Vec::new();
    for _ in 0..count {
        let command = u32_at(offset)?;
        let size = u32_at(offset + 4)? as usize;
        if size < 8 {
            return Err("malformed load command".to_owned());
        }
        if matches!(
            command,
            LC_LOAD_DYLIB
                | LC_LAZY_LOAD_DYLIB
                | LC_LOAD_WEAK_DYLIB
                | LC_REEXPORT_DYLIB
                | LC_LOAD_UPWARD_DYLIB
        ) {
            let name_offset = u32_at(offset + 8)? as usize;
            let name = image
                .get(offset + name_offset..offset + size)
                .ok_or_else(|| "malformed library name".to_owned())?;
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            let name = std::str::from_utf8(name).map_err(|_| "library name is not UTF-8")?;
            if !name.starts_with('/') {
                return Err(format!(
                    "the library {name} is named relative to the loader, which the sandbox cannot follow"
                ));
            }
            libraries.push(PathBuf::from(name));
        }
        offset += size;
    }
    Ok(libraries)
}

/// The image for this machine's architecture: the whole file, or its slice of a universal file.
fn slice(bytes: &[u8]) -> Result<&[u8], String> {
    let be32 = |offset: usize| -> Result<u32, String> {
        bytes
            .get(offset..offset + 4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .ok_or_else(|| "truncated universal header".to_owned())
    };
    let be64 = |offset: usize| -> Result<u64, String> {
        bytes
            .get(offset..offset + 8)
            .map(|word| u64::from_be_bytes(word.try_into().unwrap()))
            .ok_or_else(|| "truncated universal header".to_owned())
    };
    let wide = match be32(0)? {
        FAT_MAGIC => false,
        FAT_MAGIC_64 => true,
        _ => return Ok(bytes),
    };
    let entry = if wide { 32 } else { 20 };
    for index in 0..be32(4)? as usize {
        let at = 8 + index * entry;
        if be32(at)? != CPU_TYPE {
            continue;
        }
        let (start, size) = if wide {
            (be64(at + 8)?, be64(at + 16)?)
        } else {
            (u64::from(be32(at + 8)?), u64::from(be32(at + 12)?))
        };
        let start = usize::try_from(start).map_err(|error| error.to_string())?;
        let end = start
            .checked_add(usize::try_from(size).map_err(|error| error.to_string())?)
            .ok_or_else(|| "malformed universal slice".to_owned())?;
        return bytes
            .get(start..end)
            .ok_or_else(|| "truncated universal slice".to_owned());
    }
    Err("no slice for this machine's architecture".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dylib_command(command: u32, name: &str) -> Vec<u8> {
        let mut name = name.as_bytes().to_vec();
        name.push(0);
        while !(24 + name.len()).is_multiple_of(8) {
            name.push(0);
        }
        let mut bytes = Vec::new();
        for word in [command, (24 + name.len()) as u32, 24, 0, 0, 0] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend(name);
        bytes
    }

    fn image(commands: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = commands.concat();
        let mut bytes = Vec::new();
        for word in [
            MH_MAGIC_64,
            CPU_TYPE,
            0,
            2,
            commands.len() as u32,
            body.len() as u32,
            0,
            0,
        ] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend(body);
        bytes
    }

    // Given: a thin image naming a strong, a weak and a re-exported library, and one other load
    // command / When: read / Then: the three library paths come back in order and nothing else.
    #[test]
    fn the_dylib_load_commands_name_the_libraries() {
        let other = {
            let mut bytes = Vec::new();
            bytes.extend(0x19u32.to_le_bytes());
            bytes.extend(16u32.to_le_bytes());
            bytes.extend([0; 8]);
            bytes
        };
        let bytes = image(&[
            dylib_command(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"),
            other,
            dylib_command(LC_LOAD_WEAK_DYLIB, "/nix/store/x/lib/a.dylib"),
            dylib_command(LC_REEXPORT_DYLIB, "/usr/lib/libc++.1.dylib"),
        ]);
        assert_eq!(
            linked(&bytes).unwrap(),
            [
                "/usr/lib/libSystem.B.dylib",
                "/nix/store/x/lib/a.dylib",
                "/usr/lib/libc++.1.dylib"
            ]
            .map(PathBuf::from)
        );
    }

    // Given: an image naming a library through `@rpath` / When: read / Then: it is refused rather
    // than guessed.
    #[test]
    fn a_library_named_relative_to_the_loader_is_refused() {
        let bytes = image(&[dylib_command(LC_LOAD_DYLIB, "@rpath/libfoo.dylib")]);
        assert!(
            linked(&bytes)
                .unwrap_err()
                .contains("relative to the loader")
        );
    }

    // Given: a universal file with a foreign slice first and this machine's slice second / When:
    // read / Then: the libraries of this machine's slice come back.
    #[test]
    fn a_universal_file_is_read_through_this_machines_slice() {
        let foreign = image(&[dylib_command(LC_LOAD_DYLIB, "/foreign.dylib")]);
        let native = image(&[dylib_command(LC_LOAD_DYLIB, "/native.dylib")]);
        let header = 8 + 2 * 20;
        let mut bytes = Vec::new();
        for word in [FAT_MAGIC, 2] {
            bytes.extend(word.to_be_bytes());
        }
        let foreign_at = header as u32;
        let native_at = foreign_at + foreign.len() as u32;
        for (cpu, at, size) in [
            (CPU_TYPE ^ 0x1, foreign_at, foreign.len() as u32),
            (CPU_TYPE, native_at, native.len() as u32),
        ] {
            for word in [cpu, 0, at, size, 0] {
                bytes.extend(word.to_be_bytes());
            }
        }
        bytes.extend(foreign);
        bytes.extend(native);
        assert_eq!(linked(&bytes).unwrap(), [PathBuf::from("/native.dylib")]);
    }

    // Given: a truncated image / When: read / Then: it is an error, not a panic.
    #[test]
    fn a_truncated_image_is_an_error() {
        let bytes = image(&[dylib_command(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib")]);
        assert!(linked(&bytes[..40]).is_err());
    }
}
