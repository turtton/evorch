#![cfg(target_os = "linux")]
fn shell() -> std::ffi::OsString {
    std::env::var_os("EVORCH_TEST_SHELL").unwrap_or_else(|| {
        // The background-list fixtures were written for bash; under dash (the CI /bin/sh) the wnowait fixture fails.
        let bash = std::path::Path::new("/bin/bash");
        if bash.exists() {
            bash
        } else {
            std::path::Path::new("/bin/sh")
        }
        .into()
    })
}
use process_guard::{
    COMPAT_ID, GuardRuntime, LaunchSpec,
    image::{GuardImage, digest},
};
use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
fn source() -> PathBuf {
    std::env::var_os(process_guard::BUNDLE_ENV)
        .map(PathBuf::from)
        .expect("prepare a guard bundle before running delivery tests")
}
fn copy_bundle(dir: &Path) -> PathBuf {
    let src = source();
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&src).unwrap()).unwrap();
    let helper = src
        .parent()
        .unwrap()
        .join(json["helper"]["file"].as_str().unwrap());
    let dest = dir.join("evorch-process-guard");
    if dest.exists() {
        fs::remove_file(&dest).unwrap();
    }
    fs::copy(helper, dest).unwrap();
    fs::set_permissions(
        dir.join("evorch-process-guard"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    json["purpose"] = "test-helper".into();
    let release = json["helper"]["profile"] == "release";
    let mut recipe = vec!["build", "--locked"];
    if release {
        recipe.push("--release");
    }
    recipe.extend(["-p", "process-guard", "--bin", "evorch-process-guard"]);
    json["helper"]["build_args"] = serde_json::json!(recipe);
    json["helper"]["file"] = "evorch-process-guard".into();
    json["callers"] = serde_json::json!([]);
    let path = dir.join("guard-bundle.json");
    if path.exists() {
        fs::remove_file(&path).unwrap();
    }
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    path
}
fn replace_json(path: &Path, mutate: impl FnOnce(&mut serde_json::Value)) {
    let mut json = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    mutate(&mut json);
    let tmp = path.with_extension("new");
    fs::write(&tmp, serde_json::to_vec(&json).unwrap()).unwrap();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o444)).unwrap();
    fs::rename(tmp, path).unwrap();
}
#[test]
fn pin_and_pty_fd_contract() {
    let temp = tempfile::tempdir().unwrap();
    let path = copy_bundle(temp.path());
    let image = GuardImage::open(&path, None).unwrap();
    let replacement = temp.path().join("replacement");
    fs::write(&replacement, b"not the pinned ELF").unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o555)).unwrap();
    fs::rename(replacement, temp.path().join("evorch-process-guard")).unwrap();
    assert!(
        GuardImage::open(&path, None).is_err(),
        "a new bind must reject the replacement"
    );
    let [dev, ino] = image.identity_args();
    let output = Command::new(image.inherited_exec_path())
        .args(["--describe-image", &dev, &ino])
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["guard_compat_id"],
        COMPAT_ID
    );
    let wrong = Command::new(image.inherited_exec_path())
        .args(["--describe-image", "0", "0"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(wrong.status.code(), Some(125));
    assert!(wrong.stdout.is_empty() && wrong.stderr.is_empty());
    // portable-pty closes >2 BEFORE exec. Only the parent-owned locator works.
    for (locator, ok) in [
        (image.inherited_exec_path(), false),
        (image.pty_exec_path(), true),
    ] {
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = portable_pty::CommandBuilder::new(locator);
        cmd.args(["--describe-image", &dev, &ino]);
        cmd.env_clear();
        cmd.cwd("/");
        let mut child = pty.slave.spawn_command(cmd).unwrap();
        let pid = child.process_id().unwrap();
        drop(pty.slave);
        let mut output = Vec::new();
        let mut reader = pty.master.try_clone_reader().unwrap();
        let status = child.wait().unwrap();
        let _ = reader.read_to_end(&mut output);
        assert_eq!(status.success(), ok);
        if ok {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&output).unwrap()["guard_compat_id"],
                COMPAT_ID
            );
        }
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}
#[test]
fn malformed_or_mutable_bundle_is_not_a_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let path = copy_bundle(temp.path());
    for (field, value) in [
        ("schema_version", serde_json::json!(2)),
        ("guard_abi", serde_json::json!(99)),
        ("guard_compat_id", serde_json::json!("0".repeat(64))),
        ("target", serde_json::json!("wrong")),
    ] {
        let path = copy_bundle(temp.path());
        replace_json(&path, |j| j[field] = value);
        assert!(GuardImage::open(&path, None).is_err());
    }
    copy_bundle(temp.path());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(GuardImage::open(&path, None).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let helper = temp.path().join("evorch-process-guard");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(GuardImage::open(&path, None).is_err());
    fs::remove_file(&helper).unwrap();
    std::os::unix::fs::symlink("/bin/sh", &helper).unwrap();
    assert!(GuardImage::open(&path, None).is_err());
    fs::remove_file(helper).unwrap();
    assert!(GuardImage::open(&path, None).is_err());
    assert!(GuardImage::open(Path::new("guard-bundle.json"), None).is_err());
}
#[test]
fn installed_fixture() {
    if std::env::var_os("GUARD_INSTALLED_FIXTURE").is_none() {
        return;
    }
    let role = std::env::var("GUARD_INSTALLED_FIXTURE").unwrap();
    let runtime = GuardRuntime::bind_installed(&role).unwrap();
    let library = GuardRuntime::for_library(None).unwrap();
    assert_eq!(runtime.image().identity(), library.image().identity());
    let mut spec = LaunchSpec::new(shell()).unwrap();
    spec.argv.extend([b"-c".to_vec(), b":".to_vec()]);
    assert!(
        library
            .spawn(&spec, [Stdio::null(), Stdio::null(), Stdio::null()])
            .unwrap()
            .wait()
            .unwrap()
            .success()
    );
}
/// The shipped product's build: the thin CLI and the JS worker are built and installed beside the
/// callers but are not callers; the core and the offline tool are.
const PRODUCT_PACKAGES: [&str; 5] = [
    "evorch",
    "evorch-core",
    "evorch-js-worker",
    "evorch-offline",
    "process-guard",
];
const PRODUCT_BINS: [&str; 5] = [
    "evorch",
    "evorch-core",
    "evorch-js-worker",
    "evorch-offline",
    "evorch-process-guard",
];

fn distribution_bundle(
    dir: &Path,
    packages: &[&str],
    bins: &[&str],
    roles: &[&str],
) -> std::path::PathBuf {
    distribution_bundle_with_features(dir, packages, bins, roles, &[])
}

fn distribution_bundle_with_features(
    dir: &Path,
    packages: &[&str],
    bins: &[&str],
    roles: &[&str],
    features: &[&str],
) -> std::path::PathBuf {
    let path = copy_bundle(dir);
    replace_json(&path, |j| {
        j["purpose"] = "distribution".into();
        j["helper"]["profile"] = "release".into();
        j["callers"] = serde_json::Value::Array(
            roles
                .iter()
                .map(|role| serde_json::json!({"role":role,"file":format!("{role}-elf"),"size_bytes":1,"sha256":"0".repeat(64)}))
                .collect(),
        );
        let mut args = vec!["build", "--locked", "--release"];
        for package in packages {
            args.extend(["-p", package]);
        }
        for feature in features {
            args.extend(["--features", feature]);
        }
        for bin in bins {
            args.extend(["--bin", bin]);
        }
        j["helper"]["build_args"] = serde_json::json!(args);
    });
    path
}

const GUI_PACKAGES: [&str; 4] = ["browser-cef", "evorch-renderer", "gui", "process-guard"];
const GUI_BINS: [&str; 4] = [
    "evorch-cef-helper",
    "evorch-gui",
    "evorch-process-guard",
    "evorch-renderer",
];

/// The GUI/CEF product has one distribution recipe: role `gui`, exactly these packages and bins and
/// `--features browser-cef/cef`. Any other role set, feature selection or package/bin set is refused,
/// and no other recipe (core, core+offline, development, test-helper) may carry a feature.
#[test]
fn gui_distribution_recipe_accepts_only_the_exact_gui_product() {
    let accepted = |packages: &[&str], bins: &[&str], roles: &[&str], features: &[&str]| {
        let temp = tempfile::tempdir().unwrap();
        let path = distribution_bundle_with_features(temp.path(), packages, bins, roles, features);
        GuardImage::open(&path, None).is_ok()
    };
    let cef = ["browser-cef/cef"];
    assert!(accepted(&GUI_PACKAGES, &GUI_BINS, &["gui"], &cef));
    // Role, feature and set mismatches.
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &["core"], &cef));
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &["offline"], &cef));
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &["gui", "core"], &cef));
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &[], &cef));
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &["gui"], &[]));
    assert!(!accepted(
        &GUI_PACKAGES,
        &GUI_BINS,
        &["gui"],
        &["browser-cef"]
    ));
    assert!(!accepted(&GUI_PACKAGES, &GUI_BINS, &["gui"], &["cef"]));
    assert!(!accepted(
        &GUI_PACKAGES,
        &GUI_BINS,
        &["gui"],
        &["browser-cef/cef", "browser-cef/cef"]
    ));
    assert!(!accepted(
        &GUI_PACKAGES,
        &GUI_BINS,
        &["gui"],
        &["browser-cef/cef,gui/extra"]
    ));
    let mut more = GUI_PACKAGES.to_vec();
    more.push("evorch-core");
    assert!(!accepted(&more, &GUI_BINS, &["gui"], &cef));
    let mut more = GUI_BINS.to_vec();
    more.push("evorch-core");
    assert!(!accepted(&GUI_PACKAGES, &more, &["gui"], &cef));
    assert!(!accepted(
        &["browser-cef", "gui", "process-guard"],
        &["evorch-gui", "evorch-process-guard"],
        &["gui"],
        &cef
    ));
    // The existing recipes never take a feature, and the GUI recipe is not a core one.
    assert!(!accepted(
        &["evorch-core", "process-guard"],
        &["evorch-core", "evorch-process-guard"],
        &["core"],
        &cef
    ));
    assert!(!accepted(
        &PRODUCT_PACKAGES,
        &PRODUCT_BINS,
        &["core", "offline"],
        &cef
    ));
    // The development and test-helper recipes are the guard alone, with no feature either.
    let temp = tempfile::tempdir().unwrap();
    let path = copy_bundle(temp.path());
    replace_json(&path, |j| {
        let args = j["helper"]["build_args"].as_array_mut().unwrap();
        args.extend(["--features".into(), "browser-cef/cef".into()]);
    });
    assert!(GuardImage::open(&path, None).is_err());
}

/// A distribution bundle records the cargo invocation of the shipped product and names exactly
/// the callers it has: the real core and `evorch-offline`. The old `cli` role (the CLI no longer
/// binds), a CLI-only or worker-less build, and any other set are refused.
#[test]
fn distribution_recipes_accept_only_the_exact_product_sets() {
    let accepted = |packages: &[&str], bins: &[&str], roles: &[&str]| {
        let temp = tempfile::tempdir().unwrap();
        let path = distribution_bundle(temp.path(), packages, bins, roles);
        GuardImage::open(&path, None).is_ok()
    };
    assert!(accepted(
        &PRODUCT_PACKAGES,
        &PRODUCT_BINS,
        &["core", "offline"]
    ));
    // The core-only sealed product is unchanged.
    assert!(accepted(
        &["evorch-core", "process-guard"],
        &["evorch-core", "evorch-process-guard"],
        &["core"]
    ));
    // The previous product: the CLI as a caller, no offline tool, no worker.
    assert!(!accepted(
        &["evorch", "evorch-core", "process-guard"],
        &["evorch", "evorch-core", "evorch-process-guard"],
        &["cli", "core"]
    ));
    assert!(!accepted(
        &PRODUCT_PACKAGES,
        &PRODUCT_BINS,
        &["cli", "core"]
    ));
    assert!(!accepted(
        &PRODUCT_PACKAGES,
        &PRODUCT_BINS,
        &["core", "offline", "cli"]
    ));
    assert!(!accepted(&PRODUCT_PACKAGES, &PRODUCT_BINS, &["core"]));
    assert!(!accepted(&PRODUCT_PACKAGES, &PRODUCT_BINS, &["offline"]));
    // A product without the worker or the CLI is not this product.
    assert!(!accepted(
        &["evorch", "evorch-core", "evorch-offline", "process-guard"],
        &[
            "evorch",
            "evorch-core",
            "evorch-offline",
            "evorch-process-guard"
        ],
        &["core", "offline"]
    ));
    assert!(!accepted(
        &["evorch-core", "evorch-offline", "process-guard"],
        &["evorch-core", "evorch-offline", "evorch-process-guard"],
        &["core", "offline"]
    ));
    // An extra package or bin, even a harmless-looking one.
    let mut more = PRODUCT_PACKAGES.to_vec();
    more.push("gui");
    assert!(!accepted(&more, &PRODUCT_BINS, &["core", "offline"]));
}

#[test]
fn two_actual_elf_layouts_ignore_environment_override() {
    for (role, relative) in [
        ("offline", "bin/evorch-offline"),
        ("core", "bin/.evorch-core-wrapped"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join(relative);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o555)).unwrap();
        let path = copy_bundle(exe.parent().unwrap());
        let (size, sha) = digest(&mut fs::File::open(&exe).unwrap()).unwrap();
        replace_json(&path, |j| {
            j["purpose"] = "distribution".into();
            j["helper"]["profile"] = "release".into();
            j["callers"] = serde_json::json!([{"role":role,"file":exe.file_name().unwrap().to_str().unwrap(),"size_bytes":size,"sha256":sha}]);
            let mut args = vec!["build", "--locked", "--release"];
            let (packages, bins) = match role {
                "offline" => (PRODUCT_PACKAGES.to_vec(), PRODUCT_BINS.to_vec()),
                "core" => (
                    vec!["evorch-core", "process-guard"],
                    vec!["evorch-core", "evorch-process-guard"],
                ),
                role => unreachable!("{role}"),
            };
            for package in packages {
                args.extend(["-p", package]);
            }
            for bin in bins {
                args.extend(["--bin", bin]);
            }
            j["helper"]["build_args"] = serde_json::json!(args);
            if role == "offline" {
                let sibling = exe.parent().unwrap().join(".evorch-core-wrapped");
                fs::copy(&exe, &sibling).unwrap();
                j["callers"].as_array_mut().unwrap().push(serde_json::json!({"role":"core","file":".evorch-core-wrapped","size_bytes":size,"sha256":sha}));
            }
        });
        let status = Command::new(&exe)
            .args(["--exact", "installed_fixture", "--nocapture"])
            .env("GUARD_INSTALLED_FIXTURE", role)
            .env(process_guard::BUNDLE_ENV, "/no/env/override.json")
            .status()
            .unwrap();
        assert!(status.success(), "{role}");
        replace_json(&path, |j| j["callers"][0]["sha256"] = "0".repeat(64).into());
        let output = Command::new(&exe)
            .args(["--exact", "installed_fixture"])
            .env("GUARD_INSTALLED_FIXTURE", role)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "mismatched running caller must fail"
        );
    }
}

/// The GUI's real ELF (`libexec/evorch-gui-cef/evorch-gui`) binds to its own bundle as role `gui`
/// only, ignores the environment override, and is refused under any other role or hash.
#[test]
fn gui_actual_elf_layout_binds_only_the_gui_role() {
    let temp = tempfile::tempdir().unwrap();
    let exe = temp.path().join("libexec/evorch-gui-cef/evorch-gui");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o555)).unwrap();
    let path = copy_bundle(exe.parent().unwrap());
    let (size, sha) = digest(&mut fs::File::open(&exe).unwrap()).unwrap();
    replace_json(&path, |j| {
        j["purpose"] = "distribution".into();
        j["helper"]["profile"] = "release".into();
        j["callers"] =
            serde_json::json!([{"role":"gui","file":"evorch-gui","size_bytes":size,"sha256":sha}]);
        let mut args = vec!["build", "--locked", "--release"];
        for package in GUI_PACKAGES {
            args.extend(["-p", package]);
        }
        args.extend(["--features", "browser-cef/cef"]);
        for bin in GUI_BINS {
            args.extend(["--bin", bin]);
        }
        j["helper"]["build_args"] = serde_json::json!(args);
    });
    let run = |role: &str| {
        Command::new(&exe)
            .args(["--exact", "installed_fixture"])
            .env("GUARD_INSTALLED_FIXTURE", role)
            .env(process_guard::BUNDLE_ENV, "/no/env/override.json")
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(run("gui"));
    for other in ["core", "offline"] {
        assert!(!run(other), "gui ELF bound as {other}");
    }
    replace_json(&path, |j| j["callers"][0]["sha256"] = "0".repeat(64).into());
    assert!(!run("gui"), "mismatched running caller must fail");
}

/// `--target` belongs to the cloud environment recipe alone, and that bundle is for a musl reader:
/// this host's guard refuses it, as does every other recipe that names a target.
#[test]
fn host_reader_refuses_the_environment_recipe_and_targets_elsewhere() {
    const ENV_TARGET: &str = "x86_64-unknown-linux-musl";
    let add_target = |path: &Path, target: &str| {
        replace_json(path, |j| {
            let args = j["helper"]["build_args"].as_array_mut().unwrap();
            args.extend(["--target".into(), target.into()]);
        });
    };
    let environment = |dir: &Path| {
        let path = distribution_bundle(
            dir,
            &["process-guard", "remote-exec"],
            &["evorch-process-guard", "evorch-tool-executor"],
            &["executor"],
        );
        add_target(&path, ENV_TARGET);
        path
    };
    // The manifest naming this host's target.
    let temp = tempfile::tempdir().unwrap();
    assert!(GuardImage::open(&environment(temp.path()), None).is_err());
    // The manifest as the environment build writes it.
    let temp = tempfile::tempdir().unwrap();
    let path = environment(temp.path());
    replace_json(&path, |j| j["target"] = ENV_TARGET.into());
    assert!(GuardImage::open(&path, None).is_err());

    for (packages, bins, roles) in [
        (
            &["evorch-core", "process-guard"][..],
            &["evorch-core", "evorch-process-guard"][..],
            &["core"][..],
        ),
        (&PRODUCT_PACKAGES, &PRODUCT_BINS, &["core", "offline"]),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = distribution_bundle(temp.path(), packages, bins, roles);
        assert!(GuardImage::open(&path, None).is_ok());
        add_target(&path, process_guard::TARGET);
        assert!(GuardImage::open(&path, None).is_err(), "{roles:?}");
    }
    let temp = tempfile::tempdir().unwrap();
    let path = distribution_bundle_with_features(
        temp.path(),
        &GUI_PACKAGES,
        &GUI_BINS,
        &["gui"],
        &["browser-cef/cef"],
    );
    assert!(GuardImage::open(&path, None).is_ok());
    add_target(&path, process_guard::TARGET);
    assert!(GuardImage::open(&path, None).is_err());
    // The guard-only recipes of a development or test bundle.
    for purpose in ["test-helper", "development"] {
        let temp = tempfile::tempdir().unwrap();
        let path = copy_bundle(temp.path());
        replace_json(&path, |j| {
            j["purpose"] = purpose.into();
            if purpose == "development" {
                j["callers"] = serde_json::json!(
                    [{"role":"core","file":"core-elf","size_bytes":1,"sha256":"0".repeat(64)}]
                );
            }
        });
        assert!(GuardImage::open(&path, None).is_ok(), "{purpose}");
        add_target(&path, process_guard::TARGET);
        assert!(GuardImage::open(&path, None).is_err(), "{purpose}");
    }
}
