//! Bind the benchmark command to an exact tree before the trial runs.
//! The runner supplies literal arguments, a trusted protected inventory,
//! and the original harness with only approved candidate changes applied.
use super::{
    super::super::{
        snapshot::{Inventory, Limits},
        stage::Stage,
    },
    Image, Invocation, Kind, invalid,
};
use crate::{denied, identity, relative};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

pub struct Verifier {
    command: String,
    pub(super) image: PathBuf,
    pub(super) args: Vec<OsString>,
    pub(super) expected: Inventory,
    image_digest: String,
}

impl Verifier {
    /// Directories use None, so even an empty directory or a file replacing
    /// a directory is accounted for. The root is implicit.
    pub fn bind<'a>(
        program: &str,
        args: &[String],
        protected: &BTreeMap<PathBuf, Vec<u8>>,
        entries: impl IntoIterator<Item = (&'a Path, Option<&'a [u8]>)>,
    ) -> io::Result<Self> {
        let mut command = String::new();
        for word in std::iter::once(program).chain(args.iter().map(String::as_str)) {
            if word.contains('"') || command.len() + word.len() > 8191 * 3 {
                return Err(invalid());
            }
            if !command.is_empty() {
                command.push(' ');
            }
            command.push('"');
            command.push_str(word);
            command.push('"');
        }
        let parsed = Invocation::parse(command.clone())?;
        let Kind::WorkspaceExecutable {
            image,
            args: literal,
        } = parsed.first.0
        else {
            return Err(invalid());
        };
        if !parsed.tail.is_empty() || !literal.iter().eq(args.iter().map(std::ffi::OsStr::new)) {
            return Err(invalid());
        }
        let executable = protected.get(&image).ok_or_else(denied)?;
        if executable.is_empty() || executable.len() > 64 << 20 {
            return Err(invalid());
        }

        let mut expected = Inventory::new();
        let mut names = BTreeSet::new();
        let mut remaining = Limits::default();
        let mut checked = 0;
        let mut image_digest = None;
        for (path, bytes) in entries {
            let raw = path.to_str().ok_or_else(invalid)?;
            for part in raw.split(['/', '\\']) {
                relative::check_long_name(part)?;
            }
            if expected.len() >= remaining.entries
                || path.components().count() + usize::from(bytes.is_none()) > remaining.depth
                || !names.insert(raw.replace('/', r"\").to_uppercase())
            {
                return Err(invalid());
            }
            let digest = if let Some(data) = bytes {
                remaining.bytes = remaining
                    .bytes
                    .checked_sub(data.len() as u64)
                    .ok_or(io::ErrorKind::FileTooLarge)?;
                if let Some(trusted) = protected.get(path) {
                    if data != trusted {
                        return Err(denied());
                    }
                    checked += 1;
                }
                let digest = Sha256::digest(data);
                if path == image {
                    image_digest = Some(format!("{digest:x}"));
                }
                Some(digest.into())
            } else {
                None
            };
            expected.insert(path.to_owned(), digest);
        }
        for path in expected.keys() {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && expected.get(parent) != Some(&None)
            {
                return Err(denied());
            }
        }
        if checked != protected.len() {
            return Err(denied());
        }
        Ok(Self {
            command,
            image,
            args: literal,
            expected,
            image_digest: image_digest.ok_or_else(denied)?,
        })
    }

    /// A single, reproducible spelling for the shared shell admission
    /// checks. Execution uses the already bound argv, never a shell.
    pub fn command(&self) -> &str {
        &self.command
    }

    pub(super) fn install(
        &self,
        stage: &Stage,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Image> {
        let source = relative::open_file(&stage.snapshot, &Path::new("source").join(&self.image))?;
        if Some(identity(&source)?) != stage.selected_images[0] {
            return Err(denied());
        }
        Image::install(
            stage,
            Some("verifier-bin"),
            ("verify.exe", source),
            64 << 20,
            Some(&self.image_digest),
            check,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn bind(
        program: &str,
        args: &[&str],
        entries: &[(&str, Option<&[u8]>)],
    ) -> io::Result<Verifier> {
        let protected =
            BTreeMap::from([(PathBuf::from("日本語/run test.exe"), b"trusted".to_vec())]);
        Verifier::bind(
            program,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &protected,
            entries.iter().map(|(p, b)| (Path::new(p), *b)),
        )
    }

    #[test]
    fn verifier_requires_a_protected_image_and_literal_arguments() {
        let image = r".\日本語\run test.exe";
        let files = [
            ("日本語", None),
            ("日本語/run test.exe", Some(b"trusted".as_slice())),
        ];
        let verifier = Arc::new(bind(image, &["two words", "", "文字"], &files).unwrap());
        assert_eq!(
            verifier.command(),
            r#"".\日本語\run test.exe" "two words" "" "文字""#
        );
        let mut invocation = Invocation::verifier(verifier);
        assert!(invocation.requires_project());
        invocation.allow_project_edits();
        assert!(invocation.layout(Path::new("sub")).is_err());
        let layout = invocation.layout(Path::new("")).unwrap().unwrap();
        assert!(layout.nested && !layout.edit_data && layout.expected.is_some());
        for bad in [
            "verify.exe",
            "argv",
            r#"argv ["./日本語/run test.exe"]"#,
            "cmd",
            "sh",
            r".\run test.exe",
            r".\日本語\RUN TEST.EXE",
            r".\日本語\RUNTE~1.EXE",
            r".\..\run test.exe",
            r".\日本語\run test.exe:alt",
            r".\日本語\run test.exe | sort",
            r".\日本語\run test.exe.",
        ] {
            assert!(bind(bad, &[], &files).is_err(), "{bad}");
        }
        for bad in [
            "path\\",
            "\" \"",
            "\n",
            "\0",
            "%PATH%",
            "x|y",
            "&",
            ">",
            "!x!",
            &"a".repeat(8192),
        ] {
            assert!(bind(image, &[bad], &files).is_err(), "{bad:?}");
        }
        assert!(bind("./日本語/run test.exe", &[], &files).is_ok());
        assert!(bind(image, &[], &files[1..]).is_err());
        assert!(bind(image, &[], &[files[0], (files[1].0, Some(b"changed"))]).is_err());
        for extra in [
            "日本語/RUN TEST.EXE",
            "日本語/run test.exe/child",
            "a/../b",
            "NUL",
            "f~1.txt",
            "name:stream",
        ] {
            assert!(
                bind(image, &[], &[files[0], files[1], (extra, Some(b"extra"))]).is_err(),
                "{extra}"
            );
        }
    }
}
