//! What the New project dialog asks of the machine it runs on: the home directory a leading `~`
//! stands for, and the operating system's folder chooser.
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

/// Opens a folder chooser without blocking the caller. `done` is called once, from any thread,
/// with the folder that was chosen, or `None` when the user cancelled or no chooser could open.
pub(super) trait FolderPicker: Send + Sync {
    fn pick(&self, done: Box<dyn FnOnce(Option<PathBuf>) + Send>);
}

/// The desktop chooser used by the New project dialog.
struct DesktopPicker;

impl FolderPicker for DesktopPicker {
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
            picker: Arc::new(DesktopPicker),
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

/// Expand a leading tilde followed by a path separator native to this
/// platform. Leave other input for Core to validate as typed.
pub(super) fn expand_home(path: &str, home: Option<&Path>) -> String {
    let (Some(home), Some(suffix)) = (home, path.strip_prefix('~')) else {
        return path.to_owned();
    };
    if !suffix.is_empty() && !suffix.starts_with(std::path::is_separator) {
        return path.to_owned();
    }
    let rest = suffix.trim_start_matches(std::path::is_separator);
    if rest.is_empty() {
        return home.to_string_lossy().into_owned();
    }
    #[cfg(windows)]
    let rest = {
        // A drive prefix would discard the selected home on join.
        if matches!(
            Path::new(rest).components().next(),
            Some(std::path::Component::Prefix(_))
        ) {
            return path.to_owned();
        }
        rest.replace('/', std::path::MAIN_SEPARATOR_STR)
    };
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
        let home = Path::new(if cfg!(windows) {
            r"C:\Users\利用者"
        } else {
            "/home/u"
        });
        assert_eq!(expand_home("~", Some(home)), home.to_string_lossy());
        assert_eq!(
            expand_home("~/src/app", Some(home)),
            home.join("src").join("app").to_string_lossy()
        );
        assert_eq!(
            expand_home("~//app", Some(home)),
            home.join("app").to_string_lossy()
        );
        #[cfg(windows)]
        {
            assert_eq!(
                expand_home(r"~\資料\app", Some(home)),
                r"C:\Users\利用者\資料\app"
            );
            assert_eq!(expand_home(r"~/D:\other", Some(home)), r"~/D:\other");
            assert_eq!(expand_home(r"~\D:other", Some(home)), r"~\D:other");
        }
        #[cfg(not(windows))]
        assert_eq!(expand_home(r"~\other", Some(home)), r"~\other");
        assert_eq!(expand_home("~other/app", Some(home)), "~other/app");
        assert_eq!(expand_home("/work/~/app", Some(home)), "/work/~/app");
        assert_eq!(expand_home("relative", Some(home)), "relative");
        assert_eq!(expand_home("~/src", None), "~/src");
    }
}
