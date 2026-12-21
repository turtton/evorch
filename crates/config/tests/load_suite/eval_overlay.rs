//! The run-js evaluation overlay (`evals/run-js/scripts/make-overlay.sh` runs this builder):
//! what it makes is read by the real loader, and it never reuses or writes an existing place.

#[allow(dead_code)]
#[path = "../../examples/eval_overlay.rs"]
mod builder;

use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::{
    MetadataExt, PermissionsExt, symlink as symlink_dir, symlink as symlink_file,
};
#[cfg(windows)]
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::{Path, PathBuf};

use builder::{Args, build};
use config::{Config, LoadOptions};

const PROFILE: &str = "codex-personal";

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
}

// Developer Mode is optional. Collision and hard-link checks also run
// without the privilege needed to create Windows symbolic links.
fn made_link(result: std::io::Result<()>) -> bool {
    #[cfg(windows)]
    if matches!(&result, Err(error) if error.raw_os_error() == Some(1314)) {
        return false;
    }
    result.unwrap();
    true
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn provider(name: &str) -> String {
    format!("[providers.{name}]\ntype = \"openai-codex\"\n")
}

fn args(source: &Path, out: &Path) -> Args {
    Args {
        source: source.to_path_buf(),
        profile: PROFILE.to_owned(),
        model: "gpt-6-luna+fast".to_owned(),
        effort: "high".to_owned(),
        out: out.to_path_buf(),
        forbid: Vec::new(),
    }
}

fn load(dir: &Path) -> Config {
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
}

/// Every file and directory below `root` with its bytes (or link target), for an exact comparison.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(path: &Path, into: &mut BTreeMap<PathBuf, String>) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        let shown = if meta.file_type().is_symlink() {
            format!("link -> {}", std::fs::read_link(path).unwrap().display())
        } else if meta.is_dir() {
            "dir".to_owned()
        } else {
            let bytes = std::fs::read(path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            #[cfg(unix)]
            let value = format!("file {} nlink={}", text, meta.nlink());
            #[cfg(windows)]
            let value = format!("file {text}");
            value
        };
        into.insert(path.to_path_buf(), shown);
        if meta.is_dir() && !meta.file_type().is_symlink() {
            for entry in std::fs::read_dir(path).unwrap() {
                walk(&entry.unwrap().path(), into);
            }
        }
    }
    let mut into = BTreeMap::new();
    walk(root, &mut into);
    into
}

fn assert_effective(out: &Path) {
    let config = load(out);
    assert!(config.providers.contains_key(PROFILE));
    let routes = &config.routing.routes["eval-pinned"];
    assert_eq!(routes.len(), 1, "the pinned route has one candidate");
    assert_eq!(routes[0].profile, PROFILE);
    assert_eq!(routes[0].model.as_deref(), Some("gpt-6-luna+fast"));
    let worker = config.agents.binding_for("worker", None).unwrap().models;
    assert_eq!(worker.len(), 1);
    assert_eq!(worker[0].route, "eval-pinned");
    assert_eq!(worker[0].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(config.tools.run_js.scopes, ["worker"]);
}

#[test]
fn a_source_directory_with_spaces_and_a_provider_only_in_an_included_file_gives_a_loadable_overlay()
{
    let root = tempdir();
    let source = root.path().join("my config dir");
    write(
        &source.join("config.toml"),
        "include = [\"config.d/*.toml\"]\n[metrics]\nretention_days = 9\n",
    );
    write(
        &source.join("config.d/10 providers.toml"),
        &provider(PROFILE),
    );
    let out = root.path().join("out");
    build(&args(&source, &out)).unwrap();

    assert_effective(&out);
    assert_eq!(load(&out).metrics.retention_days, 9);
    assert!(
        std::fs::read_to_string(out.join("config.toml"))
            .unwrap()
            .contains("config.d/inc-000.toml")
    );
    #[cfg(windows)]
    for dir in [out.clone(), out.join("config.d")] {
        windows_security::open_private(&dir).unwrap();
    }
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for file in [
        "config.toml",
        "config.d/inc-000.toml",
        "config.d/zz-worker.toml",
    ] {
        #[cfg(windows)]
        windows_security::validate_private_file(&std::fs::File::open(out.join(file)).unwrap())
            .unwrap();
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(out.join(file))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "{file}"
        );
    }
}

#[test]
fn a_pattern_that_matches_the_main_file_too_does_not_include_the_main_file() {
    let root = tempdir();
    let source = root.path().join("src");
    write(&source.join("config.toml"), "include = [\"*.toml\"]\n");
    write(&source.join("providers.toml"), &provider(PROFILE));
    let out = root.path().join("out");
    build(&args(&source, &out)).unwrap();
    assert_effective(&out);
    assert!(out.join("config.d/inc-000.toml").is_file());
    assert!(!out.join("config.d/inc-001.toml").exists());
}

#[test]
fn the_overlay_keeps_the_loaders_order_and_reads_a_file_once() {
    let root = tempdir();
    let source = root.path().join("src");
    write(
        &source.join("config.toml"),
        "include = [\"config.d/b.toml\", \"config.d/*.toml\"]\n",
    );
    write(
        &source.join("config.d/a.toml"),
        &format!("[metrics]\nretention_days = 1\n{}", provider(PROFILE)),
    );
    write(
        &source.join("config.d/b.toml"),
        "[metrics]\nretention_days = 2\n",
    );
    let expected = load_dir_days(&source);
    let out = root.path().join("out");
    build(&args(&source, &out)).unwrap();
    assert_effective(&out);
    assert_eq!(load(&out).metrics.retention_days, expected);
    assert_eq!(expected, 1, "b first, then a: the later file wins");
    assert!(out.join("config.d/inc-001.toml").is_file());
    assert!(!out.join("config.d/inc-002.toml").exists());
}

fn load_dir_days(dir: &Path) -> u32 {
    Config::load(&LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
    .metrics
    .retention_days
}

#[test]
fn a_provider_only_in_a_config_d_the_list_does_not_name_is_refused_and_the_unfinished_overlay_is_left()
 {
    let root = tempdir();
    let source = root.path().join("src");
    write(
        &source.join("config.toml"),
        "[metrics]\nretention_days = 3\n",
    );
    write(
        &source.join("config.d/10-providers.toml"),
        &provider(PROFILE),
    );
    let before = snapshot(&source);
    let out = root.path().join("out");
    let error = build(&args(&source, &out)).unwrap_err();
    assert!(error.contains(PROFILE), "{error}");
    // Nothing is deleted on failure: the unfinished directory stays and the error names it.
    assert!(error.contains(&out.display().to_string()), "{error}");
    assert!(out.join("config.toml").is_file());
    assert_eq!(snapshot(&source), before);
}

#[test]
fn an_existing_place_is_refused_before_anything_is_written() {
    let root = tempdir();
    let source = root.path().join("src");
    write(
        &source.join("config.toml"),
        "include = [\"config.d/*.toml\"]\n",
    );
    write(
        &source.join("config.d/10-providers.toml"),
        &provider(PROFILE),
    );
    let source_before = snapshot(&source);

    // An empty directory, a file, a dangling link, a link to the source, a link to a directory.
    let empty = root.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, "keep").unwrap();
    let dangling = root.path().join("dangling");
    let mut existing = vec![&empty, &file, &source];
    if made_link(symlink_file(root.path().join("nowhere"), &dangling)) {
        existing.push(&dangling);
    }
    let to_source = root.path().join("to-source");
    if made_link(symlink_dir(&source, &to_source)) {
        existing.push(&to_source);
    }
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let to_elsewhere = root.path().join("to-elsewhere");
    if made_link(symlink_dir(&elsewhere, &to_elsewhere)) {
        existing.push(&to_elsewhere);
    }
    for out in existing {
        let before = snapshot(root.path());
        let error = build(&args(&source, out)).unwrap_err();
        assert!(
            error.contains("already exists"),
            "{}: {error}",
            out.display()
        );
        assert_eq!(snapshot(root.path()), before, "{}", out.display());
    }
    assert_eq!(snapshot(&source), source_before);
}

#[test]
fn an_existing_output_that_links_into_the_source_leaves_the_source_and_the_output_as_they_were() {
    let root = tempdir();
    let source = root.path().join("src");
    write(
        &source.join("config.toml"),
        "include = [\"config.d/*.toml\"]\n",
    );
    write(
        &source.join("config.d/10-providers.toml"),
        &provider(PROFILE),
    );
    // An output directory whose config.d is the source's, whose layer is a hard link to an
    // included file, and whose config.toml links to the main file.
    let out = root.path().join("out");
    std::fs::create_dir(&out).unwrap();
    made_link(symlink_dir(source.join("config.d"), out.join("config.d")));
    made_link(symlink_file(
        source.join("config.toml"),
        out.join("config.toml"),
    ));
    std::fs::hard_link(
        source.join("config.d/10-providers.toml"),
        source.join("config.d/zz-worker.toml"),
    )
    .unwrap();
    let before = snapshot(root.path());
    assert!(build(&args(&source, &out)).is_err());
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn a_new_output_inside_the_source_or_a_forbidden_place_is_refused() {
    let root = tempdir();
    let source = root.path().join("src");
    write(
        &source.join("config.toml"),
        "include = [\"config.d/*.toml\"]\n",
    );
    write(
        &source.join("config.d/10-providers.toml"),
        &provider(PROFILE),
    );
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let link_into_source = root.path().join("link");
    let mut forbidden = vec![source.join("overlay")];
    if made_link(symlink_dir(&source, &link_into_source)) {
        forbidden.push(link_into_source.join("overlay"));
    }
    let before = snapshot(root.path());

    for out in forbidden {
        assert!(build(&args(&source, &out)).is_err(), "{}", out.display());
    }
    let mut forbidding = args(&source, &repo.join("deep").join("overlay"));
    forbidding.forbid = vec![repo.clone()];
    assert!(build(&forbidding).is_err());
    assert_eq!(snapshot(root.path()), before);
}

#[cfg(windows)]
#[test]
fn canonical_directory_prefix_does_not_allow_wildcard_directory_names() {
    let root = tempdir();
    assert!(
        root.path()
            .as_os_str()
            .to_string_lossy()
            .starts_with(r"\\?\")
    );
    for subdir in ["config?", "config*"] {
        write(
            &root.path().join("config.toml"),
            &format!("include = [\"{subdir}/rules.toml\"]\n"),
        );
        let result = Config::load_strict(&LoadOptions {
            user_config_dir: Some(root.path().to_owned()),
            read_env: false,
            ..Default::default()
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("directory must be fixed")
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_checks_literal_arguments_and_exclusions_before_creating_any_parent() {
    let root = tempdir();
    let source = root.path().join("設定");
    write(&source.join("config.toml"), &provider(PROFILE));
    let repo = root.path().join("Work");
    std::fs::create_dir(&repo).unwrap();
    let out = root.path().join("new").join("trial");
    let before = snapshot(root.path());

    for (name, model, effort) in [
        ("codex-work", "model", "high"),
        ("codex-personal", "not literal", "high"),
        ("codex-personal", "model", "bad\""),
    ] {
        let mut input = args(&source, &out);
        input.profile = name.into();
        input.model = model.into();
        input.effort = effort.into();
        assert!(build(&input).is_err());
    }
    let mut forbidden = args(
        &source,
        &root.path().join("WORK").join("nested").join("trial"),
    );
    forbidden.forbid.push(repo.clone());
    assert!(build(&forbidden).is_err());
    for bad in [
        r"C:trial",
        r"\\remote\test\trial",
        r"C:\data\..\trial",
        r"C:\trial:stream",
    ] {
        assert!(build(&args(&source, Path::new(bad))).is_err());
    }
    assert_eq!(snapshot(root.path()), before);
    let mut valid = args(&source, &out);
    valid.forbid.push(repo);
    build(&valid).unwrap();
    assert_effective(&out);
    windows_security::open_private(out.parent().unwrap()).unwrap();
    assert!(build(&valid).is_err());
}
