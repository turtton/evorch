//! 部分置換と、新規作成・全文書き込みの誤用を検証する。

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use serde_json::json;
use tools::{Edit, Tool, ToolError};

#[tokio::test]
async fn edit_rejects_an_ambiguous_target_with_its_lines_and_leaves_the_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twice.txt");
    let original = "alpha TARGET\nbeta\nTARGET gamma\n";
    std::fs::write(&path, original).unwrap();
    let error = Edit
        .execute(json!({"path": path, "old_string": "TARGET", "new_string": "REPLACED"}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ToolError::EditTargetNotUnique { edit: None, count: 2, lines, .. } if *lines == [1, 3]
        ),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("1, 3"), "{message}");
    assert!(message.contains("replace_all"), "{message}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[tokio::test]
async fn edit_reports_every_overlapping_match_with_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlap.txt");
    let thirteen = "}\n".repeat(13);
    for (content, old, count, lines) in [
        ("}\n}\n}\n", "}\n}", 2, vec![1, 2]),
        ("}\n}\n}\n}\n}\n", "}\n}", 4, vec![1, 2, 3, 4]),
        // Overlapping matches alongside a separate one.
        ("aaa\nb\naa\n", "aa", 3, vec![1, 1, 3]),
        // Overlapping matches advance by one character, not one byte.
        ("ああああ\nいあああ\n", "ああ", 5, vec![1, 1, 1, 2, 2]),
        // The count covers every match; only the first ten lines are listed.
        (thirteen.as_str(), "}\n}", 12, (1..=10).collect()),
    ] {
        std::fs::write(&path, content).unwrap();
        let error = Edit
            .execute(json!({"path": path, "old_string": old, "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ToolError::EditTargetNotUnique { count: actual, lines: listed, .. }
                    if *actual == count && *listed == lines
            ),
            "{content:?}: {error:?}"
        );
        assert!(
            error.to_string().contains(&format!("{count} 箇所")),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }
}

#[tokio::test]
async fn edit_counts_long_periodic_overlaps_in_linear_time_and_reports_first_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long-overlap.txt");
    let needle = "a".repeat(4096);
    let mut content = String::from("heading\n");
    content.push_str(&"a".repeat(1_048_576));
    let expected_count = 1_048_576 - needle.len() + 1;
    std::fs::write(&path, &content).unwrap();

    let error = Edit
        .execute(json!({"path": path, "old_string": needle, "new_string": "x"}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ToolError::EditTargetNotUnique { count, lines, .. }
                if *count == expected_count && *lines == [2; 10]
        ),
        "expected {expected_count} overlapping matches and the first ten lines, got {error:?}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), content);
}

#[tokio::test]
async fn edit_replace_all_replaces_non_overlapping_matches_from_the_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ababa.txt");
    std::fs::write(&path, "ababa").unwrap();
    // Without replace_all the overlapping matches at 0 and 2 are ambiguous.
    let error = Edit
        .execute(json!({"path": path, "old_string": "aba", "new_string": "X"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ToolError::EditTargetNotUnique { count: 2, lines, .. } if *lines == [1, 1]),
        "{error:?}"
    );
    // Like str::replace, replace_all takes the match at 0 and skips the one at 2.
    Edit.execute(
        json!({"path": path, "old_string": "aba", "new_string": "X", "replace_all": true}),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Xba");
}

#[tokio::test]
async fn edits_check_overlaps_against_the_matches_replace_all_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ababa.txt");
    let all = json!({"old_string": "aba", "new_string": "X", "replace_all": true});
    // "aZ" overlaps only the skipped match at 2, so both edits apply.
    std::fs::write(&path, "ababaZ").unwrap();
    Edit.execute(json!({"path": path, "edits": [all, {"old_string": "aZ", "new_string": "Y"}]}))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "XbY");
    // "abaZ" overlaps the replaced match at 0, so nothing is written.
    std::fs::write(&path, "ababaZ").unwrap();
    let error = Edit
        .execute(json!({"path": path, "edits": [all, {"old_string": "abaZ", "new_string": "Y"}]}))
        .await
        .unwrap_err();
    let ToolError::InvalidArgs { detail } = &error else {
        panic!("expected InvalidArgs, got {error:?}");
    };
    assert!(detail.contains("edits[0] and edits[1] overlap"), "{detail}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "ababaZ");
}

#[tokio::test]
async fn edit_replace_all_replaces_every_match() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twice.txt");
    std::fs::write(&path, "alpha TARGET beta TARGET gamma\n").unwrap();
    let result = Edit
        .execute(json!({"path": path, "old_string": "TARGET", "new_string": "REPLACED", "replace_all": true}))
        .await
        .unwrap();
    assert!(
        result
            .content
            .contains("+alpha REPLACED beta REPLACED gamma\n")
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "alpha REPLACED beta REPLACED gamma\n"
    );
    let error = Edit
        .execute(
            json!({"path": path, "old_string": "TARGET", "new_string": "x", "replace_all": true}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::EditTargetNotFound { edit: None, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn edit_missing_target_leaves_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.txt");
    std::fs::write(&path, "original").unwrap();
    let error = Edit
        .execute(json!({"path": path, "old_string": "absent", "new_string": "x"}))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ToolError::EditTargetNotFound { edit: None, .. }
    ));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
}

#[tokio::test]
async fn edit_does_not_create_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.txt");
    for args in [
        json!({"path": path, "old_string": "x", "new_string": "y"}),
        json!({"path": path, "edits": [{"old_string": "x", "new_string": "y"}]}),
    ] {
        let error = Edit.execute(args).await.unwrap_err();
        assert!(matches!(error, ToolError::PathNotFound { .. }), "{error:?}");
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn edit_requires_non_empty_old_string_without_touching_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.txt");
    std::fs::write(&path, "original").unwrap();
    for args in [
        json!({"path": path, "new_string": "replaced"}),
        json!({"path": path, "old_string": "", "new_string": "prepended"}),
        json!({"path": path, "old_string": null, "new_string": "replaced"}),
        json!({"path": path, "edits": [{"old_string": "", "new_string": "prepended"}]}),
    ] {
        assert!(matches!(
            Edit.execute(args).await.unwrap_err(),
            ToolError::InvalidArgs { .. }
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }
}

#[tokio::test]
async fn edit_accepts_empty_replacement_for_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.txt");
    std::fs::write(&path, "remove日本語keep").unwrap();
    Edit.execute(json!({"path": path, "old_string": "remove日本語", "new_string": ""}))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep");
}

#[tokio::test]
async fn edit_returns_the_actual_file_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edit.txt");
    std::fs::write(&path, "keep\nold\nkeep\n").unwrap();
    let result = Edit
        .execute(json!({"path": path, "old_string": "old", "new_string": "new"}))
        .await
        .unwrap();

    assert!(result.content.starts_with(&format!(
        "--- a/{}\n+++ b/{}\n",
        path.display(),
        path.display()
    )));
    assert!(result.content.contains("@@ -1,3 +1,3 @@"));
    assert!(result.content.contains("-old\n+new\n"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep\nnew\nkeep\n");
}

#[tokio::test]
async fn edit_noop_reports_that_no_bytes_changed_without_rewriting_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("same.txt");
    std::fs::write(&path, "same\nother\n").unwrap();
    #[cfg(unix)]
    let identity = || std::fs::metadata(&path).unwrap().ino();
    #[cfg(windows)]
    let identity = || windows_security::identity(&std::fs::File::open(&path).unwrap()).unwrap();
    let original = identity();
    for args in [
        json!({"path": path, "old_string": "same", "new_string": "same"}),
        json!({"path": path, "edits": [
            {"old_string": "same", "new_string": "same"},
            {"old_string": "other", "new_string": "other"}
        ]}),
    ] {
        let result = Edit.execute(args).await.unwrap();
        assert_eq!(result.content, format!("No changes to {}", path.display()));
        // A rewrite would replace the file through a rename.
        assert_eq!(identity(), original);
    }
    // A no-op still has to identify one location.
    std::fs::write(&path, "same same\n").unwrap();
    let error = Edit
        .execute(json!({"path": path, "old_string": "same", "new_string": "same"}))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::EditTargetNotUnique { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn edits_match_the_original_contents_and_report_one_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.txt");
    std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
    let result = Edit
        .execute(json!({"path": path, "edits": [
            {"old_string": "three", "new_string": "3"},
            // Matched against the original file, so the "one" this edit
            // inserts is never seen by the edit below.
            {"old_string": "two", "new_string": "one"},
            {"old_string": "one\n", "new_string": "1\n"},
        ]}))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\none\n3\nfour\n");
    assert_eq!(result.content.matches("--- a/").count(), 1);
    for line in ["+1\n", "-two\n", "-three\n", "+3\n"] {
        assert!(result.content.contains(line), "{}", result.content);
    }
}

#[tokio::test]
async fn edits_accept_replace_all_per_item() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.txt");
    std::fs::write(&path, "a a a\nunique\n").unwrap();
    Edit.execute(json!({"path": path, "edits": [
        {"old_string": "a", "new_string": "b", "replace_all": true},
        {"old_string": "unique", "new_string": "UNIQUE", "replace_all": false},
    ]}))
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "b b b\nUNIQUE\n");
}

#[tokio::test]
async fn edits_are_all_or_nothing_and_name_the_failing_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.txt");
    let original = "one\ntwo\ntwo\n";
    std::fs::write(&path, original).unwrap();
    let error = Edit
        .execute(json!({"path": path, "edits": [
            {"old_string": "one", "new_string": "1"},
            {"old_string": "absent", "new_string": "x"},
        ]}))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::EditTargetNotFound { edit: Some(1), .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("edits[1]"), "{error}");
    let error = Edit
        .execute(json!({"path": path, "edits": [
            {"old_string": "one", "new_string": "1"},
            {"old_string": "two", "new_string": "2"},
        ]}))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ToolError::EditTargetNotUnique { edit: Some(1), count: 2, lines, .. } if *lines == [2, 3]),
        "{error:?}"
    );
    assert!(error.to_string().contains("edits[1]"), "{error}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[tokio::test]
async fn edits_reject_overlapping_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.txt");
    let original = "abcdef\nsame\n";
    std::fs::write(&path, original).unwrap();
    for (edits, first, second) in [
        (
            json!([{"old_string": "abc", "new_string": "x"}, {"old_string": "cde", "new_string": "y"}]),
            "edits[0]",
            "edits[1]",
        ),
        (
            json!([{"old_string": "same", "new_string": "x"}, {"old_string": "f", "new_string": "f"}, {"old_string": "same", "new_string": "y"}]),
            "edits[0]",
            "edits[2]",
        ),
        (
            json!([{"old_string": "bcd", "new_string": "x"}, {"old_string": "c", "new_string": "y", "replace_all": true}]),
            "edits[0]",
            "edits[1]",
        ),
    ] {
        let error = Edit
            .execute(json!({"path": path, "edits": edits}))
            .await
            .unwrap_err();
        let ToolError::InvalidArgs { detail } = &error else {
            panic!("expected InvalidArgs, got {error:?}");
        };
        assert!(
            detail.contains(first) && detail.contains(second) && detail.contains("overlap"),
            "{detail}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[tokio::test]
async fn edit_rejects_ambiguous_argument_shapes_without_touching_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.txt");
    std::fs::write(&path, "original").unwrap();
    let edits = json!([{"old_string": "original", "new_string": "edited"}]);
    for args in [
        json!({"path": path, "old_string": "original", "new_string": "x", "edits": edits}),
        // Top-level replace_all only applies to old_string/new_string.
        json!({"path": path, "replace_all": true, "edits": edits}),
        json!({"path": path}),
        json!({"path": path, "edits": []}),
        json!({"path": path, "edits": [{"old_string": "original"}]}),
        json!({"path": path, "edits": [{"old_string": "original", "new_string": "x", "replace_all": "yes"}]}),
        json!({"path": path, "old_string": "original", "new_string": "x", "replace_all": "yes"}),
    ] {
        let error = Edit.execute(args.clone()).await.unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidArgs { .. }),
            "{args}: {error:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }
}

#[tokio::test]
async fn edits_ignore_placeholder_single_fields_and_say_so() {
    // Given: calls recorded from a model that fills every schema property, putting the real
    // replacement in edits and a placeholder in the single-replacement fields.
    for placeholder in ["x", "unused", "SHOULD NOT USE", " "] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "x status: local branch only\n").unwrap();
        let args = json!({
            "path": path,
            "edits": [{"old_string": "local branch only", "new_string": "PR #655", "replace_all": false}],
            "old_string": placeholder,
            "new_string": "",
            "replace_all": false,
        });

        // When: the edit runs.
        let result = Edit.execute(args).await.unwrap();

        // Then: only edits is applied and the result names the ignored fields.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "x status: PR #655\n",
            "{placeholder:?}"
        );
        assert!(
            result
                .content
                .contains("ignored old_string/new_string/replace_all"),
            "{}",
            result.content
        );
    }
}

#[tokio::test]
async fn edits_ignore_a_single_replacement_that_repeats_an_edit_and_say_so() {
    // Given: calls from a model that fills every property, copying a replacement from edits
    // into the single-replacement fields.
    for (edits, single) in [
        (
            json!([{"old_string": "local branch only", "new_string": "PR #655", "replace_all": false}]),
            json!({"old_string": "local branch only", "new_string": "PR #655", "replace_all": false}),
        ),
        // An absent replace_all is false on either side, and any edit may be repeated.
        (
            json!([
                {"old_string": "x status", "new_string": "y status"},
                {"old_string": "local branch only", "new_string": "PR #655"},
            ]),
            json!({"old_string": "local branch only", "new_string": "PR #655", "replace_all": false}),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "x status: local branch only\n").unwrap();
        let mut args = single.clone();
        args["path"] = json!(path);
        args["edits"] = edits.clone();

        // When: the edit runs.
        let result = Edit.execute(args).await.unwrap();

        // Then: the repeated replacement is applied once, through edits, and the result says so.
        let expected = if edits.as_array().unwrap().len() == 2 {
            "y status: PR #655\n"
        } else {
            "x status: PR #655\n"
        };
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            expected,
            "{single}"
        );
        assert!(
            result
                .content
                .contains("ignored old_string/new_string/replace_all"),
            "{}",
            result.content
        );
    }
}

#[tokio::test]
async fn edits_ignore_a_single_replacement_that_changes_nothing_and_say_so() {
    // Given: single-replacement fields that would replace a text with itself.
    for single in [
        json!({"old_string": "status", "new_string": "status", "replace_all": false}),
        json!({"old_string": "anything", "new_string": "anything", "replace_all": true}),
        json!({"old_string": "anything", "new_string": "anything"}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "x status: local branch only\n").unwrap();
        let mut args = single.clone();
        args["path"] = json!(path);
        args["edits"] = json!([{"old_string": "local branch only", "new_string": "PR #655"}]);

        // When: the edit runs.
        let result = Edit.execute(args).await.unwrap();

        // Then: only edits is applied and the result names the ignored fields.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "x status: PR #655\n",
            "{single}"
        );
        assert!(
            result
                .content
                .contains("ignored old_string/new_string/replace_all"),
            "{}",
            result.content
        );
    }
}

/// The JSON example a mixed-shape rejection shows, taken from its message.
fn example_in(message: &str) -> serde_json::Value {
    let start = message.find('{').expect("the message shows a JSON example");
    let end = message.rfind('}').expect("the example is a JSON object") + 1;
    serde_json::from_str(&message[start..end]).expect("the example is valid JSON")
}

#[tokio::test]
async fn a_placeholder_in_edits_next_to_a_real_single_replacement_is_rejected_with_a_usable_example()
 {
    // Given: a placeholder moved into edits while the real replacement fills the single fields;
    // the file contains the placeholder text, so applying edits would change it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.md");
    let original = "UNUSED\nstatus: local branch only\n";
    std::fs::write(&path, original).unwrap();
    let args = json!({
        "path": path,
        "edits": [{"old_string": "UNUSED", "new_string": "", "replace_all": false}],
        "old_string": "local branch only",
        "new_string": "PR #655",
        "replace_all": false,
    });

    // When: the edit runs.
    let error = Edit.execute(args).await.unwrap_err();

    // Then: nothing is guessed, the file is unchanged, and the message shows a call shape
    // that a model sending every property can follow.
    assert!(matches!(error, ToolError::InvalidArgs { .. }), "{error:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let message = error.to_string();
    assert!(message.contains("nothing was changed"), "{message}");
    let mut example = example_in(&message);
    for key in ["path", "edits", "old_string", "new_string", "replace_all"] {
        assert!(example.get(key).is_some(), "{key} missing from {example}");
    }
    // The example passes the schema and runs as shown on a file holding its text.
    let validator = jsonschema::validator_for(&Edit.schema()).unwrap();
    assert!(validator.is_valid(&example), "{example}");
    let old = example["edits"][0]["old_string"]
        .as_str()
        .unwrap()
        .to_owned();
    let new = example["edits"][0]["new_string"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = dir.path().join("example.txt");
    std::fs::write(&target, format!("before {old} after\n")).unwrap();
    example["path"] = json!(target);
    let result = Edit.execute(example).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        format!("before {new} after\n")
    );
    assert!(
        result
            .content
            .contains("ignored old_string/new_string/replace_all"),
        "{}",
        result.content
    );
}

#[tokio::test]
async fn edit_matches_lf_text_in_a_crlf_file_and_writes_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crlf.txt");
    std::fs::write(&path, "a\r\nb\r\nc\r\n").unwrap();
    Edit.execute(json!({"path": path, "old_string": "a\nb", "new_string": "x\ny\nz"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "x\r\ny\r\nz\r\nc\r\n"
    );
}

#[tokio::test]
async fn edit_writes_inserted_lines_as_crlf_only_in_a_crlf_only_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crlf.txt");
    std::fs::write(&path, "a\r\nb\r\nc\r\n").unwrap();
    Edit.execute(json!({"path": path, "edits": [
        {"old_string": "a", "new_string": "a\nafter a"},
        {"old_string": "b\nc", "new_string": "B\nC"},
    ]}))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "a\r\nafter a\r\nB\r\nC\r\n"
    );
    // A file that already mixes line endings has no single style to follow.
    std::fs::write(&path, "a\r\nb\nc\r\n").unwrap();
    Edit.execute(json!({"path": path, "old_string": "a", "new_string": "a\nafter a"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "a\nafter a\r\nb\nc\r\n"
    );
}

#[tokio::test]
async fn edit_preserves_a_byte_order_mark_and_untouched_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bom.txt");
    std::fs::write(&path, "\u{feff}first\r\nmiddle\nlast\r\n").unwrap();
    Edit.execute(json!({"path": path, "edits": [
        {"old_string": "first", "new_string": "FIRST"},
        {"old_string": "last", "new_string": "LAST"},
    ]}))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}FIRST\r\nmiddle\nLAST\r\n"
    );
}

#[test]
fn schema_accepts_single_and_multiple_replacements_only_in_their_documented_shape() {
    let validator = jsonschema::validator_for(&Edit.schema()).unwrap();
    for valid in [
        json!({"path": "a", "old_string": "x", "new_string": "y"}),
        json!({"path": "a", "old_string": "x", "new_string": "y", "replace_all": true}),
        json!({"path": "a", "edits": [{"old_string": "x", "new_string": "y"}, {"old_string": "z", "new_string": "", "replace_all": true}]}),
    ] {
        assert!(validator.is_valid(&valid), "{valid}");
    }
    for invalid in [
        json!({"path": "a", "edits": []}),
        json!({"path": "a", "edits": [{"old_string": "", "new_string": "y"}]}),
        json!({"path": "a", "edits": [{"old_string": "x"}]}),
        json!({"path": "a", "edits": [{"old_string": "x", "new_string": "y", "path": "b"}]}),
        json!({"path": "a", "old_string": "x", "new_string": "y", "replace_all": "yes"}),
    ] {
        assert!(!validator.is_valid(&invalid), "{invalid}");
    }
}
