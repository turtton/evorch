//! GUI-independent callbacks used by the Evaluator's host tools.
use std::sync::{Arc, OnceLock};
pub type Reload = Box<dyn Fn() -> Result<(), String> + Send + Sync>;
#[derive(Default)]
pub struct EvaluatorHost {
    pub runtime: OnceLock<runtime::WeakAgentRuntime>,
    pub reload: OnceLock<Reload>,
    /// The lock of the settings saves, bound by `Areas::new` (#1750).
    pub writer: OnceLock<std::sync::Arc<tokio::sync::Mutex<()>>>,
    /// The core's credential store, which the start check composes models from.
    pub credentials: OnceLock<Arc<dyn sandbox::CredentialStore>>,
}
impl EvaluatorHost {
    fn live_runtime(&self) -> Result<runtime::AgentRuntime, String> {
        self.runtime
            .get()
            .and_then(runtime::WeakAgentRuntime::upgrade)
            .ok_or_else(|| "the runtime is not running".to_owned())
    }
}
impl eval::evaluator::EvaluatorHost for EvaluatorHost {
    fn authorize_run(&self, run_id: &str) -> Result<(), String> {
        let runtime = self
            .runtime
            .get()
            .and_then(runtime::WeakAgentRuntime::upgrade)
            .ok_or("the runtime is not running")?;
        let run = run_id.parse().map_err(|e| format!("{e}"))?;
        runtime
            .owns_background_run(run)
            .then_some(())
            .ok_or_else(|| "the initiating run is not owned by this host".into())
    }
    fn model_access(&self) -> Option<eval::evaluator::ModelAccess> {
        self.credentials
            .get()
            .map(|credentials| eval::evaluator::ModelAccess {
                credentials: Arc::clone(credentials),
                env: Arc::new(routing::ProcessEnv),
            })
    }
    fn deliver_notice(&self, run_id: &str, notice: &str) -> Result<String, String> {
        self.authorize_run(run_id)?;
        let runtime = self.live_runtime()?;
        runtime
            .deliver_notice(run_id.parse().map_err(|e| format!("{e}"))?, notice)
            .map(|run| run.to_string())
            .map_err(|error| error.to_string())
    }
    fn watch_group(
        &self,
        run_id: &str,
        group: &str,
    ) -> Result<Option<runtime::EvaluationGroupWatch>, String> {
        self.authorize_run(run_id)?;
        self.live_runtime()?
            .watch_evaluation_group(run_id.parse().map_err(|e| format!("{e}"))?, group)
            .map(Some)
            .map_err(|error| error.to_string())
    }
    fn deliver_group_notice(
        &self,
        watch: Option<runtime::EvaluationGroupWatch>,
        run_id: &str,
        notice: &str,
    ) -> Result<String, String> {
        let Some(watch) = watch else {
            return self.deliver_notice(run_id, notice);
        };
        let runtime = match self
            .authorize_run(run_id)
            .and_then(|()| self.live_runtime())
        {
            Ok(runtime) => runtime,
            Err(reason) => {
                watch.complete();
                return Err(reason);
            }
        };
        runtime
            .deliver_evaluation_notice(watch, notice)
            .map(|run| run.to_string())
            .map_err(|error| error.to_string())
    }
    fn reload_config(&self) -> Result<(), String> {
        self.reload
            .get()
            .ok_or_else(|| "the models are not composed yet".to_owned())
            .and_then(|reload| reload())
    }
    fn config_writer(&self) -> Option<std::sync::Arc<tokio::sync::Mutex<()>>> {
        self.writer.get().cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use eval::evaluator::EvaluatorHost as _;
    use event_bus::EventBus;
    use providers::{ChatResponse, Message, ToolSpec};
    use runtime::{
        AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError,
    };

    use super::EvaluatorHost;

    /// A model whose runs never get an answer, so a run stays live.
    struct Silent;

    #[async_trait::async_trait]
    impl AgentModel for Silent {
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            std::future::pending().await
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "silent".into()
        }
    }

    fn host() -> (EvaluatorHost, AgentRuntime) {
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            Arc::clone(&bus),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Silent),
        );
        let host = EvaluatorHost::default();
        assert!(host.runtime.set(runtime.downgrade()).is_ok());
        (host, runtime)
    }

    #[tokio::test]
    async fn a_group_is_tracked_only_for_a_run_this_host_owns() {
        let (host, runtime) = host();
        let owned = runtime.delegate_background(
            Role::Evaluator,
            "evaluate".into(),
            RunConfig {
                interactive: true,
                ..RunConfig::default()
            },
        );

        assert!(host.watch_group(&owned.to_string(), "g").unwrap().is_some());
        let stranger = runtime::RunId::new(999_999).to_string();
        assert!(host.watch_group(&stranger, "g").is_err());
        assert!(host.watch_group("not a run", "g").is_err());
    }

    #[tokio::test]
    async fn a_group_notice_reaches_the_run_that_can_read_it_through_the_shared_delivery() {
        let (host, runtime) = host();
        let owned = runtime.delegate_background(
            Role::Evaluator,
            "evaluate".into(),
            RunConfig {
                interactive: true,
                ..RunConfig::default()
            },
        );
        let id = owned.to_string();

        let tracked = host.watch_group(&id, "g").unwrap();
        assert_eq!(
            host.deliver_group_notice(tracked, &id, "Evaluation group g finished"),
            Ok(id.clone())
        );
        // Without a registration the notice still takes the same route.
        assert_eq!(
            host.deliver_group_notice(None, &id, "Evaluation group h finished"),
            Ok(id)
        );
        // A run this host does not own gets no notice, tracked or not.
        let stranger = runtime::RunId::new(999_999).to_string();
        assert!(
            host.deliver_group_notice(None, &stranger, "Evaluation group i finished")
                .is_err()
        );
    }
}
