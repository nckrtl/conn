//! Pointer hover events and anchor geometry reported by Markdown paragraphs.

/// Axis-aligned rectangle in window pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// Bottom edge (`y + h`).
    #[must_use]
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    /// Horizontal center (`x + w / 2`).
    #[must_use]
    pub fn center_x(self) -> f32 {
        self.x + self.w / 2.0
    }
}

/// What the markdown paragraphs report about the pointer.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkHoverEvent {
    /// The pointer is over the text of the link `url` of paragraph `source`.
    Enter {
        source: String,
        url: String,
        anchor: Rect,
    },
    /// The pointer is on paragraph `source` outside any link, or has left it.
    Leave { source: String },
    /// A button went down on a link: the card gives way.
    Press,
}

/// The rectangle the card anchors to for a link whose text runs from `start` to `end` (window
/// positions of its first and last byte, top left of the glyph). A link on one line anchors to
/// its own extent. A link that wraps anchors to the line under the pointer, across the paragraph.
#[must_use]
pub fn link_anchor(
    start: Option<(f32, f32)>,
    end: Option<(f32, f32)>,
    line_height: f32,
    pointer: (f32, f32),
    text: Rect,
) -> Rect {
    let (Some(start), Some(end)) = (start, end) else {
        return Rect {
            x: pointer.0,
            y: pointer.1,
            w: 0.0,
            h: 0.0,
        };
    };
    if (start.1 - end.1).abs() < 1.0 {
        return Rect {
            x: start.0,
            y: start.1,
            w: (end.0 - start.0).max(0.0),
            h: line_height,
        };
    }
    let line = ((pointer.1 - start.1) / line_height).floor().max(0.0);
    let last_line = ((end.1 - start.1) / line_height).round().max(0.0);
    Rect {
        x: text.x,
        y: start.1 + line.min(last_line) * line_height,
        w: text.w,
        h: line_height,
    }
}
