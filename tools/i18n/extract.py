#!/usr/bin/env python3
"""Extract the translatable strings of sdm-ui into apps/sdm-ui/lang/sdm.pot.

Sources:
  * .slint files: every @tr("...") (with optional "context" => and | "plural" % n),
  * Rust files under apps/sdm-ui/src: tr("..."), trf!("...", ...), trn!("...", "...", n, ...)
    and n_!("...") (a marker for tables translated later with tr()).

Usage (from the repository root):
  python tools/i18n/extract.py            # write the template
  python tools/i18n/extract.py --update   # also merge it into every lang/<code>/LC_MESSAGES/sdm-ui.po
  python tools/i18n/extract.py --check    # exit 1 if the template is out of date (CI)

Only the standard library is needed. `slint-tr-extractor --no-default-translation-context`
gives the same Slint msgids if you want to cross-check (it does not read the Rust files).
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
UI = ROOT / "apps" / "sdm-ui"
POT = UI / "lang" / "sdm.pot"
DOMAIN = "sdm-ui"  # slint-build uses the crate name as the gettext domain


# ------------------------------------------------------------------ literals

def slint_string(src, i):
    """Parse a Slint string literal starting at src[i] == '"'. Returns (value, end)."""
    assert src[i] == '"'
    out, i = [], i + 1
    while src[i] != '"':
        c = src[i]
        if c == "\\":
            n = src[i + 1]
            if n == "u":  # \u{XXXX}
                j = src.index("}", i)
                out.append(chr(int(src[i + 3:j], 16)))
                i = j + 1
                continue
            out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\", "{": "\\{"}.get(n, n))
            i += 2
            continue
        out.append(c)
        i += 1
    return "".join(out), i + 1


def rust_string(src, i):
    """Parse a (non-raw) Rust string literal starting at src[i] == '"'."""
    assert src[i] == '"'
    out, i = [], i + 1
    while src[i] != '"':
        c = src[i]
        if c == "\\":
            n = src[i + 1]
            if n == "u":
                j = src.index("}", i)
                out.append(chr(int(src[i + 3:j], 16)))
                i = j + 1
                continue
            if n == "\n":  # line continuation
                i += 2
                while src[i] in " \t\r\n":
                    i += 1
                continue
            out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\", "'": "'", "0": "\0", "r": "\r"}.get(n, n))
            i += 2
            continue
        out.append(c)
        i += 1
    return "".join(out), i + 1


def skip_ws(src, i):
    while i < len(src) and src[i] in " \t\r\n":
        i += 1
    return i


def line_of(src, i):
    return src.count("\n", 0, i) + 1


# ------------------------------------------------------------------ scanners

def scan_slint(path, entries):
    src = path.read_text(encoding="utf-8")
    rel = path.relative_to(ROOT).as_posix()
    for m in re.finditer(r"@tr\s*\(", src):
        i = skip_ws(src, m.end())
        ctx = ""
        s, i = slint_string(src, i)
        i = skip_ws(src, i)
        if src.startswith("=>", i):
            ctx = s
            i = skip_ws(src, i + 2)
            s, i = slint_string(src, i)
            i = skip_ws(src, i)
        plural = None
        if src[i] == "|":
            i = skip_ws(src, i + 1)
            plural, i = slint_string(src, i)
        add(entries, ctx, s, plural, f"{rel}:{line_of(src, m.start())}")


RUST_CALL = re.compile(r"(?<![\w.:])(?:i18n::)?(tr|trf!|trn!|n_!)\s*\(\s*\"")


def scan_rust(path, entries):
    src = path.read_text(encoding="utf-8")
    rel = path.relative_to(ROOT).as_posix()
    # Test modules (at the end of each file) only use strings that exist elsewhere.
    tests = re.search(r"^#\[cfg\(test\)\]\s*\nmod \w+", src, re.M)
    end = tests.start() if tests else len(src)
    for m in RUST_CALL.finditer(src, 0, end):
        line_start = src.rfind("\n", 0, m.start()) + 1
        if "//" in src[line_start:m.start()]:
            continue  # in a comment
        kind = m.group(1)
        i = m.end() - 1
        s, i = rust_string(src, i)
        plural = None
        if kind == "trn!":
            i = skip_ws(src, i)
            assert src[i] == ",", f"{rel}:{line_of(src, m.start())}: trn! needs two literals"
            i = skip_ws(src, i + 1)
            plural, i = rust_string(src, i)
        add(entries, "", s, plural, f"{rel}:{line_of(src, m.start())}")


def add(entries, ctx, msgid, plural, ref):
    key = (ctx, msgid)
    e = entries.get(key)
    if e is None:
        entries[key] = {"ctx": ctx, "id": msgid, "plural": plural, "refs": [ref]}
    else:
        if plural and not e["plural"]:
            e["plural"] = plural
        e["refs"].append(ref)


def collect():
    entries = {}
    for p in sorted((UI / "ui").glob("*.slint")):
        scan_slint(p, entries)
    for p in sorted((UI / "src").rglob("*.rs")):
        scan_rust(p, entries)
    return list(entries.values())


# ------------------------------------------------------------------ PO files

def po_quote(s):
    s = s.replace("\\", "\\\\").replace('"', '\\"').replace("\t", "\\t")
    if "\n" in s:
        parts = s.split("\n")
        lines = [p + "\\n" for p in parts[:-1]] + ([parts[-1]] if parts[-1] else [])
        return '""\n' + "\n".join(f'"{l}"' for l in lines)
    return f'"{s}"'


def po_unquote(lines):
    out = []
    for l in lines:
        l = l.strip()
        assert l.startswith('"') and l.endswith('"'), l
        body, i = [], 1
        while i < len(l) - 1:
            c = l[i]
            if c == "\\":
                n = l[i + 1]
                body.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\"}.get(n, n))
                i += 2
            else:
                body.append(c)
                i += 1
        out.append("".join(body))
    return "".join(out)


def parse_po(text):
    """Returns (header_comment_lines, header_msgstr, entries). Entry: dict with ctx, id, plural, str (str or list), flags, comments."""
    entries, cur, field, header_comments = [], None, None, []
    raw = {}

    def flush():
        nonlocal cur
        if cur is not None and "msgid" in raw:
            e = {
                "ctx": po_unquote(raw.get("msgctxt", ['""'])),
                "id": po_unquote(raw["msgid"]),
                "plural": po_unquote(raw["msgid_plural"]) if "msgid_plural" in raw else None,
                "comments": cur["comments"],
                "obsolete": cur.get("obsolete", False),
            }
            if e["plural"] is not None:
                forms = sorted(k for k in raw if k.startswith("msgstr["))
                e["str"] = [po_unquote(raw[k]) for k in sorted(forms, key=lambda k: int(k[7:-1]))]
            else:
                e["str"] = po_unquote(raw.get("msgstr", ['""']))
            entries.append(e)
        cur = None
        raw.clear()

    for line in text.splitlines():
        s = line.strip()
        if not s:
            flush()
            continue
        obsolete = s.startswith("#~")
        if obsolete:
            s = s[2:].strip()
        if s.startswith("#") and not obsolete:
            if cur is None or "msgid" in raw:
                if cur is not None and "msgid" in raw:
                    flush()
                cur = {"comments": []}
            cur["comments"].append(line)
            continue
        if cur is None:
            cur = {"comments": []}
        if obsolete:
            cur["obsolete"] = True
        m = re.match(r'(msgctxt|msgid_plural|msgid|msgstr\[\d+\]|msgstr)\s+(".*")$', s)
        if m:
            field = m.group(1)
            raw[field] = [m.group(2)]
        elif s.startswith('"'):
            raw[field].append(s)
    flush()
    header = None
    for e in entries:
        if e["id"] == "" and e["ctx"] == "":
            header = e
    if header:
        entries.remove(header)
        header_comments = header["comments"]
    return header_comments, (header["str"] if header else ""), entries


def write_entry(out, e, msgstr, comments):
    for c in comments:
        out.append(c)
    if e.get("ctx"):
        out.append(f"msgctxt {po_quote(e['ctx'])}")
    out.append(f"msgid {po_quote(e['id'])}")
    if e.get("plural") is not None:
        out.append(f"msgid_plural {po_quote(e['plural'])}")
        for n, s in enumerate(msgstr):
            out.append(f"msgstr[{n}] {po_quote(s)}")
    else:
        out.append(f"msgstr {po_quote(msgstr)}")
    out.append("")


def has_format(e):
    return any("{" in s for s in [e["id"], e.get("plural") or ""])


def pot_text(entries):
    out = [
        "# Super Download Manager: strings of the window (sdm-ui).",
        "# Generated by tools/i18n/extract.py; do not edit by hand.",
        "#",
        'msgid ""',
        'msgstr ""',
        '"Project-Id-Version: sdm-ui\\n"',
        '"MIME-Version: 1.0\\n"',
        '"Content-Type: text/plain; charset=UTF-8\\n"',
        '"Content-Transfer-Encoding: 8bit\\n"',
        '"Plural-Forms: nplurals=2; plural=(n != 1);\\n"',
        "",
    ]
    for e in entries:
        comments = ["#: " + " ".join(e["refs"][:6])]
        if has_format(e):
            comments.append("#, sdm-format")
        write_entry(out, e, [""] * 2 if e["plural"] is not None else "", comments)
    return "\n".join(out)


def update_po(po_path, entries):
    """Merge the template into one catalog: keep translations, add new ids, drop unused ones."""
    text = po_path.read_text(encoding="utf-8")
    head_comments, head_str, old = parse_po(text)
    by_key = {(e["ctx"], e["id"]): e for e in old}
    nplurals = int(re.search(r"nplurals\s*=\s*(\d+)", head_str).group(1))
    out = list(head_comments)
    out.append('msgid ""')
    out.append("msgstr " + po_quote(head_str))
    out.append("")
    missing = 0
    for e in entries:
        o = by_key.get((e["ctx"], e["id"]))
        comments = [c for c in (o["comments"] if o else []) if c.startswith("# ") or c == "#" or c.startswith("#.")]
        comments.append("#: " + " ".join(e["refs"][:6]))
        if has_format(e):
            comments.append("#, sdm-format")
        if e["plural"] is not None:
            s = o["str"] if o and isinstance(o["str"], list) else []
            s = (s + [""] * nplurals)[:nplurals]
            missing += not all(s)
        else:
            s = o["str"] if o and isinstance(o["str"], str) else ""
            missing += not s
        write_entry(out, e, s, comments)
    po_path.write_text("\n".join(out), encoding="utf-8", newline="\n")
    return missing


def main():
    entries = collect()
    text = pot_text(entries)
    if "--check" in sys.argv:
        if not POT.exists() or POT.read_text(encoding="utf-8") != text:
            print("apps/sdm-ui/lang/sdm.pot is out of date: run python tools/i18n/extract.py --update")
            sys.exit(1)
        print("sdm.pot is up to date")
        return
    POT.parent.mkdir(parents=True, exist_ok=True)
    POT.write_text(text, encoding="utf-8", newline="\n")
    slint = sum(1 for e in entries if any(r.endswith(".slint", 0, r.rindex(":")) for r in e["refs"]))
    rust = sum(1 for e in entries if any(".rs:" in r for r in e["refs"]))
    print(f"{len(entries)} msgids ({slint} used in .slint, {rust} used in Rust) -> {POT.relative_to(ROOT)}")
    if "--update" in sys.argv:
        for po in sorted((UI / "lang").glob(f"*/LC_MESSAGES/{DOMAIN}.po")):
            missing = update_po(po, entries)
            print(f"  {po.relative_to(ROOT)}: {len(entries) - missing}/{len(entries)} translated")


if __name__ == "__main__":
    main()
