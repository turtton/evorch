//! Parse a single command or a bounded pipeline. A shell command is
//! never built from a program's output or from the parsed arguments.
use super::{
    super::{
        process::Program,
        snapshot::{Layout, Scope},
    },
    Image, git, portable,
    search::{Arguments, Search},
};
use std::{ffi::OsString, fs::File, io, path::PathBuf, sync::Arc};

mod verifier;
pub use verifier::Verifier;

pub enum MediaTool {
    Probe,
    Decode,
}

/// An immutable Windows command. Native utility names are resolved from
/// the system directory by the blocking launch owner.
pub struct Invocation {
    first: Command,
    tail: Vec<Command>,
    edit_data: bool,
    cargo_offline: bool,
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
    pub requires_pipes: bool,
    pub tail: Vec<Stage>,
}

pub(in crate::appcontainer) struct Stage {
    command: Bound,
    image: Image,
    pub input: Option<File>,
}

enum Bound {
    Script(OsString),
    Executable(Vec<OsString>),
    Git(Vec<OsString>),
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
    Verifier(Arc<Verifier>),
    Portable {
        alias: portable::Alias,
        args: Vec<OsString>,
    },
    Script(OsString),
    // Only a tagged prelaunch copy failure can attach a target directory pin.
    Git(git::Operation, Option<File>),
    Search(Search, Arguments),
    WorkspaceExecutable {
        image: PathBuf,
        args: Vec<OsString>,
    },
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
        "expected a simple command or pipeline of up to four commands with whole, literal arguments",
    )
}

impl Invocation {
    /// Accept a JSON argv only on a direct isolated shell request.
    /// Replay and typed verifiers keep their existing command grammar.
    pub fn shell(script: String) -> io::Result<Self> {
        Self::parse_command(script, true)
    }

    pub fn parse(script: String) -> io::Result<Self> {
        Self::parse_command(script, false)
    }

    fn parse_command(script: String, shell: bool) -> io::Result<Self> {
        let text = script.trim_start_matches([' ', '\t']);
        if text.is_empty()
            || text.contains(['\0', '\r', '\n'])
            || script.encode_utf16().count() > 8191
        {
            return Err(invalid());
        }
        let (first, mut suffix) = Command::stage(&script, shell, false)?;
        // Git snapshots can include separately authorized common metadata.
        // Every consumer, even after another filter, must be a fixed stdin
        // filter. Keep caller-registered programs off that snapshot.
        let allow_argv = shell && !matches!(first.0, Kind::Git(..));
        let mut tail = Vec::new();
        while !suffix.is_empty() {
            if tail.len() + 1 >= crate::job::JobSession::MAX_PIPELINE_STAGES {
                return Err(invalid());
            }
            let next = suffix.strip_prefix('|').ok_or_else(invalid)?;
            let (consumer, rest) = Command::stage(next, allow_argv, true)?;
            tail.push(consumer);
            suffix = rest;
        }
        let plan = Self {
            first,
            tail,
            edit_data: false,
            cargo_offline: false,
        };
        // Check the entire pipeline. An intervening filter never makes
        // executable project files available to a data-only alias or
        // broadens the selection of a search producer.
        let consumer = plan.has_project_consumer();
        if (consumer && matches!(plan.first.0, Kind::Search(..) | Kind::Git(..)))
            || (consumer || matches!(plan.first.0, Kind::WorkspaceExecutable { .. }))
                && plan.data_only()
        {
            return Err(invalid());
        }
        Ok(plan)
    }

    /// The only extra setting admitted to the isolated environment.
    pub fn replay(script: String) -> io::Result<Self> {
        let mut invocation = Self::parse(script)?;
        invocation.cargo_offline = true;
        Ok(invocation)
    }

    pub fn verifier(plan: Arc<Verifier>) -> Self {
        Self {
            first: Command(Kind::Verifier(plan)),
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
        }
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
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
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
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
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
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
        }
    }

    /// Validate the relative directory with the same component rules as
    /// a Git path filter. Neither can traverse the repository metadata.
    pub fn git_cwd(cwd: &std::path::Path) -> io::Result<PathBuf> {
        git::resolve(PathBuf::new(), cwd)
    }

    pub fn git_diff(path: Option<String>) -> Self {
        Self {
            first: Command(Kind::Git(
                git::Operation::Diff {
                    source: crate::git_patch::Source::Worktree { no_renames: false },
                    output: crate::git_patch::Output::Patch,
                    path,
                },
                None,
            )),
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
        }
    }

    /// One whole-clone measurement. This is never a shell command,
    /// a path-filtered Git query or a writable project view.
    pub fn measure_replay(baseline: crate::measurement::Baseline) -> Self {
        Self {
            first: Command(Kind::Git(git::Operation::Measure(baseline), None)),
            tail: Vec::new(),
            edit_data: false,
            cargo_offline: false,
        }
    }

    /// Enable edits to existing staged project data. The sandbox owner
    /// supplies this only for a writable project shell. Typed helpers and
    /// the repository view never receive the data-file grant.
    pub fn allow_project_edits(&mut self) {
        self.edit_data = !self.data_only()
            && !self.has_project_consumer()
            && matches!(
                self.first.0,
                Kind::Script(_) | Kind::WorkspaceExecutable { .. }
            );
    }

    fn uses_search(&self) -> bool {
        std::iter::once(&self.first)
            .chain(&self.tail)
            .any(|item| matches!(item.0, Kind::Search(..)))
    }

    fn has_project_consumer(&self) -> bool {
        self.tail
            .iter()
            .any(|item| matches!(item.0, Kind::WorkspaceExecutable { .. }))
    }

    // Never grant execution on project files merely to check them.
    fn data_only(&self) -> bool {
        matches!(self.first.0, Kind::Verifier(_))
            || std::iter::once(&self.first)
                .chain(&self.tail)
                .any(|item| matches!(item.0, Kind::Portable { .. }))
    }

    /// Typed project checks use ordinary pipes, never a terminal.
    pub fn requires_pipes(&self) -> bool {
        self.data_only() || self.has_project_consumer() || matches!(self.first.0, Kind::Git(..))
    }

    /// Keep project binaries, Git and bundled search commands out
    /// of attachment and external read grants, even in a pipeline.
    pub fn requires_project(&self) -> bool {
        self.requires_pipes()
            || matches!(self.first.0, Kind::WorkspaceExecutable { .. })
            || self.uses_search()
    }

    /// Only ordinary read-only Git queries may request a separate, explicitly
    /// allowed common directory. Replay is always confined to its inputs.
    pub fn ordinary_git(&self) -> bool {
        !self.cargo_offline && self.git_checkout()
    }

    // Replay measurement uses only the reconstructed standalone repository.
    pub(in crate::appcontainer) fn git_checkout(&self) -> bool {
        matches!(&self.first.0, Kind::Git(operation, _) if !matches!(operation, git::Operation::Measure(_)))
    }

    pub(in crate::appcontainer) fn branch_status(&self) -> bool {
        matches!(&self.first.0, Kind::Git(git::Operation::Status(options), _) if options.branch)
    }

    pub(in crate::appcontainer) fn layout<'a>(
        &'a self,
        cwd: &'a std::path::Path,
    ) -> io::Result<Option<Layout<'a>>> {
        let image = match &self.first.0 {
            Kind::Standalone { .. } | Kind::Video { .. } => return Ok(None),
            Kind::WorkspaceExecutable { image, .. } => Some(image.as_path()),
            Kind::Verifier(plan) if cwd.as_os_str().is_empty() => Some(plan.image.as_path()),
            Kind::Verifier(_) => return Err(invalid()),
            Kind::Git(git::Operation::Measure(_), _) if !cwd.as_os_str().is_empty() => {
                return Err(invalid());
            }
            _ => None,
        };
        let mut images = super::super::stage::ImageSlots::default();
        images[0] = image;
        for (offset, command) in self.tail.iter().enumerate() {
            if let Kind::WorkspaceExecutable { image, .. } = &command.0 {
                *images.get_mut(offset + 1).ok_or_else(invalid)? = Some(image.as_path());
            }
        }
        let expected = match &self.first.0 {
            Kind::Verifier(plan) => Some(&plan.expected),
            _ => None,
        };
        Ok(Some(Layout {
            linked: None,
            expected,
            cwd,
            images,
            edit_data: self.edit_data,
            create: match &self.first.0 {
                Kind::Script(script) if self.edit_data && self.tail.is_empty() => {
                    script.to_str().and_then(new_output)
                }
                _ => None,
            },
            data_only: self.data_only(),
            nested: self.cargo_offline || self.requires_pipes() || self.uses_search(),
            scope: match &self.first.0 {
                Kind::Search(_, args) => Scope::search(cwd, &args.roots),
                Kind::Git(operation, pin) if operation.can_omit_target() && !inside_target(cwd) => {
                    Scope::Worktree(pin.as_ref())
                }
                Kind::Git(_, Some(_)) => return Err(invalid()),
                Kind::Git(operation, None) if operation.metadata_only() => Scope::GitMetadata(cwd),
                Kind::Git(
                    git::Operation::Diff {
                        path: Some(path), ..
                    },
                    None,
                ) => {
                    let target = git::resolve(cwd.to_owned(), std::path::Path::new(path))?;
                    if target.as_os_str().is_empty() {
                        Scope::Full
                    } else {
                        Scope::Git {
                            cwd: Some(cwd),
                            target: Some(target),
                        }
                    }
                }
                _ => Scope::Full,
            },
        }))
    }

    pub(in crate::appcontainer) fn omit_target(&mut self, pin: File) -> io::Result<()> {
        match &mut self.first.0 {
            Kind::Git(operation, slot @ None) if operation.can_omit_target() => {
                *slot = Some(pin);
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    pub(in crate::appcontainer) fn pin(
        self,
        stage: &mut super::super::stage::Stage,
        workspace: (u64, u64),
        preparation: &mut (impl crate::appcontainer::Preparation + ?Sized),
    ) -> io::Result<Pinned> {
        stage.cargo_offline = self.cargo_offline;
        let mut budget = portable::Budget::new();
        Ok(Pinned {
            requires_pipes: self.requires_pipes(),
            first: self
                .first
                .pin(stage, workspace, 0, &mut budget, preparation)?,
            tail: self
                .tail
                .into_iter()
                .enumerate()
                .map(|(index, command)| {
                    preparation.check()?;
                    command.pin(stage, workspace, index + 1, &mut budget, preparation)
                })
                .collect::<io::Result<_>>()?,
        })
    }
}

fn inside_target(cwd: &std::path::Path) -> bool {
    cwd.iter()
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case("target"))
}

// Infer only an unconditional, literal echo redirection. This recognizes
// the name of a possible new output. It never rewrites the cmd script.
fn new_output(script: &str) -> Option<&std::path::Path> {
    let (verb, rest) = split_name(script.trim_start_matches([' ', '\t']));
    if !verb.eq_ignore_ascii_case("echo")
        || rest.contains(['%', '!', '^', '&', '|', '<', '(', ')'])
        || rest.chars().any(|ch| ch.is_control() && ch != '\t')
    {
        return None;
    }
    let (body, target) = rest.split_once('>')?;
    // A digit immediately before > can select a different descriptor.
    if body.ends_with(|c: char| c.is_ascii_digit()) || body.contains('"') {
        return None;
    }
    let text = body.trim();
    if text.is_empty()
        || ["on", "off", "/?"]
            .iter()
            .any(|v| text.eq_ignore_ascii_case(v))
    {
        return None;
    }
    let target = target
        .strip_prefix('>')
        .unwrap_or(target)
        .trim_matches([' ', '\t']);
    let name = if let Some(quoted) = target.strip_prefix('"') {
        quoted.strip_suffix('"')?
    } else if !target.contains([' ', '\t']) {
        target
    } else {
        return None;
    };
    crate::relative::check_long_name(name).ok()?;
    Some(std::path::Path::new(name))
}

fn split_name(text: &str) -> (&str, &str) {
    text.split_at(text.find([' ', '\t']).unwrap_or(text.len()))
}

/// Stop at the next unquoted pipe in an ordinary command. Never scan
/// past it because the next stage may have its own JSON quoting rules.
fn ordinary_stage(text: &str, consumer: bool) -> io::Result<(&str, &str)> {
    let mut chars = text.char_indices().peekable();
    let mut quoted = false;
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
                let (stage, suffix) = text.split_at(index);
                if stage.contains("||") {
                    return Err(invalid());
                }
                return Ok((stage.trim_matches([' ', '\t']), suffix));
            }
            _ => (),
        }
    }
    if !consumer {
        // Keep standalone scripts verbatim, including conditional OR.
        return Ok((text, ""));
    }
    if quoted || text.contains("||") {
        return Err(invalid());
    }
    Ok((text.trim_matches([' ', '\t']), ""))
}

impl Command {
    fn stage(script: &str, shell: bool, consumer: bool) -> io::Result<(Self, &str)> {
        let text = script.trim_start_matches([' ', '\t']);
        let (name, rest) = split_name(text);
        if name.eq_ignore_ascii_case("argv") {
            if !shell {
                return Err(invalid());
            }
            return Self::direct(rest);
        }
        if text
            .get(..4)
            .is_some_and(|part| part.eq_ignore_ascii_case("argv"))
            && text[4..].starts_with(['[', '"', '&', '|', '<', '>'])
        {
            return Err(invalid());
        }
        let (stage, suffix) = ordinary_stage(script, consumer)?;
        if stage.is_empty() {
            return Err(invalid());
        }
        if consumer {
            return Ok((Self::consumer(stage)?, suffix));
        }
        let cmd = Self::parse(stage, false)?;
        if !suffix.is_empty() {
            match &cmd.0 {
                // Replay and verifier parsing keep the standalone grammar.
                Kind::Git(..) if !shell => return Err(invalid()),
                Kind::Script(_) => {
                    let (name, args) = split_name(stage);
                    if !["echo", "type", "dir"]
                        .iter()
                        .any(|word| name.eq_ignore_ascii_case(word))
                    {
                        return Err(invalid());
                    }
                    literal_arguments(args)?;
                }
                _ => (),
            }
        }
        Ok((cmd, suffix))
    }

    fn direct(rest: &str) -> io::Result<(Self, &str)> {
        let error = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected argv followed by a JSON array of strings beginning with ./path/to/program.exe or @tool",
            )
        };
        // Decode exactly one array before looking for shell operators.
        // Pipes and escaped quotes in JSON remain literal argv bytes.
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Vec<String>>();
        let words = stream.next().ok_or_else(error)?.map_err(|_| error())?;
        let suffix = rest[stream.byte_offset()..].trim_matches([' ', '\t']);
        if words.is_empty() || words.len() > 257 || words.iter().any(|arg| arg.contains('\0')) {
            return Err(error());
        }
        // The whole input has already been bounded. No expansion or
        // splitting after decoding, even for empty strings and pipes.
        // The launch checks the final, quoted UTF-16 length as well.
        let first = if let Some(alias) = words[0].strip_prefix('@') {
            let alias = portable::Alias::parse(alias)?;
            Command(Kind::Portable {
                alias,
                args: words.into_iter().skip(1).map(OsString::from).collect(),
            })
        } else {
            Command::project(words.into_iter().map(OsString::from))?
        };
        Ok((first, suffix))
    }

    fn project(mut words: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let program = words.next().ok_or_else(invalid)?;
        let name = program.to_str().ok_or_else(invalid)?;
        let relative = name
            .strip_prefix(r".\")
            .or_else(|| name.strip_prefix("./"))
            .ok_or_else(invalid)?;
        let mut image = PathBuf::new();
        for part in relative.split(['/', '\\']) {
            crate::relative::check_name(part).map_err(|_| invalid())?;
            image.push(part);
        }
        if !image
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid());
        }
        Ok(Self(Kind::WorkspaceExecutable {
            image,
            args: words.collect(),
        }))
    }

    fn consumer(consumer: &str) -> io::Result<Self> {
        let stage = Self::parse(consumer, true)?;
        match &stage.0 {
            Kind::Search(Search::Ripgrep, _) => {}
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
        Ok(stage)
    }

    fn parse(script: &str, filter: bool) -> io::Result<Self> {
        let text = script.trim_start_matches([' ', '\t']);
        let start = text.strip_prefix('"').unwrap_or(text);
        if start.starts_with(r".\") || start.starts_with("./") {
            return Self::project(literal_arguments(text)?.into_iter());
        }
        let (name, rest) = split_name(text);
        if name.eq_ignore_ascii_case("git") || name.eq_ignore_ascii_case("git.exe") {
            // This is a closed set of operations. Only validated data can
            // reach the worker. A host Git is never launched.
            if filter {
                return Err(invalid());
            }
            let text = rest.trim_matches([' ', '\t']);
            let operation = match split_name(text) {
                // Only this typed parser accepts a literal ^2 on a commit.
                // It rejects carets in paths and never passes text to cmd.exe.
                ("diff", args) => git::Operation::diff(&argument_words(args)?)?,
                ("show", args) => git::Operation::show(&literal_arguments(args)?)?,
                ("ls-files", args) => git::Operation::list_files(&literal_arguments(args)?)?,
                ("rev-parse" | "branch" | "log", _) => git::Operation::Head(
                    crate::git_head::Query::parse(text).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput,
                            "use git rev-parse HEAD, git rev-parse --short HEAD~1, git branch --show-current or git log -5 --oneline")
                    })?,
                ),
                _ => git::Operation::Status(crate::git_status::Options::parse(text).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput,
                        "use git diff, git ls-files or git status --short")
                })?),
            };
            return Ok(Self(Kind::Git(operation, None)));
        }
        if let Some(tool) = Search::resolve(name) {
            let args = tool.arguments(&literal_arguments(rest)?, filter)?;
            return Ok(Self(Kind::Search(tool, args)));
        }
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
        slot: usize,
        budget: &mut portable::Budget,
        preparation: &mut (impl crate::appcontainer::Preparation + ?Sized),
    ) -> io::Result<Stage> {
        let check = &mut || preparation.check();
        let mut input = None;
        let (image, command) = match self.0 {
            Kind::Portable { alias, args } => (
                alias.install(stage, slot, budget, preparation)?,
                Bound::Executable(args),
            ),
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
            Kind::Verifier(plan) => (
                plan.install(stage, check)?,
                Bound::Executable(plan.args.clone()),
            ),
            Kind::WorkspaceExecutable { image, args } => (
                Image::workspace(stage, slot, &image)?,
                Bound::Executable(args),
            ),
            Kind::Search(tool, args) => (
                tool.pin(stage, workspace, slot, check)?,
                Bound::Executable(args.argv),
            ),
            Kind::Script(script) => (Image::installed()?, Bound::Script(script)),
            Kind::Utility { image, args } => (Image::system(image)?, Bound::Executable(args)),
            Kind::Git(operation, pin) => {
                let args = operation.prepare(stage, pin)?;
                let image = Image::git(stage, workspace, check)?;
                stage.cwd = image.path().parent().ok_or_else(crate::denied)?.to_owned();
                (image, Bound::Git(args))
            }
        };
        Ok(Stage {
            image,
            command,
            input,
        })
    }
}

fn literal_arguments(text: &str) -> io::Result<Vec<OsString>> {
    if text.contains('^') {
        return Err(invalid());
    }
    argument_words(text)
}

fn argument_words(mut text: &str) -> io::Result<Vec<OsString>> {
    // Reject expansions, secondary commands and redirections even when quoted.
    if text.contains(['%', '!', '&', '|', '<', '>', '(', ')'])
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
    fn only_a_single_literal_echo_can_request_a_new_project_file() {
        for (cmd, wanted) in [
            ("echo data>out.txt", "out.txt"),
            (
                r#" ECHO hello world >>"日本語 notes.txt""#,
                "日本語 notes.txt",
            ),
        ] {
            assert_eq!(new_output(cmd), Some(std::path::Path::new(wanted)));
            let mut invocation = Invocation::parse(cmd.into()).unwrap();
            let target = |cmd: &Invocation| {
                cmd.layout(std::path::Path::new(""))
                    .unwrap()
                    .unwrap()
                    .create
                    .map(std::path::Path::to_owned)
            };
            assert_eq!(target(&invocation), None);
            invocation.allow_project_edits();
            assert_eq!(target(&invocation), Some(PathBuf::from(wanted)));
        }
        for cmd in [
            "echo>out.txt",
            "echo   >out.txt",
            "echo on >out.txt",
            "echo OFF>out.txt",
            "echo /?>out.txt",
            "echo muted 2>out.txt",
            "echo x1>>out.txt",
            "echo a>out.txt>other.txt",
            "echo a>>>out.txt",
            "echo %HOME%>out.txt",
            "echo a>!name!.txt",
            "echo x^>out.txt",
            "echo a >out.txt && echo b",
            "echo a | sort>out.txt",
            "echo (a)>out.txt",
            "type in.txt>out.txt",
            "echo a>sub/out.txt",
            "echo a>../out.txt",
            "echo a>foo:out.txt",
            "echo a>COM1.txt",
            "echo a>LONGNA~1.txt",
            "echo a>one name.txt",
            "echo a>\"broken.txt",
            "echo a>\"a.txt\" extra",
            "echo a>\"a.txt\"\"b.txt\"",
        ] {
            assert!(new_output(cmd).is_none(), "{cmd}");
        }
    }

    #[test]
    fn git_shell_commands_are_read_only_project_operations() {
        for script in [
            "git diff",
            "git diff --cached",
            "git diff --name-only",
            "git diff --name-status HEAD",
            "git diff HEAD --name-only -- src",
            "git diff HEAD~1 HEAD",
            "git diff HEAD^2 HEAD",
            "git diff --name-only HEAD~99^2 HEAD -- directory",
            r#"git diff --stat --minimal "HEAD~2^2" HEAD"#,
            "git diff HEAD~1",
            "git diff --cached HEAD",
            "git diff --name-status --cached HEAD~20 -- src",
            "git diff --no-renames HEAD~100 -- src",
            "git diff --staged --no-renames HEAD~1",
            "git diff --no-renames HEAD~2 HEAD -- src",
            "git diff --name-only HEAD~100 HEAD",
            "git diff --name-status --no-renames HEAD~1 HEAD -- ./src",
            "git diff --cached --name-status --no-renames -- src/lib.rs",
            "git diff --shortstat",
            "git diff --stat",
            "git diff --stat --minimal --no-renames HEAD -- ./src",
            "git diff --minimal --cached --stat HEAD~1",
            "git diff --numstat --minimal",
            "git diff --minimal --cached --shortstat HEAD~1",
            "git diff --no-renames --numstat HEAD -- ./src",
            "git diff --numstat --cached HEAD~2",
            "git diff --shortstat HEAD~1 HEAD",
            "git diff --name-only --staged",
            "git diff HEAD",
            "git diff HEAD -- .",
            "git diff --no-renames HEAD -- ./src",
            "git diff --staged",
            "git diff -- path",
            "git diff --no-renames -- ./src",
            "git diff --cached -- .",
            r#"git diff --staged --no-renames -- "sub folder/例.txt""#,
            r"git diff --no-renames --cached -- src\lib.rs",
            "git ls-files",
            "git ls-files -s",
            "git ls-files -u",
            "git ls-files --stage",
            "git ls-files --unmerged",
            "git show :path",
            "git show :0:./ok",
            "git show :1:foo",
            r#"git show ":2:./foo bar""#,
            "git show :3:sub/変更.txt",
            "git rev-parse HEAD",
            "git branch --show-current",
            "Git.exe  rev-parse\t HEAD ",
            "git rev-parse --verify HEAD",
            "git rev-parse HEAD~1",
            "git rev-parse --short HEAD",
            "git rev-parse --verify HEAD~100",
            "git rev-parse --short HEAD~2",
            "git show HEAD~1:path",
            r#"git show "HEAD~100:./src/例 2.rs""#,
            "git log -1 --format=%H",
            "git log --oneline -10",
            "git log -n 1 --format=%B",
            "git log --first-parent --format=%s -n3",
            "git log --max-count=100 --format=oneline",
            "git show HEAD:src/main.rs",
            "git show HEAD:./file",
            r#"Git.exe show "HEAD:./sub folder/変更.txt""#,
            "git status --short --untracked-files=all",
            "git status --short --branch",
            "git status -sb",
            "git status --porcelain -b -uno",
            "git status -s",
            "git status --porcelain",
            "  GIT.EXE\tls-files  ",
        ] {
            let mut invocation = Invocation::parse(script.into()).unwrap();
            assert!(invocation.requires_project() && invocation.requires_pipes());
            invocation.allow_project_edits();
            assert!(!invocation.edit_data);
            assert!(matches!(invocation.first.0, Kind::Git(..)));
        }
        for script in [
            "git status --porcelain=v1 --untracked-files=all -z",
            "git status --short --untracked-files=all | sort",
            "git status --short --untracked-files=all && echo unsafe",
            "git rev-parse",
            "git rev-parse HEAD~",
            "git rev-parse HEAD~0",
            "git rev-parse HEAD~01",
            "git rev-parse HEAD~+1",
            "git rev-parse HEAD~1~1",
            "git rev-parse HEAD~101",
            "git rev-parse --short HEAD~1 HEAD",
            "git rev-parse --short --verify HEAD",
            "git rev-parse --short=7 HEAD",
            "git show",
            "git show HEAD",
            "git ls-files -s -u",
            "git ls-files --stage sub/",
            "git ls-files --unmerged | sort",
            "git ls-files --others",
            "git show :",
            "git show :0:",
            "git show :0:./",
            "git show :02:path",
            "git show :4:path",
            "git show :2:.git/HEAD",
            "git show :3:../outside",
            "git show :2:./../file",
            "git show :./file extra",
            "git show :path >out",
            "git show :2:./file | findstr x",
            "git show HEAD:",
            "git show HEAD:./",
            "git show HEAD:.",
            "git show HEAD:././file",
            "git show HEAD:../other",
            "git show HEAD:src/../other",
            "git show HEAD:src//file",
            "git show HEAD:src/",
            "git show HEAD:/file",
            r"git show HEAD:src\file",
            "git show HEAD:.Git/HEAD",
            "git show HEAD:C:/file",
            "git show HEAD:src/file:stream",
            "git show HEAD:NUL.txt",
            "git show HEAD:PROGRA~1/test",
            "git show HEAD:*.rs",
            "git show HEAD~0:path",
            "git show HEAD~01:path",
            "git show HEAD~101:path",
            "git show HEAD^2:path",
            "git show HEAD~1:./../file",
            "git show HEAD~1:.git/config",
            "git show head:path",
            "git show HEAD:path --more",
            "git show --textconv HEAD:path",
            "git show HEAD:path | sort",
            "git show HEAD:path >out",
            "git rev-parse --verify HEAD:path",
            "git log --oneline",
            "git log --oneline -n",
            "git log -0 --oneline",
            "git log -101 --oneline",
            "git log -1 -2 --oneline",
            "git log -1 --first-parent --first-parent --oneline",
            "git log -1 --oneline --format=%s",
            "git log -1 --format=%TEMP%",
            "git log -1 --format=%H%x00",
            "git log -1 --format=%H | sort",
            "git log -1 --format=%B >out",
            "git log -1 --format=%s HEAD~1",
            "git log -n1 --format=%s -- path",
            "git log -1 --exec echo",
            "git log -1 --pretty=%s",
            "git rev-parse --abbrev-ref HEAD",
            "git rev-parse HEAD | sort",
            "git rev-parse HEAD && echo error",
            "git branch -d main",
            "git branch --show-current main",
            "git branch --show-current >file",
            "echo x | git branch --show-current",
            "git diff --name-status --name-status",
            "git diff --numstat --name-only",
            "git diff --shortstat --numstat",
            "git diff --minimal",
            "git diff --minimal --name-only",
            "git diff --minimal --minimal --numstat",
            "git diff --shortstat --shortstat",
            "git diff --stat=75",
            "git diff --stat --numstat",
            "git diff --stat --name-status",
            "git diff --stat --stat",
            "git diff --stat --cached --ignore-submodules=all",
            "git diff --numstat --cached --ignore-submodules=all",
            "git diff --cached --shortstat --ignore-submodules=all",
            "git diff --numstat -z",
            "git diff --numstat --diff-algorithm=minimal",
            "git diff --diff-numstat",
            "git diff --cached --ignore-submodules=all",
            "git diff --ignore-submodules=all --name-only",
            "git diff --ignore-submodules=all --name-only HEAD",
            "git diff --staged --name-only --ignore-submodules",
            "git diff --cached --name-status --ignore-submodules=dirty",
            "git diff --cached --name-only --ignore-submodules=all --ignore-submodules=all",
            "git status -s --ignore-submodules=all",
            "git diff --cached --name-status --name-only",
            "git diff --name-only HEAD --name-only",
            "git diff --name-only --patch",
            "git diff --name-status -z",
            "git diff --name-only | sort",
            "git diff --diff-name-only",
            "git diff --cached HEAD HEAD",
            "git diff --cached --name-only --ignore-submodules=all HEAD",
            "git diff --cached HEAD~0",
            "git diff HEAD --staged",
            "git diff HEAD --no-renames",
            "git diff HEAD HEAD",
            "git diff HEAD HEAD~1",
            "git diff HEAD~1 HEAD~2",
            "git diff HEAD~1 HEAD HEAD",
            "git diff HEAD~1..HEAD",
            "git diff HEAD~0 HEAD",
            "git diff HEAD~01 HEAD",
            "git diff HEAD~101 HEAD",
            "git diff HEAD~100^2 HEAD",
            "git diff HEAD^2",
            "git diff --cached HEAD^2 HEAD",
            "git diff HEAD^1 HEAD",
            "git diff HEAD^02 HEAD",
            "git diff HEAD^2^2 HEAD",
            "git diff HEAD^2~1 HEAD",
            "git diff HEAD~1^2 HEAD^2",
            "git diff HEAD^2 HEAD -- src^name",
            "git diff HEAD^2 HEAD -- HEAD^2",
            r#"git diff -- "HEAD^2""#,
            "git diff HE^AD~1 HEAD",
            "git diff HEAD^2 HEAD ^| sort",
            "git diff HEAD^2 HEAD ^& echo bad",
            "git rev-parse HEAD^2",
            "git ls-files ^2",
            "git diff HEAD~1 HEAD --no-renames",
            "git diff --cached HEAD~1 HEAD",
            "git diff HEAD~1 HEAD -- .git",
            "git diff HEAD~1 HEAD | sort",
            "git diff HEAD~1 --cached",
            "git diff HEAD~1 --no-renames",
            "git diff HEAD -- ../outside",
            "git diff HEAD -- src/*.rs",
            "git diff HEAD -- .git",
            "git diff HEAD | sort",
            "git diff --staged | sort",
            "git --cached",
            "git diff > patch",
            "git diff --",
            r#"git diff -- """#,
            "git diff -- one two",
            "git diff --cached --staged",
            "git diff --no-renames --no-renames",
            "git diff --cached -- ../outside",
            "git diff -- ./src/../file",
            "git diff -- .GIT/config",
            r"git diff -- src\GitFil~1",
            "git diff -- src/*.rs",
            "git diff -- path[12]",
            "git diff -- :!excluded",
            "git diff -- :(top)path",
            "git diff -- path:stream",
            "git diff -- C:/project/file",
            "git diff -- /project/file",
            "git diff -- %FILE%",
            "git diff -- name | sort",
            "git diff path",
            "git diff || echo bad",
            "git diff | sort",
            "echo x | git ls-files",
            "git ls-files && type secret",
            "git -c core.pager=helper diff",
            "git --measure-replay",
            "git --list-files",
            "git.exe update-index",
            "git %COMMAND%",
        ] {
            assert!(Invocation::parse(script.into()).is_err(), "{script}");
        }
    }

    #[test]
    fn shell_git_filters_preserve_the_producers_read_only_grant() {
        use std::path::Path;
        let cwd = Path::new("nested");
        for producer in [
            "git ls-files",
            "git show :2:./file",
            "git log -1 --format=%s",
            "git.exe rev-parse HEAD",
            "git diff --cached --name-only",
            "git diff HEAD~1 HEAD --name-status",
            "git status --short",
            "git diff HEAD",
            "git diff -- src",
        ] {
            let text = format!("{producer} | rg src - | findstr /i line | sort");
            assert!(Invocation::parse(text.clone()).is_err());
            assert!(Invocation::replay(text.clone()).is_err());
            let mut plan = Invocation::shell(text).unwrap();
            plan.allow_project_edits();
            assert_eq!(plan.tail.len(), 3);
            assert!(plan.ordinary_git() && plan.requires_project() && plan.requires_pipes());
            let layout = plan.layout(cwd).unwrap().unwrap();
            assert!(
                !layout.edit_data
                    && layout.images.iter().all(Option::is_none)
                    && layout.create.is_none()
            );
            match producer {
                "git diff -- src" => assert!(
                    matches!(layout.scope, Scope::Git {cwd: Some(base), target: Some(target)}
                    if base == cwd && target == cwd.join("src"))
                ),
                "git diff HEAD" | "git status --short" => {
                    assert!(matches!(layout.scope, Scope::Worktree(None)));
                }
                _ => assert!(
                    matches!(layout.scope, Scope::GitMetadata(dir) if dir == cwd),
                    "{producer}"
                ),
            }
        }
        for tail in [
            r#"argv ["@local-rg","HEAD",".git/config"]"#,
            r#"argv ["./tool.exe"]"#,
            r".\tool.exe",
            "git log -1 --oneline",
            "type input.txt",
            "findstr pattern input.txt",
            "findstr /f:list pattern",
            "sort input.txt",
            "rg src",
            "rg src - input.txt",
            "rg --files -",
            "fd src -",
            "sort >log",
            "sort && type input.txt",
        ] {
            for prefix in ["", "sort | ", "rg src - | sort | "] {
                let text = format!("git ls-files | {prefix}{tail}");
                assert!(Invocation::shell(text.clone()).is_err(), "{text}");
            }
        }
        for text in [
            "git status --short | sort | sort | sort | sort",
            "git commit | sort",
            "git diff || type input.txt | sort",
            "type input.txt | git ls-files",
        ] {
            assert!(Invocation::shell(text.into()).is_err(), "{text}");
        }
    }

    #[test]
    fn only_cached_name_reports_can_omit_the_entire_worktree_for_a_diff() {
        let cwd = std::path::Path::new("nested");
        for (command, metadata) in [
            ("git diff --name-only --staged", true),
            ("git diff --cached --name-status -- src", true),
            (
                "git diff --ignore-submodules=all --staged --name-only",
                true,
            ),
            (
                "git diff --cached --no-renames --name-status --ignore-submodules=all -- src",
                true,
            ),
            ("git diff --cached", false),
            ("git diff --name-status HEAD", false),
            ("git diff --name-only -- src", false),
            ("git diff --name-only", false),
        ] {
            let plan = Invocation::parse(command.to_owned()).unwrap();
            let scope = plan.layout(cwd).unwrap().unwrap().scope;
            assert_eq!(
                matches!(scope, Scope::GitMetadata(dir) if dir == cwd),
                metadata,
                "{command}"
            );
        }
    }

    #[test]
    fn literal_argv_splits_filters_only_after_the_array() {
        let cmd = r#"argv ["./x.exe","a\"b", "二]|sort", "||", "", "x\\", "%TEMP%"]|findstr /i x | sort | sort"#;
        assert!(Invocation::replay(cmd.into()).is_err());
        let mut plan = Invocation::shell(cmd.into()).unwrap();
        let Kind::WorkspaceExecutable { args, .. } = &plan.first.0 else {
            panic!()
        };
        assert_eq!(args, &["a\"b", "二]|sort", "||", "", "x\\", "%TEMP%"]);
        assert_eq!(plan.tail.len(), 3);
        plan.allow_project_edits();
        assert!(plan.requires_project() && plan.edit_data && !plan.data_only());
    }

    #[test]
    fn consecutive_aliases_preserve_each_json_array_and_one_read_only_layout() {
        let script = r#"argv ["@emit","x|y"]|Argv ["@read","||","\"|sort","", "二"] | argv ["@read"] | sort"#;
        let mut plan = Invocation::shell(script.into()).unwrap();
        assert!(matches!(plan.first.0, Kind::Portable { .. }));
        let Kind::Portable { args, .. } = &plan.tail[0].0 else {
            panic!();
        };
        assert_eq!(args, &["||", "\"|sort", "", "二"]);
        assert!(matches!(plan.tail[1].0, Kind::Portable { .. }));
        assert!(matches!(
            plan.tail[2].0,
            Kind::Utility {
                image: "sort.exe",
                ..
            }
        ));
        plan.allow_project_edits();
        assert!(plan.requires_pipes() && plan.requires_project());
        let layout = plan
            .layout(std::path::Path::new("nested"))
            .unwrap()
            .unwrap();
        assert!(layout.nested && layout.data_only && !layout.edit_data);
        assert!(layout.images.iter().all(Option::is_none) && layout.create.is_none());
        assert!(Invocation::parse(script.into()).is_err());
        assert!(Invocation::replay(script.into()).is_err());
    }

    #[test]
    fn a_late_portable_stage_preserves_search_scope_and_prevents_project_edits() {
        for producer in [
            "echo item",
            "type data",
            "dir /b",
            "sort",
            "rg --files src",
            "fd -e rs",
            r#"argv ["@emit"]"#,
        ] {
            let script = format!(r#"{producer}|sort|ArGv ["@read","a\"b","||","--","\\"] | sort"#);
            let mut plan = Invocation::shell(script.clone()).unwrap();
            let Kind::Portable { args, .. } = &plan.tail[1].0 else {
                panic!()
            };
            assert_eq!(args, &["a\"b", "||", "--", "\\"]);
            plan.allow_project_edits();
            assert!(plan.requires_pipes() && plan.requires_project());
            let layout = plan.layout(std::path::Path::new("")).unwrap().unwrap();
            assert!(layout.nested && layout.data_only && !layout.edit_data);
            assert!(layout.images.iter().all(Option::is_none) && layout.create.is_none());
            assert_eq!(
                matches!(layout.scope, Scope::Search { .. }),
                producer == "rg --files src"
            );
            assert!(Invocation::parse(script.clone()).is_err());
            assert!(Invocation::replay(script).is_err());
        }
        for standalone in [r#"  echo "x|y"  "#, " echo a^|b ", "type f || echo no"] {
            let plan = Invocation::shell(standalone.to_owned()).unwrap();
            assert!(plan.tail.is_empty());
            let Kind::Script(original) = plan.first.0 else {
                panic!()
            };
            assert_eq!(original, standalone);
        }
    }

    #[test]
    fn project_consumers_keep_exact_slots_and_read_only_project_boundaries() {
        use std::path::Path;
        let x = Some(Path::new("bin/x.exe"));
        let y = Some(Path::new("y.exe"));
        for (script, expected) in [
            (r#"echo data | argv ["./bin/x.exe"]"#, [None, x, None, None]),
            (
                r#"type data.txt | argv ["./bin/x.exe","a|b",""] | sort | argv ["./bin/x.exe"]"#,
                [None, x, None, x],
            ),
            (
                r#".\y.exe | sort | argv ["./bin/x.exe"]"#,
                [y, None, x, None],
            ),
            (
                r#"argv ["./y.exe"] | argv ["./bin/x.exe"] | argv ["./y.exe"] | argv ["./bin/x.exe"]"#,
                [y, x, y, x],
            ),
        ] {
            let mut plan = Invocation::shell(script.into()).unwrap();
            plan.allow_project_edits();
            assert!(plan.requires_pipes() && plan.requires_project());
            let layout = plan.layout(Path::new("試験")).unwrap().unwrap();
            assert!(matches!(layout.scope, Scope::Full));
            assert!(!layout.edit_data && !layout.data_only && layout.nested);
            assert!(layout.create.is_none() && layout.expected.is_none());
            assert_eq!(layout.images, expected);
            assert!(Invocation::parse(script.into()).is_err());
            assert!(Invocation::replay(script.into()).is_err());
        }
        for script in [
            r#"type data | argv ["./x.exe"] | sort | argv ["@read"]"#,
            r#"type data | argv ["@read"] | sort | argv ["./x.exe"]"#,
            r#"git diff | sort | argv ["./x.exe"]"#,
            r#"fd -e rs | argv ["./x.exe"]"#,
            r#"rg --files | argv ["./x.exe"]"#,
            r#"type data | .\x.exe"#,
            r#"type data | argv ["./x.exe"] & echo wrong"#,
            r#"type data | argv ["./x.exe"] > changed"#,
            r#"type data | sort | sort | sort | argv ["./x.exe"]"#,
        ] {
            assert!(Invocation::shell(script.into()).is_err(), "{script}");
        }
    }

    #[test]
    fn portable_chains_reject_project_executables_bad_suffixes_and_excess_stages() {
        let cmd = r#"argv ["@emit"]"#;
        let four = [cmd; 4].join(" | ");
        assert!(Invocation::shell(four.clone()).is_ok());
        assert!(Invocation::shell(format!("{four} | {cmd}")).is_err());
        assert!(Invocation::shell(format!("{four} | sort")).is_err());
        for script in [
            r#"argv ["@emit"] | argv ["./read.exe"]"#,
            r#"git diff | argv ["@read"]"#,
            r#".\x.exe | sort | argv ["@read"]"#,
            r#"echo item | argv ["@read"] & echo wrong"#,
            r#"type data | argv ["@read"] > changed"#,
            r#"type data | sort | argv ["@read"] trailing"#,
            r#"type data | argv ["@read","unterminated]"#,
            r#"type data | argv["@read"]"#,
            r#"type data | argv ["@read"] || argv ["@read"]"#,
            r#"echo item & echo x | argv ["@read"]"#,
            r#"echo item | sort | sort | sort | argv ["@read"]"#,
            r#"argv ["./emit.exe"] | argv ["@read"]"#,
            r#"argv ["@emit"] | sort | argv ["./read.exe"]"#,
            r#"argv ["@emit"] || argv ["@read"]"#,
            r#"argv ["@emit"] | argv ["@read"] || sort"#,
            r#"argv ["@emit"] | argv ["@read"] |"#,
            r#"argv ["@emit"] | argv ["@read"] | | sort"#,
            r#"argv ["@emit"] | argv ["@read"] | sort | sort | sort"#,
            r#"argv ["@emit"] | argv ["@read"] | sort && echo wrong"#,
            r#"argv ["@emit"] | argv ["@read"] ["@read"]"#,
            r#"argv ["@emit"] | argv ["@read",0]"#,
            r#"argv ["@emit"] | argv ["@read","\u0000"]"#,
            r#"argv ["@emit"] | argv ["@read"] | argv["@read"]"#,
            r#"argv ["@emit"] | argv ["@../other"]"#,
        ] {
            assert!(Invocation::shell(script.into()).is_err(), "{script}");
        }
        let args = |n| format!(r#"{cmd} | argv ["@read"{}]"#, r#","""#.repeat(n));
        assert!(Invocation::shell(args(256)).is_ok());
        assert!(Invocation::shell(args(257)).is_err());
    }

    #[test]
    fn literal_argv_never_enters_a_command_interpreter_or_a_replay() {
        let text =
            r#" aRgV ["./試験/run tool.EXE","", "a & b | c", "a\"b", "trail\\", "%TEMP%", "↑\n"]"#;
        let mut direct = Invocation::shell(text.into()).unwrap();
        assert!(direct.requires_project());
        assert!(direct.tail.is_empty());
        assert!(!direct.requires_pipes());
        let Kind::WorkspaceExecutable { image, args } = &direct.first.0 else {
            panic!()
        };
        assert_eq!(image, &PathBuf::from(r"試験\run tool.EXE"));
        assert_eq!(args, &["", "a & b | c", "a\"b", "trail\\", "%TEMP%", "↑\n"]);
        assert!(!direct.edit_data);
        direct.allow_project_edits();
        assert!(direct.edit_data);
        assert!(Invocation::parse(text.into()).is_err());
        assert!(Invocation::replay(text.into()).is_err());
        let mut words = vec!["./x.exe"];
        words.resize(257, "");
        let line = |words: &[&str]| format!("argv {}", serde_json::to_string(words).unwrap());
        assert!(Invocation::shell(line(&words)).is_ok());
        words.push("");
        assert!(Invocation::shell(line(&words)).is_err());
        for bad in [
            "argv",
            "argv []",
            "argv --",
            "argv {}",
            "argv [false]",
            r#"argv["./x.exe"]"#,
            r#"argv ["./x.exe",0]"#,
            r#"argv ["git.exe"]"#,
            r#"argv ["../x.exe"]"#,
            r#"argv ["./../x.exe"]"#,
            r#"argv ["/x.exe"]"#,
            r#"argv ["./a.exe:alt"]"#,
            r#"argv ["./a.cmd"]"#,
            r#"argv ["./x.exe","\u0000"]"#,
            r#"argv ["./x.exe"] && echo hidden"#,
            r#"argv ["./x.exe"] |"#,
            r#"argv ["./x.exe"] | | sort"#,
            r#"argv ["./x.exe"] || sort"#,
            r#"argv ["./x.exe"] | sort || findstr test"#,
            r#"argv ["./x.exe"] extra | sort"#,
            r#"argv ["./x.exe"][] | sort"#,
            r#"argv ["./x.exe"] | sort | sort | sort | sort"#,
            r#"argv ["./x.exe"] | sort > output"#,
            r#"argv ["./x.exe"] | echo fail"#,
            r#"argv ["./x.exe"] | argv ["@reader"]"#,
            r#"argv ["./x.exe"] | .\other.exe"#,
            r#"rg --files src | sort | argv ["./x.exe"]"#,
            r#"argv ["C:\\Windows\\system32\\cmd.exe"]"#,
            r#"argv ["./x.exe"] ["./other.exe"]"#,
            r#"argv ["\\server\\x.exe"]"#,
            &line(&["./x.exe", &"🦀".repeat(4096)]),
        ] {
            assert!(Invocation::shell(bad.into()).is_err(), "{bad}");
        }
    }

    #[test]
    fn explicit_project_executable_requires_exact_components_and_whole_literal_arguments() {
        let command = Invocation::parse(r#"".\日本語\my app.EXE" "" "a b" | sort"#.into()).unwrap();
        assert!(command.requires_project());
        let Kind::WorkspaceExecutable { image, args } = &command.first.0 else {
            panic!()
        };
        assert_eq!(image, &PathBuf::from(r"日本語\my app.EXE"));
        assert_eq!(args, &["", "a b"]);
        assert!(
            Invocation::parse("./bin/check.exe".into())
                .unwrap()
                .requires_project()
        );
        for bad in [
            r".\..\other.exe",
            r".\bin\\app.exe",
            r"././app.exe",
            r".\\share\app.exe",
            r".\D:\other.exe",
            r".\COM1.exe",
            r".\x:app.exe",
            r".\abc.\a.exe",
            r".\app.cmd",
            r".\a.exe.",
            r#"".\a.exe ""#,
            r#"".\a.exe"x"#,
            r".\a.exe >x",
            r".\a.exe %TEMP%",
            r".\a.exe ^&",
            r".\a.exe & echo",
            r".\a.exe || echo",
            r"echo x | .\app.exe",
            r#"".\unclosed.exe"#,
        ] {
            assert!(Invocation::parse(bad.to_owned()).is_err(), "{bad}");
        }
    }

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
        let project = Invocation::parse(r".\findstr.exe needle".into()).unwrap();
        let Kind::WorkspaceExecutable { image, args } = project.first.0 else {
            panic!("a project tool must never select the system utility")
        };
        assert_eq!(image, PathBuf::from("findstr.exe"));
        assert_eq!(args, [OsString::from("needle")]);
        for command in ["echo hello&&type a", "set /p var=", "sorter", "dir /b"] {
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
    fn searches_only_read_the_project_or_the_explicit_pipe() {
        for command in [
            "rG.ExE --files -g *.rs",
            r#"rg -n -F "two words" "日本語 dir\data.txt""#,
            "fd -t f -e md",
            "fd --hidden test ./src",
            "fd | rg pattern - | rg -v filter - | rg ending -",
            "type file.txt|rg word -",
            "echo marker | sort | rg marker -",
        ] {
            let mut plan = Invocation::parse(command.into()).unwrap();
            assert!(plan.requires_project());
            plan.allow_project_edits();
            let layout = plan.layout(std::path::Path::new("")).unwrap().unwrap();
            assert!(layout.nested);
            assert_eq!(layout.edit_data, matches!(plan.first.0, Kind::Script(_)));
        }
        let plan = Invocation::parse("rg -i -- --pre".into()).unwrap();
        let Kind::Search(Search::Ripgrep, args) = plan.first.0 else {
            panic!()
        };
        assert_eq!(
            args.argv,
            [
                "--no-config",
                "--no-ignore-parent",
                "--no-ignore-global",
                "--no-require-git",
                "--color=never",
                "-j2",
                "-i",
                "--",
                "--pre",
                "."
            ]
            .map(OsString::from)
        );
        let plan = Invocation::parse("fd".into()).unwrap();
        let Kind::Search(Search::Fd, args) = plan.first.0 else {
            panic!()
        };
        assert_eq!(
            args.argv,
            [
                "--no-ignore",
                "--no-ignore-parent",
                "--color=never",
                "-j2",
                "--",
                ".",
                "."
            ]
            .map(OsString::from)
        );
        let plan = Invocation::parse(r".\rg.exe -x".into()).unwrap();
        assert!(matches!(plan.first.0, Kind::WorkspaceExecutable { .. }));
        let mut plan = Invocation::parse(r".\tool.exe | rg marker -".into()).unwrap();
        plan.allow_project_edits();
        let layout = plan.layout(std::path::Path::new("sub")).unwrap().unwrap();
        assert!(layout.nested && layout.edit_data && layout.images[0].is_some());
        assert!(matches!(layout.scope, Scope::Full));
        for command in ["fd", "rg --files | sort", "fd | rg doc -"] {
            let plan = Invocation::parse(command.to_owned()).unwrap();
            let path = std::path::Path::new("src");
            assert!(
                matches!(plan.layout(path).unwrap().unwrap().scope, Scope::Search { cwd, .. } if cwd == path)
            );
            assert!(matches!(
                plan.layout(std::path::Path::new(""))
                    .unwrap()
                    .unwrap()
                    .scope,
                Scope::Full
            ));
        }
        for command in ["dir", "type file.txt | rg term -"] {
            let plan = Invocation::parse(command.to_owned()).unwrap();
            assert!(matches!(
                plan.layout(std::path::Path::new("src"))
                    .unwrap()
                    .unwrap()
                    .scope,
                Scope::Full
            ));
        }
    }

    #[test]
    fn search_roots_do_not_rewrite_arguments_or_consume_option_values() {
        for (command, expected) in [
            (
                r#"rg -g *.rs -n -- -text ".\code base" a a"#,
                vec!["-text", r".\code base", "a", "a"],
            ),
            ("fd -e rs pat ./src", vec!["pat", "./src"]),
            ("rg --files -g *.rs -- app lib", vec!["app", "lib"]),
        ] {
            let plan = Invocation::parse(command.into()).unwrap();
            let Kind::Search(_, ref args) = plan.first.0 else {
                panic!()
            };
            let paths = &args.argv[args.argv.iter().position(|arg| arg == "--").unwrap() + 1..];
            assert_eq!(paths, expected.as_slice());
            let layout = plan.layout(std::path::Path::new("")).unwrap().unwrap();
            assert!(matches!(layout.scope, Scope::Search { .. }));
            assert!(!layout.edit_data);
        }
    }

    #[test]
    fn search_refuses_command_execution_external_paths_and_ambiguous_filters() {
        for cmd in [
            "rg",
            "rg --pre cat abc",
            "rg -z abc",
            "rg p --search-zip",
            "rg --ignore-file foo p",
            "rg -f foo",
            "rg -g --pre p",
            "rg -t",
            "fd --exec helper",
            "fd -X helper",
            "fd -x echo",
            "fd --base-directory ..",
            "rg term ..",
            "rg abc /tmp",
            r"rg abc \other",
            "fd abc ../other",
            r"fd abc C:\other",
            r"rg --files \\host\dir",
            "rg --files aux.log",
            "rg p file:stream",
            "rg p DIR~1/file",
            "rg p . DIR~1/file",
            r"rg t .\other\..\..",
            r"rg t sub\\dir",
            "rg p -",
            "fd p -",
            "fd|fd",
            "type data | rg --files -",
            "type data | rg term",
            "echo hi | rg term file",
            "echo hi | rg term - .",
            "rg p || echo",
            "fd name > file",
            "fd --exec-batch=x",
            "rg -g -- p",
        ] {
            assert!(Invocation::parse(cmd.into()).is_err(), "{cmd}");
        }
    }

    #[test]
    fn pipelines_bind_each_stage_without_expansion_or_conditionals() {
        for command in [
            "type data.txt | sort",
            "dir /b|findstr /i txt",
            r#"findstr abc "a file.txt" | sort.exe"#,
            "echo あ | findstr /n あ",
        ] {
            let plan = Invocation::parse(command.into()).unwrap();
            assert_eq!(plan.tail.len(), 1);
        }
        for (cmd, count) in [
            ("dir|sort|sort", 2),
            ("type a | findstr /i yes | sort | findstr /n yes", 3),
        ] {
            assert_eq!(Invocation::parse(cmd.into()).unwrap().tail.len(), count);
        }
        for command in [
            "type foo |",
            "|sort",
            "dir|sort|sort|sort|sort",
            "dir | | sort",
            "dir | cmd | sort",
            "dir | findstr /g:file | sort",
            "dir | sort | findstr mark file.txt",
            "dir | sort | sort /o out",
            "dir | sort || echo x | sort",
            "type foo |sort |",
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
            assert!(Invocation::parse(cmd.into()).unwrap().tail.is_empty());
        }
    }
}
