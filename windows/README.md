# Windows x64

The Windows build uses the workspace's egui workbench, CLI, resident Core,
offline helper and JavaScript worker on one Windows PC. WSL is unnecessary.
Windows support is in development. See the limitations below before using it
for a project that requires automated command execution.

## Run

Extract the Windows workflow artifact. In PowerShell, change into its
`target\debug` directory (or `target\release` for a manual build).
Keep all five executables together in a directory writable only by trusted users.

```powershell
.\evorch-gui.exe
```

Let evorch create its private configuration under
`%LOCALAPPDATA%\evorch\config` on local NTFS. Avoid shared folders and
junctions. GUI and CLI start or reuse the Core for that configuration.
Exiting the client leaves the Core running.

Live evaluation inspection works on local drive paths when the database
and its existing SQLite `-wal` and `-shm` files are present. The reader pins
the files and their parent directories against replacement until it closes.
It refuses a missing side file instead of creating it.

In **Model Settings → Providers**, configure an API-key provider, enable
models, save and select **Reload models**. Assign a model to the worker
in **Agent Roles**. From the same directory, try the CLI with an existing project.

```powershell
.\evorch.exe run --project C:\work\example --role worker --prompt 'Summarize this project'
```

## Build from the repository

Install x64 MSVC Rust (see the workspace rust-version), Visual Studio 2022
Build Tools with Desktop development with C++ and a Windows SDK, and Git.

```powershell
cargo build --locked -p evorch -p gui -p evorch-core -p evorch-offline -p evorch-js-worker --bin evorch --bin evorch-gui --bin evorch-core --bin evorch-offline --bin evorch-js-worker
.\windows\smoke.ps1 target/debug
```

The optional local browser pane requires a matching CEF runtime. The basic
CI artifact omits it. To build the renderer separately on MSVC, run the
following and place the contents of the new bundle beside the GUI. The
packager needs the official matching CEF bootstrapc.exe and resources.
Pass -CefDir if they are staged outside target/release.

```powershell
cargo build --locked --release -p evorch-renderer --lib
.\crates\evorch-renderer\package-windows.ps1 -BuildDir target/release -Destination renderer-bundle
```

## Current limitations

* Agent shell commands default to isolated mode. Isolated and network-only
  agent commands fail closed. The sandboxed JavaScript
  worker is unavailable. Job Objects only manage process lifetime.
* Explicit host shell requests use Windows PowerShell without a profile.
  They require a justification and follow the same escalation settings as
  Linux, including separate decisions for stdin. The default is automatic
  review. User review prompts for permission, off refuses and yolo skips
  review. Host commands inherit the Core environment and have the user's
  file and network access. There is no fallback from isolated to host.
  Interactive host jobs use ConPTY on Windows 10 version 1809 or later.
  Enter is sent as a carriage return and closing input sends Ctrl-Z and
  Enter. Programs that do not honor terminal EOF may need a stop request.
  The interactive local terminal runs with the signed-in user's permissions.
* Opening HTML in the system default app requires NTFS zone streams.
  The verified page is saved in a private temporary directory and marked
  as Internet content before the Windows shell receives it.
* Linux-specific Claude Agent SDK isolation,
  automatic update/restart and administrative operations are unavailable.
* Replaying untracked symbolic links requires Developer Mode or the
  Windows privilege to create links. Only relative links to existing
  local files and directories inside the clone are supported. Dangling
  targets and paths through other links are refused.
* Core scans the user temp directory on cold startup for private managed
  scratch roots older than seven days. A live lease prevents collection.
  For fixed scratch and attachments the owner must be absent and its
  parent accessible. Unmarked roots, reparse points and ambiguous entries
  are retained. Scans inspect up to 65,536 base entries, with limits of
  8,192 entries per directory and 65,536 entries per managed tree.
* Applying a confirmed file improvement requires a local fixed NTFS
  drive with Transactional NTFS (TxF) available. Microsoft has deprecated
  TxF. Unsupported volumes or conflicts with open editors can prevent
  an apply. The app never retries with a nontransactional write.
* The Windows artifact is unsigned. Native CEF display, provider sign-in
  and full interactive sessions require additional verification.
