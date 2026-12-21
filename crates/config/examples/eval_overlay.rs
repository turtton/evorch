//! Builds the user-config overlay of the run-js evaluation (`evals/run-js/scripts/make-overlay.sh`).
//!
//! The overlay is a new directory with the user's `config.toml` (its root `include` rewritten),
//! a copy of every file the user's `include` list resolves to (read by the loader's own rules,
//! in its order, each once), and the evaluation layer `config.d/zz-worker.toml` last. It is
//! checked by loading it strictly: the pinned provider must be defined in what is loaded.
//!
//! `<outdir>` must not exist: an existing directory, file or dangling link is refused before
//! anything is written, so nothing the user owns can be overwritten through a link. The
//! directory is created exclusively and private to the user. If building it fails, it is left as it
//! is and the error names it: nothing is deleted here, so a path that was swapped in meanwhile
//! cannot be removed through this tool.
//!
//! `cargo run -p config --example eval_overlay -- --source <dir> --profile <name> --model <id> \
//!  --effort <effort> --out <dir> [--forbid <dir>]...`

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use config::{Config, LoadOptions};

#[cfg_attr(unix, path = "eval_overlay/unix.rs")]
#[cfg_attr(windows, path = "eval_overlay/windows.rs")]
mod output;

const LAYER: &str = "config.d/zz-worker.toml";

pub struct Args {
    pub source: PathBuf,
    pub profile: String,
    pub model: String,
    pub effort: String,
    pub out: PathBuf,
    pub forbid: Vec<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let (mut source, mut profile, mut model, mut effort, mut out) = (None, None, None, None, None);
    let mut forbid = Vec::new();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--source" => source = Some(PathBuf::from(value)),
            "--profile" => profile = Some(value),
            "--model" => model = Some(value),
            "--effort" => effort = Some(value),
            "--out" => out = Some(PathBuf::from(value)),
            "--forbid" => forbid.push(PathBuf::from(value)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let missing = |name: &str| format!("--{name} is required");
    Ok(Args {
        source: source.ok_or_else(|| missing("source"))?,
        profile: profile.ok_or_else(|| missing("profile"))?,
        model: model.ok_or_else(|| missing("model"))?,
        effort: effort.ok_or_else(|| missing("effort"))?,
        out: out.ok_or_else(|| missing("out"))?,
        forbid,
    })
}

pub fn build(args: &Args) -> Result<(), String> {
    #[cfg(windows)]
    let plan = output::Plan::prepare(args)?;
    let source_main = args.source.join("config.toml");
    let text = fs::read_to_string(&source_main)
        .map_err(|error| format!("cannot read {}: {error}", source_main.display()))?;
    let source_options = LoadOptions {
        user_config_dir: Some(args.source.clone()),
        read_env: false,
        ..Default::default()
    };
    // The files the loader reads for this configuration, in its order, each once.
    let report = config::inspect_includes(&source_options, Some(&text)).map_err(|error| {
        format!(
            "the include list of {} cannot be used: {error}",
            source_main.display()
        )
    })?;

    let mut document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|_| format!("{} is not valid TOML", source_main.display()))?;
    let mut copies = Vec::new();
    let mut entries = toml_edit::Array::new();
    for (index, file) in report.files.iter().enumerate() {
        let name = format!("config.d/inc-{index:03}.toml");
        let content =
            fs::read(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
        copies.push((name.clone(), content));
        entries.push(name);
    }
    entries.push(LAYER);
    document["include"] = toml_edit::value(entries);

    let layer = format!(
        "[[routing.routes.eval-pinned]]\nprofile = \"{}\"\nmodel = \"{}\"\n\n[agents.worker]\nmodels = [{{ route = \"eval-pinned\", reasoning_effort = \"{}\" }}]\n\n[tools.run_js]\nscopes = [\"worker\"]\n",
        args.profile, args.model, args.effort
    );

    #[cfg(unix)]
    let mut output = output::create(args)?;
    #[cfg(windows)]
    let mut output = plan.create(args)?;
    write_overlay(&mut output, args, &document.to_string(), &copies, &layer).map_err(|error| {
        format!(
            "{error} (the unfinished overlay was left at {}; remove it by hand)",
            args.out.display()
        )
    })
}

fn write_overlay(
    output: &mut output::Output,
    args: &Args,
    main: &str,
    copies: &[(String, Vec<u8>)],
    layer: &str,
) -> Result<(), String> {
    let io = |error: std::io::Error| error.to_string();
    output.create_layers().map_err(io)?;
    for (name, content) in copies {
        output.write(name, content).map_err(io)?;
    }
    output.write(LAYER, layer.as_bytes()).map_err(io)?;
    output.write("config.toml", main.as_bytes()).map_err(io)?;

    let loaded = Config::load_strict(&LoadOptions {
        user_config_dir: Some(args.out.clone()),
        read_env: false,
        ..Default::default()
    })
    .map_err(|error| format!("the overlay does not load: {error}"))?;
    if !loaded.providers.contains_key(&args.profile) {
        return Err(format!(
            "[providers.{}] is not defined in {} or in the files its include list names",
            args.profile,
            args.source.join("config.toml").display()
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    let result = parse_args().and_then(|args| build(&args));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}
