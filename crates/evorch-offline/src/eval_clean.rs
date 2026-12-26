//! `evorch eval clean`: removes the workspaces an evaluation left on the local disk
//! (ADR 0036). It is a local tool: no core is reached and no configuration is read beyond the
//! directory name `--user-config` or `config::user_config_dir` gives. The other `eval`
//! commands (`run`, `report`) are jobs of the core and live in the `evorch` CLI.

use std::path::PathBuf;

/// The usage text the whole `evorch eval` command shares. The `evorch` CLI prints the same
/// text for `eval run` / `eval report`; `evorch eval clean` is handed to this tool, so a bad
/// `eval clean` line must answer with it unchanged (pinned through the installed entrance in
/// `tests/entrance_e2e.rs`).
pub const USAGE: &str = "usage: evorch eval run --thread <thread-id> [--candidate <overlay.toml>] [--common <overlay.toml>] [--approved-digest <hex>] [--repeat <n>] [--output <name>] [--user-config <dir>] [--problem <text>] [--verify <command>] [--verify-timeout <secs>] [--report|--no-report] [--keep-workspace]
       evorch eval clean [--output <dir> ...] [--user-config <dir>] [--dry-run] [--include-unfinished]
       evorch eval report --output <name> [--output <name> ...] [--user-config <dir>] [--rejudge|--checks-only]
`eval run` and `eval report` run in the evorch core, which is started when none is running; they
do not work without it. `eval run` replays the thread <n> times (default eval.repeat_target) under
the user's configuration, then <n> times with the candidate overlay merged over it. The overlay is a
config file fragment (the CLI reads the file and sends its text); when a role_profile is active,
change role_profiles.<name> rather than agents or routing. It cannot change eval, tools or
comment_checker. --common is an overlay of only agents, routing, role_profile and role_profiles that both the
baseline and the candidate run under (the baseline is the user's configuration with it; the candidate
is that with the candidate overlay merged over it): use it to fix the model under evaluation on both
sides. A candidate must change something the baseline does not have; it cannot change a role's model
together with a tool description, and one that changes a tool description is not accepted yet.
--approved-digest is set by eval_start: the core then runs the configuration eval_start checked, so
saving or reloading it later does not change that run; the run is refused if the sample, overlays or
prompt presets changed, or if the core no longer holds that start (after a restart) and the current
configuration does not hash to the digest. --problem describes what went wrong in the thread and is judged as its own aspect.
--verify runs a command in each replay's final workspace, without network, failing after
--verify-timeout (default 600) s. The core reads its own database; there is no --db.
The output is a directory of <user-config-dir>/eval, named by --output (a bare name, or an
absolute path that is a direct child of that directory: no `..`, no links); it must be missing or empty. The default is
<UTC YYYYmmdd-HHMMSS>-<thread-id>. Workspaces are removed after finish/verification, including on
failure; --keep-workspace preserves them. Interrupting or killing this command, or losing its
connection, stops the job it started (and no other job): the core cancels it when the command's
last connection to it ends, and the replay removes its workspaces as it ends. They remain only
with --keep-workspace, when one could not be removed (the job's warnings say which), when the job
did not stop in time and was dropped, or when the core itself was killed; `eval clean` removes them.
Unless --no-report is given, the directory is then reported as by `eval report`.
`eval report` reprices every run from one price table, judges each baseline/candidate pair
in both orders with the judge settings the evaluation kept in <dir>/pinned-judge.json, else the
current ones (cached in <dir>/judgments; --rejudge asks again), and writes
<dir>/report.json and <dir>/report.md. Several directories are also tabulated side by side.
`eval report --checks-only` grades the runs against the thread's sample checks from their recorded
evidence alone: no judge, simulator, verification command or provider is used, and report.json
is not touched. It writes <dir>/checks-<sample hash>.json and .md. An evaluation that pinned no
sample is graded against the sample as it is now and is marked as a post-hoc analysis. It cannot
be combined with --rejudge.
`eval clean` removes only preflight-workspace and runs/<child>/workspace, never evidence.
Without --output it scans immediate evaluations in <user-config-dir>/eval. --dry-run
changes nothing. Busy locks are always skipped; unlocked interrupted evaluations are
eligible. For unfinished legacy evaluations without a lock, --include-unfinished requires
the user to confirm that the old evaluation is NOT running. Sizes are logical estimates,
not actual disk space freed.";

/// `evorch eval clean`, as typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanArgs {
    pub outputs: Vec<PathBuf>,
    pub user_config_dir: Option<PathBuf>,
    pub dry_run: bool,
    pub include_unfinished: bool,
}

/// Parses `eval clean ...` (the whole command line after `evorch`).
///
/// # Errors
/// The usage text, for anything but `eval clean` with its own options.
pub fn parse_args(argv: impl Iterator<Item = String>) -> Result<CleanArgs, String> {
    let mut argv = argv;
    if argv.next().as_deref() != Some("eval") || argv.next().as_deref() != Some("clean") {
        return Err(USAGE.into());
    }
    parse_clean(argv)
}

fn parse_clean(mut argv: impl Iterator<Item = String>) -> Result<CleanArgs, String> {
    let mut args = CleanArgs::default();
    while let Some(flag) = argv.next() {
        match flag.as_str() {
            "--dry-run" => args.dry_run = true,
            "--include-unfinished" => args.include_unfinished = true,
            "--output" => args
                .outputs
                .push(argv.next().ok_or_else(|| USAGE.to_owned())?.into()),
            "--user-config" => {
                args.user_config_dir = Some(argv.next().ok_or_else(|| USAGE.to_owned())?.into())
            }
            _ => return Err(USAGE.into()),
        }
    }
    Ok(args)
}

pub fn clean(args: CleanArgs) -> Result<String, String> {
    let home = if args.outputs.is_empty() {
        Some(
            args.user_config_dir
                .or_else(config::user_config_dir)
                .ok_or("cannot resolve user config directory; pass --user-config <dir>")?
                .join("eval"),
        )
    } else {
        None
    };
    let report = eval::cleanup::clean(
        &args.outputs,
        home.as_deref(),
        eval::cleanup::Options {
            dry_run: args.dry_run,
            include_unfinished: args.include_unfinished,
        },
    );
    format_cleanup(&report)
}

fn format_cleanup(report: &eval::cleanup::Report) -> Result<String, String> {
    use eval::cleanup::{Action, Size};
    let mut lines = Vec::new();
    for path in &report.unfinished_legacy {
        lines.push(format!("warning: {}: unfinished legacy evaluation; user must confirm the old evaluation is NOT running", path.display()));
    }
    let mut total = Some(0_u64);
    let mut unknown = 0;
    for entry in &report.entries {
        let action = match &entry.action {
            Action::WouldRemove => "would-remove".to_owned(),
            Action::Removed => "removed".to_owned(),
            Action::Skip(reason) => format!("skip ({reason})"),
            Action::Failed(reason) => format!("failed ({reason})"),
        };
        let size = match &entry.size {
            Size::Bytes(bytes) => {
                total = total.and_then(|total| total.checked_add(*bytes));
                format!("{bytes} bytes")
            }
            Size::Unknown(reason) => {
                unknown += 1;
                format!("unknown ({reason})")
            }
            Size::NotMeasured => {
                unknown += 1;
                "unknown (not measured)".into()
            }
        };
        lines.push(format!("{action}: {}: {size}", entry.path.display()));
    }
    lines.push(format!("total: {} bytes known, {unknown} unknown; logical size estimate, not actual disk space freed",
        total.map_or_else(|| "unknown (overflow)".into(), |bytes| bytes.to_string())));
    let text = lines.join("\n");
    if report.has_failures() {
        Err(text)
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_parses_all_flags_and_needs_no_core() {
        let temp = tempfile::tempdir().unwrap();
        let args = parse_args(
            [
                "eval",
                "clean",
                "--output",
                "a",
                "--output",
                "b",
                "--user-config",
                "user",
                "--dry-run",
                "--include-unfinished",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            args,
            CleanArgs {
                outputs: vec!["a".into(), "b".into()],
                user_config_dir: Some("user".into()),
                dry_run: true,
                include_unfinished: true
            }
        );
        // No core runs here: clean must never try to reach one.
        let text = clean(CleanArgs {
            user_config_dir: Some(temp.path().into()),
            ..Default::default()
        })
        .unwrap();
        assert!(text.contains("0 bytes known"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_eval_clean_is_accepted_and_anything_else_is_the_usage() {
        for argv in [
            vec!["eval"],
            vec!["eval", "run"],
            vec!["eval", "report"],
            vec!["eval", "clean", "--unknown"],
            vec!["eval", "clean", "--output"],
            vec!["maintenance"],
        ] {
            let error = parse_args(argv.iter().map(|arg| (*arg).to_owned())).unwrap_err();
            assert_eq!(error, USAGE, "{argv:?}");
        }
    }

    #[test]
    fn clean_failure_and_unknown_sizes_are_not_reported_as_success_or_zero() {
        use eval::cleanup::{Action, Entry, Report, Size};
        let report = Report {
            entries: vec![Entry {
                path: "workspace".into(),
                action: Action::Failed("permission denied".into()),
                size: Size::Unknown("permission denied".into()),
            }],
            ..Default::default()
        };
        let text = format_cleanup(&report).unwrap_err();
        assert!(text.contains("failed (permission denied)"));
        assert!(text.contains("unknown (permission denied)"));
        assert!(text.contains("1 unknown"));
    }
}
