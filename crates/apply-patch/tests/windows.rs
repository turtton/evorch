#![cfg(windows)]

#[test]
fn update_through_drive_and_verbatim_drive_roots() {
    let directory = tempfile::tempdir().unwrap();
    let canonical = directory.path().canonicalize().unwrap();
    for root in [directory.path(), canonical.as_path()] {
        let target = root.join("file");
        std::fs::write(&target, "old\n").unwrap();
        apply_patch::apply_patch(
            "*** Begin Patch\n*** Update File: file\n@@\n-old\n+new\n*** End Patch",
            Some(root),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "new\n");
    }
}
