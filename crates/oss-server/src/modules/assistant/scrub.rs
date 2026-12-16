//! Names never reach the provider. Before matching, the text, each earlier
//! turn and each name are folded:
//!
//! - NFKC, so compatibility forms are their plain letters: fullwidth
//!   (`Ｎｏｖａ`), mathematical (`𝐍𝐨𝐯𝐚`), circled (`Ⓝⓞⓥⓐ`), superscript and
//!   modifier letters (`ⁿova`, `Nᵒva`), ligatures, and accents typed as
//!   combining marks (`cafe` + U+0301 is `café`);
//! - every run of spaces, tabs and line breaks as one space, so a name of
//!   two words matches however it is spaced.
//!
//! Then text that could still hide a name is refused outright, and the
//! caller sends nothing: format characters, unassigned, private-use and
//! control code points, default ignorables, combining and
//! enclosing marks left after NFKC, blank fillers, any other kind of space,
//! and letter blocks NFKC leaves alone (small capitals, phonetic letters,
//! squared and negative-circled letters, regional indicators).
//!
//! Each name is then replaced with `[pilot]`:
//!
//! - as a whole word, compared one character at a time with case and
//!   accents ignored, so the text is never re-cased and its length never
//!   matters (`İ`, `I` and `i` are one letter here, as are `ó` and `o`);
//! - also when a common suffix follows it (`Nova's`, `Novas`, `Novaes`) or
//!   punctuation surrounds it (`(Nova)`, `Nova_`), keeping the suffix;
//! - longest names first, so a name inside a longer one is not half
//!   replaced.
//!
//! Last, a second, independent check looks for every name again in the
//! fully case-expanded text, where `ß` is `SS`. A name still found there
//! (say `STRAUSS` for `Strauß`) refuses the request too.
//!
//! What is still not caught is listed in `docs/assistant.md`: look-alike
//! letters from other scripts (Cyrillic `о` for `o`), letters with strokes
//! or hooks (`ø`), misspellings, and a name run into other letters or digits
//! (`Nova2`).

use unicode_normalization::UnicodeNormalization;

use super::hiding::hides;

/// What a name becomes.
pub const MARK: &str = "[pilot]";

/// Suffixes a name may carry and still be the name.
const SUFFIXES: &[&str] = &["s", "es"];

/// Letter blocks NFKC leaves alone that can spell a name: IPA and phonetic
/// letters and small capitals (Latin Extended-D to G), and the enclosed
/// alphanumeric supplement (squared and negative-circled letters, regional
/// indicators).
const LOOKALIKE_BLOCKS: &[(char, char)] = &[
    ('\u{0250}', '\u{02AF}'),
    ('\u{1D00}', '\u{1DBF}'),
    ('\u{A720}', '\u{A7FF}'),
    ('\u{AB30}', '\u{AB6F}'),
    ('\u{10780}', '\u{107BF}'),
    ('\u{1DF00}', '\u{1DFFF}'),
    ('\u{1F100}', '\u{1F1FF}'),
];

/// Characters that show as nothing or as a blank: the Hangul and halfwidth
/// fillers, the blank braille pattern, the object replacement character and
/// the null notehead.
const BLANKS: &[char] = &[
    '\u{115F}',
    '\u{1160}',
    '\u{3164}',
    '\u{FFA0}',
    '\u{2800}',
    '\u{FFFC}',
    '\u{1D159}',
];

/// Scrubbing could not be done safely: a name may still be in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsafe;

/// `text` with every name in `names` replaced by [`MARK`], or [`Unsafe`]
/// when a name may still be in it. The text comes back NFKC-folded.
pub fn scrub(text: &str, names: &[String]) -> Result<String, Unsafe> {
    let text = fold(text)?;
    let mut names: Vec<Vec<char>> = names
        .iter()
        .map(|n| {
            spaces(&n.trim().nfkc().collect::<String>())
                .chars()
                .collect::<Vec<char>>()
        })
        .filter(|n| n.iter().any(|&c| !key(c).is_empty()))
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out: Vec<char> = text.chars().collect();
    for name in &names {
        out = replace(&out, name, key);
    }
    let out: String = out.into_iter().collect();
    // the independent check, on the text with the marks taken out
    let rest: Vec<char> = out
        .replace(MARK, " ")
        .chars()
        .flat_map(expand)
        .collect::<String>()
        .nfkc()
        .collect();
    for name in &names {
        let n: Vec<char> = name
            .iter()
            .copied()
            .flat_map(expand)
            .collect::<String>()
            .nfkc()
            .collect();
        if !n.is_empty() && find(&rest, &n, |c| c.to_string()).is_some() {
            return Err(Unsafe);
        }
    }
    Ok(out)
}

/// `text` NFKC-folded with its spacing collapsed, or [`Unsafe`] when what
/// is left holds a [`refused`] character.
fn fold(text: &str) -> Result<String, Unsafe> {
    let text: String = text.nfkc().collect();
    if text.chars().any(refused) {
        return Err(Unsafe);
    }
    Ok(spaces(&text))
}

/// Characters that could hide a name after NFKC: format characters,
/// combining or enclosing marks, unassigned and private-use code points,
/// controls but tab and line breaks, and default ignorables ([`hides`]), [`BLANKS`], every space but a
/// plain one, a tab or a line break, and [`LOOKALIKE_BLOCKS`].
fn refused(c: char) -> bool {
    hides(c)
        || BLANKS.contains(&c)
        || (c.is_whitespace() && !matches!(c, ' ' | '\t' | '\n' | '\r'))
        || LOOKALIKE_BLOCKS.iter().any(|&(a, b)| (a..=b).contains(&c))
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

/// A character's lower case with its accents taken off: its canonical
/// decomposition without marks, lower-cased (`İ` and `ó` are `i` and `o`).
fn bare(c: char) -> impl Iterator<Item = char> {
    let mut parts = Vec::new();
    unicode_normalization::char::decompose_canonical(c, |x| parts.push(x));
    parts
        .into_iter()
        .flat_map(char::to_lowercase)
        .filter(|&x| !hides(x))
}

/// A character for comparing with case and accents ignored.
fn key(c: char) -> String {
    bare(c).collect()
}

/// A character fully case-expanded and without accents: `ß` is `SS`.
fn expand(c: char) -> Vec<char> {
    bare(c).flat_map(char::to_uppercase).collect()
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
        // a ligature is its letters after NFKC
        assert_eq!(ok("ask \u{FB01}ona", &["Fiona"]), "ask [pilot]");
        assert_eq!(
            ok("ask \u{1F13D}ova", &["Nova"]),
            "ask [pilot]",
            "squared folds"
        );
        // a name in a compatibility form is folded too
        assert_eq!(ok("ask Nova", &["\u{FF2E}ova"]), "ask [pilot]");
        assert_eq!(ok("ask Fiona's team", &["Fiona"]), "ask [pilot]'s team");
    }

    fn refuses(text: &str, n: &[&str]) {
        assert_eq!(scrub(text, &names(n)), Err(Unsafe), "{text:?}");
    }

    #[test]
    fn invisible_characters_inside_a_name_refuse() {
        refuses("slow No\u{200D}va down", &["Nova"]);
        refuses("slow No\u{200B}va down", &["Nova"]);
        refuses("slow No\u{AD}va down", &["Nova"]);
        refuses("slow \u{FEFF}Nova down", &["Nova"]);
        refuses("slow \u{202E}avoN down", &["Nova"]);
        // anywhere in the text, name or not: it can't be checked
        refuses("faster\u{200B}", &["Nova"]);
    }

    #[test]
    fn blank_fillers_refuse() {
        for blank in [
            '\u{1D159}',
            '\u{3164}',
            '\u{115F}',
            '\u{1160}',
            '\u{FFA0}',
            '\u{2800}',
            '\u{FFFC}',
        ] {
            refuses(&format!("slow No{blank}va down"), &["Nova"]);
        }
    }

    #[test]
    fn unassigned_code_points_refuse() {
        for c in [
            '\u{2065}',
            '\u{FFF0}',
            '\u{FFF8}',
            '\u{378}',
            '\u{FFFE}',
            '\u{E0FFF}',
        ] {
            refuses(&format!("slow No{c}va down"), &["Nova"]);
        }
    }

    #[test]
    fn private_use_refuses() {
        for c in ['\u{E000}', '\u{F8FF}', '\u{F0000}', '\u{10FFFD}'] {
            refuses(&format!("slow No{c}va down"), &["Nova"]);
        }
    }

    #[test]
    fn controls_but_tab_and_line_breaks_refuse() {
        for c in ['\0', '\u{1}', '\u{1B}', '\u{7F}', '\u{80}', '\u{9F}'] {
            refuses(&format!("slow No{c}va down"), &["Nova"]);
        }
        assert_eq!(ok("slow\tNova\r\ndown", &["Nova"]), "slow [pilot] down");
    }

    #[test]
    fn default_ignorables_refuse() {
        // the reserved default ignorables (the rest are format characters,
        // marks or the fillers, refused above)
        for c in [
            '\u{2065}',
            '\u{FFF0}',
            '\u{E0000}',
            '\u{E0080}',
            '\u{E01F0}',
        ] {
            refuses(&format!("slow No{c}va down"), &["Nova"]);
        }
    }

    #[test]
    fn spaces_other_than_plain_ones_refuse() {
        // these have no NFKC mapping to a plain space
        for space in ['\u{1680}', '\u{2028}', '\u{2029}', '\u{85}', '\u{B}'] {
            refuses(&format!("slow No{space}va down"), &["Nova"]);
        }
    }

    #[test]
    fn compatibility_letter_forms_fold_to_the_name() {
        for form in [
            "\u{FF2E}\u{FF4F}\u{FF56}\u{FF41}",     // fullwidth
            "\u{1D40D}\u{1D428}\u{1D42F}\u{1D41A}", // mathematical bold
            "\u{1D4DD}ova",                         // mathematical script
            "\u{24C3}\u{24DE}\u{24E5}\u{24D0}",     // circled
            "\u{207F}ova",                          // superscript n
            "N\u{1D52}va",                          // modifier o
        ] {
            assert_eq!(
                ok(&format!("slow {form} down"), &["Nova"]),
                "slow [pilot] down",
                "{form:?}"
            );
        }
    }

    #[test]
    fn letters_nfkc_leaves_alone_refuse() {
        refuses("slow \u{274}\u{1D0F}\u{1D20}\u{1D00} down", &["Nova"]); // small caps
        refuses("slow \u{1F15D}\u{1F15E}\u{1F165}\u{1F150} down", &["Nova"]); // negative circled
        refuses("slow \u{1F17D}ova down", &["Nova"]); // negative squared
        refuses("slow \u{1F1F3}\u{1F1F4}\u{1F1FB}\u{1F1E6} down", &["Nova"]); // regional indicators
        refuses("slow Nov\u{A730} down", &["Nova"]); // Latin Extended-D small capital
    }

    #[test]
    fn marks_after_folding() {
        // a mark NFKC composes is the accented letter, and accents are ignored
        assert_eq!(ok("cafe\u{301} with Nova", &["Nova"]), "café with [pilot]");
        assert_eq!(ok("slow No\u{301}va down", &["Nova"]), "slow [pilot] down");
        assert_eq!(ok("slow N\u{F3}va down", &["Nova"]), "slow [pilot] down");
        // one it can't compose is refused
        refuses("slow N\u{335}ova down", &["Nova"]);
        refuses("slow Nova\u{20DD} down", &["Nova"]);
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
        refuses("ask Nova\u{200B}Prime", &["Nova Prime"]);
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
