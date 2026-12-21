//! Whether an older build, started by hand, has a newer one to point at.
//!
//! The newer build is the one the last Update left behind (see [`super::record`]). Nothing
//! here starts anything or changes which build starts automatically: it only finds out
//! whether to say so.
use super::{display_name, record};
use std::path::{Path, PathBuf};

/// A newer build that Update built and that is still there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// What starts the newer build.
    pub gui: PathBuf,
    /// The newer build, named for people.
    pub build: String,
}

/// The notice for the build running as `own_exe` (its canonical executable), if there is one:
/// the last Update replaced this build, this is not the build it left, and that build's GUI is
/// still there.
///
/// It does not depend on a core: the question is about builds, so it has the same answer
/// whether or not a core is connected. A record that cannot be read gives no notice.
pub fn check(config_dir: &Path, own_exe: &Path) -> Option<Notice> {
    let record = record::read(config_dir)?;
    let replaced = record.from_exes.iter().any(|exe| exe == own_exe);
    let newest = record.to_exe == own_exe;
    #[cfg(windows)]
    let present = core_launcher::update_paths::pin_gui(&record.gui).is_ok();
    #[cfg(unix)]
    let present = std::fs::metadata(&record.gui).is_ok_and(|meta| meta.is_file());
    (replaced && !newest && present).then(|| Notice {
        build: display_name(&record.to_exe),
        gui: record.gui,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::update::record::{FROM_KEPT, write_success};
    use std::fs;

    /// Builds as they are on disk: one directory per build with its GUI in it.
    struct Builds {
        dir: tempfile::TempDir,
    }
    impl Builds {
        fn new() -> Self {
            #[cfg(unix)]
            let dir = tempfile::tempdir().unwrap();
            #[cfg(windows)]
            let dir = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
            let builds = Self { dir };
            #[cfg(windows)]
            core_instance::ConfigIdentity::new(&builds.config()).unwrap();
            builds
        }
        fn config(&self) -> PathBuf {
            self.dir.path().join("config")
        }
        fn exe(&self, name: &str) -> PathBuf {
            #[cfg(windows)]
            {
                self.dir.path().join(format!("h-{name}/evorch-gui.exe"))
            }
            #[cfg(unix)]
            {
                self.dir.path().join(format!("h-{name}/libexec/evorch-gui"))
            }
        }
        fn gui(&self, name: &str) -> PathBuf {
            #[cfg(windows)]
            {
                self.exe(name)
            }
            #[cfg(unix)]
            {
                self.dir.path().join(format!("h-{name}/bin/evorch-gui-cef"))
            }
        }
        fn install(&self, name: &str) {
            for path in [self.exe(name), self.gui(name)] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "").unwrap();
            }
        }
        /// An Update that replaced build `old` by build `new`.
        fn update(&self, old: &str, new: &str) {
            self.install(new);
            write_success(
                &self.config(),
                &self.exe(old),
                &self.exe(new),
                &self.gui(new),
                None,
            )
            .unwrap();
        }
        fn notice(&self, running: &str) -> Option<Notice> {
            check(&self.config(), &self.exe(running))
        }
    }

    #[test]
    fn the_build_an_update_replaced_points_at_the_new_one_and_the_new_one_does_not() {
        let builds = Builds::new();
        builds.install("a");
        assert_eq!(builds.notice("a"), None, "nothing has been updated yet");
        builds.update("a", "b");
        assert_eq!(
            builds.notice("a"),
            Some(Notice {
                gui: builds.gui("b"),
                build: display_name(&builds.exe("b")),
            })
        );
        assert_eq!(builds.notice("b"), None);
    }

    #[test]
    fn after_two_updates_the_oldest_build_points_at_the_newest_and_the_newest_at_nothing() {
        let builds = Builds::new();
        builds.install("a");
        builds.update("a", "b");
        builds.update("b", "c");
        for old in ["a", "b"] {
            assert_eq!(builds.notice(old).unwrap().gui, builds.gui("c"), "{old}");
        }
        assert_eq!(builds.notice("c"), None);
    }

    #[test]
    fn the_first_build_still_finds_the_newest_after_more_updates_than_a_record_names() {
        let builds = Builds::new();
        let names: Vec<String> = (0..=3 * FROM_KEPT).map(|n| format!("b{n}")).collect();
        builds.install(&names[0]);
        for pair in names.windows(2) {
            builds.update(&pair[0], &pair[1]);
        }
        let newest = names.last().unwrap();
        assert_eq!(
            builds.notice("b0").map(|notice| notice.gui),
            Some(builds.gui(newest)),
            "the build the chain started from"
        );
        assert_eq!(builds.notice(newest), None, "the newest build itself");
        let recent = &names[names.len() - 2];
        assert_eq!(
            builds.notice(recent).map(|notice| notice.gui),
            Some(builds.gui(newest))
        );
    }

    #[test]
    fn a_build_from_another_chain_or_without_a_newer_gui_is_left_alone() {
        let builds = Builds::new();
        builds.install("a");
        builds.update("a", "b");
        builds.install("d");
        assert_eq!(builds.notice("d"), None, "not part of the chain");
        builds.update("d", "e");
        assert_eq!(builds.notice("a"), None, "the record is now d's chain");
        assert_eq!(builds.notice("d").unwrap().gui, builds.gui("e"));
        fs::remove_file(builds.gui("e")).unwrap();
        assert_eq!(builds.notice("d"), None, "the newer GUI is gone");
    }

    #[test]
    fn a_broken_record_gives_no_notice() {
        let builds = Builds::new();
        builds.install("a");
        builds.update("a", "b");
        fs::write(record::record_path(&builds.config()), "{").unwrap();
        assert_eq!(builds.notice("a"), None);
    }
}
