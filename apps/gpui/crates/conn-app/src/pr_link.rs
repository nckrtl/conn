//! Pure pull-request link parsing, visibility filtering, and relative timestamp helpers shared
//! across chat link menus, link preview cards, app events, and the Linked items panel.

use conn_contract::{ThreadPullRequestLink, ThreadPullRequestLinkSource};
use conn_desktop::orbit::insights::parse_date_ms;

/// Parsed pull request reference ready for `thread.pull-request.link`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedPullRequestRef {
    pub(crate) host: String,
    pub(crate) repository: String,
    pub(crate) number: i64,
    pub(crate) url: String,
}

/// Filters out `stack-dismissed` tombstones (`visibleThreadPullRequests`).
#[must_use]
pub(crate) fn visible_thread_pull_requests(
    links: &[ThreadPullRequestLink],
) -> Vec<ThreadPullRequestLink> {
    links
        .iter()
        .filter(|link| link.source != ThreadPullRequestLinkSource::StackDismissed)
        .cloned()
        .collect()
}

/// Formats an ISO-8601 timestamp relative to `now_ms` matching Conn's `RelativeTime`
/// (`timestampFormat.ts`: `just now`, `{m}m ago`, `{h}h ago`, `{d}d ago`).
#[must_use]
pub(crate) fn format_relative_time(iso: &str, now_ms: i64) -> Option<String> {
    let at_ms = parse_date_ms(iso)?;
    let elapsed_ms = (now_ms - at_ms).max(0);
    let seconds = elapsed_ms / 1_000;
    if seconds < 60 {
        return Some("just now".to_owned());
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return Some(format!("{minutes}m ago"));
    }
    let hours = minutes / 60;
    if hours < 24 {
        return Some(format!("{hours}h ago"));
    }
    Some(format!("{}d ago", hours / 24))
}

/// Current Unix wall-clock time in milliseconds.
#[must_use]
pub(crate) fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Parses a pull request URL across GitHub/GHE/Forgejo/Gitea, GitLab, Bitbucket, and Azure DevOps.
#[must_use]
pub(crate) fn parse_change_request_url(raw: &str) -> Option<ParsedPullRequestRef> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str()?.to_ascii_lowercase()),
        None => parsed.host_str()?.to_ascii_lowercase(),
    };
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();

    // GitLab: /<group...>/<repo>/-/merge_requests/<n>
    if let Some(pos) = segments
        .windows(2)
        .position(|w| w == ["-", "merge_requests"])
        && pos >= 2
        && let Some(number) = segments
            .get(pos + 2)
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|&n| n > 0)
    {
        let repository = segments[..pos].join("/");
        let canonical = format!(
            "{}://{}/{}/-/merge_requests/{number}",
            parsed.scheme(),
            host,
            repository
        );
        return Some(ParsedPullRequestRef {
            host,
            repository,
            number,
            url: canonical,
        });
    }

    // Azure DevOps: /<org>/<project>/_git/<repo>/pullrequest/<n>
    if let Some(pos) = segments.iter().position(|&s| s == "pullrequest")
        && pos >= 4
        && segments.get(pos - 2) == Some(&"_git")
        && let Some(number) = segments
            .get(pos + 1)
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|&n| n > 0)
    {
        let repository = segments[..pos].join("/");
        let canonical = format!(
            "{}://{}/{}/pullrequest/{number}",
            parsed.scheme(),
            host,
            repository
        );
        return Some(ParsedPullRequestRef {
            host,
            repository,
            number,
            url: canonical,
        });
    }

    // GitHub / Forgejo / Gitea: /<owner>/<repo>/pull/<n> or /pulls/<n>
    // Bitbucket: /<workspace>/<repo>/pull-requests/<n>
    for marker in ["pull", "pulls", "pull-requests"] {
        if let Some(pos) = segments.iter().position(|&s| s == marker)
            && pos >= 2
            && let Some(number) = segments
                .get(pos + 1)
                .and_then(|n| n.parse::<i64>().ok())
                .filter(|&n| n > 0)
        {
            let repository = segments[..pos].join("/");
            let canonical = format!(
                "{}://{}/{}/{marker}/{number}",
                parsed.scheme(),
                host,
                repository
            );
            return Some(ParsedPullRequestRef {
                host,
                repository,
                number,
                url: canonical,
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_forge_urls_and_rejects_non_http() {
        assert_eq!(
            parse_change_request_url("https://github.com/nckrtl/conn/pull/123/files"),
            Some(ParsedPullRequestRef {
                host: "github.com".to_owned(),
                repository: "nckrtl/conn".to_owned(),
                number: 123,
                url: "https://github.com/nckrtl/conn/pull/123".to_owned(),
            })
        );
        assert_eq!(
            parse_change_request_url("https://gitlab.com/org/sub/repo/-/merge_requests/77"),
            Some(ParsedPullRequestRef {
                host: "gitlab.com".to_owned(),
                repository: "org/sub/repo".to_owned(),
                number: 77,
                url: "https://gitlab.com/org/sub/repo/-/merge_requests/77".to_owned(),
            })
        );
        assert_eq!(
            parse_change_request_url("https://dev.azure.com/org/proj/_git/repo/pullrequest/9"),
            Some(ParsedPullRequestRef {
                host: "dev.azure.com".to_owned(),
                repository: "org/proj/_git/repo".to_owned(),
                number: 9,
                url: "https://dev.azure.com/org/proj/_git/repo/pullrequest/9".to_owned(),
            })
        );
        assert_eq!(
            parse_change_request_url("https://bitbucket.org/ws/repo/pull-requests/12"),
            Some(ParsedPullRequestRef {
                host: "bitbucket.org".to_owned(),
                repository: "ws/repo".to_owned(),
                number: 12,
                url: "https://bitbucket.org/ws/repo/pull-requests/12".to_owned(),
            })
        );
        assert!(parse_change_request_url("javascript:alert(1)").is_none());
        assert!(parse_change_request_url("https://github.com/nckrtl/conn/pull/0").is_none());
    }

    #[test]
    fn formats_relative_times_across_units() {
        let now = parse_date_ms("2026-11-21T12:00:00Z").unwrap_or(0);
        assert_eq!(
            format_relative_time("2026-11-21T11:59:30Z", now).as_deref(),
            Some("just now")
        );
        assert_eq!(
            format_relative_time("2026-11-21T11:55:00Z", now).as_deref(),
            Some("5m ago")
        );
        assert_eq!(
            format_relative_time("2026-11-21T09:00:00Z", now).as_deref(),
            Some("3h ago")
        );
        assert_eq!(
            format_relative_time("2026-11-19T12:00:00Z", now).as_deref(),
            Some("2d ago")
        );
    }

    #[test]
    fn visible_thread_pull_requests_filters_out_stack_dismissed_tombstones() {
        let make_pr = |number: i64, source: ThreadPullRequestLinkSource| ThreadPullRequestLink {
            host: "github.com".to_owned(),
            repository: "nckrtl/conn".to_owned(),
            number,
            url: format!("https://github.com/nckrtl/conn/pull/{number}"),
            repository_web_url: None,
            source,
            linked_at: "2026-12-09T12:00:00Z".to_owned(),
            snapshot: None,
            stack: None,
            watch: None,
            ended_watch: None,
        };
        let prs = vec![
            make_pr(10, ThreadPullRequestLinkSource::Manual),
            make_pr(20, ThreadPullRequestLinkSource::StackDismissed),
            make_pr(30, ThreadPullRequestLinkSource::Agent),
            make_pr(40, ThreadPullRequestLinkSource::Stack),
        ];
        let visible = visible_thread_pull_requests(&prs);
        let numbers: Vec<i64> = visible.iter().map(|p| p.number).collect();
        assert_eq!(numbers, vec![10, 30, 40]);
    }
}
