//! Local macOS shell actions on a file on this Mac: Reveal in Finder and Open with its default app.

/// The `open` arguments that select `path` in a Finder window (`open -R <path>`).
#[must_use]
pub fn reveal_args(path: &str) -> [&str; 2] {
    ["-R", path]
}

/// The `open` arguments that open `path` in its default macOS app (`open <path>`).
#[must_use]
pub fn open_args(path: &str) -> [&str; 1] {
    [path]
}

/// Selects `path` in a Finder window.
pub fn reveal_in_finder(path: &str) {
    run_open(&reveal_args(path));
}

/// Opens `path` in its default macOS app.
pub fn open_with_default_app(path: &str) {
    run_open(&open_args(path));
}

fn run_open(args: &[&str]) {
    if let Err(error) = std::process::Command::new("open").args(args).spawn() {
        eprintln!("open {args:?}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_selects_the_file_and_open_uses_the_default_app() {
        assert_eq!(reveal_args("/w/a.rs"), ["-R", "/w/a.rs"]);
        assert_eq!(open_args("/w/a.png"), ["/w/a.png"]);
    }
}
