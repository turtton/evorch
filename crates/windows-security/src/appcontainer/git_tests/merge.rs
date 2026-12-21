//! Exercise the shell parser, private snapshot and installed worker together.
use super::*;

#[test]
fn isolated_diff_selects_the_recorded_second_parent_of_a_merge() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        let id = |args: &[&str]| String::from_utf8(f.git(args)).unwrap().trim().to_owned();
        let make = |value: &str, parents: &[&str]| {
            fs::write(f.workspace.join("item"), format!("{value}\n")).unwrap();
            f.git(&["add", "item"]);
            let tree = id(&["write-tree"]);
            let mut args = vec!["commit-tree", &tree, "-m", value];
            for &parent in parents {
                args.extend(["-p", parent]);
            }
            id(&args)
        };
        let first = make("first", &[]);
        let second = make("second", &[]);
        let third = make("third", &[]);
        let merge = make("merge", &[&first, &second, &third]);
        f.git(&["update-ref", "HEAD", &merge]);
        let check = |command: &str| {
            let expected = f.git(&command.split_ascii_whitespace().collect::<Vec<_>>());
            assert!(!expected.is_empty());
            let invocation = Invocation::shell(format!("git {command}")).unwrap();
            assert_eq!(
                f.execute("", invocation, true),
                expected,
                "{format} {command}"
            );
        };
        check("diff HEAD^2 HEAD");
        check("diff --name-status HEAD^2 HEAD");
        let next = make("later", &[&merge]);
        f.git(&["update-ref", "--no-deref", "HEAD", &next]);
        f.git(&["repack", "-ad"]);
        check("diff HEAD~1^2 HEAD -- item");
        check("diff --minimal --stat HEAD~1^2 HEAD");
        let wrong = Invocation::shell("git diff HEAD^2 HEAD".into()).unwrap();
        f.execute("", wrong, false);
    }
}
