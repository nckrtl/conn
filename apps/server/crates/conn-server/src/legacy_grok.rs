//! The retired Grok ACP integration (driver `grok`), as T3 keeps it since #46363 replaced it
//! with the Grok Build SDK (driver `cursor`): an instance configured with it is listed
//! unavailable with T3's reason (`buildUnavailableProviderSnapshot` in
//! `ProviderInstanceRegistry.ts`), never runs, and keeps its settings and credentials. Its
//! threads stay readable; continuing one needs another provider, which carries the
//! conversation over (`supportsProviderSwitchingViaHandoff`).

use conn_contract::{ProviderCapabilities, ProviderInstanceId};
use conn_provider::{
    BoxFuture, OpenSessionInput, OpenedSession, Provider, ProviderError, ProviderResult,
};
use conn_provider_support::instance::InstanceEnvelope;
use serde_json::{Map, Value, json};

use crate::settings::LEGACY_GROK_DRIVER;

/// `PROVIDER_DISPLAY_NAMES.grok`.
pub const DISPLAY_NAME: &str = "Grok Build (legacy ACP)";
/// The registry's reason for a configured `grok` instance.
pub const UNAVAILABLE_REASON: &str = "The legacy Grok Build ACP integration was retired. You can read existing threads and start new work with Grok Build.";
/// `ProviderAdapterRegistryLookupError`'s message for `grok`.
pub const RETIRED_MESSAGE: &str =
    "The legacy Grok Build ACP integration was retired. Choose another provider to continue.";

#[derive(Debug)]
pub struct LegacyGrokProvider {
    instance_id: ProviderInstanceId,
    display_name: String,
    accent_color: Option<String>,
}

impl LegacyGrokProvider {
    /// The provider for a configured `grok` entry. The default instance (no entry) is not
    /// offered: T3 lists only configured instances of a driver it no longer has.
    pub fn for_instance(instance_id: ProviderInstanceId, entry: Option<&Value>) -> Option<Self> {
        let entry = entry?;
        let envelope = InstanceEnvelope::parse(Some(entry), false);
        Some(Self {
            instance_id,
            display_name: envelope
                .display_name
                .unwrap_or_else(|| DISPLAY_NAME.to_owned()),
            accent_color: envelope.accent_color,
        })
    }
}

/// `buildUnavailableProviderSnapshot`.
pub fn unavailable_entry(
    instance_id: &str,
    display_name: &str,
    accent_color: Option<&str>,
    checked_at: &str,
) -> Value {
    let mut entry = Map::new();
    for (key, value) in [
        ("displayName", json!(display_name)),
        ("enabled", json!(false)),
        ("installed", json!(false)),
        ("version", Value::Null),
        ("status", json!("disabled")),
        ("auth", json!({"status": "unknown"})),
        ("checkedAt", json!(checked_at)),
        ("message", json!(UNAVAILABLE_REASON)),
        ("models", json!([])),
        ("slashCommands", json!([])),
        ("skills", json!([])),
        ("instanceId", json!(instance_id)),
    ] {
        entry.insert(key.into(), value);
    }
    if let Some(color) = accent_color {
        entry.insert("accentColor".into(), json!(color));
    }
    entry.insert("driver".into(), json!(LEGACY_GROK_DRIVER));
    entry.insert("availability".into(), json!("unavailable"));
    entry.insert("unavailableReason".into(), json!(UNAVAILABLE_REASON));
    Value::Object(entry)
}

impl Provider for LegacyGrokProvider {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn driver(&self) -> &str {
        LEGACY_GROK_DRIVER
    }

    fn capabilities(&self) -> BoxFuture<'_, ProviderResult<ProviderCapabilities>> {
        Box::pin(async {
            Err(ProviderError::Failed {
                operation: "capabilities",
                detail: RETIRED_MESSAGE.into(),
            })
        })
    }

    fn server_provider_entry(&self, checked_at: &str) -> Option<Value> {
        Some(unavailable_entry(
            self.instance_id.as_str(),
            &self.display_name,
            self.accent_color.as_deref(),
            checked_at,
        ))
    }

    fn open_session(
        &self,
        _input: OpenSessionInput,
    ) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
        Box::pin(async {
            Err(ProviderError::Failed {
                operation: "open_session",
                detail: RETIRED_MESSAGE.into(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_configured_instances_are_listed_and_never_run() {
        assert!(LegacyGrokProvider::for_instance("grok".into(), None).is_none());
        let entry = json!({"driver": "grok", "enabled": true, "displayName": "Work Grok",
            "environment": [{"name": "XAI_API_KEY", "value": "kept"}]});
        let provider = LegacyGrokProvider::for_instance("grok".into(), Some(&entry)).unwrap();
        let listed = provider
            .server_provider_entry("2026-12-08T00:00:00.000Z")
            .unwrap();
        assert_eq!(listed["availability"], "unavailable");
        assert_eq!(listed["unavailableReason"], UNAVAILABLE_REASON);
        assert_eq!(listed["displayName"], "Work Grok");
        assert_eq!(listed["enabled"], false);
        assert_eq!(listed["driver"], "grok");
        assert!(listed.get("setup").is_none());
        let unnamed =
            LegacyGrokProvider::for_instance("grokOld".into(), Some(&json!({"driver": "grok"})))
                .unwrap();
        assert_eq!(
            unnamed.server_provider_entry("x").unwrap()["displayName"],
            DISPLAY_NAME
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_is_refused_with_t3s_message() {
        let provider =
            LegacyGrokProvider::for_instance("grok".into(), Some(&json!({"driver": "grok"})))
                .unwrap();
        let error = provider
            .open_session(OpenSessionInput {
                thread_id: "t".into(),
                provider_session_id: "s".into(),
                model_selection: conn_contract::from_json(json!({"instanceId": "grok", "model": "grok-build"})).unwrap(),
                runtime_policy: conn_contract::from_json(json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": null})).unwrap(),
                resume_from_session: None,
                mcp_servers: vec![],
                host: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains(RETIRED_MESSAGE));
    }
}
