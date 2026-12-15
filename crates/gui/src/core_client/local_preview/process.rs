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

use super::{
    Error,
    interrupt::{Interrupt, Registration},
    profile::Profile,
};

const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
const EOF_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) enum Launcher {
    #[default]
    Installed,
    /// A sealed bundle and renderer named by a composition root (end-to-end tests).
    /// A product window uses `Installed` only.
    Injected {
        runtime: GuardRuntime,
        executable: PathBuf,
    },
    #[cfg(test)]
    Peer(Box<Peer>),
    /// [`Self::Peer`] whose requests give up after `grace` beyond their own timeout.
    #[cfg(test)]
    PeerGrace(Box<Peer>, Duration),
}

#[cfg(test)]
type Peer = dyn Fn(
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) -> std::thread::JoinHandle<()>
    + Send;

impl Launcher {
    pub fn start(
        &self,
        config_dir: &Path,
        config: ClientConfig,
        interrupt: &Arc<Interrupt>,
    ) -> Result<Generation, Error> {
        #[cfg(test)]
        if let Some((serve, grace)) = match self {
            Self::Peer(serve) => Some((serve, Duration::MAX / 2)),
            Self::PeerGrace(serve, grace) => Some((serve, *grace)),
            _ => None,
        } {
            use std::os::unix::net::UnixStream;
            // Tests intentionally withhold replies. Only the stop event, not
            // the normal Hello/reply timeout, should unblock the worker.
            let config = ClientConfig {
                hello_timeout: Duration::MAX,
                reply_grace: grace,
                ..config
            };
            let (control, peer_control) = UnixStream::pair().map_err(Error::start)?;
            let (frames, peer_frames) = UnixStream::pair().map_err(Error::start)?;
            let registration = interrupt.register(&control)?;
            return Generation {
                child: Child::Peer(serve(peer_control, peer_frames)),
                client: None,
                registration,
            }
            .connect(control, frames, config);
        }
        let (runtime, executable) = self.resolve()?;
        let mut profile = Profile::create(config_dir).map_err(Error::start)?;
        let channels = stdio_channels().map_err(Error::start)?;
        let registration = interrupt.register(&channels.control)?;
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
                return Err(Error::start(format!(
                    "the renderer {} could not be started: {error}",
                    executable.display()
                )));
            }
        };
        Generation {
            child: Child::Guarded { child, profile },
            client: None,
            registration,
        }
        .connect(channels.control, channels.frames, config)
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
                        GuardRuntime::bind_installed("gui").map_err(|e| {
                            format!("the guard bundle of this program could not be used: {e}")
                                .into()
                        })
                    })
                    .clone()
                    .map_err(Error::Start)?;
                Ok((runtime, executable))
            }
            Self::Injected {
                runtime,
                executable,
            } => Ok((runtime.clone(), executable.clone())),
            #[cfg(test)]
            Self::Peer(_) | Self::PeerGrace(..) => {
                unreachable!("test peer supplies its own channels")
            }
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
        argv: vec![
            bytes(executable),
            bytes("--cache-dir"),
            bytes(profile),
            bytes("--forward-copies"),
        ],
        env,
        cwd: bytes(profile),
    }
}

pub(super) struct Generation {
    child: Child,
    client: Option<RendererClient>,
    registration: Registration,
}

enum Child {
    Guarded {
        child: GuardChild,
        profile: Profile,
    },
    #[cfg(test)]
    Peer(std::thread::JoinHandle<()>),
}

impl Generation {
    fn connect(
        mut self,
        control: std::os::unix::net::UnixStream,
        frames: std::os::unix::net::UnixStream,
        config: ClientConfig,
    ) -> Result<Self, Error> {
        match RendererClient::connect(control, frames, config) {
            Ok((client, _)) => self.client = Some(client),
            Err(error) => {
                self.stop()?;
                return Err(Error::start(error));
            }
        }
        match &self.child {
            Child::Guarded { profile, .. } => {
                if let Err(error) = profile.confirm() {
                    self.stop()?;
                    return Err(Error::start(error));
                }
            }
            #[cfg(test)]
            Child::Peer(_) => {}
        }
        Ok(self)
    }

    pub fn client(&self) -> &RendererClient {
        self.client.as_ref().expect("connected generation")
    }

    #[cfg(test)]
    pub fn target(&self) -> i32 {
        match &self.child {
            Child::Guarded { child, .. } => child.target_id() as i32,
            Child::Peer(_) => panic!("in-process peer has no target PID"),
        }
    }

    pub fn stop(mut self) -> Result<Stopped, Error> {
        let ipc = self.client.take().map(|client| {
            let reason = client.shutdown(SHUTDOWN_WAIT);
            client.close(); // also join if the connection had already failed
            reason
        });
        // On a failed client setup the relay's duplicate may be the last
        // control FD. Drop it before waiting for the peer to observe EOF.
        drop(self.registration);
        match self.child {
            Child::Guarded {
                mut child,
                mut profile,
            } => stop_guarded(&mut child, &mut profile, ipc),
            #[cfg(test)]
            Child::Peer(peer) => {
                peer.join().expect("test peer must exit");
                Ok(Stopped {
                    status: ExitStatus::default(),
                    forced: false,
                })
            }
        }
    }
}

fn stop_guarded(
    child: &mut GuardChild,
    profile: &mut Profile,
    ipc: Option<renderer_ipc::CloseReason>,
) -> Result<Stopped, Error> {
    let result = match reap_before(child, Instant::now() + EOF_WAIT) {
        Ok(Some(status)) => Ok(Stopped {
            status,
            forced: false,
        }),
        Ok(None) => child
            .force_kill()
            .and_then(|()| child.wait())
            .map(|status| Stopped {
                status,
                forced: true,
            }),
        Err(error) => Err(error),
    };
    match result {
        Ok(stopped) => {
            profile.safe_to_remove = true;
            tracing::debug!(?ipc, status = %stopped.status, forced = stopped.forced, "GUI preview helper stopped");
            Ok(stopped)
        }
        // GuardChild still requests retirement on Drop. Without final
        // status we neither delete the profile nor launch a replacement.
        Err(error) => Err(Error::CleanupUnconfirmed(error.to_string().into())),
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
