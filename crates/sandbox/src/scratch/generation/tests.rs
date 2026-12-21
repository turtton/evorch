use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::forget;
use crate::scratch::ScratchRoot;

fn root() -> (tempfile::TempDir, ScratchRoot) {
    let base = tempfile::tempdir().unwrap();
    let parent = base.path().canonicalize().unwrap().join("scratch");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    (base, ScratchRoot::at(parent))
}

/// A directory with the mode every scratch directory has.
fn private_dir(path: &Path) {
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
        .create(path)
        .unwrap();
}

fn generation_of(dir: &Path) -> &str {
    dir.file_name().unwrap().to_str().unwrap()
}

fn inode(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

// Given: one owner process / When: it prepares a name again, after a reset, and asks for its path /
// Then: the path carries one generation and stays the same throughout, and a reset empties it.
#[test]
fn an_owner_keeps_its_generation_across_prepares_and_resets() {
    let (_base, root) = root();
    let dir = root.prepare("thread").unwrap();
    let name = generation_of(&dir);
    assert!(
        name.starts_with("thread.") && name.len() == "thread.".len() + 5,
        "{name}"
    );
    assert_eq!(root.prepare("thread").unwrap(), dir);
    assert_eq!(root.dir("thread").unwrap(), dir);
    fs::write(dir.join("file"), "x").unwrap();
    assert!(root.discard("thread").unwrap());
    assert!(!root.exists("thread").unwrap());
    assert_eq!(root.prepare("thread").unwrap(), dir);
    assert!(!dir.join("file").exists());
}

// Given: an earlier owner's scratch with a file, a hard-linked pair, a link that points outside and
// a nested directory / When: a new owner prepares the name / Then: it gets a new path holding the
// same contents in new inodes (the pair no longer shares one), the link is still a link and was
// not followed, the earlier generation is gone, and the name is listed once.
#[test]
fn a_new_owner_moves_the_scratch_to_a_new_path_with_fresh_inodes() {
    let (base, root) = root();
    let outside = base.path().join("outside");
    fs::write(&outside, "outside").unwrap();
    let earlier = root.prepare("thread").unwrap();
    fs::create_dir_all(earlier.join("home/nested")).unwrap();
    fs::write(earlier.join("home/nested/file"), "kept").unwrap();
    fs::hard_link(earlier.join("home/nested/file"), earlier.join("pair")).unwrap();
    std::os::unix::fs::symlink(&outside, earlier.join("link")).unwrap();
    let kept_inode = inode(&earlier.join("home/nested/file"));

    forget(root.parent(), "thread");
    let current = root.prepare("thread").unwrap();
    assert_ne!(current, earlier);
    assert!(generation_of(&current) > generation_of(&earlier));
    assert!(!earlier.exists());
    assert_eq!(
        fs::read_to_string(current.join("home/nested/file")).unwrap(),
        "kept"
    );
    assert_ne!(inode(&current.join("home/nested/file")), kept_inode);
    assert_ne!(
        inode(&current.join("home/nested/file")),
        inode(&current.join("pair"))
    );
    assert_eq!(fs::read_link(current.join("link")).unwrap(), outside);
    assert_eq!(root.names().unwrap(), ["thread"]);
    assert_eq!(root.dir("thread").unwrap(), current);
}

// Given: a plain directory from before generations, and two generations left by a crash / When: a
// new owner prepares each name / Then: the plain directory's contents and the newest leftover's
// contents are carried over, and every earlier directory is detached.
#[test]
fn plain_and_leftover_directories_are_carried_over_from_the_newest() {
    let (_base, root) = root();
    let parent = root.parent().to_owned();
    private_dir(&parent.join("plain"));
    fs::write(parent.join("plain/file"), "plain").unwrap();
    for (generation, content) in [(1, "older"), (2, "newer")] {
        let dir = parent.join(super::entry("left", generation));
        private_dir(&dir);
        fs::write(dir.join("file"), content).unwrap();
    }
    let plain = root.prepare("plain").unwrap();
    assert_eq!(fs::read_to_string(plain.join("file")).unwrap(), "plain");
    assert!(!parent.join("plain").exists());
    let left = root.prepare("left").unwrap();
    assert_eq!(fs::read_to_string(left.join("file")).unwrap(), "newer");
    let names: Vec<PathBuf> = fs::read_dir(&parent)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !generation_of(path).starts_with('.'))
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

// Given: two generations of one name on disk / When: the name is removed with a bounded budget /
// Then: both go, the budget counts the entries of both, and the name no longer exists.
#[test]
fn a_bounded_removal_removes_every_generation() {
    let (_base, root) = root();
    let parent = root.parent().to_owned();
    for generation in [1, 2] {
        let dir = parent.join(super::entry("thread", generation));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file"), "x").unwrap();
    }
    let removed = root.remove_bounded("thread", usize::MAX).unwrap();
    assert!(removed.complete);
    assert_eq!(removed.removed_entries, 4);
    assert!(!root.exists("thread").unwrap());
}

/// A named pipe at `path`, made outside the sandbox.
fn fifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

// Given: a sandboxed command whose descendant leaves its session, keeps a descriptor to a scratch
// file open and hard-links that file into the workspace / When: the command ends, a new owner takes
// over the scratch and writes to the file at the new path / Then: the descendant still runs but
// reads only the earlier contents through its descriptor and its hard link, and cannot open the
// file at the new path.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn an_escaped_descendant_cannot_read_what_a_new_owner_writes() {
    use crate::{CommandSpec, Sandbox, SandboxBoundary, SandboxConfig};
    let (base, root) = root();
    let workspace = base.path().canonicalize().unwrap().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fifo(&workspace.join("go"));
    fifo(&workspace.join("out"));
    let earlier = root.prepare("thread").unwrap();
    fs::write(earlier.join("secret"), "old").unwrap();
    let boundary = SandboxBoundary::new(workspace.clone())
        .without_tool_caches()
        .with_scratch(&earlier);
    let sandbox =
        crate::seatbelt::SeatbeltSandbox::detect(SandboxConfig::from_boundary(boundary)).unwrap();
    // The descendant leaves the session and group of the command, which ends at
    // once; the command waits only until the descendant holds the file and link.
    let script = r#"
        use POSIX ();
        my ($w) = @ARGV;
        pipe(my $ready_r, my $ready_w) or die;
        if (fork()) { close $ready_w; <$ready_r>; exit 0; }
        POSIX::setsid() or die;
        open(STDIN, '<', '/dev/null'); open(STDOUT, '>', '/dev/null'); open(STDERR, '>', '/dev/null');
        open(my $kept, '<', "$ENV{TMPDIR}/secret") or die;
        link("$ENV{TMPDIR}/secret", "$w/link") or die;
        close $ready_r; print $ready_w "ready\n"; close $ready_w;
        open(my $go, '<', "$w/go") or die; my $new = <$go>; chomp $new;
        seek($kept, 0, 0); my $by_fd = <$kept>;
        open(my $l, '<', "$w/link") or die; my $by_link = <$l>;
        my $by_path = open(my $n, '<', "$new/secret") ? <$n> : 'denied';
        open(my $out, '>', "$w/out") or die;
        print $out "fd=$by_fd link=$by_link path=$by_path\n";
    "#;
    let mut command = sandbox
        .wrap(CommandSpec {
            program: "/usr/bin/perl".to_owned(),
            args: vec![
                "-e".to_owned(),
                script.to_owned(),
                workspace.to_str().unwrap().to_owned(),
            ],
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap()
        .to_owned_command();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = crate::owned::OwnedSession::spawn(&mut command)
        .and_then(|session| session.output(None))
        .unwrap();
    assert!(
        output.status.success(),
        "{:?} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    forget(root.parent(), "thread");
    let current = root.prepare("thread").unwrap();
    assert_ne!(current, earlier);
    fs::write(current.join("secret"), "new").unwrap();
    assert_eq!(fs::read_to_string(workspace.join("link")).unwrap(), "old");

    fs::OpenOptions::new()
        .write(true)
        .open(workspace.join("go"))
        .unwrap()
        .write_all(format!("{}\n", current.display()).as_bytes())
        .unwrap();
    let mut seen = String::new();
    fs::File::open(workspace.join("out"))
        .unwrap()
        .read_to_string(&mut seen)
        .unwrap();
    assert_eq!(seen, "fd=old link=old path=denied\n");
}
