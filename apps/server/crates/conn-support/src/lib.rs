//! Shared helpers, with optional rustls configuration for HTTPS callers.
//! Only login values and the optional TLS config hold shared state.

pub mod base64;
pub mod fs;
pub mod git_guard;
pub mod hex;
pub mod hmac;
pub mod home;
pub mod ids;
pub mod input;
pub mod json;
pub mod login_env;
pub mod modes;
pub mod secret_store;
pub mod spawn_guard;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod text;
pub mod time;
#[cfg(feature = "tls")]
pub mod tls;
pub mod url;

/// Locks a std mutex. A poisoned lock means a thread panicked while it held the lock: a bug.
/// With `panic = "abort"` a release build stops at the panic itself.
pub fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("mutex poisoned")
}

/// `CONN_SERVER_INERT=1`: a rehearsal copy of a state folder. The server imports, recovers and
/// answers as usual, but no agent can run: it has no providers, the scheduled-task timer is
/// off, it has no peer links, refuses pull request actions, and neither follows tasks in
/// linked environments nor sweeps pull request watches.
/// Runs it imported or recovers fail on the copy instead of doing the original's work twice.
pub fn inert() -> bool {
    std::env::var_os("CONN_SERVER_INERT").is_some_and(|v| v == "1")
}

/// A random version 4 UUID from the OS random source, lowercase and hyphenated, as
/// `crypto.randomUUID` makes them.
///
/// # Panics
///
/// When the OS random source fails, which leaves no safe way to make ids or tokens.
pub fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

#[cfg(test)]
mod sealed_probe;

#[cfg(test)]
mod tests {
    #[test]
    fn uuids_have_the_v4_shape() {
        let id = super::uuid_v4();
        let groups: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(groups, [8, 4, 4, 4, 12], "{id}");
        assert_eq!(id.chars().nth(14), Some('4'), "version 4: {id}");
        assert!(
            matches!(id.chars().nth(19), Some('8' | '9' | 'a' | 'b')),
            "variant: {id}"
        );
        assert_eq!(id, id.to_lowercase(), "lowercase");
        assert_ne!(id, super::uuid_v4(), "random");
    }
}
