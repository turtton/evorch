use std::sync::atomic::AtomicBool;

use crate::sync::{EnumerateError, Limits, enumerate};

#[test]
fn an_existing_directory_is_not_enumerated_on_this_platform() {
    // Given
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "f").unwrap();
    // When
    let result = enumerate(dir.path(), &Limits::PROVISIONAL, &AtomicBool::new(false));
    // Then
    assert_eq!(result.unwrap_err(), EnumerateError::UnsupportedPlatform);
}
