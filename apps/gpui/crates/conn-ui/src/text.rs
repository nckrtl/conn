//! Single-line text for GPUI inputs and shaped runs.

use gpui_kit::{Pixels, ShapedLine, SharedString, TextRun, Window};

/// Replaces each CRLF, CR, or LF with one space. All other characters are preserved.
pub fn sanitize_single_line(text: impl Into<SharedString>) -> SharedString {
    let text = text.into();
    if !text.contains(['\r', '\n']) {
        return text;
    }
    let mut line = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                chars.next_if_eq(&'\n');
                line.push(' ');
            }
            '\n' => line.push(' '),
            _ => line.push(ch),
        }
    }
    line.into()
}

/// Replaces each CR and LF byte with one space, preserving every UTF-8 byte offset.
pub fn sanitize_single_line_preserving_bytes(text: impl Into<SharedString>) -> SharedString {
    let text = text.into();
    if text.contains(['\r', '\n']) {
        text.replace(['\r', '\n'], " ").into()
    } else {
        text
    }
}

/// Shapes one run, setting its length from the sanitized text.
#[expect(
    clippy::disallowed_methods,
    reason = "text and run length are sanitized here"
)]
pub fn shape_single_line(
    window: &Window,
    text: impl Into<SharedString>,
    size: Pixels,
    mut style: TextRun,
    force_width: Option<Pixels>,
) -> ShapedLine {
    let text = sanitize_single_line(text);
    style.len = text.len();
    window
        .text_system()
        .shape_line(text, size, &[style], force_width)
}

/// Shapes runs whose lengths partition the original text at UTF-8 character boundaries.
#[expect(
    clippy::disallowed_methods,
    reason = "sanitization preserves every run boundary"
)]
pub fn shape_single_line_with_runs(
    window: &Window,
    text: impl Into<SharedString>,
    size: Pixels,
    runs: &[TextRun],
    force_width: Option<Pixels>,
) -> ShapedLine {
    window.text_system().shape_line(
        sanitize_single_line_preserving_bytes(text),
        size,
        runs,
        force_width,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, px};

    const CONTROLS: &str = "\0\u{b}\u{c}\u{85}\u{2028}\u{2029}";

    #[gpui_kit::test]
    fn shapes_hostile_text_and_preserves_run_boundaries(cx: &mut TestAppContext) {
        cx.add_empty_window().update(|window, _| {
            for (input, collapsed, preserved) in [
                ("", "", ""),
                ("plain", "plain", "plain"),
                ("a\nb", "a b", "a b"),
                ("a\rb", "a b", "a b"),
                ("a\r\nb", "a b", "a  b"),
                ("\r\r\n\n", "   ", "    "),
                (CONTROLS, CONTROLS, CONTROLS),
                (
                    "\u{2067}שלום\u{2069}\r\n👩‍💻",
                    "\u{2067}שלום\u{2069} 👩‍💻",
                    "\u{2067}שלום\u{2069}  👩‍💻",
                ),
            ] {
                let style = window.text_style();
                let single = shape_single_line(window, input, px(14.), style.to_run(0), None);
                assert_eq!(single.text.as_ref(), collapsed, "single run for {input:?}");

                // Put a run boundary even between CR and LF and inside the joined emoji.
                let runs: Vec<_> = input
                    .chars()
                    .enumerate()
                    .map(|(index, ch)| TextRun {
                        color: if index % 2 == 0 {
                            gpui_kit::black()
                        } else {
                            gpui_kit::white()
                        },
                        ..style.to_run(ch.len_utf8())
                    })
                    .collect();
                let multi = shape_single_line_with_runs(window, input, px(14.), &runs, None);
                assert_eq!(
                    multi.text.as_ref(),
                    preserved,
                    "multiple runs for {input:?}"
                );
                assert_eq!(
                    runs.iter().map(|r| r.len).sum::<usize>(),
                    multi.text.len(),
                    "runs cover {input:?}"
                );
                let mut start = 0;
                for run in runs {
                    let end = start + run.len;
                    assert!(
                        multi.text.get(start..end).is_some(),
                        "invalid run {start}..{end} for {input:?}"
                    );
                    start = end;
                }
            }
        });
    }
}
