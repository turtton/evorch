//! The exec stream: the data plane of a provider.

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::CloudError;

/// A path below the workspace root the provider chooses. Every component is a plain name, so
/// it is never absolute and never leaves the root by `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelPath(String);

impl RelPath {
    /// # Errors
    /// The path is empty, absolute, holds a NUL byte, or has an empty, `.` or `..` component.
    pub fn new(path: impl Into<String>) -> Result<Self, CloudError> {
        let path = path.into();
        let plain = |part: &str| !matches!(part, "" | "." | "..");
        if path.contains('\0') || !path.split('/').all(plain) {
            return Err(CloudError::InvalidInput {
                what: "relative path",
            });
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A command to run in an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecSpec {
    argv: Vec<String>,
    cwd: Option<RelPath>,
    env: Vec<(String, String)>,
}

impl ExecSpec {
    /// # Errors
    /// `argv` is empty, names no program, or holds a NUL byte.
    pub fn new<S: Into<String>>(argv: impl IntoIterator<Item = S>) -> Result<Self, CloudError> {
        let argv: Vec<String> = argv.into_iter().map(Into::into).collect();
        if argv.first().is_none_or(String::is_empty) || argv.iter().any(|arg| arg.contains('\0')) {
            return Err(CloudError::InvalidInput { what: "argv" });
        }
        Ok(Self {
            argv,
            cwd: None,
            env: Vec::new(),
        })
    }

    #[must_use]
    pub fn current_dir(mut self, cwd: RelPath) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// Adds a variable to the environment of the command.
    ///
    /// # Errors
    /// The name is not `[A-Z_][A-Z0-9_]*`, or the value holds a NUL byte.
    pub fn env(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, CloudError> {
        let (name, value) = (name.into(), value.into());
        let valid = name.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_uppercase() || byte == b'_' || (index > 0 && byte.is_ascii_digit())
        });
        if name.is_empty() || !valid || value.contains('\0') {
            return Err(CloudError::InvalidInput {
                what: "environment variable",
            });
        }
        self.env.push((name, value));
        Ok(self)
    }

    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    #[must_use]
    pub fn cwd(&self) -> Option<&RelPath> {
        self.cwd.as_ref()
    }

    #[must_use]
    pub fn envs(&self) -> &[(String, String)] {
        &self.env
    }
}

/// How an exec ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecOutcome {
    /// The command exited with this code. Returned only when the provider can prove it.
    Exited(u8),
    /// The stream ended without proof of how, or whether, the command ended.
    TransportEnded,
    /// The caller ended the stream with [`ExecControl::kill`].
    Killed,
}

/// Waits for and stops the exec behind an [`ExecStream`]. Dropping it ends the local
/// transfer process; what happens in the environment depends on the provider.
#[async_trait]
pub trait ExecControl: Send {
    /// Waits for the end of the exec. Cancel-safe: a dropped wait loses nothing.
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError>;

    /// Ends the local transfer process.
    ///
    /// # Errors
    /// The process could not be signalled.
    fn kill(&mut self) -> Result<(), CloudError>;
}

/// An open exec: a byte stream in each direction and its control.
pub struct ExecStream {
    /// Input of the command. Dropping it closes the input.
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub control: Box<dyn ExecControl>,
}

impl std::fmt::Debug for ExecStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ExecStream")
    }
}
