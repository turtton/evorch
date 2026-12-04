use super::*;

fn edit(start: usize, end: usize, original: &str, text: &str) -> FileEditRange {
    FileEditRange {
        start,
        end,
        original: original.into(),
        text: text.into(),
    }
}

#[test]
fn edits_apply_only_to_the_bytes_they_name() {
    let content = "one\n\ntwo\n\nthree\n";
    let edits = [edit(5, 10, "two\n\n", ""), edit(10, 10, "", "inserted\n\n")];
    assert_eq!(
        apply_edits(content, &edits).as_deref(),
        Some("one\n\ninserted\n\nthree\n")
    );
    // A range over other bytes, a range past the end, and overlapping ranges produce nothing.
    assert_eq!(apply_edits(content, &[edit(5, 8, "xyz", "")]), None);
    assert_eq!(apply_edits(content, &[edit(14, 40, "x", "")]), None);
    assert_eq!(
        apply_edits(
            content,
            &[edit(0, 5, "one\n\n", ""), edit(3, 5, "\n\n", "")]
        ),
        None
    );
}

#[test]
fn a_draft_is_well_formed_only_with_ordered_ranges_and_the_right_hashes() {
    let hash = content_hash(b"x");
    let target = FileTarget {
        scope: FileScope::Project,
        kind: FileKind::Skill,
        key: "skill:a".into(),
        label: "skill a".into(),
        path: "/r/.agents/skills/a/SKILL.md".into(),
    };
    let draft = |edits: Vec<FileEditRange>, after: Option<String>| FileProposalDraft {
        target: target.clone(),
        base_hash: hash.clone(),
        after_hash: after,
        edits,
        evidence: Vec::new(),
    };
    assert!(draft(vec![edit(0, 3, "abc", "")], Some(hash.clone())).well_formed(false));
    assert!(draft(Vec::new(), None).well_formed(true));
    // An advisory carries no edit and no result; an edit carries both.
    assert!(!draft(vec![edit(0, 3, "abc", "")], None).well_formed(true));
    assert!(!draft(Vec::new(), Some(hash.clone())).well_formed(false));
    // A no-op, out-of-order ranges and a short hash are not edits.
    assert!(!draft(vec![edit(0, 3, "abc", "abc")], Some(hash.clone())).well_formed(false));
    assert!(
        !draft(
            vec![edit(4, 5, "d", ""), edit(0, 3, "abc", "")],
            Some(hash.clone())
        )
        .well_formed(false)
    );
    assert!(!draft(vec![edit(0, 3, "abc", "")], Some("abc".into())).well_formed(false));
}
