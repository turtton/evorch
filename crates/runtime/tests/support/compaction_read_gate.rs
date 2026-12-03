use serde_json::Value;
use tokio::sync::Notify;
use tools::{Permissions, Tool, ToolError, ToolResult};

pub struct ReadGate<T> {
    inner: T,
    pub started: Notify,
    pub release: Notify,
}

impl<T> ReadGate<T> {
    pub fn second_read(inner: T) -> Self {
        Self {
            inner,
            started: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl<T: Tool> Tool for ReadGate<T> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> Value {
        self.inner.schema()
    }

    fn permissions(&self) -> Permissions {
        self.inner.permissions()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        if input["index"] == 1 {
            self.started.notify_one();
            self.release.notified().await;
        }
        self.inner.execute(input).await
    }
}
