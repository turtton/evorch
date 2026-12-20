//! Import only the built-in representations that affect worktree content
//! and pathname quoting. Never pass repository-provided strings to Git.
use std::io;

#[derive(Debug, PartialEq)]
pub(super) struct Settings {
    pub autocrlf: &'static str,
    pub eol: &'static str,
    pub quote_path: &'static str,
    pub ignore_case: &'static str,
}

impl Default for Settings {
    fn default() -> Self {
        // Git for Windows installer defaults for a local NTFS worktree.
        Self {
            autocrlf: "true",
            eol: "native",
            quote_path: "true",
            ignore_case: "true",
        }
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "unsupported settings in the local Git configuration",
    )
}

fn boolean(value: &str) -> io::Result<&'static str> {
    match value {
        "true" | "on" | "yes" | "1" => Ok("true"),
        "false" | "off" | "no" | "0" | "" => Ok("false"),
        _ => Err(unsupported()),
    }
}

impl Settings {
    /// Only accept the simple config subset whose section boundaries
    /// we understand. Includes, line continuations and external content
    /// filters could give the same staged bytes a different meaning.
    pub(super) fn parse(input: &[u8]) -> io::Result<Self> {
        let mut settings = Self::default();
        let mut core = false;
        let text = std::str::from_utf8(input).map_err(|_| unsupported())?;
        for raw in text.trim_start_matches('\u{feff}').lines() {
            let line = raw.trim().to_ascii_lowercase();
            if line.starts_with(['#', ';']) || line.is_empty() {
                continue;
            }
            if line.ends_with('\\') || line.contains('\0') {
                return Err(unsupported());
            }
            if let Some(header) = line.strip_prefix('[') {
                let (header, tail) = header.rsplit_once(']').ok_or_else(unsupported)?;
                if !tail.trim().is_empty() && !tail.trim().starts_with(['#', ';']) {
                    return Err(unsupported());
                }
                let section = header.trim().split([' ', '\t', '.']).next().unwrap();
                match section {
                    "extensions" | "filter" | "include" | "includeif" | "" => {
                        return Err(unsupported());
                    }
                    "core" if header.trim() != "core" => return Err(unsupported()),
                    _ => core = section == "core",
                }
                continue;
            }
            if !core {
                continue;
            }
            let (key, value) = line.split_once('=').unwrap_or((&line, "true"));
            let value = value.split(['#', ';']).next().unwrap().trim();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value);
            match key.trim() {
                "autocrlf" if value == "input" => settings.autocrlf = "input",
                "autocrlf" => settings.autocrlf = boolean(value)?,
                "eol" => {
                    settings.eol = match value {
                        "lf" => "lf",
                        "crlf" => "crlf",
                        "native" => "native",
                        _ => return Err(unsupported()),
                    }
                }
                "quotepath" => settings.quote_path = boolean(value)?,
                "ignorecase" => settings.ignore_case = boolean(value)?,
                "repositoryformatversion" if value != "0" => return Err(unsupported()),
                "bare" | "filemode" | "sparsecheckout" if boolean(value)? != "false" => {
                    return Err(unsupported());
                }
                "worktree" | "attributesfile" => return Err(unsupported()),
                _ => (),
            }
        }
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_local_text_and_quoting_choices_without_importing_programs() {
        let settings = Settings::parse(
            b"[CoRE]\r\n autocrlf = no\r\n eol = \"lf\" ; comment\r\n quotePath = false\n ignorecase\n fsmonitor = run-me\n[diff]\nexternal = run-me\n[remote \"origin\"]\nautocrlf = true\n",
        ).unwrap();
        assert_eq!(
            settings,
            Settings {
                autocrlf: "false",
                eol: "lf",
                quote_path: "false",
                ignore_case: "true"
            }
        );
        assert_eq!(
            Settings::parse(b"[core]\nautocrlf = input")
                .unwrap()
                .autocrlf,
            "input"
        );
    }

    #[test]
    fn refuses_unsupported_or_ambiguous_configurations() {
        for bad in [
            "[filter \"x\"]",
            "[filter.x]",
            "[extensions]",
            "[includeIf \"gitdir:/foo\"]",
            "[core]\nworktree=elsewhere",
            "[core]\nrepositoryformatversion=1",
            "[core]\nbare=yes",
            "[core]\nattributesfile = ../.gitattributes",
            "[core]\nautocrlf = tr\\\nue",
            "[core]\nautocrlf = maybe",
            "[core]\neol = lf -c arbitrary",
            "[core]\nsparsecheckout=1",
        ] {
            assert!(Settings::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
