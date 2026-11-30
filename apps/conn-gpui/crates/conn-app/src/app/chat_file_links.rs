//! A click on a file link in the chat. Inline code such as `src/app.rs` links whenever it looks
//! like a file, because laying out text must never ask a server whether a file exists. The click
//! asks the thread's server where the file is before the Files panel opens: the thread's folder,
//! then its project's root (`filesystem.getMetadata`), then a search of the thread's folder by
//! file name (`projects.searchEntries`). A file found nowhere gets a short note in the composer's
//! banner, so the panel never opens on a file it cannot show.

use conn_contract::rpc::filesystem::get_metadata;
use conn_contract::rpc::projects::search_entries;
use conn_contract::source::SourceLocation;
use conn_contract::{
    FilesystemGetMetadataInput, FilesystemGetMetadataResult, ProjectEntry, ProjectEntryKind,
    ProjectSearchEntriesInput,
};
use gpui_kit::Context;

use super::ConnApp;

/// What the server's answer means for a click.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileCheck {
    /// The file is at the path the link names, or the server could not tell (no connection, no
    /// read scope): the Files panel opens as it did before the check.
    Open,
    /// The file is at this other host path (the project's root).
    OpenAt(String),
    /// The server says nothing is at any of the paths.
    Missing,
}

impl ConnApp {
    /// Opens a chat file link in the Files panel once the thread's server finds the file.
    pub(crate) fn open_chat_file(&mut self, location: SourceLocation, cx: &mut Context<'_, Self>) {
        let root = self.chat.read(cx).workspace_root().map(str::to_owned);
        let project_root = self.selected_project_root();
        let paths = host_paths(&location.path, root.as_deref(), project_root.as_deref());
        let Some(connection) = self.context_connection().filter(|_| !paths.is_empty()) else {
            self.show_source_location(&location, cx);
            return;
        };
        // Only a workspace-relative link is searched for; an absolute path names one file.
        let search = root.filter(|_| conn_contract::source::workspace_relative(&location.path));
        let thread_id = self.layout.selected_thread_id.clone();
        cx.spawn(async move |this, cx| {
            let reply = connection
                .call::<get_metadata::Payload, get_metadata::Success>(
                    "filesystem.getMetadata",
                    &FilesystemGetMetadataInput {
                        paths: paths.clone(),
                    },
                )
                .await;
            let mut check = file_check(reply.as_ref().ok(), &paths);
            let mut found = location.clone();
            if check == FileCheck::Missing
                && let Some(cwd) = search
            {
                let reply = connection
                    .call::<search_entries::Payload, search_entries::Success>(
                        "projects.searchEntries",
                        &ProjectSearchEntriesInput {
                            cwd,
                            query: file_name(&location.path).to_owned(),
                            limit: 200,
                            kind: Some(ProjectEntryKind::File),
                            image_only: None,
                        },
                    )
                    .await;
                if let Some(path) = reply
                    .ok()
                    .and_then(|result| best_match(&location.path, &result.entries))
                {
                    found.path = path;
                    check = FileCheck::Open;
                }
            }
            let _ = this.update(cx, |app, cx| {
                // The user moved to another thread while the server answered.
                if app.layout.selected_thread_id != thread_id {
                    return;
                }
                match check {
                    FileCheck::Open => app.show_source_location(&found, cx),
                    FileCheck::OpenAt(path) => {
                        found.path = path;
                        app.show_source_location(&found, cx);
                    }
                    FileCheck::Missing => {
                        let note = not_found_note(&location.path);
                        app.chat
                            .update(cx, |chat, cx| chat.set_error(Some(note), cx));
                    }
                }
            });
        })
        .detach();
    }

    /// The workspace root of the selected thread's project, which differs from the thread's own
    /// folder when the thread works in a worktree.
    fn selected_project_root(&self) -> Option<String> {
        let thread = self
            .shell
            .find_thread(self.layout.selected_thread_id.as_deref()?)?;
        Some(
            self.shell
                .project(&thread.project_id)?
                .workspace_root
                .clone(),
        )
    }
}

/// The paths `filesystem.getMetadata` checks for a link: an absolute or `~/` path as written; a
/// workspace-relative path under the thread's folder, then under the project's root when that is
/// another folder. Empty when there is nothing to check: a folder (it opens in the Files tree) or
/// a relative path with no workspace.
fn host_paths(path: &str, workspace_root: Option<&str>, project_root: Option<&str>) -> Vec<String> {
    if path.is_empty() || path.ends_with('/') {
        return Vec::new();
    }
    if path.starts_with('/') || path.starts_with("~/") {
        return vec![path.to_owned()];
    }
    let mut paths: Vec<String> = Vec::new();
    for root in [workspace_root, project_root].into_iter().flatten() {
        let root = root.trim_end_matches('/');
        let joined = format!("{root}/{path}");
        if !root.is_empty() && !paths.contains(&joined) {
            paths.push(joined);
        }
    }
    paths
}

/// `Open` when the first path is there, `OpenAt` when only a later one is, `Missing` only when
/// the server answered for every path and each entry is empty.
fn file_check(reply: Option<&FilesystemGetMetadataResult>, paths: &[String]) -> FileCheck {
    let Some(entries) = reply.map(|result| &result.entries) else {
        return FileCheck::Open;
    };
    if entries.len() != paths.len() {
        return FileCheck::Open;
    }
    match entries.iter().position(Option::is_some) {
        Some(0) => FileCheck::Open,
        Some(index) => paths
            .get(index)
            .map_or(FileCheck::Open, |path| FileCheck::OpenAt(path.clone())),
        None => FileCheck::Missing,
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The search result a link names: a file with the link's file name, preferring one whose path
/// ends with the link as written (`docs/routing.md` for `routing.md` or `docs/routing.md`), then
/// the shortest path.
fn best_match(written: &str, entries: &[ProjectEntry]) -> Option<String> {
    let name = file_name(written);
    let suffix = format!("/{written}");
    entries
        .iter()
        .filter(|entry| entry.kind == ProjectEntryKind::File && file_name(&entry.path) == name)
        .map(|entry| entry.path.as_str())
        .min_by_key(|path| {
            let ends_with_written = *path == written || path.ends_with(&suffix);
            (!ends_with_written, path.len(), *path)
        })
        .map(str::to_owned)
}

fn not_found_note(path: &str) -> String {
    format!("File not found: {path}")
}

#[cfg(test)]
mod tests {
    use conn_contract::{FilesystemEntryMetadata, FilesystemEntryMetadataKind};

    use super::*;

    fn present() -> Option<FilesystemEntryMetadata> {
        Some(FilesystemEntryMetadata {
            kind: FilesystemEntryMetadataKind::File,
            byte_length: Some(12),
            mime_type: None,
        })
    }

    fn file(path: &str) -> ProjectEntry {
        ProjectEntry {
            path: path.to_owned(),
            kind: ProjectEntryKind::File,
            ignored: None,
        }
    }

    #[test]
    fn host_paths_try_the_thread_folder_then_the_project_root() {
        assert_eq!(
            host_paths("src/app.rs", Some("/repo/.wt/a/"), Some("/repo")),
            ["/repo/.wt/a/src/app.rs", "/repo/src/app.rs"]
        );
        assert_eq!(
            host_paths("src/app.rs", Some("/repo"), Some("/repo/")),
            ["/repo/src/app.rs"]
        );
        assert_eq!(
            host_paths("/other/notes.md", Some("/repo"), None),
            ["/other/notes.md"]
        );
        assert_eq!(host_paths("~/notes.md", None, None), ["~/notes.md"]);
        assert!(host_paths("src/", Some("/repo"), None).is_empty());
        assert!(host_paths("src/app.rs", None, None).is_empty());
        assert!(host_paths("src/app.rs", Some(""), None).is_empty());
    }

    #[test]
    fn the_check_opens_the_first_path_that_is_there() {
        let paths = ["/wt/a.md".to_owned(), "/repo/a.md".to_owned()];
        let reply = |entries| Some(FilesystemGetMetadataResult { entries });
        assert_eq!(
            file_check(reply(vec![present(), present()]).as_ref(), &paths),
            FileCheck::Open
        );
        assert_eq!(
            file_check(reply(vec![None, present()]).as_ref(), &paths),
            FileCheck::OpenAt("/repo/a.md".to_owned())
        );
        assert_eq!(
            file_check(reply(vec![None, None]).as_ref(), &paths),
            FileCheck::Missing
        );
        // No connection, no read scope, an error or a short answer: open as before the check.
        assert_eq!(file_check(None, &paths), FileCheck::Open);
        assert_eq!(
            file_check(reply(vec![None]).as_ref(), &paths),
            FileCheck::Open
        );
        assert_eq!(not_found_note("routing.md"), "File not found: routing.md");
    }

    #[test]
    fn a_search_prefers_the_written_path_then_the_shortest() {
        let entries = [
            file("vendor/x/docs/routing.md"),
            file("routing.md.bak"),
            file("a/routing.md"),
            file("docs/routing.md"),
            ProjectEntry {
                path: "routing.md".to_owned(),
                kind: ProjectEntryKind::Directory,
                ignored: None,
            },
        ];
        assert_eq!(
            best_match("docs/routing.md", &entries).as_deref(),
            Some("docs/routing.md")
        );
        assert_eq!(
            best_match("x/docs/routing.md", &entries).as_deref(),
            Some("vendor/x/docs/routing.md")
        );
        assert_eq!(
            best_match("routing.md", &entries).as_deref(),
            Some("a/routing.md")
        );
        assert_eq!(best_match("missing.md", &entries), None);
    }
}
