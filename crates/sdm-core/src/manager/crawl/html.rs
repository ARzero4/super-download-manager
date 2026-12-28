//! A small HTML link scanner for the Site Grabber: finds `a`/`area` links, media
//! sources and frames, honours `<base href>`, skips comments, scripts and styles. Not a
//! full HTML parser: it reads tags and their attributes, which is all link-finding needs.

use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `a` / `area` href.
    Link,
    /// `img`, `video`, `audio`, `source`, `track`, `embed` src; `object` data.
    Media,
    /// `iframe` / `frame` src (a page).
    Frame,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// Absolute http(s) link without its `#fragment`.
    pub url: Url,
    /// The link's text (for `a`), trimmed.
    pub text: String,
    pub kind: Kind,
}

#[derive(Debug, Default)]
pub struct Page {
    pub links: Vec<Found>,
    pub title: String,
    /// `<meta name="robots" content="nofollow">`.
    pub nofollow: bool,
}

impl Page {
    /// A server's folder listing (Apache, nginx, IIS, lighttpd, Python's http.server).
    pub fn is_listing(&self) -> bool {
        let t = self.title.trim().to_ascii_lowercase();
        t.starts_with("index of") || t.starts_with("directory listing for") || (t.contains(" - /") && self.links.iter().any(|l| l.text.contains("To Parent Directory")))
    }
}

const TEXT_MAX: usize = 200;

/// Links of `html` (read from `page_url`), resolved against `<base href>` or the page.
pub fn extract(html: &str, page_url: &Url) -> Page {
    let b = html.as_bytes();
    let mut i = 0;
    let mut raw: Vec<(String, Kind, String)> = Vec::new();
    let mut base: Option<String> = None;
    let mut page = Page::default();
    // Index into `raw` of the `<a>` whose text is being read.
    let mut in_a: Option<usize> = None;
    let mut text = String::new();
    while i < b.len() {
        let Some(off) = html[i..].find('<') else {
            if in_a.is_some() {
                text.push_str(&html[i..]);
            }
            break;
        };
        let lt = i + off;
        if in_a.is_some() {
            text.push_str(&html[i..lt]);
        }
        let rest = &html[lt..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            i = comment.find("-->").map_or(b.len(), |e| lt + 4 + e + 3);
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            i = rest.find('>').map_or(b.len(), |e| lt + e + 1);
            continue;
        }
        if let Some(close) = rest.strip_prefix("</") {
            let name: String = close.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
            if name == "a"
                && let Some(k) = in_a.take()
            {
                raw[k].2 = clean_text(&text);
                text.clear();
            }
            i = rest.find('>').map_or(b.len(), |e| lt + e + 1);
            continue;
        }
        let name_len = rest[1..].bytes().take_while(|c| c.is_ascii_alphanumeric()).count();
        if name_len == 0 {
            // A lone '<' in text.
            if in_a.is_some() {
                text.push('<');
            }
            i = lt + 1;
            continue;
        }
        let name = rest[1..1 + name_len].to_ascii_lowercase();
        let (attrs, end) = attributes(html, lt + 1 + name_len);
        i = end;
        let attr = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        match name.as_str() {
            "script" | "style" | "textarea" | "title" | "xmp" => {
                // Raw text up to the closing tag.
                let close = format!("</{name}");
                let body_end = find_ci(&html[i..], &close).map_or(b.len(), |e| i + e);
                if name == "title" && page.title.is_empty() {
                    page.title = clean_text(&html[i..body_end]);
                }
                i = body_end;
            }
            "base" => {
                if base.is_none() {
                    base = attr("href");
                }
            }
            "a" | "area" => {
                if let Some(h) = attr("href") {
                    raw.push((h, Kind::Link, String::new()));
                    if name == "a" {
                        // A new <a> closes an unclosed one.
                        if let Some(k) = in_a.take() {
                            raw[k].2 = clean_text(&text);
                        }
                        text.clear();
                        in_a = Some(raw.len() - 1);
                    }
                }
            }
            "img" | "video" | "audio" | "source" | "track" | "embed" => {
                if let Some(s) = attr("src") {
                    raw.push((s, Kind::Media, String::new()));
                }
            }
            "object" => {
                if let Some(s) = attr("data") {
                    raw.push((s, Kind::Media, String::new()));
                }
            }
            "iframe" | "frame" => {
                if let Some(s) = attr("src") {
                    raw.push((s, Kind::Frame, String::new()));
                }
            }
            "meta" if attr("name").is_some_and(|n| n.eq_ignore_ascii_case("robots")) && attr("content").is_some_and(|c| c.to_ascii_lowercase().contains("nofollow")) => {
                page.nofollow = true;
            }
            _ => {}
        }
    }
    if let Some(k) = in_a {
        raw[k].2 = clean_text(&text);
    }
    let base = base.and_then(|h| page_url.join(h.trim()).ok()).filter(|u| matches!(u.scheme(), "http" | "https")).unwrap_or_else(|| page_url.clone());
    for (href, kind, text) in raw {
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') {
            continue;
        }
        let Ok(mut u) = base.join(href) else { continue };
        if !matches!(u.scheme(), "http" | "https") {
            continue;
        }
        u.set_fragment(None);
        page.links.push(Found { url: u, text, kind });
    }
    page
}

/// Attributes from `start` (just after the tag name) to the tag's `>`: (lower-case name,
/// decoded value), and the index after the tag.
fn attributes(html: &str, start: usize) -> (Vec<(String, String)>, usize) {
    let b = html.as_bytes();
    let mut i = start;
    let mut out = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= b.len() {
            return (out, b.len());
        }
        if b[i] == b'>' {
            return (out, i + 1);
        }
        let n0 = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        let name = html[n0..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let value = if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let v0 = i + 1;
                let v1 = b[v0..].iter().position(|&c| c == q).map_or(b.len(), |p| v0 + p);
                i = (v1 + 1).min(b.len());
                &html[v0..v1]
            } else {
                let v0 = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                &html[v0..i]
            };
            out.push((name, decode_entities(value)));
        } else if !name.is_empty() {
            out.push((name, String::new()));
        } else {
            // A stray character ('=' with no name): skip it.
            i += 1;
        }
    }
}

/// Position of `needle` (ASCII) in `hay`, ignoring case.
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    (0..h.len().saturating_sub(n.len() - 1)).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Text with tags removed, entities decoded and white space collapsed.
fn clean_text(s: &str) -> String {
    let mut plain = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => plain.push(c),
            _ => {}
        }
    }
    let t: String = decode_entities(&plain).split_whitespace().collect::<Vec<_>>().join(" ");
    t.chars().take(TEXT_MAX).collect()
}

/// Decode the character references links and text use (`&amp;`, `&#38;`, `&#x26;`, …).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest[1..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '#')).map(|e| e + 1).unwrap_or(rest.len());
        let name = &rest[1..end];
        let ch = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
            n if n.starts_with('#') => n[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end..];
                rest = rest.strip_prefix(';').unwrap_or(rest);
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(p: &Page) -> Vec<String> {
        p.links.iter().map(|l| l.url.to_string()).collect()
    }

    #[test]
    fn finds_links_media_and_frames() {
        let html = r##"<!DOCTYPE html><html><head><title> My  page </title>
            <meta name="ROBOTS" content="index, NoFollow"></head><body>
            <a href="a.zip">The <b>zip</b> &amp; more</a>
            <A HREF='/b.pdf?x=1&amp;y=2#frag'>B</A>
            <area shape=rect href=c.7z>
            <img src="pic.png" alt="x"><video src="v.mp4" poster="p.jpg"></video>
            <audio><source src="s.ogg" type="audio/ogg"></audio>
            <object data="o.swf"></object><iframe src="frame.html"></iframe>
            <a href="#top">top</a><a href="mailto:a@b">mail</a><a href="javascript:void(0)">js</a>
            <a href="ftp://h/x.zip">ftp</a><a>no href</a><a href="">empty</a>
            <!-- <a href="commented.zip"> -->
            <script>var s = '<a href="script.zip">';</script>
            <style>a[href="style.zip"]{}</style>
            <a href = "spaced.rar" >spaced</a>
            <a href="https://other.example/x.iso">other</a>
            </body></html>"##;
        let p = extract(html, &Url::parse("https://h.example/dir/page.html").unwrap());
        assert_eq!(
            urls(&p),
            [
                "https://h.example/dir/a.zip",
                "https://h.example/b.pdf?x=1&y=2",
                "https://h.example/dir/c.7z",
                "https://h.example/dir/pic.png",
                "https://h.example/dir/v.mp4",
                "https://h.example/dir/s.ogg",
                "https://h.example/dir/o.swf",
                "https://h.example/dir/frame.html",
                "https://h.example/dir/spaced.rar",
                "https://other.example/x.iso",
            ]
        );
        assert_eq!(p.links[0].text, "The zip & more");
        assert_eq!(p.links[0].kind, Kind::Link);
        assert_eq!(p.links[3].kind, Kind::Media);
        assert_eq!(p.links[7].kind, Kind::Frame);
        assert_eq!(p.title, "My page");
        assert!(p.nofollow);
        assert!(!p.is_listing());
    }

    #[test]
    fn base_href_applies_to_every_link() {
        let html = r#"<a href="before.zip">x</a><head><base href="/files/v2/"><base href="/ignored/"></head><a href="c.zip">c</a><a href="../up.zip">u</a>"#;
        let p = extract(html, &Url::parse("http://h/page/index.html").unwrap());
        assert_eq!(urls(&p), ["http://h/files/v2/before.zip", "http://h/files/v2/c.zip", "http://h/files/up.zip"]);
        // A relative base resolves against the page; a non-http base is ignored.
        let p = extract(r#"<base href="sub/"><a href="x">x</a>"#, &Url::parse("http://h/a/b.html").unwrap());
        assert_eq!(urls(&p), ["http://h/a/sub/x"]);
        let p = extract(r#"<base href="javascript:x"><a href="x">x</a>"#, &Url::parse("http://h/a/b.html").unwrap());
        assert_eq!(urls(&p), ["http://h/a/x"]);
    }

    #[test]
    fn listings_and_broken_markup() {
        let apache = r#"<html><head><title>Index of /pub</title></head><body><h1>Index of /pub</h1>
            <a href="?C=N;O=D">Name</a><a href="/">Parent Directory</a><a href="one.zip">one.zip</a><a href="sub/">sub/</a>"#;
        let p = extract(apache, &Url::parse("http://h/pub/").unwrap());
        assert!(p.is_listing());
        assert_eq!(urls(&p), ["http://h/pub/?C=N;O=D", "http://h/", "http://h/pub/one.zip", "http://h/pub/sub/"]);
        let iis = r#"<html><head><title>h - /files/</title></head><body><A HREF="/">[To Parent Directory]</A><br><A HREF="/files/a.zip">a.zip</A>"#;
        assert!(extract(iis, &Url::parse("http://h/files/").unwrap()).is_listing());
        // Unterminated tags and quotes don't hang or panic.
        for bad in ["<a href=\"x.zip", "<a href", "<", "<a", "a < b <a href=y.zip>y", "<!--", "<script>", "&#xZZ; &#99999999; &", "<a href='é.zip'>é</a>"] {
            let _ = extract(bad, &Url::parse("http://h/").unwrap());
        }
        let p = extract("a < b <a href=y.zip>y</a>", &Url::parse("http://h/").unwrap());
        assert_eq!(urls(&p), ["http://h/y.zip"]);
    }

    #[test]
    fn entities() {
        assert_eq!(decode_entities("a&amp;b&#38;c&#x26;d&lt;&gt;&quot;&apos;&nbsp;"), "a&b&c&d<>\"' ");
        assert_eq!(decode_entities("&unknown; & &#xZZ;"), "&unknown; & &#xZZ;");
        assert_eq!(decode_entities("x=1&y=2"), "x=1&y=2", "a bare & stays");
    }
}
