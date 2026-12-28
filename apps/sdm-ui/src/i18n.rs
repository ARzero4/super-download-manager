//! Translations of the strings built in Rust (status lines, summaries, file dialogs).
//!
//! The `.slint` strings use `@tr()` and catalogs that slint-build compiles into the binary.
//! This module reads the *same* `.po` files (embedded with `include_str!`), so one catalog
//! per language covers the whole window. See docs/TRANSLATING.md.
//!
//! * `tr("Text")` — translate one string.
//! * `trf!("Saved to {path}", path = p)` / `trf!("{} of {}", a, b)` — translate, then fill in
//!   placeholders: `{}` (next argument), `{0}` (by position), `{name}`; `{{` and `}}` are
//!   literal braces. The format is the one Slint's `@tr` uses.
//! * `trn!("{n} file", "{n} files", count)` — plural forms by the language's rule; `{n}` is the
//!   count. More arguments as in `trf!`.
//! * `n_!("Text")` — marks a literal for extraction only (tables translated later with `tr`).
//!
//! Missing or empty translations fall back to English.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A bundled language: folder name under `lang/` (also the Slint language name), its name in
/// its own language, and the catalog.
pub struct Language {
    pub code: &'static str,
    pub native: &'static str,
    po: &'static str,
}

macro_rules! lang {
    ($code:literal, $native:literal) => {
        Language { code: $code, native: $native, po: include_str!(concat!("../lang/", $code, "/LC_MESSAGES/sdm-ui.po")) }
    };
}

/// In the order of the Settings › Appearance › Language list (after "Follow Windows" and English).
pub const LANGUAGES: [Language; 10] = [
    lang!("de", "Deutsch"),
    lang!("es", "Español"),
    lang!("fr", "Français"),
    lang!("pt-BR", "Português (Brasil)"),
    lang!("ru", "Русский"),
    lang!("tr", "Türkçe"),
    lang!("ar", "العربية"),
    lang!("hi", "हिन्दी"),
    lang!("zh-CN", "简体中文"),
    lang!("ja", "日本語"),
];

/// Index into `LANGUAGES` + 1; 0 = English (the source strings). One for the process (the
/// network thread formats status lines too); per thread in tests, which run in parallel.
#[cfg(not(test))]
static CURRENT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
thread_local! {
    static CURRENT: AtomicUsize = const { AtomicUsize::new(0) };
}

fn current_index() -> usize {
    #[cfg(not(test))]
    return CURRENT.load(Ordering::Relaxed);
    #[cfg(test)]
    CURRENT.with(|c| c.load(Ordering::Relaxed))
}

fn store_index(i: usize) {
    #[cfg(not(test))]
    CURRENT.store(i, Ordering::Relaxed);
    #[cfg(test)]
    CURRENT.with(|c| c.store(i, Ordering::Relaxed));
}

#[derive(Default)]
struct Catalog {
    strings: HashMap<String, String>,
    plurals: HashMap<String, Vec<String>>,
}

fn catalogs() -> &'static [Catalog] {
    static C: OnceLock<Vec<Catalog>> = OnceLock::new();
    C.get_or_init(|| LANGUAGES.iter().map(|l| parse_po(l.po)).collect())
}

/// Use this language for Rust-built strings ("" or "en" = English). Returns false (and
/// switches to English) for a code that isn't bundled.
pub fn set_language(code: &str) -> bool {
    let idx = LANGUAGES.iter().position(|l| l.code == code);
    store_index(idx.map_or(0, |i| i + 1));
    idx.is_some() || code.is_empty() || code == "en"
}

/// The current language code ("en" for English).
pub fn language() -> &'static str {
    match current_index() {
        0 => "en",
        i => LANGUAGES[i - 1].code,
    }
}

fn current() -> Option<&'static Catalog> {
    match current_index() {
        0 => None,
        i => catalogs().get(i - 1),
    }
}

/// Translate one string (English if there is no translation).
pub fn tr(msgid: &str) -> String {
    current().and_then(|c| c.strings.get(msgid)).cloned().unwrap_or_else(|| msgid.to_string())
}

/// Plural form `n` of a message: the translation for the current language, or the English
/// singular/plural.
pub fn tr_plural(singular: &str, plural: &str, n: i64) -> String {
    let lang = language();
    if let Some(forms) = current().and_then(|c| c.plurals.get(singular))
        && let Some(s) = forms.get(plural_index(lang, n)).filter(|s| !s.is_empty())
    {
        return s.clone();
    }
    if n == 1 { singular.to_string() } else { plural.to_string() }
}

/// The plural-form index for a count; the same rules as the `Plural-Forms` headers of the
/// catalogs (a test checks that the form counts agree).
pub fn plural_index(lang: &str, n: i64) -> usize {
    let n = n.unsigned_abs();
    match lang {
        "ja" | "zh-CN" => 0,
        "fr" | "pt-BR" => usize::from(n > 1),
        "ru" => {
            if n % 10 == 1 && n % 100 != 11 {
                0
            } else if (2..=4).contains(&(n % 10)) && !(10..20).contains(&(n % 100)) {
                1
            } else {
                2
            }
        }
        "ar" => match n {
            0 => 0,
            1 => 1,
            2 => 2,
            _ if (3..=10).contains(&(n % 100)) => 3,
            _ if n % 100 >= 11 => 4,
            _ => 5,
        },
        _ => usize::from(n != 1),
    }
}

/// Fill in `{}`, `{0}` and `{name}` placeholders; `{{`/`}}` are literal braces. An unknown
/// placeholder is left as it is.
pub fn format(fmt: &str, positional: &[String], named: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(fmt.len() + 16);
    let mut next = 0;
    let mut rest = fmt;
    while let Some(p) = rest.find(['{', '}']) {
        out.push_str(&rest[..p]);
        let tail = &rest[p..];
        if tail.starts_with("{{") || tail.starts_with("}}") {
            out.push_str(&tail[..1]);
            rest = &tail[2..];
            continue;
        }
        if let Some(after) = tail.strip_prefix('}') {
            out.push('}');
            rest = after;
            continue;
        }
        let Some(end) = tail.find('}') else {
            out.push_str(tail);
            return out;
        };
        let name = tail[1..end].trim();
        let value = if name.is_empty() {
            next += 1;
            positional.get(next - 1)
        } else if let Ok(i) = name.parse::<usize>() {
            positional.get(i)
        } else {
            named.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
        };
        match value {
            Some(v) => out.push_str(v),
            None => out.push_str(&tail[..=end]),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The placeholders of a format string, sorted (`{}` counted as "{}"), for consistency checks.
#[cfg(test)]
pub fn placeholders(fmt: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut rest = fmt;
    while let Some(p) = rest.find(['{', '}']) {
        let tail = &rest[p..];
        if tail.starts_with("{{") || tail.starts_with("}}") {
            rest = &tail[2..];
            continue;
        }
        if let Some(after) = tail.strip_prefix('}') {
            v.push("}".to_string());
            rest = after;
            continue;
        }
        match tail.find('}') {
            Some(end) => {
                v.push(tail[..=end].to_string());
                rest = &tail[end + 1..];
            }
            None => {
                v.push("{".to_string());
                break;
            }
        }
    }
    v.sort();
    v
}

/// Translate and format: `trf!("Saved to {path}", path = p)` or `trf!("{} of {}", a, b)`.
macro_rules! trf {
    ($msg:literal, $($name:ident = $val:expr),+ $(,)?) => {
        $crate::i18n::format(&$crate::i18n::tr($msg), &[], &[$((stringify!($name), ::std::string::ToString::to_string(&$val))),+])
    };
    ($msg:literal, $($val:expr),+ $(,)?) => {
        $crate::i18n::format(&$crate::i18n::tr($msg), &[$(::std::string::ToString::to_string(&$val)),+], &[])
    };
}

/// Plural: `trn!("{n} file", "{n} files", count)`, plus `name = value` arguments.
macro_rules! trn {
    ($one:literal, $many:literal, $n:expr $(, $name:ident = $val:expr)* $(,)?) => {{
        let n = ($n) as i64;
        $crate::i18n::format(
            &$crate::i18n::tr_plural($one, $many, n),
            &[],
            &[("n", n.to_string()) $(, (stringify!($name), ::std::string::ToString::to_string(&$val)))*],
        )
    }};
}

/// Marks a literal for extraction; translate it where it is shown with `tr`.
macro_rules! n_ {
    ($msg:literal) => {
        $msg
    };
}

pub(crate) use {n_, trf, trn};

// ------------------------------------------------------------------ .po parsing

fn unquote(line: &str) -> Option<String> {
    let body = line.trim().strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// One catalog entry as written (forms in file order: `msgstr[0]`, `msgstr[1]`, …).
#[derive(Default)]
struct Entry {
    ctx: Option<String>,
    id: Option<String>,
    plural: Option<String>,
    str: Option<String>,
    forms: Vec<(usize, String)>,
    fuzzy: bool,
    obsolete: bool,
}

/// Which field a continuation line ("...") belongs to.
enum Field {
    None,
    Ctx,
    Id,
    Plural,
    Str,
    Form(usize),
}

fn commit(cat: &mut Catalog, e: Entry) {
    // Like the Slint compiler: no fuzzy, obsolete, empty or context-bound entries.
    let Some(id) = e.id.filter(|id| !id.is_empty()) else { return };
    if e.fuzzy || e.obsolete || e.ctx.is_some() {
        return;
    }
    if e.plural.is_some() {
        let mut forms = e.forms;
        forms.sort_by_key(|f| f.0);
        let forms: Vec<String> = forms.into_iter().map(|f| f.1).collect();
        if forms.iter().any(|f| !f.is_empty()) {
            cat.plurals.insert(id, forms);
        }
    } else if let Some(s) = e.str.filter(|s| !s.is_empty()) {
        cat.strings.insert(id, s);
    }
}

fn parse_po(text: &str) -> Catalog {
    let mut cat = Catalog::default();
    for e in parse_entries(text) {
        commit(&mut cat, e);
    }
    cat
}

fn parse_entries(text: &str) -> Vec<Entry> {
    let mut all = Vec::new();
    let mut e = Entry::default();
    let mut field = Field::None;
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            all.push(std::mem::take(&mut e));
            field = Field::None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#~") {
            e.obsolete = true;
            line = rest.trim();
        } else if let Some(flags) = line.strip_prefix("#,") {
            e.fuzzy |= flags.split(',').any(|f| f.trim() == "fuzzy");
            continue;
        } else if line.starts_with('#') {
            continue;
        }
        if line.starts_with('"') {
            let s = unquote(line).unwrap_or_default();
            let target = match field {
                Field::Ctx => e.ctx.as_mut(),
                Field::Id => e.id.as_mut(),
                Field::Plural => e.plural.as_mut(),
                Field::Str => e.str.as_mut(),
                Field::Form(i) => e.forms.iter_mut().find(|f| f.0 == i).map(|f| &mut f.1),
                Field::None => None,
            };
            if let Some(t) = target {
                t.push_str(&s);
            }
            continue;
        }
        let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let value = unquote(value).unwrap_or_default();
        // A new msgctxt/msgid after a msgstr starts the next entry (no blank line between).
        if matches!(key, "msgctxt" | "msgid") && (e.str.is_some() || !e.forms.is_empty()) {
            all.push(std::mem::take(&mut e));
        }
        field = match key {
            "msgctxt" => {
                e.ctx = Some(value);
                Field::Ctx
            }
            "msgid" => {
                e.id = Some(value);
                Field::Id
            }
            "msgid_plural" => {
                e.plural = Some(value);
                Field::Plural
            }
            "msgstr" => {
                e.str = Some(value);
                Field::Str
            }
            k => match k.strip_prefix("msgstr[").and_then(|r| r.strip_suffix(']')).and_then(|n| n.parse().ok()) {
                Some(i) => {
                    e.forms.push((i, value));
                    Field::Form(i)
                }
                None => Field::None,
            },
        };
    }
    all.push(e);
    all
}

// ------------------------------------------------------------------ language choice

/// Settings › Appearance › Language: index 0 = follow Windows, 1 = English, 2.. = `LANGUAGES`.
pub fn choice_codes() -> Vec<&'static str> {
    let mut v = vec!["", "en"];
    v.extend(LANGUAGES.iter().map(|l| l.code));
    v
}

/// The names shown in that list; "Follow Windows" is translated, the rest are in their own language.
pub fn choice_labels() -> Vec<String> {
    let mut v = vec![tr("Follow Windows"), "English".to_string()];
    v.extend(LANGUAGES.iter().map(|l| l.native.to_string()));
    v
}

/// The closest bundled language for a BCP-47 tag such as "de-AT", "pt-PT", "zh-Hans-CN" or
/// "zh-TW"; "en" when there is none.
pub fn closest(tag: &str) -> &'static str {
    let tag = tag.replace('_', "-").to_ascii_lowercase();
    let base = tag.split('-').next().unwrap_or("");
    if let Some(l) = LANGUAGES.iter().find(|l| l.code.eq_ignore_ascii_case(&tag)) {
        return l.code;
    }
    match base {
        // Only Simplified Chinese is bundled: Traditional (TW, HK, MO, Hant) users read it,
        // which beats English for most of them.
        "zh" => "zh-CN",
        // Any Portuguese → Brazilian Portuguese.
        "pt" => "pt-BR",
        b => LANGUAGES.iter().find(|l| l.code.split('-').next() == Some(b)).map_or("en", |l| l.code),
    }
}

/// The user's Windows display language, as a BCP-47 tag list in preference order.
#[cfg(windows)]
pub fn windows_ui_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: first call asks for the buffer size only.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len) } == 0 || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: buf holds `len` u16s as the first call asked.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) } == 0 {
        return Vec::new();
    }
    // A double-NUL-terminated list of NUL-separated names.
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

#[cfg(not(windows))]
pub fn windows_ui_languages() -> Vec<String> {
    std::env::var("LANG").map(|l| vec![l.split('.').next().unwrap_or("").to_string()]).unwrap_or_default()
}

/// "Follow Windows": the first preferred display language we have, else English. English
/// counts as one we have: `["en-US", "de-DE"]` is English, `["nl-NL", "de-DE"]` German.
pub fn system_language() -> &'static str {
    first_known(&windows_ui_languages())
}

fn first_known(tags: &[String]) -> &'static str {
    tags.iter()
        .find_map(|t| {
            let base = t.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
            if base == "en" {
                return Some("en");
            }
            Some(closest(t)).filter(|c| *c != "en")
        })
        .unwrap_or("en")
}

/// The language for a stored choice ("" = follow Windows).
pub fn resolve(choice: &str) -> &'static str {
    if choice.is_empty() {
        return system_language();
    }
    match LANGUAGES.iter().find(|l| l.code == choice) {
        Some(l) => l.code,
        None => "en",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POT: &str = include_str!("../lang/sdm.pot");

    fn header(po: &str, key: &str) -> String {
        let h = parse_entries(po).into_iter().find(|e| e.id.as_deref() == Some("")).and_then(|e| e.str).unwrap_or_default();
        h.lines().find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string())).unwrap_or_default()
    }

    /// Evaluates a gettext `plural=` C expression (enough of C for the usual rules).
    fn eval_plural(expr: &str, n: i64) -> i64 {
        struct P<'a> {
            s: &'a [u8],
            i: usize,
            n: i64,
        }
        impl P<'_> {
            fn ws(&mut self) {
                while self.i < self.s.len() && self.s[self.i] == b' ' {
                    self.i += 1;
                }
            }
            fn eat(&mut self, t: &str) -> bool {
                self.ws();
                if self.s[self.i..].starts_with(t.as_bytes()) {
                    self.i += t.len();
                    true
                } else {
                    false
                }
            }
            fn ternary(&mut self) -> i64 {
                let c = self.or();
                if self.eat("?") {
                    let a = self.ternary();
                    assert!(self.eat(":"));
                    let b = self.ternary();
                    if c != 0 { a } else { b }
                } else {
                    c
                }
            }
            fn or(&mut self) -> i64 {
                let mut v = self.and();
                while self.eat("||") {
                    let r = self.and();
                    v = i64::from(v != 0 || r != 0);
                }
                v
            }
            fn and(&mut self) -> i64 {
                let mut v = self.cmp();
                while self.eat("&&") {
                    let r = self.cmp();
                    v = i64::from(v != 0 && r != 0);
                }
                v
            }
            fn cmp(&mut self) -> i64 {
                let v = self.modulo();
                for (op, f) in [
                    ("==", (|a, b| a == b) as fn(i64, i64) -> bool),
                    ("!=", |a, b| a != b),
                    ("<=", |a, b| a <= b),
                    (">=", |a, b| a >= b),
                    ("<", |a, b| a < b),
                    (">", |a, b| a > b),
                ] {
                    if self.eat(op) {
                        let r = self.modulo();
                        return i64::from(f(v, r));
                    }
                }
                v
            }
            fn modulo(&mut self) -> i64 {
                let mut v = self.atom();
                while self.eat("%") {
                    v %= self.atom();
                }
                v
            }
            fn atom(&mut self) -> i64 {
                if self.eat("(") {
                    let v = self.ternary();
                    assert!(self.eat(")"));
                    return v;
                }
                if self.eat("n") {
                    return self.n;
                }
                self.ws();
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i]).unwrap().parse().expect("number")
            }
        }
        P { s: expr.as_bytes(), i: 0, n }.ternary()
    }

    fn plural_header(po: &str) -> (usize, String) {
        let pf = header(po, "Plural-Forms:");
        let mut nplurals = 0;
        let mut expr = String::new();
        for part in pf.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k.trim() {
                    "nplurals" => nplurals = v.trim().parse().unwrap(),
                    "plural" => expr = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        (nplurals, expr)
    }

    #[test]
    fn every_language_loads_and_translates_known_strings() {
        for l in &LANGUAGES {
            let c = parse_po(l.po);
            assert!(c.strings.len() > 300, "{}: only {} strings", l.code, c.strings.len());
            assert!(header(l.po, "Language:").replace('_', "-") == l.code, "{}: Language header", l.code);
        }
        set_language("de");
        assert_eq!(language(), "de");
        assert_eq!(tr("Settings"), "Einstellungen");
        assert_eq!(tr("No such message"), "No such message", "unknown ids fall back to English");
        set_language("ja");
        assert_ne!(tr("Settings"), "Settings");
        assert!(!set_language("xx"));
        assert_eq!(language(), "en");
        assert_eq!(tr("Settings"), "Settings");
    }

    #[test]
    fn formatting_and_plurals() {
        assert_eq!(format("{} of {}", &["a".into(), "b".into()], &[]), "a of b");
        assert_eq!(format("{1} before {0}", &["a".into(), "b".into()], &[]), "b before a");
        assert_eq!(format("{host}: {{name}} {x}", &[], &[("host", "h".into())]), "h: {name} {x}");
        set_language("en");
        assert_eq!(trn!("{n} file", "{n} files", 1), "1 file");
        assert_eq!(trn!("{n} file", "{n} files", 3), "3 files");
        assert_eq!(trf!("Saved to {}", "C:\\x"), "Saved to C:\\x");
        set_language("ru");
        // 1 / 2..4 / 5..20 take different forms in Russian.
        let forms: Vec<String> = [1, 3, 5, 21, 22, 25].iter().map(|n| trn!("Added {n} download", "Added {n} downloads", *n)).collect();
        assert_ne!(forms[0], forms[1]);
        assert_ne!(forms[1], forms[2]);
        assert_eq!(forms[0].replace('1', "21"), forms[3]);
        assert!(forms.iter().all(|f| !f.contains("{n}")), "{forms:?}");
        set_language("en");
    }

    #[test]
    fn plural_rules_match_the_catalog_headers() {
        for l in &LANGUAGES {
            let (nplurals, expr) = plural_header(l.po);
            assert!(nplurals >= 1 && !expr.is_empty(), "{}: Plural-Forms header", l.code);
            for n in 0..=250 {
                let want = eval_plural(&expr, n) as usize;
                assert_eq!(plural_index(l.code, n), want, "{}: n = {n}", l.code);
                assert!(want < nplurals, "{}: form {want} of {nplurals}", l.code);
            }
            for e in parse_entries(l.po).into_iter().filter(|e| e.plural.is_some() && !e.obsolete) {
                assert_eq!(e.forms.len(), nplurals, "{}: {:?} needs {nplurals} forms", l.code, e.id);
            }
        }
    }

    /// Every translation keeps the placeholders of its source text, so `@tr` / `trf!` fill
    /// in the same values ({n} may be left out of a plural form, as in "one file").
    #[test]
    fn translations_keep_the_placeholders() {
        let mut bad = Vec::new();
        for l in &LANGUAGES {
            for e in parse_entries(l.po) {
                let Some(id) = e.id.as_deref().filter(|id| !id.is_empty()) else { continue };
                let src = placeholders(id);
                let strip = |v: Vec<String>| v.into_iter().filter(|p| p != "{n}").collect::<Vec<_>>();
                if let Some(pl) = &e.plural {
                    let src_pl = placeholders(pl);
                    for (_, f) in e.forms.iter().filter(|f| !f.1.is_empty()) {
                        let got = placeholders(f);
                        if got != src && got != src_pl && strip(got.clone()) != strip(src.clone()) {
                            bad.push(format!("{}: {id:?} -> {f:?}: {got:?} vs {src:?}", l.code));
                        }
                    }
                } else if let Some(s) = e.str.as_deref().filter(|s| !s.is_empty())
                    && placeholders(s) != src
                {
                    bad.push(format!("{}: {id:?} -> {s:?}", l.code));
                }
            }
        }
        assert!(bad.is_empty(), "placeholders differ:\n{}", bad.join("\n"));
    }

    /// The template lists every msgid; each catalog must have an entry for each (missing ones
    /// would silently stay English: run `python tools/i18n/extract.py --update`).
    #[test]
    fn every_template_msgid_is_in_every_catalog() {
        let key = |e: &Entry| (e.ctx.clone().unwrap_or_default(), e.id.clone().unwrap_or_default());
        let template: Vec<(String, String)> = parse_entries(POT).iter().filter(|e| e.id.as_deref().is_some_and(|i| !i.is_empty())).map(key).collect();
        assert!(template.len() > 500, "template has {} entries", template.len());
        let mut missing = Vec::new();
        for l in &LANGUAGES {
            let entries = parse_entries(l.po);
            let have: HashMap<(String, String), &Entry> = entries.iter().filter(|e| !e.obsolete).map(|e| (key(e), e)).collect();
            let mut untranslated = 0;
            for k in &template {
                match have.get(k) {
                    None => missing.push(format!("{}: {:?}", l.code, k.1)),
                    Some(e) if e.fuzzy || e.str.as_deref() == Some("") || e.forms.iter().any(|f| f.1.is_empty()) => untranslated += 1,
                    Some(_) => {}
                }
            }
            if untranslated > 0 {
                eprintln!("{}: {untranslated} of {} entries not translated yet (shown in English)", l.code, template.len());
            }
        }
        assert!(missing.is_empty(), "msgids missing from catalogs:\n{}", missing.join("\n"));
    }

    #[test]
    fn follow_windows_takes_the_first_language_we_have() {
        let v = |t: &[&str]| first_known(&t.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(v(&["en-US", "de-DE"]), "en");
        assert_eq!(v(&["nl-NL", "de-DE"]), "de");
        assert_eq!(v(&["fr-CA"]), "fr");
        assert_eq!(v(&["nl-NL"]), "en");
        assert_eq!(v(&[]), "en");
    }

    #[test]
    fn closest_language_for_windows_tags() {
        assert_eq!(closest("de-AT"), "de");
        assert_eq!(closest("pt-PT"), "pt-BR");
        assert_eq!(closest("pt-BR"), "pt-BR");
        assert_eq!(closest("zh-TW"), "zh-CN");
        assert_eq!(closest("zh-Hans-CN"), "zh-CN");
        assert_eq!(closest("es-MX"), "es");
        assert_eq!(closest("ar-SA"), "ar");
        assert_eq!(closest("en-US"), "en");
        assert_eq!(closest("sr-Latn-RS"), "en");
        assert_eq!(resolve("fr"), "fr");
        assert_eq!(resolve("en"), "en");
        assert_eq!(choice_codes().len(), choice_labels().len());
    }
}
