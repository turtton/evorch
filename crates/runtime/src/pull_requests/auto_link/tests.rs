use super::*;

fn key(number: u64) -> PullRequestKey {
    PullRequestKey::github("turtton/evorch", number).unwrap()
}

// Given: the shapes of a `gh pr create` this feature recognises
// When: the command is read
// Then: it is accepted, with the directory of a leading `cd`
#[test]
fn a_plain_gh_pr_create_is_accepted_with_its_directory() {
    let accepted = [
        (
            r#"gh pr create --base main --head feat/x --title "t" --body "b""#,
            None,
        ),
        (
            r#"cd /home/u/evorch/.worktrees/eval && gh pr create --base main --head feat/eval --title "a && b" --body-file "$TMPDIR/body.md" 2>&1"#,
            Some("/home/u/evorch/.worktrees/eval"),
        ),
        (
            r#"cd '/a b' && gh --repo o/r pr create --fill --attach "$TMPDIR/shot.png""#,
            Some("/a b"),
        ),
        (r#"gh -R o/r pr create --title x --body=y"#, None),
        (
            r#"gh --repo=o/r pr create --title="$T" --body "${B}""#,
            None,
        ),
        (r#"gh pr create --draft --fill 2>&1"#, None),
    ];
    for (command, dir) in accepted {
        let form = create_form(command).unwrap_or_else(|| panic!("{command}"));
        assert_eq!(form.dir.as_deref(), dir, "{command}");
    }
}

// Given: the real `gh pr create` of a lane worker that pipes its output through `tail`
// When: the command is read
// Then: it is refused: the pipe may drop the line that names the pull request
#[test]
fn a_pipe_is_refused_even_for_the_command_that_was_run_in_practice() {
    for command in [
        r#"cd /home/u/evorch/.worktrees/eval-trial-run-backend && gh pr create --base main --head feat/eval-trial-run-backend --title "t" --body-file $TMPDIR/pr-a-trials-body.md 2>&1 | tail -3"#,
        r#"cd /a && gh pr create --title t --body-file "$TMPDIR/b.md" 2>&1 | tail -3"#,
        r#"gh pr create --title t --body b | cat"#,
    ] {
        assert_eq!(create_form(command), None, "{command}");
    }
}

// Given: commands that are not a lone `gh pr create`
// When: they are read
// Then: each is refused, including the ones whose output could carry a copied "already exists"
//       notice from another command
#[test]
fn anything_besides_the_one_command_is_refused() {
    for command in [
        "git push && gh pr create --title t --body b",
        "gh pr create --title t --body b && echo done",
        "gh pr create --title t --body b; cat old-create.log",
        "gh pr create --base release >create.log 2>&1; cat old-create.log",
        "gh pr create --title t --body b > out.txt",
        "gh pr create --title t --body b &",
        "echo 'a pull request for branch \"x\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1' && gh pr create --title t --body b",
        "gh pr create --title t --body \"$(cat <<'EOF'\nbody\nEOF\n)\"",
        "gh pr create --title `x` --body b",
        "gh pr create --title t --body $(cat b)",
        "GH_TOKEN=x gh pr create --title t --body b",
        "env gh pr create --title t --body b",
        "sudo gh pr create --title t --body b",
        "/usr/bin/gh pr create --title t --body b",
        "(gh pr create --title t --body b)",
        "gh pr create --title t --body b # comment",
        "gh pr create --title t --body \"unterminated",
        "gh pr create --title t\n--body b",
        "gh pr view 1",
        "gh pr create --title t --body b 2>&1 extra",
        "gh pr create --title t 2>&1x",
        "gh auth login && gh pr create --title t --body b",
        "gh pr checkout 1 && gh pr create",
    ] {
        assert_eq!(create_form(command), None, "{command}");
    }
}

// Given: `cd` forms that do not say for certain which directory the call ran in
// When: they are read
// Then: each is refused
#[test]
fn only_a_literal_absolute_cd_without_dots_is_accepted() {
    for command in [
        "cd worktree && gh pr create --title t --body b",
        "cd ./a && gh pr create --title t --body b",
        "cd /a/../b && gh pr create --title t --body b",
        "cd /a/./b && gh pr create --title t --body b",
        "cd /a//b && gh pr create --title t --body b",
        "cd \"$WT\" && gh pr create --title t --body b",
        "cd /a/$X && gh pr create --title t --body b",
        "cd ~/a && gh pr create --title t --body b",
        "cd /a || gh pr create --title t --body b",
        "cd /a; gh pr create --title t --body b",
        "cd /a && cd /b && gh pr create --title t --body b",
        "cd && gh pr create --title t --body b",
        "cd /a /b && gh pr create --title t --body b",
    ] {
        assert_eq!(create_form(command), None, "{command}");
    }
}

// Given: options that start an editor or a browser, print instead of creating or ask for help
// When: they are read, alone or in a short cluster
// Then: the call is refused
#[test]
fn options_that_do_not_create_without_a_person_are_refused() {
    for option in [
        "--help",
        "-h",
        "--dry-run",
        "--dry-run=true",
        "--web",
        "-w",
        "--editor",
        "-e",
        "--fill-verbose",
        "-fw",
        "-df",
    ] {
        let command = format!("gh pr create --title t --body b {option}");
        let expected = !matches!(option, "-df");
        assert_eq!(create_form(&command).is_none(), expected, "{command}");
    }
}

// Given: a variable that expands in a place where it could itself become an option
// When: the command is read
// Then: it is refused; as the value of an option that takes one it is accepted
#[test]
fn a_variable_is_accepted_only_as_the_value_of_an_option() {
    for command in [
        r#"gh pr create --title t --body b "$FLAGS""#,
        r#"gh pr create --title t --body b $FLAGS"#,
        r#"gh pr create --draft "$X""#,
        r#"gh pr create --title t --body "$B" "${EXTRA}""#,
        r#"gh pr create --title "$T" --draft "$X""#,
        r#"gh pr create "$X" --title t"#,
        r#"gh pr create --title t --body b -R "$REPO""#,
        r#"gh "$X" pr create --title t --body b"#,
        r#"gh pr create --title t --body b --web="$X""#,
        r#"gh pr create --title t --body b "$X=--web""#,
    ] {
        assert_eq!(create_form(command), None, "{command}");
    }
    for command in [
        r#"gh pr create --title "$T" --body "$B""#,
        r#"gh pr create --title "x $T" --body-file "$TMPDIR/b.md""#,
        r#"gh pr create --title "$T" -b "${B}""#,
        r#"gh pr create --title=prefix"$T" --body-file="$F""#,
    ] {
        assert!(create_form(command).is_some(), "{command}");
    }
}

fn exists(head: &str, base: &str, url: &str) -> String {
    format!("a pull request for branch \"{head}\" into branch \"{base}\" already exists:\n{url}\n")
}

// Given: the output of a `gh pr create`
// When: it is analysed
// Then: the one pull request it names comes back, with the "already exists" notice when that
//       line directly precedes the address
#[test]
fn the_one_pull_request_of_an_output_comes_back_with_its_notice() {
    let created = "\nCreating pull request for feat/x into main in turtton/evorch\n\nhttps://github.com/turtton/evorch/pull/7\n";
    assert_eq!(analyze_created_output(created), Some((key(7), None)));

    let existing = exists("feat/x", "main", "https://github.com/turtton/evorch/pull/7");
    assert_eq!(
        analyze_created_output(&existing),
        Some((
            key(7),
            Some(ExistsNotice {
                head: "feat/x".into(),
                base: "main".into()
            })
        ))
    );
    let fork = exists(
        "alice:feat/x",
        "main",
        "https://github.com/turtton/evorch/pull/7",
    )
    .replace('\n', "\r\n");
    assert_eq!(
        analyze_created_output(&fork).unwrap().1,
        Some(ExistsNotice {
            head: "alice:feat/x".into(),
            base: "main".into()
        })
    );
}

// Given: outputs that do not name exactly one pull request, or whose notice is not exactly the
//        one `gh` prints directly before the address
// When: they are analysed
// Then: nothing is returned, or no notice
#[test]
fn an_output_with_none_or_several_pull_requests_or_a_loose_notice_is_not_trusted() {
    assert_eq!(analyze_created_output("nothing here\n"), None);
    assert_eq!(
        analyze_created_output("https://github.com/o/r/pull/1\nhttps://github.com/o/r/pull/2\n"),
        None
    );
    let repeated = "https://github.com/o/r/pull/1\nsee https://github.com/o/r/pull/1 again\n";
    assert_eq!(
        analyze_created_output(repeated),
        Some((PullRequestKey::github("o/r", 1).unwrap(), None))
    );
    for text in [
        "a pull request for branch \"x\" into branch \"main\" already exists:\n\nhttps://github.com/o/r/pull/1\n",
        "a pull request for branch \"x\" into branch \"main\" already exists: https://github.com/o/r/pull/1\n",
        "a pull request for branch \"\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1\n",
        "a pull request for branch \"a\\\"b\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1\n",
        "  a pull request for branch \"x\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1\n",
        "a pull request for branch \"x\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1 \n",
    ] {
        assert_eq!(
            analyze_created_output(text).map(|(_, notice)| notice),
            Some(None),
            "{text}"
        );
    }
}
