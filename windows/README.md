# evorch Windows x64 preview

This experimental package builds three native Windows applications. It reuses the evorch
run argument parser, role presets, capability definitions, invocation types, frame codec, SQLite storage and patch engine.
It has a separate per-run Core and a smaller egui window. It requires neither WSL nor a
remote Core. It does not yet run the Unix workspace's persistent Core or full workbench.

## Run

Keep evorch.exe, evorch-gui.exe and evorch-core.exe together. Install
[Ollama for Windows](https://ollama.com/download/windows), start it and download
a local text model. For example, in PowerShell run the following commands.

```powershell
ollama pull qwen3:4b
ollama list
.\evorch-gui.exe
```

Enter the exact installed model name in Local model. Select a role, enter the prompt
and press Run. Orchestrator requests a plan and an exploration
in parallel before synthesizing a final answer. These delegates receive only the current prompt. Other roles make a single request.
Use a model with sufficient context for the role instructions and your prompt.

For the CLI, set the model in the current PowerShell session.

```powershell
$env:EVORCH_MODEL = "qwen3:4b"
.\evorch.exe run --project . --role orchestrator --prompt "Plan a Rust command line calculator."
```

The endpoint is http://127.0.0.1:11434/v1/chat/completions. EVORCH_PORT overrides
the local port. Use a trusted local service. The service receives the prompt and
role instructions. Each request has a five-minute timeout and a 64 KiB answer limit.
The CLI and GUI start the adjacent Core over private pipes. Closing the client
ends its Core process. An inference server may continue a submitted request.

## Continue a thread

After a successful run, the GUI fills in Thread. Keep the ID to continue or select
New thread. The CLI prints the ID on stderr. Pass it with `--thread <id>` to resume.
Use the same project directory, model, local port and role. Two concurrent runs
cannot overwrite each other. A stale run reports a conflict.

The preview saves prompts, attached file content, synthesized prompts and answers
as plain text in SQLite under `%LOCALAPPDATA%\evorch\windows-history.sqlite3`.
The CLI accepts `--user-config <private-directory>` to change that folder.
Choose a trusted directory outside your repository. The preview leaves the resident
Core database alone. Keep the thread ID to resume after restarting the app.

## Review an edit

Enter an existing UTF-8 file relative to the project in Optional project file.
Run Worker with your edit request. If the answer is a valid single-file update,
the GUI shows the destination and resulting file. Review it and choose Apply
reviewed update or Discard. If the file changed, run again. Use a trusted project
and avoid concurrent file edits during approval.

The CLI accepts `--file` immediately after `run` and prints the proposal without
writing it. The patch uses the placeholder `selected.txt`. The file you chose
is the only destination the GUI accepts.

```powershell
.\evorch.exe run --file src/main.rs --project . --role worker --prompt "Improve the error message."
```

The file limit is 128 KiB. Links, Windows reparse points and parent traversal
are rejected. Only attach content you are willing to store and send to the model.

## Scope

Shell commands, automatic project exploration, browser tools, provider registration,
the resident service and maintenance commands are unavailable. No Unix sandbox
is emulated. Approval applies only to the displayed single-file update.

## Build from the repository root

Install Rust 1.99 with the x64 MSVC toolchain and Visual Studio Build Tools with
Desktop development with C++. Use the separate manifest to keep the Unix-only
dependencies out of the preview build.

```powershell
cargo test --locked --manifest-path windows/Cargo.toml
cargo build --locked --release --manifest-path windows/Cargo.toml
```

The executables are under windows/target/release unless CARGO_TARGET_DIR is set.
The integration tests use a loopback model fixture and require no credentials.

## GitHub Actions

The Windows preview workflow runs independently of the Linux checks. Pull requests
test and upload debug executables with debug symbols disabled. To build optimized
executables, select **Windows preview** in Actions and choose **Run workflow**.
The manual run tests and uploads the release build. Download the artifact within
seven days and keep the three executables in the same directory.
