//! Keep the index in the read-only snapshot. Git reads and validates the
//! actual data. This admission check limits it to self-contained layouts
//! whose path and extension semantics the isolated invocation preserves.
use std::io;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "isolated Git needs a self-contained, non-sparse v2 or v3 index",
    )
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    let (head, tail) = data.split_at_checked(len).ok_or_else(unsupported)?;
    *data = tail;
    Ok(head)
}

fn word(data: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_be_bytes(take(data, 4)?.try_into().unwrap()))
}

pub(super) fn check(input: &[u8]) -> io::Result<()> {
    // SHA-1 index trailer. A different repository format is unsupported.
    let mut data = input
        .get(..input.len().checked_sub(20).ok_or_else(unsupported)?)
        .ok_or_else(unsupported)?;
    if take(&mut data, 4)? != b"DIRC" {
        return Err(unsupported());
    }
    let version = word(&mut data)?;
    if !matches!(version, 2 | 3) {
        return Err(unsupported());
    }
    let entries = word(&mut data)?;
    for _ in 0..entries {
        // Stat data, object id and flags. Reject gitlinks, sparse
        // directories and symlinks rather than inspecting another tree.
        let header = take(&mut data, 62)?;
        let mode = u32::from_be_bytes(header[24..28].try_into().unwrap());
        if !matches!(mode, 0o100644 | 0o100755) {
            return Err(unsupported());
        }
        let flags = u16::from_be_bytes([header[60], header[61]]);
        let mut prefix = 62;
        if flags & 0x4000 != 0 {
            // Of the v3 extended bits only intent-to-add is permitted.
            if version != 3 || take(&mut data, 2)? != [0x20, 0] {
                return Err(unsupported());
            }
            prefix += 2;
        }
        let len = data
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(unsupported)?;
        if len.min(0xfff) != usize::from(flags & 0xfff) {
            return Err(unsupported());
        }
        let path = std::str::from_utf8(take(&mut data, len)?).map_err(|_| unsupported())?;
        if path.split('/').any(|part| {
            crate::relative::check_name(part).is_err()
                || matches!(part, "." | "..")
                || part.eq_ignore_ascii_case(".git")
                || part.contains(['\\', ':'])
                || part.ends_with(['.', ' '])
        }) {
            return Err(unsupported());
        }
        // The NUL terminator is part of the 1–8 bytes of padding.
        if take(&mut data, 8 - ((prefix + len) % 8))?
            .iter()
            .any(|byte| *byte != 0)
        {
            return Err(unsupported());
        }
    }
    while !data.is_empty() {
        // Cache tree, resolve undo and index read optimizations only.
        // In particular no split index, sparse index or fsmonitor state.
        if !matches!(take(&mut data, 4)?, b"TREE" | b"REUC" | b"EOIE" | b"IEOT") {
            return Err(unsupported());
        }
        let size = word(&mut data)?;
        take(&mut data, size as usize)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str, mode: u32, extension: &[u8]) -> Vec<u8> {
        let mut data = b"DIRC\0\0\0\x02\0\0\0\x01".to_vec();
        let start = data.len();
        let mut header = [0; 62];
        header[24..28].copy_from_slice(&mode.to_be_bytes());
        header[60..].copy_from_slice(&(name.len() as u16).to_be_bytes());
        data.extend(header);
        data.extend(name.as_bytes());
        data.resize(data.len() + 8 - (data.len() - start) % 8, 0);
        data.extend(extension);
        data.extend([0; 20]);
        data
    }

    #[test]
    fn refuses_unsupported_or_truncated_index_metadata() {
        let mut valid = fixture("子/例.txt", 0o100644, b"TREE\0\0\0\x01a");
        check(&valid).unwrap();
        assert!(check(&valid[..valid.len() - 1]).is_err());
        for version in [0, 1, 4, 5] {
            valid[7] = version;
            assert!(check(&valid).is_err());
        }
        for name in [
            "",
            "../outside",
            "C:/outside",
            "file:stream",
            ".GIT/config",
            "a\\b",
            "a./b",
            "sub/AUX.txt",
            "COM1",
        ] {
            assert!(check(&fixture(name, 0o100644, b"")).is_err(), "{name}");
        }
        for mode in [0o160000, 0o120000, 0o040000] {
            assert!(check(&fixture("a", mode, b"")).is_err());
        }
        for ext in [b"link", b"sdir", b"FSMN", b"UNTR", b"abcd"] {
            assert!(check(&fixture("a", 0o100755, &[&ext[..], &[0; 4]].concat())).is_err());
        }
    }
}
