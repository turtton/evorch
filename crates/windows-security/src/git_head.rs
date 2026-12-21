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
    Log(History),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct History {
    pub(crate) count: u8,
    pub(crate) first_parent: bool,
    pub(crate) format: Format,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Format {
    Id,
    Subject,
    Message,
    Oneline,
    Short,
}

impl Format {
    const ALL: [Self; 5] = [
        Self::Id,
        Self::Subject,
        Self::Message,
        Self::Oneline,
        Self::Short,
    ];
    fn flag(self) -> &'static str {
        match self {
            Self::Id => "--format=%H",
            Self::Subject => "--format=%s",
            Self::Message => "--format=%B",
            Self::Oneline => "--format=oneline",
            Self::Short => "--oneline",
        }
    }
}

impl History {
    fn parse<'a>(mut words: impl Iterator<Item = &'a str>) -> Option<Self> {
        let mut count = None;
        let mut first_parent = false;
        let mut format = None;
        while let Some(word) = words.next() {
            if word == "--first-parent" && !first_parent {
                first_parent = true;
            } else if let Some(style) = Format::ALL.into_iter().find(|f| f.flag() == word) {
                if format.replace(style).is_some() {
                    return None;
                }
            } else {
                let raw = match word {
                    "-n" => words.next()?,
                    _ => word
                        .strip_prefix("--max-count=")
                        .or_else(|| word.strip_prefix("-n"))
                        .or_else(|| word.strip_prefix('-'))?,
                };
                if count.is_some()
                    || raw.starts_with('0')
                    || !raw.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                count = Some(raw.parse::<u8>().ok().filter(|n| (1..=100).contains(n))?);
            }
        }
        Some(Self {
            count: count?,
            first_parent,
            format: format?,
        })
    }
}

impl Query {
    pub(crate) fn marker(&self) -> String {
        match self {
            Self::Commit => "rev-parse HEAD".into(),
            Self::Branch => "branch --show-current".into(),
            Self::Blob(_) => SHOW.into(),
            Self::Log(history) => format!(
                "log -{} {}{}",
                history.count,
                if history.first_parent {
                    "--first-parent "
                } else {
                    ""
                },
                history.format.flag()
            ),
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut words = text.split([' ', '\t']).filter(|s| !s.is_empty());
        match words.next()? {
            "log" => History::parse(words).map(Self::Log),
            "rev-parse" if words.clone().eq(["HEAD"]) || words.clone().eq(["--verify", "HEAD"]) => {
                Some(Self::Commit)
            }
            "branch" if words.eq(["--show-current"]) => Some(Self::Branch),
            _ => None,
        }
    }
}
