//! What the New project dialog asks of the machine it runs on: the home directory a leading `~`
//! stands for, and the operating system's folder chooser.
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

/// Opens a folder chooser without blocking the caller. `done` is called once, from any thread,
/// with the folder that was chosen, or `None` when the user cancelled or no chooser could open.
pub(super) trait FolderPicker: Send + Sync {
    fn pick(&self, done: Box<dyn FnOnce(Option<PathBuf>) + Send>);
}

/// The chooser of the desktop's xdg-desktop-portal, the one the attachment picker already uses.
struct PortalPicker;

impl FolderPicker for PortalPicker {
    fn pick(&self, done: Box<dyn FnOnce(Option<PathBuf>) + Send>) {
        let spawned = std::thread::Builder::new()
            .name("evorch-folder-picker".into())
            .spawn(move || done(choose_folder()));
        if let Err(error) = spawned {
            tracing::warn!(%error, "the folder picker thread did not start");
        }
    }
}

#[cfg(unix)]
fn choose_folder() -> Option<PathBuf> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .inspect_err(|error| tracing::warn!(%error, "the folder picker runtime did not start"))
        .ok()?;
    runtime.block_on(async {
        let request = ashpd::desktop::file_chooser::OpenFileRequest::default()
            .title("Select folder")
            .directory(true)
            .multiple(false)
            .send()
            .await
            .inspect_err(|error| tracing::warn!(%error, "the folder picker did not open"))
            .ok()?;
        let response = match request.response() {
            Ok(response) => response,
            Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => return None,
            Err(error) => {
                tracing::warn!(%error, "the folder picker failed");
                return None;
            }
        };
        let uri = response.uris().first()?;
        url::Url::parse(uri.as_str()).ok()?.to_file_path().ok()
    })
}

#[cfg(windows)]
fn choose_folder() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Select folder")
        .pick_folder()
}

/// A browser has no portal to ask: the dialog takes the path as typed.
#[cfg(target_arch = "wasm32")]
fn choose_folder() -> Option<PathBuf> {
    None
}

/// The machine facts the dialog reads; replaced in tests.
pub(super) struct Host {
    pub(super) home: Option<PathBuf>,
    pub(super) picker: Arc<dyn FolderPicker>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            home: std::env::home_dir(),
            picker: Arc::new(PortalPicker),
        }
    }
}

/// A chooser that was opened and has not answered yet.
#[derive(Debug, Default)]
pub(super) struct Choosing(Option<mpsc::Receiver<Option<PathBuf>>>);

impl Choosing {
    pub(super) fn is_open(&self) -> bool {
        self.0.is_some()
    }

    /// Opens the chooser of `picker`; `ctx` is asked to repaint when it answers.
    pub(super) fn open(&mut self, picker: &dyn FolderPicker, ctx: &egui::Context) {
        if self.is_open() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        picker.pick(Box::new(move |folder| {
            let _ = sender.send(folder);
            ctx.request_repaint();
        }));
        self.0 = Some(receiver);
    }

    /// The folder the user chose, once the chooser answered with one. A cancelled chooser, and
    /// one that went away without answering, yield nothing.
    pub(super) fn take(&mut self) -> Option<PathBuf> {
        let receiver = self.0.as_ref()?;
        match receiver.try_recv() {
            Ok(folder) => {
                self.0 = None;
                folder
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.0 = None;
                None
            }
        }
    }
}

/// `path` with a leading `~` or `~/` replaced by `home`. Anything else, including `~name` and a
/// `~` without a known home, is left for the core to refuse.
pub(super) fn expand_home(path: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return path.to_owned();
    };
    let rest = if path == "~" {
        ""
    } else if let Some(rest) = path.strip_prefix("~/") {
        rest.trim_start_matches('/')
    } else {
        return path.to_owned();
    };
    if rest.is_empty() {
        return home.to_string_lossy().into_owned();
    }
    home.join(rest).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a known home directory
    // When: a path starts with `~`, `~/`, or only contains a tilde
    // Then: only the first two are expanded
    #[test]
    fn only_a_leading_home_reference_is_expanded() {
        let home = Path::new("/home/u");
        assert_eq!(expand_home("~", Some(home)), "/home/u");
        assert_eq!(expand_home("~/src/app", Some(home)), "/home/u/src/app");
        assert_eq!(expand_home("~//app", Some(home)), "/home/u/app");
        assert_eq!(expand_home("~other/app", Some(home)), "~other/app");
        assert_eq!(expand_home("/work/~/app", Some(home)), "/work/~/app");
        assert_eq!(expand_home("relative", Some(home)), "relative");
        assert_eq!(expand_home("~/src", None), "~/src");
    }
}
