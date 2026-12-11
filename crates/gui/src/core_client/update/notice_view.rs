//! Telling a person that a newer build is there, and starting it by hand when they ask.
//!
//! Drawn only; whether to show it comes from [`super::notice::check`], and where it goes (a
//! banner of the main window, one line of the Update tab) is for the caller.
use super::{
    install,
    notice::{self, Notice},
};
use crate::theme::{
    icons,
    tokens::{SP_1, SP_2, palette},
    widgets::{icon_button, soft_frame},
};
use core_launcher::CoreBinary;
use std::{
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeEvent {
    Open,
    Dismiss,
}

const OPEN_BANNER: &str = "Open new build";
const OPEN_LINE: &str = "Open it";
const DISMISS: &str = "Dismiss";

fn message(ui: &mut egui::Ui, notice: &Notice) {
    ui.label(egui::RichText::new(icons::INFO).color(palette().UNREAD_FG));
    ui.label("A newer build from Update is still here:");
    ui.label(egui::RichText::new(&notice.build).monospace());
}

/// The notice on top of the main window. It can be dismissed. `failure` says that opening the
/// build did not work.
pub fn banner(ui: &mut egui::Ui, notice: &Notice, failure: Option<&str>) -> Option<NoticeEvent> {
    let mut event = None;
    soft_frame(palette().UNREAD_SURFACE).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            message(ui, notice);
            ui.add_space(SP_1);
            if ui.button(OPEN_BANNER).clicked() {
                event = Some(NoticeEvent::Open);
            }
            if icon_button(ui, icons::X, DISMISS).clicked() {
                event = Some(NoticeEvent::Dismiss);
            }
            if let Some(failure) = failure {
                ui.label(egui::RichText::new(failure).color(palette().ERROR_FG));
            }
        });
    });
    event
}

/// The same notice as one line of the Update tab. It stays while it applies.
pub fn tab_line(ui: &mut egui::Ui, notice: &Notice) -> bool {
    let mut open = false;
    soft_frame(palette().UNREAD_SURFACE).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            message(ui, notice);
            ui.add_space(SP_2);
            open = ui.button(OPEN_LINE).clicked();
        });
    });
    open
}

/// The notice as the window holds it: what to say, the configuration directory the newer
/// build is started with, and what the person already did with it.
pub struct NoticeState {
    notice: Notice,
    config_dir: PathBuf,
    dismissed: bool,
    failure: Option<&'static str>,
}

impl NoticeState {
    /// The notice for the build that is running, if there is one.
    pub fn load(config_dir: &Path) -> Option<Self> {
        let own = install::own_exe()?;
        notice::check(config_dir, &own).map(|notice| Self {
            notice,
            config_dir: config_dir.to_path_buf(),
            dismissed: false,
            failure: None,
        })
    }

    fn act(&mut self, event: NoticeEvent) {
        match event {
            NoticeEvent::Dismiss => self.dismissed = true,
            NoticeEvent::Open => match open(&self.notice, &self.config_dir) {
                Ok(()) => {
                    self.failure = None;
                    self.dismissed = true;
                }
                Err(error) => {
                    tracing::warn!(%error, gui = %self.notice.gui.display(), "the newer build did not start");
                    self.failure = Some("The new build could not be started.");
                }
            },
        }
    }

    /// The banner on top of the window, until it is dismissed or the build is opened.
    pub fn show_banner(&mut self, ui: &mut egui::Ui) {
        if self.dismissed {
            return;
        }
        let mut event = None;
        egui::Panel::top("update-notice")
            .resizable(false)
            .frame(egui::Frame::NONE.inner_margin(egui::vec2(6.0, 3.0)))
            .show(ui, |ui| event = banner(ui, &self.notice, self.failure));
        if let Some(event) = event {
            self.act(event);
        }
    }

    /// The line of the Update tab, which stays.
    pub fn show_line(&mut self, ui: &mut egui::Ui) {
        if tab_line(ui, &self.notice) {
            self.act(NoticeEvent::Open);
        }
        if let Some(failure) = self.failure {
            ui.label(egui::RichText::new(failure).color(palette().ERROR_FG));
        }
    }
}

/// Starts the newer build, which opens its own window and finds its own core. It is started
/// as any build is by hand: on its own, not tied to this one, with the same configuration
/// directory and without the settings this build's launcher gave itself.
///
/// The GUI is checked the way a core is before it is started: a regular executable nobody
/// else can write, under directories nobody else can write.
pub fn spawn_gui(notice: &Notice, config_dir: &Path) -> io::Result<Child> {
    CoreBinary::explicit(&notice.gui)?;
    let mut command = Command::new(&notice.gui);
    command
        .arg("--config-dir")
        .arg(config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    #[cfg(target_os = "linux")]
    core_launcher::successor::EnvPolicy::current().apply(&mut command);
    command.spawn()
}

/// [`spawn_gui`], leaving the new GUI running and collecting its exit status in the
/// background.
pub fn open(notice: &Notice, config_dir: &Path) -> io::Result<()> {
    let mut child = spawn_gui(notice, config_dir)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use std::{cell::Cell, os::unix::fs::PermissionsExt, path::PathBuf, rc::Rc};

    fn notice() -> Notice {
        Notice {
            gui: PathBuf::from("/nix/store/h-evorch-gui-cef-0.13.0/bin/evorch-gui-cef"),
            build: "evorch-gui-cef-0.13.0".into(),
        }
    }

    #[test]
    fn the_banner_names_the_build_and_offers_to_open_it_or_to_go_away() {
        let event = Rc::new(Cell::new(None));
        let seen = event.clone();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                if let Some(clicked) = banner(ui, &notice(), None) {
                    seen.set(Some(clicked));
                }
            });
        harness.run();
        harness.get_by_label("evorch-gui-cef-0.13.0");
        harness.get_by_label("A newer build from Update is still here:");
        harness.get_by_label(DISMISS).click();
        harness.run();
        assert_eq!(event.take(), Some(NoticeEvent::Dismiss));
        harness.get_by_label(OPEN_BANNER).click();
        harness.run();
        assert_eq!(event.take(), Some(NoticeEvent::Open));
    }

    #[test]
    fn the_update_tab_line_opens_the_build_and_cannot_be_dismissed() {
        let opened = Rc::new(Cell::new(false));
        let seen = opened.clone();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                if tab_line(ui, &notice()) {
                    seen.set(true);
                }
            });
        harness.run();
        assert!(harness.query_by_label(DISMISS).is_none());
        harness.get_by_label(OPEN_LINE).click();
        harness.run();
        assert!(opened.get());
    }

    fn script(dir: &Path, body: &str, mode: u32) -> Notice {
        let gui = dir.join("evorch-gui-cef");
        std::fs::write(&gui, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(mode)).unwrap();
        Notice {
            gui,
            build: "x".into(),
        }
    }

    #[test]
    fn the_newer_build_is_started_on_its_own_with_the_configuration_directory() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("args");
        let notice = script(
            dir.path(),
            &format!("echo \"$@\" > {}", out.display()),
            0o700,
        );
        let config = dir.path().join("config");
        let mut child = spawn_gui(&notice, &config).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!("--config-dir {}\n", config.display())
        );
    }

    #[test]
    fn a_gui_others_could_have_replaced_is_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let writable = script(dir.path(), "exit 0", 0o777);
        assert!(spawn_gui(&writable, dir.path()).is_err());
        let missing = Notice {
            gui: dir.path().join("gone"),
            build: "x".into(),
        };
        assert!(spawn_gui(&missing, dir.path()).is_err());
    }

    #[test]
    fn opening_hides_the_banner_and_a_build_that_does_not_start_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = NoticeState {
            notice: script(dir.path(), "exit 0", 0o777),
            config_dir: dir.path().to_path_buf(),
            dismissed: false,
            failure: None,
        };
        state.act(NoticeEvent::Open);
        assert!(!state.dismissed, "still there to try again");
        assert!(state.failure.is_some());
        state.notice = script(dir.path(), "exit 0", 0o700);
        state.act(NoticeEvent::Open);
        assert!(state.dismissed && state.failure.is_none());
    }
}
