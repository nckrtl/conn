//! Which annotations a thread has open. A thread shows and sends only the annotations of what it
//! has open: pages whose origin matches one of its browser tabs, project files open in its Files
//! panel (`conn-file:<path>`), and Device pins while its Device panel is open. The store stays per
//! project. The desktop and Conn Server match with these same helpers.

use crate::AnnotationThreadOpenScope;

/// The `url` of a pin on a project file starts with this, then the file's path from the project
/// root (`conn-file:docs/flows/sync.mmd`). It is compared as text, never parsed as a URL.
pub const FILE_ANNOTATION_SCHEME: &str = "conn-file:";

/// The origin of `url` as `scheme://host[:port]`: scheme and host lowercased, user info dropped,
/// and the scheme's default port left out, as a browser serializes an origin. `None` for a URL
/// without a host (`about:blank`, `file:///…`, `conn-file:…`).
#[must_use]
pub fn annotation_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let valid_scheme = scheme
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !valid_scheme {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let (inside, after) = bracketed.split_once(']')?;
        (format!("[{inside}]"), after.strip_prefix(':'))
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (host_port.to_owned(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        _ => None,
    };
    match port.filter(|port| !port.is_empty() && Some(*port) != default_port) {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// The project file a pin's `url` names, if it names one.
#[must_use]
pub fn file_annotation_path(url: &str) -> Option<&str> {
    url.strip_prefix(FILE_ANNOTATION_SCHEME)
        .filter(|path| !path.is_empty())
}

impl AnnotationThreadOpenScope {
    /// Whether an annotation with page `url`, made on a Device screen when `device`, is open
    /// here: a file pin by its exact project path, a Device pin while the Device panel is open,
    /// any other pin by its page's origin.
    #[must_use]
    pub fn covers(&self, url: Option<&str>, device: bool) -> bool {
        if device {
            return self.device == Some(true);
        }
        let Some(url) = url else {
            return false;
        };
        if url.starts_with(FILE_ANNOTATION_SCHEME) {
            return file_annotation_path(url)
                .is_some_and(|path| self.files.iter().any(|f| f == path));
        }
        annotation_origin(url).is_some_and(|origin| self.origins.contains(&origin))
    }

    /// Whether `record` (an `AnnotationRecord` as JSON) is open here.
    #[must_use]
    pub fn covers_json(&self, record: &serde_json::Value) -> bool {
        self.covers(record["url"].as_str(), record["source"] == "device")
    }

    /// Nothing is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.origins.is_empty() && self.files.is_empty() && self.device != Some(true)
    }

    /// Adds what `other` has open. `files` names files of `other`'s project, so callers merge
    /// files only from threads of the same project.
    pub fn absorb(&mut self, other: &Self, with_files: bool) {
        for origin in &other.origins {
            if !self.origins.contains(origin) {
                self.origins.push(origin.clone());
            }
        }
        if with_files {
            for file in &other.files {
                if !self.files.contains(file) {
                    self.files.push(file.clone());
                }
            }
        }
        if other.device == Some(true) {
            self.device = Some(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(origins: &[&str], files: &[&str], device: bool) -> AnnotationThreadOpenScope {
        AnnotationThreadOpenScope {
            thread_id: "t".into(),
            origins: origins.iter().map(|s| (*s).to_owned()).collect(),
            files: files.iter().map(|s| (*s).to_owned()).collect(),
            device: device.then_some(true),
        }
    }

    #[test]
    fn origin_is_scheme_host_and_port() {
        let origin = |url| annotation_origin(url);
        assert_eq!(
            origin("http://localhost:3000/settings?x=1#y").as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(
            origin("HTTPS://User:pw@Example.COM:443/a").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            origin("http://example.com:80").as_deref(),
            Some("http://example.com")
        );
        assert_eq!(
            origin("http://[::1]:8080/x").as_deref(),
            Some("http://[::1]:8080")
        );
        assert_eq!(
            origin("http://example.com:8443").as_deref(),
            Some("http://example.com:8443")
        );
        assert_eq!(origin("about:blank"), None);
        assert_eq!(origin("file:///Users/me/a.html"), None);
        assert_eq!(origin("conn-file:docs/a.mmd"), None);
        assert_eq!(origin(""), None);
    }

    #[test]
    fn a_page_pin_matches_a_tab_of_the_same_origin_only() {
        let open = scope(&["http://localhost:3000"], &[], false);
        assert!(open.covers(Some("http://localhost:3000/settings"), false));
        assert!(open.covers(Some("http://LOCALHOST:3000/"), false));
        assert!(!open.covers(Some("http://localhost:3001/settings"), false));
        assert!(!open.covers(Some("https://localhost:3000/settings"), false));
        assert!(!open.covers(Some("http://127.0.0.1:3000/"), false));
        assert!(!open.covers(None, false));
    }

    #[test]
    fn a_file_pin_matches_the_exact_open_path() {
        let open = scope(&[], &["docs/flows/sync.mmd"], false);
        assert!(open.covers(Some("conn-file:docs/flows/sync.mmd"), false));
        assert!(!open.covers(Some("conn-file:docs/flows/other.mmd"), false));
        assert!(!open.covers(Some("conn-file:flows/sync.mmd"), false));
        assert!(!open.covers(Some("conn-file:"), false));
    }

    #[test]
    fn a_device_pin_needs_the_device_panel() {
        assert!(scope(&[], &[], true).covers(None, true));
        assert!(!scope(&["http://localhost:3000"], &[], false).covers(None, true));
    }

    #[test]
    fn nothing_open_covers_nothing() {
        let open = AnnotationThreadOpenScope::default();
        assert!(open.is_empty());
        assert!(!open.covers(Some("http://localhost:3000/"), false));
        assert!(!open.covers(Some("conn-file:a.mmd"), false));
        assert!(!open.covers(None, true));
    }

    #[test]
    fn absorb_adds_origins_device_and_files_when_asked() {
        let mut mine = scope(&["http://a.test"], &["a.mmd"], false);
        mine.absorb(&scope(&["http://b.test"], &["b.mmd"], true), false);
        assert!(mine.covers(Some("http://b.test/x"), false));
        assert!(mine.covers(None, true));
        assert!(!mine.covers(Some("conn-file:b.mmd"), false));
        mine.absorb(&scope(&[], &["b.mmd"], false), true);
        assert!(mine.covers(Some("conn-file:b.mmd"), false));
    }
}
