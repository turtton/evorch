//! Distinguish opening a path from resolving its final name. Use the same
//! flags as std::fs::canonicalize, and report no host path or handle value.
use super::*;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_OPENED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    VOLUME_NAME_NT,
};

fn report<T>(name: &str, op: &str, result: io::Result<T>) -> Option<T> {
    let status = match &result {
        Ok(_) => "ok".to_owned(),
        Err(error) => format!("{:?}", error.raw_os_error()),
    };
    println!("formatter-{name}-{op}={status}");
    result.ok()
}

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

pub(in crate::appcontainer) fn probe(name: &str, path: &Path) {
    let opened = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path);
    if let Some(file) = report(name, "open", opened) {
        for (op, flags) in [
            ("dos", VOLUME_NAME_DOS),
            ("opened", VOLUME_NAME_DOS | FILE_NAME_OPENED),
            ("nt", VOLUME_NAME_NT),
        ] {
            report(name, op, query(&file, flags));
        }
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
        probe(name, path);
        report(name, "canonical", path.canonicalize());
    }
    fs::remove_file(scratch).unwrap();
    for name in ["config", "input"] {
        let path = Path::new(args.next().unwrap());
        let expected = args.next().unwrap();
        probe(name, path);
        report(
            name,
            "exists",
            path.try_exists().and_then(|found| {
                found
                    .then_some(())
                    .ok_or_else(|| io::ErrorKind::NotFound.into())
            }),
        );
        report(name, "metadata", path.metadata());
        let resolved = report(name, "canonical", path.canonicalize());
        report(name, "read", fs::read(path));
        assert!(file_id(path) == expected, "different staged {name} file");
        if let Some(resolved) = resolved {
            report(name, "read-canonical", fs::read(resolved));
        }
        assert!(File::options().write(true).open(path).is_err());
    }
}
