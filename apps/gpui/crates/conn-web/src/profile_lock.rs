//! One Conn per browser profile. Chromium refuses a profile another process holds, and a second
//! Conn on the same profile fails `cef_initialize` (for example with exit code 24) for the rest of
//! its life. A file lock in the profile directory finds the other process first, so the start
//! fails with its process id and can try again once that process quits.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The lock file inside the profile directory.
pub(crate) const LOCK_FILE: &str = "conn-app.lock";

/// Takes the profile's lock for this process and writes its process id into the lock file. The
/// lock lasts while the returned file stays open; the system releases it when the process ends.
///
/// # Errors
///
/// A message that names the other process when it holds the lock, or the I/O error.
pub(crate) fn acquire(profile_dir: &Path) -> Result<File, String> {
    let path = profile_dir.join(LOCK_FILE);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| format!("could not open {}: {err}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            let holder = holder.trim();
            let who = if holder.is_empty() {
                "Another Conn".to_owned()
            } else {
                format!("Another Conn (process {holder})")
            };
            return Err(format!(
                "{who} is using the browser profile at {}. Quit it, then open the tab again.",
                profile_dir.display()
            ));
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("could not lock {}: {err}", path.display()));
        }
    }
    let written = file
        .set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)))
        .and_then(|_| write!(file, "{}", std::process::id()))
        .and_then(|()| file.flush());
    if let Err(err) = written {
        return Err(format!("could not write {}: {err}", path.display()));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_with_the_first_ones_process_id_until_it_lets_go() {
        let dir = std::env::temp_dir().join(format!(
            "conn-web-profile-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = acquire(&dir).unwrap();
        let refused = acquire(&dir).unwrap_err();
        assert!(
            refused.contains(&format!("process {}", std::process::id())),
            "{refused}"
        );
        drop(first);
        assert!(acquire(&dir).is_ok(), "the lock frees with its holder");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
