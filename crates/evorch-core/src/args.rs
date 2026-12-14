//! Entry parsing and read-only diagnostics, independent of core bootstrap.
use std::{io, path::PathBuf};

pub const USAGE: &str = "usage: evorch-core [--config-dir <dir>] [--web] [--foreground] [--print-renderer-helper] [--print-web-ui-digest] [--print-claude-agent-sdk-bundle]\n       evorch-core connect-stdio [--config-dir <dir>]\n       evorch-core federation rotate-instance [--config-dir <dir>]";
pub const HELP: &str = concat!(
    "usage: evorch-core [--config-dir <dir>] [--web] [--foreground] [--print-renderer-helper] [--print-web-ui-digest] [--print-claude-agent-sdk-bundle]\n",
    "\n  --print-renderer-helper  read-only diagnostic: print the configured helper path;\n",
    "                           no config, DB, socket or lock; guard bundle verification applies.\n",
    "                           EVORCH_RENDERER_EXEC overrides the colocated default.\n",
    "\n  --print-web-ui-digest    read-only diagnostic: print the digest of the web UI files this binary\n",
    "                           carries (sha256:<hex>), or `none` without any; no config, DB, socket\n",
    "                           or lock; guard bundle verification applies.\n",
    "\n  --print-claude-agent-sdk-bundle\n",
    "                           read-only diagnostic: print the Nix store path of the Claude Agent SDK\n",
    "                           bundle this binary carries, or `none` without one; no config, DB,\n",
    "                           socket or lock; guard bundle verification applies.\n",
    "\n  connect-stdio            relay stdin/stdout frames to the running core (federation peer);\n",
    "                           exit 3 when no core runs. Starts nothing, opens no database.\n",
    "  federation rotate-instance\n",
    "                           give the federation state a new instance id; required after\n",
    "                           restoring the database, before the core serves. Fails while a\n",
    "                           core runs.\n",
);

#[derive(Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Serve,
    Help,
    PrintRendererHelper,
    PrintWebUiDigest,
    PrintClaudeAgentSdkBundle,
    ConnectStdio,
    RotateInstance,
}
#[derive(Debug, Default)]
pub struct Args {
    pub config_dir: Option<PathBuf>,
    pub web: bool,
    pub launch_fd: Option<i32>,
    pub mode: Mode,
}
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut args = args.into_iter();
    let mut seen_flag = false;
    while let Some(arg) = args.next() {
        seen_flag |= arg.starts_with("-");
        match arg.as_str() {
            "--config-dir" => parsed.config_dir = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
            "--web" => parsed.web = true,
            "--foreground" => (),
            "--launch-fd" if parsed.launch_fd.is_none() => {
                parsed.launch_fd = Some(
                    args.next()
                        .ok_or(USAGE)?
                        .parse::<i32>()
                        .map_err(|error| error.to_string())?,
                );
            }
            "connect-stdio" if parsed.mode == Mode::Serve && !seen_flag => {
                parsed.mode = Mode::ConnectStdio;
            }
            "federation" if parsed.mode == Mode::Serve && !seen_flag => {
                if args.next().as_deref() != Some("rotate-instance") {
                    return Err(USAGE.into());
                }
                parsed.mode = Mode::RotateInstance;
            }
            "--print-renderer-helper" if parsed.mode == Mode::Serve => {
                parsed.mode = Mode::PrintRendererHelper;
            }
            "--print-web-ui-digest" if parsed.mode == Mode::Serve => {
                parsed.mode = Mode::PrintWebUiDigest;
            }
            "--print-claude-agent-sdk-bundle" if parsed.mode == Mode::Serve => {
                parsed.mode = Mode::PrintClaudeAgentSdkBundle;
            }
            "--help" | "-h" => {
                parsed.mode = Mode::Help;
                return Ok(parsed);
            }
            _ => return Err(USAGE.into()),
        }
    }
    Ok(parsed)
}

/// Returns true when entry is complete. The normal serve branch does not call
/// the resolver; neither diagnostic enters configuration/ownership bootstrap.
pub fn write_read_only(
    mode: &Mode,
    output: &mut impl io::Write,
    resolve: impl FnOnce() -> io::Result<PathBuf>,
    web_ui_digest: impl FnOnce() -> String,
    claude_agent_sdk_bundle: impl FnOnce() -> String,
) -> io::Result<bool> {
    match mode {
        Mode::Serve | Mode::ConnectStdio | Mode::RotateInstance => return Ok(false),
        Mode::Help => write!(output, "{HELP}")?,
        Mode::PrintRendererHelper => {
            let path = resolve()?;
            // Preserve OS path bytes, including non-UTF-8 Unix overrides.
            output.write_all(path.as_os_str().as_encoded_bytes())?;
            output.write_all(b"\n")?;
        }
        Mode::PrintWebUiDigest => writeln!(output, "{}", web_ui_digest())?,
        Mode::PrintClaudeAgentSdkBundle => writeln!(output, "{}", claude_agent_sdk_bundle())?,
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse_args(args: &[&str]) -> Result<Args, String> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }
    #[test]
    fn parses_diagnostic_and_writes_only_the_resolved_path() {
        let args = parse_args(&[
            "--config-dir",
            "/must/not/be/opened",
            "--launch-fd",
            "999",
            "--print-renderer-helper",
        ])
        .unwrap();
        assert_eq!(args.mode, Mode::PrintRendererHelper);
        let mut output = Vec::new();
        assert!(
            write_read_only(
                &args.mode,
                &mut output,
                || Ok(PathBuf::from("/installed/libexec/helper with spaces")),
                || unreachable!("the helper diagnostic does not read the web UI"),
                || unreachable!("the helper diagnostic does not read the bundle"),
            )
            .unwrap()
        );
        assert_eq!(output, b"/installed/libexec/helper with spaces\n");
    }
    #[test]
    fn invalid_diagnostic_arguments_and_resolution_fail_without_output() {
        for args in [
            vec!["--print-renderer-helper", "--unknown"],
            vec!["--print-renderer-helper", "--print-renderer-helper"],
            vec!["--config-dir"],
        ] {
            assert!(parse_args(&args).is_err());
        }
        let mut output = Vec::new();
        assert!(
            write_read_only(
                &Mode::PrintRendererHelper,
                &mut output,
                || Err(io::Error::other("cannot resolve helper")),
                || unreachable!(),
                || unreachable!(),
            )
            .is_err()
        );
        assert!(output.is_empty());
    }
    #[test]
    fn the_web_ui_digest_is_printed_alone_and_resolves_nothing() {
        let args = parse_args(&[
            "--config-dir",
            "/must/not/be/opened",
            "--print-web-ui-digest",
        ])
        .unwrap();
        assert_eq!(args.mode, Mode::PrintWebUiDigest);
        let mut output = Vec::new();
        assert!(
            write_read_only(
                &args.mode,
                &mut output,
                || panic!("the web UI digest does not resolve the helper"),
                || "sha256:abc".to_owned(),
                || unreachable!("the web UI digest does not read the bundle"),
            )
            .unwrap()
        );
        assert_eq!(output, b"sha256:abc\n");
        for args in [
            vec!["--print-web-ui-digest", "--print-renderer-helper"],
            vec!["--print-renderer-helper", "--print-web-ui-digest"],
            vec!["--print-web-ui-digest", "--print-web-ui-digest"],
        ] {
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }
    #[test]
    fn the_claude_agent_sdk_bundle_is_printed_alone_and_resolves_nothing() {
        let args = parse_args(&[
            "--config-dir",
            "/must/not/be/opened",
            "--print-claude-agent-sdk-bundle",
        ])
        .unwrap();
        assert_eq!(args.mode, Mode::PrintClaudeAgentSdkBundle);
        let mut output = Vec::new();
        assert!(
            write_read_only(
                &args.mode,
                &mut output,
                || panic!("the bundle diagnostic does not resolve the helper"),
                || panic!("the bundle diagnostic does not read the web UI"),
                || "/nix/store/x-bundle".to_owned(),
            )
            .unwrap()
        );
        assert_eq!(output, b"/nix/store/x-bundle\n");
        for args in [
            vec!["--print-claude-agent-sdk-bundle", "--print-web-ui-digest"],
            vec!["--print-renderer-helper", "--print-claude-agent-sdk-bundle"],
            vec![
                "--print-claude-agent-sdk-bundle",
                "--print-claude-agent-sdk-bundle",
            ],
        ] {
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }
    #[test]
    fn help_and_serve_do_not_resolve_or_start_anything() {
        let mut output = Vec::new();
        assert!(
            write_read_only(
                &parse_args(&["--help"]).unwrap().mode,
                &mut output,
                || panic!("help must not resolve"),
                || panic!("help must not read the web UI"),
                || panic!("help must not read the bundle"),
            )
            .unwrap()
        );
        assert!(String::from_utf8(output).unwrap().contains("read-only"));
        assert!(
            !write_read_only(
                &Mode::Serve,
                &mut Vec::new(),
                || panic!("normal entry resolves only when composing the owner"),
                || panic!("normal entry does not read the web UI"),
                || panic!("normal entry does not read the bundle"),
            )
            .unwrap()
        );
    }
}
