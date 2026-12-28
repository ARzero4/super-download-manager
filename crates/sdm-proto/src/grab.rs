//! The Link Grabber: a list of links (from a page, the clipboard, a paste or a file) that
//! the user filters and picks from before anything is added.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Links offered to the user in the Link Grabber dialog.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Grab {
    /// Set by the service.
    pub id: u64,
    /// The page the links came from (sent as Referer).
    pub page: Option<String>,
    pub title: Option<String>,
    /// "browser", "clipboard" or "ui".
    pub source: String,
    pub links: Vec<GrabLink>,
    /// Cookie header per origin ("https://host" or "https://host:port").
    pub cookies: BTreeMap<String, String>,
    pub user_agent: Option<String>,
    /// While the source is still collecting links (a site crawl): what it is doing.
    /// More links follow in [`crate::Event::GrabMore`]. None = the list is complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GrabLink {
    pub url: String,
    /// The link's text on the page.
    pub text: String,
    /// A file name the page gives for the link (`#fragment` or link text), if any.
    pub name: Option<String>,
    /// "link", "media" (a video page, saved with yt-dlp) or "text" (a URL written as
    /// plain text on the page).
    pub kind: String,
    /// Size the source already knows (e.g. a model hub's file list); such links are not
    /// checked online.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Expected checksum (`sha256:<hex>`), verified before the file is finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Links with the same group are listed as one row (e.g. the parts of one GGUF
    /// quantisation, named "Q4_K_M").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Checked when the dialog opens; None = the dialog decides by file type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    /// Sub-folder (relative, `/`-separated) of the chosen folder to save into, e.g. a
    /// model's name and the file's folder in the repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// What the online check found for one link.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GrabInfo {
    pub index: usize,
    /// "file", "page" (a web page, e.g. a file host's download page), "check" (a
    /// browser check), "offline" (404/410) or "error".
    pub state: String,
    pub size: Option<u64>,
    /// The server's name for the file.
    pub name: Option<String>,
    pub note: Option<String>,
}

/// The user's choice in the dialog.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GrabAdd {
    pub id: u64,
    /// Indices into `Grab::links`.
    pub indices: Vec<usize>,
    pub folder: Option<String>,
    pub start: bool,
    /// Extract archives (and multi-part sets once complete) when they finish.
    pub extract: bool,
    pub queue: Option<String>,
}

/// Most link hops a site crawl follows from its start page.
pub const CRAWL_MAX_DEPTH: u32 = 5;
/// Most pages one site crawl reads.
pub const CRAWL_MAX_PAGES: usize = 2000;

/// What a site crawl (Site Grabber) reads and which of the files it finds are offered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrawlOptions {
    /// Link hops from the start page: 0 = the start page only, 1 (default) = also the
    /// pages it links to, … at most [`CRAWL_MAX_DEPTH`].
    pub depth: u32,
    /// Stay on the start page's site (default). Off: pages on other sites linked from
    /// the site are read too (one hop, not followed further).
    pub same_site: bool,
    /// Count sub-domains of the start host as the same site.
    pub subdomains: bool,
    /// Obey the sites' `robots.txt` (default on).
    pub robots: bool,
    /// Offer only files matching one of these masks (empty = all). A mask with a `/`
    /// matches the whole link, otherwise the file name; `*` and `?` are wildcards; a bare
    /// word (`zip`, `.zip`) is a file type.
    #[serde(deserialize_with = "masks")]
    pub include: Vec<String>,
    /// Leave out files matching these masks; masks with a `/` also stop pages from being read.
    #[serde(deserialize_with = "masks")]
    pub exclude: Vec<String>,
    /// Most pages read (default 200, at most [`CRAWL_MAX_PAGES`]).
    pub max_pages: usize,
    /// Files outside these sizes are unchecked once the online check knows their size.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self { depth: 1, same_site: true, subdomains: false, robots: true, include: Vec::new(), exclude: Vec::new(), max_pages: 200, min_size: None, max_size: None }
    }
}

/// Masks as a list or as one string separated by spaces, commas or semicolons.
fn masks<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum M {
        One(String),
        Many(Vec<String>),
        None(()),
    }
    let list = match M::deserialize(d)? {
        M::One(s) => vec![s],
        M::Many(v) => v,
        M::None(()) => Vec::new(),
    };
    Ok(split_masks(&list.join(" ")))
}

/// Split a mask list typed by the user ("*.zip, *.7z; docs/*").
pub fn split_masks(s: &str) -> Vec<String> {
    s.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).map(str::trim).filter(|m| !m.is_empty()).map(str::to_string).collect()
}

/// Origin of a URL as used for the per-origin cookie map ("https://host[:port]").
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase();
    let scheme = scheme.to_ascii_lowercase();
    // Same form as a browser's `URL.origin`: default ports left out.
    let host = match (scheme.as_str(), host.rsplit_once(':')) {
        ("http", Some((h, "80"))) | ("https", Some((h, "443"))) => h.to_string(),
        _ => host,
    };
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// Most links one pattern may expand to.
pub const MAX_EXPANDED: usize = 5000;

/// Expand numeric ranges in a link, as DownThemAll does: `part[01:76].rar` → `part01.rar`
/// … `part76.rar` (zero padding from the first number's width), `[1:9:2]` steps by 2,
/// several ranges multiply. Text without a range comes back as is; at most
/// [`MAX_EXPANDED`] links.
pub fn expand_ranges(s: &str) -> Vec<String> {
    let Some((pre, range, post)) = find_range(s) else { return vec![s.to_string()] };
    let mut out = Vec::new();
    for v in range {
        for tail in expand_ranges(post) {
            if out.len() >= MAX_EXPANDED {
                return out;
            }
            out.push(format!("{pre}{v}{tail}"));
        }
    }
    out
}

/// The first `[a:b]` / `[a:b:step]` range: (text before, values, text after).
fn find_range(s: &str) -> Option<(&str, Vec<String>, &str)> {
    let mut from = 0;
    while let Some(open) = s[from..].find('[').map(|i| i + from) {
        let close = s[open..].find(']').map(|i| i + open)?;
        let inner = &s[open + 1..close];
        let parts: Vec<&str> = inner.split(':').collect();
        let num = |p: &str| (!p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse::<u64>().ok()).flatten();
        if (2..=3).contains(&parts.len())
            && let (Some(a), Some(b)) = (num(parts[0]), num(parts[1]))
        {
            let step = if parts.len() == 3 { num(parts[2]).filter(|&n| n > 0) } else { Some(1) };
            if let Some(step) = step {
                let width = if parts[0].len() > 1 && parts[0].starts_with('0') { parts[0].len() } else { 0 };
                let vals: Vec<u64> = if a <= b {
                    (a..=b).step_by(step as usize).take(MAX_EXPANDED).collect()
                } else {
                    (b..=a).rev().step_by(step as usize).take(MAX_EXPANDED).collect()
                };
                let vals = vals.into_iter().map(|v| format!("{v:0width$}")).collect();
                return Some((&s[..open], vals, &s[close + 1..]));
            }
        }
        from = open + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_expand_with_padding_steps_and_products() {
        let v = expand_ranges("https://h/Set.part[01:76].rar");
        assert_eq!(v.len(), 76);
        assert_eq!(v[0], "https://h/Set.part01.rar");
        assert_eq!(v[75], "https://h/Set.part76.rar");
        assert_eq!(expand_ranges("x[1:10:3]"), ["x1", "x4", "x7", "x10"]);
        assert_eq!(expand_ranges("x[3:1]"), ["x3", "x2", "x1"]);
        assert_eq!(expand_ranges("[1:2]-[a]-[1:2]"), ["1-[a]-1", "1-[a]-2", "2-[a]-1", "2-[a]-2"]);
        assert_eq!(expand_ranges("x[001:3]").last().unwrap(), "x003");
    }

    #[test]
    fn text_without_a_range_is_unchanged_and_output_is_capped() {
        for s in ["https://h/file.zip", "https://h/[x]", "https://h/[1:]", "https://h/[1:2:0]", "https://h/[1:2"] {
            assert_eq!(expand_ranges(s), [s]);
        }
        assert_eq!(expand_ranges("[1:100000]").len(), MAX_EXPANDED);
        assert_eq!(expand_ranges("[1:1000][1:1000]").len(), MAX_EXPANDED);
    }

    #[test]
    fn crawl_options_take_masks_as_text_or_list() {
        let o: CrawlOptions = serde_json::from_str(r#"{"include":"*.zip, *.7z;iso","exclude":["*/old/*"]}"#).unwrap();
        assert_eq!(o.include, ["*.zip", "*.7z", "iso"]);
        assert_eq!(o.exclude, ["*/old/*"]);
        assert_eq!((o.depth, o.same_site, o.robots, o.max_pages), (1, true, true, 200), "defaults");
        let o: CrawlOptions = serde_json::from_str(r#"{"include":null}"#).unwrap();
        assert!(o.include.is_empty());
    }

    #[test]
    fn origins() {
        assert_eq!(origin_of("https://Dl.Example.com:8443/a?b#c").as_deref(), Some("https://dl.example.com:8443"));
        assert_eq!(origin_of("http://user:pw@h/x").as_deref(), Some("http://h"));
        assert_eq!(origin_of("nope"), None);
        assert_eq!(origin_of("https://h:443/x").as_deref(), Some("https://h"), "as the browser writes it");
    }
}
