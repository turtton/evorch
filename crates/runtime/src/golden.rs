//! Byte-exact golden files for model-facing outputs (`tests/golden`).
//! Regenerate deliberately with `RUNTIME_UPDATE_GOLDEN=1 cargo test -p runtime --lib`.

pub(crate) fn assert_golden(name: &str, actual: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("RUNTIME_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().expect("golden directory")).unwrap();
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path).expect("golden file");
    assert_eq!(actual, expected, "{name}");
}
