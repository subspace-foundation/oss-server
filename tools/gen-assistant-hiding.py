#!/usr/bin/env python3
"""Make crates/oss-server/src/modules/assistant/hiding.rs: the code points the
assistant's name scrub refuses because they can hide a name.

    tools/gen-assistant-hiding.py > crates/oss-server/src/modules/assistant/hiding.rs
    tools/gen-assistant-hiding.py --check    # exit 1 if the file is not what this makes

The table is every code point that is, in the Unicode Character Database of
the Python running this (it must be Unicode 17.0.0):

- general category Cf (format), Mn (nonspacing mark), Me (enclosing mark),
  Cn (unassigned, noncharacters included) or Co (private use);
- general category Cc (control), except tab, line feed and carriage return;
- Default_Ignorable_Code_Point, as DerivedCoreProperties.txt derives it:
  Other_Default_Ignorable_Code_Point (below, from PropList.txt) and Cf and
  Variation_Selector, less White_Space, U+FFF9..FFFB, U+13430..13440 and
  Prepended_Concatenation_Mark. Every part but Other_Default_Ignorable is
  already in the categories above, so only that list is added here.

Surrogates are not characters and are left out.
"""

import sys
import unicodedata

UNICODE = "17.0.0"

# PropList.txt, Other_Default_Ignorable_Code_Point (unchanged since 6.0).
OTHER_DEFAULT_IGNORABLE = [
    (0x034F, 0x034F), (0x115F, 0x1160), (0x17B4, 0x17B5), (0x2065, 0x2065),
    (0x3164, 0x3164), (0xFFA0, 0xFFA0), (0xFFF0, 0xFFF8), (0xE0000, 0xE0000),
    (0xE0002, 0xE001F), (0xE0080, 0xE00FF), (0xE01F0, 0xE0FFF),
]
CATEGORIES = {"Cf", "Mn", "Me", "Cn", "Co"}
KEPT_CONTROLS = {0x09, 0x0A, 0x0D}
OUT = "crates/oss-server/src/modules/assistant/hiding.rs"


def hides(cp):
    if 0xD800 <= cp <= 0xDFFF:
        return False
    cat = unicodedata.category(chr(cp))
    if cat in CATEGORIES:
        return True
    if cat == "Cc":
        return cp not in KEPT_CONTROLS
    return any(a <= cp <= b for a, b in OTHER_DEFAULT_IGNORABLE)


def ranges():
    out, start, prev = [], None, None
    for cp in range(0x110000):
        if hides(cp):
            if start is None:
                start = cp
            prev = cp
        elif start is not None and not (0xD800 <= cp <= 0xDFFF):
            out.append((start, prev))
            start = None
    if start is not None:
        out.append((start, prev))
    return out


def render():
    # one range a line, as rustfmt leaves it
    table = "\n".join(f"    (0x{a:04X}, 0x{b:04X})," for a, b in ranges())
    return f"""//! The code points a name can hide behind, from Unicode {UNICODE}: general
//! categories Cf (format: zero-width spaces and joiners, the soft hyphen,
//! direction marks), Mn and Me (combining and enclosing marks), Cn
//! (unassigned) and Co (private use); Cc (controls) other than tab, line
//! feed and carriage return; and every Default_Ignorable_Code_Point. As
//! sorted, inclusive ranges; a surrogate gap inside a range is not a char.
//!
//! Made by `tools/gen-assistant-hiding.py`; do not edit by hand. Its
//! `--check` says whether this file is what it makes.

/// Sorted, inclusive ranges of the code points described above.
pub const HIDING: &[(u32, u32)] = &[
{table}
];

/// Whether `c` is in [`HIDING`].
pub fn hides(c: char) -> bool {{
    let c = c as u32;
    HIDING
        .binary_search_by(|&(a, b)| {{
            if b < c {{
                std::cmp::Ordering::Less
            }} else if a > c {{
                std::cmp::Ordering::Greater
            }} else {{
                std::cmp::Ordering::Equal
            }}
        }})
        .is_ok()
}}
"""


def main():
    if unicodedata.unidata_version != UNICODE:
        sys.exit(f"needs a Python with Unicode {UNICODE}, this one has {unicodedata.unidata_version}")
    text = render()
    if sys.argv[1:] == ["--check"]:
        with open(OUT, encoding="utf-8") as f:
            have = f.read()
        # the file's own tests follow the generated part
        tests = have.find("\n#[cfg(test)]")
        made = have if tests < 0 else have[:tests].rstrip("\n") + "\n"
        if made != text:
            sys.exit(f"{OUT} is not what this script makes; run it again")
        print(f"{OUT} matches Unicode {UNICODE}")
    else:
        sys.stdout.write(text)


if __name__ == "__main__":
    main()
