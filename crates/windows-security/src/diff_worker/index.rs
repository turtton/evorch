//! Parse regular files with explicitly selected index stages. No repository bytes are
//! interpreted on Core's side of the process boundary.
use gix_hash::{Kind, ObjectId};
use std::{collections::HashMap, io};

pub(super) struct Entry {
    pub path: String,
    pub mode: u32,
    /// Raw worktree size at the last index refresh. Zero can mean unknown.
    pub stat_size: u32,
    pub id: ObjectId,
    pub stage: u8,
    pub skip_worktree: bool,
}

fn checksum(kind: Kind, data: &[u8]) -> io::Result<ObjectId> {
    let mut hash = gix_hash::hasher(kind);
    hash.update(data);
    hash.try_finalize().map_err(|_| unsupported())
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "isolated Git needs a self-contained, full v2, v3 or v4 index",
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

// Version four uses Git's OFS_DELTA integer encoding for the number
// of bytes to remove from the previous name. Bound the accumulator by
// the previous length before every shift, even on malformed inputs.
fn retained<'a>(data: &mut &[u8], previous: &'a str) -> io::Result<&'a [u8]> {
    let mut remove = 0;
    loop {
        let byte = take(data, 1)?[0];
        remove = (remove << 7) | usize::from(byte & 0x7f);
        let keep = previous.len().checked_sub(remove).ok_or_else(unsupported)?;
        if byte & 0x80 == 0 {
            return Ok(&previous.as_bytes()[..keep]);
        }
        remove += 1;
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Labels {
    #[default]
    Checkout,
    // The only mode where the leaf is always read by object ID.
    CommitFiles,
}

// Intern each component under its own parent. A directory has exactly
// one spelling and can never also be an ordinary file, including paths
// that no longer exist in the worktree or are outside the requested filter.
#[derive(Default)]
pub(super) struct Names<'a> {
    components: HashMap<(usize, String), Component<'a>>,
    labels: Labels,
}
struct Component<'a> {
    id: usize,
    spelling: &'a str,
    directory: bool,
    conflicted: bool,
}
impl<'a> Names<'a> {
    pub(super) fn new(labels: Labels) -> Self {
        Self {
            labels,
            ..Self::default()
        }
    }

    /// Compare only existing prefixes. The worktree can turn a file
    /// into a directory or remove it, but can't alias its spelling.
    pub(super) fn check_spelling(&self, path: &str) -> io::Result<()> {
        self.check_layout(path, None)
    }

    // A resolved entry can be replaced with a directory. For a conflict
    // this would need Git's separate directory/file conflict handling.
    pub(super) fn check_layout(&self, path: &str, directory: Option<bool>) -> io::Result<()> {
        let mut parent = 0;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let Some(component) = self.components.get(&(parent, part.to_uppercase())) else {
                break;
            };
            if component.spelling != part
                || (component.conflicted
                    && directory
                        .is_some_and(|dir| component.directory != (dir || parts.peek().is_some())))
            {
                return Err(unsupported());
            }
            parent = component.id;
        }
        Ok(())
    }
    pub(super) fn insert(&mut self, path: &'a str) -> io::Result<()> {
        self.record(path, false)
    }
    pub(super) fn record(&mut self, path: &'a str, conflicted: bool) -> io::Result<()> {
        let mut parent = 0;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let directory = parts.peek().is_some();
            if self.labels == Labels::CommitFiles && !directory {
                crate::relative::check_git_label(part)?;
            } else {
                crate::relative::check_name(part)?;
            }
            let folded = part.to_uppercase();
            if folded == ".GIT"
                || (folded == ".GITATTRIBUTES"
                    && (part != super::attributes::NAME || parts.peek().is_some()))
            {
                return Err(unsupported());
            }
            let id = self.components.len() + 1;
            let component = self
                .components
                .entry((parent, folded))
                .or_insert(Component {
                    id,
                    spelling: part,
                    directory,
                    conflicted: false,
                });
            component.conflicted |= conflicted;
            if component.id > 65_536
                || component.spelling != part
                || component.directory != directory
            {
                return Err(unsupported());
            }
            parent = component.id;
        }
        Ok(())
    }
}

#[cfg(test)]
fn entries(input: &[u8]) -> io::Result<Vec<Entry>> {
    parse(input, Kind::Sha1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Resolved,
    WithConflicts,
    Filtered { conflicts: bool },
    IndexOnly,
    SparseIndex,
}

// Unfiltered patches and replay require exactly one regular file per tracked path.
pub(super) fn parse(input: &[u8], kind: Kind) -> io::Result<Vec<Entry>> {
    decode(input, kind, Mode::Resolved)
}

pub(super) fn with_conflicts(input: &[u8], kind: Kind) -> io::Result<Vec<Entry>> {
    decode(input, kind, Mode::WithConflicts)
}

// Only after proving disjointness may a path comparison ignore a
// gitlink. This does not grant access to sparse or extended entries.
pub(super) fn filtered(input: &[u8], kind: Kind, conflicts: bool) -> io::Result<Vec<Entry>> {
    decode(input, kind, Mode::Filtered { conflicts })
}

// Listing or looking up staged data never needs to compare a skipped
// file with a working copy or resolve a gitlink to another repository.
pub(super) fn inspect(input: &[u8], kind: Kind, compressed: bool) -> io::Result<Vec<Entry>> {
    decode(
        input,
        kind,
        if compressed {
            Mode::SparseIndex
        } else {
            Mode::IndexOnly
        },
    )
}

impl Entry {
    pub(super) fn sparse_directory(&self) -> bool {
        self.mode == 0o040000
    }
}

fn decode(input: &[u8], kind: Kind, operation: Mode) -> io::Result<Vec<Entry>> {
    let id_end = 40 + kind.len_in_bytes();
    let header_size = id_end + 2;
    let mut data = input
        .get(
            ..input
                .len()
                .checked_sub(kind.len_in_bytes())
                .ok_or_else(unsupported)?,
        )
        .ok_or_else(unsupported)?;
    if checksum(kind, data)?.as_bytes() != &input[data.len()..] || take(&mut data, 4)? != b"DIRC" {
        return Err(unsupported());
    }
    let version = word(&mut data)?;
    if !(2..=4).contains(&version) {
        return Err(unsupported());
    }
    let count = word(&mut data)? as usize;
    if count > 32_768 {
        return Err(unsupported());
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(count);
    let mut remaining = 64usize << 20;
    let inspect = matches!(operation, Mode::IndexOnly | Mode::SparseIndex);
    let mut has_directories = false;
    for _ in 0..count {
        let header = take(&mut data, header_size)?;
        let mode = u32::from_be_bytes(header[24..28].try_into().unwrap());
        let flags = u16::from_be_bytes([header[id_end], header[id_end + 1]]);
        match mode {
            0o100644 | 0o100755 => (),
            0o160000 if inspect || matches!(operation, Mode::Filtered { .. }) => (),
            0o040000 if operation == Mode::SparseIndex && flags & 0x4000 != 0 => {
                has_directories = true;
            }
            _ => return Err(unsupported()),
        }
        let stage = ((flags >> 12) & 3) as u8;
        if flags & 0x8000 != 0
            || (matches!(
                operation,
                Mode::Resolved | Mode::Filtered { conflicts: false }
            ) && stage != 0)
        {
            return Err(unsupported());
        }
        // An extended flag word precedes the pathname (or v4 prefix).
        // Permit only CE_SKIP_WORKTREE, never intent-to-add or unknown bits.
        let skip_worktree = flags & 0x4000 != 0;
        let header_size = if skip_worktree {
            if !inspect || version < 3 || stage != 0 || take(&mut data, 2)? != [0x40, 0] {
                return Err(unsupported());
            }
            header_size + 2
        } else {
            header_size
        };
        let id = ObjectId::try_from(&header[40..id_end]).map_err(|_| unsupported())?;
        let previous = entries.last().map_or("", |entry| entry.path.as_str());
        let prefix = if version == 4 {
            retained(&mut data, previous)?
        } else {
            &[]
        };
        let suffix_len = data
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(unsupported)?;
        let len = prefix.len() + suffix_len;
        remaining = remaining.checked_sub(len).ok_or_else(unsupported)?;
        if len > 64 * (255 * 3 + 1) || len.min(0xfff) != usize::from(flags & 0xfff) {
            return Err(unsupported());
        }
        // The shared byte prefix can end inside a UTF-8 character.
        let path = String::from_utf8([prefix, take(&mut data, suffix_len)?].concat())
            .map_err(|_| unsupported())?;
        // Equal path bytes are legal only for a strictly increasing
        // sequence of nonzero stages. Charge every entry, including a
        // fully prefix-compressed repeat, against the decoded name limit.
        if path.is_empty()
            || (!matches!(mode, 0o100644 | 0o100755)
                && super::attributes::rule_directory(path.trim_end_matches('/')).is_some())
            || path.as_str() < previous
            || path.split('/').count() > 64
            || entries
                .last()
                .is_some_and(|last| path == last.path && (last.stage == 0 || last.stage >= stage))
        {
            return Err(unsupported());
        }
        entries.push(Entry {
            path,
            mode,
            stat_size: u32::from_be_bytes(header[36..40].try_into().unwrap()),
            id,
            stage,
            skip_worktree,
        });
        // Version four omits alignment padding but still has the NUL.
        let padding = if version == 4 {
            1
        } else {
            8 - ((header_size + len) % 8)
        };
        if take(&mut data, padding)?.iter().any(|byte| *byte != 0) {
            return Err(unsupported());
        }
    }
    let mut names = Names::default();
    for group in entries.chunk_by(|a, b| a.path == b.path) {
        let first = &group[0];
        if first.sparse_directory() {
            // The slash is part of the on-disk name and prefix coding.
            // Reserve the directory as an opaque leaf until expansion,
            // so no explicit file may coincide with it or be beneath it.
            let root = first.path.strip_suffix('/').ok_or_else(unsupported)?;
            if root.is_empty()
                || entries
                    .binary_search_by(|e| e.path.as_str().cmp(root))
                    .is_ok()
            {
                return Err(unsupported());
            }
            names.insert(root)?;
        } else {
            names.insert(&first.path)?;
        }
    }
    let mut sdir = false;
    while !data.is_empty() {
        let tag = take(&mut data, 4)?;
        let size = word(&mut data)?;
        match tag {
            b"TREE" | b"REUC" | b"EOIE" | b"IEOT" => (),
            b"sdir" if operation == Mode::SparseIndex && !sdir && size == 0 => sdir = true,
            _ => return Err(unsupported()),
        }
        take(&mut data, size as usize)?;
    }
    if has_directories && !sdir {
        return Err(unsupported());
    }
    Ok(entries)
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
        data.extend(checksum(Kind::Sha1, &data).unwrap().as_bytes());
        data
    }

    #[test]
    fn compressed_roots_need_exact_skip_flags_unambiguous_paths_and_one_empty_marker() {
        const MARKER: &[u8] = b"sdir\0\0\0\0";
        let build = |items: &[(&str, u32, u16)], ext: &[u8]| {
            let mut data = b"DIRC\0\0\0\x03\0\0\0\0".to_vec();
            data[11] = items.len() as u8;
            for &(name, mode, flags) in items {
                let start = data.len();
                let mut header = [0; 62];
                header[24..28].copy_from_slice(&mode.to_be_bytes());
                header[60..].copy_from_slice(&(flags | name.len() as u16).to_be_bytes());
                data.extend(header);
                if flags & 0x4000 != 0 {
                    data.extend([0x40, 0]);
                }
                data.extend(name.as_bytes());
                data.resize(data.len() + 8 - (data.len() - start) % 8, 0);
            }
            data.extend(ext);
            data.extend(checksum(Kind::Sha1, &data).unwrap().as_bytes());
            data
        };
        let dir = ("root/", 0o040000, 0x4000);
        let read = |bytes: &[u8]| inspect(bytes, Kind::Sha1, true);
        let data = build(&[dir], MARKER);
        assert!(read(&data).unwrap()[0].sparse_directory());
        assert!(inspect(&data, Kind::Sha1, false).is_err());
        assert!(with_conflicts(&data, Kind::Sha1).is_err());
        assert!(entries(&data).is_err());
        for ext in [
            b"".as_slice(),
            b"sdir\0\0\0\x01a",
            b"sdir\0\0\0\0sdir\0\0\0\0",
        ] {
            assert!(read(&build(&[dir], ext)).is_err());
        }
        for bad in [
            vec![("root", 0o040000, 0x4000)],
            vec![("root//", 0o040000, 0x4000)],
            vec![("root/", 0o100644, 0x4000)],
            vec![("root/", 0o040000, 0)],
            vec![("root/", 0o040000, 0x5000)],
            vec![("root", 0o100644, 0), dir],
            vec![("ROOT/x", 0o100644, 0), dir],
            vec![dir, ("root/x", 0o100644, 0)],
            vec![dir, ("root/sub/", 0o040000, 0x4000)],
        ] {
            assert!(read(&build(&bad, MARKER)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_path_filter_must_be_disjoint_from_every_valid_gitlink() {
        let make = |path: &str| Entry {
            path: path.into(),
            id: ObjectId::empty_blob(Kind::Sha1),
            mode: 0o160000,
            stage: 0,
            skip_worktree: false,
            stat_size: 0,
        };
        let check = |links: &[Entry], path| super::super::check_disjoint_links(links, path);
        let mut links = [make("unrelated"), make("deps/Líb")];
        for path in ["src", "deps/other", "deps/Líbs", "deps-extra/Líb"] {
            assert!(check(&links, path).is_ok(), "{path}");
        }
        for path in [
            ".",
            "",
            "deps",
            "DEPS",
            "deps/Líb",
            "DEPS/LÍB",
            "deps/líb/child",
            "deps/LÍB~1/data",
            "deps/../other",
            "deps/.git",
            "unrelated/a",
        ] {
            assert!(check(&links, path).is_err(), "{path}");
        }
        links[1].stage = 2;
        assert!(check(&links, "src").is_err());
        links[1].stage = 0;
        links[1].skip_worktree = true;
        assert!(check(&links, "src").is_err());
        links[1].skip_worktree = false;
        links[1].id = ObjectId::null(Kind::Sha1);
        assert!(check(&links, "src").is_err());
    }

    #[test]
    fn filtered_queries_accept_gitlinks_without_granting_sparse_access() {
        let inspect = |data: &[u8]| super::inspect(data, Kind::Sha1, false);
        let link = fixture("lib", 0o160000, b"");
        assert_eq!(inspect(&link).unwrap()[0].mode, 0o160000);
        assert!(inspect(&fixture("dir/.gitattributes", 0o160000, b"")).is_err());
        assert!(entries(&link).is_err());
        assert!(with_conflicts(&link, Kind::Sha1).is_err());
        assert_eq!(
            filtered(&link, Kind::Sha1, false).unwrap()[0].mode,
            0o160000
        );
        for mode in [0o120000, 0o040000, 0o160001] {
            assert!(inspect(&fixture("lib", mode, b"")).is_err());
        }
        let extended = |version: u8, main: u8, extra: &[u8], tail: &[u8]| {
            let mut data = fixture("a", 0o100644, b"");
            data.truncate(12 + 62);
            data[7] = version;
            data[72] = main;
            data.extend(extra);
            data.extend(tail);
            data.extend(checksum(Kind::Sha1, &data).unwrap().as_bytes());
            data
        };
        for (version, tail) in [(3, &b"a\0\0\0\0\0\0\0"[..]), (4, b"\0a\0")] {
            let data = extended(version, 0x40, &[0x40, 0], tail);
            let inspected = inspect(&data).unwrap();
            assert_eq!(inspected[0].path, "a");
            assert!(inspected[0].skip_worktree);
            assert!(filtered(&data, Kind::Sha1, false).is_err());
            assert!(filtered(&data, Kind::Sha1, true).is_err());
            assert!(entries(&data).is_err());
            assert!(with_conflicts(&data, Kind::Sha1).is_err());
            for word in [0, 1, 0x2000, 0x4001, 0x6000, 0x8000u16] {
                assert!(inspect(&extended(version, 0x40, &word.to_be_bytes(), tail)).is_err());
            }
            for main in [0x50, 0x60, 0x70, 0xc0] {
                assert!(inspect(&extended(version, main, &[0x40, 0], tail)).is_err());
            }
            assert!(inspect(&extended(version, 0x40, &[0x40], b"")).is_err());
            assert!(
                inspect(&extended(
                    version,
                    0x40,
                    &[0x40, 0],
                    &tail[..tail.len() - 1]
                ))
                .is_err()
            );
        }
        assert!(inspect(&extended(2, 0x40, &[0x40, 0], b"a\0\0\0\0\0\0\0")).is_err());
        assert!(inspect(&extended(3, 0x40, &[0x40, 0], b"a\0\0\0\0\0\0x")).is_err());
        assert!(inspect(&extended(4, 0x40, &[0x40, 0], b"\x01a\0")).is_err());
        assert!(inspect(&fixture("a", 0o100644, b"sdir\0\0\0\0")).is_err());
    }

    #[test]
    fn only_inspection_accepts_sorted_nonzero_stages_for_one_regular_path() {
        let build = |items: &[(&str, u8)]| {
            let mut data = b"DIRC\0\0\0\x02\0\0\0\0".to_vec();
            data[11] = u8::try_from(items.len()).unwrap();
            for &(path, stage) in items {
                let mut entry = fixture(path, 0o100644, b"");
                entry[12 + 60] |= stage << 4;
                data.extend(&entry[12..entry.len() - 20]);
            }
            data.extend(checksum(Kind::Sha1, &data).unwrap().as_bytes());
            data
        };
        let inspect = |data: &[u8]| with_conflicts(data, Kind::Sha1);
        for mask in 1..=7 {
            let mut parts = vec![("a", 0)];
            for stage in 1..=3 {
                if mask & (1 << (stage - 1)) != 0 {
                    parts.push(("b", stage));
                }
            }
            let data = build(&parts);
            assert!(entries(&data).is_err());
            let parsed = inspect(&data).unwrap();
            assert_eq!(
                parsed
                    .iter()
                    .map(|e| (e.path.as_str(), e.stage))
                    .collect::<Vec<_>>(),
                parts
            );
        }
        for items in [
            [("a", 0), ("a", 1)],
            [("a", 1), ("a", 0)],
            [("a", 2), ("a", 2)],
            [("a", 3), ("a", 2)],
            [("A", 1), ("a", 2)],
            [("a", 1), ("a/b", 2)],
            [("b", 1), ("a", 2)],
            [("a", 0), ("b", 4)],
            [("a", 0), ("b", 8)],
        ] {
            assert!(inspect(&build(&items)).is_err(), "{items:?}");
        }
    }

    #[test]
    fn refuses_unsupported_or_truncated_index_metadata() {
        let check = |data: &[u8]| entries(data).map(drop);
        let mut valid = fixture("子/例.txt", 0o100644, b"TREE\0\0\0\x01a");
        check(&valid).unwrap();
        assert!(check(&valid[..valid.len() - 1]).is_err());
        let trailer = valid.len() - 20;
        valid[trailer] ^= 1;
        assert!(check(&valid).is_err());
        let sign = |data: &mut Vec<u8>| {
            data.truncate(trailer);
            data.extend(checksum(Kind::Sha1, data).unwrap().as_bytes());
        };
        valid[7] = 3;
        sign(&mut valid);
        check(&valid).unwrap();
        for bit in [0x10, 0x20, 0x40, 0x80] {
            valid[72] |= bit;
            sign(&mut valid);
            assert!(check(&valid).is_err());
            valid[72] &= !bit;
        }
        for version in [0, 1, 4, 5] {
            valid[7] = version;
            sign(&mut valid);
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
            "dir/.GitAttributes",
            "dir/.gitattributes/child",
            ".GitAttributes",
            ".gitattributes/dir",
        ] {
            assert!(check(&fixture(name, 0o100644, b"")).is_err(), "{name}");
        }
        check(&fixture("dir/.gitattributes", 0o100644, b"")).unwrap();
        for mode in [0o160000, 0o120000, 0o040000] {
            assert!(check(&fixture("a", mode, b"")).is_err());
        }
        for ext in [b"link", b"sdir", b"FSMN", b"UNTR", b"abcd"] {
            assert!(check(&fixture("a", 0o100755, &[&ext[..], &[0; 4]].concat())).is_err());
        }
    }

    #[test]
    fn v4_checks_prefix_lengths_and_reconstructs_unicode_before_validation() {
        let mut data = b"DIRC\0\0\0\x04\0\0\0\x02".to_vec();
        let mut header = [0; 62];
        header[24..28].copy_from_slice(&0o100644u32.to_be_bytes());
        header[61] = 3;
        data.extend(header);
        data.extend(b"\0\xe4\xb8\x80\0");
        data.extend(header);
        let offset = data.len();
        let pair = |suffix: &[u8]| {
            let mut signed = data[..offset].to_vec();
            signed.extend(suffix);
            signed.extend(checksum(Kind::Sha1, &signed).unwrap().as_bytes());
            entries(&signed)
        };
        let valid = pair(b"\x01\x81\0").unwrap();
        assert_eq!(valid[0].path, "一");
        assert_eq!(valid[1].path, "丁");
        for bad in [
            &b"\x04abc\0"[..],
            b"\x01\x80\0",
            b"\x01a\0",
            b"\xff",
            b"\x01\x81",
            b"\x00a\0",
        ] {
            assert!(pair(bad).is_err(), "{bad:?}");
        }
        let previous = "x".repeat(135);
        assert_eq!(
            retained(&mut &b"\x80\x01"[..], &previous).unwrap(),
            b"xxxxxx"
        );
        assert!(retained(&mut &b"\x80\x80\x80\x80"[..], &previous).is_err());
    }

    #[test]
    fn rejects_duplicates_case_aliases_and_unsorted_entries() {
        let pair = |first, second| {
            let mut data = fixture(first, 0o100644, b"");
            data.truncate(data.len() - 20);
            let other = fixture(second, 0o100644, b"");
            data.extend(&other[12..other.len() - 20]);
            data[11] = 2;
            data.extend(checksum(Kind::Sha1, &data).unwrap().as_bytes());
            data
        };
        assert_eq!(entries(&pair("a", "b")).unwrap().len(), 2);
        assert_eq!(entries(&pair("dir/a", "dir/b")).unwrap().len(), 2);
        for (a, b) in [
            ("a", "a"),
            ("b", "a"),
            ("A", "a"),
            ("a", "a/b"),
            ("Dir/a", "dir/b"),
            ("a/b", "a/b/c"),
            ("x/A/b", "x/a/c"),
        ] {
            assert!(entries(&pair(a, b)).is_err());
        }
    }
}
