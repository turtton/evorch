//! Import only the built-in representations that affect worktree content
//! and pathname quoting. Never pass repository-provided strings to Git.
use crate::measurement::{MAX_REFS, check_ref};
use gix_hash::Kind;
use std::{collections::BTreeMap, io};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Worktree,
    Comparison,
    BranchStatus,
    IndexOnly,
    Head,
}

impl Purpose {
    pub(super) fn metadata_only(self) -> bool {
        matches!(self, Self::IndexOnly | Self::Head)
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Settings {
    pub worktree_config: bool,
    pub sparse_index: bool,
    pub partial: bool,
    pub format: Kind,
    pub autocrlf: bool,
    pub quote_path: bool,
    pub ignore_case: bool,
    pub custom_history: bool,
    pub branches: Branches,
}

impl Default for Settings {
    fn default() -> Self {
        // Git for Windows installer defaults for a local NTFS worktree.
        Self {
            worktree_config: false,
            sparse_index: false,
            partial: false,
            format: Kind::Sha1,
            autocrlf: true,
            quote_path: true,
            ignore_case: false,
            custom_history: false,
            branches: Branches::default(),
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

// Metadata queries read stored bytes only. Recognize conventional
// filter sections without retaining commands or interpreting attributes.
fn filter_header(header: &str) -> bool {
    header
        .strip_prefix("filter \"")
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|name| {
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn filter_entry(line: &str) -> io::Result<()> {
    let (key, value) = line.split_once('=').ok_or_else(unsupported)?;
    let value = value.trim_ascii();
    match key.trim_ascii().to_ascii_lowercase().as_str() {
        "required" if !value.is_empty() => boolean(&value.to_ascii_lowercase()).map(|_| ()),
        "clean" | "smudge" | "process"
            if (1..=4096).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" _./%+=:-".contains(&b)) =>
        {
            Ok(())
        }
        _ => Err(unsupported()),
    }
}

// Recognize the unambiguous shape produced by clone --filter=blob:none.
// Never retain remote addresses or refspecs. Ordinary repositories can
// have multiple remotes, but we don't infer a partial clone from them.
#[derive(Default)]
struct Remotes {
    origin: bool,
    ambiguous: bool,
    url: bool,
    fetch: bool,
    standard_fetch: bool,
    promisor: bool,
    filter: bool,
}

impl Remotes {
    fn section(&mut self, header: &str) {
        // Section names are case-insensitive, remote names are not.
        if !self.origin
            && header
                .trim_ascii()
                .strip_suffix(" \"origin\"")
                .is_some_and(|name| name.eq_ignore_ascii_case("remote"))
        {
            self.origin = true;
        } else {
            self.ambiguous = true;
        }
    }

    fn entry(&mut self, line: &str) -> io::Result<()> {
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let value = value.trim_ascii();
        match key.trim_ascii().to_ascii_lowercase().as_str() {
            "url" if !self.url && !value.is_empty() => self.url = true,
            "fetch" if !self.fetch && !value.is_empty() => {
                self.fetch = true;
                self.standard_fetch = value == "+refs/heads/*:refs/remotes/origin/*";
            }
            "promisor" if !self.promisor && value == "true" => self.promisor = true,
            "partialclonefilter" if !self.filter && value == "blob:none" => self.filter = true,
            "promisor" | "partialclonefilter" => return Err(unsupported()),
            _ => self.ambiguous = true,
        }
        Ok(())
    }

    fn partial(&self, metadata: bool) -> io::Result<bool> {
        if !self.promisor && !self.filter {
            return Ok(false);
        }
        if !metadata || !self.origin || self.ambiguous || !self.promisor || !self.filter {
            return Err(unsupported());
        }
        Ok(true)
    }
}

// Only a branch header needs this inventory. A checkout can have many
// configured branches unrelated to the current one. Preserve case here,
// even on a case-insensitive volume.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Branches {
    entries: BTreeMap<String, Tracking>,
    ambiguous: bool,
    standard_origin: bool,
}

#[derive(Debug, Default, PartialEq)]
struct Tracking {
    origin: bool,
    merge: Option<String>,
    unsupported: bool,
}

impl Branches {
    fn section<'a>(&mut self, header: &'a str) -> Option<&'a str> {
        if self.ambiguous {
            return None;
        }
        let name = header
            .trim_ascii()
            .split_once(" \"")
            .and_then(|(key, value)| {
                key.eq_ignore_ascii_case("branch")
                    .then_some(value)?
                    .strip_suffix('"')
            });
        if let Some(name) = name
            && self.entries.len() < MAX_REFS
            && check_ref(&format!("refs/heads/{name}")).is_ok()
            && self
                .entries
                .insert(name.to_owned(), Tracking::default())
                .is_none()
        {
            return Some(name);
        }
        self.ambiguous = true;
        None
    }

    fn entry(&mut self, name: &str, line: &str) {
        let Some(target) = self.entries.get_mut(name) else {
            self.ambiguous = true;
            return;
        };
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let value = value.trim_ascii();
        match key.trim_ascii().to_ascii_lowercase().as_str() {
            "remote" if !target.origin && value == "origin" => target.origin = true,
            "merge"
                if target.merge.is_none()
                    && !value.contains(['#', ';'])
                    && value.starts_with("refs/heads/")
                    && check_ref(value).is_ok() =>
            {
                target.merge = value.strip_prefix("refs/heads/").map(str::to_owned)
            }
            _ => target.unsupported = true,
        }
    }

    pub(super) fn upstream(&self, name: &str) -> io::Result<Option<&str>> {
        if self.ambiguous {
            return Err(unsupported());
        }
        let Some(target) = self.entries.get(name) else {
            return Ok(None);
        };
        if !self.standard_origin || target.unsupported || !target.origin || target.merge.is_none() {
            return Err(unsupported());
        }
        Ok(target.merge.as_deref())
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
        let status = matches!(
            purpose,
            Purpose::Comparison | Purpose::BranchStatus | Purpose::Head
        );
        let metadata = purpose.metadata_only();
        let mut settings = Self::default();
        enum Section<'a> {
            Branch(&'a str),
            Core,
            Extensions,
            Filter,
            Remote,
            Other,
        }
        let mut current = Section::Other;
        let mut remotes = Remotes::default();
        let mut has_extensions = false;
        let mut version = None;
        let mut format = None;
        let text = std::str::from_utf8(input).map_err(|_| unsupported())?;
        for raw in text.trim_start_matches('\u{feff}').lines() {
            // Git trims ASCII whitespace only. In particular, an ideographic
            // space at the end of a merge target belongs to that ref.
            let line = raw.trim_ascii();
            if line.starts_with(['#', ';']) || line.is_empty() {
                continue;
            }
            if line.ends_with('\\') || line.contains('\0') {
                return Err(unsupported());
            }
            if let Some(header) = line.strip_prefix('[') {
                let (header, tail) = header.rsplit_once(']').ok_or_else(unsupported)?;
                if !tail.trim_ascii().is_empty() && !tail.trim_ascii().starts_with(['#', ';']) {
                    return Err(unsupported());
                }
                let raw_header = header;
                let header = header.to_ascii_lowercase();
                let section = header.trim_ascii().split([' ', '\t', '.']).next().unwrap();
                current = match section {
                    "core" if header.trim_ascii() == "core" => Section::Core,
                    "status" | "color" | "diff" if status => return Err(unsupported()),
                    _ if purpose == Purpose::BranchStatus && section.starts_with("branch") => {
                        settings
                            .branches
                            .section(raw_header)
                            .map_or(Section::Other, Section::Branch)
                    }
                    "log" | "i18n" | "pretty" | "notes" | "format" | "gpg" => {
                        settings.custom_history = true;
                        Section::Other
                    }
                    "extensions" if header.trim_ascii() == "extensions" => {
                        has_extensions = true;
                        Section::Extensions
                    }
                    "filter" if metadata && filter_header(&header) => Section::Filter,
                    "remote" => {
                        remotes.section(raw_header);
                        Section::Remote
                    }
                    "core" | "extensions" | "filter" | "include" | "includeif" | "" => {
                        return Err(unsupported());
                    }
                    _ => Section::Other,
                };
                continue;
            }
            match current {
                Section::Other => continue,
                Section::Branch(name) => {
                    settings.branches.entry(name, line);
                    continue;
                }
                Section::Remote => {
                    remotes.entry(line)?;
                    continue;
                }
                Section::Filter => {
                    filter_entry(line)?;
                    continue;
                }
                _ => (),
            }
            let (key, value) = line.split_once('=').unwrap_or((line, "true"));
            let key = key.trim_ascii().to_ascii_lowercase();
            let value = value.split(['#', ';']).next().unwrap().trim_ascii();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value);
            if matches!(current, Section::Extensions) {
                if key == "worktreeconfig" {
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
        if purpose == Purpose::BranchStatus {
            settings.branches.standard_origin =
                remotes.origin && remotes.url && remotes.standard_fetch && !remotes.ambiguous;
        }
        settings.partial = remotes.partial(metadata)?;
        if settings.partial && version != Some(1) {
            return Err(unsupported());
        }
        settings.format = match (version, has_extensions, format) {
            // SHA-1 partial clones also use repository format version 1.
            (Some(1), _, None)
                if settings.partial && (!has_extensions || settings.worktree_config) =>
            {
                Kind::Sha1
            }
            (None | Some(0), false, None) => Kind::Sha1,
            (Some(0), true, None) if settings.worktree_config => Kind::Sha1,
            (Some(1), true, Some(kind)) => kind,
            _ => return Err(unsupported()),
        };
        Ok(settings)
    }
}

// Accept only the local settings Git writes for sparse checkout. The
// selection patterns never supply input paths. A compressed index and
// any comparison involving a checkout both require explicit cone mode.
pub(super) fn sparse_worktree(input: &[u8], require_cone: bool) -> io::Result<bool> {
    let text = std::str::from_utf8(input).map_err(|_| unsupported())?;
    let mut section = "";
    let (mut enabled, mut cone, mut sparse) = (false, None, None);
    for raw in text.lines() {
        let line = raw.trim_ascii();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.eq_ignore_ascii_case("[core]") {
            section = "core";
        } else if line.eq_ignore_ascii_case("[index]") {
            section = "index";
        } else {
            let (key, value) = line.split_once('=').ok_or_else(unsupported)?;
            let value = boolean(&value.trim_ascii().to_ascii_lowercase())?;
            match (section, key.trim_ascii().to_ascii_lowercase().as_str()) {
                ("core", "sparsecheckout") if !enabled && value => enabled = true,
                ("core", "sparsecheckoutcone") if cone.is_none() => cone = Some(value),
                ("index", "sparse") if sparse.is_none() => sparse = Some(value),
                _ => return Err(unsupported()),
            }
        }
    }
    let compressed = sparse.unwrap_or_default();
    if !enabled || ((compressed || require_cone) && cone != Some(true)) {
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
            assert!(Settings::parse(config.as_bytes(), Purpose::BranchStatus).is_err());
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
                partial: false,
                format: Kind::Sha1,
                autocrlf: false,
                quote_path: false,
                ignore_case: true,
                custom_history: false,
                branches: Branches::default(),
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
        assert!(parse(opt_in.as_bytes()).unwrap().worktree_config);
        assert!(
            Settings::parse(opt_in.as_bytes(), Purpose::Comparison)
                .unwrap()
                .worktree_config
        );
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
        assert!(!sparse_worktree(settings.as_bytes(), false).unwrap());
        assert!(sparse_worktree(settings.as_bytes(), true).is_err());
        let full = settings.replace("Cone=false", "Cone=true");
        assert!(!sparse_worktree(full.as_bytes(), true).unwrap());
        let compressed = settings.replace("false", "true");
        assert!(sparse_worktree(compressed.as_bytes(), true).unwrap());
        for input in [
            settings.replace("sparse=false", "sparse=true"),
            compressed.replace("sparseCheckoutCone=true", ""),
            compressed.replace("sparseCheckout=true", "sparseCheckout=false"),
        ] {
            assert!(sparse_worktree(input.as_bytes(), false).is_err());
        }
        assert!(sparse_worktree(b"[index]\nsparse=false\n", false).is_err());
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
            assert!(sparse_worktree(format!("{settings}{extra}").as_bytes(), false).is_err());
        }
    }

    #[test]
    fn filter_commands_are_inert_for_raw_metadata_and_never_for_comparisons() {
        let filter = "[filter \"lfs\"]\nclean = git-lfs clean -- %f\nsmudge = git-lfs smudge -- %f\nprocess = git-lfs filter-process\nrequired = true\n";
        for purpose in [
            Purpose::Worktree,
            Purpose::Comparison,
            Purpose::BranchStatus,
        ] {
            assert!(Settings::parse(filter.as_bytes(), purpose).is_err());
        }
        for purpose in [Purpose::IndexOnly, Purpose::Head] {
            let parse = |text: &str| Settings::parse(text.as_bytes(), purpose);
            assert!(parse(filter).is_ok());
            assert!(
                !parse(&format!("{filter}[core]\nquotePath=false"))
                    .unwrap()
                    .quote_path
            );
            for suffix in [
                "[filter]",
                "[filter.x]",
                "[filter \"foo]bar\"]",
                "[filter \"x\"] tail",
                "required=perhaps",
                "clean=abc\\\nmore",
                "process=",
                "process=\"unterminated",
                "[include]\npath=outside",
                "[includeIf \"gitdir:*\"]\npath=elsewhere",
            ] {
                assert!(parse(&format!("{filter}{suffix}")).is_err(), "{suffix}");
            }
        }
        for suffix in [
            "[diff]\nrenames=copies",
            "[core]\nabbrev=12",
            "[color]\nui=true",
        ] {
            assert!(
                Settings::parse(format!("{filter}{suffix}").as_bytes(), Purpose::Head).is_err()
            );
        }
    }

    #[test]
    fn partial_clones_require_one_explicit_blobless_origin() {
        let core = "[core]\nrepositoryformatversion=1\n";
        let remote = "[remote \"origin\"]\nurl = ../unused\nfetch = +refs/heads/*:refs/remotes/origin/*\npromisor = true\npartialclonefilter = blob:none\n";
        let config = format!("{core}{remote}");
        for purpose in [
            Purpose::Worktree,
            Purpose::Comparison,
            Purpose::BranchStatus,
        ] {
            assert!(Settings::parse(config.as_bytes(), purpose).is_err());
        }
        for purpose in [Purpose::Head, Purpose::IndexOnly] {
            let inspect = |s: &str| Settings::parse(s.as_bytes(), purpose);
            let valid = inspect(&config).unwrap();
            assert!(valid.partial);
            assert_eq!(valid.format, Kind::Sha1);
            let sha256 = format!("{config}[extensions]\nobjectformat=sha256\n");
            assert_eq!(inspect(&sha256).unwrap().format, Kind::Sha256);
            let sparse = format!("{config}[extensions]\nworktreeConfig=true\n");
            assert!(inspect(&sparse).unwrap().worktree_config);
            for bad in [
                core.to_owned(),
                remote.to_owned(),
                config.replace("version=1", "version=0"),
                config.replace("true", "false"),
                config.replace("promisor = true", "promisor"),
                config.replace("promisor = true", ""),
                config.replace("partialclonefilter = blob:none", ""),
                config.replace("blob:none", "tree:0"),
                config.replace("blob:none", "blob:none other"),
                config.replace("\"origin\"", "\"Origin\""),
                config.replace("remote \"origin\"", "remote.origin"),
                config.replace("\"origin\"", "\"other\""),
                format!("{config}url=second"),
                format!("{config}promisor=true"),
                format!("{config}partialclonefilter=blob:none"),
                format!("{config}[remote \"other\"]"),
                format!("{config}{remote}"),
                format!("{config}[extensions]\npartialClone=origin"),
                format!("{config}[extensions]\n"),
            ] {
                assert!(inspect(&bad).is_err(), "{bad}");
            }
            let ordinary = "[remote \"origin\"]\nurl=..\n[remote \"upstream\"]\nurl=..\n";
            assert!(!inspect(ordinary).unwrap().partial);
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
            format!("{valid}worktreeConfig=false"),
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

    #[test]
    fn only_branch_status_tracks_unambiguous_local_branch_sections() {
        let branch = |text: &str| {
            Settings::parse(text.as_bytes(), Purpose::BranchStatus)
                .unwrap()
                .branches
        };
        let config = "[BrAnCh \"作業/Test\"]\nremote=origin\nmerge=refs/heads/main\n";
        let settings = branch(config);
        assert_eq!(settings.upstream("作業/test").unwrap(), None);
        assert!(settings.upstream("作業/Test").is_err());
        for bad in [
            "[branch.other]",
            "[branch \"../main\"]",
            "[branch \"other\\t\"]",
            "[branch \"main\"] # [other]",
            "[branch \"作業/Test\"]",
        ] {
            let input = format!("{config}{bad}\n");
            assert!(branch(&input).upstream("new").is_err());
            assert_eq!(
                Settings::parse(input.as_bytes(), Purpose::Comparison)
                    .unwrap()
                    .branches,
                Branches::default()
            );
        }
        use std::fmt::Write;
        let mut text = String::new();
        for n in 0..MAX_REFS {
            writeln!(&mut text, "[branch \"b{n}\"]").unwrap();
        }
        assert_eq!(branch(&text).upstream("new").unwrap(), None);
        text.push_str("[branch \"one-more\"]");
        assert!(branch(&text).upstream("new").is_err());
    }
}
