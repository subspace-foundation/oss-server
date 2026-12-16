//! The replies' words: a proposal's lines, a one-line summary for the
//! arena log, and paging so a long reply arrives in parts. Plain ASCII
//! apart from what the owner and the provider wrote.

use super::validate::Accepted;

/// Longest line sent in one message.
pub const LINE_CHARS: usize = 200;
/// Lines sent at once; the rest wait for `more`.
pub const PAGE_LINES: usize = 14;

/// How a value shows: `(template)` when the arena has none of its own,
/// `(empty)` for empty text.
pub fn show(v: Option<&str>) -> String {
    match v {
        None => "(template)".into(),
        Some("") => "(empty)".into(),
        Some(v) => v.into(),
    }
}

/// One line per change: `  Ship1:InitialSpeed  2000 -> 2500  (why)`.
pub fn lines(accepted: &[Accepted]) -> Vec<String> {
    accepted
        .iter()
        .map(|a| {
            let mut l = format!(
                "  {}:{}  {} -> {}",
                a.section,
                a.key,
                show(a.before.as_deref()),
                show(Some(&a.after))
            );
            if !a.why.is_empty() {
                l.push_str(&format!("  ({})", a.why));
            }
            l
        })
        .collect()
}

/// A summary of changes, at most `max` characters:
/// `InitialSpeed 2000->2500, GreetMessage ...`.
pub fn summary(changes: &[(String, String, Option<String>, Option<String>)], max: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (_, key, before, after) in changes {
        parts.push(format!(
            "{key} {}->{}",
            show(before.as_deref()),
            show(after.as_deref())
        ));
    }
    let s = parts.join(", ");
    if s.chars().count() <= max {
        return s;
    }
    let mut cut: String = s.chars().take(max.saturating_sub(3)).collect();
    cut.push_str("...");
    cut
}

/// Each line cut into lines of at most [`LINE_CHARS`] characters.
pub fn wrap(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for l in lines {
        let chars: Vec<char> = l.chars().collect();
        if chars.is_empty() {
            out.push(String::new());
        }
        for part in chars.chunks(LINE_CHARS) {
            out.push(part.iter().collect());
        }
    }
    out
}

/// The lines to send now and those kept for `more`: at most
/// [`PAGE_LINES`], the last saying how many more there are.
pub fn page(lines: Vec<String>) -> (Vec<String>, Vec<String>) {
    let lines = wrap(&lines);
    if lines.len() <= PAGE_LINES {
        return (lines, Vec::new());
    }
    let mut now = lines;
    let later = now.split_off(PAGE_LINES - 1);
    now.push(format!("...and {} more lines: reply more", later.len()));
    (now, later)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposal_reads_before_and_after() {
        let a = Accepted {
            section: "Ship1".into(),
            key: "InitialSpeed".into(),
            before: None,
            after: "2500".into(),
            why: "faster start".into(),
        };
        assert_eq!(
            lines(&[a]),
            ["  Ship1:InitialSpeed  (template) -> 2500  (faster start)"]
        );
        assert_eq!(show(Some("")), "(empty)");
    }

    #[test]
    fn summaries_are_cut_and_long_replies_paged() {
        let ch = vec![(
            "Ship1".to_owned(),
            "InitialSpeed".to_owned(),
            Some("2000".to_owned()),
            None,
        )];
        assert_eq!(summary(&ch, 160), "InitialSpeed 2000->(template)");
        assert_eq!(summary(&ch, 10), "Initial...");
        let (now, later) = page((0..20).map(|i| i.to_string()).collect());
        assert_eq!(now.len(), PAGE_LINES);
        assert_eq!(
            now.last().map(String::as_str),
            Some("...and 7 more lines: reply more")
        );
        assert_eq!(later.len(), 7);
        assert_eq!(wrap(&["x".repeat(450)]).len(), 3);
    }
}
