fn main() -> std::process::ExitCode {
    let argv: Vec<_> = std::env::args().skip(1).collect();
    if argv == ["--help"] || argv.is_empty() {
        println!(
            "evorch run [--file <relative-path>] --project <dir> --role <role> --prompt <text> [--thread <id>] [--user-config <dir>] [--no-wait]\nWindows preview. Set EVORCH_MODEL to a local Ollama model."
        );
        return std::process::ExitCode::SUCCESS;
    }
    match evorch_windows::run(argv, None) {
        Ok(response) => {
            let id = response.thread;
            let text = response.answer;
            eprintln!("Thread {id}");
            println!("{}", text.replace('\x1b', "\\x1b"));
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("evorch: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
