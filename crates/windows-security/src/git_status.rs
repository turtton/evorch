//! The complete set of status options understood on both sides of the
//! process boundary. Only canonical spellings are sent to the worker.
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Options {
    pub short: bool,
    pub untracked: Untracked,
    pub no_renames: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Untracked {
    Normal,
    All,
    No,
}

impl Options {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut tokens = text.split([' ', '\t']).filter(|word| !word.is_empty());
        if tokens.next()? != "status" {
            return None;
        }
        let mut short = None;
        let mut untracked = None;
        let mut no_renames = false;
        for word in tokens {
            match word {
                "--short" | "-s" if short.is_none() => short = Some(true),
                "--porcelain" | "--porcelain=v1" if short.is_none() => short = Some(false),
                "--no-renames" if !no_renames => no_renames = true,
                _ if untracked.is_none() => {
                    untracked = Some(match word {
                        "-u" | "-uall" | "--untracked-files" | "--untracked-files=all" => {
                            Untracked::All
                        }
                        "-unormal" | "--untracked-files=normal" => Untracked::Normal,
                        "-uno" | "--untracked-files=no" => Untracked::No,
                        _ => return None,
                    });
                }
                _ => return None,
            }
        }
        Some(Self {
            short: short?,
            untracked: untracked.unwrap_or(Untracked::Normal),
            no_renames,
        })
    }
}

impl fmt::Display for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let style = if self.short {
            "--short"
        } else {
            "--porcelain=v1"
        };
        let mode = match self.untracked {
            Untracked::Normal => "normal",
            Untracked::All => "all",
            Untracked::No => "no",
        };
        let rename = if self.no_renames { " --no-renames" } else { "" };
        write!(f, "status {style} --untracked-files={mode}{rename}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_status_only_encodes_known_nonconflicting_options() {
        for cmd in [
            "status -s",
            "status --short -u",
            "status --porcelain=v1 -uno",
            "status --no-renames -uall --porcelain",
        ] {
            let options = Options::parse(cmd).unwrap();
            assert_eq!(Options::parse(&options.to_string()), Some(options));
        }
        for cmd in [
            "status",
            "status -s -s",
            "status -s --porcelain",
            "status -s -u -uno",
            "status -s --no-renames --no-renames",
            "status -s --branch",
            "status -s -z",
            "status --short -- ../file",
            "status --porcelain=v2",
            "status -s && echo",
            "status -s -uignored",
        ] {
            assert_eq!(Options::parse(cmd), None, "{cmd}");
        }
    }
}
