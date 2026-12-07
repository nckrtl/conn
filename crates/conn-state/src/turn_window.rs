//! Which of a thread's turns a feed draws. A thread opens on its newest few turns; scrolling up
//! draws a few more, first from rows already in memory, then from rows the caller fetches (the
//! device, then the server). A turn is a user prompt and everything up to the next one.
//!
//! Once the thread is current, or once the reader went up, the window starts at a prompt and
//! keeps that prompt as its first row, so prompts arriving at the end never push the top out of
//! view while the reader is there. Until then it is the newest few turns: a stale device copy
//! that catches up opens on the newest turns, not on turns the catch-up pushed down.

use crate::TimelineEntry;

/// Turns drawn on open, and drawn more each time the reader nears the top.
pub const TURN_PAGE: usize = 5;

/// What [`TurnWindow::earlier`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Earlier {
    /// Rows in memory came into the window: draw again.
    Revealed,
    /// Less than a page was held back in memory, so all of it is drawn now, and older rows
    /// exist: fetch a page. The window takes the rest of the step from it once it is in the
    /// entries.
    Fetch,
    /// Nothing older exists.
    Exhausted,
}

/// What [`TurnWindow::seek`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    /// The entry is in the window now.
    Shown,
    /// The entry is not in memory and older rows exist: fetch a page and seek again.
    Fetch,
    /// The entry is not in memory and nothing older exists.
    Missing,
}

/// The drawn part of one open thread's entries: from its first prompt to the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnWindow {
    page: usize,
    /// The id of the window's first prompt, once the thread has one.
    first: Option<String>,
    /// How many turns the window holds, for when `first` is no longer among the entries (a
    /// fresh snapshot replaced them): the window then holds as many of the newest turns.
    turns: usize,
    /// Turns to take from the next older rows that arrive, asked for by [`Self::earlier`].
    pending: usize,
    /// The reader went up ([`Self::earlier`]) or to a prompt ([`Self::seek`]): the window
    /// keeps its first prompt even before the thread is current.
    engaged: bool,
}

impl Default for TurnWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnWindow {
    /// A window of the newest [`TURN_PAGE`] turns.
    #[must_use]
    pub fn new() -> Self {
        Self::with_page(TURN_PAGE)
    }

    /// A window of the newest `page` turns that grows by `page` turns.
    #[must_use]
    pub fn with_page(page: usize) -> Self {
        let page = page.max(1);
        Self {
            page,
            first: None,
            turns: page,
            pending: 0,
            engaged: false,
        }
    }

    /// The index of the first drawn entry.
    #[must_use]
    pub fn start(&self, entries: &[TimelineEntry]) -> usize {
        if let Some(index) = self
            .first
            .as_deref()
            .and_then(|first| entries.iter().position(|entry| entry.id() == first))
        {
            return index;
        }
        let prompts = prompt_indices(entries);
        if prompts.len() <= self.turns {
            0
        } else {
            prompts[prompts.len() - self.turns]
        }
    }

    /// Whether the current step still waits for turns from older rows: a page came in with no
    /// prompt in it (one long turn fills a page), so the caller fetches the next one.
    #[must_use]
    pub fn wants_older(&self) -> bool {
        self.pending > 0
    }

    /// Whether rows in memory are held back above the window.
    #[must_use]
    pub fn holds_back(&self, entries: &[TimelineEntry]) -> bool {
        self.start(entries) > 0
    }

    /// Fixes the window to the current entries before they are drawn: it keeps its first prompt,
    /// takes the turns asked for from older rows that arrived, and finds its place again in a
    /// fresh set of entries. `synchronized` is whether the entries are current (the stream
    /// caught up); before that the window pins its first prompt only once the reader went up.
    pub fn settle(&mut self, entries: &[TimelineEntry], synchronized: bool) {
        let prompts = prompt_indices(entries);
        let mut start = self.start(entries);
        // Prompts above the window.
        let above = prompts.partition_point(|&index| index < start);
        if self.pending > 0 && above > 0 {
            // A page may bring fewer turns than the step asked for (a long turn fills it):
            // the rest stay due, and the caller fetches on.
            let take = self.pending.min(above);
            start = prompts[above - take];
            self.pending -= take;
        }
        let shown = prompts.len() - prompts.partition_point(|&index| index < start);
        // A whole thread shorter than a page stays unpinned, so the newest page still fills it
        // when a fuller snapshot replaces the rows; so does a stale copy, whose catch-up adds
        // turns at the end.
        if (synchronized || self.engaged)
            && (start > 0 || shown >= self.page)
            && let Some(entry) = entries.get(start)
        {
            self.first = Some(entry.id().to_owned());
        }
        self.turns = shown.max(self.page);
    }

    /// The reader neared the top: draw the next turns in memory, or say to fetch older rows.
    /// `more_history` is whether older rows exist outside memory (the device or the server).
    pub fn earlier(&mut self, entries: &[TimelineEntry], more_history: bool) -> Earlier {
        let prompts = prompt_indices(entries);
        let start = self.start(entries);
        self.engaged = true;
        let above = prompts.partition_point(|&index| index < start);
        if above >= self.page {
            let first = prompts[above - self.page];
            self.first = Some(entries[first].id().to_owned());
            self.turns = prompts.len() - prompts.partition_point(|&index| index < first);
            return Earlier::Revealed;
        }
        // Less than a page is held back: draw it all, and the rest of the page from older rows.
        let revealed = start > 0;
        if revealed {
            self.first = Some(entries[0].id().to_owned());
            self.turns = prompts.len().max(self.page);
        }
        if more_history {
            // Asked again while the step waits for its page: the step stays as it was.
            if revealed || self.pending == 0 {
                self.pending = self.page - above;
            }
            Earlier::Fetch
        } else if revealed {
            Earlier::Revealed
        } else {
            Earlier::Exhausted
        }
    }

    /// Grows the window to the turn of entry `id` (a prompt from the outline), or says to fetch
    /// older rows to find it.
    pub fn seek(&mut self, entries: &[TimelineEntry], id: &str, more_history: bool) -> Seek {
        self.engaged = true;
        let Some(index) = entries.iter().position(|entry| entry.id() == id) else {
            return if more_history {
                Seek::Fetch
            } else {
                Seek::Missing
            };
        };
        if index < self.start(entries) {
            // The turn's prompt, or the entry itself when no prompt is above it.
            let prompts = prompt_indices(entries);
            let turn = prompts
                .iter()
                .rev()
                .find(|&&prompt| prompt <= index)
                .copied()
                .unwrap_or(index);
            self.first = Some(entries[turn].id().to_owned());
            self.turns = prompts.len() - prompts.partition_point(|&prompt| prompt < turn);
        }
        self.pending = 0;
        Seek::Shown
    }
}

/// Where each prompt starts its turn.
fn prompt_indices(entries: &[TimelineEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches!(entry, TimelineEntry::User { .. }).then_some(index))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str) -> TimelineEntry {
        TimelineEntry::User {
            id: id.to_owned(),
            text: String::new(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: None,
        }
    }

    fn notice(id: &str) -> TimelineEntry {
        TimelineEntry::Notice {
            id: id.to_owned(),
            text: String::new(),
            level: crate::NoticeLevel::Info,
        }
    }

    /// Turns `from..to`, each a prompt `u<n>` and two rows `a<n>`, `b<n>`.
    fn turns(from: usize, to: usize) -> Vec<TimelineEntry> {
        (from..to)
            .flat_map(|n| {
                [
                    user(&format!("u{n}")),
                    notice(&format!("a{n}")),
                    notice(&format!("b{n}")),
                ]
            })
            .collect()
    }

    fn first_id(window: &TurnWindow, entries: &[TimelineEntry]) -> String {
        entries[window.start(entries)].id().to_owned()
    }

    #[test]
    fn opens_on_the_newest_five_turns() {
        let entries = turns(0, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u195");
        assert_eq!(entries.len() - window.start(&entries), 15);
        assert!(window.holds_back(&entries));
    }

    #[test]
    fn a_short_thread_shows_whole() {
        let entries = turns(0, 3);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.start(&entries), 0);
        assert!(!window.holds_back(&entries));
    }

    #[test]
    fn scrolling_up_draws_five_more_from_memory() {
        let entries = turns(0, 12);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u2");
        // Two turns are left: both come in, and the other three of the step are fetched.
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        window.settle(&entries, true);
        assert_eq!(window.start(&entries), 0);
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        assert_eq!(window.earlier(&entries, false), Earlier::Exhausted);
    }

    #[test]
    fn the_last_turns_in_memory_come_in_when_nothing_older_exists() {
        let entries = turns(0, 7);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u2");
        assert_eq!(window.earlier(&entries, false), Earlier::Revealed);
        window.settle(&entries, true);
        assert_eq!(window.start(&entries), 0);
    }

    #[test]
    fn a_step_short_of_five_takes_the_rest_from_the_fetched_page() {
        let mut entries = turns(188, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u190");
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        window.settle(&entries, true);
        assert_eq!(
            first_id(&window, &entries),
            "u188",
            "the two held back come in at once"
        );
        entries.splice(0..0, turns(176, 188));
        window.settle(&entries, true);
        assert_eq!(
            first_id(&window, &entries),
            "u185",
            "and three of the page: five in all"
        );
    }

    #[test]
    fn a_fetched_page_comes_in_five_turns_at_a_time() {
        // The device held 5 turns; all are drawn.
        let mut entries = turns(195, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        // The device's next page: 5 turns, all drawn.
        entries.splice(0..0, turns(190, 195));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u190");
        // The device ran out; the server's page has 12 turns: 5 drawn, 7 held back.
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        entries.splice(0..0, turns(178, 190));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u185");
        assert!(window.holds_back(&entries));
        // The rest of that page comes from memory, without a fetch.
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u180");
        // Two are left: they come in and the next page gives three.
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        entries.splice(0..0, turns(166, 178));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u175");
    }

    #[test]
    fn asking_again_while_the_page_is_on_its_way_keeps_the_step() {
        let mut entries = turns(188, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, true);
        // Two come in now and three are due from the page.
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        window.settle(&entries, true);
        // The reader is still near the top and asks again before the page lands.
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        window.settle(&entries, true);
        entries.splice(0..0, turns(176, 188));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u185");
    }

    #[test]
    fn a_page_short_of_the_step_leaves_the_rest_due() {
        let mut entries = turns(195, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        // A page of rows with no prompt (one long turn): nothing new, all five still due.
        entries.splice(0..0, [notice("long-1"), notice("long-2")]);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u195");
        assert!(window.wants_older());
        // Its prompt and one more turn: two drawn, three still due.
        entries.splice(0..0, turns(193, 195));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u193");
        assert!(window.wants_older());
        entries.splice(0..0, turns(185, 193));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u190");
        assert!(!window.wants_older());
    }

    #[test]
    fn a_failed_fetch_asks_again_for_one_page() {
        let mut entries = turns(195, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Fetch);
        entries.splice(0..0, turns(180, 195));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u190");
    }

    #[test]
    fn new_turns_at_the_end_keep_the_first_turn() {
        let mut entries = turns(0, 20);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u15");
        entries.extend(turns(20, 23));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u15");
    }

    #[test]
    fn a_stale_copy_that_catches_up_opens_on_the_newest_five() {
        // The device's copy: 8 turns, drawn before the stream caught up.
        let mut entries = turns(0, 8);
        let mut window = TurnWindow::new();
        window.settle(&entries, false);
        assert_eq!(first_id(&window, &entries), "u3");
        // The catch-up adds ten prompts made elsewhere, then the stream is current.
        entries.extend(turns(8, 18));
        window.settle(&entries, false);
        assert_eq!(first_id(&window, &entries), "u13");
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u13");
        // Current now: new prompts keep the first one.
        entries.extend(turns(18, 20));
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u13");
    }

    #[test]
    fn going_up_before_the_catch_up_keeps_the_readers_turns() {
        let mut entries = turns(0, 12);
        let mut window = TurnWindow::new();
        window.settle(&entries, false);
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, false);
        assert_eq!(first_id(&window, &entries), "u2");
        entries.extend(turns(12, 20));
        window.settle(&entries, false);
        assert_eq!(
            first_id(&window, &entries),
            "u2",
            "the reader's place stays"
        );
    }

    #[test]
    fn a_fresh_snapshot_keeps_as_many_newest_turns() {
        let mut window = TurnWindow::new();
        let entries = turns(0, 30);
        window.settle(&entries, true);
        assert_eq!(window.earlier(&entries, true), Earlier::Revealed);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u20");
        // A reconnect's snapshot no longer holds u20: the newest ten turns again.
        let fresh = turns(25, 40);
        window.settle(&fresh, true);
        assert_eq!(first_id(&window, &fresh), "u30");
    }

    #[test]
    fn seeking_a_prompt_in_memory_grows_the_window_to_it() {
        let entries = turns(0, 50);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.seek(&entries, "u12", true), Seek::Shown);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u12");
        // A row inside a turn draws from its prompt.
        assert_eq!(window.seek(&entries, "b7", true), Seek::Shown);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u7");
        // A prompt already drawn changes nothing.
        assert_eq!(window.seek(&entries, "u40", true), Seek::Shown);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u7");
    }

    #[test]
    fn seeking_an_older_prompt_fetches_until_it_is_in_memory() {
        let mut entries = turns(195, 200);
        let mut window = TurnWindow::new();
        window.settle(&entries, true);
        assert_eq!(window.seek(&entries, "u170", true), Seek::Fetch);
        entries.splice(0..0, turns(183, 195));
        window.settle(&entries, true);
        // A seek's page is not drawn five turns at a time: it waits for the prompt.
        assert_eq!(first_id(&window, &entries), "u195");
        assert_eq!(window.seek(&entries, "u170", true), Seek::Fetch);
        entries.splice(0..0, turns(171, 183));
        assert_eq!(window.seek(&entries, "u170", true), Seek::Fetch);
        entries.splice(0..0, turns(159, 171));
        assert_eq!(window.seek(&entries, "u170", true), Seek::Shown);
        window.settle(&entries, true);
        assert_eq!(first_id(&window, &entries), "u170");
        assert!(window.holds_back(&entries));
        assert_eq!(window.seek(&entries, "gone", false), Seek::Missing);
    }
}
