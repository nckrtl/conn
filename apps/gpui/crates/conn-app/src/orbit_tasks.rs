//! App-level Orbit Tasks client and shared NATS realtime follower (`EVENTS` + `PROFILE_NOTICES`).
//!
//! Owned directly by [`crate::app::ConnApp`] so Orbit fleet and profile notices stay alive even
//! when the Tasks panel is not mounted, and shared with both the native `TasksPanel` (until
//! retired) and bundled web panels subscribing to `GET /conn/events` (`conn.events.orbit_tasks`).

use std::fmt;
use std::sync::Arc;

use conn_desktop::orbit::OrbitRealtimeEvent;
use conn_desktop::orbit::client::{OrbitTasksClient, TasksInvalidation};
use conn_desktop::orbit::fixtures::{FixtureScenario, FixtureTransport};
use conn_desktop::orbit::realtime::{TasksFollower, TasksLiveStatus, follow_orbit_tasks};
use tokio::sync::{broadcast, watch};

/// Builds the live Orbit Tasks client, or a `FixtureTransport` client when
/// `CONN_GPUI_TASKS_FIXTURE` names a scenario (`default`, `empty`, `not-a-node`,
/// `access-required`, `extension-disabled`, `unreachable`).
fn build_client() -> Result<OrbitTasksClient, String> {
    if let Ok(name) = std::env::var("CONN_GPUI_TASKS_FIXTURE")
        && let Some(scenario) = FixtureScenario::from_name(name.trim())
    {
        return Ok(OrbitTasksClient::new(Arc::new(FixtureTransport::new(
            scenario,
        ))));
    }
    if cfg!(test) {
        return Err("Orbit Tasks live client disabled in tests".to_owned());
    }
    OrbitTasksClient::live().map_err(|err| err.to_string())
}

/// Shared Orbit Tasks client + NATS realtime follower managed at app lifetime.
pub(crate) struct OrbitTasksRuntime {
    client: Option<OrbitTasksClient>,
    unavailable_reason: Option<String>,
    follower: Option<TasksFollower>,
}

impl fmt::Debug for OrbitTasksRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrbitTasksRuntime")
            .field("has_client", &self.client.is_some())
            .field("has_follower", &self.follower.is_some())
            .finish()
    }
}

impl OrbitTasksRuntime {
    /// Starts the shared Orbit Tasks client and background NATS follower on [`crate::live::RT`].
    #[must_use]
    pub(crate) fn start() -> Self {
        let (client, unavailable_reason) = match build_client() {
            Ok(client) => (Some(client), None),
            Err(reason) => (None, Some(reason)),
        };
        let follower = client
            .as_ref()
            .map(|c| follow_orbit_tasks(crate::live::RT.handle(), c.clone()));
        Self {
            client,
            unavailable_reason,
            follower,
        }
    }

    /// Creates a runtime backed by an explicit client (without starting a live NATS socket unless
    /// desired) for unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test_client(client: OrbitTasksClient) -> Self {
        Self {
            client: Some(client),
            unavailable_reason: None,
            follower: None,
        }
    }

    /// Returns a cloned handle to the shared [`OrbitTasksClient`], if available.
    #[must_use]
    pub(crate) fn client(&self) -> Option<OrbitTasksClient> {
        self.client.clone()
    }

    /// Returns the human-readable reason why the live Orbit client could not be constructed.
    #[must_use]
    pub(crate) fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable_reason.as_deref()
    }

    /// Subscribes to app-wide Orbit Gateway NATS events (`FleetChanged`, `ProfileChanged`).
    #[must_use]
    pub(crate) fn subscribe_orbit_events(&self) -> Option<broadcast::Receiver<OrbitRealtimeEvent>> {
        self.follower.as_ref().map(TasksFollower::subscribe_events)
    }

    /// Updates the private Conn profile channel (`private-conn-profile.<key>`) followed on the
    /// shared Orbit NATS follower so `PROFILE_NOTICES` broadcasts arrive live.
    pub(crate) fn set_orbit_profile_channel(&self, channel: Option<String>) {
        if let Some(follower) = &self.follower {
            follower.set_profile_channel(channel);
        }
    }

    /// Subscribes to task list/detail invalidation events emitted by the shared follower.
    #[must_use]
    pub(crate) fn subscribe_task_invalidations(
        &self,
    ) -> Option<broadcast::Receiver<TasksInvalidation>> {
        self.client.as_ref().map(OrbitTasksClient::subscribe)
    }

    /// Returns a watch receiver tracking the shared follower's [`TasksLiveStatus`].
    #[must_use]
    pub(crate) fn live_status(&self) -> Option<watch::Receiver<TasksLiveStatus>> {
        self.follower.as_ref().map(TasksFollower::status)
    }
}
