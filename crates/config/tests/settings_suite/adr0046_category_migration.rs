//! ADR 0046 PR1: the retired Worker categories no longer load, and the anonymized
//! fixtures of the normal configuration and the `gpt-kimi` role profile carry every
//! assignment over under the new names. The fixtures live in `fixtures/adr0046`.
use config::{ChainEntryConfig, Config, ConfigError, LoadOptions};

/// The migration table's category renames (Worker); nothing is aliased.
const RENAMES: [(&str, &str); 2] = [("deep", "wide"), ("high-reasoning", "focused")];

fn fixture(name: &str) -> String {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("fixtures/adr0046")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn load(text: &str) -> Result<Config, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("config.toml"), text).unwrap();
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(directory.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
}

fn agents_table<'a>(document: &'a mut toml::Table, profile: Option<&str>) -> &'a mut toml::Table {
    let holder = match profile {
        Some(name) => document["role_profiles"][name].as_table_mut(),
        None => Some(document),
    };
    holder.unwrap()["agents"].as_table_mut().unwrap()
}

/// Applies the migration table's renames to the old fixture; the result must be the new one,
/// so the new fixture differs from the old only by the table (and the scopes the old one names).
fn migrate(before: &str, profile: Option<&str>) -> toml::Table {
    let mut document: toml::Table = toml::from_str(before).unwrap();
    let categories = agents_table(&mut document, profile)["worker"]["categories"]
        .as_table_mut()
        .unwrap();
    for (old, new) in RENAMES {
        let binding = categories
            .remove(old)
            .expect("the old fixture has the category");
        assert!(categories.insert(new.into(), binding).is_none());
    }
    if let Some(scopes) = document
        .get_mut("tools")
        .and_then(|tools| tools["run_js"].get_mut("scopes"))
    {
        *scopes = toml::Value::Array(
            ["worker:wide", "worker:focused"]
                .map(|scope| toml::Value::String(scope.into()))
                .into(),
        );
    }
    document
}

fn chain(entries: &[(&str, &str)]) -> Vec<ChainEntryConfig> {
    entries
        .iter()
        .map(|(route, effort)| ChainEntryConfig::with_effort(*route, *effort))
        .collect()
}

#[test]
fn the_old_fixtures_do_not_load_and_the_error_names_the_new_categories() {
    for name in ["normal.before.toml", "gpt-kimi.before.toml"] {
        let error = load(&fixture(name)).expect_err(name).to_string();
        assert!(error.contains("deep"), "{name}: {error}");
        assert!(
            error.contains(
                "expected one of: quick, wide, focused, module-fix, visual, writing, research"
            ),
            "{name}: {error}"
        );
    }
    for retired in ["deep", "high-reasoning"] {
        let text = fixture("normal.after.toml")
            .replace("[agents.worker.categories.quick]", &format!("[agents.worker.categories.{retired}]\npreset = 'p'\n\n[agents.worker.categories.quick]"));
        let error = load(&text).expect_err(retired).to_string();
        assert!(error.contains(&format!("categories.{retired}")), "{error}");
    }
}

#[test]
fn the_new_fixtures_are_the_old_ones_under_the_migration_table() {
    for (before, after, profile) in [
        ("normal.before.toml", "normal.after.toml", None),
        (
            "gpt-kimi.before.toml",
            "gpt-kimi.after.toml",
            Some("gpt-kimi"),
        ),
    ] {
        assert_eq!(
            migrate(&fixture(before), profile),
            toml::from_str::<toml::Table>(&fixture(after)).unwrap(),
            "{after}"
        );
    }
}

#[test]
fn the_normal_configuration_keeps_every_assignment_under_the_new_names() {
    let config = load(&fixture("normal.after.toml")).unwrap();
    let agents = &config.agents;
    assert_eq!(
        agents.binding_for("worker", Some("wide")).unwrap().models,
        chain(&[("claude-sonnet", "high"), ("claude-opus", "xhigh")])
    );
    assert_eq!(
        agents
            .binding_for("worker", Some("focused"))
            .unwrap()
            .models,
        chain(&[("gpt-sol", "xhigh")])
    );
    assert_eq!(
        agents.binding_for("worker", Some("quick")).unwrap().models,
        chain(&[("gpt-luna+fast", "xhigh")])
    );
    // The Advisor's categories inherit its base binding until they are set.
    for (role, category) in [
        ("advisor", Some("requirements")),
        ("advisor", Some("optimization")),
        ("oracle", Some("optimization")),
        ("advisor", None),
    ] {
        assert_eq!(
            agents.binding_for(role, category).unwrap().models,
            chain(&[("claude-fable", "xhigh")]),
            "{role} {category:?}"
        );
    }
    // The Planner has no category.
    assert!(agents.binding_for("planner", Some("quick")).is_err());
    assert!(config.tools.run_js.enabled);
    assert_eq!(
        config.tools.run_js.scopes,
        ["worker:wide", "worker:focused"]
    );
}

#[test]
fn the_gpt_kimi_profile_keeps_every_assignment_and_the_oracle_alias_inherits() {
    let config = load(&fixture("gpt-kimi.after.toml")).unwrap();
    let profile = config.role_profile_config(Some("gpt-kimi")).unwrap();
    let agents = &profile.agents;
    assert_eq!(
        agents.binding_for("worker", Some("wide")).unwrap().models,
        chain(&[("astra", "xhigh")])
    );
    assert_eq!(
        agents
            .binding_for("worker", Some("focused"))
            .unwrap()
            .models,
        chain(&[("sol", "xhigh")])
    );
    // `[agents.roles.oracle]` is the legacy spelling of the advisor binding.
    for category in ["requirements", "optimization"] {
        assert_eq!(
            agents
                .binding_for("advisor", Some(category))
                .unwrap()
                .models,
            chain(&[("sol", "xhigh")]),
            "{category}"
        );
    }
    assert_eq!(agents.roles.advisor.models, chain(&[("sol", "xhigh")]));
    // No explicit scopes: the defaults now name the renamed categories.
    for (category, offered) in [
        (Some("wide"), true),
        (Some("focused"), true),
        (Some("quick"), false),
        (Some("deep"), false),
        (None, false),
    ] {
        assert_eq!(
            config.tools.run_js.offered_to("worker", category),
            offered,
            "{category:?}"
        );
    }
}

#[test]
fn an_inactive_profile_with_a_retired_category_is_refused_too() {
    let text = fixture("gpt-kimi.after.toml").replace(
        "role_profile = \"gpt-kimi\"\n",
        "role_profile = \"default\"\n",
    );
    load(&text).unwrap();
    let inactive = format!(
        "{text}\n[role_profiles.other.agents.worker.categories.deep]\nmodels = [{{ route = \"sol\" }}]\n"
    );
    let error = load(&inactive)
        .expect_err("an inactive profile is validated")
        .to_string();
    assert!(error.contains("deep"), "{error}");
}

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The files the loader reads from one layer directory, as paths relative to it: the main
/// `config.toml` and the `config.d/*.toml` drop-ins that exist.
fn layer_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if dir.join("config.toml").is_file() {
        files.push(PathBuf::from("config.toml"));
    }
    if let Ok(entries) = std::fs::read_dir(dir.join("config.d")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "toml")
                && path.is_file()
            {
                files.push(PathBuf::from("config.d").join(entry.file_name()));
            }
        }
    }
    files.sort();
    files
}

fn is_blank(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.trim().is_empty())
}

fn require_directory(label: &str, path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "{label} must be an absolute path: {}",
            path.display()
        ));
    }
    if !path.is_dir() {
        return Err(format!("{label} is not a directory: {}", path.display()));
    }
    Ok(())
}

/// The project directories named by `EVORCH_CANDIDATE_PROJECT_DIRS`; none when it is unset or empty.
fn parse_project_dirs(value: Option<OsString>) -> Vec<PathBuf> {
    value
        .filter(|list| !list.is_empty())
        .map(|list| std::env::split_paths(&list).collect())
        .unwrap_or_default()
}

/// Checks a migration candidate the way startup would load it, and that the check looked at
/// something: the candidate must hold, at the same places, every file the loader reads from the
/// backup (`config.toml`, `config.d/*.toml`), and each project must have a layer file. Then the
/// strict loader (no environment layer) reads it for the user layer alone and for each project,
/// with every role profile selected in turn.
fn check_candidate(backup: &Path, candidate: &Path, projects: &[PathBuf]) -> Result<(), String> {
    require_directory("backup", backup)?;
    require_directory("candidate", candidate)?;
    if backup.canonicalize().ok() == candidate.canonicalize().ok() {
        return Err(format!(
            "the candidate is the backup itself: {}",
            candidate.display()
        ));
    }
    let expected = layer_files(backup);
    if expected.is_empty() {
        return Err(format!(
            "the backup has no file the loader reads (looked for config.toml and config.d/*.toml under {})",
            backup.display()
        ));
    }
    let mut problems = Vec::new();
    for relative in &expected {
        let path = candidate.join(relative);
        if !path.is_file() {
            problems.push(format!("missing in the candidate: {}", path.display()));
        } else if is_blank(&path) && !is_blank(&backup.join(relative)) {
            problems.push(format!("empty in the candidate: {}", path.display()));
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    for project in projects {
        require_directory("project", project)?;
        let layer = project.join(config::PROJECT_CONFIG_DIR);
        if layer_files(&layer).is_empty() {
            return Err(format!(
                "the project has no layer file (looked for config.toml and config.d/*.toml under {}); list only projects that have one",
                layer.display()
            ));
        }
    }
    let mut failures = Vec::new();
    for project_dir in std::iter::once(None).chain(projects.iter().map(Some)) {
        let options = |overrides: Option<toml::Value>| LoadOptions {
            user_config_dir: Some(candidate.to_path_buf()),
            project_dir: project_dir.cloned(),
            read_env: false,
            cli_overrides: overrides,
            ..Default::default()
        };
        match Config::load_strict(&options(None)) {
            Err(error) => failures.push(format!("{project_dir:?}: {error}")),
            Ok(config) => {
                for name in config.role_profiles.keys() {
                    let selected = toml::from_str(&format!("role_profile = {name:?}")).unwrap();
                    if let Err(error) = Config::load_strict(&options(Some(selected))) {
                        failures.push(format!("{project_dir:?} profile {name}: {error}"));
                    }
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// Runs [`check_candidate`] on the locations named by the environment, for the check before a
/// switch: `EVORCH_CANDIDATE_BACKUP_DIR` (the current user config directory),
/// `EVORCH_CANDIDATE_CONFIG_DIR` (the migrated copy of it) and, when projects have a layer,
/// `EVORCH_CANDIDATE_PROJECT_DIRS` (their roots, separated like `PATH`); all absolute.
#[test]
#[ignore = "reads the locations named by EVORCH_CANDIDATE_BACKUP_DIR and EVORCH_CANDIDATE_CONFIG_DIR"]
fn a_migration_candidate_loads_strictly_like_startup() {
    let directory = |name: &str| {
        PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
    };
    let projects = parse_project_dirs(std::env::var_os("EVORCH_CANDIDATE_PROJECT_DIRS"));
    if let Err(problems) = check_candidate(
        &directory("EVORCH_CANDIDATE_BACKUP_DIR"),
        &directory("EVORCH_CANDIDATE_CONFIG_DIR"),
        &projects,
    ) {
        panic!("{problems}");
    }
}

struct Layout {
    _root: tempfile::TempDir,
    backup: PathBuf,
    candidate: PathBuf,
    project: PathBuf,
}

/// A backup and its migrated copy with a drop-in each, and a project that selects a profile.
fn layout(before: &str, after: &str) -> Layout {
    let root = tempfile::tempdir().unwrap();
    let path = |name: &str| root.path().canonicalize().unwrap().join(name);
    let (backup, candidate, project) = (path("backup"), path("candidate"), path("project"));
    for (directory, main) in [(&backup, before), (&candidate, after)] {
        std::fs::create_dir_all(directory.join("config.d")).unwrap();
        std::fs::write(
            directory.join("config.toml"),
            format!("include = [\"config.d/*.toml\"]\n{}", fixture(main)),
        )
        .unwrap();
        std::fs::write(
            directory.join("config.d/50-extra.toml"),
            "[tools.run_js]\nenabled = true\n",
        )
        .unwrap();
    }
    std::fs::create_dir_all(project.join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        project.join(config::PROJECT_CONFIG_DIR).join("config.toml"),
        "version = 3\nrole_profile = \"default\"\n",
    )
    .unwrap();
    Layout {
        _root: root,
        backup,
        candidate,
        project,
    }
}

#[test]
fn a_migrated_candidate_passes_with_drop_ins_and_a_project_layer() {
    for (before, after) in [
        ("normal.before.toml", "normal.after.toml"),
        ("gpt-kimi.before.toml", "gpt-kimi.after.toml"),
    ] {
        let layout = layout(before, after);
        check_candidate(&layout.backup, &layout.candidate, &[]).expect(after);
        check_candidate(
            &layout.backup,
            &layout.candidate,
            std::slice::from_ref(&layout.project),
        )
        .expect(after);
    }
}

#[test]
fn a_candidate_that_still_names_a_retired_category_fails_in_every_layer() {
    let layout = layout("normal.before.toml", "normal.before.toml");
    let error = check_candidate(
        &layout.backup,
        &layout.candidate,
        std::slice::from_ref(&layout.project),
    )
    .unwrap_err();
    // An included file contributes, so the key is named and the retired value is not.
    assert!(
        error.contains("tools.run_js.scopes[0]") && !error.contains("deep"),
        "{error}"
    );

    let layout = layout_with_dropin("[tools.run_js]\nscopes = [\"worker:deep\"]\n");
    let error = check_candidate(&layout.backup, &layout.candidate, &[]).unwrap_err();
    assert!(
        error.contains("tools.run_js.scopes[0]") && !error.contains("worker:deep"),
        "{error}"
    );
}

fn layout_with_dropin(dropin: &str) -> Layout {
    let layout = layout("normal.before.toml", "normal.after.toml");
    std::fs::write(layout.candidate.join("config.d/50-extra.toml"), dropin).unwrap();
    layout
}

#[test]
fn a_candidate_without_the_files_the_loader_reads_does_not_pass() {
    let layout = layout("normal.before.toml", "normal.after.toml");
    let empty = layout.candidate.parent().unwrap().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let error = check_candidate(&layout.backup, &empty, &[]).unwrap_err();
    assert!(
        error.contains("missing in the candidate") && error.contains("config.toml"),
        "{error}"
    );

    // The directory above the candidate holds `candidate/config.toml`, not `config.toml`.
    let error =
        check_candidate(&layout.backup, layout.candidate.parent().unwrap(), &[]).unwrap_err();
    assert!(error.contains("missing in the candidate"), "{error}");

    std::fs::remove_file(layout.candidate.join("config.d/50-extra.toml")).unwrap();
    let error = check_candidate(&layout.backup, &layout.candidate, &[]).unwrap_err();
    assert!(error.contains("50-extra.toml"), "{error}");
    std::fs::write(layout.candidate.join("config.d/50-extra.toml"), "\n").unwrap();
    let error = check_candidate(&layout.backup, &layout.candidate, &[]).unwrap_err();
    assert!(error.contains("empty in the candidate"), "{error}");

    std::fs::write(
        layout.candidate.join("config.d/50-extra.toml"),
        "version = 3\n",
    )
    .unwrap();
    std::fs::write(layout.candidate.join("config.toml"), "").unwrap();
    let error = check_candidate(&layout.backup, &layout.candidate, &[]).unwrap_err();
    assert!(error.contains("empty in the candidate"), "{error}");
}

#[test]
fn a_backup_without_loader_files_or_the_backup_itself_is_not_a_check() {
    let layout = layout("normal.before.toml", "normal.after.toml");
    let empty = layout.candidate.parent().unwrap().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let error = check_candidate(&empty, &layout.candidate, &[]).unwrap_err();
    assert!(error.contains("backup has no file"), "{error}");
    let error = check_candidate(&layout.backup, &layout.backup, &[]).unwrap_err();
    assert!(error.contains("the backup itself"), "{error}");
}

#[test]
fn a_project_without_a_layer_file_is_refused_not_skipped() {
    let layout = layout("normal.before.toml", "normal.after.toml");
    let bare = layout.candidate.parent().unwrap().join("bare");
    std::fs::create_dir_all(bare.join(config::PROJECT_CONFIG_DIR)).unwrap();
    let error = check_candidate(
        &layout.backup,
        &layout.candidate,
        std::slice::from_ref(&bare),
    )
    .unwrap_err();
    assert!(
        error.contains("no layer file") && error.contains(".agents/evorch"),
        "{error}"
    );
    let error = check_candidate(
        &layout.backup,
        &layout.candidate,
        &[layout.project.clone(), bare],
    )
    .unwrap_err();
    assert!(error.contains("no layer file"), "{error}");

    let missing = layout.candidate.parent().unwrap().join("no-such-project");
    let error = check_candidate(&layout.backup, &layout.candidate, &[missing]).unwrap_err();
    assert!(error.contains("not a directory"), "{error}");
}

#[test]
fn relative_paths_and_empty_list_entries_are_refused() {
    let layout = layout("normal.before.toml", "normal.after.toml");
    let error = check_candidate(Path::new("backup"), &layout.candidate, &[]).unwrap_err();
    assert!(error.contains("absolute"), "{error}");
    let error = check_candidate(&layout.backup, Path::new("."), &[]).unwrap_err();
    assert!(error.contains("absolute"), "{error}");

    assert!(parse_project_dirs(None).is_empty());
    assert!(parse_project_dirs(Some(OsString::new())).is_empty());
    let list = std::env::join_paths([&layout.project]).unwrap();
    assert_eq!(
        parse_project_dirs(Some(list.clone())),
        std::slice::from_ref(&layout.project)
    );
    // A trailing separator adds an empty, relative entry instead of being dropped.
    let mut trailing = list;
    trailing.push(":");
    let projects = parse_project_dirs(Some(trailing));
    assert_eq!(projects.len(), 2);
    let error = check_candidate(&layout.backup, &layout.candidate, &projects).unwrap_err();
    assert!(error.contains("absolute"), "{error}");
}
