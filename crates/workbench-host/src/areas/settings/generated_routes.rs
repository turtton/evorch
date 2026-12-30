//! Preview of the routes the models.dev grouping proposes; the person adds the selected ones
//! through the applying saves (`saved_apply`).
use std::sync::Arc;

use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::OperationId,
    namespaces::settings::{GeneratedRoutePreview, PrepareGeneratedRoutes},
    operation::OperationState,
};

use super::{Done, Failure, Inner, SettingsArea, State, error, lock, store::PreparedRoutes};

/// The preview of the finished preparing operation `id`, while it is retained.
fn prepared(state: &State, id: &OperationId) -> Option<Arc<PreparedRoutes>> {
    let ready = state
        .operations
        .get(id)
        .is_some_and(|op| op.operation.state == OperationState::Ready);
    state
        .generated_routes
        .as_ref()
        .filter(|held| ready && &held.view.prepare_id == id)
        .cloned()
}

const GONE: &str = "The proposed routes are no longer available. Generate them again.";

impl SettingsArea {
    /// What the finished preparing operation `id` proposes. Answered from what it held on to;
    /// nothing is read.
    ///
    /// # Errors
    /// `NotFound` for an operation the core does not hold, or whose preview was replaced.
    pub fn generated_route_preview(
        &self,
        id: &OperationId,
    ) -> Result<GeneratedRoutePreview, WorkbenchError> {
        prepared(&lock(&self.inner()?.state), id)
            .map(|held| held.view.clone())
            .ok_or_else(|| error(ErrorCode::NotFound, GONE, RetryAdvice::Never))
    }
}

impl Inner {
    pub(super) fn prepared_routes(&self, id: &OperationId) -> Result<Arc<PreparedRoutes>, Failure> {
        prepared(&lock(&self.state), id).ok_or_else(|| Failure {
            code: ErrorCode::NotFound,
            message: GONE.into(),
        })
    }

    pub(super) async fn prepare_generated_routes(
        &self,
        command: PrepareGeneratedRoutes,
    ) -> Result<Done, Failure> {
        // Only what is cached is read, as for a provider save: nothing waits for the network.
        let catalog = catalog::ModelCatalog::load_cached(&self.store.dir().join("catalog"))
            .await
            .map_err(|_| Failure {
                code: ErrorCode::NotFound,
                message: "models.dev data is not available yet. Try again later.".into(),
            })?;
        let _writer = self.writer.lock().await;
        let store = self.store.clone();
        let held =
            Self::blocking(move || store.prepare_generated_routes(command, Arc::new(catalog)))
                .await??;
        lock(&self.state).generated_routes = Some(Arc::new(held));
        Ok(Done {
            revision: None,
            message: None,
        })
    }
}
