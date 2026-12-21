//! Exact, standalone HEAD queries shared by the launcher and Git worker.
pub(crate) const SHOW: &str = "--show-head-blob";

/// Exact components only, including for a worker invoked without a launcher.
/// The operand identifies a tree entry, never a Windows path to open.
pub(crate) fn check_blob_path(path: &str) -> std::io::Result<()> {
    for part in path.split('/') {
        crate::relative::check_long_name(part)?;
        if part.eq_ignore_ascii_case(".git") {
            return Err(crate::denied());
        }
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Query {
    Commit,
    Branch,
    Blob(String),
}

impl Query {
    pub(crate) fn marker(&self) -> &'static str {
        match self {
            Self::Commit => "rev-parse HEAD",
            Self::Branch => "branch --show-current",
            Self::Blob(_) => SHOW,
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [Self::Commit, Self::Branch].into_iter().find(|query| {
            text.split([' ', '\t'])
                .filter(|s| !s.is_empty())
                .eq(query.marker().split(' '))
        })
    }
}
