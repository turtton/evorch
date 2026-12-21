//! Distinguish opening a path from resolving its final name. Use the same
//! flags as std::fs::canonicalize, and report no host path or handle value.
use super::*;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_OPENED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    VOLUME_NAME_NT,
};

fn query(file: &File, flags: u32) -> io::Result<()> {
    let mut buffer = vec![0u16; 32768];
    // SAFETY: The handle stays open for the entire call, and the writable
    // buffer holds the supplied number of UTF-16 code units.
    let size = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            flags,
        )
    };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize >= buffer.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

// A zero-capability LPAC can read a file and resolve its NT name while
// Windows denies translation to a DOS volume. Only that specific failure
// is accepted. The host must resolve the exact same names successfully.
pub(in crate::appcontainer) fn probe(name: &str, path: &Path) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    let file = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap();
    query(&file, VOLUME_NAME_NT).unwrap();
    println!("formatter-{name}-nt=ok");
    let dos = query(&file, VOLUME_NAME_DOS);
    let opened = query(&file, VOLUME_NAME_DOS | FILE_NAME_OPENED);
    let resolved = path.canonicalize();
    if let Err(error) = dos {
        for failure in [error, opened.unwrap_err(), resolved.unwrap_err()] {
            assert_eq!(
                failure.raw_os_error(),
                Some(ERROR_ACCESS_DENIED as i32),
                "{name}"
            );
        }
        println!("formatter-{name}-dos=access-denied");
        None
    } else {
        opened.unwrap();
        Some(resolved.unwrap())
    }
}

pub(in crate::appcontainer) fn file_id(path: &Path) -> String {
    let (volume, index) = crate::identity(&File::open(path).unwrap()).unwrap();
    format!("{volume}-{index}")
}

pub(super) fn inputs<'a>(mut args: impl Iterator<Item = &'a str>, temp: &Path) {
    let scratch = temp.join("control");
    fs::write(&scratch, "scratch").unwrap();
    for (name, path) in [("cwd", Path::new(".")), ("scratch", scratch.as_path())] {
        let _ = probe(name, path);
    }
    fs::remove_file(scratch).unwrap();
    for name in ["config", "input"] {
        let path = Path::new(args.next().unwrap());
        let expected = args.next().unwrap();
        let resolved = probe(name, path);
        assert!(path.try_exists().unwrap());
        assert!(path.metadata().unwrap().is_file());
        let bytes = fs::read(path).unwrap();
        assert!(file_id(path) == expected, "different staged {name} file");
        if let Some(path) = resolved {
            assert!(file_id(&path) == expected, "different resolved {name} file");
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        assert!(File::options().write(true).open(path).is_err());
        println!("formatter-{name}-read=ok");
    }
}
