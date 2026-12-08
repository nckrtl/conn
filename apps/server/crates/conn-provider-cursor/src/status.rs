//! The provider entry (`ServerProvider`) for a Grok Build instance, as T3's `status.ts`
//! (`buildInitialCursorProviderSnapshot`, `checkCursorProviderStatus`) and the driver's
//! `stampSnapshot` build it. The account and model list come from the SDK (`Cursor.me`,
//! `Cursor.models.list`) in the SDK host: T3 reads the same two routes (`/v1/me`, `/v1/models`)
//! over HTTP, and this server never calls a provider's API itself.

use std::time::Duration;

use conn_provider_support::instance::{InstanceEnv, InstanceEnvelope};
use serde_json::{Map, Value, json};

use crate::{DISPLAY_NAME, DRIVER};

/// `CURSOR_SDK_CATALOG_TIMEOUT_MS`.
pub const CATALOG_TIMEOUT: Duration = Duration::from_millis(15_000);
/// The variable the SDK and T3 read the API key from.
pub const API_KEY_ENV: &str = "CURSOR_API_KEY";
/// `T3CODE_CURSOR_PROBE_TIMEOUT_MS` (`resolveProviderProbeTimeoutMs("cursor", ...)`).
const PROBE_TIMEOUT_ENV: &str = "T3CODE_CURSOR_PROBE_TIMEOUT_MS";

/// `CursorSettings` with the instance envelope.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CursorSettings {
    /// Off unless the settings turn it on (T3's decoding default).
    pub enabled: bool,
    pub custom_models: Vec<Value>,
    pub display_name: Option<String>,
    pub accent_color: Option<String>,
    pub environment: InstanceEnv,
}

impl CursorSettings {
    /// From `providerInstances[id]` (`None`: the default instance, unconfigured).
    pub fn from_instance(entry: Option<&Value>) -> Self {
        let envelope = InstanceEnvelope::parse(entry, false);
        Self {
            enabled: envelope.enabled,
            custom_models: envelope.config["customModels"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            display_name: envelope.display_name,
            accent_color: envelope.accent_color,
            environment: envelope.environment,
        }
    }

    /// The API key T3 runs with: `mergeProviderInstanceEnvironment` (the server's environment,
    /// then the instance's) `CURSOR_API_KEY`, trimmed. The value only goes to the SDK.
    pub fn api_key(&self, host_env: &[(String, String)]) -> Option<String> {
        self.environment
            .get(API_KEY_ENV)
            .or_else(|| {
                host_env
                    .iter()
                    .rev()
                    .find(|(k, _)| k == API_KEY_ENV)
                    .map(|(_, v)| v.as_str())
            })
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
    }

    /// `resolveProviderProbeTimeoutMs("cursor", 15000, environment)`.
    pub fn catalog_timeout(&self, host_env: &[(String, String)]) -> Duration {
        let raw = self.environment.get(PROBE_TIMEOUT_ENV).or_else(|| {
            host_env
                .iter()
                .rev()
                .find(|(k, _)| k == PROBE_TIMEOUT_ENV)
                .map(|(_, v)| v.as_str())
        });
        raw.and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map_or(CATALOG_TIMEOUT, Duration::from_millis)
    }
}

fn empty_capabilities() -> Value {
    json!({ "optionDescriptors": [] })
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `readCustomModelEntries`.
fn custom_model_entries(custom: &[Value]) -> Vec<(String, String, Option<Value>)> {
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for raw in custom {
        let (slug, name, capabilities) = match raw {
            Value::String(s) => (Some(s.trim().to_owned()), None, None),
            Value::Object(o) => (
                o.get("slug").and_then(trimmed),
                o.get("name").and_then(trimmed),
                o.get("capabilities").filter(|c| !c.is_null()).map(|c| {
                    json!({"optionDescriptors": c.get("optionDescriptors").cloned().unwrap_or_else(|| json!([]))})
                }),
            ),
            _ => continue,
        };
        let Some(slug) = slug.filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(slug.clone()) {
            continue;
        }
        let name = name.unwrap_or_else(|| slug.clone());
        entries.push((slug, name, capabilities));
    }
    entries
}

/// `providerModelsFromSettings(builtIn, customModels, EMPTY_CAPABILITIES)`.
pub(crate) fn models_from_settings(built_in: Vec<Value>, custom: &[Value]) -> Vec<Value> {
    let entries = custom_model_entries(custom);
    if entries.is_empty() {
        return built_in;
    }
    let mut models: Vec<Value> = built_in
        .into_iter()
        .map(|mut model| {
            let slug = model["slug"].as_str().unwrap_or("").to_owned();
            if let Some((_, name, _)) = entries.iter().find(|(s, n, _)| *s == slug && n != s)
                && let Some(object) = model.as_object_mut()
            {
                object.remove("shortName");
                object.insert("name".into(), json!(name));
            }
            model
        })
        .collect();
    let mut seen: std::collections::HashSet<String> = models
        .iter()
        .filter_map(|m| m["slug"].as_str().map(str::to_owned))
        .collect();
    for (slug, name, capabilities) in entries {
        if !seen.insert(slug.clone()) {
            continue;
        }
        models.push(json!({
            "slug": slug,
            "name": name,
            "isCustom": true,
            "capabilities": capabilities.unwrap_or_else(empty_capabilities),
        }));
    }
    models
}

/// `ProviderProbeResult`.
struct Probe {
    installed: bool,
    status: &'static str,
    auth: Value,
    message: Option<String>,
}

/// `COMPACT_SLASH_COMMAND`.
fn compact_command() -> Value {
    json!({"name": "compact", "description": "Summarize the conversation and reduce context usage"})
}

/// `buildServerProvider` with Cursor's presentation, then the driver's `stampSnapshot` and
/// `withInstanceIdentity`. Conn serves no browser sign-in (`setup.canAuthenticate` false, no
/// `canLogout`): the key comes from the instance's or the server's `CURSOR_API_KEY`.
fn build_entry(
    instance_id: &str,
    settings: &CursorSettings,
    checked_at: &str,
    models: Vec<Value>,
    slash_commands: Vec<Value>,
    probe: Probe,
) -> Value {
    let mut entry = Map::new();
    entry.insert("displayName".into(), json!(DISPLAY_NAME));
    entry.insert("supportsConversationRollback".into(), json!(true));
    entry.insert("showInteractionModeToggle".into(), json!(true));
    entry.insert("enabled".into(), json!(settings.enabled));
    entry.insert("installed".into(), json!(probe.installed));
    entry.insert("version".into(), Value::Null);
    entry.insert(
        "status".into(),
        json!(if settings.enabled {
            probe.status
        } else {
            "disabled"
        }),
    );
    let mut auth = probe.auth;
    auth["canLogout"] = json!(false);
    entry.insert("auth".into(), auth);
    entry.insert(
        "setup".into(),
        json!({"canAuthenticate": false, "canInstall": false}),
    );
    entry.insert("checkedAt".into(), json!(checked_at));
    if let Some(message) = probe.message {
        entry.insert("message".into(), json!(message));
    }
    entry.insert("models".into(), Value::Array(models));
    entry.insert("slashCommands".into(), Value::Array(slash_commands));
    entry.insert("skills".into(), json!([]));
    entry.insert("instanceId".into(), json!(instance_id));
    entry.insert("driver".into(), json!(DRIVER));
    if let Some(name) = &settings.display_name {
        entry.insert("displayName".into(), json!(name));
    }
    if let Some(color) = &settings.accent_color {
        entry.insert("accentColor".into(), json!(color));
    }
    entry.insert(
        "continuation".into(),
        json!({"groupKey": format!("{DRIVER}:instance:{instance_id}")}),
    );
    Value::Object(entry)
}

fn unknown_auth() -> Value {
    json!({"status": "unknown"})
}

fn disabled_probe() -> Probe {
    Probe {
        installed: false,
        status: "warning",
        auth: unknown_auth(),
        message: Some("Grok Build is disabled in Conn settings.".into()),
    }
}

/// `buildInitialCursorProviderSnapshot`.
pub fn initial_entry(instance_id: &str, settings: &CursorSettings, checked_at: &str) -> Value {
    let models = models_from_settings(vec![], &settings.custom_models);
    if !settings.enabled {
        return build_entry(
            instance_id,
            settings,
            checked_at,
            models,
            vec![],
            disabled_probe(),
        );
    }
    build_entry(
        instance_id,
        settings,
        checked_at,
        models,
        vec![compact_command()],
        Probe {
            installed: true,
            status: "warning",
            auth: unknown_auth(),
            message: Some("Checking Cursor SDK availability...".into()),
        },
    )
}

/// How the catalog read ended.
#[derive(Debug)]
pub enum Catalog {
    /// The host's `catalog` reply: `{user: {ok, value|error}, models: {ok, value|error}}`.
    Read(Value),
    /// No answer within the timeout.
    TimedOut,
    /// The SDK host failed (not installed, crashed): `detail` for the log only.
    HostFailed(String),
}

/// `CursorSdkCatalogError` read from a serialized SDK error.
struct CatalogError {
    authentication_failure: bool,
    status: Option<i64>,
    code: Option<String>,
}

impl CatalogError {
    fn from_error(error: &Value) -> Self {
        let status = error["status"].as_i64();
        Self {
            authentication_failure: status == Some(401)
                || error["sdkErrorKind"] == "AuthenticationError",
            status,
            code: error["code"].as_str().map(str::to_owned),
        }
    }

    fn plan_required(&self) -> bool {
        self.code.as_deref() == Some("plan_required")
    }

    /// Enterprise teams can block account labels while model discovery still works.
    fn account_blocked(&self) -> bool {
        self.status == Some(403) && !self.plan_required()
    }
}

/// `cursorSdkAuth` for an API key.
fn api_key_auth(user: Option<&Value>) -> Value {
    let email = user.and_then(|u| trimmed(&u["userEmail"]));
    let key_name = user.and_then(|u| trimmed(&u["apiKeyName"]));
    let mut auth = json!({
        "status": "authenticated",
        "type": "api-key",
        "label": match key_name {
            Some(name) => format!("Grok Build API key ({name})"),
            None => "Grok Build API key".to_owned(),
        },
    });
    if let Some(email) = email {
        auth["email"] = json!(email);
    }
    auth
}

/// `checkCursorProviderStatus` after the key check: the entry for a catalog read.
pub fn checked_entry(
    instance_id: &str,
    settings: &CursorSettings,
    checked_at: &str,
    has_api_key: bool,
    catalog: Option<Catalog>,
    timeout: Duration,
) -> Value {
    let fallback = models_from_settings(vec![], &settings.custom_models);
    if !settings.enabled {
        return build_entry(
            instance_id,
            settings,
            checked_at,
            fallback,
            vec![],
            disabled_probe(),
        );
    }
    let fail = |auth: Value, message: String| Probe {
        installed: true,
        status: "error",
        auth,
        message: Some(message),
    };
    let entry = |models: Vec<Value>, probe: Probe| {
        build_entry(
            instance_id,
            settings,
            checked_at,
            models,
            vec![compact_command()],
            probe,
        )
    };
    if !has_api_key {
        return entry(
            fallback,
            fail(
                json!({"status": "unauthenticated"}),
                "Sign in with Grok Build or add CURSOR_API_KEY in provider settings.".into(),
            ),
        );
    }
    let reply = match catalog {
        None | Some(Catalog::TimedOut) => {
            return entry(
                fallback,
                fail(
                    unknown_auth(),
                    format!(
                        "Cursor SDK catalog request timed out after {}ms.",
                        timeout.as_millis()
                    ),
                ),
            );
        }
        Some(Catalog::HostFailed(_)) => {
            return entry(
                fallback,
                fail(
                    unknown_auth(),
                    "Cursor SDK catalog request failed. Check server logs for details.".into(),
                ),
            );
        }
        Some(Catalog::Read(reply)) => reply,
    };
    // `Effect.all({user, models})`: a failed user read fails the check unless the account is
    // only blocked; a failed model read always does.
    let user = &reply["user"];
    let models = &reply["models"];
    let user_error = (user["ok"] != true).then(|| CatalogError::from_error(&user["error"]));
    let models_error = (models["ok"] != true).then(|| CatalogError::from_error(&models["error"]));
    let failure = match (user_error, models_error) {
        (Some(user), _) if !user.account_blocked() => Some(user),
        (_, Some(models)) => Some(models),
        _ => None,
    };
    if let Some(failure) = failure {
        let message = if failure.authentication_failure {
            "Cursor SDK authentication failed. Check CURSOR_API_KEY."
        } else if failure.plan_required() {
            "Grok Build needs a paid plan to run in Conn. Upgrade the account that owns CURSOR_API_KEY or use a key from a paid account."
        } else {
            "Cursor SDK catalog request failed. Check server logs for details."
        };
        let auth = if failure.authentication_failure {
            json!({"status": "unauthenticated"})
        } else {
            unknown_auth()
        };
        return entry(fallback, fail(auth, message.into()));
    }
    let sdk_models: Vec<Value> = models["value"].as_array().cloned().unwrap_or_default();
    let discovered = crate::model::discovered_models(&sdk_models);
    let warning = discovered
        .is_empty()
        .then_some("Cursor SDK model discovery returned no built-in models.");
    let user = (user["ok"] == true).then_some(&user["value"]);
    entry(
        models_from_settings(discovered, &settings.custom_models),
        Probe {
            installed: true,
            status: if warning.is_some() {
                "warning"
            } else {
                "ready"
            },
            auth: api_key_auth(user),
            message: warning.map(str::to_owned),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-08T00:00:00.000Z";

    fn on() -> CursorSettings {
        CursorSettings::from_instance(Some(&json!({"driver": "cursor", "enabled": true})))
    }

    #[test]
    fn instances_are_off_by_default_and_read_the_key_from_both_environments() {
        assert!(!CursorSettings::from_instance(None).enabled);
        let settings = CursorSettings::from_instance(Some(&json!({
            "driver": "cursor", "enabled": true,
            "environment": [{"name": "CURSOR_API_KEY", "value": " key-1 ", "sensitive": true}],
        })));
        assert_eq!(settings.api_key(&[]).as_deref(), Some("key-1"));
        let host = vec![("CURSOR_API_KEY".to_owned(), "host-key".to_owned())];
        assert_eq!(on().api_key(&host).as_deref(), Some("host-key"));
        assert_eq!(on().api_key(&[]), None);
    }

    #[test]
    fn a_disabled_instance_says_so() {
        let entry = checked_entry(
            "cursor",
            &CursorSettings::default(),
            NOW,
            true,
            None,
            CATALOG_TIMEOUT,
        );
        assert_eq!(entry["status"], "disabled");
        assert_eq!(entry["installed"], false);
        assert_eq!(entry["message"], "Grok Build is disabled in Conn settings.");
        assert_eq!(entry["displayName"], "Grok Build");
        assert_eq!(entry["driver"], "cursor");
    }

    #[test]
    fn no_key_is_unauthenticated() {
        let entry = checked_entry("cursor", &on(), NOW, false, None, CATALOG_TIMEOUT);
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["auth"]["status"], "unauthenticated");
        assert_eq!(
            entry["message"],
            "Sign in with Grok Build or add CURSOR_API_KEY in provider settings."
        );
        assert_eq!(entry["slashCommands"], json!([compact_command()]));
    }

    /// The SDK host's reply for an invalid key, as recorded from `@cursor/sdk` 1.5.5.
    #[test]
    fn a_rejected_key_is_unauthenticated() {
        let error = json!({"name": "AuthenticationError", "message": "Invalid User API Key", "code": "error", "status": 401, "sdkErrorKind": "AuthenticationError"});
        let reply =
            json!({"user": {"ok": false, "error": error}, "models": {"ok": false, "error": error}});
        let entry = checked_entry(
            "cursor",
            &on(),
            NOW,
            true,
            Some(Catalog::Read(reply)),
            CATALOG_TIMEOUT,
        );
        assert_eq!(entry["auth"]["status"], "unauthenticated");
        assert_eq!(
            entry["message"],
            "Cursor SDK authentication failed. Check CURSOR_API_KEY."
        );
    }

    #[test]
    fn a_plan_error_and_a_timeout_say_so() {
        let error = json!({"name": "CursorSdkError", "message": "x", "code": "plan_required", "status": 403});
        let reply =
            json!({"user": {"ok": false, "error": error}, "models": {"ok": false, "error": error}});
        let entry = checked_entry(
            "cursor",
            &on(),
            NOW,
            true,
            Some(Catalog::Read(reply)),
            CATALOG_TIMEOUT,
        );
        assert!(
            entry["message"]
                .as_str()
                .unwrap()
                .starts_with("Grok Build needs a paid plan")
        );
        let entry = checked_entry(
            "cursor",
            &on(),
            NOW,
            true,
            Some(Catalog::TimedOut),
            CATALOG_TIMEOUT,
        );
        assert_eq!(
            entry["message"],
            "Cursor SDK catalog request timed out after 15000ms."
        );
    }

    #[test]
    fn a_read_catalog_lists_models_and_the_key() {
        let reply = json!({
            "user": {"ok": false, "error": {"status": 403, "message": "blocked"}},
            "models": {"ok": true, "value": [{"id": "grok-4.6", "displayName": "Grok 4.6"}]},
        });
        let settings = CursorSettings::from_instance(Some(&json!({
            "driver": "cursor", "enabled": true, "displayName": "Work", "config": {"customModels": ["mine"]},
        })));
        let entry = checked_entry(
            "grokWork",
            &settings,
            NOW,
            true,
            Some(Catalog::Read(reply)),
            CATALOG_TIMEOUT,
        );
        assert_eq!(entry["status"], "ready");
        assert_eq!(
            entry["auth"],
            json!({"status": "authenticated", "type": "api-key", "label": "Grok Build API key", "canLogout": false})
        );
        assert_eq!(entry["models"][0]["slug"], "grok-4.6");
        assert_eq!(
            entry["models"][1],
            json!({"slug": "mine", "name": "mine", "isCustom": true, "capabilities": {"optionDescriptors": []}})
        );
        assert_eq!(entry["displayName"], "Work");
        assert_eq!(
            entry["continuation"]["groupKey"],
            "cursor:instance:grokWork"
        );
    }

    #[test]
    fn the_pending_entry_checks_availability() {
        let entry = initial_entry("cursor", &on(), NOW);
        assert_eq!(entry["status"], "warning");
        assert_eq!(entry["message"], "Checking Cursor SDK availability...");
    }
}
