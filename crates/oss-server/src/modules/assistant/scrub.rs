//! Names never reach the provider. Each name is replaced with `[pilot]`:
//!
//! - as a whole word, compared one character at a time with case ignored,
//!   so the text is never re-cased and its length never matters (`İ` and
//!   `i` are the same letter here, as are `I` and `i`);
//! - also when a common suffix follows it (`Nova's`, `Novas`, `Novaes`) or
//!   punctuation surrounds it (`(Nova)`, `<Nova>`), keeping the suffix;
//! - longest names first, so a name inside a longer one is not half
//!   replaced.
//!
//! Then a second, independent check looks for every name again in the
//! fully case-expanded text, where `ß` is `SS` and a ligature is its
//! letters. A name still found there (say `STRAUSS` for `Strauß`) means
//! scrubbing could not be done safely, and [`scrub`] fails: the caller
//! refuses the request and sends nothing.
//!
//! Before any of that, text that could hide a name from both checks is
//! refused outright: any format character (zero-width spaces and joiners,
//! the soft hyphen, direction marks), combining or enclosing mark, or
//! fullwidth or halfwidth form ([`hiding`](super::hiding)). Every run of
//! whitespace, no-break spaces included, counts as one space, so a name of
//! two words matches however it is spaced; `_` ends a word like punctuation.
//!
//! A name is still not caught when it is misspelled, spaced out letter by
//! letter, or written with look-alike letters from another script;
//! `docs/assistant.md` says so.

/// What a name becomes.
pub const MARK: &str = "[pilot]";

/// Suffixes a name may carry and still be the name.
const SUFFIXES: &[&str] = &["s", "es"];

/// Scrubbing could not be done safely: a name may still be in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsafe;

/// `text` with every name in `names` replaced by [`MARK`], or [`Unsafe`]
/// when a name may still be in it.
pub fn scrub(text: &str, names: &[String]) -> Result<String, Unsafe> {
    if text.chars().any(refused) {
        return Err(Unsafe);
    }
    let text = spaces(text);
    let mut names: Vec<Vec<char>> = names
        .iter()
        .map(|n| spaces(n.trim()).chars().collect::<Vec<char>>())
        .filter(|n| n.iter().any(|&c| !key(c).is_empty()))
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out: Vec<char> = text.chars().collect();
    for name in &names {
        out = replace(&out, name, key);
    }
    let out: String = out.into_iter().collect();
    // the independent check, on the text with the marks taken out
    let rest: Vec<char> = out.replace(MARK, " ").chars().flat_map(expand).collect();
    for name in &names {
        let n: Vec<char> = name.iter().copied().flat_map(expand).collect();
        if !n.is_empty() && find(&rest, &n, |c| c.to_string()).is_some() {
            return Err(Unsafe);
        }
    }
    Ok(out)
}

/// Characters that could hide a name: format characters, combining and
/// enclosing marks, and fullwidth or halfwidth forms.
fn refused(c: char) -> bool {
    super::hiding::hides(c) || ('\u{FF00}'..='\u{FFEF}').contains(&c)
}

/// `text` with every run of whitespace as one space.
fn spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() {
            gap = true;
        } else {
            if gap {
                out.push(' ');
                gap = false;
            }
            out.push(c);
        }
    }
    if gap {
        out.push(' ');
    }
    out
}

/// A character for comparing with case ignored: its lower case, without
/// the combining dot above that `İ` lower-cases to.
fn key(c: char) -> String {
    c.to_lowercase().filter(|&x| x != '\u{307}').collect()
}

/// A character fully case-expanded: `ß` is `SS`, `ﬁ` is `FI`, `İ` is `I`.
fn expand(c: char) -> Vec<char> {
    c.to_lowercase()
        .filter(|&x| x != '\u{307}')
        .flat_map(char::to_uppercase)
        .collect()
}

/// A word character: a name ends where one of these doesn't follow (`_`
/// is not one, so `Nova_` is `Nova`).
fn word(c: char) -> bool {
    c.is_alphanumeric()
}

/// Whether `text[i..]` matches `pat`, character by character under `k`.
fn matches_at(text: &[char], i: usize, pat: &[char], k: &impl Fn(char) -> String) -> bool {
    i + pat.len() <= text.len()
        && pat
            .iter()
            .zip(&text[i..])
            .all(|(&p, &t)| p == t || k(p) == k(t))
}

/// Whether a match of `name` at `text[i..end]` stands as a word: a boundary
/// before it, and after it a boundary, or a suffix and then a boundary.
fn stands(text: &[char], i: usize, end: usize, name: &[char], k: &impl Fn(char) -> String) -> bool {
    let first = name[0];
    let last = name[name.len() - 1];
    let before = i == 0 || !word(text[i - 1]) || !word(first);
    let ends = |at: usize| at == text.len() || !word(text[at]);
    let after = ends(end)
        || !word(last)
        || SUFFIXES.iter().any(|s| {
            let s: Vec<char> = s.chars().collect();
            matches_at(text, end, &s, k) && ends(end + s.len())
        });
    before && after
}

/// The first place `pat` stands as a word in `text`.
fn find(text: &[char], pat: &[char], k: impl Fn(char) -> String) -> Option<usize> {
    (0..text.len())
        .find(|&i| matches_at(text, i, pat, &k) && stands(text, i, i + pat.len(), pat, &k))
}

/// `text` with each place `name` stands as a word replaced by [`MARK`].
fn replace(text: &[char], name: &[char], k: impl Fn(char) -> String) -> Vec<char> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let end = i + name.len();
        if matches_at(text, i, name, &k) && stands(text, i, end, name, &k) {
            out.extend(MARK.chars());
            i = end;
        } else {
            out.push(text[i]);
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

    fn ok(text: &str, n: &[&str]) -> String {
        scrub(text, &names(n)).expect("scrubbed")
    }

    #[test]
    fn whole_words_case_ignored_longest_first() {
        assert_eq!(
            ok(
                "make NOVA's bombs slow, ask Nova Prime and novak",
                &["nova", "Nova Prime"]
            ),
            "make [pilot]'s bombs slow, ask [pilot] and novak"
        );
        assert_eq!(ok("[x]Ace said hi", &["[x]Ace"]), "[pilot] said hi");
        assert_eq!(ok("nothing here", &["", "  "]), "nothing here");
    }

    #[test]
    fn suffixes_and_punctuation() {
        assert_eq!(
            ok(
                "Novas and Novaes, (Nova), <nova>, \"Nova\", Nova!, Nova\u{2019}s",
                &["Nova"]
            ),
            "[pilot]s and [pilot]es, ([pilot]), <[pilot]>, \"[pilot]\", [pilot]!, [pilot]\u{2019}s"
        );
        assert_eq!(ok("novasty", &["Nova"]), "novasty", "only those suffixes");
    }

    #[test]
    fn letters_whose_case_changes_length_never_leak() {
        // İ lower-cases to two characters; the old check gave the text back whole
        assert_eq!(
            ok("İ say: slow Nova down", &["Nova"]),
            "İ say: slow [pilot] down"
        );
        assert_eq!(
            ok("ask İvan and IVAN", &["ivan"]),
            "ask [pilot] and [pilot]"
        );
        assert_eq!(ok("Straße for Nova", &["Nova"]), "Straße for [pilot]");
        assert_eq!(ok("ask Strauß", &["strauß"]), "ask [pilot]");
        // a name that can be written in a longer form: refused, never sent
        assert_eq!(scrub("ask STRAUSS", &names(&["Strauß"])), Err(Unsafe));
        assert_eq!(scrub("ask \u{FB01}ona", &names(&["Fiona"])), Err(Unsafe));
        assert_eq!(ok("ask Fiona's team", &["Fiona"]), "ask [pilot]'s team");
    }

    fn refused(text: &str, n: &[&str]) {
        assert_eq!(scrub(text, &names(n)), Err(Unsafe), "{text:?}");
    }

    #[test]
    fn invisible_characters_inside_a_name_refuse() {
        refused("slow No\u{200D}va down", &["Nova"]);
        refused("slow No\u{200B}va down", &["Nova"]);
        refused("slow No\u{AD}va down", &["Nova"]);
        refused("slow \u{FEFF}Nova down", &["Nova"]);
        refused("slow \u{202E}avoN down", &["Nova"]);
        // anywhere in the text, name or not: it can't be checked
        refused("faster\u{200B}", &["Nova"]);
    }

    #[test]
    fn fullwidth_and_halfwidth_forms_refuse() {
        refused("slow \u{FF2E}\u{FF4F}\u{FF56}\u{FF41} down", &["Nova"]);
        refused("slow \u{FF8A}\u{FF9F} down", &["Nova"]);
    }

    #[test]
    fn combining_and_enclosing_marks_refuse() {
        refused("slow No\u{301}va down", &["Nova"]);
        refused("slow N\u{335}ova down", &["Nova"]);
        refused("slow Nova\u{20DD} down", &["Nova"]);
    }

    #[test]
    fn a_name_of_two_words_matches_however_it_is_spaced() {
        for spaced in [
            "Nova  Prime",
            "Nova\u{A0}Prime",
            "Nova\t\nPrime",
            "Nova\u{2003}Prime",
        ] {
            assert_eq!(
                ok(&format!("ask {spaced} now"), &["Nova Prime"]),
                "ask [pilot] now",
                "{spaced:?}"
            );
        }
        assert_eq!(
            ok("ask Nova Prime", &["Nova\u{A0}\u{A0}Prime"]),
            "ask [pilot]"
        );
        refused("ask Nova\u{200B}Prime", &["Nova Prime"]);
    }

    #[test]
    fn an_underscore_ends_a_name() {
        assert_eq!(
            ok("Nova_ and _nova_x", &["Nova"]),
            "[pilot]_ and _[pilot]_x"
        );
    }

    #[test]
    fn a_player_called_pilot_is_not_found_in_the_marks() {
        assert_eq!(ok("pilot and Pilots", &["pilot"]), "[pilot] and [pilot]s");
    }
}
