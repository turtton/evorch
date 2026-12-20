//! A SQLite VFS for reading a WAL database that another process may be writing,
//! without ever changing a file.
//!
//! `mode=ro` alone is not enough: for a WAL database SQLite still opens the
//! `-wal` with `O_CREAT` (and the `-shm` with `O_RDWR|O_CREAT` unless
//! `readonly_shm=1`), so a reader that arrives after the writer closed would
//! leave empty side files behind that the next writer then trusts. This VFS is
//! the bundled default VFS with one change: the main database, the journal and
//! the WAL are opened read-only and never created, and a WAL or journal whose mode differs from
//! the database's is not opened (SQLite would `fchmod` it if it were empty by then). The `-shm` is not opened
//! through the VFS; `readonly_shm=1` makes SQLite open it `O_RDONLY`.
//!
//! Windows additionally pins the files against deletion (see `pin_live_files`).
//! What a connection opened this way may do to the files: take SQLite
//! read locks. Nothing is created, written, truncated, renamed or deleted. If
//! the side files are gone when it opens, the open fails (`CANTOPEN`) instead
//! of creating them. Scope: this holds while the files are written the way the runner writes them
//! (appends and checkpoints, side files made with the database's mode); a mode changed from outside,
//! or a side file deleted and recreated at the instant of the open, is not covered.

use std::ffi::{CStr, c_char, c_int};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

use rusqlite::ffi;

/// The name the VFS is registered under.
pub(crate) const VFS_NAME: &str = "evorch-readonly-wal";
const VFS_NAME_C: &CStr = c"evorch-readonly-wal";

/// The default VFS the shim forwards to.
static BASE: AtomicPtr<ffi::sqlite3_vfs> = AtomicPtr::new(ptr::null_mut());
static REGISTERED: OnceLock<Result<(), c_int>> = OnceLock::new();

/// Register the VFS once. The error is SQLite's result code.
pub(crate) fn register() -> Result<(), c_int> {
    *REGISTERED.get_or_init(|| {
        // SAFETY: `sqlite3_vfs_find(NULL)` returns the default VFS, which lives as long as the
        // process; the copy is leaked on purpose because SQLite keeps the pointer it is given
        // for the rest of the process. The copy keeps `pAppData` and every method of the base,
        // which the base methods read through the VFS pointer they are called with; only
        // `xOpen` (and `xDelete`) differ, and `xOpen` calls the base with the base's own pointer.
        unsafe {
            let base = ffi::sqlite3_vfs_find(ptr::null());
            if base.is_null() {
                return Err(ffi::SQLITE_ERROR);
            }
            let mut shim = *base;
            shim.zName = VFS_NAME_C.as_ptr();
            shim.pNext = ptr::null_mut();
            shim.xOpen = Some(open);
            shim.xDelete = Some(delete);
            BASE.store(base, Ordering::Release);
            let shim = Box::leak(Box::new(shim));
            match ffi::sqlite3_vfs_register(shim, 0) {
                ffi::SQLITE_OK => Ok(()),
                code => Err(code),
            }
        }
    })
}

/// Whether opening `side` (a `-wal`, `-journal` or `-shm` of `db`) cannot change its mode.
///
/// SQLite's `robust_open` does `fchmod` an *empty* side file whose mode differs from the
/// database's, even when it is opened read-only, and a writer can empty a WAL (checkpoint) at any
/// moment, so the length is not looked at: a side file that is there must have the database's mode.
/// A side file that is not there is safe (the open fails or does not need it); a mode that cannot
/// be read, or a database that cannot be examined, is not "the same".
#[cfg(unix)]
pub(crate) fn side_mode_is_safe(side: &Path, db: &Path) -> bool {
    let Ok(db) = std::fs::metadata(db) else {
        return false;
    };
    match std::fs::metadata(side) {
        Ok(side) => side.mode() & 0o777 == db.mode() & 0o777,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Open read-only whatever SQLite would open for writing, and never create a file.
unsafe extern "C" fn open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: `BASE` is set before the shim is registered, so a call through the shim sees it.
    let Some(base_open) = (unsafe { base.as_ref() }).and_then(|base| base.xOpen) else {
        return ffi::SQLITE_CANTOPEN;
    };
    #[cfg(unix)]
    if flags & (ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL) != 0
        && !name.is_null()
        // SAFETY: SQLite passes a NUL-terminated path for a WAL or a journal.
        && let Ok(side) = unsafe { CStr::from_ptr(name) }.to_str()
        && let Some((db, _)) = side.rsplit_once('-')
        && !side_mode_is_safe(Path::new(side), Path::new(db))
    {
        return ffi::SQLITE_CANTOPEN;
    }
    let persistent = ffi::SQLITE_OPEN_MAIN_DB
        | ffi::SQLITE_OPEN_MAIN_JOURNAL
        | ffi::SQLITE_OPEN_WAL
        | ffi::SQLITE_OPEN_SUPER_JOURNAL;
    let flags = if flags & persistent != 0 {
        (flags
            & !(ffi::SQLITE_OPEN_READWRITE
                | ffi::SQLITE_OPEN_CREATE
                | ffi::SQLITE_OPEN_EXCLUSIVE
                | ffi::SQLITE_OPEN_DELETEONCLOSE))
            | ffi::SQLITE_OPEN_READONLY
    } else {
        flags
    };
    // SAFETY: the arguments are the ones SQLite passed, with the base's own VFS pointer.
    unsafe { base_open(base, name, file, flags, out_flags) }
}

/// A reader deletes nothing; a request to is refused, not forwarded.
unsafe extern "C" fn delete(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

/// The bundled Windows VFS uses OPEN_ALWAYS for -shm even with readonly_shm=1.
/// Open all three existing files without FILE_SHARE_DELETE and keep them and
/// every parent pinned through sqlite3_close. Refuse links and alternate streams.
#[cfg(windows)]
pub(crate) fn pin_live_files(path: &Path) -> std::io::Result<Vec<std::fs::File>> {
    use windows_security::relative;
    let mut pins = relative::pin_parents(path)?;
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let parent = pins.last().ok_or_else(invalid)?;
    let base = path.file_name().ok_or_else(invalid)?;
    let open = |suffix: &str| {
        let mut name = base.to_owned();
        name.push(suffix);
        relative::open_file(parent, Path::new(&name))
    };
    let files = [open("")?, open("-wal")?, open("-shm")?];
    pins.extend(files);
    Ok(pins)
}
