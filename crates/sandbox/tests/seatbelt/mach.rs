//! The Mach services a sandboxed command can reach (ADR 0052, profile item 6):
//! the allowed ones work, and the keychain and Launch Services stay denied.

use std::process::Command;

use super::{Fixture, detect, run, sandboxed_shell};

fn host(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program).args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

// Given: the host's user and group names / When: a sandboxed command asks for its own / Then: it
// gets the same names through opendirectoryd, not bare numbers.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn user_and_group_names_resolve() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let sandbox = detect(fixture.boundary(&workspace));
    let output = run(sandboxed_shell(&sandbox, "id -un; id -gn; id -Gn", &[]));
    assert!(output.status.success(), "{}", text(&output.stderr));
    let expected = [
        text(&host("/usr/bin/id", &["-un"]).stdout),
        text(&host("/usr/bin/id", &["-gn"]).stdout),
        text(&host("/usr/bin/id", &["-Gn"]).stdout),
    ]
    .join("\n");
    assert_eq!(text(&output.stdout), expected);
}

/// A keychain file created by the test, deleted again when dropped.
struct Keychain(std::path::PathBuf);

impl Drop for Keychain {
    fn drop(&mut self) {
        let _ = Command::new("/usr/bin/security")
            .arg("delete-keychain")
            .arg(&self.0)
            .output();
    }
}

// Given: a keychain file with a password item, in the workspace so that the file itself is readable
// / When: the host (the positive control) and a sandboxed command each unlock it and read the item
// / Then: the host reads the secret and the sandboxed command does not, since both need the
// keychain service (`com.apple.SecurityServer`), which the profile does not allow.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn a_keychain_item_cannot_be_read() {
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let keychain = Keychain(workspace.join("probe.keychain"));
    let path = keychain.0.to_str().unwrap();
    let security = "/usr/bin/security";
    let created = host(security, &["create-keychain", "-p", "pw", path]);
    assert!(created.status.success(), "{}", text(&created.stderr));
    let added = host(
        security,
        &[
            "add-generic-password",
            "-s",
            "evorch-probe",
            "-a",
            "probe",
            "-w",
            "s3cret",
            path,
        ],
    );
    assert!(added.status.success(), "{}", text(&added.stderr));
    let read = r#"/usr/bin/security unlock-keychain -p pw "$1" && /usr/bin/security find-generic-password -s evorch-probe -w "$1""#;
    let control = host("/bin/sh", &["-c", read, "sh", path]);
    assert_eq!(text(&control.stdout), "s3cret", "{}", text(&control.stderr));
    let sandbox = detect(fixture.boundary(&workspace));
    let output = run(sandboxed_shell(&sandbox, read, &[path.to_owned()]));
    assert!(!output.status.success());
    assert!(!text(&output.stdout).contains("s3cret"));
}

// Given: the running Finder / When: the host (the positive control) and a sandboxed command ask
// Launch Services for its bundle identifier / Then: only the host gets an answer.
#[test]
#[ignore = "runs sandbox-exec, which cannot nest; the macOS CI job runs it"]
fn launch_services_cannot_be_reached() {
    let query = ["info", "-only", "bundleid", "Finder"];
    let control = host("/usr/bin/lsappinfo", &query);
    assert!(
        text(&control.stdout).contains("com.apple.finder"),
        "the positive control found no Finder: {}",
        text(&control.stdout)
    );
    let fixture = Fixture::new();
    let workspace = fixture.dir("w");
    let sandbox = detect(fixture.boundary(&workspace));
    let output = run(sandboxed_shell(
        &sandbox,
        "/usr/bin/lsappinfo info -only bundleid Finder",
        &[],
    ));
    assert!(!text(&output.stdout).contains("com.apple.finder"));
}
