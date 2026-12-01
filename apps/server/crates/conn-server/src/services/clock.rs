//! Wall clock trait shared by `conn-server` services so unit tests can control time cleanly.

#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

/// Wall clock returning milliseconds since the Unix epoch.
pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now_ms(&self) -> i64;
}

/// Real system wall clock using `conn_support::time::now_ms`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        conn_support::time::now_ms() as i64
    }
}

/// Deterministic test clock for unit tests.
#[cfg(test)]
#[derive(Clone, Debug)]
pub struct TestClock(Arc<AtomicI64>);

#[cfg(test)]
impl TestClock {
    pub fn new(now_ms: i64) -> Self {
        Self(Arc::new(AtomicI64::new(now_ms)))
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.0.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}
