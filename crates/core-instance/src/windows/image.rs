//! Pin and hash the running image. The pathname returned by current_exe is
//! only a candidate: it can name a replacement after a directory rename.
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::File,
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::null,
    sync::OnceLock,
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
        },
    },
};

/// The image is immutable for this process lifetime. Warm this on the entry
/// thread so neither the cold activation nor the exit owner has to do file I/O.
pub fn running_build_identity() -> io::Result<String> {
    static BUILD: OnceLock<String> = OnceLock::new();
    if let Some(identity) = BUILD.get() {
        return Ok(identity.clone());
    }
    let identity = verify_and_hash(&std::env::current_exe()?)?;
    Ok(BUILD.get_or_init(|| identity).clone())
}

fn verify_and_hash(path: &Path) -> io::Result<String> {
    hash_image(&open_mapped(path)?, &mut || Ok(()))
}

pub(crate) fn hash_image(
    mut file: &File,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut block = vec![0u8; 128 * 1024];
    loop {
        check()?;
        let read = file.read(&mut block)?;
        if read == 0 {
            break;
        }
        hash.update(&block[..read]);
    }
    check()?;
    Ok(format!("sha256:{:x}", hash.finalize()))
}

fn open_mapped(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // Compare the executable section with a data section of this exact
    // handle. Never use a path comparison or a digest supplied by a caller.
    type CompareMappings = unsafe extern "system" fn(*const c_void, *const c_void) -> i32;
    let name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: the main image and ntdll are loaded until process exit. The
    // function is resolved with its NTAPI signature. Both views are live
    // throughout the call and the data view is unmapped exactly once.
    unsafe {
        let image = GetModuleHandleW(null());
        let ntdll = GetModuleHandleW(name.as_ptr());
        if image.is_null() || ntdll.is_null() {
            return Err(io::Error::last_os_error());
        }
        let symbol = GetProcAddress(ntdll, c"NtAreMappedFilesTheSame".as_ptr().cast())
            .ok_or_else(io::Error::last_os_error)?;
        let compare: CompareMappings = std::mem::transmute(symbol);
        let mapping = CreateFileMappingW(file.as_raw_handle(), null(), PAGE_READONLY, 0, 0, null());
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 1);
        let mapped = !view.Value.is_null();
        let matches = mapped && compare(image, view.Value) == 0;
        if mapped {
            UnmapViewOfFile(view);
        }
        CloseHandle(mapping);
        if !matches {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot confirm the running Windows image",
            ));
        }
    }
    Ok(file)
}

/// Retain the exact mapped image and every parent through process creation.
/// Checking the path alone leaves a gap before CreateProcess resolves it.
pub fn pin_running_image(path: &Path) -> io::Result<Vec<File>> {
    let mut pins = windows_security::relative::pin_parents(path)?;
    pins.push(open_mapped(path)?);
    windows_security::validate_executable(path)?;
    Ok(pins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConfigIdentity, Instance, LaunchGuard};
    use std::{fs, sync::Arc};

    #[test]
    fn a_copy_is_not_the_mapped_image_and_a_cold_proof_retains_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let copy = tmp.path().join("copy.exe");
        fs::copy(&exe, &copy).unwrap();
        assert!(verify_and_hash(&copy).is_err());
        let build = format!("sha256:{:x}", Sha256::digest(fs::read(&exe).unwrap()));
        assert_eq!(running_build_identity().unwrap(), build);

        let config = ConfigIdentity::new(&tmp.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let instance = Arc::new(Instance::acquire_default(&launch).unwrap());
        assert!(instance.cold_boot_proof(0).is_err());
        let proof = instance.cold_boot_proof(3).unwrap();
        assert_eq!(proof.epoch(), 3);
        assert_eq!(proof.build(), build);
        assert_eq!(proof.config_identity(), config.identity());
        assert!(instance.cold_boot_proof(4).is_err());
        drop(instance);
        assert!(!launch.lifetime_available().unwrap());
        drop(proof);
        assert!(launch.lifetime_available().unwrap());
    }
}
