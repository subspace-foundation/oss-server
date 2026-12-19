//! The replies a private message to the assistant may be.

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
/// or `!` ignored). Undo may also start a longer reply.
pub fn parse(text: &str) -> PmWord {
    let t = text
        .trim()
        .trim_end_matches(['.', '!'])
        .trim()
        .to_ascii_lowercase();
    if t.split(|c: char| !c.is_alphanumeric() && c != '_').next() == Some("undo") {
        return PmWord::Undo;
    }
    match t.as_str() {
        "yes" | "y" | "apply" | "ok" => PmWord::Yes,
        "no" | "n" | "cancel" => PmWord::No,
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
        assert_eq!(parse("undo. thats not the correct setting"), PmWord::Undo);
        assert_eq!(parse("Undo that"), PmWord::Undo);
        assert_eq!(parse("undone"), PmWord::Request);
        assert_eq!(parse("help"), PmWord::Help);
        assert_eq!(parse("yes make it 3"), PmWord::Request);
    }
}
