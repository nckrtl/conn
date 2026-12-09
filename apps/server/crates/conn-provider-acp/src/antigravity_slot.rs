//! One `--app-data-dir` folder (a slot) per Conn thread, and a disposable one per throwaway.
//!
//! Every `agy acp` process of an instance used to share `<profile>/antigravity-acp`. agy keeps
//! each conversation there (`conversations/<id>.db`, `brain/<id>`) and, on every boot,
//! resumes the unfinished conversations it finds (`ResumeConversationsFromRestart`). With one
//! shared folder, each new process resumed other threads' conversations: it took their
//! persisted MCP entries and told their live conversations that "all your subagents and
//! background tasks have been stopped due to server restart" (pingdotgg/t3code#43012).
//!
//! A slot holds only its own thread's conversations, so a boot resumes nothing foreign:
//!
//! - Threads: `<profile>/threads/<sha256(thread id)[..24]>`. Throwaways (model refresh, sign-in
//!   check, text generation): `<profile>/disposable/<uuid>`, removed when the process ends.
//! - The account files are shared: each slot links them to `antigravity-acp/`. agy 1.5.27
//!   writes OAuth files atomically (a rename), which replaces the link with a file; the next
//!   reconcile, before a spawn and after an exit, moves the newer file back to the shared
//!   folder and links it again.
//! - `settings.json` is the slot's own copy. Skills and `mcp_config.json` stay in the profile's
//!   `config/` (`--gemini-dir`), shared as before.
//! - `<slot>/.conn.lock` (`flock`) is held for the process's lifetime; under it, the slot's
//!   conversation summaries are cleared before the boot.
//! - A conversation still in the legacy shared folder is copied into the slot on its first
//!   resume, with its brain and its subagents' conversations; the legacy folder is never
//!   changed.
//!
//! Everything here blocks: call it off the runtime thread.

use std::fs::File;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The folder all processes shared before slots, and the home of the shared account files.
pub(crate) const LEGACY: &str = "antigravity-acp";
/// The account files every slot links to the shared folder.
const SHARED: &[&str] = &[
    "acp_token.json",
    "antigravity-oauth-token",
    "installation_id",
    "mcp_oauth_tokens.json",
    "plugin_data",
];
/// What agy keeps of the conversations it may resume; cleared before each boot.
const SUMMARIES: &[&str] = &[
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "conversation_summaries.db-journal",
    "jetbox_summaries_proto.pb",
];
const LOCK: &str = ".conn.lock";
/// How long a spawn waits for an earlier process of the same thread to release its slot.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// A migration copies at most this many subagent conversations (depth and count).
const MAX_CHILD_DEPTH: usize = 4;
const MAX_CONVERSATIONS: usize = 256;
const STAGING: &str = ".conn-migrating-";

/// Where a slot is: `relative` goes to `--app-data-dir` (agy joins it beneath the profile).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotPath {
    pub relative: String,
    pub dir: PathBuf,
    pub disposable: bool,
}

/// The slot of one Conn thread.
pub(crate) fn thread_slot(profile: &Path, thread_id: &str) -> SlotPath {
    use sha2::Digest;
    let hash = conn_support::hex::hex(&sha2::Sha256::digest(thread_id.as_bytes()));
    let key = hash.get(..24).unwrap_or(&hash);
    let relative = format!("threads/{key}");
    SlotPath {
        dir: profile.join(&relative),
        relative,
        disposable: false,
    }
}

/// A new slot for one throwaway process.
pub(crate) fn disposable_slot(profile: &Path) -> SlotPath {
    let relative = format!("disposable/{}", conn_support::uuid_v4());
    SlotPath {
        dir: profile.join(&relative),
        relative,
        disposable: true,
    }
}

/// The slot that holds a native conversation: the first thread slot with its database, else
/// the legacy shared folder. For readers that know only the session id.
pub(crate) fn app_data_for_session(profile: &Path, session: &str) -> PathBuf {
    let file = format!("{session}.db");
    if safe_id(session)
        && let Ok(entries) = std::fs::read_dir(profile.join("threads"))
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir
                .join("conversations")
                .join(&file)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
            {
                return dir;
            }
        }
    }
    profile.join(LEGACY)
}

/// A slot held for one process: the lock is released, the shared files reconciled and a
/// disposable slot removed by [`Self::release`] (or on drop, without the reconcile).
pub(crate) struct Held {
    path: SlotPath,
    shared: PathBuf,
    lock: Option<File>,
}

impl Held {
    /// Creates the slot (0700), takes its lock (waiting up to [`LOCK_WAIT`]), and prepares it
    /// for a boot: summaries cleared, the shared files linked, `settings.json` copied.
    pub(crate) fn acquire(profile: &Path, path: SlotPath) -> std::io::Result<Self> {
        let shared = profile.join(LEGACY);
        for dir in [path.dir.parent().unwrap_or(profile), path.dir.as_path()] {
            std::fs::create_dir_all(dir)?;
            private(dir)?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.dir.join(LOCK))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(std::io::Error::other(
                        "another Antigravity process still uses this thread's folder",
                    ));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        let held = Self {
            path,
            shared,
            lock: Some(file),
        };
        for name in SUMMARIES {
            remove_file(&held.path.dir.join(name))?;
        }
        if let Err(error) = reconcile(&held.path.dir, &held.shared) {
            eprintln!("Could not link the shared Antigravity account files: {error}");
        }
        copy_settings(&held.shared, &held.path.dir)?;
        Ok(held)
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.path.dir
    }

    /// After the process has ended: the shared files reconciled, the lock released, a
    /// disposable slot removed.
    pub(crate) fn release(mut self) {
        if let Err(error) = reconcile(&self.path.dir, &self.shared) {
            eprintln!("Could not reconcile the shared Antigravity account files: {error}");
        }
        self.finish();
    }

    fn finish(&mut self) {
        if let Some(lock) = self.lock.take() {
            if self.path.disposable {
                let _ = std::fs::remove_dir_all(&self.path.dir);
            }
            drop(lock);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(unix)]
fn private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn private(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The slot's own `settings.json`, a copy of the shared one `prepare_profile` writes.
fn copy_settings(shared: &Path, slot: &Path) -> std::io::Result<()> {
    let target = slot.join("settings.json");
    if target.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(std::io::Error::other(
            "the slot's settings.json is not a file",
        ));
    }
    match std::fs::read(shared.join("settings.json")) {
        Ok(body) => conn_support::fs::write_atomic(&target, &body, 0o600),
        Err(error) if error.kind() == NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Each shared account file is a link to the shared folder. A file agy wrote in place of the
/// link (an atomic rewrite, or the first sign-in in this slot) moves to the shared folder when
/// it is at least as new as the shared one; an older one goes. A folder in place of
/// `plugin_data` moves only when the shared folder has none.
fn reconcile(slot: &Path, shared: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(shared)?;
    for name in SHARED {
        let link = slot.join(name);
        let target = shared.join(name);
        let relative = Path::new("..").join("..").join(LEGACY).join(name);
        match link.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                if std::fs::read_link(&link)? == relative {
                    continue;
                }
                std::fs::remove_file(&link)?;
            }
            Ok(meta) if meta.is_file() => {
                let shared_time = target
                    .symlink_metadata()
                    .ok()
                    .filter(std::fs::Metadata::is_file)
                    .and_then(|m| m.modified().ok());
                let newer = match (meta.modified().ok(), shared_time) {
                    (_, None) => true,
                    (Some(slot_time), Some(shared_time)) => slot_time >= shared_time,
                    (None, Some(_)) => false,
                };
                let target_is_dir = target.symlink_metadata().is_ok_and(|m| m.is_dir());
                if newer && !target_is_dir {
                    std::fs::rename(&link, &target)?;
                } else {
                    std::fs::remove_file(&link)?;
                }
            }
            Ok(meta) if meta.is_dir() => {
                if target.symlink_metadata().is_err() {
                    std::fs::rename(&link, &target)?;
                } else {
                    // Both are folders: agy keeps the slot's own copy.
                    continue;
                }
            }
            Ok(_) => continue,
            Err(error) if error.kind() == NotFound => {}
            Err(error) => return Err(error),
        }
        if target.symlink_metadata().is_ok() {
            symlink(&relative, &link)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A native id that is safe as one path component.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Before a resume: when the slot lacks the conversation and the legacy shared folder has it,
/// copies its database files, its brain and its subagents' conversations into the slot. Each
/// part is copied under a staging name and then renamed; the `.db` is renamed last, so a
/// conversation counts as migrated only once all of it is there. The legacy folder is only
/// read. True when the root conversation was copied now.
pub(crate) fn migrate(legacy: &Path, slot: &Path, session: &str) -> std::io::Result<bool> {
    let mut budget = MAX_CONVERSATIONS;
    migrate_one(legacy, slot, session, 0, &mut budget)
}

fn migrate_one(
    legacy: &Path,
    slot: &Path,
    id: &str,
    depth: usize,
    budget: &mut usize,
) -> std::io::Result<bool> {
    if !safe_id(id) || *budget == 0 {
        return Ok(false);
    }
    *budget -= 1;
    let conversations = slot.join("conversations");
    let db = format!("{id}.db");
    if conversations.join(&db).symlink_metadata().is_ok() {
        return Ok(false);
    }
    let source = legacy.join("conversations");
    if !source
        .join(&db)
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        return Ok(false);
    }
    std::fs::create_dir_all(&conversations)?;
    let brain = legacy.join("brain").join(id);
    let slot_brain = slot.join("brain");
    if brain.symlink_metadata().is_ok_and(|m| m.is_dir())
        && slot_brain.join(id).symlink_metadata().is_err()
    {
        std::fs::create_dir_all(&slot_brain)?;
        let staging = slot_brain.join(format!("{STAGING}{id}"));
        let _ = std::fs::remove_dir_all(&staging);
        copy_tree(&brain, &staging)?;
        std::fs::rename(&staging, slot_brain.join(id))?;
    }
    if depth < MAX_CHILD_DEPTH {
        for child in children(&slot_brain.join(id)) {
            let _ = migrate_one(legacy, slot, &child, depth + 1, budget)?;
        }
    }
    let suffixes = [".meta", ".db-wal", ".db-shm", ".db"];
    let mut staged = Vec::new();
    for suffix in suffixes {
        let from = source.join(format!("{id}{suffix}"));
        if !from.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let staging = conversations.join(format!("{STAGING}{id}{suffix}"));
        std::fs::copy(&from, &staging)?;
        staged.push((staging, conversations.join(format!("{id}{suffix}"))));
    }
    for (staging, target) in staged {
        std::fs::rename(staging, target)?;
    }
    Ok(true)
}

/// The subagent conversations a brain names (`.system_generated/subagents/<id>.json`).
fn children(brain: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(brain.join(".system_generated").join("subagents")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            name.to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .filter(|id| safe_id(id))
                .map(str::to_owned)
        })
        .collect()
}

/// Copies a folder tree; links are not followed and not copied.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("conn-agy-slot-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn thread_slots_are_stable_and_distinct() {
        let profile = Path::new("/p");
        let a = thread_slot(profile, "thread-a");
        assert_eq!(a, thread_slot(profile, "thread-a"));
        assert_ne!(a.dir, thread_slot(profile, "thread-b").dir);
        assert!(a.relative.starts_with("threads/"));
        assert_eq!(a.relative.len(), "threads/".len() + 24);
        assert_eq!(a.dir, profile.join(&a.relative));
        assert!(!a.disposable);
        let d = disposable_slot(profile);
        assert!(d.disposable && d.relative.starts_with("disposable/"));
        assert_ne!(d.dir, disposable_slot(profile).dir);
    }

    #[test]
    fn acquire_links_shared_files_clears_summaries_and_copies_settings() {
        let profile = folder();
        let shared = profile.join(LEGACY);
        write(&shared.join("acp_token.json"), "token");
        write(&shared.join("installation_id"), "install");
        write(&shared.join("plugin_data/x"), "p");
        write(&shared.join("settings.json"), "{\"a\":1}");
        let path = thread_slot(&profile, "t");
        write(&path.dir.join("conversation_summaries.db"), "s");
        write(&path.dir.join("jetbox_summaries_proto.pb"), "s");
        let held = Held::acquire(&profile, path).unwrap();
        let slot = held.dir().to_path_buf();
        for name in ["acp_token.json", "installation_id", "plugin_data"] {
            assert!(
                slot.join(name).symlink_metadata().unwrap().is_symlink(),
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(slot.join("acp_token.json")).unwrap(),
            "token"
        );
        // Absent shared files get no dangling link.
        assert!(
            slot.join("mcp_oauth_tokens.json")
                .symlink_metadata()
                .is_err()
        );
        assert!(!slot.join("conversation_summaries.db").exists());
        assert!(!slot.join("jetbox_summaries_proto.pb").exists());
        let settings = slot.join("settings.json");
        assert!(settings.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), "{\"a\":1}");
        held.release();
        assert!(slot.exists(), "a thread slot stays");
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn a_held_slot_is_exclusive_until_released() {
        let profile = folder();
        let held = Held::acquire(&profile, thread_slot(&profile, "t")).unwrap();
        let file = File::options()
            .write(true)
            .open(held.dir().join(LOCK))
            .unwrap();
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        held.release();
        file.try_lock().unwrap();
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn a_disposable_slot_goes_on_release_and_on_drop() {
        let profile = folder();
        let held = Held::acquire(&profile, disposable_slot(&profile)).unwrap();
        let dir = held.dir().to_path_buf();
        write(&dir.join("conversations/x.db"), "db");
        held.release();
        assert!(!dir.exists());
        let held = Held::acquire(&profile, disposable_slot(&profile)).unwrap();
        let dir = held.dir().to_path_buf();
        drop(held);
        assert!(!dir.exists());
        std::fs::remove_dir_all(profile).unwrap();
    }

    /// agy 1.5.27 rewrites OAuth files with a rename, which replaces the link with a file.
    #[test]
    fn a_replaced_link_moves_back_to_the_shared_folder() {
        let profile = folder();
        let shared = profile.join(LEGACY);
        write(&shared.join("acp_token.json"), "old");
        let held = Held::acquire(&profile, thread_slot(&profile, "t")).unwrap();
        let link = held.dir().join("acp_token.json");
        std::fs::remove_file(&link).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&link, "new").unwrap();
        // A file agy wrote that the shared folder lacks moves there too.
        std::fs::write(held.dir().join("mcp_oauth_tokens.json"), "mcp").unwrap();
        held.release();
        assert_eq!(
            std::fs::read_to_string(shared.join("acp_token.json")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("mcp_oauth_tokens.json")).unwrap(),
            "mcp"
        );
        let slot = thread_slot(&profile, "t").dir;
        assert!(
            slot.join("acp_token.json")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert!(
            slot.join("mcp_oauth_tokens.json")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );

        // A slot file older than the shared one goes; the newer shared token stays.
        std::fs::remove_file(slot.join("acp_token.json")).unwrap();
        std::fs::write(slot.join("acp_token.json"), "stale").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(shared.join("acp_token.json"), "newest").unwrap();
        Held::acquire(&profile, thread_slot(&profile, "t"))
            .unwrap()
            .release();
        assert_eq!(
            std::fs::read_to_string(shared.join("acp_token.json")).unwrap(),
            "newest"
        );
        assert_eq!(
            std::fs::read_to_string(slot.join("acp_token.json")).unwrap(),
            "newest"
        );
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn migration_copies_a_conversation_with_its_brain_and_children() {
        let profile = folder();
        let legacy = profile.join(LEGACY);
        for (id, body) in [("root", "r"), ("child", "c"), ("other", "o")] {
            write(&legacy.join(format!("conversations/{id}.db")), body);
            write(&legacy.join(format!("conversations/{id}.db-wal")), "wal");
            write(&legacy.join(format!("brain/{id}/notes.md")), body);
        }
        write(
            &legacy.join("brain/root/.system_generated/subagents/child.json"),
            "{}",
        );
        let slot = thread_slot(&profile, "t").dir;
        std::fs::create_dir_all(&slot).unwrap();
        assert!(migrate(&legacy, &slot, "root").unwrap());
        for id in ["root", "child"] {
            assert!(
                slot.join(format!("conversations/{id}.db")).is_file(),
                "{id}"
            );
            assert!(
                slot.join(format!("conversations/{id}.db-wal")).is_file(),
                "{id}"
            );
            assert!(slot.join(format!("brain/{id}/notes.md")).is_file(), "{id}");
        }
        assert!(!slot.join("conversations/other.db").exists());
        assert!(
            std::fs::read_dir(slot.join("conversations"))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(STAGING))
        );
        // The legacy folder is untouched.
        assert!(legacy.join("conversations/root.db").is_file());
        assert!(legacy.join("brain/root/notes.md").is_file());
        // A slot that already has the conversation keeps its own copy.
        std::fs::write(slot.join("conversations/root.db"), "slot").unwrap();
        assert!(!migrate(&legacy, &slot, "root").unwrap());
        assert_eq!(
            std::fs::read_to_string(slot.join("conversations/root.db")).unwrap(),
            "slot"
        );
        // Unsafe ids and absent conversations copy nothing.
        assert!(!migrate(&legacy, &slot, "../root").unwrap());
        assert!(!migrate(&legacy, &slot, "missing").unwrap());
        assert!(!slot.join("conversations/missing.db").exists());
        assert_eq!(app_data_for_session(&profile, "root"), slot);
        assert_eq!(app_data_for_session(&profile, "other"), legacy);
        std::fs::remove_dir_all(profile).unwrap();
    }
}
