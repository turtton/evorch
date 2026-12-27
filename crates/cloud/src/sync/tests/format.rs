//! The canonical encoding, on every platform.

use sha2::{Digest, Sha256};

use crate::RelPath;
use crate::sync::{EntryKind, Manifest, ManifestEntry};

fn entry(path: &str, mode: u32, size: u64, fill: u8) -> ManifestEntry {
    ManifestEntry {
        path: RelPath::new(path).unwrap(),
        kind: EntryKind::File,
        mode,
        size,
        sha256: [fill; 32],
    }
}

#[test]
fn the_canonical_bytes_are_version_1_in_path_byte_order() {
    // Given: entries out of order, where `-` sorts before `/`.
    let manifest = Manifest::from_entries(vec![
        entry("a/b", 0o755, 7, 0x22),
        entry("a-c", 0o644, 258, 0x11),
    ]);
    // When
    let bytes = manifest.canonical_bytes();
    // Then
    let mut expected = b"evorch-manifest\0".to_vec();
    expected.extend_from_slice(&[0, 0, 0, 1]); // format
    expected.extend_from_slice(&[0, 0, 0, 1]); // rules version
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2]); // entry count
    expected.push(b'f');
    expected.extend_from_slice(&[0, 0, 0x01, 0xa4]); // 0o644
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
    expected.extend_from_slice(&[0x11; 32]);
    expected.extend_from_slice(&[0, 0, 0, 3]);
    expected.extend_from_slice(b"a-c");
    expected.push(b'f');
    expected.extend_from_slice(&[0, 0, 0x01, 0xed]); // 0o755
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 7]);
    expected.extend_from_slice(&[0x22; 32]);
    expected.extend_from_slice(&[0, 0, 0, 3]);
    expected.extend_from_slice(b"a/b");
    assert_eq!(bytes, expected);
    let sha256: [u8; 32] = Sha256::digest(&expected).into();
    assert_eq!(manifest.digest().as_bytes(), &sha256);
    let hex: String = sha256.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(manifest.digest().to_string(), hex);
    assert_eq!(manifest.file_count(), 2);
    assert_eq!(manifest.total_bytes(), 265);
    assert_eq!(manifest.rules_version(), 1);
}
