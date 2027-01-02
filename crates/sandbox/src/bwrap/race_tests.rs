//! Renames, removals and restores of sources while a wrap pins them, and between the wrap and
//! the command. Each test checks the wrap on every platform, and runs the wrapped command under
//! the real bubblewrap where there is one (CI sets `EVORCH_REQUIRE_BWRAP`, which fails a test
//! that finds none).

use super::tests::{bound, cache, declared, identity, identity_of, made, real_dir, sandbox, text};
use super::*;
use crate::boundary::PathAccess::{ReadOnly, ReadWrite};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    sandbox: BwrapSandbox,
}

fn fixture() -> Fixture {
    let (dir, root) = real_dir();
    let sandbox = sandbox(SandboxConfig::new(made(&root, "workspace")));
    Fixture {
        _dir: dir,
        root,
        sandbox,
    }
}

impl Fixture {
    /// The sandbox's own plan (system regions, scratch, workspace) with `extra` before the
    /// workspace, wrapped for `script` while `opened` sees each path the wrap opens.
    fn wrap(
        &self,
        extra: Vec<BoundaryMount>,
        script: &str,
        opened: &mut dyn FnMut(&Path),
    ) -> Result<WrappedCommand, SandboxError> {
        let mut mounts = self
            .sandbox
            .config
            .boundary
            .mount_plan(Some(&self.sandbox.scratch), false)
            .mounts;
        let workspace = mounts.pop().unwrap();
        mounts.extend(extra);
        mounts.push(workspace);
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            extra_env: Vec::new(),
        };
        let (args, fds) = self.sandbox.argv_with_pins(&spec, &mounts, false, opened)?;
        Ok(WrappedCommand {
            program: String::new(),
            args,
            fds,
            cwd: None,
            inherit_env: false,
            env: Vec::new(),
        })
    }

    /// The output of `wrapped` under the real bubblewrap, or `None` where there is none.
    fn run(&self, mut wrapped: WrappedCommand) -> Option<std::process::Output> {
        let program = match BwrapSandbox::detect(SandboxConfig::new(self.root.join("workspace"))) {
            Ok(real) => real.program,
            Err(error) => {
                assert!(
                    std::env::var_os("EVORCH_REQUIRE_BWRAP").is_none(),
                    "EVORCH_REQUIRE_BWRAP: {error}"
                );
                eprintln!("SKIP: bwrap unavailable: {error}");
                return None;
            }
        };
        wrapped.program = text(&program);
        let mut command = wrapped.to_owned_command();
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        Some(
            crate::owned::OwnedSession::spawn(&mut command)
                .and_then(|session| session.output(None))
                .unwrap(),
        )
    }
}

// Given: a cache source bound writable and then read-only at the same destination, as a cache
// and its read-only projection are / When: the source is renamed away right after the wrap first
// opens it / Then: the later mount takes the opened source instead of checking the path again, so
// both bind the original and the destination stays read-only.
#[test]
fn a_cache_renamed_away_mid_wrap_keeps_every_mount_of_its_family() {
    let f = fixture();
    let source = made(&f.root, "cargo/registry/src");
    let moved = f.root.join("moved");
    let view = f.root.join("view");
    let wrapped = f
        .wrap(
            vec![
                cache(&source, &view, ReadWrite),
                cache(&source, &view, ReadOnly),
            ],
            &format!(
                "test -d {view} || exit 7; if echo x > {view}/written; then exit 9; fi",
                view = text(&view)
            ),
            &mut |path| {
                if path == source {
                    std::fs::rename(&source, &moved).unwrap();
                }
            },
        )
        .unwrap();
    assert_eq!(
        identity(bound(&wrapped.args, &wrapped.fds, "--ro-bind", &view)),
        identity_of(&moved)
    );

    let Some(output) = f.run(wrapped) else { return };
    assert!(output.status.success(), "{output:?}");
    assert!(!moved.join("written").exists());
}

// Given: a read-only cache with a writable child that holds a read-only grandchild / When: the
// grandchild is renamed away after the wrap and before the command / Then: the grandchild is
// still bound read-only from the directory the wrap opened, instead of being skipped as a missing
// path, so the command cannot write in it through the writable child.
#[test]
fn a_read_only_child_of_a_writable_child_is_bound_even_after_it_is_renamed_away() {
    let f = fixture();
    let source = made(&f.root, "cargo/registry/src");
    let child = made(&source, "w");
    let locked = made(&child, "locked");
    let aside = f.root.join("aside");
    let view = f.root.join("view");
    let wrapped = f
        .wrap(
            vec![
                cache(&source, &view, ReadOnly),
                declared(&child, &view.join("w"), ReadWrite),
                declared(&locked, &view.join("w/locked"), ReadOnly),
            ],
            &format!(
                "test -d {view}/w/locked || exit 7; \
                 if echo x > {view}/w/locked/written; then exit 9; fi; \
                 echo y > {view}/w/beside",
                view = text(&view)
            ),
            &mut |_| {},
        )
        .unwrap();
    assert!(
        !wrapped
            .args
            .iter()
            .any(|arg| arg.ends_with("-try") || Path::new(arg).starts_with(&source))
    );

    std::fs::rename(&locked, &aside).unwrap();

    let Some(output) = f.run(wrapped) else { return };
    assert!(output.status.success(), "{output:?}");
    assert!(!aside.join("written").exists());
    assert_eq!(
        std::fs::read_to_string(child.join("beside")).unwrap(),
        "y\n"
    );
}

// Given: a writable cache with a protected read-only child / When: the child is renamed away
// while the wrap opens it, and restored right after / Then: the wrap fails, since the child was
// absent when it was decided; once the child stays in place, it wraps and the child is read-only.
#[test]
fn a_protected_child_removed_and_restored_mid_wrap_fails_the_wrap() {
    let f = fixture();
    let source = made(&f.root, "cargo/registry/src");
    let locked = made(&source, "locked");
    let aside = f.root.join("aside");
    let view = f.root.join("view");
    let mounts = || {
        vec![
            cache(&source, &view, ReadWrite),
            declared(&locked, &view.join("locked"), ReadOnly),
        ]
    };
    let script = format!(
        "echo y > {view}/beside; if echo x > {view}/locked/written; then exit 9; fi",
        view = text(&view)
    );
    let error = f
        .wrap(mounts(), &script, &mut |path| {
            if path == source {
                std::fs::rename(&locked, &aside).unwrap();
            } else if path == locked {
                std::fs::rename(&aside, &locked).unwrap();
            }
        })
        .unwrap_err();
    assert!(matches!(error, SandboxError::InvalidSpec { .. }), "{error}");
    assert!(locked.is_dir(), "the child was restored");

    let wrapped = f.wrap(mounts(), &script, &mut |_| {}).unwrap();
    let Some(output) = f.run(wrapped) else { return };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(source.join("beside")).unwrap(),
        "y\n"
    );
    assert!(!locked.join("written").exists());
}

// Given: a link opened the way the tree opens it / When: the name is swapped for a link to
// another place before the link is read / Then: the target read is the opened link's, since it is
// read through the descriptor and never by name.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_link_is_read_through_the_descriptor_that_opened_it() {
    let f = fixture();
    let link = f.root.join("link");
    std::os::unix::fs::symlink("first", &link).unwrap();
    let parent = rustix::fs::open(&f.root, pin_flags(), rustix::fs::Mode::empty()).unwrap();
    let opened =
        rustix::fs::openat(&parent, "link", pin_flags(), rustix::fs::Mode::empty()).unwrap();

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("second", &link).unwrap();

    match classify(opened).unwrap() {
        Node::Link(target) => assert_eq!(target, Path::new("first")),
        Node::Fd(_) => panic!("the link was opened as a file"),
    }
}

// Given: a read-only region declared inside the writable workspace, which the command replaced
// by a link to a secret outside / When: wrapping / Then: the wrap fails instead of following the
// link. A writable source through a link fails too, while a read-only source through a link
// outside every writable tree is followed, and the command reads it under the real bubblewrap.
#[test]
fn links_inside_writable_trees_and_on_writable_sources_fail_the_wrap() {
    let f = fixture();
    let workspace = f.root.join("workspace");
    let secret = made(&f.root, "secret");
    std::fs::write(secret.join("key"), "secret\n").unwrap();
    let region = workspace.join("region");
    std::os::unix::fs::symlink(&secret, &region).unwrap();
    let data = made(&f.root, "data");
    std::fs::write(data.join("file"), "data\n").unwrap();
    let linked = f.root.join("linked");
    std::os::unix::fs::symlink(&data, &linked).unwrap();
    let view = f.root.join("view");

    for (mount, needle) in [
        (declared(&region, &region, ReadOnly), "inside the writable"),
        (declared(&linked, &view, ReadWrite), "may not pass"),
    ] {
        let error = f.wrap(vec![mount], "true", &mut |_| {}).unwrap_err();
        assert!(matches!(error, SandboxError::InvalidSpec { .. }), "{error}");
        assert!(error.to_string().contains(needle), "{error}");
    }

    let wrapped = f
        .wrap(
            vec![declared(&linked, &view, ReadOnly)],
            &format!("read line < {}/file && test \"$line\" = data", text(&view)),
            &mut |_| {},
        )
        .unwrap();
    let Some(output) = f.run(wrapped) else { return };
    assert!(output.status.success(), "{output:?}");
}
