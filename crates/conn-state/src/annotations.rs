//! Pure Rust annotation queue helpers matching Conn's `apps/web/src/annotations/annotationQueue.ts`.
//!
//! GPUI-free and `#![forbid(unsafe_code)]` so both `conn-gpui` and a future SwiftUI iOS client
//! share identical annotation states and pin captures. Annotations do not queue in threads: a
//! thread claims one (`annotations.claim`), and the record names that thread in
//! `claimedByThreadId` until it is completed or released.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use conn_contract::support::JsNumber;
use conn_contract::{
    AnnotationCapture, AnnotationRecord, AnnotationRecordSource, AnnotationRect, AnnotationStatus,
};
use serde::Deserialize;

/// The user-facing state shown on a pin and in the annotation queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationQueueState {
    Waiting,
    Working,
    Done,
    Question,
}

/// Derives the display state of one [`AnnotationRecord`].
#[must_use]
pub fn annotation_state(record: &AnnotationRecord) -> AnnotationQueueState {
    match record.status {
        AnnotationStatus::Done => AnnotationQueueState::Done,
        AnnotationStatus::InProgress => AnnotationQueueState::Working,
        AnnotationStatus::Todo => {
            if record.question == Some(true) {
                AnnotationQueueState::Question
            } else {
                AnnotationQueueState::Waiting
            }
        }
    }
}

/// Counts of annotations in each queue state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnnotationQueueCounts {
    pub waiting: usize,
    pub working: usize,
    pub done: usize,
    pub question: usize,
}

/// The `url` of a pin on a project file starts with this, then the file's path from the project
/// root (`conn-file:docs/flows/sync.mmd`). The record's project and that path name the file in
/// every checkout of the project. It is compared as text, never parsed as a URL.
pub const FILE_ANNOTATION_SCHEME: &str = "conn-file:";

/// The `url` for pins on the project file at `path` (from the project root).
#[must_use]
pub fn file_annotation_url(path: &str) -> String {
    format!("{FILE_ANNOTATION_SCHEME}{}", path.trim_start_matches('/'))
}

/// The project file a pin's `url` names, if it names one.
#[must_use]
pub fn file_annotation_path(url: &str) -> Option<&str> {
    url.strip_prefix(FILE_ANNOTATION_SCHEME)
        .filter(|path| !path.is_empty())
}

/// Counts waiting, working, done, and question annotations.
#[must_use]
pub fn count_annotations(records: &[AnnotationRecord]) -> AnnotationQueueCounts {
    let mut counts = AnnotationQueueCounts::default();
    for record in records {
        match annotation_state(record) {
            AnnotationQueueState::Waiting => counts.waiting += 1,
            AnnotationQueueState::Working => counts.working += 1,
            AnnotationQueueState::Done => counts.done += 1,
            AnnotationQueueState::Question => counts.question += 1,
        }
    }
    counts
}

/// The titles of the threads that hold claims, by thread id.
pub type ClaimerTitles = BTreeMap<String, String>;

/// Shown when the thread that holds a claim is not known here: it is deleted, on a page not
/// loaded yet, or the claim predates `claimedByThreadId`.
pub const UNKNOWN_CLAIMER: &str = "Unknown thread";

/// The titles of the threads that hold the claims in `records`, read with `title_of`. A thread
/// `title_of` does not know, or whose title is blank, is left out.
#[must_use]
pub fn claimer_titles(
    records: &[AnnotationRecord],
    title_of: impl Fn(&str) -> Option<String>,
) -> ClaimerTitles {
    let mut titles = ClaimerTitles::new();
    for record in records {
        if record.status != AnnotationStatus::InProgress {
            continue;
        }
        let Some(thread_id) = record.claimed_by_thread_id.as_deref() else {
            continue;
        };
        if titles.contains_key(thread_id) {
            continue;
        }
        if let Some(title) = title_of(thread_id).filter(|title| !title.trim().is_empty()) {
            titles.insert(thread_id.to_owned(), title.trim().to_owned());
        }
    }
    titles
}

/// Who works on `record`: the title of the thread that holds its claim, or
/// [`UNKNOWN_CLAIMER`]. `None` unless the annotation is `in_progress`.
#[must_use]
pub fn annotation_claimer(record: &AnnotationRecord, titles: &ClaimerTitles) -> Option<String> {
    if record.status != AnnotationStatus::InProgress {
        return None;
    }
    Some(
        record
            .claimed_by_thread_id
            .as_deref()
            .and_then(|thread_id| titles.get(thread_id))
            .cloned()
            .unwrap_or_else(|| UNKNOWN_CLAIMER.to_owned()),
    )
}

/// A change to an annotation's claim the user makes in the annotation popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimChange {
    /// `annotations.claim` for the thread the popover belongs to.
    Claim,
    /// `annotations.release`: back to `todo`, whoever holds the claim.
    Release,
    /// `annotations.complete`: done, whoever holds the claim.
    Complete,
}

impl ClaimChange {
    /// The control's label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Claim => "Claim",
            Self::Release => "Release",
            Self::Complete => "Complete",
        }
    }
}

/// The claim changes `record` offers: Claim while it is `todo`, Release and Complete while it is
/// `in_progress`, none once it is done.
#[must_use]
pub fn claim_changes(record: &AnnotationRecord) -> &'static [ClaimChange] {
    match record.status {
        AnnotationStatus::Todo => &[ClaimChange::Claim],
        AnnotationStatus::InProgress => &[ClaimChange::Release, ClaimChange::Complete],
        AnnotationStatus::Done => &[],
    }
}

/// Viewport-relative pin location (`0.0..=100.0` %) and surface CSS pixel dimensions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnnotationPinPoint {
    pub x_pct: f64,
    pub y_pct: f64,
    pub viewport_w: f64,
    pub viewport_h: f64,
}

/// CSS viewport rectangle reported by the injected DOM element detector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
pub struct DetectedRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Page scroll position reported by the injected DOM element detector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
pub struct DetectedPoint {
    pub x: f64,
    pub y: f64,
}

/// DOM element metadata captured by the injected Browser element detector script.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedDomElement {
    pub element: String,
    #[serde(default)]
    pub element_path: Option<String>,
    pub bounding_box: DetectedRect,
    #[serde(default)]
    pub is_fixed: bool,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub components: Vec<String>,
    #[serde(default)]
    pub controller: Option<String>,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub screen_size: Option<String>,
    #[serde(default)]
    pub scroll_position: Option<DetectedPoint>,
    #[serde(default)]
    pub breakpoint: Option<String>,
    #[serde(default)]
    pub nearby_text: Option<String>,
}

/// Builds an [`AnnotationCapture`] for a pin dropped on the Browser panel, enriching it with
/// detected DOM element metadata and optional cropped PNG screenshot when available.
#[must_use]
pub fn build_browser_annotation_capture(
    id: String,
    comment: String,
    url: String,
    point: AnnotationPinPoint,
    detected: Option<&DetectedDomElement>,
    screenshot: Option<String>,
) -> AnnotationCapture {
    let pathname = url_pathname(&url);
    let now_ms = now_epoch_ms();
    let px_x = (point.x_pct / 100.0) * point.viewport_w;
    let px_y = (point.y_pct / 100.0) * point.viewport_h;
    let bounding_box = detected.map_or(
        AnnotationRect {
            x: JsNumber(px_x),
            y: JsNumber(px_y),
            width: JsNumber(24.0),
            height: JsNumber(24.0),
        },
        |d| AnnotationRect {
            x: JsNumber(d.bounding_box.x),
            y: JsNumber(d.bounding_box.y),
            width: JsNumber(d.bounding_box.width),
            height: JsNumber(d.bounding_box.height),
        },
    );
    let element = detected
        .map(|d| d.element.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Browser viewport".to_owned());
    let components = detected.and_then(|d| {
        if d.components.is_empty() {
            None
        } else {
            Some(
                d.components
                    .iter()
                    .map(|name| conn_contract::AnnotationComponentFrame {
                        name: name.clone(),
                        file: None,
                        line: None,
                    })
                    .collect(),
            )
        }
    });
    let scroll_position = detected
        .and_then(|d| d.scroll_position)
        .map(|p| format!("{},{}", p.x.round() as i64, p.y.round() as i64));
    let screen_size = detected
        .and_then(|d| d.screen_size.clone())
        .unwrap_or_else(|| {
            format!(
                "{}x{}",
                point.viewport_w.round() as i64,
                point.viewport_h.round() as i64
            )
        });
    AnnotationCapture {
        id,
        comment,
        source: Some(AnnotationRecordSource::Browser),
        url: Some(url),
        pathname,
        element: Some(element),
        element_path: detected.and_then(|d| d.element_path.clone()),
        x: Some(JsNumber(point.x_pct)),
        y: Some(JsNumber(point.y_pct)),
        width: Some(JsNumber(point.viewport_w)),
        height: Some(JsNumber(point.viewport_h)),
        bounding_box: Some(bounding_box),
        is_fixed: Some(detected.is_some_and(|d| d.is_fixed)),
        timestamp: Some(JsNumber(now_ms as f64)),
        component: detected.and_then(|d| d.component.clone()),
        components,
        controller: detected.and_then(|d| d.controller.clone()),
        route: detected.and_then(|d| d.route.clone()),
        react: None,
        screen_size: Some(screen_size),
        scroll_position,
        breakpoint: detected.and_then(|d| d.breakpoint.clone()),
        appearance: None,
        change: None,
        metadata: None,
        screenshot,
    }
}

/// Builds an [`AnnotationCapture`] for a pin dropped on a Device panel screen.
#[must_use]
pub fn build_device_annotation_capture(
    id: String,
    comment: String,
    device_label: String,
    device_pathname: String,
    point: AnnotationPinPoint,
) -> AnnotationCapture {
    let now_ms = now_epoch_ms();
    let px_x = (point.x_pct / 100.0) * point.viewport_w;
    let px_y = (point.y_pct / 100.0) * point.viewport_h;
    AnnotationCapture {
        id,
        comment,
        source: Some(AnnotationRecordSource::Device),
        url: None,
        pathname: Some(device_pathname),
        element: Some(device_label),
        element_path: None,
        x: Some(JsNumber(point.x_pct)),
        y: Some(JsNumber(point.y_pct)),
        width: Some(JsNumber(point.viewport_w)),
        height: Some(JsNumber(point.viewport_h)),
        bounding_box: Some(AnnotationRect {
            x: JsNumber(px_x),
            y: JsNumber(px_y),
            width: JsNumber(24.0),
            height: JsNumber(24.0),
        }),
        is_fixed: Some(false),
        timestamp: Some(JsNumber(now_ms as f64)),
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: Some(format!(
            "{}x{}",
            point.viewport_w.round() as i64,
            point.viewport_h.round() as i64
        )),
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: None,
        screenshot: None,
    }
}

fn url_pathname(url: &str) -> Option<String> {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path_and_more = without_scheme.find('/').map(|idx| &without_scheme[idx..])?;
    let path = path_and_more.split(['?', '#']).next().unwrap_or("").trim();
    (!path.is_empty()).then(|| path.to_owned())
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(
        id: &str,
        number: i64,
        status: AnnotationStatus,
        question: Option<bool>,
    ) -> AnnotationRecord {
        AnnotationRecord {
            id: id.to_owned(),
            comment: format!("Fix #{number}"),
            source: Some(AnnotationRecordSource::Browser),
            url: Some("http://localhost:3000/settings".to_owned()),
            pathname: Some("/settings".to_owned()),
            element: Some("button".to_owned()),
            element_path: None,
            x: Some(JsNumber(50.0)),
            y: Some(JsNumber(25.0)),
            width: Some(JsNumber(1200.0)),
            height: Some(JsNumber(800.0)),
            bounding_box: None,
            is_fixed: None,
            timestamp: None,
            component: None,
            components: None,
            controller: None,
            route: None,
            react: None,
            screen_size: None,
            scroll_position: None,
            breakpoint: None,
            appearance: None,
            change: None,
            metadata: None,
            screenshot: None,
            project_id: "proj-1".to_owned(),
            number: JsNumber(number as f64),
            revision: JsNumber(1.0),
            status,
            summary: None,
            question,
            has_screenshot: false,
            created_at: "2026-11-21T18:00:00Z".to_owned(),
            claimed_at: None,
            completed_at: None,
            queued_thread_id: None,
            claimed_by_thread_id: None,
        }
    }

    #[test]
    fn classifies_and_counts_annotation_states() {
        let records = vec![
            sample_record("a1", 1, AnnotationStatus::Todo, None),
            sample_record("a2", 2, AnnotationStatus::Todo, Some(true)),
            sample_record("a3", 3, AnnotationStatus::InProgress, None),
            sample_record("a4", 4, AnnotationStatus::Done, None),
        ];
        assert_eq!(annotation_state(&records[0]), AnnotationQueueState::Waiting);
        assert_eq!(
            annotation_state(&records[1]),
            AnnotationQueueState::Question
        );
        assert_eq!(annotation_state(&records[2]), AnnotationQueueState::Working);
        assert_eq!(annotation_state(&records[3]), AnnotationQueueState::Done);

        let counts = count_annotations(&records);
        assert_eq!(
            counts,
            AnnotationQueueCounts {
                waiting: 1,
                working: 1,
                done: 1,
                question: 1,
            }
        );
    }

    fn claimed(id: &str, status: AnnotationStatus, thread: Option<&str>) -> AnnotationRecord {
        let mut record = sample_record(id, 1, status, None);
        record.claimed_by_thread_id = thread.map(str::to_owned);
        record
    }

    #[test]
    fn claimer_titles_read_only_the_threads_that_hold_claims() {
        let records = vec![
            claimed("a1", AnnotationStatus::InProgress, Some("t-1")),
            claimed("a2", AnnotationStatus::InProgress, Some("t-1")),
            claimed("a3", AnnotationStatus::InProgress, Some("t-gone")),
            claimed("a4", AnnotationStatus::InProgress, Some("t-blank")),
            // A done or todo record names no holder that counts.
            claimed("a5", AnnotationStatus::Done, Some("t-2")),
            claimed("a6", AnnotationStatus::Todo, None),
            claimed("a7", AnnotationStatus::InProgress, None),
        ];
        let asked = std::cell::RefCell::new(Vec::new());
        let titles = claimer_titles(&records, |thread_id| {
            asked.borrow_mut().push(thread_id.to_owned());
            match thread_id {
                "t-1" => Some(" Fix the header ".to_owned()),
                "t-blank" => Some("  ".to_owned()),
                _ => None,
            }
        });
        assert_eq!(
            titles,
            ClaimerTitles::from([("t-1".to_owned(), "Fix the header".to_owned())])
        );
        // Each holder is looked up once; done and unclaimed records are not looked up.
        assert_eq!(*asked.borrow(), ["t-1", "t-gone", "t-blank"]);
    }

    #[test]
    fn the_claimer_is_the_holding_threads_title_or_unknown() {
        let titles = ClaimerTitles::from([("t-1".to_owned(), "Fix the header".to_owned())]);
        let claimer = |record: AnnotationRecord| annotation_claimer(&record, &titles);
        assert_eq!(
            claimer(claimed("a", AnnotationStatus::InProgress, Some("t-1"))).as_deref(),
            Some("Fix the header")
        );
        // A deleted or unloaded thread, and a claim from before claimedByThreadId.
        assert_eq!(
            claimer(claimed("a", AnnotationStatus::InProgress, Some("t-gone"))).as_deref(),
            Some(UNKNOWN_CLAIMER)
        );
        assert_eq!(
            claimer(claimed("a", AnnotationStatus::InProgress, None)).as_deref(),
            Some(UNKNOWN_CLAIMER)
        );
        // Only work in progress has a claimer.
        assert_eq!(
            claimer(claimed("a", AnnotationStatus::Todo, Some("t-1"))),
            None
        );
        assert_eq!(
            claimer(claimed("a", AnnotationStatus::Done, Some("t-1"))),
            None
        );
    }

    #[test]
    fn claim_changes_follow_the_status() {
        assert_eq!(
            claim_changes(&claimed("a", AnnotationStatus::Todo, None)),
            [ClaimChange::Claim]
        );
        let mut question = claimed("a", AnnotationStatus::Todo, None);
        question.question = Some(true);
        assert_eq!(claim_changes(&question), [ClaimChange::Claim]);
        assert_eq!(
            claim_changes(&claimed("a", AnnotationStatus::InProgress, Some("t"))),
            [ClaimChange::Release, ClaimChange::Complete]
        );
        assert!(claim_changes(&claimed("a", AnnotationStatus::Done, None)).is_empty());
    }

    #[test]
    fn browser_capture_uses_detected_dom_element_and_screenshot() {
        let detected = DetectedDomElement {
            element: "link \"Debian Linux 13.8\"".to_owned(),
            element_path: Some(".headline > a".to_owned()),
            bounding_box: DetectedRect {
                x: 40.0,
                y: 220.0,
                width: 310.0,
                height: 28.0,
            },
            is_fixed: false,
            component: Some("NewsRow.tsx:42".to_owned()),
            components: vec!["NewsRow".to_owned(), "NewsList".to_owned()],
            controller: None,
            route: None,
            screen_size: Some("720x820".to_owned()),
            scroll_position: Some(DetectedPoint { x: 0.0, y: 120.0 }),
            breakpoint: Some("md".to_owned()),
            nearby_text: None,
        };
        let capture = build_browser_annotation_capture(
            "ann-1".to_owned(),
            "Tighten spacing".to_owned(),
            "https://tweakers.net/nieuws".to_owned(),
            AnnotationPinPoint {
                x_pct: 25.0,
                y_pct: 30.0,
                viewport_w: 720.0,
                viewport_h: 820.0,
            },
            Some(&detected),
            Some("data:image/png;base64,AAAA".to_owned()),
        );
        assert_eq!(
            capture.element.as_deref(),
            Some("link \"Debian Linux 13.8\"")
        );
        assert_eq!(capture.element_path.as_deref(), Some(".headline > a"));
        assert_eq!(capture.pathname.as_deref(), Some("/nieuws"));
        assert_eq!(capture.component.as_deref(), Some("NewsRow.tsx:42"));
        assert_eq!(capture.components.as_ref().map(Vec::len), Some(2));
        assert_eq!(capture.scroll_position.as_deref(), Some("0,120"));
        assert_eq!(capture.breakpoint.as_deref(), Some("md"));
        assert_eq!(
            capture.screenshot.as_deref(),
            Some("data:image/png;base64,AAAA")
        );
        let bbox = capture.bounding_box.expect("bounding box present");
        assert_eq!(bbox.width.0, 310.0);
        assert_eq!(bbox.height.0, 28.0);
    }
}
