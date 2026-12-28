//! Starting the executor of an installed bundle and speaking to it.
//!
//! The launcher script runs at the environment's root, sources the activation file and
//! replaces itself with the executor. Its standard error is discarded by providers, so a
//! failure reaches the caller as a `launch_failed` frame, an exit code only when the
//! provider proves one, and the tail of the two logs, which is untrusted.

use std::time::Duration;

use cloud::{
    CloudError, CloudProvider, EnvironmentId, ExecControl, ExecOutcome, ExecSpec, ExecStream,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::install::{ExecutorBundle, run_bounded};
use crate::layout;
use crate::protocol::{
    CoreFrame, ExecFrame, FrameError, FrameReader, RefusedReason, Welcome, decode, encode,
};

const DEFAULT_WELCOME_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a failed launch is given to report its exit.
const EXIT_WAIT: Duration = Duration::from_secs(2);
const LOG_TAIL: usize = 4096;

/// The end of each log given. One below a symlink, or that is not a regular file, is left
/// out: the launcher refuses such a layout, and reading it here must not undo that.
const LOG_TAIL_SCRIPT: &str = r#"for log; do
  path=.
  IFS=/ read -ra parts <<<"$log"
  for part in "${parts[@]}"; do
    path=$path/$part
    [ -h "$path" ] && continue 2
  done
  [ -f "$path" ] && tail -c 2048 -- "$path" 2>/dev/null
done"#;

/// `$1`: bundle id. Exit codes: 94 a directory could not be created, 95 the layout cannot
/// be used, 97 the checkout cannot be entered.
const LAUNCH: &str = r#"__evorch_bid=$1
__evorch_fail() { builtin printf '{"t":"launch_failed","code":%d}\n' "$1"; builtin exit "$1"; }
__evorch_root=$(builtin pwd -P) || __evorch_fail 95
__evorch_layout() {
  local p
  for p in project .evorch .evorch/bin ".evorch/bin/$__evorch_bid" ".evorch/bin/$__evorch_bid/evorch-tool-executor"; do
    [ -h "$__evorch_root/$p" ] && return 1
  done
  [ -d "$__evorch_root/project" ]
}
__evorch_layout || __evorch_fail 95
for __evorch_dir in tmp log output; do
  [ -h "$__evorch_root/.evorch/$__evorch_dir" ] && __evorch_fail 95
  mkdir -p -- "$__evorch_root/.evorch/$__evorch_dir" || __evorch_fail 94
  [ -d "$__evorch_root/.evorch/$__evorch_dir" ] || __evorch_fail 95
done
__evorch_log=$__evorch_root/.evorch/log/activation.log
__evorch_script=$__evorch_root/.evorch/activation.sh
if [ -h "$__evorch_log" ] || [ -h "$__evorch_script" ] || [ -h "$__evorch_root/.evorch/log/executor.log" ]; then __evorch_fail 95; fi
# $1: the activation status.
__evorch_start() {
  CDPATH=
  __evorch_layout || __evorch_fail 95
  builtin cd -P -- "$__evorch_root/project" || __evorch_fail 97
  builtin export TMPDIR="$__evorch_root/.evorch/tmp"
  builtin export EVORCH_OUTPUT_DIR="$__evorch_root/.evorch/output"
  builtin export EVORCH_PROCESS_GUARD_BUNDLE="$__evorch_root/.evorch/bin/$__evorch_bid/guard-bundle.json"
  builtin exec "$__evorch_root/.evorch/bin/$__evorch_bid/evorch-tool-executor" --root "$__evorch_root" --bid "$__evorch_bid" --activation "$1"
}
# The activation ended the shell. If it had turned errexit on and a command failed, that is
# a failed activation and the launch goes on; an explicit exit ends the launch. The check of
# stdout keeps the protocol out of the log, should the redirection still be in place.
__evorch_ended() {
  __evorch_code=$?
  builtin trap - EXIT ERR
  builtin set +eEu +o pipefail
  builtin printf "activation exit %s\n" "$__evorch_code" >> "$__evorch_log"
  if [ -n "$__evorch_errexit" ] && ! [ /dev/stdout -ef "$__evorch_log" ]; then __evorch_start "nonzero:$__evorch_code"; fi
  builtin exit "$__evorch_code"
}
CDPATH=
builtin cd -P -- "$__evorch_root/project" || __evorch_fail 97
__evorch_status=absent:0
if [ -f "$__evorch_script" ]; then
  : > "$__evorch_log" || __evorch_fail 94
  # Only a failed command marks this, and only under errexit; exit does not.
  __evorch_errexit=
  builtin set -E
  builtin trap '[[ $- != *e* ]] || __evorch_errexit=1' ERR
  builtin trap __evorch_ended EXIT
  builtin source "$__evorch_script" </dev/null >>"$__evorch_log" 2>&1
  __evorch_code=$?
  builtin trap - EXIT ERR
  builtin set +eEu +o pipefail
  if [ "$__evorch_code" -eq 0 ]; then __evorch_status=ok:0; else __evorch_status=nonzero:$__evorch_code; fi
fi
__evorch_start "$__evorch_status""#;

#[derive(Debug, Clone, Copy)]
pub struct ConnectOptions {
    /// From the start of the launcher to the welcome, activation included.
    pub welcome_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            welcome_timeout: DEFAULT_WELCOME_TIMEOUT,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("an exec failed")]
    Exec(#[source] CloudError),
    /// No welcome arrived. `exit` is set only when the provider proves it. See also
    /// `.evorch/log/activation.log` and `.evorch/log/executor.log`.
    #[error(
        "the executor did not start (launcher code {launch_failed:?}, exit {exit:?}); see .evorch/log/activation.log and .evorch/log/executor.log"
    )]
    Launch {
        launch_failed: Option<u8>,
        exit: Option<u8>,
        /// Untrusted.
        log_tail: String,
    },
    #[error("the executor refused the connection: {reason:?}: {detail}")]
    Refused {
        reason: RefusedReason,
        detail: String,
    },
    #[error("the executor broke the protocol; see .evorch/log/executor.log")]
    Protocol,
}

pub type Stdin = Box<dyn AsyncWrite + Send + Unpin>;
pub type Frames = FrameReader<BufReader<Box<dyn AsyncRead + Send + Unpin>>>;

/// A welcomed executor. A connection that returned an error is dead.
pub struct Connection {
    welcome: Welcome,
    stdin: Stdin,
    frames: Frames,
    control: Box<dyn ExecControl>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("welcome", &self.welcome)
            .finish_non_exhaustive()
    }
}

async fn write(stdin: &mut Stdin, frame: &CoreFrame) -> Result<(), FrameError> {
    let line = encode(frame)?;
    stdin.write_all(&line).await?;
    stdin.flush().await?;
    Ok(())
}

/// The next frame; `None` when the stream ended. Cancel-safe.
async fn read(frames: &mut Frames) -> Result<Option<ExecFrame>, FrameError> {
    match frames.line().await? {
        Some(line) => decode(&line).map(Some),
        None => Ok(None),
    }
}

impl Connection {
    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// # Errors
    /// The frame is over its limit or could not be written.
    pub async fn send(&mut self, frame: &CoreFrame) -> Result<(), FrameError> {
        write(&mut self.stdin, frame).await
    }

    /// The next frame. Cancel-safe.
    ///
    /// # Errors
    /// The stream ended or broke the protocol.
    pub async fn recv(&mut self) -> Result<ExecFrame, FrameError> {
        read(&mut self.frames)
            .await?
            .ok_or(FrameError::Unterminated)
    }

    /// The streams and the control of the exec. Frames not yet read stay in the reader.
    #[must_use]
    pub fn into_parts(self) -> (Stdin, Frames, Box<dyn ExecControl>) {
        (self.stdin, self.frames, self.control)
    }
}

async fn log_tail(provider: &dyn CloudProvider, env: &EnvironmentId) -> String {
    let argv = [
        "bash",
        "--noprofile",
        "--norc",
        "-c",
        LOG_TAIL_SCRIPT,
        "evorch-log-tail",
        layout::ACTIVATION_LOG,
        layout::EXECUTOR_LOG,
    ];
    let Ok(spec) = ExecSpec::new(argv) else {
        return String::new();
    };
    // Room for the headers `tail` puts between two files.
    match run_bounded(provider, env, &spec, 2 * LOG_TAIL).await {
        Ok((_, output)) => {
            let mut text = String::from_utf8_lossy(&output).into_owned();
            let start = text.len().saturating_sub(LOG_TAIL);
            text.drain(..text.ceil_char_boundary(start));
            text
        }
        Err(_) => String::new(),
    }
}

/// Starts the executor of an installed `bundle` and takes its welcome, which also makes it
/// the only executor that may start calls.
///
/// # Errors
/// See [`ConnectError`]. No exec is repeated; a launched executor that gets no hello exits
/// without touching the ledger.
pub async fn connect(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    bundle: &ExecutorBundle,
    options: ConnectOptions,
) -> Result<Connection, ConnectError> {
    let argv = [
        "bash",
        "--noprofile",
        "--norc",
        "-c",
        LAUNCH,
        "evorch-launch",
        bundle.bid(),
    ];
    let spec = ExecSpec::new(argv).map_err(ConnectError::Exec)?;
    let ExecStream {
        mut stdin,
        stdout,
        mut control,
    } = provider
        .exec(env, &spec)
        .await
        .map_err(ConnectError::Exec)?;
    let mut frames = FrameReader::new(BufReader::new(stdout));
    let answered = tokio::time::timeout(options.welcome_timeout, async {
        // A launcher that already failed closed its input; its answer says why.
        let _ = write(&mut stdin, &CoreFrame::hello()).await;
        read(&mut frames).await
    })
    .await;
    let launch_failed = match answered {
        Ok(Ok(Some(ExecFrame::Welcome(welcome)))) => {
            return Ok(Connection {
                welcome: *welcome,
                stdin,
                frames,
                control,
            });
        }
        Ok(Ok(Some(ExecFrame::Refused { reason, detail, .. }))) => {
            return Err(ConnectError::Refused { reason, detail });
        }
        Ok(Ok(Some(ExecFrame::LaunchFailed { code }))) => Some(code),
        Ok(Ok(Some(_))) | Ok(Err(FrameError::Invalid(_) | FrameError::TooLong)) => {
            return Err(ConnectError::Protocol);
        }
        Ok(Ok(None) | Err(_)) | Err(_) => None,
    };
    drop(stdin);
    let exit = match tokio::time::timeout(EXIT_WAIT, control.wait()).await {
        Ok(Ok(ExecOutcome::Exited(code))) => Some(code),
        _ => None,
    };
    Err(ConnectError::Launch {
        launch_failed,
        exit,
        log_tail: log_tail(provider, env).await,
    })
}
