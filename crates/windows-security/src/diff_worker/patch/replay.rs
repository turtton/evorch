//! Git literal binary patches. Each hunk carries the complete zlib stream,
//! including the reverse version, so an ordinary git apply can replay it.
use super::{Patch, binary, text};
use flate2::{Compression, write::ZlibEncoder};
use gix_hash::{Kind, ObjectId};
use std::io::{self, Write};

const ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_\x60{|}~";

fn literal(out: &mut Patch, data: &[u8]) -> io::Result<()> {
    writeln!(out, "literal {}", data.len())?;
    let mut compressed = ZlibEncoder::new(Vec::new(), Compression::default());
    compressed.write_all(data)?;
    for line in compressed.finish()?.chunks(52) {
        let count = line.len() as u8;
        out.write_all(&[if count <= 26 {
            b'A' + count - 1
        } else {
            b'a' + count - 27
        }])?;
        for group in line.chunks(4) {
            let mut buf = [0; 4];
            buf[..group.len()].copy_from_slice(group);
            let mut n = u32::from_be_bytes(buf);
            let mut encoded = [0; 5];
            for letter in encoded.iter_mut().rev() {
                *letter = ALPHABET[(n % 85) as usize];
                n /= 85;
            }
            out.write_all(&encoded)?;
        }
        writeln!(out)?;
    }
    writeln!(out)
}

#[derive(Clone, Copy)]
pub(in crate::diff_worker) struct Version<'a> {
    pub id: ObjectId,
    pub mode: u32,
    pub data: &'a [u8],
}

impl Patch {
    pub(in crate::diff_worker) fn change(
        &mut self,
        hash: Kind,
        path: &str,
        before: Option<Version<'_>>,
        after: Option<Version<'_>>,
    ) -> io::Result<()> {
        if before.map(|v| (v.id, v.mode)) == after.map(|v| (v.id, v.mode)) {
            return Ok(());
        }
        let quote = |prefix| {
            let name = format!("{prefix}/{path}");
            gix_quote::ansi_c::quote(name.as_str().into()).to_string()
        };
        let a = quote("a");
        let b = quote("b");
        let id = |side: Option<Version<'_>>| side.map_or_else(|| ObjectId::null(hash), |v| v.id);
        let old = id(before);
        let new = id(after);
        let mut suffix = String::new();
        writeln!(self, "diff --git {a} {b}")?;
        let (from, to) = match (before, after) {
            (None, Some(v)) => {
                writeln!(self, "new file mode {:o}", v.mode)?;
                ("/dev/null", b.as_str())
            }
            (Some(v), None) => {
                writeln!(self, "deleted file mode {:o}", v.mode)?;
                (a.as_str(), "/dev/null")
            }
            (Some(x), Some(y)) => {
                if x.mode != y.mode {
                    writeln!(self, "old mode {:o}\nnew mode {:o}", x.mode, y.mode)?;
                } else {
                    suffix = format!(" {:o}", x.mode);
                }
                (a.as_str(), b.as_str())
            }
            (None, None) => return Ok(()),
        };
        if old == new {
            return Ok(());
        }
        writeln!(self, "index {old}..{new}{suffix}")?;
        let old = before.map_or(&[][..], |f| f.data);
        let new = after.map_or(&[][..], |f| f.data);
        if old.is_empty() && new.is_empty() {
            return Ok(());
        }
        // Preserve exact non-UTF8 data and long or non-line-oriented blobs.
        if binary(old) || binary(new) || text(old).is_err() || text(new).is_err() {
            writeln!(self, "GIT binary patch")?;
            literal(self, new)?;
            return literal(self, old);
        }
        self.text_hunks(from, to, old, new)
    }
}
