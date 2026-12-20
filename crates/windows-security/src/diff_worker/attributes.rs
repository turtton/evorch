//! Apply local, tracked text rules without evaluating filters or reading
//! attributes from the user's profile or from outside the snapshot.
use super::{Directories, config::Settings, index::Entry, repository::unsupported};
use std::{io, path::Path};

const NAME: &str = ".gitattributes";
const MAX_BYTES: usize = 64 << 10;
const MAX_RULES: usize = 256;

#[derive(Default)]
pub(super) struct Attributes {
    rules: Vec<Rule>,
    ignore_case: bool,
}

struct Rule {
    directory: String,
    leaf: String,
}

fn literal(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl Rule {
    fn parse(pattern: &str) -> io::Result<Self> {
        let pattern = pattern.strip_prefix('/').ok_or_else(unsupported)?;
        let (directory, leaf) = match pattern.rsplit_once('/') {
            Some((base, leaf)) if base.split('/').all(literal) => (format!("{base}/"), leaf),
            None => (String::new(), pattern),
            _ => return Err(unsupported()),
        };
        if !literal(leaf) && leaf != "**" && !leaf.strip_prefix("*.").is_some_and(literal) {
            return Err(unsupported());
        }
        Ok(Self {
            directory,
            leaf: leaf.to_owned(),
        })
    }

    fn matches(&self, path: &str) -> bool {
        let Some(rest) = path.strip_prefix(&self.directory) else {
            return false;
        };
        if self.leaf == "**" {
            return !rest.is_empty();
        }
        !rest.contains('/')
            && match self.leaf.strip_prefix('*') {
                Some(suffix) => rest.ends_with(suffix),
                None => rest == self.leaf,
            }
    }
}

impl Attributes {
    pub(super) fn load(
        root: &Path,
        dirs: &mut Directories,
        entries: &[Entry<'_>],
        store: &gix_odb::Handle,
        settings: &Settings,
    ) -> io::Result<Self> {
        let tracked = entries.iter().find(|entry| entry.path == NAME);
        let current = dirs.worktree(root, NAME)?;
        let (entry, mut data) = match (tracked, current) {
            (Some(entry), Some(bytes)) => (entry, bytes),
            (None, None) => return Ok(Self::default()),
            _ => return Err(unsupported()),
        };
        if data.len() > MAX_BYTES {
            return Err(unsupported());
        }
        let mut buffer = Vec::new();
        let original = super::original(store, entry, &mut buffer)?;
        // A normal Git for Windows checkout may expand the file to CRLF.
        // Never read changed or deleted rules, even under a path filter.
        super::patch::clean(&mut data, original, settings, false)?;
        if data != original {
            return Err(unsupported());
        }
        Self::parse(&data, settings.ignore_case)
    }

    fn parse(data: &[u8], ignore_case: bool) -> io::Result<Self> {
        let text = std::str::from_utf8(data).map_err(|_| unsupported())?;
        let mut rules = Vec::new();
        for line in text.lines() {
            if line.len() > 4096 || line.contains(['\0', '\r', '\x0b', '\x0c']) {
                return Err(unsupported());
            }
            let line = line.trim_matches([' ', '\t']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_ascii_whitespace();
            let pattern = fields.next().ok_or_else(unsupported)?;
            if rules.len() == MAX_RULES || !fields.eq(["text", "eol=lf"]) {
                return Err(unsupported());
            }
            let mut rule = Rule::parse(pattern)?;
            if ignore_case {
                rule.directory.make_ascii_lowercase();
                rule.leaf.make_ascii_lowercase();
            }
            rules.push(rule);
        }
        Ok(Self { rules, ignore_case })
    }

    pub(super) fn force_text(&self, path: &str) -> bool {
        let folded;
        let path = if self.ignore_case && !self.rules.is_empty() {
            folded = path.to_ascii_lowercase();
            &folded
        } else {
            path
        };
        self.rules.iter().any(|rule| rule.matches(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_anchored_and_suffixes_cover_only_direct_children() {
        let text =
            b"# fixture\r\n/tree/** text eol=lf\n/Docs/*.md text eol=lf\n/file.txt text eol=lf\n";
        for ignore in [false, true] {
            let a = Attributes::parse(text, ignore).unwrap();
            for name in ["tree/a", "tree/b/c", "Docs/a.md", "file.txt"] {
                assert!(a.force_text(name), "{name}");
            }
            for name in [
                "tree",
                "other/tree/a",
                "trees/a",
                "Docs/nested/a.md",
                "file.txt.bak",
                "x/file.txt",
            ] {
                assert!(!a.force_text(name), "{name}");
            }
            assert_eq!(a.force_text("docs/A.MD"), ignore);
        }
    }

    #[test]
    fn unknown_drivers_and_patterns_never_become_noop_rules() {
        for rule in [
            "* text=auto",
            "/any text eol=lf filter=other",
            "/a/*/b text eol=lf",
            "/dir/file diff=driver",
            "/../file text eol=lf",
            "/** -text",
            "/dir/*.md text eol=lf\0",
            "/file text working-tree-encoding=UTF-16",
        ] {
            assert!(Attributes::parse(rule.as_bytes(), true).is_err(), "{rule}");
        }
        assert!(
            Attributes::parse(
                "/file text eol=lf\n".repeat(MAX_RULES + 1).as_bytes(),
                false
            )
            .is_err()
        );
    }
}
