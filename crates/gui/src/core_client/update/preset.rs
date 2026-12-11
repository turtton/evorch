//! The presets that register an update target and a restart target, and the config text they
//! produce.
//!
//! An update target says how to build a whole GUI output and where the GUI and the core are in
//! it (`RestartTargetConfig::Update`); a restart target builds the core alone
//! (`RestartTargetConfig::Command`). A preset fills them in from the little a person has to
//! choose. Only the Nix flake preset exists; another source (GitHub Releases, a separate
//! updater) would be another [`Preset`] with its own input and its own table.
use std::path::Path;

/// The flake a Nix preset builds from unless told otherwise.
pub const DEFAULT_FLAKE: &str = "github:turtton/evorch";
/// The package of the flake that holds the GUI and the core. Added to the flake reference
/// when the command is made, so a person only ever types the flake.
pub const PACKAGE: &str = "evorch-gui-cef";
/// The package of the flake that holds the core with the `evorch-js-worker` beside it (the
/// `evorch-core` package has no worker, so `run_js` would fail), for a restart that keeps the window.
pub const CORE_PACKAGE: &str = "evorch";
const CORE_BIN_SUFFIX: &str = "bin/evorch-core";
const GUI_SUFFIX: &str = "bin/evorch-gui-cef";
const CORE_SUFFIX: &str = "libexec/evorch-gui-cef/evorch-core";
const RESOLVE_TIMEOUT_SECS: u64 = 3600;
const MAX_FLAKE_BYTES: usize = 1024;
const MAX_ID_BYTES: usize = 64;
const MAX_ARG_PATH_BYTES: usize = 4096;
const OUT_LINK: &str = "{out_link}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    NixFlake,
}

impl Preset {
    /// The target ID the preset is saved under, before a number makes it unique.
    pub fn id_base(self) -> &'static str {
        match self {
            Self::NixFlake => "nix-flake",
        }
    }

    /// The same for the restart target of the preset.
    pub fn restart_id_base(self) -> &'static str {
        match self {
            Self::NixFlake => "nix-core",
        }
    }
}

/// Which targets of the preset are registered. Both by default, and at least one is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Targets {
    pub update: bool,
    pub restart: bool,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            update: true,
            restart: true,
        }
    }
}

/// What a person fills in for [`Preset::NixFlake`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixFlake {
    /// A flake reference without an attribute, for example `github:turtton/evorch`.
    pub flake: String,
    /// Absolute path of `nix`.
    pub nix: String,
    /// What to register.
    pub targets: Targets,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("Enter a flake.")]
    FlakeEmpty,
    #[error("Use at most 1024 bytes.")]
    FlakeTooLong,
    #[error("Remove spaces and control characters.")]
    FlakeCharacters,
    #[error("Remove '#…'. The package is added for you.")]
    FlakeAttribute,
    #[error("Remove the leading '-'.")]
    FlakeOption,
    #[error("Enter the full path of nix.")]
    NixPath,
    #[error("Choose at least one target.")]
    NoTarget,
}

impl NixFlake {
    /// The flake reference is checked for what would change what the command means: spaces
    /// and control characters, a leading `-` (an option) and `#` (the package is not part of
    /// what is typed). Whether the flake exists is for the build to say.
    pub fn validate(&self) -> Result<(), InputError> {
        validate_flake(&self.flake)?;
        validate_nix(&self.nix)?;
        if self.targets.update || self.targets.restart {
            Ok(())
        } else {
            Err(InputError::NoTarget)
        }
    }

    /// The command that builds the GUI output and prints its path. `{out_link}` is the
    /// placeholder the core replaces with a link of its own for each build.
    pub fn argv(&self) -> Vec<String> {
        [
            self.nix.as_str(),
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--out-link",
            OUT_LINK,
            "--print-out-paths",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([format!("{}#{PACKAGE}", self.flake)])
        .collect()
    }

    /// The command that builds the core alone and prints its path. It makes no link: the core
    /// is started from the store path, which a restart does not need kept.
    pub fn restart_argv(&self) -> Vec<String> {
        [
            self.nix.as_str(),
            "--extra-experimental-features",
            "nix-command flakes",
            "build",
            "--no-link",
            "--print-out-paths",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([format!("{}#{CORE_PACKAGE}", self.flake)])
        .collect()
    }
}

pub fn validate_flake(flake: &str) -> Result<(), InputError> {
    if flake.is_empty() {
        Err(InputError::FlakeEmpty)
    } else if flake.len() > MAX_FLAKE_BYTES {
        Err(InputError::FlakeTooLong)
    } else if flake.contains('#') {
        Err(InputError::FlakeAttribute)
    } else if flake.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err(InputError::FlakeCharacters)
    } else if flake.starts_with('-') {
        Err(InputError::FlakeOption)
    } else {
        Ok(())
    }
}

pub fn validate_nix(nix: &str) -> Result<(), InputError> {
    let usable = Path::new(nix).is_absolute()
        && nix.len() <= MAX_ARG_PATH_BYTES
        && !nix.chars().any(char::is_control);
    if usable {
        Ok(())
    } else {
        Err(InputError::NixPath)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AddError {
    #[error("The config file has errors. Fix it first.")]
    Unreadable,
    #[error("The config file cannot take this target.")]
    Conflict,
}

/// The IDs of the restart and update targets the config text already has.
pub fn target_ids(config: &str) -> Result<Vec<String>, AddError> {
    let document: toml::Table = toml::from_str(config).map_err(|_| AddError::Unreadable)?;
    let Some(targets) = lookup(&document, &["core", "restart", "targets"]) else {
        return Ok(Vec::new());
    };
    let toml::Value::Table(targets) = targets else {
        return Err(AddError::Conflict);
    };
    Ok(targets.keys().cloned().collect())
}

fn lookup<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    let value = table.get(*first)?;
    if rest.is_empty() {
        return Some(value);
    }
    match value {
        toml::Value::Table(table) => lookup(table, rest),
        _ => None,
    }
}

/// The ID for a new target of `preset`: the base, then `-2`, `-3` and so on until it is not
/// in `taken`. The length is kept within what an ID may have.
pub fn free_id(preset: Preset, taken: &[String]) -> String {
    free_name(preset.id_base(), taken)
}

/// [`free_id`] for the restart target.
pub fn free_restart_id(preset: Preset, taken: &[String]) -> String {
    free_name(preset.restart_id_base(), taken)
}

fn free_name(base: &str, taken: &[String]) -> String {
    let is_free = |id: &str| !taken.iter().any(|taken| taken == id);
    if is_free(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| id.len() <= MAX_ID_BYTES && is_free(id))
        .expect("there are more numbers than targets")
}

/// `config` with the target added as a table of its own at the end, as `id`. Everything
/// else in the text, comments included, stays exactly as it was. The result is read back to
/// check that the target is there as written.
pub fn add_target(config: &str, id: &str, input: &NixFlake) -> Result<String, AddError> {
    input.validate().map_err(|_| AddError::Conflict)?;
    append_table(
        config,
        id,
        &TargetBody {
            argv: input.argv(),
            gui_suffix: GUI_SUFFIX,
            core_suffix: CORE_SUFFIX,
            resolve_timeout_secs: RESOLVE_TIMEOUT_SECS,
        },
    )
}

/// [`add_target`] for the restart target.
pub fn add_restart_target(config: &str, id: &str, input: &NixFlake) -> Result<String, AddError> {
    input.validate().map_err(|_| AddError::Conflict)?;
    append_table(
        config,
        id,
        &RestartBody {
            argv: input.restart_argv(),
            result_suffix: CORE_BIN_SUFFIX,
            resolve_timeout_secs: RESOLVE_TIMEOUT_SECS,
        },
    )
}

/// `config` with the targets the input names added, each under the first free ID of its
/// kind. If one of them cannot be added, nothing is.
pub fn add_targets(config: &str, input: &NixFlake) -> Result<String, AddError> {
    input.validate().map_err(|_| AddError::Conflict)?;
    let mut taken = target_ids(config)?;
    let mut text = config.to_owned();
    if input.targets.update {
        let id = free_id(Preset::NixFlake, &taken);
        text = add_target(&text, &id, input)?;
        taken.push(id);
    }
    if input.targets.restart {
        let id = free_restart_id(Preset::NixFlake, &taken);
        text = add_restart_target(&text, &id, input)?;
    }
    Ok(text)
}

fn append_table(config: &str, id: &str, body: &impl serde::Serialize) -> Result<String, AddError> {
    let taken = target_ids(config)?;
    if taken.iter().any(|taken| taken == id) {
        return Err(AddError::Conflict);
    }
    let body = toml::to_string(body).map_err(|_| AddError::Conflict)?;
    let separator = if config.is_empty() || config.ends_with("\n\n") {
        ""
    } else if config.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let text = format!("{config}{separator}[core.restart.targets.{id}]\n{body}");
    let expected: toml::Table = toml::from_str(&body).map_err(|_| AddError::Conflict)?;
    let added: toml::Table = toml::from_str(&text).map_err(|_| AddError::Conflict)?;
    match lookup(&added, &["core", "restart", "targets", id]) {
        Some(toml::Value::Table(table)) if *table == expected => Ok(text),
        _ => Err(AddError::Conflict),
    }
}

#[derive(serde::Serialize)]
struct TargetBody {
    argv: Vec<String>,
    gui_suffix: &'static str,
    core_suffix: &'static str,
    resolve_timeout_secs: u64,
}

#[derive(serde::Serialize)]
struct RestartBody {
    argv: Vec<String>,
    result_suffix: &'static str,
    resolve_timeout_secs: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> NixFlake {
        NixFlake {
            flake: DEFAULT_FLAKE.into(),
            nix: "/run/current-system/sw/bin/nix".into(),
            targets: Targets::default(),
        }
    }

    /// The table the default input registers, as the config file has it.
    const DEFAULT_TABLE: &str = "[core.restart.targets.nix-flake]\n\
        argv = [\"/run/current-system/sw/bin/nix\", \"--extra-experimental-features\", \
        \"nix-command flakes\", \"build\", \"--out-link\", \"{out_link}\", \"--print-out-paths\", \
        \"github:turtton/evorch#evorch-gui-cef\"]\n\
        gui_suffix = \"bin/evorch-gui-cef\"\n\
        core_suffix = \"libexec/evorch-gui-cef/evorch-core\"\n\
        resolve_timeout_secs = 3600\n";

    #[test]
    fn the_default_flake_is_accepted_and_the_package_is_added_only_in_the_command() {
        assert_eq!(input().validate(), Ok(()));
        assert_eq!(
            input().argv().last().map(String::as_str),
            Some("github:turtton/evorch#evorch-gui-cef")
        );
        assert_eq!(
            input().argv().iter().filter(|a| *a == OUT_LINK).count(),
            1,
            "one placeholder for the core to fill in"
        );
    }

    #[test]
    fn a_flake_that_would_change_the_command_is_refused_with_one_reason() {
        for (flake, error) in [
            ("", InputError::FlakeEmpty),
            ("github:a/b#evorch-gui-cef", InputError::FlakeAttribute),
            ("github:a/b#", InputError::FlakeAttribute),
            ("github:a/b c", InputError::FlakeCharacters),
            ("github:a/b\n", InputError::FlakeCharacters),
            ("github:a/b\u{7f}", InputError::FlakeCharacters),
            ("--impure", InputError::FlakeOption),
            ("-x", InputError::FlakeOption),
        ] {
            assert_eq!(validate_flake(flake), Err(error), "{flake:?}");
        }
        assert_eq!(
            validate_flake(&"a".repeat(MAX_FLAKE_BYTES + 1)),
            Err(InputError::FlakeTooLong)
        );
        assert_eq!(validate_flake(&"a".repeat(MAX_FLAKE_BYTES)), Ok(()));
        for flake in [
            "github:turtton/evorch",
            "git+file:///tmp/x?rev=abc",
            "path:/x",
        ] {
            assert_eq!(validate_flake(flake), Ok(()), "{flake}");
        }
    }

    #[test]
    fn nix_must_be_a_full_path() {
        for nix in ["", "nix", "./nix", "/usr/bin/nix\n"] {
            assert_eq!(validate_nix(nix), Err(InputError::NixPath), "{nix:?}");
        }
        assert_eq!(validate_nix("/usr/bin/nix"), Ok(()));
    }

    #[test]
    fn the_target_is_added_as_a_table_of_its_own_and_the_rest_is_kept_as_it_was() {
        assert_eq!(
            add_target("", "nix-flake", &input()).unwrap(),
            DEFAULT_TABLE
        );
        let existing =
            "# my config\n[core.restart]\ntimeout_secs = 30\n\n[providers.local]\nmodels = ['m']";
        let added = add_target(existing, "nix-flake", &input()).unwrap();
        assert_eq!(added, format!("{existing}\n\n{DEFAULT_TABLE}"));
        let with_blank = format!("{existing}\n\n");
        assert_eq!(
            add_target(&with_blank, "nix-flake", &input()).unwrap(),
            format!("{with_blank}{DEFAULT_TABLE}")
        );
    }

    #[test]
    fn ids_that_are_taken_are_not_reused_and_a_taken_id_is_never_overwritten() {
        let config = "[core.restart.targets.nix-flake]\npath = '/bin/true'\n\
                      [core.restart.targets.nix-flake-2]\npath = '/bin/true'\n";
        let taken = target_ids(config).unwrap();
        assert_eq!(taken, ["nix-flake", "nix-flake-2"]);
        assert_eq!(free_id(Preset::NixFlake, &[]), "nix-flake");
        assert_eq!(free_id(Preset::NixFlake, &taken), "nix-flake-3");
        assert_eq!(
            add_target(config, "nix-flake", &input()),
            Err(AddError::Conflict)
        );
        let added = add_target(config, "nix-flake-3", &input()).unwrap();
        assert!(added.starts_with(config));
        assert_eq!(target_ids(&added).unwrap().len(), 3);
    }

    #[test]
    fn config_text_the_target_cannot_be_added_to_is_reported_and_left_alone() {
        assert_eq!(
            add_target("[core", "nix-flake", &input()),
            Err(AddError::Unreadable)
        );
        // targets given inline cannot be extended by a table of their own.
        let inline = "[core.restart]\ntargets = { a = { path = '/bin/true' } }\n";
        assert_eq!(
            add_target(inline, "nix-flake", &input()),
            Err(AddError::Conflict)
        );
        assert_eq!(
            add_target("core = 1\n", "nix-flake", &input()),
            Err(AddError::Conflict)
        );
    }

    #[test]
    fn the_registered_table_is_the_update_target_the_config_documents() {
        let config = "[core.restart]\nupdate_hold_secs = 60\n";
        let text = add_target(config, "nix-flake", &input()).unwrap();
        let expected: toml::Table = toml::from_str(
            r#"
            [core.restart]
            update_hold_secs = 60

            [core.restart.targets.nix-flake]
            argv = ["/run/current-system/sw/bin/nix", "--extra-experimental-features", "nix-command flakes",
                    "build", "--out-link", "{out_link}", "--print-out-paths", "github:turtton/evorch#evorch-gui-cef"]
            gui_suffix = "bin/evorch-gui-cef"
            core_suffix = "libexec/evorch-gui-cef/evorch-core"
            resolve_timeout_secs = 3600
            "#,
        )
        .unwrap();
        assert_eq!(toml::from_str::<toml::Table>(&text).unwrap(), expected);
    }

    #[test]
    fn the_restart_table_builds_the_package_with_the_core_without_a_link() {
        let text = add_restart_target("", "nix-core", &input()).unwrap();
        let expected: toml::Table = toml::from_str(
            r#"
            [core.restart.targets.nix-core]
            argv = ["/run/current-system/sw/bin/nix", "--extra-experimental-features", "nix-command flakes",
                    "build", "--no-link", "--print-out-paths", "github:turtton/evorch#evorch"]
            result_suffix = "bin/evorch-core"
            resolve_timeout_secs = 3600
            "#,
        )
        .unwrap();
        assert_eq!(toml::from_str::<toml::Table>(&text).unwrap(), expected);
        assert!(
            !input().restart_argv().iter().any(|a| a == OUT_LINK),
            "a restart target has no placeholder for the core to fill in"
        );
    }

    #[test]
    fn both_targets_are_saved_in_one_text_each_under_its_own_free_name() {
        let both = add_targets("", &input()).unwrap();
        assert_eq!(
            target_ids(&both).unwrap(),
            ["nix-core", "nix-flake"],
            "ids are read back as a sorted table"
        );
        assert_eq!(
            both,
            format!(
                "{DEFAULT_TABLE}\n{}",
                add_restart_target("", "nix-core", &input()).unwrap()
            )
        );

        let taken = "[core.restart.targets.nix-flake]\npath = '/bin/true'\n\
                     [core.restart.targets.nix-core]\npath = '/bin/true'\n";
        let renamed = add_targets(taken, &input()).unwrap();
        assert_eq!(
            target_ids(&renamed).unwrap(),
            ["nix-core", "nix-core-2", "nix-flake", "nix-flake-2"]
        );

        let only = |update, restart| NixFlake {
            targets: Targets { update, restart },
            ..input()
        };
        assert_eq!(
            target_ids(&add_targets("", &only(true, false)).unwrap()).unwrap(),
            ["nix-flake"]
        );
        assert_eq!(
            target_ids(&add_targets("", &only(false, true)).unwrap()).unwrap(),
            ["nix-core"]
        );
        assert_eq!(
            add_targets("", &only(false, false)),
            Err(AddError::Conflict),
            "neither target is nothing to save"
        );
        assert_eq!(only(false, false).validate(), Err(InputError::NoTarget));
    }
}
