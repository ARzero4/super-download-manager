//! Download rules (Packagizer-style) and file-name templates.
//!
//! Pure and deterministic: callers pass what is known about a download and the
//! current time; nothing here touches the network or the disk.
//!
//! Matching: every set condition must hold. A condition on something not yet known
//! (name, size, MIME type) does not match; the manager evaluates again once a probe
//! has learned it. All matching rules apply in order, later ones overriding earlier
//! ones, until a matching rule has `stop` set.

use chrono::{DateTime, TimeZone};
use regex::{Regex, RegexBuilder};
use sdm_proto::{PostAction, Rule, RuleOutcome};
use std::fmt::Write as _;

/// Everything a rule can look at.
#[derive(Debug, Clone, Default)]
pub struct Input<'a> {
    pub url: &'a str,
    /// File name, if known (from the URL, Content-Disposition or the user).
    pub name: Option<&'a str>,
    pub size: Option<u64>,
    pub mime: Option<&'a str>,
    pub source: Option<&'a str>,
    pub referrer: Option<&'a str>,
    pub kind: &'a str,
    pub category: &'a str,
    pub title: Option<&'a str>,
}

/// Compiled-pattern limits: user patterns must stay small (the `regex` crate is
/// linear-time, so there is no catastrophic backtracking either way).
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Compiled patterns, so rules aren't recompiled for every download they are checked
/// against. Keyed by kind (regex or glob) and pattern; cleared when it grows large.
type Compiled = std::collections::HashMap<(bool, String), Result<Regex, String>>;
static COMPILED: std::sync::Mutex<Option<Compiled>> = std::sync::Mutex::new(None);
const COMPILED_MAX: usize = 512;

fn cached(glob: bool, pattern: &str, compile: impl FnOnce(&str) -> Result<Regex, String>) -> Result<Regex, String> {
    let key = (glob, pattern.to_string());
    if let Some(r) = COMPILED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)) {
        return r.clone();
    }
    let r = compile(pattern);
    let mut g = COMPILED.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    if m.len() >= COMPILED_MAX {
        m.clear();
    }
    m.insert(key, r.clone());
    r
}

fn regex(pattern: &str) -> Result<Regex, String> {
    cached(false, pattern, compile_regex)
}

fn compile_regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid pattern {pattern:?}: {e}"))
}

/// `;`-separated globs (`*`, `?`), case-insensitive, matching the whole text.
fn glob_regex(globs: &str) -> Result<Regex, String> {
    cached(true, globs, compile_glob)
}

fn compile_glob(globs: &str) -> Result<Regex, String> {
    let alts: Vec<String> = globs
        .split(';')
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(|g| {
            let mut r = String::new();
            for c in g.chars() {
                match c {
                    '*' => r.push_str(".*"),
                    '?' => r.push('.'),
                    c => r.push_str(&regex::escape(&c.to_string())),
                }
            }
            r
        })
        .collect();
    if alts.is_empty() {
        return Err("empty pattern".into());
    }
    compile_regex(&format!("^(?:{})$", alts.join("|")))
}

/// Host of a URL without credentials, port or a leading `www.`.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split_inclusive(']').next().unwrap_or(host)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    host.to_ascii_lowercase()
}

fn bare_host(url: &str) -> String {
    let h = host_of(url);
    h.strip_prefix("www.").map(str::to_string).unwrap_or(h)
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && !ext.contains(' ') && ext.len() <= 10 => (stem, ext),
        _ => (name, ""),
    }
}

/// Check a rule up front so the editor can report problems before saving.
pub fn validate(rule: &Rule) -> Result<(), String> {
    let w = &rule.when;
    if let Some(p) = non_empty(&w.url) {
        regex(p)?;
    }
    if let Some(p) = non_empty(&w.referrer) {
        regex(p)?;
    }
    if let Some(g) = non_empty(&w.host) {
        glob_regex(g)?;
    }
    if let Some(g) = non_empty(&w.name) {
        glob_regex(g)?;
    }
    if let (Some(a), Some(b)) = (w.min_size, w.max_size)
        && a > b
    {
        return Err("minimum size is larger than maximum size".into());
    }
    let t = &rule.then;
    let probe = Input { url: "https://example.com/a/file.zip", name: Some("file.zip"), kind: "http", category: "Compressed", ..Default::default() };
    let now = chrono::Local::now();
    if let Some(f) = non_empty(&t.folder) {
        render(f, &probe, &now)?;
    }
    if let Some(r) = non_empty(&t.rename) {
        render(r, &probe, &now)?;
    }
    for (pat, _) in &t.replace {
        regex(pat)?;
    }
    for action in &t.post {
        match action {
            PostAction::Move { folder } | PostAction::Copy { folder } => {
                if folder.trim().is_empty() {
                    return Err("give a folder to move or copy to".into());
                }
                render(folder, &probe, &now)?;
            }
            PostAction::Run { program, .. } if program.trim().is_empty() => return Err("give the program to run".into()),
            PostAction::Webhook { url } => {
                let u = url.trim();
                if !(u.starts_with("http://") || u.starts_with("https://")) || u.len() < 10 {
                    return Err("a webhook address must start with http:// or https://".into());
                }
            }
            _ => {}
        }
    }
    if let Some(d) = non_empty(&t.on_duplicate)
        && !matches!(d, "ask" | "skip" | "resume" | "overwrite" | "rename")
    {
        return Err(format!("unknown duplicate policy {d:?}"));
    }
    for (k, _) in &t.headers {
        if k.is_empty() || k.chars().any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
            return Err(format!("invalid header name {k:?}"));
        }
    }
    Ok(())
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Does the rule match? `None` = it might, once the missing details are known.
fn matches(rule: &Rule, i: &Input) -> Option<bool> {
    let w = &rule.when;
    let mut unknown = false;
    if let Some(p) = non_empty(&w.url)
        && !regex(p).is_ok_and(|r| r.is_match(i.url))
    {
        return Some(false);
    }
    if let Some(p) = non_empty(&w.referrer)
        && !(i.referrer.is_some_and(|r| regex(p).is_ok_and(|re| re.is_match(r))))
    {
        return Some(false);
    }
    if let Some(g) = non_empty(&w.host) {
        let host = host_of(i.url);
        let bare = bare_host(i.url);
        if !glob_regex(g).is_ok_and(|r| r.is_match(&host) || r.is_match(&bare)) {
            return Some(false);
        }
    }
    if let Some(s) = non_empty(&w.source)
        && !i.source.is_some_and(|x| x.eq_ignore_ascii_case(s))
    {
        return Some(false);
    }
    if let Some(k) = non_empty(&w.kind)
        && !i.kind.eq_ignore_ascii_case(k)
    {
        return Some(false);
    }
    if let Some(g) = non_empty(&w.name) {
        match i.name.filter(|n| !n.is_empty()) {
            Some(n) if glob_regex(g).is_ok_and(|r| r.is_match(n)) => {}
            Some(_) => return Some(false),
            None => unknown = true,
        }
    }
    if w.min_size.is_some() || w.max_size.is_some() {
        match i.size {
            Some(sz) => {
                if w.min_size.is_some_and(|m| sz < m) || w.max_size.is_some_and(|m| sz > m) {
                    return Some(false);
                }
            }
            None => unknown = true,
        }
    }
    if let Some(m) = non_empty(&w.mime) {
        match i.mime {
            Some(have) => {
                let have = have.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                if !m.split(';').map(|x| x.trim().to_ascii_lowercase()).any(|x| !x.is_empty() && have.starts_with(&x)) {
                    return Some(false);
                }
            }
            None => unknown = true,
        }
    }
    if unknown { None } else { Some(true) }
}

/// Would any enabled rule change its verdict once the name/size/type are known?
/// (The manager then probes before starting a download.)
pub fn needs_details(rules: &[Rule]) -> bool {
    rules.iter().filter(|r| r.enabled).any(|r| {
        let w = &r.when;
        non_empty(&w.name).is_some()
            || w.min_size.is_some()
            || w.max_size.is_some()
            || non_empty(&w.mime).is_some()
            || non_empty(&r.then.rename).is_some()
            || !r.then.replace.is_empty()
            || r.then.folder.as_deref().is_some_and(|f| placeholders(f).any(|k| matches!(k, "name" | "ext" | "filename" | "title")))
    })
}

/// Placeholder names in a template, as [`render`] reads them (`{ name }` = `{name}`,
/// `{date:%Y}` = `date`, `{{` is a literal brace).
fn placeholders(template: &str) -> impl Iterator<Item = &str> {
    let mut rest = template;
    std::iter::from_fn(move || {
        loop {
            let i = rest.find('{')?;
            if rest[i + 1..].starts_with('{') {
                rest = &rest[i + 2..];
                continue;
            }
            let after = &rest[i + 1..];
            let end = after.find('}')?;
            let token = &after[..end];
            rest = &after[end + 1..];
            return Some(token.split(':').next().unwrap_or("").trim());
        }
    })
}

/// A value put into a template (a name, title, host…) is one path component: it can't
/// add folders, a drive or a network share to the folder a rule names.
fn component(v: &str) -> String {
    v.chars().map(|c| if matches!(c, '/' | '\\' | ':') { '_' } else { c }).collect()
}

/// Apply the rules to a download.
pub fn evaluate<Tz: TimeZone>(rules: &[Rule], input: &Input, now: &DateTime<Tz>) -> RuleOutcome
where
    Tz::Offset: std::fmt::Display,
{
    let mut out = RuleOutcome::default();
    let mut category = input.category.to_string();
    let mut name: Option<String> = input.name.map(str::to_string);
    for rule in rules.iter().filter(|r| r.enabled) {
        let cur = Input { category: &category, name: name.as_deref().or(input.name), ..input.clone() };
        if matches(rule, &cur) != Some(true) {
            continue;
        }
        out.matched.push(if rule.name.is_empty() { "(unnamed rule)".into() } else { rule.name.clone() });
        let t = &rule.then;
        if let Some(c) = non_empty(&t.category) {
            category = c.to_string();
            out.category = Some(category.clone());
        }
        let cur = Input { category: &category, name: name.as_deref(), ..input.clone() };
        if let Some(f) = non_empty(&t.folder)
            && let Ok(folder) = render(f, &cur, now)
        {
            out.folder = Some(clean_folder(&folder));
        }
        if let Some(r) = non_empty(&t.rename)
            && cur.name.is_some()
            && let Ok(n) = render(r, &cur, now)
        {
            name = Some(n);
        }
        if let Some(n) = name.as_mut() {
            for (pat, with) in &t.replace {
                if let Ok(re) = regex(pat) {
                    *n = re.replace_all(n, with.as_str()).into_owned();
                }
            }
        }
        if t.start_paused.is_some() {
            out.start_paused = t.start_paused;
        }
        if let Some(ua) = non_empty(&t.user_agent) {
            set_header(&mut out.headers, "User-Agent", ua);
        }
        for (k, v) in &t.headers {
            set_header(&mut out.headers, k, v);
        }
        if let Some(d) = non_empty(&t.on_duplicate) {
            out.on_duplicate = Some(d.to_string());
        }
        if let Some(q) = non_empty(&t.queue) {
            out.queue = Some(q.to_string());
        }
        for a in &t.post {
            if !out.post.contains(a) {
                out.post.push(a.clone());
            }
        }
        if rule.stop {
            break;
        }
    }
    if name.as_deref() != input.name {
        out.file_name = name.map(|n| clean_name(&n)).filter(|n| !n.is_empty());
    }
    out
}

fn set_header(h: &mut Vec<(String, String)>, k: &str, v: &str) {
    h.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
    h.push((k.to_string(), v.to_string()));
}

/// Make a rendered name usable on Windows: no reserved characters or trailing dots/spaces.
pub fn clean_name(n: &str) -> String {
    let s: String = n
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() { '_' } else { c })
        .collect();
    let s = s.trim().trim_end_matches(['.', ' ']).to_string();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) { format!("_{s}") } else { s }
}

/// Clean each component of a folder template result; drop `.`/`..` so a rendered
/// value can never climb out of the download folder. A drive (`D:`) or leading
/// separator is kept (absolute paths are allowed in rules the user writes).
pub fn clean_folder(f: &str) -> String {
    let f = f.replace('/', "\\");
    let (prefix, rest) = if f.len() >= 2 && f.as_bytes()[1] == b':' && f.as_bytes()[0].is_ascii_alphabetic() {
        (f[..2].to_string() + "\\", f[2..].trim_start_matches('\\').to_string())
    } else if let Some(r) = f.strip_prefix("\\\\") {
        ("\\\\".to_string(), r.to_string())
    } else {
        (String::new(), f.trim_start_matches('\\').to_string())
    };
    let parts: Vec<String> = rest
        .split('\\')
        .map(clean_name)
        .filter(|p| !p.is_empty() && p != "." && p != "..")
        .collect();
    format!("{prefix}{}", parts.join("\\"))
}

/// Render a template. Placeholders: `{name}` (without extension), `{ext}`,
/// `{filename}`, `{host}` (without `www.`), `{category}`, `{title}`, `{kind}`,
/// `{date}` (YYYY-MM-DD) and `{date:FORMAT}` (strftime, e.g. `%Y/%m`). `{{` and `}}`
/// are literal braces. Values never contain `/`, `\` or `:` (they become `_`), so only
/// the template's own text and date format can make folders.
pub fn render<Tz: TimeZone>(template: &str, i: &Input, now: &DateTime<Tz>) -> Result<String, String>
where
    Tz::Offset: std::fmt::Display,
{
    let full = i.name.unwrap_or("");
    let (stem, ext) = split_name(full);
    let mut out = String::new();
    let mut chars = template.char_indices().peekable();
    while let Some((pos, c)) = chars.next() {
        match c {
            '{' if chars.peek().map(|&(_, c)| c) == Some('{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek().map(|&(_, c)| c) == Some('}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let rest = &template[pos + 1..];
                let end = rest.find('}').ok_or_else(|| format!("unclosed {{ in {template:?}"))?;
                let token = &rest[..end];
                for _ in 0..token.chars().count() + 1 {
                    chars.next();
                }
                let (key, arg) = token.split_once(':').map_or((token, None), |(k, a)| (k, Some(a)));
                match key.trim() {
                    "name" => out.push_str(&component(stem)),
                    "ext" => out.push_str(&component(ext)),
                    "filename" => out.push_str(&component(full)),
                    "host" => out.push_str(&component(&bare_host(i.url))),
                    "category" => out.push_str(&component(i.category)),
                    "title" => out.push_str(&component(i.title.unwrap_or(stem))),
                    "kind" => out.push_str(&component(i.kind)),
                    "date" => {
                        let fmt = arg.unwrap_or("%Y-%m-%d");
                        if chrono::format::StrftimeItems::new(fmt).any(|it| matches!(it, chrono::format::Item::Error)) {
                            return Err(format!("invalid date format {fmt:?}"));
                        }
                        write!(out, "{}", now.format(fmt)).map_err(|_| format!("invalid date format {fmt:?}"))?;
                    }
                    other => return Err(format!("unknown placeholder {{{other}}}")),
                }
            }
            '}' => return Err(format!("unmatched }} in {template:?}")),
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
