//! Re-exports [`conn_settings`] plus the [`refresh`] helper bound to [`crate::environment::Environment`].

pub use conn_settings::*;

/// Reloads `environment`'s settings on a blocking thread when their last load failed in a way
/// that may have passed, before a read or an admission uses them (T3 keeps a failed load for
/// no time).
pub async fn refresh(environment: &std::sync::Arc<crate::environment::Environment>) {
    if environment.settings.needs_reload() {
        let environment = environment.clone();
        let _ = tokio::task::spawn_blocking(move || environment.settings.reload_if_failed()).await;
    }
}
