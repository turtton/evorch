//! Import only the built-in representations that affect worktree content
//! and pathname quoting. Never pass repository-provided strings to Git.
use gix_hash::Kind;
use std::io;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Worktree,
    Comparison,
    IndexOnly,
}

#[derive(Debug, PartialEq)]
pub(super) struct Settings {
    pub worktree_config: bool,
    pub sparse_index: bool,
    pub format: Kind,
    pub autocrlf: bool,
    pub quote_path: bool,
    pub ignore_case: bool,
    pub custom_history: bool,
}

impl Default for Settings {
    fn default() -> Self {
        // Git for Windows installer defaults for a local NTFS worktree.
        Self {
            worktree_config: false,
            sparse_index: false,
            format: Kind::Sha1,
            autocrlf: true,
            quote_path: true,
            ignore_case: false,
            custom_history: false,
        }
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "unsupported settings in the local Git configuration",
    )
}

fn boolean(value: &str) -> io::Result<bool> {
    match value {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" | "" => Ok(false),
        _ => Err(unsupported()),
    }
}

impl Settings {
    pub(super) fn quote(&self, path: &str) -> String {
        if self.quote_path {
            gix_quote::ansi_c::quote(path.into()).to_string()
        } else {
            path.to_owned()
        }
    }

    /// Only accept the simple config subset whose section boundaries
    /// we understand. Includes, line continuations and external content
    /// filters could give the same staged bytes a different meaning.
    pub(super) fn parse(input: &[u8], purpose: Purpose) -> io::Result<Self> {
        let status = purpose == Purpose::Comparison;
        let mut settings = Self::default();
        enum Section {
            Core,
            Extensions,
            Other,
        }
        let mut current = Section::Other;
        let mut has_extensions = false;
        let mut version = None;
        let mut format = None;
        let text = std::str::from_utf8(input).map_err(|_| unsupported())?;
        for raw in text.trim_start_matches('\u{feff}').lines() {
            let line = raw.trim();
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
                let header = header.to_ascii_lowercase();
                let section = header.trim().split([' ', '\t', '.']).next().unwrap();
                current = match section {
                    "core" if header.trim() == "core" => Section::Core,
                    "status" | "color" | "diff" if status => return Err(unsupported()),
                    "log" | "i18n" | "pretty" | "notes" | "format" | "gpg" => {
                        settings.custom_history = true;
                        Section::Other
                    }
                    "extensions" if header.trim() == "extensions" => {
                        has_extensions = true;
                        Section::Extensions
                    }
                    "core" | "extensions" | "filter" | "include" | "includeif" | "" => {
                        return Err(unsupported());
                    }
                    _ => Section::Other,
                };
                continue;
            }
            if matches!(current, Section::Other) {
                continue;
            }
            let (key, value) = line.split_once('=').unwrap_or((line, "true"));
            let key = key.trim().to_ascii_lowercase();
            let value = value.split(['#', ';']).next().unwrap().trim();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value);
            if matches!(current, Section::Extensions) {
                if purpose == Purpose::IndexOnly && key == "worktreeconfig" {
                    if settings.worktree_config || !boolean(&value.to_ascii_lowercase())? {
                        return Err(unsupported());
                    }
                    settings.worktree_config = true;
                    continue;
                }
                if key != "objectformat" || format.is_some() {
                    return Err(unsupported());
                }
                format = Some(match value {
                    "sha1" => Kind::Sha1,
                    "sha256" => Kind::Sha256,
                    _ => return Err(unsupported()),
                });
                continue;
            }
            // Section and key names are case insensitive. Git requires
            // lowercase object format names, unlike these core options.
            let value = value.to_ascii_lowercase();
            let value = value.as_str();
            match key.as_str() {
                "autocrlf" if value == "input" => settings.autocrlf = true,
                "autocrlf" => settings.autocrlf = boolean(value)?,
                // core.eol affects checkout, not the conversion to the index.
                "eol" if !matches!(value, "lf" | "crlf" | "native") => return Err(unsupported()),
                "ignorecase" => settings.ignore_case = boolean(value)?,
                "quotepath" => settings.quote_path = boolean(value)?,
                "repositoryformatversion" if version.is_some() => return Err(unsupported()),
                "repositoryformatversion" => {
                    version = Some(match value {
                        "0" => 0,
                        "1" => 1,
                        _ => return Err(unsupported()),
                    });
                }
                "bare" | "filemode" | "sparsecheckout" if boolean(value)? => {
                    return Err(unsupported());
                }
                "abbrev" | "excludesfile" if status => return Err(unsupported()),
                "notesref" => settings.custom_history = true,
                "worktree" | "attributesfile" => return Err(unsupported()),
                _ => (),
            }
        }
        // Require explicit, consistent metadata. Do not guess the object
        // format from an untrusted index, retry another format on failure,
        // or ignore an extension whose semantics the worker doesn't know.
        settings.format = match (version, has_extensions, format) {
            (None | Some(0), false, None) => Kind::Sha1,
            (Some(0), true, None) if settings.worktree_config => Kind::Sha1,
            (Some(1), true, Some(kind)) => kind,
            _ => return Err(unsupported()),
        };
        Ok(settings)
    }
}

// Accept only the local settings Git writes for sparse checkout. The
// selection patterns never supply input paths. A compressed index also
// needs explicit cone mode and index.sparse.
pub(super) fn sparse_worktree(input: &[u8]) -> io::Result<bool> {
    let text = std::str::from_utf8(input).map_err(|_| unsupported())?;
    let mut section = "";
    let (mut enabled, mut cone, mut sparse) = (false, None, None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.eq_ignore_ascii_case("[core]") {
            section = "core";
        } else if line.eq_ignore_ascii_case("[index]") {
            section = "index";
        } else {
            let (key, value) = line.split_once('=').ok_or_else(unsupported)?;
            let value = boolean(&value.trim().to_ascii_lowercase())?;
            match (section, key.trim().to_ascii_lowercase().as_str()) {
                ("core", "sparsecheckout") if !enabled && value => enabled = true,
                ("core", "sparsecheckoutcone") if cone.is_none() => cone = Some(value),
                ("index", "sparse") if sparse.is_none() => sparse = Some(value),
                _ => return Err(unsupported()),
            }
        }
    }
    let compressed = sparse.unwrap_or_default();
    if !enabled || (compressed && cone != Some(true)) {
        return Err(unsupported());
    }
    Ok(compressed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(input: &[u8]) -> io::Result<Settings> {
        Settings::parse(input, Purpose::Worktree)
    }

    #[test]
    fn status_rejects_local_output_and_external_ignore_overrides() {
        for config in [
            "[core]\nabbrev = 12",
            "[core]\nexcludesFile = elsewhere",
            "[status]\nbranch = true",
            "[color]\nstatus = always",
            "[diff]\nrenames=copies",
        ] {
            assert!(Settings::parse(config.as_bytes(), Purpose::Comparison).is_err());
            assert!(parse(config.as_bytes()).is_ok());
        }
    }

    #[test]
    fn preserves_local_text_and_quoting_choices_without_importing_programs() {
        let settings = parse(
            b"[CoRE]\r\n autocrlf = no\r\n eol = \"lf\" ; comment\r\n quotePath = false\n ignorecase\n fsmonitor = run-me\n[diff]\nexternal = run-me\n[remote \"origin\"]\nautocrlf = true\n",
        ).unwrap();
        assert_eq!(
            settings,
            Settings {
                worktree_config: false,
                sparse_index: false,
                format: Kind::Sha1,
                autocrlf: false,
                quote_path: false,
                ignore_case: true,
                custom_history: false,
            }
        );
        assert!(parse(b"[core]\nautocrlf = input").unwrap().autocrlf);
    }

    #[test]
    fn per_worktree_sparse_settings_require_consistent_mode_and_explicit_opt_in() {
        let opt_in = "[core]\nrepositoryformatversion=0\n[extensions]\nworktreeConfig=true\n";
        let inspect = |text: &str| Settings::parse(text.as_bytes(), Purpose::IndexOnly);
        let sha1 = inspect(opt_in).unwrap();
        assert!(sha1.worktree_config && sha1.format == Kind::Sha1);
        assert!(parse(opt_in.as_bytes()).is_err());
        assert!(Settings::parse(opt_in.as_bytes(), Purpose::Comparison).is_err());
        for extra in [
            "objectformat=sha256",
            "worktreeconfig=false",
            "worktreeconfig=true",
            "[include]\npath=elsewhere",
            "[core]\nsparsecheckout=true",
        ] {
            assert!(inspect(&format!("{opt_in}{extra}")).is_err(), "{extra}");
        }
        let settings =
            "[core]\r\nsparseCheckout=true\r\nsparseCheckoutCone=false\r\n[index]\nsparse=false\n";
        assert!(!sparse_worktree(settings.as_bytes()).unwrap());
        let compressed = settings.replace("false", "true");
        assert!(sparse_worktree(compressed.as_bytes()).unwrap());
        for input in [
            settings.replace("sparse=false", "sparse=true"),
            compressed.replace("sparseCheckoutCone=true", ""),
            compressed.replace("sparseCheckout=true", "sparseCheckout=false"),
        ] {
            assert!(sparse_worktree(input.as_bytes()).is_err());
        }
        assert!(sparse_worktree(b"[index]\nsparse=false\n").is_err());
        for extra in [
            "[include]\npath=elsewhere",
            "[core]\nworktree=outside",
            "[core]\nquotePath=false",
            "[core]\nsparsecheckout=true",
            "sparse=true",
            "sparse=false",
            "invalid",
            "sparse=fa\\\nlse",
        ] {
            assert!(sparse_worktree(format!("{settings}{extra}").as_bytes()).is_err());
        }
    }

    #[test]
    fn repository_format_and_object_format_have_to_agree() {
        let version = "[core]\nrepositoryformatversion=1\n[extensions]\n";
        let valid = format!("{version}objectFormat = sha256\n");
        assert_eq!(parse(valid.as_bytes()).unwrap().format, Kind::Sha256);
        for invalid in [
            format!("{version}objectFormat=other"),
            format!("{version}objectFormat=SHA256"),
            format!("{version}objectFormat=\"SHA1\""),
            format!("{valid}objectformat=sha1"),
            format!("{valid}worktreeConfig=true"),
            format!("{valid}[core]\nrepositoryformatversion=0"),
            "[extensions]\nobjectformat=sha256".into(),
            "[core]\nrepositoryformatversion=0\n[extensions]\nobjectformat=sha256".into(),
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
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
            assert!(parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
