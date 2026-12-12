//! Names never reach the provider: each name is replaced, as a whole word
//! and case ignored, with `[pilot]`, longest names first so a name inside a
//! longer one is not half replaced.

/// What a name becomes.
pub const MARK: &str = "[pilot]";

/// `text` with every name in `names` replaced by [`MARK`].
pub fn scrub(text: &str, names: &[String]) -> String {
    let mut names: Vec<&str> = names
        .iter()
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut out = text.to_owned();
    for name in names {
        out = replace_word(&out, name);
    }
    out
}

/// A word character: a name ends where one of these doesn't follow.
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn replace_word(text: &str, name: &str) -> String {
    let lower: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let chars: Vec<char> = text.chars().collect();
    // a name whose lower case changes length can't be matched char for char
    if lower.len() != chars.len() {
        return text.to_owned();
    }
    let needle: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let end = i + needle.len();
        let hit = end <= chars.len()
            && lower[i..end] == needle[..]
            && (i == 0 || !word(chars[i - 1]) || !word(needle[0]))
            && (end == chars.len() || !word(chars[end]) || !word(needle[needle.len() - 1]));
        if hit {
            out.push_str(MARK);
            i = end;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn whole_words_case_ignored_longest_first() {
        assert_eq!(
            scrub(
                "make NOVA's bombs slow, ask Nova Prime and novak",
                &names(&["nova", "Nova Prime"])
            ),
            "make [pilot]'s bombs slow, ask [pilot] and novak"
        );
        assert_eq!(
            scrub("[x]Ace said hi", &names(&["[x]Ace"])),
            "[pilot] said hi"
        );
        assert_eq!(scrub("nothing here", &names(&["", "  "])), "nothing here");
    }
}
