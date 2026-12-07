//! Unpushed work against real temporary repositories. Offline: the "remote" is a bare
//! repository in the same temp folder.

#[expect(dead_code, reason = "shared fixtures; this file uses part of them")]
mod support;

use conn_vcs::work::{WorkState, unpushed_work};
use support::{Fixture, TempDir, commit_all, git, write};

#[tokio::test]
async fn a_pushed_clean_checkout_has_no_work() {
    let fx = Fixture::new("work-clean");
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Clean);
    assert_eq!(work.branch.as_deref(), Some("main"));
    assert!(work.has_remote && work.has_upstream);
    assert_eq!(work.unpushed.count, 0);
    assert!(work.unpushed.commits.is_empty());
    assert_eq!(work.uncommitted.files, 0);
    assert_eq!(work.stashes, 0);
    let head = git(&fx.work, &["rev-parse", "HEAD"]);
    assert_eq!(work.head_commit.as_deref(), Some(head.trim()));
}

#[tokio::test]
async fn commits_on_no_remote_changes_and_stashes_are_work() {
    let fx = Fixture::new("work-dirty");
    write(&fx.work, "a.txt", "one\n");
    let first = commit_all(&fx.work, "first unpushed");
    write(&fx.work, "a.txt", "one\ntwo\n");
    let second = commit_all(&fx.work, "second unpushed");
    // Another local branch with a commit of its own.
    git(&fx.work, &["branch", "side", "HEAD~2"]);
    git(&fx.work, &["checkout", "-q", "side"]);
    write(&fx.work, "b.txt", "b\n");
    commit_all(&fx.work, "side work");
    git(&fx.work, &["checkout", "-q", "main"]);
    // A stash, then uncommitted and untracked changes.
    write(&fx.work, "README.md", "# stashed\n");
    git(&fx.work, &["stash", "-q"]);
    write(&fx.work, "src/lib.rs", "pub fn one() -> u32 {\n    2\n}\n");
    write(&fx.work, "new.txt", "new\n");

    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.state, WorkState::Dirty);
    assert_eq!(work.unpushed.head, 2);
    assert_eq!(work.unpushed.count, 3, "main's two and side's one");
    assert_eq!(work.ahead_of_upstream, 2);
    let shas: Vec<&str> = work
        .unpushed
        .commits
        .iter()
        .map(|c| c.sha.as_str())
        .collect();
    assert_eq!(shas, [second.as_str(), first.as_str()], "newest first");
    assert_eq!(work.unpushed.commits[0].subject, "second unpushed");
    let mut branches: Vec<(String, u64)> = work
        .unpushed
        .branches
        .iter()
        .map(|b| (b.name.clone(), b.count))
        .collect();
    branches.sort();
    assert_eq!(branches, [("main".into(), 2), ("side".into(), 1)]);
    assert_eq!(work.uncommitted.files, 2);
    assert!(work.uncommitted.paths.contains(&"src/lib.rs".to_owned()));
    assert!(work.uncommitted.paths.contains(&"new.txt".to_owned()));
    assert!(work.uncommitted.insertions >= 1 && work.uncommitted.deletions >= 1);
    assert_eq!(work.stashes, 1);

    // Once pushed, the commits are on a remote branch and stop counting.
    git(&fx.work, &["push", "-q", "origin", "main", "side"]);
    let work = unpushed_work(&fx.work).await.unwrap().unwrap();
    assert_eq!(work.unpushed.count, 0);
    assert!(work.unpushed.branches.is_empty());
}

#[tokio::test]
async fn a_repository_without_a_remote_counts_every_commit() {
    let dir = TempDir::new("work-local");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "test"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    write(dir.path(), "a.txt", "a\n");
    commit_all(dir.path(), "only");
    let work = unpushed_work(dir.path()).await.unwrap().unwrap();
    assert!(!work.has_remote && !work.has_upstream);
    assert_eq!(work.unpushed.count, 1);
    assert_eq!(work.state, WorkState::Dirty);
}

#[tokio::test]
async fn an_empty_repository_and_a_plain_folder() {
    let dir = TempDir::new("work-empty");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let work = unpushed_work(dir.path()).await.unwrap().unwrap();
    assert_eq!(work.head_commit, None);
    assert_eq!(work.state, WorkState::Clean);
    let plain = TempDir::new("work-plain");
    assert!(unpushed_work(plain.path()).await.unwrap().is_none());
}
