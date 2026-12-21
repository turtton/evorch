use super::*;
use std::path::{Path, PathBuf};

fn index(paths: &[&str], skills: &[(&str, &str)]) -> MentionIndex {
    let files: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
    MentionIndex::from_parts(
        None,
        &files,
        skills
            .iter()
            .map(|(name, description)| ((*name).to_owned(), (*description).to_owned())),
    )
}

fn labels(index: &MentionIndex, input: &str) -> Vec<String> {
    let mention = mention_at(input, input.len()).expect("mention");
    index
        .complete(&mention)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

/// The `(name, description)` pairs the core lists for a mention.
fn skill_registry(root: &Path, skills: &[(&str, &str)]) -> Vec<(String, String)> {
    let dir = root.join(".agents/evorch/skills");
    for (name, body) in skills {
        std::fs::create_dir_all(dir.join(name)).expect("skill dir");
        std::fs::write(
            dir.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} skill\n---\n{body}\n"),
        )
        .expect("SKILL.md");
    }
    skills
        .iter()
        .map(|(name, _)| ((*name).to_owned(), format!("{name} skill")))
        .collect()
}

fn build(
    root: &Path,
    allowed: &[PathBuf],
    skills: &[(String, String)],
    repo_skills: bool,
) -> MentionIndex {
    build_within(root, allowed, skills, repo_skills, MAX_INDEXED_PATHS)
}

fn build_within(
    root: &Path,
    allowed: &[PathBuf],
    skills: &[(String, String)],
    repo_skills: bool,
    limit: usize,
) -> MentionIndex {
    MentionIndex::index_within(root, allowed, skills.iter().cloned(), repo_skills, limit)
}

fn git_init(root: &Path) {
    let mut init = std::process::Command::new("git");
    for variable in GIT_LOCAL_ENV {
        init.env_remove(variable);
    }
    let status = init
        .args(["init", "--quiet"])
        .current_dir(root)
        .status()
        .expect("git init");
    assert!(status.success());
}

fn write_files(root: &Path, paths: &[&str]) {
    for path in paths {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, "").expect("file");
    }
}

fn base_of(directory: &Path) -> String {
    slash_path(directory.to_str().expect("utf-8 temp path"))
}

fn values(index: &MentionIndex) -> Vec<(CompletionKind, String)> {
    index
        .entries
        .iter()
        .map(|entry| (entry.kind, entry.value.clone()))
        .collect()
}

#[test]
fn git_index_honours_gitignore_and_lists_untracked_files() {
    let temp = tempfile::tempdir().expect("root");
    let root = temp.path();
    git_init(root);
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::create_dir_all(root.join("build")).expect("build");
    std::fs::write(root.join(".gitignore"), "build/\n").expect("ignore");
    std::fs::write(root.join("src/lib.rs"), "").expect("lib");
    std::fs::write(root.join("build/out.bin"), "").expect("out");

    let index = build(root, &[], &skill_registry(root, &[("lint", "body")]), true);

    let values: Vec<_> = index
        .entries
        .iter()
        .map(|entry| (entry.kind, entry.value.as_str()))
        .collect();
    assert_eq!(
        values,
        [
            (CompletionKind::Dir, ".agents"),
            (CompletionKind::Dir, ".agents/evorch"),
            (CompletionKind::Dir, ".agents/evorch/skills"),
            (CompletionKind::Dir, ".agents/evorch/skills/lint"),
            (CompletionKind::Dir, "src"),
            (CompletionKind::File, ".agents/evorch/skills/lint/SKILL.md"),
            (CompletionKind::File, ".gitignore"),
            (CompletionKind::File, "src/lib.rs"),
            (CompletionKind::Skill, "lint"),
        ]
    );
}

#[test]
fn non_git_index_walks_the_tree_skipping_build_output() {
    let temp = tempfile::tempdir().expect("root");
    let root = temp.path();
    for path in ["src/lib.rs", "target/debug/app", "node_modules/x/index.js"] {
        std::fs::create_dir_all(root.join(path).parent().expect("parent")).expect("dir");
        std::fs::write(root.join(path), "").expect("file");
    }
    let index = build(root, &[], &skill_registry(root, &[]), true);
    let values: Vec<_> = index
        .entries
        .iter()
        .map(|entry| entry.value.as_str())
        .collect();
    assert_eq!(values, ["src", "src/lib.rs"]);
}

#[test]
fn allowed_directories_complete_to_absolute_paths() {
    // Given: a project file plus an allowed directory outside the project.
    let mut index = index(&["src/main.rs"], &[("share", "skill")]);
    index.add_allowed_directory(
        Path::new("/work/shared-lib"),
        &["src/util.rs".into(), "README.md".into()],
    );

    // Then: an empty query lists the allowed directory next to the project root entries.
    assert_eq!(
        labels(&index, "@"),
        ["@/work/shared-lib/", "@share", "@src/"]
    );
    // Then: its folder name or a file name finds entries, inserted as absolute paths.
    assert_eq!(
        labels(&index, "@shared"),
        [
            "@/work/shared-lib/",
            "@/work/shared-lib/src/",
            "@/work/shared-lib/README.md",
            "@/work/shared-lib/src/util.rs"
        ]
    );
    let util = &index.complete(&mention_at("@util", 5).expect("mention"))[0];
    assert_eq!(
        (util.replacement.as_str(), util.detail.as_str()),
        ("@/work/shared-lib/src/util.rs ", "allowed file")
    );
    // Then: an accepted folder keeps browsing by its absolute path, direct children first.
    assert_eq!(
        labels(&index, "@/work/shared-lib/"),
        [
            "@/work/shared-lib/src/",
            "@/work/shared-lib/README.md",
            "@/work/shared-lib/src/util.rs"
        ]
    );
    // Then: the absolute prefix alone does not make every allowed file match.
    assert_eq!(labels(&index, "@work"), Vec::<String>::new());
}

#[test]
fn build_shares_one_path_budget_with_allowed_directories() {
    // Given: two project files, and three files beside build output in an allowed directory.
    let project = tempfile::tempdir().expect("project");
    let shared = tempfile::tempdir().expect("shared");
    write_files(project.path(), &["src/lib.rs", "src/main.rs"]);
    write_files(
        shared.path(),
        &["docs/a.md", "docs/b.md", "docs/c.md", "target/out"],
    );
    let skills = skill_registry(project.path(), &[]);
    let allowed = [shared.path().to_owned()];
    let base = base_of(shared.path());
    let build = |limit| build_within(project.path(), &allowed, &skills, true, limit);
    let files = |index: &MentionIndex| -> Vec<String> {
        index
            .entries
            .iter()
            .filter(|entry| entry.kind == CompletionKind::File)
            .map(|entry| entry.value.clone())
            .collect()
    };

    // When: the limit fits all five files exactly.
    let index = build(5);
    // Then: each is indexed once, project paths first, and build output is skipped.
    assert_eq!(
        values(&index),
        [
            (CompletionKind::Dir, "src".to_owned()),
            (CompletionKind::File, "src/lib.rs".to_owned()),
            (CompletionKind::File, "src/main.rs".to_owned()),
            (CompletionKind::Dir, base.clone()),
            (CompletionKind::Dir, format!("{base}/docs")),
            (CompletionKind::File, format!("{base}/docs/a.md")),
            (CompletionKind::File, format!("{base}/docs/b.md")),
            (CompletionKind::File, format!("{base}/docs/c.md")),
        ]
    );
    assert_eq!(index.allowed, allowed);

    // When: the limit is one short.
    let listed = files(&build(4));
    // Then: the allowed directory gets only what the project left.
    assert_eq!(listed.len(), 4);
    assert_eq!(listed[..2], ["src/lib.rs", "src/main.rs"]);
    assert!(
        listed[2..]
            .iter()
            .all(|file| file.starts_with(&format!("{base}/docs/")))
    );

    // When: the project takes the whole limit, or more.
    for limit in [2, 1] {
        let index = build(limit);
        // Then: no allowed file fits, yet the allowed folder itself can still be mentioned.
        let listed = files(&index);
        assert_eq!(listed.len(), limit);
        assert!(listed.iter().all(|file| file.starts_with("src/")));
        assert!(
            index
                .entries
                .iter()
                .any(|entry| entry.kind == CompletionKind::Dir && entry.value == base)
        );
    }
}

#[test]
fn allowed_directory_containing_the_project_leaves_project_files_relative() {
    for git in [false, true] {
        // Given: an allowed directory whose subfolder is the project root.
        let temp = tempfile::tempdir().expect("temp");
        let shared = temp.path().join("shared");
        let project = shared.join("app");
        write_files(&shared, &["app/src/lib.rs", "notes.md"]);
        if git {
            git_init(&shared);
        }
        let base = base_of(&shared);

        // When: the limit fits the two distinct files exactly.
        let index = build_within(
            &project,
            std::slice::from_ref(&shared),
            &skill_registry(&project, &[]),
            true,
            2,
        );

        // Then: project files stay relative, neither repeated nor charged under the allowed directory.
        assert_eq!(
            values(&index),
            [
                (CompletionKind::Dir, "src".to_owned()),
                (CompletionKind::File, "src/lib.rs".to_owned()),
                (CompletionKind::Dir, base.clone()),
                (CompletionKind::File, format!("{base}/notes.md")),
            ],
            "git: {git}"
        );
    }
}

#[test]
fn nested_duplicate_and_missing_allowed_directories_add_each_path_once() {
    // Given: an allowed directory added before its parent, a duplicate, and a missing one.
    let project = tempfile::tempdir().expect("project");
    let temp = tempfile::tempdir().expect("temp");
    let outer = temp.path().join("outer");
    let inner = outer.join("inner");
    write_files(project.path(), &["src/lib.rs"]);
    write_files(&outer, &["inner/deep.md", "top.md"]);
    let allowed = [
        inner,
        temp.path().join("missing"),
        outer.clone(),
        outer.clone(),
    ];
    let base = base_of(&outer);

    // When: the limit fits the three distinct files exactly.
    let index = build_within(
        project.path(),
        &allowed,
        &skill_registry(project.path(), &[]),
        true,
        3,
    );

    // Then: the nested directory lists its own files, which the parent skips,
    // so no path is listed twice.
    assert_eq!(
        values(&index),
        [
            (CompletionKind::Dir, "src".to_owned()),
            (CompletionKind::File, "src/lib.rs".to_owned()),
            (CompletionKind::Dir, format!("{base}/inner")),
            (CompletionKind::File, format!("{base}/inner/deep.md")),
            (CompletionKind::Dir, base.clone()),
            (CompletionKind::File, format!("{base}/top.md")),
        ]
    );
    // Then: the nested folder is found by its name, and browsed like any allowed directory.
    assert_eq!(labels(&index, "@inner")[0], format!("@{base}/inner/"));
    assert!(labels(&index, "@").contains(&format!("@{base}/inner/")));
    // Then: the index keeps the list it was built for, so that list does not look stale.
    assert_eq!(index.allowed, allowed);
    assert!(index.is_built_for(project.path(), &allowed, true));
}

#[test]
fn a_nested_allowed_directory_completes_where_its_parent_lists_none_of_it() {
    // Each way the parent's listing leaves the nested directory out.
    for case in ["ignored by git", "own repository", "skipped folder"] {
        // Given: a nested allowed directory with a file two levels down.
        let project = tempfile::tempdir().expect("project");
        let temp = tempfile::tempdir().expect("temp");
        let outer = temp.path().join("outer");
        let inner = outer.join(if case == "skipped folder" {
            "target"
        } else {
            "inner"
        });
        write_files(project.path(), &["src/lib.rs"]);
        write_files(&outer, &["top.md"]);
        write_files(&inner, &["sub/deep.md"]);
        match case {
            "ignored by git" => {
                git_init(&outer);
                std::fs::write(outer.join(".gitignore"), "inner/\n").expect("ignore");
            }
            "own repository" => {
                git_init(&outer);
                git_init(&inner);
            }
            _ => {}
        }
        let skills = skill_registry(project.path(), &[]);
        let deep = format!("@{}/sub/deep.md ", base_of(&inner));
        let top = format!("@{}/top.md ", base_of(&outer));

        // When: it is approved alone, then with its parent added after it (or listed before it).
        for allowed in [
            vec![inner.clone()],
            vec![inner.clone(), outer.clone()],
            vec![outer.clone(), inner.clone()],
        ] {
            let index = build(project.path(), &allowed, &skills, true);
            let first = |query: &str| {
                index
                    .complete(&mention_at(query, query.len()).expect("mention"))
                    .first()
                    .map(|item| item.replacement.clone())
            };

            // Then: its file is found by name and inserted as an absolute path.
            assert_eq!(first("@deep").as_ref(), Some(&deep), "{case}: {allowed:?}");
            // Then: the parent's own files complete too, and no path is listed twice.
            if allowed.contains(&outer) {
                assert_eq!(first("@top").as_ref(), Some(&top), "{case}: {allowed:?}");
            }
            let listed = values(&index);
            let distinct: BTreeSet<_> = listed.iter().map(|(_, value)| value).collect();
            assert_eq!(distinct.len(), listed.len(), "{case}: {allowed:?}");
        }
    }
}

#[test]
fn only_allowed_directories_are_walked_when_their_repository_ignores_them() {
    // Given: a repository that ignores a folder holding a file.
    let temp = tempfile::tempdir().expect("temp");
    let repo = temp.path().join("repo");
    let ignored = repo.join("ignored");
    write_files(&ignored, &["notes.md"]);
    git_init(&repo);
    std::fs::write(repo.join(".gitignore"), "ignored/\n").expect("ignore");
    let elsewhere = tempfile::tempdir().expect("project");
    write_files(elsewhere.path(), &["src/lib.rs"]);

    // When: the folder is the project root, it keeps git's listing, which is empty.
    let project = build(&ignored, &[], &skill_registry(&ignored, &[]), true);
    assert!(values(&project).is_empty());

    // When: the folder is approved as an allowed directory, it is walked instead.
    let approved = build(
        elsewhere.path(),
        std::slice::from_ref(&ignored),
        &skill_registry(elsewhere.path(), &[]),
        true,
    );
    assert!(values(&approved).contains(&(
        CompletionKind::File,
        format!("{}/notes.md", base_of(&ignored))
    )));
}

#[test]
fn retain_allowed_drops_only_entries_outside_the_kept_directories() {
    // Given: project entries plus two allowed directories, one named like a prefix of the other.
    let root = Path::new("/work/app");
    let mut index = index(&["src/main.rs"], &[("share", "skill")]);
    index.add_allowed_directory(Path::new("/work/lib"), &["a.rs".into()]);
    index.add_allowed_directory(Path::new("/work/lib-old"), &["b.rs".into()]);
    let built: Vec<PathBuf> = vec!["/work/lib".into(), "/work/lib-old".into()];
    index.root = Some(root.to_owned());
    index.allowed = built.clone();
    index.retained = built.clone();
    let project = [
        (CompletionKind::Dir, "src".to_owned()),
        (CompletionKind::File, "src/main.rs".to_owned()),
        (CompletionKind::Skill, "share".to_owned()),
    ];
    assert!(index.is_built_for(root, &built, false));
    assert!(!labels(&index, "@lib-old").is_empty());

    // When: `/work/lib-old` is revoked as another directory is approved.
    let current: Vec<PathBuf> = vec!["/work/new".into(), "/work/lib".into()];
    index.retain_allowed(&current);
    // Then: only the revoked entries go; the new directory waits for a rebuild.
    assert_eq!(index.retained, [PathBuf::from("/work/lib")]);
    assert_eq!(
        values(&index)[project.len()..],
        [
            (CompletionKind::Dir, "/work/lib".to_owned()),
            (CompletionKind::File, "/work/lib/a.rs".to_owned()),
        ]
    );
    assert!(labels(&index, "@lib-old").is_empty());
    // Then: the index still names the list it was built for, so it is due a
    // rebuild for the current list, the kept part alone, or the original list
    // if the revoked directory is approved again before a rebuild lands.
    assert_eq!(index.allowed, built);
    assert!(!index.is_built_for(root, &built, false));
    assert!(!index.is_built_for(root, &current, false));
    assert!(!index.is_built_for(root, &["/work/lib".into()], false));
    // Then: dropping nothing more leaves it as it is.
    let before = index.clone();
    index.retain_allowed(&current);
    assert_eq!(index, before);

    // When: nothing stays approved.
    index.retain_allowed(&[]);
    // Then: project entries and skills remain.
    assert!(index.retained.is_empty());
    assert_eq!(values(&index), project);
    assert!(!index.is_built_for(root, &[], false));

    // Given: a parent and the nested allowed directory it leaves to list its own files.
    let mut nested = MentionIndex::default();
    nested.add_allowed_directory(Path::new("/work/outer"), &["top.md".into()]);
    nested.add_allowed_directory(Path::new("/work/outer/inner"), &["deep.md".into()]);
    nested.allowed = vec!["/work/outer/inner".into(), "/work/outer".into()];
    nested.retained = nested.allowed.clone();
    // When: the parent is revoked but the nested directory stays.
    nested.retain_allowed(&["/work/outer/inner".into()]);
    // Then: the nested directory keeps its entries, named as if listed alone.
    let mut alone = MentionIndex::default();
    alone.add_allowed_directory(Path::new("/work/outer/inner"), &["deep.md".into()]);
    assert_eq!(nested.entries, alone.entries);
    assert_eq!(labels(&nested, "@"), ["@/work/outer/inner/"]);
}

#[cfg(windows)]
#[test]
fn windows_mentions_keep_native_roots_and_insert_drive_paths() {
    let shared = PathBuf::from(r"\\?\C:\資料\lib");
    let sibling = PathBuf::from(r"C:\資料\lib-old");
    let mut index = index(&["src/lib.rs"], &[(r"doc\skill", "description")]);
    index.add_allowed_directory(&shared, &["src/手順.md".into()]);
    index.add_allowed_directory(&sibling, &["external.md".into()]);
    index.allowed = vec![shared.clone(), sibling.clone()];
    index.retained = index.allowed.clone();
    for draft in [r"質問 @C:\資料\lib\src\手", r"質問 @\\?\C:\資料\lib\src\手"] {
        let query = mention_at(draft, draft.len()).unwrap();
        let items = index.complete(&query);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "@C:/資料/lib/src/手順.md");
        assert_eq!(items[0].replacement, "@C:/資料/lib/src/手順.md ");
        assert_eq!(items[0].range, "質問 ".len()..draft.len());
    }
    assert_eq!(labels(&index, r"@src\li"), ["@src/lib.rs"]);
    assert_eq!(labels(&index, r"@doc\skill"), [r"@doc\skill"]);
    assert_eq!(
        labels(&index, r"@C:\資料\lib\src\"),
        ["@C:/資料/lib/src/手順.md"]
    );
    index.retain_allowed(std::slice::from_ref(&shared));
    assert_eq!(index.retained, [shared]);
    assert!(labels(&index, "@external").is_empty());
    assert_eq!(labels(&index, "@手順"), ["@C:/資料/lib/src/手順.md"]);
    index.add_allowed_directory(Path::new(r"\\?\D:\"), &["name.rs".into()]);
    assert_eq!(labels(&index, r"@D:\"), ["@D:/", "@D:/name.rs"]);
    assert!(!labels(&index, "@D:").contains(&"@D://".into()));
}

#[cfg(windows)]
#[test]
fn windows_mentions_exclude_the_project_even_with_a_verbatim_root() {
    let temp = tempfile::tempdir().unwrap();
    let shared = temp.path().join("shared");
    let project = shared.join("project");
    write_files(&shared, &["project/main.rs", "notes.md"]);
    let canonical = shared.canonicalize().unwrap();
    let shared = comparable(&canonical).to_owned();
    let project = project.canonicalize().unwrap();
    for from_git in [false, true] {
        if from_git {
            git_init(&shared);
        }
        let allowed = [shared.clone(), canonical.clone()];
        let index = build(&project, &allowed, &[], false);
        assert_eq!(index.root.as_ref().unwrap(), &project);
        assert_eq!(index.allowed, allowed);
        let base = base_of(&shared);
        assert_eq!(
            values(&index),
            [
                (CompletionKind::File, "main.rs".into()),
                (CompletionKind::Dir, base.clone()),
                (CompletionKind::File, format!("{base}/notes.md"))
            ]
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_file_mentions_skip_junctions_in_both_listings() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    write_files(&project, &["kept.rs", "target/generated.rs", ".gitignore"]);
    std::fs::write(project.join(".gitignore"), "target/\n").unwrap();
    write_files(
        temp.path(),
        &["outside/other.rs", "outside/subdirectory/deep.rs"],
    );
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
    let status = std::process::Command::new(system)
        .current_dir(temp.path())
        .args(["/d", "/c", "mklink", "/j", r"project\alias", "outside"])
        .status()
        .unwrap();
    assert!(status.success());
    let alias = project.join("alias");
    assert!(alias.join("other.rs").is_file());
    assert!(!windows::listed_file(&project, "alias/other.rs"));
    assert!(!windows::listed_file(&project, "../outside/other.rs"));
    for from_git in [false, true] {
        if from_git {
            git_init(&project);
        }
        assert_eq!(
            list_files(&project, &[], 10, false),
            [".gitignore", "kept.rs"]
        );
        assert!(list_files(&alias, &[], 10, false).is_empty());
        assert!(list_files(&alias, &[], 10, true).is_empty());
        assert!(list_files(&alias.join("subdirectory"), &[], 10, false).is_empty());
        assert!(list_files(&alias.join("subdirectory"), &[], 10, true).is_empty());
    }
    std::fs::remove_dir(alias).unwrap();
}
