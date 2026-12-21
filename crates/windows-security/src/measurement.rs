//! Bounded protocol between the isolated Git worker and the evaluation runner.
//! The runner retains the original tree and origin refs outside the replay.
//! Only the prepared clone's configuration, not its mutable refs, is frozen.
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::Path,
};

const VERSION: &str = "evorch-measure-v1";
const MAX_HEADER: usize = 1 << 20;
const MAX_PATCH: usize = 16 << 20;
pub const MAX_OUTPUT: usize = MAX_HEADER + MAX_PATCH;
pub(crate) const MAX_REFS: usize = 4096;
pub const ORIGIN_DIR: &str = "evorch-origin.git";

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid replay measurement")
}

pub(crate) fn oid(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[derive(Debug, Clone)]
pub struct Baseline {
    pub(crate) start_tree: String,
    pub(crate) configuration: String,
}

impl Baseline {
    /// Call on the private, freshly prepared clone before dispatching any tools.
    pub fn capture(root: &Path, start_tree: &str) -> io::Result<Self> {
        let git = root.join(".git");
        let mut hash = Sha256::new();
        for path in [git.join("config"), git.join(ORIGIN_DIR).join("config")] {
            let mut bytes = Vec::new();
            File::open(path)?
                .take((1 << 20) + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 1 << 20 {
                return Err(invalid());
            }
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        Self::new(start_tree.to_owned(), format!("{:x}", hash.finalize()))
    }

    pub(crate) fn new(start_tree: String, configuration: String) -> io::Result<Self> {
        if !matches!(start_tree.len(), 40 | 64)
            || !oid(&start_tree, start_tree.len())
            || !oid(&configuration, 64)
        {
            return Err(invalid());
        }
        Ok(Self {
            start_tree,
            configuration,
        })
    }

    /// Require the exact protocol version, object format and declared payload.
    pub fn decode(&self, data: &[u8]) -> io::Result<Measurement> {
        let mut rest = data;
        let mut header = line(&mut rest)?.split(' ');
        if header.next() != Some(VERSION) {
            return Err(invalid());
        }
        let tree = header.next().ok_or_else(invalid)?;
        let number = |s: Option<&str>| s.and_then(|s| s.parse::<usize>().ok()).ok_or_else(invalid);
        let count = number(header.next())?;
        let size = number(header.next())?;
        let width = self.start_tree.len();
        if header.next().is_some()
            || count > MAX_REFS
            || size > MAX_PATCH
            || !oid(tree, width)
            || data.len() > MAX_OUTPUT
            || data.len().saturating_sub(size) > MAX_HEADER
        {
            return Err(invalid());
        }
        let mut refs = BTreeMap::new();
        let mut previous = "";
        for _ in 0..count {
            let (name, id) = line(&mut rest)?.split_once(' ').ok_or_else(invalid)?;
            check_ref(name)?;
            if name <= previous || !oid(id, width) || id.bytes().all(|b| b == b'0') {
                return Err(invalid());
            }
            previous = name;
            refs.insert(name.to_owned(), id.to_owned());
        }
        if rest.len() != size
            || (tree == self.start_tree) != rest.is_empty()
            || (!rest.is_empty() && !rest.starts_with(b"diff --git "))
        {
            return Err(invalid());
        }
        Ok(Measurement {
            final_tree: tree.to_owned(),
            origin_refs: refs,
            diff: rest.to_owned(),
        })
    }
}

fn line<'a>(rest: &mut &'a [u8]) -> io::Result<&'a str> {
    let n = rest
        .iter()
        .take(8192)
        .position(|c| *c == b'\n')
        .ok_or_else(invalid)?;
    let (head, tail) = rest.split_at(n);
    *rest = &tail[1..];
    std::str::from_utf8(head).map_err(|_| invalid())
}

pub(crate) fn check_ref(name: &str) -> io::Result<()> {
    if name.len() > 4096
        || !name.starts_with("refs/")
        || name.contains("..")
        || name.contains("@{")
        || name.contains([' ', '~', '^', '[', '\\'])
    {
        return Err(invalid());
    }
    for part in name.split('/') {
        crate::relative::check_long_name(part)?;
        if part.starts_with('.') || part.ends_with(".lock") {
            return Err(invalid());
        }
    }
    Ok(())
}

pub struct Measurement {
    pub final_tree: String,
    pub origin_refs: BTreeMap<String, String>,
    pub diff: Vec<u8>,
}

#[cfg(feature = "diff-worker")]
impl Measurement {
    pub(crate) fn encode(&self) -> io::Result<Vec<u8>> {
        use io::Write;
        let mut out = Vec::new();
        writeln!(
            out,
            "{VERSION} {} {} {}",
            self.final_tree,
            self.origin_refs.len(),
            self.diff.len()
        )?;
        for (name, id) in &self.origin_refs {
            writeln!(out, "{name} {id}")?;
            if out.len() > MAX_HEADER {
                return Err(invalid());
            }
        }
        if self.diff.len() > MAX_PATCH || self.origin_refs.len() > MAX_REFS {
            return Err(invalid());
        }
        out.extend_from_slice(&self.diff);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measurement_is_complete_versioned_and_bound_to_the_expected_format() {
        for width in [40, 64] {
            let id = "c".repeat(width);
            let baseline = Baseline::new(id.clone(), "a".repeat(64)).unwrap();
            let r = format!("refs/heads/main {id}\n");
            let good = format!("{VERSION} {id} 1 0\n{r}");
            assert_eq!(
                baseline.decode(good.as_bytes()).unwrap().origin_refs["refs/heads/main"],
                id
            );
            for bad in [
                good.replace(VERSION, "v0"),
                good.replace(&id, "abcd"),
                good.replace("1 0", "1 1"),
                good.replace("1 0", "0 0"),
                good.replace("1 0", "2 0") + &r,
                good.replace("main", "../fake"),
                good.replace("main", "main.lock"),
                good.replace("refs/", ""),
                good.clone() + "extra",
                good.trim().to_owned(),
                good.replace("1 0", "1 11") + "diff --git ",
            ] {
                assert!(baseline.decode(bad.as_bytes()).is_err(), "{bad}");
            }
        }
    }
}
