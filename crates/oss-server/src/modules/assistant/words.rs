//! The one-word replies a private message to the assistant may be.

/// What a private message means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmWord {
    /// Anything else: a request.
    Request,
    Yes,
    No,
    Undo,
    More,
    Log,
    Help,
}

/// Reads a private message: a reply word alone (case and a trailing `.`
/// or `!` ignored), else a request.
pub fn parse(text: &str) -> PmWord {
    let t = text
        .trim()
        .trim_end_matches(['.', '!'])
        .trim()
        .to_ascii_lowercase();
    match t.as_str() {
        "yes" | "y" | "apply" | "ok" => PmWord::Yes,
        "no" | "n" | "cancel" => PmWord::No,
        "undo" => PmWord::Undo,
        "more" => PmWord::More,
        "log" => PmWord::Log,
        "help" | "?" => PmWord::Help,
        _ => PmWord::Request,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_requests() {
        assert_eq!(parse(" Yes! "), PmWord::Yes);
        assert_eq!(parse("undo."), PmWord::Undo);
        assert_eq!(parse("help"), PmWord::Help);
        assert_eq!(parse("yes make it 3"), PmWord::Request);
    }
}
