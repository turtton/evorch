//! Interpret verified per-directory rules. Never load host attributes,
//! start a filter process, or let a path filter hide an applicable rule.
use super::{Directories, config::Settings, index::Entry, repository::unsupported};
use gix_filter::{
    attributes::{
        Search, StateRef,
        glob::pattern::Case,
        search::{MetadataCollection, Outcome},
    },
    eol::{self, AttributesDigest as Digest},
};
use std::{io, path::Path};

pub(super) const NAME: &str = ".gitattributes";
const MAX_FILES: usize = 64;
const MAX_BYTES: usize = 64 << 10;
const MAX_RULES: usize = 256;

pub(super) fn rule_directory(path: &str) -> Option<&str> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    (name == NAME).then_some(dir)
}

pub(super) struct FileRules {
    pub(super) eol: Digest,
    pub(super) binary_diff: bool,
}

pub(super) struct Attributes {
    rules: Search,
    outcome: Outcome,
    case: Case,
    fallback: Digest,
}

#[derive(Clone, Copy)]
pub(super) enum Usage<'a> {
    Report(Option<&'a str>),
    Replay,
}

pub(super) fn inventory<'a>(
    root: &Path,
    dirs: &mut Directories,
    entries: &'a [Entry],
    usage: Usage<'_>,
) -> io::Result<Vec<&'a Entry>> {
    let filter = match usage {
        Usage::Report(path) => path,
        Usage::Replay => None,
    };
    // A literal path snapshot contains the selected subtree and the
    // attributes of every ancestor. Other branches need not be present.
    let mut tracked = Vec::new();
    for entry in entries {
        let Some(dir) = rule_directory(&entry.path) else {
            continue;
        };
        if !dir.is_empty()
            && !super::selected(filter, &entry.path)
            && filter.is_some_and(|path| !super::selected(Some(dir), path))
        {
            continue;
        }
        if matches!(usage, Usage::Replay) && !dir.is_empty()
            || entry.stage != 0
            || entry.skip_worktree
            || entry.id.is_null()
            || !matches!(entry.mode, 0o100644 | 0o100755)
            || tracked.len() == MAX_FILES
            || !dirs.rule_dirs.insert(root.join(dir))
        {
            return Err(unsupported());
        }
        tracked.push(entry);
    }
    Ok(tracked)
}

impl Attributes {
    pub(super) fn load(
        root: &Path,
        dirs: &mut Directories,
        entries: &[Entry],
        store: &gix_odb::Handle,
        settings: &Settings,
        usage: Usage<'_>,
    ) -> io::Result<Self> {
        let mut tracked = inventory(root, dirs, entries, usage)?;
        if !dirs.rule_dirs.contains(root) && dirs.locate(root, NAME)?.is_some() {
            return Err(unsupported());
        }

        // Compile only pinned index blobs, in parent-before-child order.
        // File, byte and rule limits apply to the entire request.
        tracked.sort_unstable_by_key(|entry| entry.path.matches('/').count());
        let mut sources = Vec::with_capacity(tracked.len());
        let mut remaining = MAX_BYTES;
        for entry in tracked {
            let mut buffer = Vec::new();
            let original = super::original(store, entry.id, &mut buffer)?;
            remaining = remaining
                .checked_sub(original.len())
                .ok_or_else(unsupported)?;
            sources.push((entry.path.as_str(), original.to_vec()));
        }
        let mut rules = Self::parse(
            sources.iter().map(|(name, data)| (*name, data.as_slice())),
            settings,
            usage,
        )?;
        // Validate each rule file using its own effective EOL attributes.
        // A Git for Windows checkout can expand an LF blob to CRLF.
        let mut remaining = MAX_BYTES;
        for (name, original) in sources {
            let path = dirs.locate(root, name)?.ok_or_else(unsupported)?;
            let mut data = super::read(&path, remaining as u64)?;
            remaining -= data.len();
            clean(&mut data, &original, rules.for_path(name).eol)?;
            if data != original {
                return Err(unsupported());
            }
        }
        Ok(rules)
    }

    fn validate(data: &[u8], remaining: &mut usize, usage: Usage<'_>) -> io::Result<()> {
        let text = std::str::from_utf8(data).map_err(|_| unsupported())?;
        for line in text.trim_start_matches('\u{feff}').lines() {
            if line.len() > 4096 || line.contains(['\0', '\r', '\x0b', '\x0c']) {
                return Err(unsupported());
            }
            let line = line.trim_matches([' ', '\t']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_ascii_whitespace();
            let pattern = fields.next().ok_or_else(unsupported)?;
            *remaining = remaining.checked_sub(1).ok_or_else(unsupported)?;
            // Reject macros, escapes, negations and any unknown assignments
            // before parsing. Unsupported rules must never be silently skipped.
            if pattern.starts_with(['!', '"'])
                || pattern.starts_with("[attr]")
                || pattern.contains('\\')
                || pattern
                    .trim_start_matches('/')
                    .split('/')
                    .any(|s| matches!(s, "" | "." | ".."))
                || fields.clone().next().is_none()
                || !fields.all(|s| {
                    matches!(
                        s,
                        "text" | "-text" | "!text" | "text=auto" | "eol=lf" | "eol=crlf" | "!eol"
                    ) || (matches!(usage, Usage::Report(_)) && matches!(s, "-diff" | "-whitespace"))
                })
            {
                return Err(unsupported());
            }
        }
        Ok(())
    }

    fn parse<'a>(
        sources: impl IntoIterator<Item = (&'a str, &'a [u8])>,
        settings: &Settings,
        usage: Usage<'_>,
    ) -> io::Result<Self> {
        let mut rules = Search::default();
        let mut metadata = MetadataCollection::default();
        let mut remaining = MAX_RULES;
        for (name, data) in sources {
            Self::validate(data, &mut remaining, usage)?;
            // Git paths use forward slashes. The source's parent is the
            // pattern base, so a child rule can never select its siblings.
            rules.add_patterns_buffer(
                data,
                name.into(),
                Some(Path::new("")),
                &mut metadata,
                false,
            )?;
        }
        let mut outcome = Outcome::default();
        outcome.initialize_with_selection(&metadata, ["text", "eol", "diff"]);
        Ok(Self {
            rules,
            outcome,
            case: if settings.ignore_case {
                Case::Fold
            } else {
                Case::Sensitive
            },
            fallback: if settings.autocrlf {
                Digest::TextAuto
            } else {
                Digest::Binary
            },
        })
    }

    pub(super) fn for_path(&mut self, path: &str) -> FileRules {
        self.outcome.reset();
        self.rules.pattern_matching_relative_path(
            path.into(),
            self.case,
            Some(false),
            &mut self.outcome,
        );
        let mut values = self.outcome.iter_selected().map(|m| m.assignment.state);
        // The last assignment wins independently for each attribute. LF
        // and CRLF checkout modes have the same conversion toward the index.
        let text = values.next().unwrap();
        let eol = values.next().unwrap();
        let binary_diff = matches!(values.next(), Some(StateRef::Unset));
        let eol = match text {
            StateRef::Set => Digest::Text,
            StateRef::Unset => Digest::Binary,
            StateRef::Value(_) => Digest::TextAuto,
            StateRef::Unspecified if matches!(eol, StateRef::Value(_)) => Digest::Text,
            StateRef::Unspecified => self.fallback,
        };
        FileRules { eol, binary_diff }
    }
}

pub(super) fn clean(data: &mut Vec<u8>, indexed: &[u8], digest: Digest) -> io::Result<()> {
    if digest == Digest::Binary || !data.contains(&b'\r') {
        return Ok(());
    }
    let mut output = Vec::new();
    if eol::convert_to_git(
        data,
        digest,
        &mut output,
        &mut |buf| {
            buf.clear();
            buf.extend_from_slice(indexed);
            Ok(Some(()))
        },
        Default::default(),
    )
    .map_err(|_| unsupported())?
    {
        *data = output;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8], ignore_case: bool) -> io::Result<Attributes> {
        Attributes::parse(
            [(NAME, data)],
            &Settings {
                autocrlf: false,
                ignore_case,
                ..Settings::default()
            },
            Usage::Report(None),
        )
    }

    #[test]
    fn rules_are_anchored_and_suffixes_cover_only_direct_children() {
        let text =
            b"# fixture\r\n/tree/** text eol=lf\n/Docs/*.md text eol=lf\n/file.txt text eol=lf\n";
        for ignore in [false, true] {
            let mut a = parse(text, ignore).unwrap();
            for name in ["tree/a", "tree/b/c", "Docs/a.md", "file.txt"] {
                assert_eq!(a.for_path(name).eol, Digest::Text, "{name}");
            }
            for name in [
                "tree",
                "other/tree/a",
                "trees/a",
                "Docs/nested/a.md",
                "file.txt.bak",
                "x/file.txt",
            ] {
                assert_eq!(a.for_path(name).eol, Digest::Binary, "{name}");
            }
            assert_eq!(a.for_path("docs/A.MD").eol == Digest::Text, ignore);
        }
    }

    #[test]
    fn attributes_override_independently_and_auto_preserves_staged_crlf_and_binary() {
        let mut rules = parse(
            b"* text=auto\n*.rs eol=lf\n/src/** text\n*.bin -text\n/src/x.rs !text\n/src/y.rs !text !eol\n",
            false,
        ).unwrap();
        assert_eq!(rules.for_path("other/x.rs").eol, Digest::TextAuto);
        assert_eq!(rules.for_path("src/file").eol, Digest::Text);
        assert_eq!(rules.for_path("src/file.bin").eol, Digest::Binary);
        assert_eq!(rules.for_path("src/x.rs").eol, Digest::Text);
        assert_eq!(rules.for_path("src/y.rs").eol, Digest::Binary);
        for input in [&b"a\0b\r\n"[..], b"a\rb\r\n", b"\x01\x02\x03\r\n"] {
            let mut bytes = input.to_vec();
            clean(&mut bytes, b"", Digest::TextAuto).unwrap();
            assert_eq!(bytes, input);
        }
        let mut bytes = b"next\r\n".to_vec();
        clean(&mut bytes, b"old\r\n", Digest::TextAuto).unwrap();
        assert_eq!(bytes, b"next\r\n");
        clean(&mut bytes, b"old\r\n", Digest::Text).unwrap();
        assert_eq!(bytes, b"next\n");
    }

    #[test]
    fn directory_rules_inherit_independent_assignments_without_touching_siblings() {
        let sources: [(&str, &[u8]); 3] = [
            (NAME, b"* text eol=lf\n"),
            ("sub/.gitattributes", b"*.txt -text\n/only.txt -diff\n"),
            (
                "sub/inner/.gitattributes",
                b"*.txt !text\n*.bin -diff -text\n",
            ),
        ];
        let mut rules =
            Attributes::parse(sources, &Settings::default(), Usage::Report(None)).unwrap();
        for (path, eol, binary) in [
            ("only.txt", Digest::Text, false),
            ("sub/only.txt", Digest::Binary, true),
            ("sub/other.txt", Digest::Binary, false),
            ("sub/inner/only.txt", Digest::Text, false),
            ("sub/inner/a.bin", Digest::Binary, true),
            ("sub/inner/child/a.bin", Digest::Binary, true),
            ("sub/inner-sibling/a.bin", Digest::Text, false),
            ("sub-sibling/only.txt", Digest::Text, false),
        ] {
            let actual = rules.for_path(path);
            assert_eq!((actual.eol, actual.binary_diff), (eol, binary), "{path}");
        }
        let many = "*.txt -text\n".repeat(MAX_RULES);
        assert!(
            Attributes::parse(
                [(NAME, many.as_bytes()), sources[1]],
                &Settings::default(),
                Usage::Report(None)
            )
            .is_err()
        );
    }

    #[test]
    fn report_only_assignments_cannot_change_replay_patches() {
        let settings = Settings::default();
        for data in [b"*.txt -diff\n".as_slice(), b"*.stderr -whitespace\n"] {
            assert!(Attributes::parse([(NAME, data)], &settings, Usage::Report(None)).is_ok());
            assert!(Attributes::parse([(NAME, data)], &settings, Usage::Replay).is_err());
        }
        assert!(
            Attributes::parse(
                [(NAME, b"* text eol=lf\n".as_slice())],
                &settings,
                Usage::Replay
            )
            .is_ok()
        );
    }

    #[test]
    fn skipped_rules_never_become_absent_settings() {
        let root = tempfile::tempdir().unwrap();
        for path in [NAME, "src/.gitattributes"] {
            let rule = Entry {
                path: path.into(),
                mode: 0o100644,
                stat_size: 0,
                id: gix_hash::ObjectId::empty_blob(gix_hash::Kind::Sha1),
                stage: 0,
                skip_worktree: true,
            };
            assert!(super::super::check_sparse(root.path(), &[rule], Some("other")).is_err());
        }
    }

    #[test]
    fn unknown_drivers_and_patterns_never_become_noop_rules() {
        for rule in [
            "* text=other",
            "/any text eol=lf filter=other",
            "[attr]other text",
            "/dir/file diff=driver",
            "*.bin diff",
            "*.txt whitespace=trailing-space",
            "/../file text eol=lf",
            "!file -text",
            "/dir/*.md text eol=lf\0",
            "/file text working-tree-encoding=UTF-16",
        ] {
            assert!(parse(rule.as_bytes(), true).is_err(), "{rule}");
        }
        assert!(
            parse(
                "/file text eol=lf\n".repeat(MAX_RULES + 1).as_bytes(),
                false
            )
            .is_err()
        );
    }
}
