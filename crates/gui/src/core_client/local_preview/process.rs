use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use process_guard::{GuardChild, GuardRuntime, LaunchCleanupUnconfirmed, LaunchSpec};
use renderer_ipc::{ClientConfig, RendererClient, stdio_channels};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::{Error, profile::Profile};

const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
const EOF_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) enum Launcher {
    #[default]
    Installed,
    #[cfg(test)]
    Injected {
        runtime: GuardRuntime,
        executable: PathBuf,
    },
}

impl Launcher {
    pub fn start(&self, config_dir: &Path, config: ClientConfig) -> Result<Generation, Error> {
        let (runtime, executable) = self.resolve()?;
        let mut profile = Profile::create(config_dir).map_err(Error::start)?;
        let channels = stdio_channels().map_err(Error::start)?;
        profile.safe_to_remove = false;
        let child = match runtime.spawn(
            &launch_spec(&executable, &profile.path),
            [channels.helper_stdin, channels.helper_stdout, Stdio::null()],
        ) {
            Ok(child) => child,
            Err(error) => {
                if error
                    .get_ref()
                    .is_some_and(|e| e.is::<LaunchCleanupUnconfirmed>())
                {
                    return Err(Error::CleanupUnconfirmed(error.to_string().into()));
                }
                profile.safe_to_remove = true;
                return Err(Error::start(error));
            }
        };
        let mut generation = Generation {
            child,
            profile,
            client: None,
        };
        match RendererClient::connect(channels.control, channels.frames, config) {
            Ok((client, _)) => generation.client = Some(client),
            Err(error) => {
                generation.stop()?;
                return Err(Error::start(error));
            }
        }
        if let Err(error) = generation.profile.confirm() {
            generation.stop()?;
            return Err(Error::start(error));
        }
        Ok(generation)
    }

    fn resolve(&self) -> Result<(GuardRuntime, PathBuf), Error> {
        match self {
            Self::Installed => {
                let executable = match std::env::var_os("EVORCH_RENDERER_EXEC") {
                    Some(path) => PathBuf::from(path),
                    None => std::env::current_exe()
                        .map_err(Error::start)?
                        .with_file_name("evorch-renderer"),
                };
                if !executable.is_absolute() {
                    return Err(Error::start(
                        "EVORCH_RENDERER_EXEC must be an absolute path",
                    ));
                }
                // bind_installed is process-wide, not one hash/measurement
                // per owner or helper generation. Never try for_library here.
                static RUNTIME: OnceLock<Result<GuardRuntime, Arc<str>>> = OnceLock::new();
                let runtime = RUNTIME
                    .get_or_init(|| {
                        GuardRuntime::bind_installed("gui").map_err(|e| e.to_string().into())
                    })
                    .clone()
                    .map_err(Error::Start)?;
                Ok((runtime, executable))
            }
            #[cfg(test)]
            Self::Injected {
                runtime,
                executable,
            } => Ok((runtime.clone(), executable.clone())),
        }
    }
}

fn launch_spec(executable: &Path, profile: &Path) -> LaunchSpec {
    fn bytes(value: impl AsRef<OsStr>) -> Vec<u8> {
        value.as_ref().as_bytes().to_vec()
    }
    let mut env = vec![
        (bytes("HOME"), bytes(profile)),
        // Chromium's singleton socket needs a short pathname even when the
        // private profile lives under a long configuration directory.
        (bytes("TMPDIR"), bytes("/proc/self/cwd")),
        (
            bytes("EVORCH_CEF_HELPER"),
            bytes(executable.with_file_name("evorch-cef-helper")),
        ),
    ];
    if let Some(value) = std::env::var_os("LD_LIBRARY_PATH") {
        env.push((bytes("LD_LIBRARY_PATH"), bytes(value)));
    }
    LaunchSpec {
        argv: vec![bytes(executable), bytes("--cache-dir"), bytes(profile)],
        env,
        cwd: bytes(profile),
    }
}

pub(super) struct Generation {
    child: GuardChild,
    profile: Profile,
    client: Option<RendererClient>,
}

impl Generation {
    pub fn client(&self) -> &RendererClient {
        self.client.as_ref().expect("connected generation")
    }

    #[cfg(test)]
    pub fn target(&self) -> i32 {
        self.child.target_id() as i32
    }

    pub fn stop(mut self) -> Result<Stopped, Error> {
        let ipc = self.client.take().map(|client| {
            let reason = client.shutdown(SHUTDOWN_WAIT);
            client.close(); // also join if the connection had already failed
            reason
        });
        let result = match reap_before(&mut self.child, Instant::now() + EOF_WAIT) {
            Ok(Some(status)) => Ok(Stopped {
                status,
                forced: false,
            }),
            Ok(None) => self
                .child
                .force_kill()
                .and_then(|()| self.child.wait())
                .map(|status| Stopped {
                    status,
                    forced: true,
                }),
            Err(error) => Err(error),
        };
        match result {
            Ok(stopped) => {
                self.profile.safe_to_remove = true;
                tracing::debug!(?ipc, status = %stopped.status, forced = stopped.forced, "GUI preview helper stopped");
                Ok(stopped)
            }
            // GuardChild still requests retirement on Drop. Without final
            // status we neither delete the profile nor launch a replacement.
            Err(error) => Err(Error::CleanupUnconfirmed(error.to_string().into())),
        }
    }
}

#[derive(Debug)]
pub(super) struct Stopped {
    pub status: ExitStatus,
    pub forced: bool,
}

fn reap_before(child: &mut GuardChild, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    child.request_wait()?;
    let monitor = child.monitor()?;
    loop {
        if let Some(status) = child.poll_status()? {
            return Ok(Some(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        let mut fds = [
            PollFd::new(child.control(), PollFlags::IN),
            PollFd::new(&monitor, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}
