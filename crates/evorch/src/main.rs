//! evorch コマンドのバイナリエントリポイントです。コマンドの振り分けは `evorch::cli` です。
//!
//! `evorch` is a thin client (ADR 0045 §20): it parses the command line, reaches (or
//! starts) the core over the protocol and prints the result. It is not a caller of the process
//! guard, because it has no guarded child: the core it may start binds itself, and the tools
//! that need the database or the runtime run in `evorch-offline`, which binds itself.

use std::process::ExitCode;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    evorch::cli::dispatch(std::env::args().skip(1).collect())
}
