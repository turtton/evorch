//! Exact, standalone HEAD queries shared by the launcher and Git worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Query {
    Commit,
    Branch,
}

impl Query {
    pub(crate) fn marker(self) -> &'static str {
        match self {
            Self::Commit => "rev-parse HEAD",
            Self::Branch => "branch --show-current",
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
