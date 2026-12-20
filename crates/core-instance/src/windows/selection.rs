//! A fixed target is eligible only after measuring its build independently
//! of its self-description. Hold both names through the irreversible transfer.
use super::{Ticket, pin_running_image, running_build_identity, unsafe_path};
use crate::windows::image::hash_image;
use std::{
    fs::File,
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use windows_security::{identity, relative, startup::granted_access, validate_installation};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessImageFileMapping},
    Win32::{
        Storage::FileSystem::{
            FILE_EXECUTE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
        },
        System::Threading::{
            PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
    },
};

type Id = (u64, u64);
const LIMITED: u32 = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
const QUERY: u32 = PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE;

#[derive(PartialEq, Eq)]
struct Stamp {
    id: Id,
    length: u64,
    modified: SystemTime,
}

impl Stamp {
    fn read(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(unsafe_path());
        }
        Ok(Self {
            id: identity(file)?,
            length: meta.len(),
            modified: meta.modified()?,
        })
    }
}

struct Image {
    path: PathBuf,
    stamp: Stamp,
    file: File,
    _parents: Vec<File>,
}

impl Image {
    fn mapped(path: &Path) -> io::Result<Self> {
        let mut parents = pin_running_image(path)?;
        let file = parents.pop().ok_or_else(unsafe_path)?;
        Self::new(path, file, parents)
    }

    fn open(path: &Path) -> io::Result<Self> {
        let parents = relative::pin_parents(path)?;
        validate_installation(path)?;
        let file = File::options()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        Self::new(path, file, parents)
    }

    fn new(path: &Path, file: File, parents: Vec<File>) -> io::Result<Self> {
        if !relative::local_ntfs(path, parents.last().ok_or_else(unsafe_path)?)? {
            return Err(unsafe_path());
        }
        Ok(Self {
            path: path.to_owned(),
            stamp: Stamp::read(&file)?,
            file,
            _parents: parents,
        })
    }

    fn measure(
        &self,
        mapped: &Self,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<String> {
        validate_installation(&mapped.path)?;
        let build = hash_image(&self.file, check)?;
        if self.stamp != Stamp::read(&self.file)? {
            return Err(unsafe_path());
        }
        Ok(build)
    }
}

struct Selection {
    current: Image,
    alternate: Option<Image>,
    selected_build: String,
}

/// A probe may clone this authorization but cannot change the selected file.
#[derive(Clone)]
pub struct PinnedImage(Arc<Selection>);

impl PinnedImage {
    pub(super) fn current(path: &Path) -> io::Result<Self> {
        Ok(Self(Arc::new(Selection {
            current: Image::mapped(path)?,
            alternate: None,
            selected_build: running_build_identity()?,
        })))
    }

    /// Validate the original path before canonicalization can hide a junction.
    /// Hashing an alternate is blocking work for the probe owner.
    pub fn compatible(path: &Path) -> io::Result<Self> {
        Self::same_build(path, &mut || Ok(()))
    }

    pub fn same_build(path: &Path, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Self> {
        let image = Self::measure(path, check)?;
        if image.build() != running_build_identity()? {
            return Err(unsafe_path());
        }
        Ok(image)
    }

    /// Only for a named installation from trusted local settings. This is
    /// not a discovery API and must never receive a path from a client.
    pub fn configured(
        id: &str,
        path: &Path,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        if id == "current"
            || id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(unsafe_path());
        }
        Self::measure(path, check)
    }

    fn measure(path: &Path, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        let current = Image::mapped(&std::env::current_exe()?)?;
        let alternate = Image::open(path)?;
        if current.stamp.id == alternate.stamp.id {
            return Self::current(path);
        }
        let selected_build = alternate.measure(&current, check)?;
        Ok(Self(Arc::new(Selection {
            current,
            alternate: Some(alternate),
            selected_build,
        })))
    }

    pub fn build(&self) -> &str {
        &self.0.selected_build
    }

    fn selected(&self) -> &Image {
        self.0.alternate.as_ref().unwrap_or(&self.0.current)
    }

    pub fn path(&self) -> &Path {
        &self.selected().path
    }

    /// Re-open the name under the original pins. Never re-hash an arbitrary
    /// file on the finalization thread, or accept a replacement with equal bytes.
    pub fn revalidate(&self, path: &Path) -> io::Result<()> {
        let current = Image::mapped(&self.0.current.path)?;
        if current.stamp != self.0.current.stamp {
            return Err(unsafe_path());
        }
        let named = if self.0.alternate.is_some() {
            validate_installation(&current.path)?;
            Image::open(path)?
        } else {
            Image::mapped(path)?
        };
        if named.stamp != self.selected().stamp {
            return Err(unsafe_path());
        }
        Ok(())
    }

    pub(super) fn ids(&self) -> (Id, Id) {
        (self.0.current.stamp.id, self.selected().stamp.id)
    }

    pub(super) fn parent_rights(&self) -> u32 {
        if self.0.alternate.is_some() {
            QUERY
        } else {
            LIMITED
        }
    }
}

/// The successor independently validates both endpoints, including that the
/// inherited process actually maps the predecessor image named by Windows.
pub(super) fn verify_parent_images(
    parent: &OwnedHandle,
    path: &Path,
    ticket: &Ticket,
) -> io::Result<PinnedImage> {
    let access = granted_access(parent)?;
    let current = Image::mapped(&std::env::current_exe()?)?;
    if current.stamp.id != ticket.successor_image {
        return Err(unsafe_path());
    }
    if ticket.predecessor_image == ticket.successor_image {
        if access != LIMITED {
            return Err(unsafe_path());
        }
        let mapped = PinnedImage::current(path)?;
        if mapped.selected().stamp.id != ticket.predecessor_image {
            return Err(unsafe_path());
        }
        return Ok(mapped);
    }
    // PROCESS_QUERY_INFORMATION may imply the limited query right.
    if access & !PROCESS_QUERY_LIMITED_INFORMATION != QUERY {
        return Err(unsafe_path());
    }
    let predecessor = Image::open(path)?;
    if predecessor.stamp.id != ticket.predecessor_image {
        return Err(unsafe_path());
    }
    let mut raw = predecessor.file.as_raw_handle();
    // SAFETY: both handles remain live. The input buffer for this class is
    // exactly a file HANDLE. Require STATUS_SUCCESS, including on older OSes.
    let status = unsafe {
        NtQueryInformationProcess(
            parent.as_raw_handle(),
            ProcessImageFileMapping,
            (&raw mut raw).cast(),
            size_of_val(&raw) as u32,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(unsafe_path());
    }
    let selected_build = predecessor.measure(&current, &mut || {
        if ticket.record.boot_deadline.elapsed()?.as_secs() >= super::boot::BOOT_TIMEOUT_SECS {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    })?;
    Ok(PinnedImage(Arc::new(Selection {
        current,
        alternate: Some(predecessor),
        selected_build,
    })))
}
