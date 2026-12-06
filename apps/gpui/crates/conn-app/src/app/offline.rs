//! Which environments the sidebar marks Disconnected: switched on, but lost.
//!
//! A row wears the red bolt only for an environment the user keeps connected: the primary
//! connection, a linked machine, or an Instance chosen for linking. An environment switched off
//! or connected only while work needs it ([`ConnApp::linked_demand`]) never does. Lost means the
//! connection failed, a reconnect is past its first attempt, or it has not connected for
//! [`GRACE`]: a blip while a laptop wakes is not worth a badge.

use std::collections::HashMap;
use std::time::Duration;

use conn_client::ConnectionStatus;
use gpui_kit::Context;

use conn_desktop::orbit::OrbitFleet;

use super::ConnApp;
use super::linked::LinkedEnvironments;
use crate::sidebar::row_status::Offline;

/// How long an environment may go without a connection before its rows say so.
pub(crate) const GRACE: Duration = Duration::from_secs(5);

/// Whose connection: the primary one, or a linked environment by id.
type Key = Option<String>;

/// One spell without a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Down {
    /// Tells this spell from a later one, for the timer that ends its grace.
    spell: u64,
    /// The grace has passed.
    expired: bool,
}

/// Which connections are down, and whether for longer than [`GRACE`].
#[derive(Debug, Default)]
pub(super) struct ConnectionWatch {
    down: HashMap<Key, Down>,
    spells: u64,
}

impl ConnectionWatch {
    /// Records `status` for `key`. Returns the spell that just started when the connection just
    /// went down, for the caller to [`Self::expire`] once [`GRACE`] has passed.
    fn note(&mut self, key: Key, status: &ConnectionStatus) -> Option<u64> {
        if matches!(status, ConnectionStatus::Connected) {
            self.down.remove(&key);
            return None;
        }
        if self.down.contains_key(&key) {
            return None;
        }
        self.spells += 1;
        self.down.insert(
            key,
            Down {
                spell: self.spells,
                expired: false,
            },
        );
        Some(self.spells)
    }

    /// Ends the grace of `spell`, if `key` is still down in it.
    fn expire(&mut self, key: &Key, spell: u64) -> bool {
        match self.down.get_mut(key) {
            Some(down) if down.spell == spell && !down.expired => {
                down.expired = true;
                true
            }
            _ => false,
        }
    }

    fn forget(&mut self, key: &Key) {
        self.down.remove(key);
    }

    /// Forgets every linked environment's connection, keeping the primary one's.
    pub(super) fn forget_linked(&mut self) {
        self.down.retain(|key, _| key.is_none());
    }

    fn lost(&self, key: &Key, status: Option<&ConnectionStatus>) -> bool {
        lost(status, self.down.get(key).is_some_and(|down| down.expired))
    }
}

/// Whether a connection in `status`, down for longer than [`GRACE`] or not, counts as lost.
fn lost(status: Option<&ConnectionStatus>, past_grace: bool) -> bool {
    match status {
        None | Some(ConnectionStatus::Connected) => false,
        Some(ConnectionStatus::Failed(_)) => true,
        Some(ConnectionStatus::Reconnecting { attempt }) if *attempt >= 2 => true,
        Some(ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. }) => past_grace,
    }
}

impl ConnApp {
    /// Records the primary connection's `status`.
    pub(super) fn watch_primary_status(
        &mut self,
        status: &ConnectionStatus,
        cx: &mut Context<'_, Self>,
    ) {
        self.watch_status(None, status, cx);
    }

    /// Records a linked environment's `status`.
    pub(super) fn watch_linked_status(
        &mut self,
        environment_id: &str,
        status: &ConnectionStatus,
        cx: &mut Context<'_, Self>,
    ) {
        self.watch_status(Some(environment_id.to_owned()), status, cx);
    }

    /// Forgets a connection: a new primary server, or a linked environment let go.
    pub(super) fn forget_connection(&mut self, environment_id: Option<&str>) {
        self.connection_watch
            .forget(&environment_id.map(str::to_owned));
    }

    fn watch_status(&mut self, key: Key, status: &ConnectionStatus, cx: &mut Context<'_, Self>) {
        let Some(spell) = self.connection_watch.note(key.clone(), status) else {
            return;
        };
        cx.spawn(async move |app, cx| {
            cx.background_executor().timer(GRACE).await;
            let _ = app.update(cx, |app, cx| {
                if app.connection_watch.expire(&key, spell) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The environments whose rows wear the Disconnected badge now.
    pub(crate) fn offline_environments(&self) -> Offline<'_> {
        offline_environments(
            &self.linked,
            &self.orbit.fleet,
            &self.connection_watch,
            self.connection.is_some().then_some(self.status.as_ref()),
        )
    }
}

/// [`ConnApp::offline_environments`] from the app's parts, for a caller that borrows others.
/// `primary` is the primary connection's status, `None` without a connection.
pub(super) fn offline_environments<'a>(
    linked: &'a LinkedEnvironments,
    fleet: &OrbitFleet,
    watch: &ConnectionWatch,
    primary: Option<Option<&ConnectionStatus>>,
) -> Offline<'a> {
    // Switched on, and a machine or an Instance chosen for linking rather than one work borrows
    // on demand.
    let kept_on = |id: &str| {
        if !linked.settings.is_enabled(id) {
            return false;
        }
        let chosen = linked.settings.instances.contains(id);
        match fleet.find_by_server_id(id) {
            Some(target) => !target.is_instance() || chosen,
            // Not in the fleet's lists yet: only a chosen Instance is surely the user's.
            None => chosen,
        }
    };
    Offline {
        origins: Some(linked.origins()),
        primary: primary.is_some_and(|status| watch.lost(&None, status)),
        linked: linked
            .statuses
            .iter()
            .filter(|(id, status)| kept_on(id) && watch.lost(&Some(id.to_string()), Some(status)))
            .map(|(id, _)| id.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_failure_a_second_attempt_or_a_long_wait_counts_as_lost() {
        assert!(!lost(None, true), "no connection yet");
        assert!(!lost(Some(&ConnectionStatus::Connected), true));
        assert!(lost(
            Some(&ConnectionStatus::Failed("refused".into())),
            false
        ));
        let attempt = |attempt| ConnectionStatus::Reconnecting { attempt };
        assert!(!lost(Some(&attempt(1)), false), "a first retry is a blip");
        assert!(lost(Some(&attempt(2)), false));
        for status in [ConnectionStatus::Connecting, attempt(1)] {
            assert!(!lost(Some(&status), false), "inside the grace: {status:?}");
            assert!(lost(Some(&status), true), "past the grace: {status:?}");
        }
    }

    #[test]
    fn the_grace_runs_from_when_the_connection_went_down() {
        let mut watch = ConnectionWatch::default();
        let key = Some("mini".to_owned());
        let retry = ConnectionStatus::Reconnecting { attempt: 1 };
        let spell = watch
            .note(key.clone(), &ConnectionStatus::Connecting)
            .expect("it just went down");
        assert_eq!(
            watch.note(key.clone(), &retry),
            None,
            "still the same spell"
        );
        assert!(!watch.lost(&key, Some(&retry)));
        assert!(watch.expire(&key, spell));
        assert!(watch.lost(&key, Some(&retry)));
        // Back up, then down again: the old spell's timer ends nothing.
        watch.note(key.clone(), &ConnectionStatus::Connected);
        let again = watch.note(key.clone(), &retry).expect("down again");
        assert!(!watch.expire(&key, spell));
        assert!(!watch.lost(&key, Some(&retry)));
        assert!(watch.expire(&key, again));
        // Another environment has its own.
        assert!(!watch.lost(&None, Some(&retry)));
        watch.forget_linked();
        assert!(!watch.lost(&key, Some(&retry)));
    }
}
