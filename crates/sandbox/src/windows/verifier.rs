//! One operation for a fresh benchmark fixture. Only the shell supervisor
//! can start it and the verified image never passes through a command shell.
use super::*;
use std::sync::Mutex;
use windows_security::appcontainer::{Invocation, Verifier};

struct VerifierSandbox {
    workspace: Arc<Workspace>,
    ledger: SpawnLedger,
    plan: Mutex<Option<Verifier>>,
}

fn private_workspace(root: PathBuf, ledger: &SpawnLedger) -> Result<Arc<Workspace>, SandboxError> {
    drop(ledger.admit().map_err(|e| unavailable(e.to_string()))?);
    let workspace =
        Workspace::capture(&SandboxBoundary::new(root)).map_err(|e| unavailable(e.to_string()))?;
    let pins = workspace.pin().map_err(|e| unavailable(e.to_string()))?;
    if workspace.configured.as_os_str() != workspace.root.as_os_str()
        || !pins
            .last()
            .is_some_and(|dir| relative::verify_private_directory(dir).is_ok())
    {
        return Err(unavailable("Benchmarks need a private canonical workspace"));
    }
    Ok(Arc::new(workspace))
}

/// Only expose the synchronous isolated shell. In particular this
/// wrapper does not delegate network access or generic process starts.
struct BenchmarkAgent(WindowsSandbox);

impl Sandbox for BenchmarkAgent {
    fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        Err(unavailable("Benchmark agents require supervised commands"))
    }

    fn prepare_shell(&self, spec: ShellSpec) -> Result<ShellLaunch, SandboxError> {
        if spec.interactive {
            return Err(unavailable("Benchmark commands must be noninteractive"));
        }
        let _guard = SpawnLedger::admit_optional(self.0.ledger.as_ref())
            .map_err(|error| unavailable(error.to_string()))?;
        self.0.prepare_shell(spec)
    }
}

pub(crate) fn detect_agent(
    root: PathBuf,
    ledger: Option<&SpawnLedger>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    let ledger =
        ledger.ok_or_else(|| unavailable("A Windows benchmark requires a process owner"))?;
    let workspace = private_workspace(root, ledger)?;
    let _guard = ledger.admit().map_err(|e| unavailable(e.to_string()))?;
    Ok(Arc::new(BenchmarkAgent(WindowsSandbox {
        workspace: Ok(workspace),
        ledger: Some(ledger.clone()),
    })))
}

/// Bind a single native trial to the canonical, private verification
/// directory and to the same ledger as the trial's tool executor.
/// Call from the blocking owner after reconstructing the expected tree.
pub fn detect_benchmark_verifier(
    root: PathBuf,
    ledger: &SpawnLedger,
    plan: Verifier,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    let workspace = private_workspace(root, ledger)?;
    let _guard = ledger.admit().map_err(|e| unavailable(e.to_string()))?;
    Ok(Arc::new(VerifierSandbox {
        workspace,
        ledger: ledger.clone(),
        plan: Mutex::new(Some(plan)),
    }))
}

impl Sandbox for VerifierSandbox {
    fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        Err(unavailable("The verifier cannot run other commands"))
    }

    fn prepare_shell(&self, spec: ShellSpec) -> Result<ShellLaunch, SandboxError> {
        let _guard = self
            .ledger
            .admit()
            .map_err(|e| unavailable(e.to_string()))?;
        let mut plan = self
            .plan
            .lock()
            .map_err(|_| unavailable("Verifier unavailable"))?;
        if spec.interactive
            || !spec.extra_env.is_empty()
            || spec.cwd.as_deref().map(Path::as_os_str) != Some(self.workspace.root.as_os_str())
            || plan.as_ref().map(Verifier::command) != Some(spec.script.as_str())
        {
            return Err(unavailable(
                "Expected the original noninteractive verifier request",
            ));
        }
        Ok(ShellLaunch::Isolated(IsolatedProcess {
            purpose: Purpose::Verifier,
            workspace: self.workspace.clone(),
            ledger: Some(self.ledger.clone()),
            cwd: directory::Directory::Project(PathBuf::new()),
            git_access: None,
            command: Invocation::verifier(Arc::new(plan.take().expect("matched verifier"))),
            interactive: false,
        }))
    }
}
