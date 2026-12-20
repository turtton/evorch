//! Environment names follow the platform's rules. Values, paths and
//! ordinary command arguments never use this comparison.
use std::ffi::OsStr;

pub fn key_eq(name: &str, other: &str) -> bool {
    #[cfg(windows)]
    {
        matches_windows(OsStr::new(name), other, false)
    }
    #[cfg(not(windows))]
    {
        name == other
    }
}

pub fn key_starts_with(name: &OsStr, prefix: &str) -> bool {
    #[cfg(windows)]
    {
        matches_windows(name, prefix, true)
    }
    #[cfg(not(windows))]
    {
        name.as_encoded_bytes().starts_with(prefix.as_bytes())
    }
}

#[cfg(windows)]
fn matches_windows(name: &OsStr, other: &str, prefix: bool) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let bytes = name.as_encoded_bytes();
    if bytes.is_ascii() && other.is_ascii() {
        return if prefix {
            bytes
                .get(..other.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(other.as_bytes()))
        } else {
            bytes.eq_ignore_ascii_case(other.as_bytes())
        };
    }
    let right: Vec<_> = other.encode_utf16().collect();
    let n = right.len();
    let left: Vec<_> = name
        .encode_wide()
        .take(if prefix { n } else { n + 1 })
        .collect();
    if left.len() != n {
        return false;
    }
    if n == 0 {
        return true;
    }
    let Ok(length) = i32::try_from(n) else {
        return false;
    };
    // SAFETY: both UTF-16 buffers are live and have the stated length.
    unsafe { CompareStringOrdinal(left.as_ptr(), length, right.as_ptr(), length, 1) == CSTR_EQUAL }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_names_have_platform_specific_case_rules() {
        assert_eq!(key_eq("Path", "PATH"), cfg!(windows));
        assert_eq!(key_eq("開発É", "開発é"), cfg!(windows));
        assert!(key_eq("開発", "開発"));
        assert!(!key_eq("開発", "開発者"));
        assert!(key_starts_with(OsStr::new("GIT_名前"), "GIT_"));
        assert_eq!(
            key_starts_with(OsStr::new("gIt_名前"), "GIT_"),
            cfg!(windows)
        );
        assert!(!key_starts_with(OsStr::new("GITHUB_TOKEN"), "GIT_"));
        #[cfg(windows)]
        let suffix = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xd800])
        };
        #[cfg(unix)]
        let suffix = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xff])
        };
        let mut key = std::ffi::OsString::from("GIT_");
        key.push(suffix);
        assert!(key_starts_with(&key, "GIT_"));
    }

    #[test]
    fn merged_path_matches_the_final_child_override() {
        let env = super::super::merge_environment(vec![
            ("PATH".into(), "first".into()),
            ("Path".into(), "second".into()),
            ("path".into(), "last".into()),
        ]);
        let values: Vec<_> = env
            .iter()
            .filter(|(name, _)| key_eq(name, "PATH"))
            .map(|(_, v)| v.as_str())
            .collect();
        if cfg!(windows) {
            assert_eq!(values, ["last"]);
        } else {
            assert_eq!(values, ["first"]);
            assert!(env.contains(&("Path".into(), "second".into())));
            assert!(env.contains(&("path".into(), "last".into())));
        }
    }
}
