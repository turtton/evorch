//! Whether the guidance of a loaded configuration is put in effect, and the generation it moves.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{Config, LoadOptions};
use event_bus::{DiagnosticEvent, EventBus, EventKind, EventReceiver, event::diagnostic_codes};

use super::MAX_BYTES;
use crate::AgentRuntime;
use crate::rules::ProjectTrust;
use crate::sandbox_settings::ReviewSettings;
use crate::setup::{
    SetupCaller, SetupGuideSource, SetupOverride, SetupProposalRejected, SetupProposalSink,
};

const GUIDANCE: &str = "Prefer to ask before pushing.";

/// Loads `text` as the main user file in `dir`, the way the core does at start.
pub(crate) fn load_text(dir: &Path, text: &str) -> Config {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(windows)]
    let dir = &dir.canonicalize().unwrap();
    std::fs::write(dir.join("config.toml"), text).unwrap();
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
}

/// A configuration whose main user file in `dir` holds `prompt`.
pub(crate) fn config_with_prompt(dir: &Path, prompt: &str) -> Config {
    load_text(
        dir,
        &format!("[sandbox]\nauto_review_prompt = '''{prompt}'''\n"),
    )
}

struct Fixture {
    runtime: AgentRuntime,
    events: EventReceiver,
}

impl Fixture {
    fn new() -> Self {
        let bus = Arc::new(EventBus::new(32));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            Arc::new(crate::compose::UnconfiguredModel),
        );
        Self {
            events: bus.subscribe(),
            runtime,
        }
    }

    fn not_applied(&mut self) -> Vec<DiagnosticEvent> {
        self.events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code == diagnostic_codes::AUTO_REVIEW_PROMPT_NOT_APPLIED =>
                {
                    Some(diagnostic)
                }
                _ => None,
            })
            .collect()
    }

    /// Applies `config` and expects it to be refused with exactly one diagnostic that names the
    /// reason and never carries the text.
    fn assert_refused(&mut self, config: &Config, reason: &str) {
        self.runtime.apply_auto_review_prompt(config);
        assert_eq!(self.runtime.auto_review_prompt(), None);
        let diagnostics = self.not_applied();
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("one diagnostic, got {diagnostics:?}");
        };
        assert_eq!(diagnostic.severity, event_bus::DiagnosticSeverity::Warning);
        assert!(
            diagnostic.detail.contains(&format!("reason={reason}")),
            "{}",
            diagnostic.detail
        );
        let text = config.sandbox.auto_review_prompt.as_deref().unwrap().trim();
        assert!(!diagnostic.detail.contains(text), "{}", diagnostic.detail);
    }

    fn assert_applied(&mut self, config: &Config) {
        self.runtime.apply_auto_review_prompt(config);
        assert_eq!(self.runtime.auto_review_prompt().as_deref(), Some(GUIDANCE));
        assert!(self.not_applied().is_empty());
    }
}

fn canonical(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().canonicalize().unwrap()
}

#[test]
fn guidance_outside_every_region_is_applied_trimmed() {
    let mut fixture = Fixture::new();
    let user = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    fixture
        .runtime
        .set_project_trust(canonical(&elsewhere), ProjectTrust::Approved);
    let config = config_with_prompt(user.path(), &format!("\n  {GUIDANCE}  \n"));
    fixture.assert_applied(&config);
}

#[test]
fn the_file_in_a_project_an_allowed_directory_or_a_scratch_area_is_not_applied() {
    let mut fixture = Fixture::new();
    let region = tempfile::tempdir().unwrap();
    let config_dir = canonical(&region).join("cfg");
    let config = config_with_prompt(&config_dir, GUIDANCE);

    // Not registered yet: applied.
    fixture.assert_applied(&config);

    // A project.
    fixture
        .runtime
        .set_project_trust(canonical(&region), ProjectTrust::Unapproved);
    fixture.assert_refused(&config, "agent_writable");
    fixture.runtime.shared.project_trust.lock().unwrap().clear();
    fixture.assert_applied(&config);

    // An allowed directory, by its registered key and by the paths it holds.
    let elsewhere = tempfile::tempdir().unwrap();
    for (key, paths) in [
        (canonical(&region), vec![]),
        (canonical(&elsewhere), vec![canonical(&region)]),
    ] {
        fixture
            .runtime
            .shared
            .allowed_directories
            .lock()
            .unwrap()
            .insert(key, sandbox::LivePaths::new(paths));
        fixture.assert_refused(&config, "agent_writable");
        fixture
            .runtime
            .shared
            .allowed_directories
            .lock()
            .unwrap()
            .clear();
        fixture.assert_applied(&config);
    }

    // The scratch area; its attachment directory is created beside it, so keep it in a temp dir.
    let base = tempfile::tempdir().unwrap();
    let parent = canonical(&base).join("scratch");
    std::fs::create_dir_all(&parent).unwrap();
    let config = config_with_prompt(&parent.join("cfg"), GUIDANCE);
    fixture.assert_applied(&config);
    fixture
        .runtime
        .set_thread_scratch(Arc::new(crate::scratch::ThreadScratch::at(parent)));
    fixture.assert_refused(&config, "agent_writable");
}

#[test]
fn the_active_project_and_its_working_directory_are_regions() {
    let mut fixture = Fixture::new();
    let region = tempfile::tempdir().unwrap();
    let config = config_with_prompt(&canonical(&region).join("cfg"), GUIDANCE);
    fixture.assert_applied(&config);
    fixture
        .runtime
        .set_project_root(canonical(&region))
        .unwrap();
    fixture.assert_refused(&config, "agent_writable");
}

struct NoProposals;
impl SetupProposalSink for NoProposals {
    fn prepare(
        &self,
        _: SetupCaller<'_>,
        _: Vec<SetupOverride>,
    ) -> Result<(), SetupProposalRejected> {
        Ok(())
    }
}

struct NoGuide;
#[async_trait::async_trait]
impl SetupGuideSource for NoGuide {
    async fn initial_reference(&self) -> String {
        String::new()
    }
}

#[test]
fn the_setup_workspace_alone_is_a_region() {
    let mut fixture = Fixture::new();
    let region = tempfile::tempdir().unwrap();
    let root = canonical(&region);
    let config = config_with_prompt(&root.join("cfg"), GUIDANCE);
    fixture
        .runtime
        .declare_setup(root.clone(), Arc::new(NoProposals), Arc::new(NoGuide));
    // Declaring the workspace also registers it as a project; take that entry away so that only
    // the setup workspace itself can explain the refusal.
    fixture.runtime.shared.project_trust.lock().unwrap().clear();
    assert_eq!(fixture.runtime.setup_workspace(), Some(root.as_path()));
    assert!(fixture.runtime.shared.active_project_root().is_none());
    assert!(
        fixture
            .runtime
            .shared
            .allowed_directories
            .lock()
            .unwrap()
            .is_empty()
    );
    fixture.assert_refused(&config, "agent_writable");
}

#[cfg(unix)]
#[test]
fn a_link_cannot_hide_the_file_from_the_region_check() {
    let mut fixture = Fixture::new();
    let region = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let region_root = canonical(&region);
    fixture
        .runtime
        .set_project_trust(region_root.clone(), ProjectTrust::Approved);

    // The real file is in the region, reached through a link from outside.
    let real = region_root.join("real.toml");
    std::fs::write(
        &real,
        format!("[sandbox]\nauto_review_prompt = '{GUIDANCE}'\n"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&real, outside.path().join("config.toml")).unwrap();
    let config = Config::load_strict(&LoadOptions {
        user_config_dir: Some(outside.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    fixture.assert_refused(&config, "agent_writable");

    // The configured location is in the region, the real file is outside.
    let elsewhere = tempfile::tempdir().unwrap();
    let outside_file = elsewhere.path().join("real.toml");
    std::fs::write(
        &outside_file,
        format!("[sandbox]\nauto_review_prompt = '{GUIDANCE}'\n"),
    )
    .unwrap();
    let configured = region_root.join("cfg");
    std::fs::create_dir_all(&configured).unwrap();
    std::os::unix::fs::symlink(&outside_file, configured.join("config.toml")).unwrap();
    let config = Config::load_strict(&LoadOptions {
        user_config_dir: Some(configured),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    fixture.assert_refused(&config, "agent_writable");
}

#[cfg(unix)]
#[test]
fn a_region_registered_through_a_link_is_compared_by_its_real_path_too() {
    let mut fixture = Fixture::new();
    let region = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let registered = links.path().join("registered");
    std::os::unix::fs::symlink(canonical(&region), &registered).unwrap();
    fixture
        .runtime
        .set_project_trust(registered, ProjectTrust::Approved);
    let config = config_with_prompt(&canonical(&region).join("cfg"), GUIDANCE);
    fixture.assert_refused(&config, "agent_writable");
}

#[test]
fn guidance_longer_than_the_limit_is_refused_and_a_blank_one_is_not_set() {
    let mut fixture = Fixture::new();
    let user = tempfile::tempdir().unwrap();

    let exact = "a".repeat(MAX_BYTES);
    fixture
        .runtime
        .apply_auto_review_prompt(&config_with_prompt(user.path(), &exact));
    assert_eq!(
        fixture.runtime.auto_review_prompt().as_deref(),
        Some(exact.as_str())
    );
    assert!(fixture.not_applied().is_empty());

    let over = "a".repeat(MAX_BYTES + 1);
    fixture.assert_refused(&config_with_prompt(user.path(), &over), "too_long");

    // Whitespace around the text does not count against the limit.
    let padded = format!("  {exact}\n\n");
    fixture
        .runtime
        .apply_auto_review_prompt(&config_with_prompt(user.path(), &padded));
    assert_eq!(
        fixture.runtime.auto_review_prompt().as_deref(),
        Some(exact.as_str())
    );

    // Only whitespace counts as no guidance, silently, and clears what was in effect.
    fixture
        .runtime
        .apply_auto_review_prompt(&config_with_prompt(user.path(), " \n\t "));
    assert_eq!(fixture.runtime.auto_review_prompt(), None);
    assert!(fixture.not_applied().is_empty());
}

#[cfg(windows)]
#[test]
fn windows_rechecks_the_source_and_the_registered_writable_directories() {
    let mut fixture = Fixture::new();
    let user = test_support::files::long_tempdir().unwrap();
    let root = canonical(&user);
    let config = config_with_prompt(&root.join("cfg"), GUIDANCE);
    fixture.assert_applied(&config);

    let register = |fixture: &Fixture, region: PathBuf| {
        fixture
            .runtime
            .shared
            .project_trust
            .lock()
            .unwrap()
            .insert(region, ProjectTrust::Approved);
    };
    register(&fixture, root.join("not-created"));
    fixture.assert_applied(&config);
    register(&fixture, PathBuf::from("drive-relative"));
    fixture.assert_refused(&config, "unverified_region");
    fixture.runtime.shared.project_trust.lock().unwrap().clear();

    // A different spelling of the parent must still cover the file.
    let name = root.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
    register(&fixture, PathBuf::from(name.to_ascii_uppercase()));
    fixture.assert_refused(&config, "agent_writable");
    fixture.runtime.shared.project_trust.lock().unwrap().clear();
    fixture.assert_applied(&config);

    let path = root.join("cfg").join("config.toml");
    std::fs::rename(&path, path.with_extension("previous")).unwrap();
    std::fs::write(&path, "version = 3\n").unwrap();
    fixture.assert_refused(&config, "changed_since_read");
}

#[test]
fn guidance_without_a_confirmed_source_is_refused() {
    let mut fixture = Fixture::new();
    let user = tempfile::tempdir().unwrap();
    let mut config = config_with_prompt(user.path(), GUIDANCE);
    config.auto_review_prompt_source = None;
    fixture.assert_refused(&config, "unbound");
}

#[cfg(unix)]
#[test]
fn a_path_that_leads_elsewhere_after_the_read_is_refused_in_both_directions() {
    let mut fixture = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    let outside = canonical(&dir).join("outside.toml");
    let inside = tempfile::tempdir().unwrap();
    let inside_file = canonical(&inside).join("inside.toml");
    let text = format!("[sandbox]\nauto_review_prompt = '{GUIDANCE}'\n");
    std::fs::write(&outside, &text).unwrap();
    std::fs::write(&inside_file, format!("{text}# a different file\n")).unwrap();
    fixture
        .runtime
        .set_project_trust(canonical(&inside), ProjectTrust::Approved);
    let link = canonical(&dir).join("config.toml");
    let load = || {
        Config::load_strict(&LoadOptions {
            user_config_dir: Some(canonical(&dir)),
            read_env: false,
            ..Default::default()
        })
        .unwrap()
    };

    // Read outside the regions, then the link is moved into one.
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let from_outside = load();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&inside_file, &link).unwrap();
    fixture.assert_refused(&from_outside, "changed_since_read");

    // Read inside a region, then the link is moved out of it.
    let from_inside = load();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    fixture.assert_refused(&from_inside, "changed_since_read");
}

#[test]
fn a_refusal_removes_the_guidance_that_was_in_effect() {
    let mut fixture = Fixture::new();
    let user = tempfile::tempdir().unwrap();
    fixture.assert_applied(&config_with_prompt(user.path(), GUIDANCE));
    fixture.assert_refused(
        &config_with_prompt(user.path(), &"a".repeat(MAX_BYTES + 1)),
        "too_long",
    );
}

#[test]
fn a_changed_value_moves_the_global_and_every_thread_generation() {
    let settings = ReviewSettings::fixed(config::EscalationApproval::Auto, false);
    settings.set_thread("pinned", Some((config::EscalationApproval::User, false)));
    let global = settings.snapshot(None).unwrap();
    let pinned = settings.snapshot(Some("pinned")).unwrap();
    let following = settings.snapshot(Some("following")).unwrap();
    let holds = |snapshots: [crate::sandbox_settings::EscalationSnapshot; 3]| {
        [global, pinned, following]
            .into_iter()
            .zip(snapshots)
            .map(|(before, after)| after == before)
            .collect::<Vec<_>>()
    };
    let reread = || [global, pinned, following].map(|snapshot| settings.reread(snapshot).unwrap());

    assert!(!settings.set_review_prompt(None), "no change");
    assert_eq!(holds(reread()), [true; 3]);

    assert!(settings.set_review_prompt(Some(Arc::from("A"))));
    assert_eq!(holds(reread()), [false; 3], "a pinned thread moves too");

    // The same value again moves nothing; A, then none, then A again moves each time.
    let after_a = [global, pinned, following].map(|snapshot| settings.reread(snapshot).unwrap());
    assert!(!settings.set_review_prompt(Some(Arc::from("A"))));
    assert_eq!(
        [global, pinned, following].map(|snapshot| settings.reread(snapshot).unwrap()),
        after_a
    );
    assert!(settings.set_review_prompt(None));
    assert!(settings.set_review_prompt(Some(Arc::from("A"))));
    assert_ne!(
        [global, pinned, following].map(|snapshot| settings.reread(snapshot).unwrap()),
        after_a
    );
    // The mode and the pins themselves are not touched.
    assert_eq!(
        settings.effective(Some("pinned")),
        Some((config::EscalationApproval::User, false))
    );
    assert_eq!(
        settings.effective(None),
        Some((config::EscalationApproval::Auto, false))
    );
}
