//! Parse a single command or a two-stage pipeline. A shell command is
//! never built from a program's output or from the parsed arguments.
use super::{
    super::{process::Program, snapshot::Layout},
    Image, git,
};
use std::{ffi::OsString, fs::File, io, path::PathBuf, sync::Arc};

pub enum MediaTool {
    Probe,
    Decode,
}

/// An immutable Windows command. Native utility names are resolved from
/// the system directory by the blocking launch owner.
pub struct Invocation {
    first: Command,
    last: Option<Box<Command>>,
}

// Scripts and checker prompts can contain private data.
impl std::fmt::Debug for Invocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invocation").finish_non_exhaustive()
    }
}

struct Command(Kind);

pub(in crate::appcontainer) struct Pinned {
    pub first: Stage,
    pub last: Option<Stage>,
}

pub(in crate::appcontainer) struct Stage {
    command: Bound,
    image: Image,
    pub input: Option<File>,
}

enum Bound {
    Script(OsString),
    Executable(Vec<OsString>),
    Git(git::Parameters),
}

impl Stage {
    pub fn program(&self) -> Program<'_> {
        match &self.command {
            Bound::Script(script) => Program::Script(&self.image, script),
            Bound::Executable(args) => Program::Executable(&self.image, args),
            Bound::Git(params) => Program::Git(&self.image, params),
        }
    }
}

enum Kind {
    Script(OsString),
    GitDiff(Option<String>),
    Video {
        tool: MediaTool,
        args: Vec<OsString>,
        input: Option<File>,
    },
    Standalone {
        image: PathBuf,
        tool: super::helper::Standalone,
        forbidden: Arc<[PathBuf]>,
        args: Vec<OsString>,
    },
    Utility {
        image: &'static str,
        args: Vec<OsString>,
    },
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a simple command or supported two-stage pipeline with whole, literal arguments",
    )
}

impl Invocation {
    pub fn parse(script: String) -> io::Result<Self> {
        let text = script.trim_start_matches([' ', '\t']);
        if text.is_empty()
            || text.contains(['\0', '\r', '\n'])
            || script.encode_utf16().count() > 8191
        {
            return Err(invalid());
        }
        let Some((producer, consumer)) = split_pipeline(text)? else {
            return Ok(Self {
                first: Command::parse(script)?,
                last: None,
            });
        };
        let producer = producer.trim_matches([' ', '\t']);
        let consumer = consumer.trim_matches([' ', '\t']);
        let first = Command::parse(producer.to_owned())?;
        if matches!(first.0, Kind::Script(_)) {
            let (name, args) = split_name(producer);
            if !["echo", "type", "dir"]
                .iter()
                .any(|word| name.eq_ignore_ascii_case(word))
            {
                return Err(invalid());
            }
            literal_arguments(args)?;
        }
        let last = Command::parse(consumer.to_owned())?;
        match &last.0 {
            Kind::Utility {
                image: "sort.exe",
                args,
            } if args.is_empty() => {}
            // This stage reads the preceding command's bytes, never a
            // file chosen by expanding a shell parameter.
            Kind::Utility {
                image: "findstr.exe",
                args,
            } if args.split_last().is_some_and(|(pattern, switches)| {
                let pattern = pattern.to_string_lossy();
                !pattern.is_empty()
                    && !pattern.starts_with('/')
                    && switches.iter().all(|value| {
                        matches!(
                            value.to_string_lossy().to_ascii_lowercase().as_str(),
                            "/i" | "/n" | "/l" | "/v" | "/r" | "/x"
                        )
                    })
            }) => {}
            _ => return Err(invalid()),
        }
        Ok(Self {
            first,
            last: Some(Box::new(last)),
        })
    }

    /// A trusted user-configured checker receives only the fixed protocol
    /// and standard streams. Its arguments never pass through the shell.
    pub fn checker(image: PathBuf, forbidden: Arc<[PathBuf]>, prompt: String) -> Self {
        Self {
            first: Command(Kind::Standalone {
                image,
                tool: super::helper::Standalone::Checker,
                forbidden,
                args: vec!["check".into(), "--prompt".into(), prompt.into()],
            }),
            last: None,
        }
    }

    /// Explicit application configuration only. A server receives its
    /// document over stdio, with no host project or inherited environment.
    pub fn language_server(image: PathBuf, args: Vec<String>) -> io::Result<Self> {
        crate::installation::local_name(&image)?;
        if !image
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            || args.len() > 256
            || args
                .iter()
                .try_fold(0usize, |size, arg| {
                    if arg.contains('\0') {
                        return None;
                    }
                    size.checked_add(arg.len()).filter(|n| *n <= 30_000)
                })
                .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported language server executable or arguments",
            ));
        }
        Ok(Self {
            first: Command(Kind::Standalone {
                image,
                tool: super::helper::Standalone::LanguageServer,
                forbidden: Arc::from([]),
                args: args.into_iter().map(Into::into).collect(),
            }),
            last: None,
        })
    }

    /// The caller constructs the fixed FFmpeg argument list. Protocol
    /// queries have closed stdin. Probes and decoders use the authorized
    /// seekable file, with no workspace files mounted.
    pub fn video(tool: MediaTool, args: Vec<String>, input: Option<File>) -> Self {
        Self {
            first: Command(Kind::Video {
                tool,
                args: args.into_iter().map(Into::into).collect(),
                input,
            }),
            last: None,
        }
    }

    pub fn git_diff(path: Option<String>) -> Self {
        Self {
            first: Command(Kind::GitDiff(path)),
            last: None,
        }
    }

    pub(in crate::appcontainer) fn layout<'a>(
        &self,
        cwd: &'a std::path::Path,
    ) -> Option<Layout<'a>> {
        match &self.first.0 {
            Kind::Standalone { .. } | Kind::Video { .. } => None,
            Kind::GitDiff(_) => Some(Layout::Repository(cwd)),
            _ => Some(Layout::Workspace(cwd)),
        }
    }

    pub(in crate::appcontainer) fn pin(
        self,
        stage: &mut super::super::stage::Stage,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Pinned> {
        Ok(Pinned {
            first: self.first.pin(stage, workspace, check)?,
            last: self
                .last
                .map(|last| last.pin(stage, workspace, check))
                .transpose()?,
        })
    }
}

fn split_name(text: &str) -> (&str, &str) {
    text.split_at(text.find([' ', '\t']).unwrap_or(text.len()))
}

/// Recognize one unquoted pipe. Standalone builtin commands keep their
/// quoted or escaped bars and conditional OR semantics. They still run
/// only in the child-restricted interpreter.
fn split_pipeline(text: &str) -> io::Result<Option<(&str, &str)>> {
    let mut chars = text.char_indices().peekable();
    let mut quoted = false;
    let mut pipe = None;
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '^' if !quoted => {
                chars.next();
            }
            '|' if !quoted => {
                if chars.next_if(|(_, next)| *next == '|').is_some() {
                    continue;
                }
                if pipe.replace(index).is_some() {
                    return Err(invalid());
                }
            }
            _ => (),
        }
    }
    match pipe {
        Some(at)
            if quoted || text.contains("||") || at == 0 || text[at + 1..].trim().is_empty() =>
        {
            Err(invalid())
        }
        Some(at) => Ok(Some((&text[..at], &text[at + 1..]))),
        None => Ok(None),
    }
}

impl Command {
    fn parse(script: String) -> io::Result<Self> {
        let text = script.trim_start_matches([' ', '\t']);
        let (name, rest) = split_name(text);
        // DIR probes the volume root even for /B. An LPAC can list
        // its working directory but must not acquire rights on that root.
        // Enumerate with a constant FOR command instead. FOR variables
        // expand after command parsing and delayed expansion stays off.
        // No filename or caller-supplied text is interpolated here.
        if name.eq_ignore_ascii_case("dir") {
            let flags = rest.trim_matches([' ', '\t']);
            if flags.is_empty() || flags.eq_ignore_ascii_case("/b") {
                return Ok(Self(Kind::Script(
                    "(for %G in (*) do @echo(%G)&(for /d %G in (*) do @echo(%G)".into(),
                )));
            }
        }
        let Some(image) = ["findstr.exe", "sort.exe", "fc.exe"]
            .into_iter()
            .find(|image| {
                name.eq_ignore_ascii_case(image)
                    || name.eq_ignore_ascii_case(image.trim_end_matches(".exe"))
            })
        else {
            return Ok(Self(Kind::Script(script.into())));
        };
        let args = literal_arguments(rest)?;
        Ok(Self(Kind::Utility { image, args }))
    }

    fn pin(
        self,
        stage: &mut super::super::stage::Stage,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Stage> {
        let mut input = None;
        let (image, command) = match self.0 {
            Kind::Video {
                tool,
                args,
                input: file,
            } => {
                input = file;
                (
                    Image::media(stage, tool, workspace, check)?,
                    Bound::Executable(args),
                )
            }
            Kind::Standalone {
                image,
                tool,
                forbidden,
                args,
            } => (
                Image::standalone(stage, tool, &image, workspace, &forbidden, check)?,
                Bound::Executable(args),
            ),
            Kind::Script(script) => (Image::installed()?, Bound::Script(script)),
            Kind::Utility { image, args } => (Image::system(image)?, Bound::Executable(args)),
            Kind::GitDiff(path) => {
                let params = git::prepare(stage, path.as_deref(), check)?;
                let image = Image::git(stage, check)?;
                stage.cwd = image.path().parent().ok_or_else(crate::denied)?.to_owned();
                (image, Bound::Git(params))
            }
        };
        Ok(Stage {
            image,
            command,
            input,
        })
    }
}

fn literal_arguments(mut text: &str) -> io::Result<Vec<OsString>> {
    // Keep this route free of command expansion, secondary programs,
    // redirections and cmd metacharacters even when they are quoted.
    if text.contains(['%', '!', '^', '&', '|', '<', '>', '(', ')'])
        || text.chars().any(|ch| ch.is_control() && ch != '\t')
    {
        return Err(invalid());
    }
    let mut args = Vec::new();
    loop {
        text = text.trim_start_matches([' ', '\t']);
        if text.is_empty() {
            return Ok(args);
        }
        let arg;
        if let Some(quoted) = text.strip_prefix('"') {
            (arg, text) = quoted.split_once('"').ok_or_else(invalid)?;
            if arg.ends_with('\\') || !(text.is_empty() || text.starts_with([' ', '\t'])) {
                return Err(invalid());
            }
        } else {
            (arg, text) = text.split_at(text.find([' ', '\t']).unwrap_or(text.len()));
            if arg.contains('"') {
                return Err(invalid());
            }
        }
        args.push(OsString::from(arg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_commands_are_pinned_names_with_literal_arguments() {
        let plan =
            Invocation::parse(r#"  FiNdStR.ExE /n "two words" "日本語 dir\data.txt" """#.into())
                .unwrap();
        let Kind::Utility { image, args } = plan.first.0 else {
            panic!("unrecognized utility")
        };
        assert_eq!(image, "findstr.exe");
        assert_eq!(
            args,
            ["/n", "two words", r"日本語 dir\data.txt", ""].map(OsString::from)
        );
        for command in [
            r".\findstr.exe needle",
            "echo hello&&type a",
            "set /p var=",
            "sorter",
            "dir /b",
        ] {
            assert!(matches!(
                Invocation::parse(command.into()).unwrap().first.0,
                Kind::Script(_)
            ));
        }
    }

    #[test]
    fn direct_syntax_never_falls_back_to_interpreting_ambiguous_arguments() {
        for arg in [
            r#""a"b"#,
            r#""a\""#,
            r#""unfinished"#,
            "a>b",
            "<b",
            "a|b",
            "a&&b",
            "%PATH%",
            "!value!",
            "^x",
            "(arg)",
            "a\nb",
            "a\0b",
        ] {
            assert!(Invocation::parse(format!("sort {arg}")).is_err(), "{arg}");
        }
    }

    #[test]
    fn pipelines_bind_exactly_two_commands_and_no_expansion_or_conditional() {
        for command in [
            "type data.txt | sort",
            "dir /b|findstr /i txt",
            r#"findstr abc "a file.txt" | sort.exe"#,
            "echo あ | findstr /n あ",
        ] {
            let plan = Invocation::parse(command.into()).unwrap();
            assert!(plan.last.is_some());
        }
        for command in [
            "type foo |",
            "|sort",
            "dir|sort|sort",
            "type f || echo a | sort",
            "echo a | cmd",
            "type f | findstr /g:afile",
            "dir | findstr mark file.txt",
            "dir | sort >out",
            "type %x% | sort",
            "echo x&echo y|sort",
            "dir|sort <foo",
            "unknown|sort",
            "dir|sort /o out",
            r#"echo x|"bad"#,
        ] {
            assert!(Invocation::parse(command.into()).is_err(), "{command}");
        }
        for cmd in [r#"echo "plain|text""#, "echo a^|b", "type f || echo no"] {
            assert!(Invocation::parse(cmd.into()).unwrap().last.is_none());
        }
    }
}
