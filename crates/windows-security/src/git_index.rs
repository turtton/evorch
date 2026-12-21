//! Closed index-only reports shared by the Core and isolated Git worker.
use std::{ffi::OsString, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Query {
    Names,
    Stages,
    Unmerged,
    Blob(u8),
}

impl Query {
    pub(crate) fn listing(args: &[OsString]) -> io::Result<Self> {
        match args {
            [] => Ok(Self::Names),
            [option] if option == "--stage" || option == "-s" => Ok(Self::Stages),
            [option] if option == "--unmerged" || option == "-u" => Ok(Self::Unmerged),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use git ls-files, git ls-files --stage or git ls-files --unmerged",
            )),
        }
    }

    pub(crate) fn marker(self) -> String {
        match self {
            Self::Names => "--list-files".into(),
            Self::Stages => "--list-stages".into(),
            Self::Unmerged => "--list-unmerged".into(),
            Self::Blob(stage) => format!("--show-index={stage}"),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "--list-files" => Some(Self::Names),
            "--list-stages" => Some(Self::Stages),
            "--list-unmerged" => Some(Self::Unmerged),
            _ => match value.strip_prefix("--show-index=")?.as_bytes() {
                [stage @ b'0'..=b'3'] => Some(Self::Blob(stage - b'0')),
                _ => None,
            },
        }
    }
}
