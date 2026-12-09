//! Server-layer wiring around [`conn_app_db::AppHandle`]: registers `AuthStoreSlot`,
//! `LateAppState`, REST controllers, console commands, and shutdown hooks into the embedded
//! Laravel application.

use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use laravel::Application;

pub use conn_app_db::{
    APP_DB_FILE, APP_KEY_ENV, APP_KEY_FILE, APP_KEY_TMP_PREFIX, APP_PREVIOUS_KEYS_ENV, AppHandle,
    BootOptions, LEGACY_APP_KEY_ENV, LEGACY_APP_PREVIOUS_KEYS_ENV, LaravelAppError,
    MIGRATE_LOCK_FILE, MigrationLockGuard, RouteConfigurator, acquire_migration_lock,
    tighten_sqlite_sidecar_permissions, validate_aes256_app_key,
};

/// Container service holding the process's [`crate::auth::AuthStore`] once opened.
#[derive(Clone, Debug, Default)]
pub struct AuthStoreSlot(Arc<OnceLock<Arc<crate::auth::AuthStore>>>);

impl AuthStoreSlot {
    pub fn get(&self) -> Option<&Arc<crate::auth::AuthStore>> {
        self.0.get()
    }

    pub fn set(&self, store: Arc<crate::auth::AuthStore>) {
        let _ = self.0.set(store);
    }
}

/// Container service holding the process's [`crate::AppState`] once constructed, breaking the
/// boot-order cycle between [`AppHandle`] (booted early for `app.sqlite`) and [`crate::AppState`]
/// (constructed after the engine and method table are ready).
#[derive(Clone, Debug, Default)]
pub struct LateAppState(Arc<OnceLock<crate::AppState>>);

impl LateAppState {
    pub fn get(&self) -> Option<&crate::AppState> {
        self.0.get()
    }

    pub fn set(&self, state: crate::AppState) {
        let _ = self.0.set(state);
    }
}

fn server_boot_options(
    app_key_override: Option<String>,
    configure_routing: Option<RouteConfigurator>,
) -> BootOptions {
    let auth_slot = AuthStoreSlot::default();
    let state_slot = LateAppState::default();
    let collect_extra_routes = configure_routing.is_some();

    let auth_slot_services = auth_slot.clone();
    let state_slot_services = state_slot.clone();
    let auth_slot_shutdown = auth_slot.clone();

    let mut options = BootOptions::default();
    options.app_key_override = app_key_override;
    options.configure_services = Some(Box::new(move |registrar| {
        registrar.instance(auth_slot_services);
        registrar.instance(state_slot_services);
    }));
    options.configure_routing = Some(Box::new(move |routing| {
        crate::http::controllers::register_routes(routing);
        if let Some(routing_fn) = configure_routing {
            routing_fn(routing);
        }
    }));
    options.on_shutdown = Some(Arc::new(move || {
        if let Some(auth) = auth_slot_shutdown.get() {
            auth.shutdown();
        }
    }));
    options.discover_crate = Some(env!("CARGO_CRATE_NAME"));
    options.extra_route_prefix = Some("conn_server::");
    options.builtin_route_prefix = Some("conn_server::http::controllers::");
    options.collect_extra_routes = collect_extra_routes;
    options.with_extension(auth_slot).with_extension(state_slot)
}

/// Boots the server's embedded Laravel application with REST routes, `AuthStoreSlot`,
/// `LateAppState`, and deterministic auth DB shutdown wired in.
pub async fn boot(state_dir: &Path) -> Result<AppHandle, LaravelAppError> {
    AppHandle::boot_configured(state_dir, server_boot_options(None, None)).await
}

/// Boots the server's embedded Laravel application with an explicit `APP_KEY` override and
/// optional extra routes (without reading process `CONN_LARAVEL_APP_KEY`).
pub async fn boot_with_options(
    state_dir: &Path,
    app_key_override: Option<String>,
    configure_routing: Option<RouteConfigurator>,
) -> Result<AppHandle, LaravelAppError> {
    AppHandle::boot_explicit(
        state_dir,
        server_boot_options(app_key_override, configure_routing),
    )
    .await
}

/// Registers the opened [`crate::auth::AuthStore`] in the Laravel container so HTTP middleware
/// can resolve it via [`AuthStoreSlot`] and shutdown closes its SQLite handle cleanly.
pub fn set_auth_store(app: &AppHandle, store: Arc<crate::auth::AuthStore>) {
    if let Some(slot) = app.extension::<AuthStoreSlot>() {
        slot.set(store);
    }
}

/// Registers [`crate::AppState`] in the Laravel container so REST controllers can resolve it
/// via [`LateAppState`]. Also populates [`AuthStoreSlot`] if not already set.
pub fn attach_state(app: &AppHandle, state: crate::AppState) {
    if let Some(slot) = app.extension::<AuthStoreSlot>() {
        slot.set(state.auth.clone());
    }
    if let Some(slot) = app.extension::<LateAppState>() {
        slot.set(state);
    }
}

/// Builds a lightweight synchronous Laravel router bound to `state` for unit tests that call
/// [`crate::http::router`] without booting a full [`AppHandle`].
pub(crate) fn router_for_state(state: crate::AppState) -> axum::Router {
    let auth_slot = AuthStoreSlot::default();
    auth_slot.set(state.auth.clone());
    let state_slot = LateAppState::default();
    state_slot.set(state);

    conn_app_db::build_ephemeral_router(
        Box::new(move |registrar| {
            registrar.instance(auth_slot);
            registrar.instance(state_slot);
        }),
        Box::new(|routing| {
            crate::http::controllers::register_routes(routing);
        }),
    )
    .expect("build lightweight Laravel router for state")
}

/// Builds the synchronous `laravel::Application` for non-`serve` CLI commands.
///
/// Must be called outside any Tokio runtime before invoking [`Application::run`].
pub fn build_cli_application(state_dir: &Path) -> Result<Application, LaravelAppError> {
    conn_app_db::build_cli_application_with(
        state_dir,
        Some(env!("CARGO_CRATE_NAME")),
        Some(Box::new(|registrar| {
            registrar.instance(AuthStoreSlot::default());
        })),
        Box::new(crate::console::register),
    )
}

/// Builds an ephemeral, read-only `laravel::Application` for CLI `--help` / inspection without
/// touching or creating any files in the state directory.
pub fn build_cli_application_ephemeral() -> Result<Application, LaravelAppError> {
    conn_app_db::build_cli_application_ephemeral_with(
        Some(env!("CARGO_CRATE_NAME")),
        Some(Box::new(|registrar| {
            registrar.instance(AuthStoreSlot::default());
        })),
        Box::new(crate::console::register),
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    async fn http_get(addr: std::net::SocketAddr, path: &str, host: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to test server");
        let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read response");
        response
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "conn-laravel-app-{label}-{}-{}",
                std::process::id(),
                conn_support::uuid_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn trust_hosts_stripped_and_conn_routes_take_precedence() {
        let dir = TempDir::new("router");
        let app = boot_with_options(
            &dir.0,
            None,
            Some(Box::new(|routing| {
                routing.api(|route| {
                    route.get("/laravel-probe", || async { "laravel-ok" });
                });
            })),
        )
        .await
        .expect("boot with probe route");

        let deps = crate::methods::Deps {
            laravel_app: Some(app.clone()),
            ..crate::methods::Deps::default()
        };
        let auth = crate::auth::AuthStore::open(dir.0.join("auth.json")).expect("auth");
        let (_, descriptor) = tokio::sync::watch::channel(serde_json::json!({}));
        let state = crate::AppState {
            table: std::sync::Arc::new(crate::method_table(&deps)),
            auth,
            descriptor,
            engine: None,
            deps,
        };
        let router = crate::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Requests with non-localhost Host headers (Tailscale IP / Orbit proxy / ephemeral port)
        // must not be rejected with 400 by TrustHosts.
        for host in [
            "127.0.0.1:43129",
            "100.64.12.34:3773",
            "my-box.tail1234.ts.net",
        ] {
            let response = http_get(addr, "/api/laravel-probe", host).await;
            assert!(
                response.starts_with("HTTP/1.1 200 OK\r\n"),
                "Laravel route must succeed for Host={host}, got: {response}"
            );
            assert!(
                response.ends_with("laravel-ok"),
                "Laravel route body mismatch for Host={host}, got: {response}"
            );
        }

        // Existing conn-server routes keep precedence.
        let health = http_get(addr, "/health", "100.64.12.34:3773").await;
        assert!(
            health.starts_with("HTTP/1.1 200 OK\r\n"),
            "existing conn-server /health route must continue to answer 200, got: {health}"
        );
        assert!(
            health.contains("\"server\":\"conn-server\""),
            "existing /health payload must be returned, got: {health}"
        );

        server.abort();
        app.shutdown().await;
    }
}
