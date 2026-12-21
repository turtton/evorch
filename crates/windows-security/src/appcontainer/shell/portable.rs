//! A portable tool is installed locally, but its code still runs as
//! untrusted input. A manifest fixes a set of bytes, never a publisher.
use super::{
    super::{Preparation, stage},
    Image,
    helper::{Access, Component},
};
use crate::{
    denied, executable, identity,
    installation::{self, Directory},
    relative,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    path::Path,
};

const MAX_MANIFEST: u64 = 16 * 1024;
const MAX_FILES: usize = 32;
const MAX_BYTES: u64 = 256 * 1024 * 1024;

// A job owns each staged copy, even for a repeated alias. Keep the
// aggregate staging cost bounded by the single-tool byte limit.
pub(super) struct Budget(u64);

impl Budget {
    pub(super) fn new() -> Self {
        Self(MAX_BYTES)
    }

    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(())
    }
}

fn loader(slot: usize) -> io::Result<&'static str> {
    const DIRECTORIES: [&str; crate::job::JobSession::MAX_PIPELINE_STAGES] =
        ["tool", "tool-1", "tool-2", "tool-3"];
    DIRECTORIES.get(slot).copied().ok_or_else(invalid)
}

pub(super) struct Alias(String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    program: String,
    files: Vec<Part>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    name: String,
    sha256: String,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Windows shell tool manifest",
    )
}

impl Manifest {
    // Version 2 is deliberately closed. The host never extracts a Python
    // library or follows paths in a caller-supplied configuration. The
    // interpreter can only start with this single relative ZIP on sys.path.
    fn check_python(&self) -> io::Result<()> {
        let Some(([exe, libraries @ ..], [zip, path])) = self.files.split_last_chunk::<2>() else {
            return Err(invalid());
        };
        let stem = zip.name.strip_suffix(".zip").ok_or_else(invalid)?;
        let minor = stem.strip_prefix("python3").ok_or_else(invalid)?;
        if exe.name != "python.exe"
            || !matches!(minor.as_bytes(), [b'1'..=b'9', b'0'..=b'9'])
            || path.name != format!("{stem}._pth")
        {
            return Err(invalid());
        }
        let dll = format!("{stem}.dll");
        if !libraries.iter().any(|part| part.name == dll)
            || libraries.iter().any(|part| {
                part.name != dll
                    && !matches!(
                        part.name.as_str(),
                        "python3.dll" | "vcruntime140.dll" | "vcruntime140_1.dll"
                    )
            })
        {
            return Err(invalid());
        }
        let expected = Sha256::digest(format!("{}\n", zip.name));
        if !path.sha256.eq_ignore_ascii_case(&format!("{expected:x}")) {
            return Err(invalid());
        }
        Ok(())
    }

    fn extension(&self, index: usize) -> (&'static str, Access) {
        match index {
            0 => ("exe", Access::Image),
            i if self.version == 2 && i + 2 == self.files.len() => ("zip", Access::Data),
            i if self.version == 2 && i + 1 == self.files.len() => ("_pth", Access::Data),
            _ => ("dll", Access::Image),
        }
    }

    fn parse(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_MANIFEST as usize {
            return Err(invalid());
        }
        let manifest: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if !(1..=MAX_FILES).contains(&manifest.files.len())
            || manifest.program != manifest.files[0].name
        {
            return Err(invalid());
        }
        match manifest.version {
            1 => (),
            2 => manifest.check_python()?,
            _ => return Err(invalid()),
        }
        let mut names = BTreeSet::new();
        for (i, part) in manifest.files.iter().enumerate() {
            let name = &part.name;
            let (extension, _) = manifest.extension(i);
            if name.len() > 128
                || !name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-+._".contains(&b))
                || !Path::new(name)
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case(extension))
                || relative::check_long_name(name).is_err()
                || !names.insert(name.to_ascii_lowercase())
                || part.sha256.len() != 64
                || !part.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(invalid());
            }
        }
        Ok(manifest)
    }

    fn open(base: &Directory) -> io::Result<(Self, File)> {
        let name = Path::new("tool.json");
        let path = base.path().join(name);
        let mut file = relative::open_source(base.handle(), name)?;
        identity(&file)?;
        if !file.metadata()?.is_file() || file.metadata()?.len() > MAX_MANIFEST {
            return Err(invalid());
        }
        executable::validate_component(&path, "json")?;
        let mut bytes = Vec::new();
        (&mut file).take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
        Ok((Self::parse(&bytes)?, file))
    }

    fn components<'a>(
        &'a self,
        base: &Directory,
        budget: &mut Budget,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Vec<Component<'a>>> {
        let cursor = relative::enumeration_cursor(base.handle())?;
        let names = relative::enumerate_checked(&cursor, self.files.len() + 2, check)?;
        if names.len() != self.files.len() + 1 || !names.iter().any(|n| n == "tool.json") {
            return Err(invalid());
        }
        let mut components = Vec::with_capacity(self.files.len());
        for (index, part) in self.files.iter().enumerate() {
            check()?;
            let name = part.name.as_str();
            if !names.iter().any(|n| n == name) {
                return Err(invalid());
            }
            let path = base.path().join(name);
            let (extension, access) = self.extension(index);
            let file = if index == 0 {
                installation::pin_executable(&path)?.0
            } else {
                let file = relative::open_source(base.handle(), Path::new(name))?;
                identity(&file)?;
                executable::validate_component(&path, extension)?;
                file
            };
            base.require_member(&path)?;
            relative::require_unnamed_stream(&file)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() == 0 {
                return Err(invalid());
            }
            budget.charge(metadata.len())?;
            components.push(Component {
                access,
                name,
                file,
                budget: metadata.len(),
                digest: Some(&part.sha256),
            });
        }
        Ok(components)
    }
}

impl Alias {
    pub(super) fn parse(name: &str) -> io::Result<Self> {
        if name.len() > 48
            || !name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
            || relative::check_long_name(name).is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a single lowercase Windows shell tool alias after @",
            ));
        }
        Ok(Self(name.to_owned()))
    }

    pub(super) fn install(
        self,
        stage: &stage::Stage,
        slot: usize,
        budget: &mut Budget,
        preparation: &mut (impl Preparation + ?Sized),
    ) -> io::Result<Image> {
        preparation.check()?;
        let directory = loader(slot)?;
        let location = std::env::current_exe()?.with_file_name("shell-tools");
        let tools = Directory::pin(&location)?;
        preparation.authorize_tools(&tools)?;
        let parent = stage.workspace.parent().ok_or_else(denied)?;
        if tools.overlaps_existing(parent)? {
            return Err(denied());
        }
        let location = tools.path().join(&self.0);
        let base = Directory::pin(&location)?;
        if base.path() != location || tools.relative_directory(&base)? != Some(Path::new(&self.0)) {
            return Err(denied());
        }
        preparation.check()?;
        let (manifest, record) = Manifest::open(&base)?;
        let check = &mut || preparation.check();
        let components = manifest.components(&base, budget, check)?;
        let sources = components
            .iter()
            .map(|c| c.file.try_clone())
            .collect::<io::Result<Vec<_>>>()?;
        let mut image = Image::install_bundle(stage, Some(directory), components, check)?;
        image._pins.extend(sources);
        image._pins.push(record);
        image._pins.extend(base.into_pins());
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appcontainer::Invocation;
    use serde_json::json;

    #[test]
    fn portable_aliases_are_literal_noninteractive_and_never_available_to_replay() {
        for name in [
            "",
            "../path",
            "tool.exe",
            "one two",
            "C:/run",
            "RUN",
            "-option",
            "con",
            "nul",
            "lpt1",
            "x:stream",
            "tool~1",
            "run\\path",
            "%PATH%",
            "a|b",
            "foo@bar",
            &"a".repeat(49),
        ] {
            let cmd = format!("argv {}", json!([format!("@{name}")]));
            assert!(Invocation::shell(cmd).is_err(), "{name}");
        }
        let cmd = r#"argv ["@my-tool_1","x & echo fake","", "二"]"#;
        assert!(Invocation::replay(cmd.into()).is_err());
        assert!(Invocation::parse(cmd.into()).is_err());
        let mut pipe = Invocation::shell(format!("{cmd} | findstr /i item | sort")).unwrap();
        assert!(pipe.requires_pipes() && pipe.requires_project());
        pipe.allow_project_edits();
        let layout = pipe.layout(Path::new("sub")).unwrap().unwrap();
        assert!(layout.nested && layout.data_only && !layout.edit_data);
        assert!(Invocation::replay(format!("{cmd} | sort")).is_err());
        let mut plan = Invocation::shell(cmd.into()).unwrap();
        plan.allow_project_edits();
        assert!(plan.requires_pipes() && plan.requires_project() && !plan.ordinary_git());
        let layout = plan.layout(Path::new("sub")).unwrap().unwrap();
        assert!(layout.nested && layout.data_only && !layout.edit_data);
        assert!(layout.image.is_none() && layout.create.is_none());
    }

    #[test]
    fn portable_stages_have_separate_loader_paths_and_share_one_byte_limit() {
        let stages = crate::job::JobSession::MAX_PIPELINE_STAGES;
        let dirs = (0..stages)
            .map(|i| loader(i).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(dirs.len(), stages);
        assert!(loader(stages).is_err());
        let mut budget = Budget::new();
        for _ in 0..stages {
            budget.charge(MAX_BYTES / stages as u64).unwrap();
        }
        assert_eq!(
            budget.charge(1).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(Budget::new().charge(MAX_BYTES).is_ok());
    }

    #[test]
    fn python_resources_require_a_matching_runtime_and_one_initial_import_path() {
        let part = |name: &str| json!({"name":name, "sha256":"F1".repeat(32)});
        let parse = |value: &serde_json::Value| Manifest::parse(value.to_string().as_bytes());
        let mut good = json!({"version":2,"program":"python.exe","files":[
            part("python.exe"),part("python314.dll"),part("vcruntime140_1.dll"),
            part("python314.zip"),part("python314._pth")
        ]});
        good["files"][4]["sha256"] =
            json!("C072F04C5FE252DBD92C81972463CC71C7E04182F0651788B4B317073DC88AD7");
        let manifest = parse(&good).unwrap();
        assert!(manifest.extension(2).1 == Access::Image);
        assert!(manifest.extension(3).1 == Access::Data);
        assert!(manifest.extension(4).1 == Access::Data);
        for (i, name) in [
            (0, "pythonw.exe"),
            (1, "python313.dll"),
            (1, "python3.dll"),
            (2, "python314.dll"),
            (2, "extra.dll"),
            (2, "_socket.pyd"),
            (3, "python313.zip"),
            (3, "library.zip"),
            (3, "../python314.zip"),
            (4, "python._pth"),
            (4, "python313._pth"),
            (4, "python314.pth"),
        ] {
            let mut doc = good.clone();
            if i == 0 {
                doc["program"] = json!(name);
            }
            doc["files"][i]["name"] = json!(name);
            assert!(parse(&doc).is_err(), "{name}");
        }
        for content in [
            "python314.zip\r\n",
            "python314.zip\n.\n",
            "python314.zip\nimport site\n",
        ] {
            let mut doc = good.clone();
            doc["files"][4]["sha256"] = json!(format!("{:x}", Sha256::digest(content)));
            assert!(parse(&doc).is_err());
        }
        let mut old = good.clone();
        old["version"] = json!(1);
        assert!(parse(&old).is_err());
        for len in 0..5 {
            let mut doc = good.clone();
            doc["files"].as_array_mut().unwrap().truncate(len);
            assert!(parse(&doc).is_err());
        }
    }

    #[test]
    fn portable_inventory_has_one_program_and_bounded_unique_libraries() {
        let part = |name: &str| json!({"name":name, "sha256":"AF".repeat(32)});
        let mut valid = json!({"program":"check.exe","version":1,"files":[part("check.exe"),part("Core+1.DLL")]});
        let parse = |doc: &serde_json::Value| Manifest::parse(doc.to_string().as_bytes());
        assert!(parse(&valid).is_ok());
        for (field, bad) in [
            ("version", json!(2)),
            ("key", json!("x")),
            ("program", json!("unknown.exe")),
            ("files", json!([])),
        ] {
            let mut doc = valid.clone();
            doc[field] = bad;
            assert!(parse(&doc).is_err());
        }
        for name in [
            "check.exe",
            "lib.exe",
            "lib.js",
            "helper.DLL. ",
            "dll\\dir.dll",
            "../e.dll",
            "nUL.dll",
            "AUX.ext.dll",
            "lib~1.dll",
            "lib.dll:stream",
            "folder/X.dll",
            "C:/bin/x.dll",
            "x*.dll",
            "a b.dll",
            ".dll",
        ] {
            let mut doc = valid.clone();
            doc["files"][1] = part(name);
            assert!(parse(&doc).is_err(), "{name}");
        }
        for hash in ["0".repeat(63), "x".repeat(64), "F".repeat(65)] {
            let mut doc = valid.clone();
            doc["files"][0]["sha256"] = json!(hash);
            assert!(parse(&doc).is_err());
        }
        let mut dup = valid.clone();
        dup["files"]
            .as_array_mut()
            .unwrap()
            .push(part("core+1.dll"));
        assert!(parse(&dup).is_err());
        let doc = valid.to_string();
        assert!(
            Manifest::parse(
                doc.replace("\"version\":1", "\"version\":2,\"version\":1")
                    .as_bytes()
            )
            .is_err()
        );
        for i in 2..MAX_FILES {
            valid["files"]
                .as_array_mut()
                .unwrap()
                .push(part(&format!("part-{i}.dll")));
        }
        assert!(parse(&valid).is_ok());
        valid["files"]
            .as_array_mut()
            .unwrap()
            .push(part("extra.dll"));
        assert!(parse(&valid).is_err());
        assert!(Manifest::parse(&vec![b' '; MAX_MANIFEST as usize + 1]).is_err());
    }
}
