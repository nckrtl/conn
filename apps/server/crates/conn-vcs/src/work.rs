//! Unpushed work in one checkout: commits that no remote branch holds, changes not yet
//! committed, and stashes. Orbit reads it from an Instance's own Conn Server before it removes
//! or replaces the Instance (`GET /api/orbit/work` in `conn-server`).
//!
//! - "Unpushed" means reachable from a local branch (or HEAD) and from no remote-tracking ref
//!   (`--not --remotes`), so a commit already on any remote branch is not counted. Nothing
//!   is fetched: remote refs are as the last fetch or push left them.
//! - The working tree comes from [`crate::status::local_status`], the same read the status
//!   stream uses; the upstream counts come from [`crate::status::remote_status`].
//! - Every list is capped. Text from git (paths, branch names, subjects) is passed on as is;
//!   no file content is read.

use std::path::Path;

use serde::Serialize;

use crate::{
    error::VcsResult,
    repo::{self, git, optional_text},
    status,
};

/// Commits listed for HEAD.
pub const MAX_COMMITS: usize = 20;
/// Local branches checked for unpushed commits.
pub const MAX_BRANCHES: usize = 50;
/// Uncommitted paths listed.
pub const MAX_PATHS: usize = 100;
/// Characters kept of a commit subject.
const MAX_SUBJECT_CHARS: usize = 200;

/// Whether anything would be lost if the checkout went away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Clean,
    Dirty,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpushedCommit {
    pub sha: String,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchCount {
    pub name: String,
    pub count: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unpushed {
    /// Commits on any local branch that no remote branch holds.
    pub count: u64,
    /// Of those, the ones reachable from HEAD.
    pub head: u64,
    /// Local branches with unpushed commits, at most [`MAX_BRANCHES`] checked.
    pub branches: Vec<BranchCount>,
    /// HEAD's unpushed commits, newest first, at most [`MAX_COMMITS`].
    pub commits: Vec<UnpushedCommit>,
    /// More branches or commits exist than are listed.
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Uncommitted {
    /// Changed paths, untracked ones included.
    pub files: u64,
    pub insertions: u64,
    pub deletions: u64,
    /// At most [`MAX_PATHS`].
    pub paths: Vec<String>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpushedWork {
    pub state: WorkState,
    /// The checked-out branch; null when HEAD is detached.
    pub branch: Option<String>,
    /// Null before the first commit.
    pub head_commit: Option<String>,
    pub has_remote: bool,
    pub has_upstream: bool,
    pub ahead_of_upstream: u64,
    pub behind_upstream: u64,
    pub unpushed: Unpushed,
    pub uncommitted: Uncommitted,
    pub stashes: u64,
}

fn count_of(text: Option<String>) -> u64 {
    text.and_then(|t| t.trim().parse().ok()).unwrap_or(0)
}

fn non_negative(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// The unpushed work of the checkout at `cwd`; `None` outside a repository.
pub async fn unpushed_work(cwd: &Path) -> VcsResult<Option<UnpushedWork>> {
    Box::pin(unpushed_work_inner(cwd)).await
}

async fn unpushed_work_inner(cwd: &Path) -> VcsResult<Option<UnpushedWork>> {
    if repo::toplevel(cwd).await?.is_none() {
        return Ok(None);
    }
    let local = status::local_status(cwd).await?;
    let remote = status::remote_status(cwd).await?;
    let read = |op: &'static str, args: &[&str]| {
        optional_text(git(op, cwd, args.iter().copied()).timeout(repo::PROBE_TIMEOUT))
    };
    let head_commit = read(
        "OrbitWork.headCommit",
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )
    .await?
    .filter(|sha| !sha.is_empty());
    let has_remote = read("OrbitWork.remotes", &["remote"])
        .await?
        .is_some_and(|r| !r.is_empty());

    let mut unpushed = Unpushed::default();
    if head_commit.is_some() {
        unpushed.head = count_of(
            read(
                "OrbitWork.headCount",
                &["rev-list", "--count", "HEAD", "--not", "--remotes"],
            )
            .await?,
        );
        let log_format = "--format=%H%x00%s".to_owned();
        let max = format!("--max-count={}", MAX_COMMITS + 1);
        let log = read(
            "OrbitWork.headCommits",
            &["log", &log_format, &max, "HEAD", "--not", "--remotes"],
        )
        .await?
        .unwrap_or_default();
        for line in log.lines().filter(|l| !l.is_empty()) {
            if unpushed.commits.len() == MAX_COMMITS {
                unpushed.truncated = true;
                break;
            }
            let (sha, subject) = line.split_once('\0').unwrap_or((line, ""));
            unpushed.commits.push(UnpushedCommit {
                sha: sha.to_owned(),
                subject: subject.chars().take(MAX_SUBJECT_CHARS).collect(),
            });
        }
    }
    unpushed.count = count_of(
        read(
            "OrbitWork.count",
            &["rev-list", "--count", "--branches", "--not", "--remotes"],
        )
        .await?,
    )
    .max(unpushed.head);
    let refs_max = format!("--count={}", MAX_BRANCHES + 1);
    let branches = read(
        "OrbitWork.branches",
        &[
            "for-each-ref",
            "--format=%(refname)",
            &refs_max,
            "refs/heads/",
        ],
    )
    .await?
    .unwrap_or_default();
    for (index, full) in branches.lines().filter(|l| !l.is_empty()).enumerate() {
        if index == MAX_BRANCHES {
            unpushed.truncated = true;
            break;
        }
        // A full ref name, so a branch called `--all` is never read as an option.
        let count = count_of(
            read(
                "OrbitWork.branchCount",
                &["rev-list", "--count", full, "--not", "--remotes"],
            )
            .await?,
        );
        if count > 0 {
            unpushed.branches.push(BranchCount {
                name: full.strip_prefix("refs/heads/").unwrap_or(full).to_owned(),
                count,
            });
        }
    }

    let tree = &local.working_tree;
    let uncommitted = Uncommitted {
        files: tree.files.len() as u64,
        insertions: non_negative(tree.insertions),
        deletions: non_negative(tree.deletions),
        paths: tree
            .files
            .iter()
            .take(MAX_PATHS)
            .map(|f| f.path.clone())
            .collect(),
        truncated: tree.files.len() > MAX_PATHS,
    };
    let stashes = read("OrbitWork.stashes", &["stash", "list", "--format=%H"])
        .await?
        .map_or(0, |s| s.lines().filter(|l| !l.is_empty()).count() as u64);

    let dirty = unpushed.count > 0 || uncommitted.files > 0 || stashes > 0;
    Ok(Some(UnpushedWork {
        state: if dirty {
            WorkState::Dirty
        } else {
            WorkState::Clean
        },
        branch: local.ref_name,
        head_commit,
        has_remote,
        has_upstream: remote.as_ref().is_some_and(|r| r.has_upstream),
        ahead_of_upstream: remote.as_ref().map_or(0, |r| non_negative(r.ahead_count)),
        behind_upstream: remote.as_ref().map_or(0, |r| non_negative(r.behind_count)),
        unpushed,
        uncommitted,
        stashes,
    }))
}
