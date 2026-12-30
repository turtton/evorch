use super::args::AdminCommand;
mod recovery;
mod stop;
use core_launcher::handoff::diagnostics::connect::{Attempt, ConnectTarget, attempt};
use std::{future::Future, io::Write, pin::Pin};
use workbench_client::{
    ClientConfig, ClientError, WorkbenchClient,
    restart::{
        confirmation::confirm,
        intent::IntentError,
        session::{AdminError, RestartAdmin},
        view::{describe_failure, describe_status},
    },
};
use workbench_protocol::namespaces::lifecycle::AdminId;

use super::super::core_client::exit;

/// Everything the command needs from outside, so that the end-to-end tests can
/// give it a socket, a terminal and a Ctrl-C of their own.
pub struct AdminEnv<'a> {
    pub target: ConnectTarget,
    pub client: ClientConfig,
    /// Whether a person can be asked.
    pub terminal: bool,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// Ask the person; only used when `terminal` and no `--yes` was given.
    pub approve: &'a mut dyn FnMut(&str) -> bool,
    pub stop_confirmation: Option<&'a mut dyn FnMut() -> StopConfirmation>,
    /// Completes when the person pressed Ctrl-C.
    pub interrupt: Pin<&'a mut dyn Future<Output = ()>>,
}

pub type StopConfirmation = Pin<Box<dyn Future<Output = bool> + Send>>;

pub async fn run(command: AdminCommand, env: AdminEnv<'_>) -> u8 {
    Flow { env }.dispatch(command).await
}

struct Flow<'a> {
    env: AdminEnv<'a>,
}

fn operation_id() -> AdminId {
    AdminId::new(format!("cli-{}", uuid::Uuid::new_v4())).expect("a uuid is an admin id")
}

impl Flow<'_> {
    fn say(&mut self, text: impl AsRef<str>) {
        let _ = writeln!(self.env.out, "{}", text.as_ref());
    }

    fn warn(&mut self, text: impl AsRef<str>) {
        let _ = writeln!(self.env.err, "{}", text.as_ref());
    }

    fn fail(&mut self, error: &AdminError) -> u8 {
        let text = match error {
            AdminError::Client(error) => describe_failure(error),
            other => other.to_string(),
        };
        self.warn(text);
        exit::FAILURE
    }

    fn refuse(&mut self, error: &IntentError) -> u8 {
        self.warn(format!("{error}; nothing was sent"));
        exit::FAILURE
    }

    /// Connect to the running core. Never starts one.
    async fn connect(&mut self, interruptible: bool) -> Result<WorkbenchClient, u8> {
        let result = tokio::select! {
            result = attempt(&self.env.target, &self.env.client) => result,
            _ = self.env.interrupt.as_mut(), if interruptible => return Err(exit::INTERRUPTED),
        };
        match result {
            Ok(Attempt::Ready(core)) => Ok(core.client),
            Ok(Attempt::NotRunning) => {
                self.warn(
                    "no evorch core is running for this configuration; the management CLI never starts one",
                );
                Err(exit::FAILURE)
            }
            Ok(Attempt::NotReady(why)) => {
                self.warn(format!(
                    "the core is not ready ({why}); try again when it is"
                ));
                Err(exit::FAILURE)
            }
            Err(error) => {
                self.warn(format!("cannot reach the core: {error}"));
                Err(exit::FAILURE)
            }
        }
    }

    async fn dispatch(mut self, command: AdminCommand) -> u8 {
        let client = match self
            .connect(matches!(command, AdminCommand::Stop { .. }))
            .await
        {
            Ok(client) => client,
            Err(code) => return code,
        };
        match command {
            AdminCommand::Stop { yes } => self.stop(&client, yes).await,
            AdminCommand::Status => self.status(&client).await,
            AdminCommand::Quarantine(op) => self.quarantine(&client, op).await,
            AdminCommand::Graphs(op) => self.graphs(&client, op).await,
        }
    }

    async fn status(&mut self, client: &WorkbenchClient) -> u8 {
        match RestartAdmin::new(client).status().await {
            Ok(status) => {
                for line in describe_status(&status) {
                    self.say(line);
                }
                exit::SUCCESS
            }
            Err(error) => self.fail(&error),
        }
    }

    /// The person's yes, or the reason there is none. Asking only happens at a
    /// terminal and only without `--yes`.
    fn confirmed(
        &mut self,
        yes: bool,
        question: &str,
    ) -> Result<workbench_client::restart::confirmation::Confirmed, u8> {
        let approved = !yes && self.env.terminal && (self.env.approve)(question);
        confirm(self.env.terminal, yes, approved).map_err(|_| {
            self.warn(
                "this needs your confirmation: pass --yes, or run in a terminal and answer yes; nothing was sent",
            );
            exit::FAILURE
        })
    }

    fn interrupted(&mut self, op: &AdminId) -> u8 {
        self.warn(format!(
            "stopped waiting (Ctrl-C). Nothing was cancelled or stopped: operation {} goes on in the core. Read it with `evorch core restart status`",
            op.as_str()
        ));
        exit::INTERRUPTED
    }
}
