//! `CursorTransportFailure` (T3's `transportFailure.ts`): an assistant message that is only a
//! transport error dump fails the turn instead of reading as its answer.

const MAX_LINE_LENGTH: usize = 4096;
const SERVER_ERROR: &str = "Something went wrong communicating with the server. Please try again.";

/// `/^Error: (?:RetriableError: (?!\[internal\]).+|ConnectError: \[(?:unavailable|aborted|deadline_exceeded)\].*)$/`.
fn is_transport_error(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("Error: ") else {
        return false;
    };
    if let Some(detail) = rest.strip_prefix("RetriableError: ") {
        return !detail.is_empty() && !detail.starts_with("[internal]");
    }
    if let Some(detail) = rest.strip_prefix("ConnectError: [") {
        return ["unavailable]", "aborted]", "deadline_exceeded]"]
            .iter()
            .any(|code| detail.starts_with(code));
    }
    false
}

/// `/^\s+at\s/`.
fn is_stack_line(text: &str) -> bool {
    let rest = text.trim_start();
    rest.len() < text.len()
        && rest
            .strip_prefix("at")
            .and_then(|r| r.chars().next())
            .is_some_and(char::is_whitespace)
}

#[derive(Clone, Debug, Default)]
struct State {
    disqualified: bool,
    failure: Option<String>,
}

fn consume(state: &mut State, line: &str) {
    if state.disqualified {
        return;
    }
    let text = line.trim_end();
    if is_transport_error(text) || text == SERVER_ERROR {
        state.failure = Some(text.to_owned());
    } else if !text.trim().is_empty() && !(state.failure.is_some() && is_stack_line(text)) {
        // Classify only whole-item dumps; explanations may quote the same diagnostic.
        state.disqualified = true;
        state.failure = None;
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TransportFailure {
    state: State,
    line: String,
}

impl TransportFailure {
    pub(crate) fn push(&mut self, text: &str) {
        for (index, part) in text.split('\n').enumerate() {
            if self.state.disqualified {
                return;
            }
            if index > 0 {
                let line = std::mem::take(&mut self.line);
                consume(&mut self.state, &line);
            }
            // T3 counts UTF-16 units; bytes are at least as many, so this cuts no later.
            if self.line.len() + part.len() > MAX_LINE_LENGTH {
                self.state.disqualified = true;
                self.state.failure = None;
                self.line.clear();
                return;
            }
            self.line.push_str(part);
        }
    }

    pub(crate) fn failure(&self) -> Option<String> {
        let mut state = self.state.clone();
        consume(&mut state, &self.line);
        state.failure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(chunks: &[&str]) -> Option<String> {
        let mut failure = TransportFailure::default();
        for chunk in chunks {
            failure.push(chunk);
        }
        failure.failure()
    }

    #[test]
    fn a_whole_dump_is_a_failure() {
        assert_eq!(
            classify(&[
                "Error: ConnectError: [unavail",
                "able] socket hang up\n    at x (y)\n"
            ])
            .as_deref(),
            Some("Error: ConnectError: [unavailable] socket hang up")
        );
        assert_eq!(classify(&[SERVER_ERROR]).as_deref(), Some(SERVER_ERROR));
        assert_eq!(
            classify(&["Error: RetriableError: overloaded"]).as_deref(),
            Some("Error: RetriableError: overloaded")
        );
    }

    #[test]
    fn explanations_and_internal_errors_are_not() {
        assert_eq!(
            classify(&["The call failed:\nError: ConnectError: [aborted] x"]),
            None
        );
        assert_eq!(classify(&["Error: RetriableError: [internal] boom"]), None);
        assert_eq!(classify(&["Done."]), None);
    }
}
