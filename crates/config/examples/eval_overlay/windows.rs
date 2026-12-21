//! The overlay is an exclusive private tree, separate from its inputs.
//! The handles live through the final strict configuration load.
use super::Args;
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Component, Path, PathBuf},
};
use windows_security::{
    create_private, identity,
    installation::{Directory, local_name},
    relative,
};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

fn check_path(path: &Path) -> io::Result<()> {
    local_name(path)?;
    for component in path.components() {
        if let Component::Normal(part) = component {
            relative::check_long_name(part.to_str().ok_or_else(invalid)?)?;
        }
    }
    Ok(())
}

pub(super) struct Plan {
    roots: Vec<Directory>,
    parent: Directory,
    missing: Vec<PathBuf>,
}

impl Plan {
    pub(super) fn prepare(args: &Args) -> Result<Self, String> {
        let literal = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
        };
        // The Windows invocation calls the builder directly, without the
        // Linux wrapper that checks the personal profile and these literals.
        if !matches!(args.profile.as_str(), "codex-personal" | "claude-personal")
            || !literal(&args.model)
            || !literal(&args.effort)
        {
            return Err(
                "expected a personal evaluation profile and literal model and effort".into(),
            );
        }
        let roots = std::iter::once(&args.source).chain(args.forbid.iter());
        for path in roots.clone().chain([&args.out]) {
            check_path(path).map_err(|_| format!("invalid local path: {}", path.display()))?;
        }
        let roots = roots
            .map(|root| {
                Directory::pin(root)
                    .map_err(|error| format!("cannot pin {}: {error}", root.display()))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut missing = Vec::new();
        let mut ancestor = args.out.parent();
        let parent = loop {
            let path = ancestor.ok_or("no existing local parent for the overlay")?;
            match Directory::pin(path) {
                Ok(dir) => break dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    missing.push(path.to_owned());
                    ancestor = path.parent();
                }
                Err(error) => return Err(format!("cannot pin {}: {error}", path.display())),
            }
        };
        if missing.is_empty() {
            match fs::symlink_metadata(&args.out) {
                Ok(_) => {
                    return Err(format!(
                        "the overlay output already exists: {}",
                        args.out.display()
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        for root in &roots {
            if root
                .contains_directory(&parent)
                .map_err(|error| error.to_string())?
            {
                return Err(format!(
                    "the overlay output must not be inside {}",
                    root.path().display()
                ));
            }
        }
        Ok(Self {
            roots,
            parent,
            missing,
        })
    }

    pub(super) fn create(self, args: &Args) -> Result<Output, String> {
        let mut parent = self.parent;
        for path in self.missing.iter().rev().chain([&args.out]) {
            create_private(path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
            let dir = Directory::pin(path).map_err(|error| error.to_string())?;
            relative::verify_private_directory(dir.handle()).map_err(|error| error.to_string())?;
            if parent
                .relative_directory(&dir)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err(format!("overlay parent changed at {}", path.display()));
            }
            parent = dir;
        }
        Ok(Output {
            _roots: self.roots,
            root: parent,
            layers: None,
            files: Vec::new(),
        })
    }
}

pub(super) struct Output {
    _roots: Vec<Directory>,
    root: Directory,
    layers: Option<File>,
    files: Vec<File>,
}

impl Output {
    fn root(&self) -> &File {
        self.root.handle()
    }

    pub(super) fn create_layers(&mut self) -> io::Result<()> {
        let layers = relative::create_private_directory(self.root(), Path::new("config.d"))?;
        self.layers = Some(layers);
        Ok(())
    }

    pub(super) fn write(&mut self, path: &str, content: &[u8]) -> io::Result<()> {
        let (parent, name) = if let Some(name) = path.strip_prefix("config.d/") {
            (self.layers.as_ref().ok_or_else(invalid)?, Path::new(name))
        } else {
            (self.root(), Path::new(path))
        };
        let mut file = relative::create_private_file(parent, name)?;
        let id = identity(&file)?;
        file.write_all(content)?;
        drop(file);
        let completed = relative::open_source(parent, name)?;
        if identity(&completed)? != id {
            return Err(invalid());
        }
        self.files.push(completed);
        Ok(())
    }
}
