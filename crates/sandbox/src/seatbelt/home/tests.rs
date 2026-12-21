use std::fs;
use std::path::{Path, PathBuf};

use super::{HomeLink, apply_links, plan_links, protected_paths};
use crate::boundary::{LivePaths, PathAccess, SandboxBoundary};
use crate::error::SandboxError;

/// A canonical fixture with a host HOME, a workspace and a scratch.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self { _dir: dir, root }
    }

    fn made(&self, relative: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn boundary(&self, workspace: &Path) -> SandboxBoundary {
        let mut boundary = SandboxBoundary::new(workspace.to_owned()).without_tool_caches();
        boundary.host_home = Some(self.root.join("home"));
        boundary
    }

    fn links(&self, boundary: &SandboxBoundary) -> Result<Vec<HomeLink>, SandboxError> {
        let scratch = self.made("scratch");
        plan_links(
            &boundary.mount_plan(Some(&scratch), false).mounts,
            Path::exists,
        )
    }
}

fn link(relative: &str, target: &Path) -> HomeLink {
    HomeLink {
        relative: relative.into(),
        target: target.to_owned(),
    }
}

// Given: an allowed directory below the host HOME, with the workspace inside it / When: the links
// are planned / Then: one link stands for the directory; the workspace, reached through it at the
// same host path, gets none of its own.
#[test]
fn an_allowed_home_directory_is_one_link_that_also_reaches_what_is_inside() {
    let fixture = Fixture::new();
    let project = fixture.made("home/src/project");
    let workspace = fixture.made("home/src/project/ws");
    let boundary = fixture
        .boundary(&workspace)
        .with_allowed(LivePaths::new(vec![project.clone()]), PathAccess::ReadWrite);
    assert_eq!(
        fixture.links(&boundary).unwrap(),
        vec![link("src/project", &project)]
    );
}

// Given: a Cargo home with some of its caches present / When: the links are planned / Then: each
// present cache gets a link at its place in the private Cargo home, and an absent one none.
#[test]
fn present_tool_caches_are_linked_and_absent_ones_are_left_out() {
    let fixture = Fixture::new();
    let workspace = fixture.made("ws");
    let cargo = fixture.made("home/.cargo");
    let index = fixture.made("home/.cargo/registry/index");
    let bin = fixture.made("home/.cargo/bin");
    let boundary = fixture.boundary(&workspace).cargo_cache(&cargo);
    assert_eq!(
        fixture.links(&boundary).unwrap(),
        vec![
            link(".cargo/bin", &bin),
            link(".cargo/registry/index", &index)
        ]
    );
}

// Given: a custom Cargo home whose registry sources alias `~/.cargo/registry/src`, and an allowed
// directory below the real `~/.cargo/registry/src` / When: the links are planned / Then: the
// layout needs an overlay, which one link cannot give, and is refused naming both aliases.
#[test]
fn an_explicit_mirror_inside_a_cache_alias_is_refused() {
    let fixture = Fixture::new();
    let workspace = fixture.made("ws");
    let custom = fixture.made("home/custom");
    fixture.made("home/custom/registry/src");
    let inner = fixture.made("home/.cargo/registry/src/sub");
    let boundary = fixture
        .boundary(&workspace)
        .cargo_cache(&custom)
        .with_allowed(LivePaths::new(vec![inner]), PathAccess::ReadWrite);
    let Err(SandboxError::InvalidSpec { detail }) = fixture.links(&boundary) else {
        panic!("an overlay layout was not refused");
    };
    assert!(
        detail.contains("~/.cargo/registry/src/sub") && detail.contains("~/.cargo/registry/src "),
        "{detail}"
    );
}

// Given: links at two depths / When: the protected paths are listed / Then: each link and each
// directory between HOME and a link is listed once, and HOME itself is not.
#[test]
fn every_link_and_its_parents_below_home_are_protected() {
    let home = Path::new("/scratch/home");
    let links = [
        link(".cargo/registry/index", Path::new("/h/i")),
        link(".cargo/bin", Path::new("/h/b")),
        link("src", Path::new("/h/s")),
    ];
    assert_eq!(
        protected_paths(home, &links),
        [
            ".cargo",
            ".cargo/bin",
            ".cargo/registry",
            ".cargo/registry/index",
            "src"
        ]
        .map(|relative| home.join(relative))
    );
}

fn target(path: &Path) -> PathBuf {
    fs::read_link(path).unwrap()
}

// Given: an empty private HOME, then a stale link from an earlier declaration / When: links are
// applied twice / Then: missing parents are created, a link is put in place once, and a link with
// another target is replaced.
#[test]
fn links_are_put_in_place_and_a_stale_link_is_replaced() {
    let fixture = Fixture::new();
    let home = fixture.made("scratch/home");
    let first = fixture.made("a");
    let second = fixture.made("b");
    apply_links(&home, &[link(".cargo/registry/index", &first)], &mut |_| {}).unwrap();
    assert_eq!(target(&home.join(".cargo/registry/index")), first);
    apply_links(&home, &[link(".cargo/registry/index", &first)], &mut |_| {}).unwrap();
    apply_links(
        &home,
        &[link(".cargo/registry/index", &second)],
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(target(&home.join(".cargo/registry/index")), second);
}

// Given: a regular file in the place of a link, a parent replaced by a link to a directory outside,
// and a parent that is a file / When: links are applied / Then: each fails the wrap, and nothing is
// created through the link or in the file's place.
#[test]
fn an_unexpected_entry_on_the_way_fails_and_nothing_is_changed_through_it() {
    let fixture = Fixture::new();
    let home = fixture.made("scratch/home");
    let outside = fixture.made("outside");
    let elsewhere = fixture.made("elsewhere");
    fs::write(home.join("file"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, home.join("linked")).unwrap();
    fs::write(home.join("plain"), "x").unwrap();
    for relative in ["file", "linked/sub/x", "plain/x"] {
        let result = apply_links(&home, &[link(relative, &elsewhere)], &mut |_| {});
        assert!(
            matches!(result, Err(SandboxError::InvalidSpec { .. })),
            "{relative}: {result:?}"
        );
    }
    assert_eq!(fs::read_to_string(home.join("file")).unwrap(), "x");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

// Given: a process that renames a parent of the link while the host walks to it / When: links are
// applied / Then: the host keeps the directory it opened, so the link lands in the moved directory
// inside the scratch, and nothing is created at the old place or outside HOME.
#[test]
fn a_parent_renamed_during_the_walk_takes_the_link_with_it_and_nothing_else_changes() {
    let fixture = Fixture::new();
    let home = fixture.made("scratch/home");
    let target_dir = fixture.made("target");
    fixture.made("scratch/home/.cargo/registry");
    let moved = fixture.root.join("scratch/home/moved");
    let parent = home.join(".cargo/registry");
    apply_links(
        &home,
        &[link(".cargo/registry/index", &target_dir)],
        &mut |opened| {
            if opened == parent {
                fs::rename(&parent, &moved).unwrap();
            }
        },
    )
    .unwrap();
    assert!(!parent.exists());
    assert_eq!(target(&moved.join("index")), target_dir);
    assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);
}
