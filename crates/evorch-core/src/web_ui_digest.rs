//! What the core carries of the wasm web UI, as one digest (ADR 0045 plan v3 §2.6).
//!
//! `evorch-core --print-web-ui-digest` prints it. It is computed here, at run time, from the very
//! table the router would serve (`workbench_web::dist_files`), so it says what this binary holds
//! (every path and every byte) and cannot be satisfied by a constant that was left in after the
//! files were removed. `scripts/web-ui-check.sh` compares it with the manifest that
//! `scripts/build-web-ui.sh` wrote for the dist it was given.
//!
//! The digest is the SHA-256 of one line per file, in path order (byte order of the path):
//! `<sha256 of the file, hex>  <path>\n` (the format of `sha256sum`).

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use workbench_web::DistFile;

/// The digest of `files`, `None` for no file (a build that embedded no dist).
pub fn digest(files: &[DistFile]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut sorted: Vec<&DistFile> = files.iter().collect();
    sorted.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let mut listing = String::new();
    for file in sorted {
        let _ = writeln!(listing, "{:x}  {}", Sha256::digest(file.body), file.path);
    }
    Some(format!("{:x}", Sha256::digest(listing.as_bytes())))
}

/// What `--print-web-ui-digest` prints: `sha256:<hex>`, or `none` without a dist.
pub fn line(files: &[DistFile]) -> String {
    digest(files).map_or_else(|| "none".to_owned(), |digest| format!("sha256:{digest}"))
}

/// The line of this binary.
pub fn embedded_line() -> String {
    line(workbench_web::dist_files())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: DistFile = DistFile {
        path: "a.js",
        body: b"a",
    };
    const B: DistFile = DistFile {
        path: "b/c.css",
        body: b"c",
    };

    #[test]
    fn no_file_is_none() {
        assert_eq!(digest(&[]), None);
        assert_eq!(line(&[]), "none");
    }

    #[test]
    fn the_digest_is_that_of_the_sha256sum_listing_in_path_order() {
        // sha256("a") and sha256("c"), listed as `sha256sum` does.
        let listing = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb  a.js\n\
                       2e7d2c03a9507ae265ecf5b5356885a53393a2029d241394997265a1a25aefc6  b/c.css\n";
        let expected = format!("sha256:{:x}", Sha256::digest(listing.as_bytes()));
        assert_eq!(line(&[A, B]), expected);
        assert_eq!(
            line(&[B, A]),
            expected,
            "the order of the table does not matter"
        );
    }

    #[test]
    fn a_path_a_byte_or_a_file_changes_the_digest() {
        let base = line(&[A, B]);
        let renamed = DistFile { path: "a2.js", ..A };
        let changed = DistFile { body: b"x", ..A };
        assert_ne!(line(&[renamed, B]), base);
        assert_ne!(line(&[changed, B]), base);
        assert_ne!(line(&[A]), base);
    }
}
