//! Exact, standalone HEAD queries shared by the launcher and Git worker.
const SHOW: &str = "--show-head-blob";

/// A fixed number of first-parent edges. Neither the shell nor the worker
/// accepts user-supplied ref names or arbitrary revision expressions.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct Revision(u8);

impl Revision {
    pub(crate) const HEAD: Self = Self(0);
    pub(crate) const MAX_DEPTH: u8 = 100;

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::from_suffix(name.strip_prefix("HEAD")?)
    }

    fn from_suffix(suffix: &str) -> Option<Self> {
        if suffix.is_empty() {
            return Some(Self::HEAD);
        }
        let digits = suffix.strip_prefix('~')?;
        if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits
            .parse()
            .ok()
            .filter(|n| (1..=Self::MAX_DEPTH).contains(n))
            .map(Self)
    }

    fn suffix(self) -> String {
        if self == Self::HEAD {
            String::new()
        } else {
            format!("~{}", self.0)
        }
    }

    pub(crate) fn blob_marker(self) -> String {
        format!("{SHOW}{}", self.suffix())
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_blob_marker(marker: &str) -> Option<Self> {
        Self::from_suffix(marker.strip_prefix(SHOW)?)
    }

    pub(crate) fn depth(self) -> u8 {
        self.0
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HEAD{}", self.suffix())
    }
}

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
    Commit { revision: Revision, short: bool },
    Branch,
    Blob(Revision, String),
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
            Self::Commit { revision, short } => {
                let flag = if *short { "--short " } else { "" };
                format!("rev-parse {flag}{revision}")
            }
            Self::Branch => "branch --show-current".into(),
            Self::Blob(revision, _) => revision.blob_marker(),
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
            "rev-parse" => {
                let (short, name) = match words.next()? {
                    "--verify" => (false, words.next()?),
                    "--short" => (true, words.next()?),
                    name => (false, name),
                };
                let revision = Revision::parse(name)?;
                words
                    .next()
                    .is_none()
                    .then_some(Self::Commit { revision, short })
            }
            "branch" if words.eq(["--show-current"]) => Some(Self::Branch),
            _ => None,
        }
    }
}

#[cfg(all(test, feature = "diff-worker"))]
#[test]
fn revision_markers_use_the_same_bounded_canonical_numbers_as_the_launcher() {
    for depth in 0..=100 {
        let revision = Revision(depth);
        let marker = revision.blob_marker();
        assert_eq!(Revision::from_blob_marker(&marker), Some(revision));
        for short in [false, true] {
            let query = Query::Commit { revision, short };
            assert_eq!(Query::parse(&query.marker()), Some(query));
        }
    }
    for suffix in [
        "~", "~0", "~01", "~+1", "~~1", "~1~2", "~101", "~1000", "^2", "~1:file",
    ] {
        assert!(Revision::from_blob_marker(&format!("{SHOW}{suffix}")).is_none());
    }
}
