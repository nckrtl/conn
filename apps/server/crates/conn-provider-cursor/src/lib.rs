//! The Grok Build provider (driver `cursor`): runs the official Grok Build SDK (`@cursor/sdk`,
//! still published under Cursor's name) in the SDK host (`helpers/sdk-host`, driver
//! `drivers/cursor.mjs`), as T3's `packages/provider-cursor` runs it in its SDK worker, and
//! implements [`conn_provider::Provider`].
//!
//! - [`status`]: the provider entry, with the account and models the SDK reads.
//! - [`model`]: model selections, options and context windows (`sdkModel.ts`).
//! - [`options`]: the SDK's `AgentOptions` and MCP servers.
//! - [`mapper`]: SDK interaction updates → `ProviderEvent`s (pure, replay-tested).
//! - [`session`]: the `Session` implementation.
//!
//! See `README.md` for what is ported and what is not.

pub mod mapper;
pub mod model;
pub mod options;
pub mod prompt;
pub mod session;
pub mod status;
mod tools;
mod transport;

#[cfg(test)]
mod replay_tests;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use conn_contract::{ProviderCapabilities, ProviderInstanceId, from_json};
use conn_provider::{
    BoxFuture, OpenSessionInput, OpenedSession, Provider, ProviderError, ProviderResult,
};
use conn_provider_support::sdk_host::{Helper, HelperCommand, HostDriver};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub use prompt::Texts;
pub use session::{Catalog, CursorSession, SharedCatalog};
pub use status::CursorSettings;

/// The contract's `ProviderDriverKind`. The SDK and T3 keep Cursor's id.
pub const DRIVER: &str = "cursor";
/// T3's label for the driver since the rename (`PROVIDER_DISPLAY_NAMES`).
pub const DISPLAY_NAME: &str = "Grok Build";
/// Conn's own MCP server name (T3's `t3-code`).
pub const MCP_SERVER: &str = "conn";

/// The SDK host driver this crate uses.
pub const HOST_DRIVER: HostDriver = HostDriver {
    name: "cursor",
    encode: |value| value.to_string(),
};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("conn-provider-cursor lock poisoned")
}

/// `CursorProviderCapabilitiesV2`.
pub fn capabilities() -> Value {
    json!({
        "sessions": {
            "supportsMultipleProviderThreadsPerSession": false,
            "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true,
            "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false,
        },
        "threads": {
            "canCreateEmptyThread": true,
            "canReadThreadSnapshot": true,
            "canRollbackThread": true,
            "canForkThread": false,
            "canForkFromTurn": false,
            "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true,
        },
        "turns": {
            "exposesNativeTurnId": true,
            "emitsTurnStarted": true,
            "emitsTurnCompleted": true,
            "supportsInterrupt": true,
            "supportsNativeResume": true,
            "supportsActiveSteering": true,
            "activeSteeringInterruptsTools": true,
            "activeSteeringAcceptsAttachments": false,
            "supportsSteeringByInterruptRestart": true,
            "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong",
        },
        "streaming": {
            "streamsAssistantText": true,
            "streamsReasoning": true,
            "streamsToolOutput": true,
            "streamsPlanText": true,
            "emitsMessageCompleted": true,
        },
        "tools": {
            "exposesToolItemIds": true,
            "emitsToolStarted": true,
            "emitsToolCompleted": true,
            "emitsToolOutput": true,
            "supportsMcpTools": true,
            "supportsDynamicToolCallbacks": false,
            "supportsBackgroundWait": true,
        },
        "approvals": {
            "supportsCommandApproval": false,
            "supportsFileReadApproval": false,
            "supportsFileChangeApproval": false,
            "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": false,
            "approvalCallbacksAreLiveOnly": false,
            "approvalsCanOriginateFromSubagents": false,
        },
        "planning": {
            "emitsPlanUpdated": true,
            "emitsTodoList": true,
            "emitsProposedPlan": true,
            "supportsStructuredQuestions": false,
            "planDeltasHaveItemIds": true,
        },
        "subagents": {
            "supportsSubagents": true,
            "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": true,
            "canWaitForSubagents": true,
            "canCloseSubagents": false,
            "canForkSubagentThread": false,
        },
        "context": {
            "acceptsSystemContext": false,
            "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true,
            "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true,
            "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true,
            "maxRecommendedHandoffChars": null,
        },
        "checkpointing": {
            "appCanCheckpointFilesystem": true,
            "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true,
            "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": true,
        },
        "identity": {
            "nativeThreadIds": "strong",
            "nativeTurnIds": "strong",
            "nativeItemIds": "weak",
            "nativeRequestIds": "none",
        },
        "runtimePolicy": {"enforcement": "native"},
    })
}

/// What the server hands every Grok Build instance.
#[derive(Clone, Debug)]
pub struct CursorConfig {
    /// The SDK host.
    pub helper: HelperCommand,
    /// Where `conn-files` keeps attachments.
    pub attachments_dir: Option<PathBuf>,
    pub texts: Texts,
    /// Run the status check through the SDK host; checks turn it off.
    pub status_probe: bool,
}

pub struct CursorProvider {
    instance_id: ProviderInstanceId,
    config: CursorConfig,
    settings: CursorSettings,
    helper: Helper,
    status: Mutex<Option<Value>>,
    catalog: SharedCatalog,
}

impl std::fmt::Debug for CursorProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorProvider")
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

/// The SDK host for Grok Build: its own host process (T3 runs the Cursor SDK in its own
/// worker process too; the SDK sets process-wide state such as its transport and an
/// unhandled-rejection guard). Every Grok Build instance shares it.
pub fn cursor_host(command: HelperCommand) -> Helper {
    Helper::new(command, DRIVER, HOST_DRIVER)
}

impl CursorProvider {
    /// The provider for one `providerInstances` entry (`None`: the default instance).
    pub fn for_instance(
        instance_id: ProviderInstanceId,
        config: CursorConfig,
        entry: Option<&Value>,
        helper: &Helper,
    ) -> Self {
        let settings = CursorSettings::from_instance(entry);
        let pending = status::initial_entry(
            instance_id.as_str(),
            &settings,
            &conn_support::time::now_iso(),
        );
        let helper = helper.for_instance(instance_id.as_str());
        Self {
            instance_id,
            config,
            settings,
            helper,
            status: Mutex::new(Some(pending)),
            catalog: Arc::new(Mutex::new(Catalog::default())),
        }
    }

    fn host_env() -> Vec<(String, String)> {
        conn_support::login_env::child_env()
    }
}

impl Provider for CursorProvider {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn driver(&self) -> &str {
        DRIVER
    }

    fn capabilities(&self) -> BoxFuture<'_, ProviderResult<ProviderCapabilities>> {
        Box::pin(async {
            from_json(capabilities()).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })
        })
    }

    fn server_provider_entry(&self, _checked_at: &str) -> Option<Value> {
        lock(&self.status).clone()
    }

    /// `checkCursorProviderStatus` with this instance's settings: the account and the
    /// models through the SDK in the host.
    fn refresh_status(&self, instance: Option<Value>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let settings = match &instance {
                Some(entry) => CursorSettings::from_instance(Some(entry)),
                None => self.settings.clone(),
            };
            let now = conn_support::time::now_iso();
            let host_env = Self::host_env();
            let api_key = settings.api_key(&host_env);
            let timeout = settings.catalog_timeout(&host_env);
            if !self.config.status_probe && settings.enabled {
                return;
            }
            let catalog = if settings.enabled && api_key.is_some() {
                let read = |key: String| {
                    let helper = self.helper.clone();
                    async move {
                        match tokio::time::timeout(
                            timeout,
                            helper.function("catalog", json!([{"apiKey": key}]), None, timeout),
                        )
                        .await
                        {
                            Err(_) => status::Catalog::TimedOut,
                            Ok(Ok(reply)) => status::Catalog::Read(reply),
                            Ok(Err(error)) if error.to_string().contains("timed out") => {
                                status::Catalog::TimedOut
                            }
                            Ok(Err(error)) => status::Catalog::HostFailed(error.to_string()),
                        }
                    }
                };
                let key = api_key.clone().unwrap_or_default();
                // One slow read should not flip the provider to error: T3 reads twice.
                let first = read(key.clone()).await;
                let result = match first {
                    status::Catalog::TimedOut => read(key).await,
                    other => other,
                };
                if let status::Catalog::HostFailed(detail) = &result {
                    eprintln!("conn-provider-cursor: Cursor SDK catalog probe failed: {detail}");
                }
                if let status::Catalog::Read(reply) = &result
                    && reply["models"]["ok"] == true
                    && let Some(models) = reply["models"]["value"].as_array()
                    && !models.is_empty()
                {
                    lock(&self.catalog).sdk_models = models.clone();
                }
                Some(result)
            } else {
                None
            };
            let entry = status::checked_entry(
                self.instance_id.as_str(),
                &settings,
                &now,
                api_key.is_some(),
                catalog,
                timeout,
            );
            // A failed check lists only custom models, so keep the last loaded catalog.
            if let Some(models) = entry["models"].as_array()
                && models.iter().any(|m| m["isCustom"] != true)
            {
                lock(&self.catalog).models = models.clone();
            }
            self.helper.stop_if_idle().await;
            *lock(&self.status) = Some(entry);
        })
    }

    fn refresh_models(&self) -> Option<BoxFuture<'_, ProviderResult<()>>> {
        Some(Box::pin(async {
            self.refresh_status(None).await;
            Ok(())
        }))
    }

    fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
        Box::pin(async move {
            let (tx, events) = mpsc::channel(session::EVENT_CAPACITY);
            let now = conn_support::time::now_iso();
            let selection = conn_contract::to_json(&input.model_selection);
            let cwd = input.runtime_policy.cwd.clone().unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/".into())
            });
            let provider_session = from_json(json!({
                "id": input.provider_session_id.as_str(),
                "driver": DRIVER,
                "providerInstanceId": self.instance_id.as_str(),
                "status": "ready",
                "cwd": cwd,
                "model": selection["model"],
                "capabilities": capabilities(),
                "createdAt": now,
                "updatedAt": now,
                "lastError": null,
            }))
            .map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })?;
            let api_key = self.settings.api_key(&Self::host_env());
            if api_key.is_none() {
                return Err(ProviderError::Failed {
                    operation: "open_session",
                    detail: "Sign in with Grok Build or add CURSOR_API_KEY in provider settings."
                        .into(),
                });
            }
            let resume_cwd = input
                .resume_from_session
                .as_ref()
                .and_then(|s| conn_contract::to_json(s)["cwd"].as_str().map(str::to_owned));
            let session = CursorSession::open(session::OpenInput {
                id: input.provider_session_id,
                thread_id: input.thread_id.as_str().to_owned(),
                model_selection: selection,
                runtime_policy: input.runtime_policy,
                resume_cwd,
                mcp_servers: input.mcp_servers,
                config: session::SessionConfig {
                    instance_id: self.instance_id.as_str().to_owned(),
                    api_key,
                    texts: self.config.texts.clone(),
                    attachments_dir: self.config.attachments_dir.clone(),
                },
                catalog: self.catalog.clone(),
                helper: self.helper.clone(),
                events: tx,
            });
            Ok(OpenedSession {
                session: Box::new(session),
                events,
                provider_session,
                // A session's close stops every shell, so idle release waits for them.
                background_tasks_end_with_process: true,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_decode_as_the_contract() {
        let decoded: ProviderCapabilities = from_json(capabilities()).unwrap();
        let back = conn_contract::to_json(&decoded);
        assert_eq!(back["approvals"]["supportsCommandApproval"], false);
        assert_eq!(back["threads"]["canRollbackThread"], true);
    }
}
