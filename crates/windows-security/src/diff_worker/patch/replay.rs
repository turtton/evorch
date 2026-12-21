//! Git literal binary patches. Each hunk carries the complete zlib stream,
//! including the reverse version, so an ordinary git apply can replay it.
use super::Patch;
use flate2::{Compression, write::ZlibEncoder};
use std::io::{self, Write};

const ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_\x60{|}~";

pub(super) fn literal(out: &mut Patch, data: &[u8]) -> io::Result<()> {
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
