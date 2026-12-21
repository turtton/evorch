use super::*;
use crate::diff_worker::{blob_id, objects};
use std::fs;

#[test]
fn display_labels_use_the_repository_width_and_extend_an_unstored_prefix() {
    for format in [Kind::Sha1, Kind::Sha256] {
        let temp = tempfile::tempdir().unwrap();
        let git = temp.path();
        fs::create_dir_all(git.join("objects/pack")).unwrap();
        let store = objects(git, format).unwrap();
        let data = b"example\n";
        let id = gix_object::Write::write_buf(&store, gix_object::Kind::Blob, data).unwrap();
        let hex = id.to_string();
        let width = 9;
        let mut unstored = hex.clone().into_bytes();
        unstored[width] = if unstored[width] == b'0' { b'1' } else { b'0' };
        let other = ObjectId::from_hex(&unstored).unwrap();
        assert_eq!(abbreviate(&store, id, width).unwrap(), hex[..width]);
        assert_eq!(
            abbreviate(&store, other, width).unwrap().as_bytes(),
            &unstored[..=width]
        );

        let settings = Settings {
            format,
            ..Settings::default()
        };
        let display = || Format::Display {
            git,
            store: &store,
            settings: &settings,
            output: Output::Patch,
        };
        let file = Version {
            id,
            mode: 0o100644,
            data,
        };
        let mut patch = Patch {
            abbreviation: Some(width),
            ..Patch::default()
        };
        patch
            .change(display(), "added", None, Some(file), false)
            .unwrap();
        patch
            .change(display(), "gone", Some(file), None, false)
            .unwrap();
        let text = String::from_utf8(patch.finish().unwrap()).unwrap();
        assert!(text.contains(&format!("index 000000000..{}\n", &hex[..width])));
        assert!(text.contains(&format!("index {}..000000000\n", &hex[..width])));
    }
}

#[test]
fn only_a_display_index_line_requires_a_complete_pack_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let git = temp.path();
    let packs = git.join("objects/pack");
    fs::create_dir_all(&packs).unwrap();
    let settings = Settings::default();
    let store = objects(git, settings.format).unwrap();
    let display = |output| Format::Display {
        git,
        store: &store,
        settings: &settings,
        output,
    };
    let data = b"edit\n";
    let id = blob_id(settings.format, data).unwrap();
    let file = Version {
        id,
        mode: 0o100644,
        data,
    };
    let mut ok = Patch::default();
    ok.change(display(Output::Patch), "first", None, Some(file), false)
        .unwrap();
    assert_eq!(ok.abbreviation, Some(7));
    for broken in ["missing.idx", "missing.pack", "multi-pack-index"] {
        let marker = packs.join(broken);
        fs::write(&marker, b"").unwrap();
        let mut fresh = Patch::default();
        assert!(
            fresh
                .change(display(Output::Patch), "x", None, Some(file), false)
                .is_err()
        );
        assert_eq!(fresh.abbreviation, None);
        // An immutable query performs one successful inventory scan.
        ok.change(display(Output::Patch), broken, None, Some(file), false)
            .unwrap();
        for output in [
            Output::NameOnly,
            Output::NameStatus,
            Output::Stats {
                kind: Stat::Numbers,
                minimal: false,
            },
        ] {
            let mut report = Patch::default();
            report
                .change(display(output), "x", None, Some(file), false)
                .unwrap();
            assert_eq!(report.abbreviation, None);
        }
        let mut mode = Patch::default();
        mode.change(
            display(Output::Patch),
            "x",
            Some(file),
            Some(Version {
                mode: 0o100755,
                ..file
            }),
            false,
        )
        .unwrap();
        assert_eq!(mode.abbreviation, None);
        let mut replay = Patch::default();
        replay
            .change(
                Format::Replay(settings.format),
                "x",
                None,
                Some(file),
                false,
            )
            .unwrap();
        let text = String::from_utf8(replay.finish().unwrap()).unwrap();
        assert!(text.contains(&format!(
            "index {}..{id}\n",
            ObjectId::null(settings.format)
        )));
        fs::remove_file(marker).unwrap();
    }
}
