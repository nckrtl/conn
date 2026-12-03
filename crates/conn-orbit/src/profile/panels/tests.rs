use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use super::*;
use crate::gateway::{BoxFuture, GatewayMethod};
use crate::profile::SETTINGS_VERSION_CONFLICT;
use crate::{
    GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitRealtimeEvent,
    OrbitTasksClient, TasksLiveStatus, follow_orbit_tasks,
};

const WIRE: &str = include_str!("../../../testdata/profile_panels_v2.json");

#[test]
fn one_edit_preserves_the_rest_of_the_wire_document_byte_for_byte() {
    let wire = WIRE.trim_end();
    let mut section = ProfilePanelsSection::from_json(wire).unwrap();
    let rows: Vec<_> = section.items().collect();
    assert!(matches!(
        &rows[0],
        ProfilePanelRow::Known(PanelItem {
            driver: PanelDriver::Builtin,
            enabled: true,
            ..
        })
    ));
    assert!(matches!(
        &rows[1],
        ProfilePanelRow::Known(PanelItem {
            driver: PanelDriver::Orbit { .. },
            ..
        })
    ));
    assert!(matches!(&rows[2], ProfilePanelRow::Unknown(raw) if raw.get().contains("hologram")));
    section
        .edit(
            "radar",
            &ProfilePanelEdit::PreviewUrl(Some(" https://new.test  ".into())),
        )
        .unwrap();
    assert_eq!(
        profile_panels_to_wire(&section).unwrap().get(),
        wire.replace("https://old.test", "https://new.test")
    );
    section
        .edit("radar", &ProfilePanelEdit::PreviewUrl(None))
        .unwrap();
    assert_eq!(
        profile_panels_to_wire(&section).unwrap().get(),
        wire.replace(r#","previewUrl":"https://old.test""#, "")
    );
}

#[test]
fn preview_only_and_dev_only_panels_survive_a_profile_round_trip() {
    let wire = json!({"schema":2,"items":[
        {"id":"preview","driver":"orbit","previewUrl":"https://preview.orbit"},
        {"id":"dev","driver":"orbit","dev":{"url":"http://localhost:5173","command":"bun dev"}},
        {"id":"empty","driver":"orbit"}
    ]});
    let section = parse_profile_panels(&wire).unwrap();
    let encoded = profile_panels_to_wire(&section).unwrap();
    assert_eq!(serde_json::from_str::<Value>(encoded.get()).unwrap(), wire);
    let mut decoded = ProfilePanelsSection::from_json(encoded.get()).unwrap();
    let descriptors = decoded.orbit_descriptors();
    assert_eq!(
        descriptors
            .iter()
            .map(|d| (d.id.as_str(), d.effective_url()))
            .collect::<Vec<_>>(),
        [
            ("preview", "https://preview.orbit"),
            ("dev", "http://localhost:5173")
        ]
    );
    assert!(matches!(
        decoded.items().nth(2),
        Some(ProfilePanelRow::Unknown(_))
    ));
    decoded
        .edit("preview", &ProfilePanelEdit::PreviewUrl(None))
        .unwrap();
    assert_eq!(
        profile_panels_to_wire(&decoded).unwrap().get(),
        encoded.get()
    );
}

#[test]
fn dev_only_panels_keep_their_default_when_switching_and_resetting_previews() {
    let dev_url = "http://localhost:5173";
    let preview_url = "https://preview.orbit";
    for url in [None, Some(Value::Null), Some(json!("")), Some(json!("   "))] {
        for reset in [None, Some(dev_url.into()), Some("   ".into())] {
            let mut wire = json!({"schema":2,"items":[{
                "id":"dev","driver":"orbit",
                "dev":{"url":dev_url,"command":"bun dev"}
            }]});
            if let Some(url) = &url {
                wire["items"][0]["url"] = url.clone();
            }
            let mut section = parse_profile_panels(&wire).unwrap();
            let initial = section.orbit_descriptors().remove(0);
            assert_eq!(initial.url, dev_url);
            assert_eq!(initial.preview_url, None);
            assert!(!initial.is_preview_active());

            section
                .edit(
                    "dev",
                    &ProfilePanelEdit::PreviewUrl(Some(preview_url.into())),
                )
                .unwrap();
            let active = section.orbit_descriptors().remove(0);
            // `url` supplies the desktop's defaultUrl even while a preview is active.
            assert_eq!(active.url, dev_url);
            assert_eq!(active.preview_url.as_deref(), Some(preview_url));
            assert_eq!(active.effective_url(), preview_url);
            assert!(active.is_preview_active());

            section
                .edit("dev", &ProfilePanelEdit::PreviewUrl(reset))
                .unwrap();
            let encoded = profile_panels_to_wire(&section).unwrap();
            assert_eq!(serde_json::from_str::<Value>(encoded.get()).unwrap(), wire);
            let decoded = ProfilePanelsSection::from_json(encoded.get()).unwrap();
            let restored = decoded.orbit_descriptors().remove(0);
            assert_eq!(restored.url, dev_url);
            assert_eq!(restored.preview_url, None);
            assert_eq!(restored.effective_url(), dev_url);
            assert!(!restored.is_preview_active());
        }
    }
}

#[test]
fn preview_only_panels_keep_their_route_on_empty_or_invalid_edits() {
    let wire = r#"{"schema":2,"items":[{"id":"preview","driver":"orbit","previewUrl":"https://preview.orbit"}]}"#;
    let mut section = ProfilePanelsSection::from_json(wire).unwrap();
    for reset in [None, Some("".into()), Some("   ".into())] {
        assert!(matches!(
            section.edit("preview", &ProfilePanelEdit::PreviewUrl(reset)),
            Ok(PanelUpdate::Unchanged)
        ));
        assert_eq!(profile_panels_to_wire(&section).unwrap().get(), wire);
    }
    for invalid_url in ["not a URL", "http://remote.test", "file:///tmp/panel"] {
        assert!(matches!(
            section.edit(
                "preview",
                &ProfilePanelEdit::PreviewUrl(Some(invalid_url.into()))
            ),
            Err(error) if error == invalid("panels item previewUrl")
        ));
        assert_eq!(profile_panels_to_wire(&section).unwrap().get(), wire);
        assert!(matches!(
            section.items().next(),
            Some(ProfilePanelRow::Known(_))
        ));
        assert_eq!(
            section.orbit_descriptors()[0].effective_url(),
            "https://preview.orbit"
        );
    }
}

#[test]
fn reset_uses_the_first_loadable_default_even_when_a_preview_is_active() {
    let dev = "http://localhost:5173";
    let preview = "https://preview.orbit";
    for (url, default) in [
        (None, dev),
        (Some("http://panel.internal"), dev),
        (Some("https://default.orbit"), "https://default.orbit"),
    ] {
        let mut row = json!({"id":"radar","driver":"orbit","previewUrl":preview,"dev":{"url":dev}});
        if let Some(url) = url {
            row["url"] = json!(url);
        }
        let mut section = parse_profile_panels(&json!({"schema":2,"items":[row]})).unwrap();
        let panel = &section.orbit_descriptors()[0];
        assert_eq!(panel.url, default);
        assert_eq!(panel.effective_url(), preview);
        assert!(panel.is_preview_active());

        section
            .edit("radar", &ProfilePanelEdit::PreviewUrl(None))
            .unwrap();
        let panel = &section.orbit_descriptors()[0];
        assert_eq!(panel.effective_url(), default);
        assert!(!panel.is_preview_active());
        row.as_object_mut().unwrap().remove("previewUrl");
        let saved: Value =
            serde_json::from_str(profile_panels_to_wire(&section).unwrap().get()).unwrap();
        assert_eq!(saved["items"][0], row);
    }
}

#[tokio::test]
async fn switching_then_resetting_a_preview_only_panel_keeps_its_original_route() {
    let store = Gateway::new();
    let wire = r#"{"schema":2,"items":[{"driver":"orbit","id":"radar","previewUrl":"https://preview.orbit"}]}"#;
    store.0.lock().unwrap().section = wire.into();
    let client = OrbitProfileClient::new(store.clone());
    let switch = client
        .set_panel_preview_url(7, "radar", Some("https://other.orbit".into()))
        .await;
    assert_eq!(switch, Err(ProfileError::PreviewOnlyRoute));

    let saved = client
        .set_panel_preview_url(7, "radar", None)
        .await
        .unwrap()
        .unwrap();
    let section = saved.profile_panels().unwrap().unwrap();
    assert_eq!(
        section.orbit_descriptors()[0].effective_url(),
        "https://preview.orbit"
    );
    assert_eq!(profile_panels_to_wire(&section).unwrap().get(), wire);
    assert_eq!(
        store.0.lock().unwrap().calls,
        [GatewayMethod::Get, GatewayMethod::Get]
    );
}

#[tokio::test]
async fn descriptor_edits_preserve_the_only_preview_and_can_repair_an_unusable_url() {
    let store = Gateway::new();
    let client = OrbitProfileClient::new(store.clone());
    let wire = json!({"schema":2,"items":[
        {"id":"preview","driver":"orbit","previewUrl":"https://preview.orbit"},
        {"id":"repair","driver":"orbit","url":"http://panel.internal"}
    ]});
    store.0.lock().unwrap().section = wire.to_string();
    let mut panel = decode_panel(&json!({
        "id":"preview","name":"preview","url":"https://preview.orbit","previewUrl":"https://other.orbit"
    })).unwrap();
    assert_eq!(
        client.upsert_profile_panel(7, panel.clone()).await,
        Err(ProfileError::PreviewOnlyRoute)
    );
    panel.id = "repair".into();
    panel.name = "Repair".into();
    let saved = client.upsert_profile_panel(7, panel.clone()).await.unwrap();
    assert_eq!(saved.document["panels"]["items"][0], wire["items"][0]);
    assert_eq!(
        saved.profile_panels().unwrap().unwrap().orbit_descriptors()[1],
        panel
    );
}

#[test]
fn invalid_rows_survive_and_limits_do_not_truncate() {
    let rows = json!([{"id":"legacy","url":"https://default.test"},{"id":"Bad","driver":"builtin"},
        {"id":"no-url","driver":"orbit"},{"driver":"builtin"},{"id":"w","driver":"builtin","order":0.5}]);
    let section = parse_profile_panels(&json!({"schema":1,"items":rows})).unwrap();
    let wire: Value =
        serde_json::from_str(profile_panels_to_wire(&section).unwrap().get()).unwrap();
    assert_eq!(wire["schema"], 2);
    assert_eq!(wire["items"][0]["driver"], "orbit");
    assert_eq!(section.orbit_descriptors()[0].name, "legacy");
    for (index, row) in section.items().enumerate().skip(1) {
        assert!(
            matches!(row, ProfilePanelRow::Unknown(raw) if serde_json::from_str::<Value>(raw.get()).unwrap() == rows[index])
        );
    }
    let limit = vec![Value::Null; MAX_PROFILE_PANELS];
    assert!(parse_profile_panels(&json!({"schema":2,"items":limit})).is_some());
    assert!(parse_profile_panels(&json!({"schema":2,"items":vec![Value::Null;65]})).is_none());
    assert!(parse_profile_panels(&json!({"schema":3,"items":[]})).is_none());
}

struct Store {
    version: i64,
    section: String,
    calls: Vec<GatewayMethod>,
    always_conflict: bool,
}

struct Gateway(Mutex<Store>);

impl Gateway {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Store {
            version: 5,
            section: WIRE.trim_end().into(),
            calls: vec![],
            always_conflict: false,
        })))
    }
}

impl GatewayTransport for Gateway {
    fn send(&self, req: GatewayRequest) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        Box::pin(async move {
            if req.path == "/realtime" {
                return Ok(GatewayResponse {
                    status: 200,
                    body: r#"{"data":{}}"#.into(),
                });
            }
            assert_eq!(req.path, "/profiles/7/settings");
            let mut store = self.0.lock().unwrap();
            store.calls.push(req.method);
            if req.method == GatewayMethod::Patch {
                let body: Value = serde_json::from_str(req.body.as_ref().unwrap()).unwrap();
                let sections = body["sections"].as_object().unwrap();
                assert_eq!(sections.len(), 1);
                let patch = &sections[PANELS_SECTION];
                if store.always_conflict || patch["version"] != store.version {
                    return Ok(GatewayResponse {
                        status: 409,
                        body: json!({"error":{"code":SETTINGS_VERSION_CONFLICT}}).to_string(),
                    });
                }
                #[derive(Deserialize)]
                struct Body {
                    sections: BTreeMap<String, Patch>,
                }
                #[derive(Deserialize)]
                struct Patch {
                    value: Box<RawValue>,
                }
                let body: Body = serde_json::from_str(req.body.as_ref().unwrap()).unwrap();
                store.section = body.sections[PANELS_SECTION].value.get().into();
                store.version += 1;
            }
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":{
                    "profile_id":7,"version":100+store.version,"updated_at":"now",
                    "settings":{"workspaces":[],"panels":"__wire__"},
                    "sections":{"panels":{"version":store.version}}
                }})
                .to_string()
                .replace(r#""__wire__""#, &store.section),
            })
        })
    }
}

#[tokio::test]
async fn concurrent_writers_reapply_one_field_on_the_new_section_version() {
    use GatewayMethod::{Get, Patch};
    let store = Gateway::new();
    let first = OrbitProfileClient::new(store.clone());
    let second = OrbitProfileClient::new(store.clone());
    let a = first.settings(7).await.unwrap();
    let b = second.settings(7).await.unwrap();
    first
        .edit_profile_panel(a, "radar", &ProfilePanelEdit::Name(Some("Weather".into())))
        .await
        .unwrap()
        .unwrap();
    let saved = second
        .edit_profile_panel(b, "radar", &ProfilePanelEdit::PreviewUrl(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.0.lock().unwrap().version, 7);
    let expected = WIRE
        .trim_end()
        .replace("Radar", "Weather")
        .replace(r#","previewUrl":"https://old.test""#, "");
    assert_eq!(profile_panels_to_wire(&saved).unwrap().get(), expected);
    assert_eq!(
        store.0.lock().unwrap().calls,
        [Get, Get, Patch, Patch, Get, Patch]
    );
}

#[tokio::test]
async fn reselecting_a_cached_route_writes_it_over_a_concurrent_change() {
    use GatewayMethod::{Get, Patch};
    let store = Gateway::new();
    let client = OrbitProfileClient::new(store.clone());
    let cached = client.settings(7).await.unwrap();
    let other = OrbitProfileClient::new(store.clone());
    other
        .set_panel_preview_url(7, "radar", Some("https://other.test".into()))
        .await
        .unwrap()
        .unwrap();

    let saved = client
        .edit_profile_panel(
            cached,
            "radar",
            &ProfilePanelEdit::PreviewUrl(Some("https://old.test".into())),
        )
        .await
        .unwrap()
        .unwrap();
    let store = store.0.lock().unwrap();
    assert_eq!(store.calls, [Get, Get, Patch, Patch, Get, Patch]);
    assert_eq!(store.version, 7);
    assert_eq!(store.section, WIRE.trim_end());
    assert_eq!(profile_panels_to_wire(&saved).unwrap().get(), store.section);
}

#[tokio::test]
async fn stops_after_three_conflicting_writes() {
    use GatewayMethod::{Get, Patch};
    let store = Gateway::new();
    store.0.lock().unwrap().always_conflict = true;
    let client = OrbitProfileClient::new(store.clone());
    assert_eq!(
        client.set_panel_preview_url(7, "radar", None).await,
        Err(ProfileError::VersionConflict)
    );
    assert_eq!(
        store.0.lock().unwrap().calls,
        [Get, Patch, Get, Patch, Get, Patch]
    );
}

#[tokio::test(start_paused = true)]
async fn polling_alone_invalidates_a_changed_profile_after_thirty_seconds() {
    let store = Gateway::new();
    let client = OrbitProfileClient::new(store.clone());
    let follower = follow_orbit_tasks(
        &tokio::runtime::Handle::current(),
        OrbitTasksClient::new(store),
    );
    let mut events = follower.subscribe_events();
    follower
        .status()
        .wait_for(|state| *state == TasksLiveStatus::Polling)
        .await
        .unwrap();
    client
        .set_panel_preview_url(7, "radar", None)
        .await
        .unwrap()
        .unwrap();
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        events.try_recv().unwrap(),
        OrbitRealtimeEvent::ProfileChanged
    );
    let refreshed = client.settings(7).await.unwrap();
    assert!(
        refreshed.document["panels"]["items"][1]
            .get("previewUrl")
            .is_none()
    );
}

#[test]
fn disabled_panel_ids_survive_descriptor_projection() {
    let section = parse_profile_panels(&json!({"schema":2,"items":[
        {"id":"radar","driver":"orbit","url":"https://radar.test","enabled":false},
        {"id":"files","driver":"builtin","enabled":false},
        {"id":"active","driver":"orbit","url":"https://active.test"}
    ]}))
    .unwrap();
    assert_eq!(
        section.disabled_ids(),
        HashSet::from(["radar".into(), "files".into()])
    );
    assert_eq!(section.orbit_descriptors().len(), 1);
    assert_eq!(section.orbit_descriptors()[0].id, "active");
}

#[tokio::test]
async fn removing_a_panel_preserves_unknown_array_rows() {
    let store = Gateway::new();
    let wire = r#"{"schema":2,"items":[["radar"],{"id":"radar","driver":"orbit","url":"https://radar.test"}]}"#;
    store.0.lock().unwrap().section = wire.into();
    let client = OrbitProfileClient::new(store.clone());
    let saved = client.remove_profile_panel(7, "radar").await.unwrap();
    assert_eq!(saved.document["panels"]["items"], json!([["radar"]]));
    let again = client.remove_profile_panel(7, "radar").await.unwrap();
    assert_eq!(saved, again);
    assert_eq!(store.0.lock().unwrap().version, 6);
}

#[tokio::test]
async fn upserting_a_panel_preserves_unknown_array_rows() {
    let store = Gateway::new();
    let wire = r#"{"schema":2,"items":[["radar"]]}"#;
    store.0.lock().unwrap().section = wire.into();
    let client = OrbitProfileClient::new(store.clone());
    let panel =
        decode_panel(&json!({"id":"radar","name":"Radar","url":"https://radar.test"})).unwrap();
    let saved = client.upsert_profile_panel(7, panel.clone()).await.unwrap();
    assert_eq!(saved.document["panels"]["items"][0], json!(["radar"]));
    assert_eq!(
        saved.profile_panels().unwrap().unwrap().orbit_descriptors(),
        std::slice::from_ref(&panel)
    );
    let mut renamed = panel;
    renamed.name = "Weather".into();
    let saved = client
        .upsert_profile_panel(7, renamed.clone())
        .await
        .unwrap();
    assert_eq!(saved.document["panels"]["items"][0], json!(["radar"]));
    assert_eq!(
        saved.profile_panels().unwrap().unwrap().orbit_descriptors(),
        [renamed]
    );
}
