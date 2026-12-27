//! The identity of the running image and of a restart target, as Mach-O files (ADR 0054 D1,
//! "Build identity"; owner decision 6).
//!
//! Linux hashes `/proc/self/exe`, which names the running image even after its path was
//! replaced. macOS has no such handle, so [`PinnedImage::at_entry`] opens the executable's path
//! at process entry, requires it to be the very vnode the kernel mapped as the main image, and
//! keeps that descriptor for the process lifetime: later reads go through it, not through the
//! path. The running image may be any Mach-O that runs (thin or universal); only a restart or
//! Update **target** must be a thin arm64 Mach-O ([`target_identity`]).
use super::cvt;
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, OsStr},
    fs::File,
    io::{self, Read},
    mem,
    os::unix::{ffi::OsStrExt, fs::FileExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_MAGIC: u32 = 0xfeed_face;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
/// `CPU_TYPE_ARM64` of `<mach/machine.h>` (`CPU_TYPE_ARM | CPU_ARCH_ABI64`).
const CPU_TYPE_ARM64: i32 = 0x0100_000c;
/// `PROC_PIDREGIONPATHINFO` of `<sys/proc_info.h>`; not in the `libc` crate.
const PROC_PIDREGIONPATHINFO: libc::c_int = 8;

unsafe extern "C" {
    // `<mach-o/dyld.h>`. Declared here because the `libc` binding is deprecated.
    fn _dyld_get_image_header(image_index: u32) -> *const libc::c_void;
}

/// `struct proc_regionwithpathinfo` of `<sys/proc_info.h>`: a 96-byte `proc_regioninfo` (only its
/// size matters here) followed by the mapped vnode and its path. 1272 bytes on arm64.
#[repr(C)]
struct RegionWithPath {
    region: [u64; 12],
    vnode: libc::vnode_info_path,
}

/// The kind of a Mach-O file, from its first eight bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachO {
    /// A single-architecture 64-bit image of this CPU type.
    Thin { cpu: i32 },
    /// A universal ("fat") file holding several architectures.
    Universal,
}

/// Classifies `header`, the first eight bytes of a file.
///
/// # Errors
/// Not a 64-bit or universal Mach-O (a 32-bit Mach-O, an ELF, a script).
pub fn classify(header: [u8; 8]) -> io::Result<MachO> {
    let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if magic == MH_MAGIC_64 {
        let cpu = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        return Ok(MachO::Thin { cpu });
    }
    // The universal header is big-endian.
    let big = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if big == FAT_MAGIC || big == FAT_MAGIC_64 {
        return Ok(MachO::Universal);
    }
    let what = if magic == MH_MAGIC {
        "a 32-bit Mach-O"
    } else {
        "not a Mach-O executable"
    };
    Err(io::Error::new(io::ErrorKind::InvalidData, what))
}

fn header_of(file: &File) -> io::Result<[u8; 8]> {
    let mut header = [0; 8];
    file.read_exact_at(&mut header, 0)?;
    Ok(header)
}

/// `sha256:<hex>` of the whole file read through `file` from offset 0, the same form as the
/// Linux ELF identity.
fn digest(file: &File) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    let mut offset = 0_u64;
    loop {
        let n = file.read_at(&mut buffer, offset)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        offset += n as u64;
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}

/// The identity of any Mach-O image that can run here, thin or universal.
///
/// # Errors
/// Not a 64-bit or universal Mach-O, or the file cannot be read.
pub fn image_identity(file: &File) -> io::Result<String> {
    classify(header_of(file)?)?;
    digest(file)
}

/// The identity of a restart or Update target: only a thin arm64 Mach-O is accepted (ADR 0054
/// owner decision 6); a universal file or another architecture is refused.
///
/// # Errors
/// The file is not a thin arm64 Mach-O, or it cannot be read.
pub fn target_identity(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    match classify(header)? {
        MachO::Thin {
            cpu: CPU_TYPE_ARM64,
        } => digest(&file),
        MachO::Thin { .. } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a restart target must be an arm64 Mach-O",
        )),
        MachO::Universal => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a restart target must be a thin Mach-O, not a universal one",
        )),
    }
}

/// The path of this process's executable (`proc_pidpath`).
///
/// # Errors
/// The kernel did not answer.
pub fn own_path() -> io::Result<PathBuf> {
    process_path(std::process::id())
}

/// The path of the executable a process of this user was started from (`proc_pidpath`).
///
/// # Errors
/// The process is gone or the kernel did not answer.
pub fn process_path(pid: u32) -> io::Result<PathBuf> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| io::Error::other("pid out of range"))?;
    let mut buffer = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the kernel writes at most `buffer.len()` bytes and NUL-terminates them.
    let length =
        cvt(unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) })?;
    if length <= 0 {
        return Err(io::Error::last_os_error());
    }
    let path = CStr::from_bytes_until_nul(&buffer)
        .map_err(|_| io::Error::other("unterminated executable path"))?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

/// The device and inode of the vnode the kernel mapped as this process's main image.
fn mapped_main_image() -> io::Result<(u64, u64)> {
    // SAFETY: image 0 is the main executable; dyld keeps its header mapped for the process life.
    let header = unsafe { _dyld_get_image_header(0) };
    if header.is_null() {
        return Err(io::Error::other("dyld has no main image"));
    }
    let size = mem::size_of::<RegionWithPath>() as libc::c_int;
    // SAFETY: a zeroed region record is a valid output buffer of `size` bytes.
    let mut region: RegionWithPath = unsafe { mem::zeroed() };
    // SAFETY: writes at most `size` bytes into `region`.
    let read = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDREGIONPATHINFO,
            header as u64,
            (&raw mut region).cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    let stat = &region.vnode.vip_vi.vi_stat;
    Ok((u64::from(stat.vst_dev), stat.vst_ino))
}

/// The running image, pinned at process entry.
#[derive(Debug)]
pub struct PinnedImage {
    path: PathBuf,
    file: File,
    device: u64,
    inode: u64,
    identity: String,
}

impl PinnedImage {
    /// Pins the running image. Call at process entry, before anything could replace the path.
    ///
    /// # Errors
    /// The executable's path no longer names the mapped image, or the image cannot be read.
    pub fn at_entry() -> io::Result<Self> {
        let path = own_path()?;
        // std opens with O_CLOEXEC: the descriptor never leaks into a child or a successor.
        let file = File::open(&path)?;
        let meta = file.metadata()?;
        let (device, inode) = mapped_main_image()?;
        if meta.dev() != device || meta.ino() != inode {
            return Err(changed());
        }
        let identity = image_identity(&file)?;
        Ok(Self {
            path,
            file,
            device,
            inode,
            identity,
        })
    }

    /// The path the image was started from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identity of the running image, `sha256:<hex>`.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Hashes the running image again through the pinned descriptor, not through the path.
    ///
    /// # Errors
    /// The image cannot be read.
    pub fn rehash(&self) -> io::Result<String> {
        image_identity(&self.file)
    }

    /// Whether `path` still names the running image: the same device, inode and identity. A
    /// path replaced after start names a different file and is refused.
    ///
    /// # Errors
    /// `path` names another file, or it cannot be read.
    pub fn revalidate(&self, path: &Path) -> io::Result<()> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if meta.dev() != self.device
            || meta.ino() != self.inode
            || image_identity(&file)? != self.identity
        {
            return Err(changed());
        }
        Ok(())
    }
}

static RUNNING: std::sync::OnceLock<PinnedImage> = std::sync::OnceLock::new();

/// The running image of this process, pinned by the first call. The core's entry calls it while
/// the process is still single-threaded, before anything could replace the path; every later call
/// (the cold boot proof, the clean seal's build identity) returns that same pin.
///
/// # Errors
/// The first pin failed (see [`PinnedImage::at_entry`]); a later call tries again.
pub fn running() -> io::Result<&'static PinnedImage> {
    if let Some(pinned) = RUNNING.get() {
        return Ok(pinned);
    }
    let pinned = PinnedImage::at_entry()?;
    Ok(RUNNING.get_or_init(|| pinned))
}

fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the running image changed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_region_record_has_the_kernel_layout() {
        // `sizeof(struct proc_regionwithpathinfo)` on arm64 macOS: the kernel answers only a
        // buffer of exactly this size with the whole record.
        assert_eq!(mem::size_of::<RegionWithPath>(), 1272);
    }

    #[test]
    fn mach_o_headers_are_classified() {
        let thin = |cpu: i32| {
            let mut h = [0; 8];
            h[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
            h[4..].copy_from_slice(&cpu.to_le_bytes());
            h
        };
        assert_eq!(
            classify(thin(CPU_TYPE_ARM64)).unwrap(),
            MachO::Thin {
                cpu: CPU_TYPE_ARM64
            }
        );
        let mut fat = [0; 8];
        fat[..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
        assert_eq!(classify(fat).unwrap(), MachO::Universal);
        assert!(classify(*b"\x7fELF\x02\x01\x01\x00").is_err());
        let mut old = [0; 8];
        old[..4].copy_from_slice(&MH_MAGIC.to_le_bytes());
        assert!(classify(old).is_err());
    }

    #[test]
    fn a_target_must_be_a_thin_arm64_mach_o() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, header: [u8; 8]| {
            let path = dir.path().join(name);
            let mut bytes = header.to_vec();
            bytes.extend_from_slice(&[0; 64]);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let mut arm = [0; 8];
        arm[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        arm[4..].copy_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        assert!(
            target_identity(&write("arm64", arm))
                .unwrap()
                .starts_with("sha256:")
        );
        let mut x86 = arm;
        x86[4..].copy_from_slice(&0x0100_0007_i32.to_le_bytes());
        assert!(target_identity(&write("x86_64", x86)).is_err());
        let mut fat = [0; 8];
        fat[..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
        let universal = write("universal", fat);
        assert!(target_identity(&universal).is_err());
        // A universal image still has an identity when it is the running one.
        assert!(image_identity(&File::open(&universal).unwrap()).is_ok());
        assert!(target_identity(&write("script", *b"#!/bin/s")).is_err());
    }

    #[test]
    fn the_running_test_binary_is_pinned_to_its_mapped_image() {
        let image = PinnedImage::at_entry().unwrap();
        assert_eq!(image.rehash().unwrap(), image.identity());
        image.revalidate(image.path()).unwrap();
    }
}
