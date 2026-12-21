//! Keep the actual checkout's nested rules in the Windows Git contract.
use super::*;

#[test]
fn nested_checkout_attributes_match_git_for_windows() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let write = |name: &str, data: &str| {
        let path = f.workspace.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    };
    let index = f.workspace.join(".git/index");
    let query = |command: &str, success| {
        f.execute(
            "",
            Invocation::parse(format!("git {command}")).unwrap(),
            success,
        )
    };
    let check = |command: &str| {
        let expected = f.git(&command.split_ascii_whitespace().collect::<Vec<_>>());
        let original = fs::read(&index).unwrap();
        assert_eq!(query(command, true), expected, "{command}");
        assert_eq!(fs::read(&index).unwrap(), original);
    };
    let dir = "crates/apply-patch/tests/fixtures/scenarios";
    let binary = format!("{dir}/023_preserves_crlf_line_endings/input/sample.txt");
    let text = format!("{dir}/normal/input/sample.txt");
    let nested = format!("{dir}/.gitattributes");
    let rules =
        include_str!("../../../../../crates/apply-patch/tests/fixtures/scenarios/.gitattributes")
            .replace("\r\n", "\n");
    write(
        ".gitattributes",
        &include_str!("../../../../../.gitattributes").replace("\r\n", "\n"),
    );
    write(
        "lints/.gitattributes",
        &include_str!("../../../../../lints/.gitattributes").replace("\r\n", "\n"),
    );
    write(&nested, &rules);
    let names = [&*binary, &*text, "lints/ui/tests/a.stderr", "sibling/a.txt"];
    for name in names {
        write(name, "old\r\n");
    }
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "base"]);
    assert_eq!(f.git(&["show", &format!(":{binary}")]), b"old\r\n");
    assert_eq!(f.git(&["show", &format!(":{text}")]), b"old\n");
    // An equal size still requires a content check. An index entry
    // created without stat information must compare the cleaned bytes.
    write(&text, "new\r\n");
    check("status --short");
    write(&text, "old\n");
    check("status --short");
    let oid = String::from_utf8(f.git(&["rev-parse", &format!(":{text}")])).unwrap();
    f.git(&[
        "update-index",
        "--cacheinfo",
        &format!("100644,{},{}", oid.trim(), text),
    ]);
    check("status --short");
    for name in names {
        write(name, "stage\r\n");
    }
    f.git(&["add", "."]);
    for name in names {
        write(name, "work\r\n");
    }
    write(&nested, &rules.replace('\n', "\r\n"));
    for command in [
        "ls-files",
        "status -sb",
        "diff",
        "diff --cached",
        "diff HEAD",
        "diff --cached --name-status",
        "diff -- lints",
    ] {
        check(command);
    }
    for name in [&binary, &text] {
        let expected = f.git(&["diff", "--", name]);
        let original = fs::read(&index).unwrap();
        assert_eq!(f.worker("", Some(name), true), expected);
        assert_eq!(fs::read(&index).unwrap(), original);
    }
    // An unrelated directory is absent from the selected snapshot.
    // An override within it cannot affect the selected path.
    write("lints/.gitattributes", "* filter=unknown\n");
    assert_eq!(
        f.worker("", Some(&text), true),
        f.git(&["diff", "--", &text])
    );
    query("status --short", false);
    write(&nested, &format!("{rules}# edited\n"));
    f.worker("", Some(&text), false);
    fs::remove_file(f.workspace.join(&nested)).unwrap();
    f.worker("", Some(&text), false);
    write(&nested, "* filter=unknown\n");
    f.git(&["add", &nested]);
    f.worker("", Some(&text), false);
    check("diff --cached --name-only");
}
