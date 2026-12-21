//! Interpret only the tracked root's text rules. Never load host attributes,
//! start a filter process, or let a path filter hide a changed rule file.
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

const NAME: &str = ".gitattributes";
const MAX_BYTES: usize = 64 << 10;
const MAX_RULES: usize = 256;

pub(super) struct Attributes {
    rules: Search,
    outcome: Outcome,
    case: Case,
    fallback: Digest,
}

impl Attributes {
    pub(super) fn load(
        root: &Path,
        dirs: &mut Directories,
        entries: &[Entry],
        store: &gix_odb::Handle,
        settings: &Settings,
    ) -> io::Result<Self> {
        let tracked = entries.iter().find(|entry| entry.path == NAME);
        if tracked.is_some_and(|entry| entry.stage != 0) {
            return Err(unsupported());
        }
        let current = dirs.worktree(root, NAME)?;
        let (entry, mut data) = match (tracked, current) {
            (Some(entry), Some(bytes)) => (entry, bytes),
            (None, None) => return Self::parse(&[], settings),
            _ => return Err(unsupported()),
        };
        if data.len() > MAX_BYTES {
            return Err(unsupported());
        }
        let mut buffer = Vec::new();
        let original = super::original(store, entry.id, &mut buffer)?;
        // A normal Git for Windows checkout may expand the rule file
        // itself to CRLF. Only the verified index copy supplies rules.
        let mut rules = Self::parse(original, settings)?;
        clean(&mut data, original, rules.digest(NAME))?;
        if data != original {
            return Err(unsupported());
        }
        Ok(rules)
    }

    fn parse(data: &[u8], settings: &Settings) -> io::Result<Self> {
        if data.len() > MAX_BYTES {
            return Err(unsupported());
        }
        let text = std::str::from_utf8(data).map_err(|_| unsupported())?;
        let mut count = 0;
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
            count += 1;
            // Reject macros, escapes, negations and any unknown assignments
            // before parsing. Unsupported rules must never be silently skipped.
            if count > MAX_RULES
                || pattern.starts_with(['!', '"'])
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
                    )
                })
            {
                return Err(unsupported());
            }
        }
        let mut rules = Search::default();
        let mut metadata = MetadataCollection::default();
        rules.add_patterns_buffer(data, NAME.into(), None, &mut metadata, false)?;
        let mut outcome = Outcome::default();
        outcome.initialize_with_selection(&metadata, ["text", "eol"]);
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

    pub(super) fn digest(&mut self, path: &str) -> Digest {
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
        match values.next().unwrap() {
            StateRef::Set => Digest::Text,
            StateRef::Unset => Digest::Binary,
            StateRef::Value(_) => Digest::TextAuto,
            StateRef::Unspecified if matches!(values.next(), Some(StateRef::Value(_))) => {
                Digest::Text
            }
            StateRef::Unspecified => self.fallback,
        }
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
            data,
            &Settings {
                autocrlf: false,
                ignore_case,
                ..Settings::default()
            },
        )
    }

    #[test]
    fn rules_are_anchored_and_suffixes_cover_only_direct_children() {
        let text =
            b"# fixture\r\n/tree/** text eol=lf\n/Docs/*.md text eol=lf\n/file.txt text eol=lf\n";
        for ignore in [false, true] {
            let mut a = parse(text, ignore).unwrap();
            for name in ["tree/a", "tree/b/c", "Docs/a.md", "file.txt"] {
                assert_eq!(a.digest(name), Digest::Text, "{name}");
            }
            for name in [
                "tree",
                "other/tree/a",
                "trees/a",
                "Docs/nested/a.md",
                "file.txt.bak",
                "x/file.txt",
            ] {
                assert_eq!(a.digest(name), Digest::Binary, "{name}");
            }
            assert_eq!(a.digest("docs/A.MD") == Digest::Text, ignore);
        }
    }

    #[test]
    fn attributes_override_independently_and_auto_preserves_staged_crlf_and_binary() {
        let mut rules = parse(
            b"* text=auto\n*.rs eol=lf\n/src/** text\n*.bin -text\n/src/x.rs !text\n/src/y.rs !text !eol\n",
            false,
        ).unwrap();
        assert_eq!(rules.digest("other/x.rs"), Digest::TextAuto);
        assert_eq!(rules.digest("src/file"), Digest::Text);
        assert_eq!(rules.digest("src/file.bin"), Digest::Binary);
        assert_eq!(rules.digest("src/x.rs"), Digest::Text);
        assert_eq!(rules.digest("src/y.rs"), Digest::Binary);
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
    fn unknown_drivers_and_patterns_never_become_noop_rules() {
        for rule in [
            "* text=other",
            "/any text eol=lf filter=other",
            "[attr]other text",
            "/dir/file diff=driver",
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
