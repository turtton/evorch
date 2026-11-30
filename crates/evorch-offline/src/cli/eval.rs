//! `evorch eval clean ...` (see [`crate::eval_clean`]): removes workspaces on the local disk.
use std::process::ExitCode;

pub fn main(argv: Vec<String>) -> ExitCode {
    let args = match crate::eval_clean::parse_args(argv.into_iter()) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(1);
        }
    };
    // `Ok` goes to stdout (exit 0); a failed cleanup and an unresolvable directory go to
    // stderr (exit 1), as the command always did.
    match crate::eval_clean::clean(args) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(text) => {
            eprintln!("{text}");
            ExitCode::from(1)
        }
    }
}
