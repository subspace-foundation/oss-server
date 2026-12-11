#!/usr/bin/env python3
"""Extract ASSS's config setting descriptions for oss-server's cfghelp.

A port of ASSS's scripts/extract-cfg-docs.py (GPL-2.0-or-later), which ASSS
runs at build time over its sources to make cfghelp.inc. This one writes the
same entries as a tab-separated file that oss-server's `cfghelp` module
embeds: crates/oss-server/src/modules/cfghelp/settings.tsv.

    tools/extract-cfg-docs.py <asss>/src > crates/oss-server/src/modules/cfghelp/settings.tsv

Like ASSS (src/core/core.mk), it reads src/*/*.c, src/*/*.py and
src/core/clientset.def, finds each "/* cfghelp: Section:Key, attrs" or
"# cfghelp: ..." comment, and joins the comment's remaining lines into the
help text. Sections, and keys within each, are sorted without regard to
case. Where two places document the same key (510 comments name 500 keys:
billing.c and billing_ssc.c both document Billing:*, and clientset.def
repeats three keys), the last one read wins. As in ASSS, whose make expands
*/*.c in the shell, the files are read in sorted order: the .c files, then
the .py files, then clientset.def. Text ASSS's comment stripping leaves in
(a few entries end in "*/") is kept as ASSS has it.

Columns: section, key, location (Arena, Global or "File: <name>"), type,
range, module, default, help text. An empty field is ASSS's NULL.
"""

import glob
import os
import re
import sys

RE_CFGHELP = re.compile(r"(/\*|#) cfghelp: (.*?):(.*?), (.*)$")
RE_CRAP = re.compile(r"(\*|#) (.*?) ?(\*/)?$")


def rem_crap(line):
    m = RE_CRAP.match(line)
    return m.group(2) if m else line


def get_type(attrs):
    for t, n in [
        ("int", "Integer"),
        ("bool", "Boolean"),
        ("boolean", "Boolean"),
        ("string", "String"),
        ("enum", "Enumerated"),
    ]:
        if t in attrs:
            return n
    return "Other"


def get_field(attrs, fld):
    fld = fld + ":"
    for a in attrs:
        if a.startswith(fld):
            return a[len(fld):].strip()
    return None


def extract_docs(lines):
    docs = {}
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        m = RE_CFGHELP.search(line)
        if not m:
            continue
        cmtchar, sec, key, attrs = m.groups()
        while attrs.endswith("\\"):
            attrs = attrs[:-1] + rem_crap(lines[i])
            i += 1
        text = []
        while (cmtchar == "#" and lines[i].startswith("#")) or (
            cmtchar != "#" and not lines[i].endswith("*/")
        ):
            text.append(lines[i])
            i += 1
        if cmtchar != "#":
            text.append(lines[i])
            i += 1
        text = " ".join(rem_crap(t) for t in text)
        attrs = [a.strip() for a in attrs.split(",")]
        docs.setdefault(sec, {})[key] = (attrs, text)
    return docs


def c_string(s):
    """What a C compiler makes of s between double quotes (ASSS prints the
    text straight into a C string literal)."""
    out = []
    i = 0
    simple = {"n": "\n", "t": "\t", "\\": "\\", '"': '"', "'": "'"}
    while i < len(s):
        ch = s[i]
        if ch == "\\" and i + 1 < len(s):
            nxt = s[i + 1]
            if nxt in simple:
                out.append(simple[nxt])
                i += 2
                continue
            raise SystemExit("unhandled escape in: " + s)
        out.append(ch)
        i += 1
    return "".join(out)


def field(s):
    if not s:
        return ""
    s = c_string(s)
    if "\t" in s or "\n" in s:
        raise SystemExit("tab or newline in a field: " + s)
    return s


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    src = sys.argv[1]
    files = sorted(glob.glob(os.path.join(src, "*", "*.c")))
    files += sorted(glob.glob(os.path.join(src, "*", "*.py")))
    files.append(os.path.join(src, "core", "clientset.def"))
    lines = []
    for f in files:
        with open(f, encoding="latin-1") as fh:
            lines.extend(line.strip() for line in fh.readlines())
    docs = extract_docs(lines)
    out = sys.stdout
    for sec in sorted(docs, key=str.lower):
        for key in sorted(docs[sec], key=str.lower):
            attrs, text = docs[sec][key]
            if attrs[0] == "arena":
                loc = "Arena"
            elif attrs[0] == "global":
                loc = "Global"
            else:
                loc = "File: %s" % attrs[0]
            row = [
                sec,
                key,
                loc,
                get_type(attrs),
                get_field(attrs, "range"),
                get_field(attrs, "mod"),
                get_field(attrs, "def"),
                text,
            ]
            out.write("\t".join(field(x) for x in row) + "\n")


if __name__ == "__main__":
    main()
