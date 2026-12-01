//! Concrete feature services and `conn-mcp` port wiring.
//!
//! `Deps` and `EngineHooks` hold [`ServerFeatures`] with the concrete services so RPC methods,
//! HTTP routes and engine cleanup hooks can call their full surfaces, while `/mcp` receives
//! trait-object ports through [`ServerFeatures::to_mcp`].

use std::sync::Arc;

use conn_contract::{ScheduledTask, ScheduledTaskListResult};
use conn_engine::BoxFuture;
use conn_mcp::{
    AnnotationsPort, PanelsPort, ScheduledTaskRunOutcome, ScheduledTaskUpsertError,
    ScheduledTasksPort, SecretsPort, TestLoginsPort,
};
use serde_json::Value;

/// The concrete feature services built once in `serve::feature_services` and shared by
/// `Deps`, `EngineHooks` and `/mcp`.
#[derive(Clone, Debug, Default)]
pub struct ServerFeatures {
    /// The browser: preview tabs and the HTML preview.
    pub preview: Option<conn_preview::tabs::Preview>,
    /// Device hosts; without them the device methods and tools answer that device access is off.
    pub devices: Option<conn_devices::Devices>,
    /// Scheduled tasks; without it the scheduled task methods and tools are not served.
    pub scheduled_tasks: Option<conn_features::scheduled::ScheduledTasks>,
    /// Annotations; without it the annotation methods and tools are not served.
    pub annotations: Option<crate::services::annotations::Annotations>,
    /// Shared by `secrets.answerRequest` and the agent secret tools.
    pub secrets: Option<crate::services::secrets::SecretRequests>,
    pub test_logins: Option<crate::services::test_logins::TestLogins>,
    /// Shared by `panels.requests`, `panels.respond` and the agent panel tools.
    pub panels: Option<crate::services::panels::PanelBroker>,
    /// Each thread call's compact result, for ACP agents that drop it (`McpProviderSessions`).
    pub tool_results: Option<conn_provider::McpToolResults>,
}

impl ServerFeatures {
    /// Adapts these services to the decoupled [`conn_mcp::Features`] ports.
    pub fn to_mcp(&self) -> conn_mcp::Features {
        conn_mcp::Features {
            preview: self.preview.clone(),
            devices: self.devices.clone(),
            scheduled_tasks: self
                .scheduled_tasks
                .clone()
                .map(|tasks| Arc::new(ScheduledTasksAdapter(tasks)) as Arc<dyn ScheduledTasksPort>),
            annotations: self
                .annotations
                .clone()
                .map(|store| Arc::new(store) as Arc<dyn AnnotationsPort>),
            secrets: self
                .secrets
                .clone()
                .map(|store| Arc::new(store) as Arc<dyn SecretsPort>),
            test_logins: self
                .test_logins
                .clone()
                .map(|store| Arc::new(store) as Arc<dyn TestLoginsPort>),
            panels: self
                .panels
                .clone()
                .map(|broker| Arc::new(broker) as Arc<dyn PanelsPort>),
            tool_results: self.tool_results.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScheduledTasksAdapter(pub conn_features::scheduled::ScheduledTasks);

impl ScheduledTasksPort for ScheduledTasksAdapter {
    fn list(&self) -> BoxFuture<'_, ScheduledTaskListResult> {
        Box::pin(async move { self.0.list().await })
    }

    fn find(&self, id: &str) -> BoxFuture<'_, Option<ScheduledTask>> {
        let id = id.to_owned();
        Box::pin(async move { self.0.find(&id).await })
    }

    fn upsert(
        &self,
        input: Value,
    ) -> BoxFuture<'_, Result<ScheduledTask, ScheduledTaskUpsertError>> {
        Box::pin(async move {
            let decoded: conn_features::scheduled::UpsertInput = serde_json::from_value(input)
                .map_err(|e| {
                    ScheduledTaskUpsertError::Internal(format!("bad scheduled task input: {e}"))
                })?;
            self.0.upsert(decoded).await.map_err(|error| match error {
                conn_features::scheduled::Failure::Task(err) => {
                    ScheduledTaskUpsertError::Task(err.message)
                }
                conn_features::scheduled::Failure::Invalid(msg) => {
                    ScheduledTaskUpsertError::Invalid(msg)
                }
            })
        })
    }

    fn delete(&self, id: &str) -> BoxFuture<'_, Result<String, String>> {
        let id = id.to_owned();
        Box::pin(async move { self.0.delete(&id).await.map_err(|e| e.message) })
    }

    fn run_now(&self, id: &str) -> BoxFuture<'_, Result<ScheduledTaskRunOutcome, String>> {
        let id = id.to_owned();
        Box::pin(async move {
            self.0
                .run_now(&id)
                .await
                .map(|outcome| ScheduledTaskRunOutcome {
                    task: outcome.task,
                    thread_id: outcome.thread_id,
                })
                .map_err(|e| e.message)
        })
    }
}
