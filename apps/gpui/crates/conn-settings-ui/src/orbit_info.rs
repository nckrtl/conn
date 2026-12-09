//! Pure Orbit Nodes, Instances, linked environments, and profile sync status DTOs
//! displayed inside Settings → Connections.

use conn_desktop::orbit::{OrbitFleet, OrbitProfile, OrbitSyncPrefs};

/// High-level Orbit Gateway sync status shown in Settings → Connections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OrbitSyncStatus {
    #[default]
    Idle,
    Syncing,
    Synced {
        node_name: String,
        wireguard_ip: String,
        profile_name: String,
        profile_version: i64,
        workspace_count: usize,
        custom_theme_count: usize,
    },
    Unbound {
        node_name: String,
        wireguard_ip: String,
    },
    Offline(String),
}

/// Snapshot of Orbit Nodes, Instances, and profile sync state displayed inside Settings → Connections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrbitSettingsInfo {
    pub status: OrbitSyncStatus,
    pub local_node_name: Option<String>,
    pub active_profile_id: Option<i64>,
    pub profiles: Vec<OrbitProfile>,
    pub prefs: OrbitSyncPrefs,
    pub fleet: OrbitFleet,
    /// Gateway `server_id` of the currently connected Node or Instance (when connected via Orbit).
    pub active_server_id: Option<String>,
    /// Gateway `server_id` currently pairing/connecting.
    pub connecting_server_id: Option<String>,
    /// Orbit `instance_id` currently waking.
    pub waking_instance_id: Option<i64>,
    /// Paired `server_id`s that already have a cached local bearer token.
    pub paired_server_ids: Vec<String>,
    /// Section attribution lines (e.g. `"Appearance: changed by beast"`).
    pub section_changes: Vec<String>,
    /// True when a local backup exists before a "Use the profile" pull.
    pub has_backup: bool,
    /// Optional status/error banner shown in the Orbit section.
    pub notice: Option<String>,
    /// The environments listed beside the connected one, with their switches.
    pub linked_environments: Vec<LinkedEnvironmentInfo>,
    /// Orbit Instance servers chosen for linking or already paired.
    pub linked_instance_ids: Vec<String>,
}

/// How a linked environment stands, for its Settings row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkedEnvironmentState {
    Connected,
    Connecting,
    /// Not connected: asleep or unreachable. Its saved threads still list.
    Offline,
    /// Switched off by the user.
    Off,
}

/// One linked environment on the Connections settings page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedEnvironmentInfo {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub state: LinkedEnvironmentState,
    pub thread_count: usize,
}
