//! In-process Chrome DevTools Protocol (CDP), JavaScript dialog, and file chooser bridge types
//! exposed by [`crate::BrowserView`] for desktop tab automation.

use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Pending JavaScript dialog (`alert`, `confirm`, `prompt`, or `beforeunload`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsDialogInfo {
    /// `"alert"`, `"confirm"`, `"prompt"`, or `"beforeunload"`.
    pub dialog_type: String,
    pub message: String,
    pub default_value: String,
}

/// Pending `<input type="file">` chooser intercepted for an agent action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChooserInfo {
    pub multiple: bool,
    pub accept: String,
}

/// Callback invoked when a CDP method call finishes.
pub type CdpReply = Box<dyn FnOnce(Result<Value, String>) + Send + 'static>;

/// Callback invoked for each CDP event `(method, params)`.
pub type CdpEventListener = Arc<dyn Fn(&str, &Value) + Send + Sync + 'static>;

/// Callback invoked when a JS dialog or file chooser state changes.
pub type DialogChangeListener = Arc<dyn Fn() + Send + Sync + 'static>;

/// Work to run on the browser UI thread.
pub(crate) type UiTask = Box<dyn FnOnce() + Send>;

/// Sends a CDP message from the UI thread.
pub(crate) type CdpDispatch = Arc<dyn Fn(&[u8]) -> Result<(), &'static str> + Send + Sync>;

/// Shared state tracking pending CDP replies and event listeners for one [`crate::BrowserView`].
pub(crate) struct CdpCore {
    pub(crate) next_id: i32,
    pub(crate) pending: HashMap<i32, CdpReply>,
    pub(crate) listeners: Vec<(u64, CdpEventListener)>,
    pub(crate) next_listener_id: u64,
    pub(crate) closed: bool,
}

impl Default for CdpCore {
    fn default() -> Self {
        Self {
            next_id: 1,
            pending: HashMap::new(),
            listeners: Vec::new(),
            next_listener_id: 1,
            closed: false,
        }
    }
}

impl CdpCore {
    /// Routes a raw CDP JSON message delivered by CEF's `DevToolsMessageObserver`.
    pub(crate) fn on_message(&mut self, bytes: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if let Some(id) = value
            .get("id")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
        {
            if let Some(reply) = self.pending.remove(&id) {
                if let Some(error) = value.get("error") {
                    let msg = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("CDP command failed")
                        .to_owned();
                    reply(Err(msg));
                } else {
                    reply(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
            return;
        }
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            let listeners: Vec<CdpEventListener> =
                self.listeners.iter().map(|(_, cb)| cb.clone()).collect();
            for cb in listeners {
                cb(method, &params);
            }
        }
    }

    /// Fails all pending CDP calls (called on detach or view close).
    pub(crate) fn fail_pending(&mut self, reason: &str) {
        for (_, reply) in self.pending.drain() {
            reply(Err(reason.to_owned()));
        }
    }

    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.fail_pending("Browser view closed.");
    }
}

/// Thread-safe handle to a [`crate::BrowserView`]'s in-process CDP channel.
///
/// Can be cloned and used from background Tokio tasks; requests are marshaled onto CEF's UI
/// thread automatically.
#[derive(Clone)]
pub struct CdpHandle {
    core: Arc<Mutex<CdpCore>>,
    run_on_ui: fn(UiTask) -> bool,
    dispatch: CdpDispatch,
}

impl fmt::Debug for CdpHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpHandle").finish_non_exhaustive()
    }
}

impl CdpHandle {
    pub(crate) fn new(
        core: Arc<Mutex<CdpCore>>,
        run_on_ui: fn(UiTask) -> bool,
        dispatch: CdpDispatch,
    ) -> Self {
        Self {
            core,
            run_on_ui,
            dispatch,
        }
    }

    /// Sends one CDP command (`method`, `params`) and delivers its result to `reply`.
    pub fn send(&self, method: &str, params: Value, reply: CdpReply) {
        let id = {
            let Ok(mut core) = self.core.lock() else {
                reply(Err("CDP state lock poisoned.".to_owned()));
                return;
            };
            if core.closed {
                reply(Err("Browser view is closed.".to_owned()));
                return;
            }
            let id = core.next_id;
            core.next_id = core.next_id.wrapping_add(1).max(1);
            core.pending.insert(id, reply);
            id
        };
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let bytes = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(err) => {
                self.fail_request(id, format!("Failed to encode CDP message: {err}"));
                return;
            }
        };
        let handle = self.clone();
        let accepted = (self.run_on_ui)(Box::new(move || {
            // A detach or close may have failed this request while its UI task was queued.
            if handle
                .core
                .lock()
                .is_ok_and(|core| core.pending.contains_key(&id))
                && let Err(reason) = (handle.dispatch)(&bytes)
            {
                handle.fail_request(id, reason.to_owned());
            }
        }));
        if !accepted {
            self.fail_request(
                id,
                "CEF could not post the CDP task to the UI thread.".to_owned(),
            );
        }
    }

    fn fail_request(&self, id: i32, reason: String) {
        let reply = self
            .core
            .lock()
            .ok()
            .and_then(|mut core| core.pending.remove(&id));
        if let Some(reply) = reply {
            reply(Err(reason));
        }
    }

    /// Registers a listener for CDP events and returns its unsubscribe id.
    #[must_use]
    pub fn add_event_listener(&self, listener: CdpEventListener) -> u64 {
        let Ok(mut core) = self.core.lock() else {
            return 0;
        };
        let id = core.next_listener_id;
        core.next_listener_id = core.next_listener_id.saturating_add(1);
        core.listeners.push((id, listener));
        id
    }

    /// Removes a previously registered CDP event listener.
    pub fn remove_event_listener(&self, listener_id: u64) {
        if let Ok(mut core) = self.core.lock() {
            core.listeners.retain(|(id, _)| *id != listener_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_now(task: UiTask) -> bool {
        task();
        true
    }

    fn send(handle: &CdpHandle) -> std::sync::mpsc::Receiver<Result<Value, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        handle.send(
            "Page.getLayoutMetrics",
            serde_json::json!({}),
            Box::new(move |result| {
                tx.send(result).expect("receiver");
            }),
        );
        rx
    }

    #[test]
    fn rejected_ui_task_completes_the_request_without_sending() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let handle = CdpHandle::new(
            core.clone(),
            |_| false,
            Arc::new(|_| panic!("task was rejected")),
        );
        let reply = send(&handle);
        assert!(core.lock().expect("lock").pending.is_empty());
        assert_eq!(
            reply.try_recv().expect("immediate reply"),
            Err("CEF could not post the CDP task to the UI thread.".into())
        );
    }

    #[test]
    fn send_failure_completes_only_the_failed_request() {
        for reason in [
            "CEF browser host is unavailable for CDP.",
            "CEF rejected the DevTools message.",
        ] {
            let core = Arc::new(Mutex::new(CdpCore::default()));
            let calls = AtomicUsize::new(0);
            let handle = CdpHandle::new(
                core.clone(),
                run_now,
                Arc::new(move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                        Err(reason)
                    } else {
                        Ok(())
                    }
                }),
            );
            let first = send(&handle);
            assert_eq!(
                send(&handle).try_recv().expect("immediate reply"),
                Err(reason.into())
            );
            let third = send(&handle);
            let mut core = core.lock().expect("lock");
            assert!(!core.pending.contains_key(&2));
            core.on_message(br#"{"id":1,"result":"first"}"#);
            core.on_message(br#"{"id":3,"result":"third"}"#);
            assert_eq!(
                first.try_recv().expect("first reply"),
                Ok(Value::from("first"))
            );
            assert_eq!(
                third.try_recv().expect("next reply"),
                Ok(Value::from("third"))
            );
        }
    }

    #[test]
    fn detach_fails_queued_calls_and_allows_the_next_send_until_close() {
        thread_local! {
            static QUEUED: std::cell::Cell<Option<UiTask>> = const { std::cell::Cell::new(None) };
        }
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let handle = CdpHandle::new(
            core.clone(),
            |task| {
                QUEUED.set(Some(task));
                true
            },
            Arc::new(|bytes| {
                let message: Value = serde_json::from_slice(bytes).expect("CDP message");
                assert_eq!(
                    message["id"], 2,
                    "only the request after detach should reach CEF"
                );
                Ok(())
            }),
        );
        let interrupted = send(&handle);
        core.lock()
            .expect("lock")
            .fail_pending("DevTools agent detached.");
        assert_eq!(
            interrupted.try_recv().expect("detach reply"),
            Err("DevTools agent detached.".into())
        );
        QUEUED.take().expect("queued before detach")();

        let next = send(&handle);
        QUEUED.take().expect("queued after detach")();
        core.lock()
            .expect("lock")
            .on_message(br#"{"id":2,"result":"ok"}"#);
        assert_eq!(
            next.try_recv().expect("reply after detach"),
            Ok(Value::from("ok"))
        );

        core.lock().expect("lock").close();
        assert_eq!(
            send(&handle).try_recv().expect("close reply"),
            Err("Browser view is closed.".into())
        );
        assert!(QUEUED.take().is_none());
    }

    #[test]
    fn cdp_core_routes_results_errors_and_events() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sent_clone = sent.clone();
        let handle = CdpHandle::new(
            core.clone(),
            run_now,
            Arc::new(move |bytes| {
                sent_clone.lock().expect("lock").push(bytes.to_vec());
                Ok(())
            }),
        );

        let ok_result = Arc::new(Mutex::new(None::<Result<Value, String>>));
        let ok_clone = ok_result.clone();
        handle.send(
            "Runtime.evaluate",
            serde_json::json!({ "expression": "1+1" }),
            Box::new(move |res| {
                *ok_clone.lock().expect("lock") = Some(res);
            }),
        );

        let err_result = Arc::new(Mutex::new(None::<Result<Value, String>>));
        let err_clone = err_result.clone();
        handle.send(
            "Page.bad",
            serde_json::json!({}),
            Box::new(move |res| {
                *err_clone.lock().expect("lock") = Some(res);
            }),
        );

        let event_count = Arc::new(AtomicUsize::new(0));
        let ev_clone = event_count.clone();
        let listener_id = handle.add_event_listener(Arc::new(move |method, _| {
            if method == "Page.loadEventFired" {
                ev_clone.fetch_add(1, Ordering::SeqCst);
            }
        }));

        assert_eq!(sent.lock().expect("lock").len(), 2, "two CDP calls sent");

        {
            let mut guard = core.lock().expect("lock");
            guard.on_message(br#"{"id":1,"result":{"value":2}}"#);
            guard.on_message(br#"{"id":2,"error":{"code":-32601,"message":"not found"}}"#);
            guard.on_message(br#"{"method":"Page.loadEventFired","params":{"timestamp":1.0}}"#);
        }

        assert_eq!(
            *ok_result.lock().expect("lock"),
            Some(Ok(serde_json::json!({"value": 2}))),
            "result routed by id"
        );
        assert_eq!(
            *err_result.lock().expect("lock"),
            Some(Err("not found".to_owned())),
            "error routed by id"
        );
        assert_eq!(
            event_count.load(Ordering::SeqCst),
            1,
            "CDP event delivered to listener"
        );

        handle.remove_event_listener(listener_id);
        {
            let mut guard = core.lock().expect("lock");
            guard.on_message(br#"{"method":"Page.loadEventFired","params":{"timestamp":2.0}}"#);
        }
        assert_eq!(
            event_count.load(Ordering::SeqCst),
            1,
            "removed listener stops receiving events"
        );
    }
}
