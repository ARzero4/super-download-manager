//! Import download lists from other download managers (roadmap 4.7).
//!
//! - **aria2** session / input files (the documented `--input-file` format): a URI line
//!   (TAB-separated mirrors) followed by option lines that start with whitespace, e.g.
//!   ` dir=C:\Downloads`, ` out=name.iso`, ` referer=…`, ` header=Name: value`.
//! - **Internet Download Manager**: one numbered key per download under
//!   `HKCU\Software\DownloadManager`, with the link in `Url0`. That is the only value name
//!   we rely on. A save path or referrer is used only when a value *looks* like one
//!   (an absolute Windows file path / a value named like "referer"), so an unexpected
//!   layout degrades to "links only" rather than wrong folders.
//! - **Any text** (e.g. a list exported from Free Download Manager or a browser): every
//!   http(s) link in it.

use sdm_proto::ImportItem;
use std::path::Path;

/// Parse an aria2 session / input file.
pub fn parse_aria2(text: &str) -> Vec<ImportItem> {
    let mut out: Vec<ImportItem> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            let Some(cur) = out.last_mut() else { continue };
            let Some((k, v)) = line.trim().split_once('=') else { continue };
            let v = v.trim().to_string();
            match k.trim() {
                "dir" if !v.is_empty() => cur.dest_dir = Some(v),
                // May contain sub-folders ("isos/x.iso"); split off after parsing.
                "out" if !v.is_empty() => cur.file_name = Some(v),
                "referer" if v.starts_with("http") => cur.referer = Some(v),
                "header" => {
                    if let Some((hk, hv)) = v.split_once(':') {
                        cur.headers.push((hk.trim().to_string(), hv.trim().to_string()));
                    }
                }
                "checksum" if !v.is_empty() => {
                    // aria2: "sha-256=hex" → ours: "sha256:hex"
                    if let Some((algo, hex)) = v.split_once('=') {
                        cur.checksum = Some(format!("{}:{}", algo.replace('-', ""), hex));
                    }
                }
                _ => {}
            }
            continue;
        }
        // A URI line: TAB-separated mirrors of one file; we take the first http(s) one.
        // Torrents / metalinks / magnets are not supported yet and are skipped.
        if let Some(url) = line.split('\t').map(str::trim).find(|u| is_http(u)) {
            out.push(ImportItem { url: url.to_string(), ..Default::default() });
        } else {
            // Keep option lines of a skipped entry from attaching to the previous one.
            out.push(ImportItem::default());
        }
    }
    out.retain(|i| !i.url.is_empty());
    // `out=sub/name` → folder `dir/sub`, name `name`.
    // `out` stays below `dir`: no "..", drive or root in its sub-folders.
    for i in &mut out {
        let Some(name) = i.file_name.clone() else { continue };
        let p = Path::new(&name);
        let Some(file) = p.file_name() else {
            i.file_name = None;
            continue;
        };
        let sub: std::path::PathBuf = p
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s),
                _ => None,
            })
            .collect();
        if !sub.as_os_str().is_empty() {
            i.dest_dir = Some(match &i.dest_dir {
                Some(d) => Path::new(d).join(&sub).to_string_lossy().into_owned(),
                None => sub.to_string_lossy().into_owned(),
            });
        }
        i.file_name = Some(file.to_string_lossy().into_owned());
    }
    out
}

/// Every http(s) link in any text, in order, without repeats.
pub fn parse_links(text: &str) -> Vec<ImportItem> {
    let mut seen = std::collections::HashSet::new();
    text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ','))
        .map(|t| t.trim_end_matches([')', ']', ';', '.']))
        .filter(|t| is_http(t))
        .filter(|t| seen.insert(t.to_string()))
        .map(|t| ImportItem { url: t.to_string(), ..Default::default() })
        .collect()
}

/// IDM entries: for each numbered key, its string values (name, data).
pub fn from_idm(entries: &[Vec<(String, String)>]) -> Vec<ImportItem> {
    let mut out = Vec::new();
    for values in entries {
        let get = |name: &str| values.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim());
        let Some(url) = get("Url0").filter(|u| is_http(u)) else { continue };
        let mut item = ImportItem { url: url.to_string(), ..Default::default() };
        // A value holding an absolute local file path (e.g. C:\Users\…\Downloads\x.zip).
        if let Some((_, p)) = values.iter().find(|(_, v)| looks_like_file_path(v)) {
            let p = Path::new(p.trim());
            item.dest_dir = p.parent().map(|d| d.to_string_lossy().into_owned());
            item.file_name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        }
        if let Some((_, r)) = values.iter().find(|(n, v)| n.to_ascii_lowercase().contains("refer") && is_http(v.trim())) {
            item.referer = Some(r.trim().to_string());
        }
        out.push(item);
    }
    out
}

fn is_http(s: &str) -> bool {
    let l = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && s.len() > 10 && !s.contains(char::is_whitespace)
}

/// `X:\folder\file.ext` or `\\server\share\…\file.ext`, with a file name that has an extension.
fn looks_like_file_path(v: &str) -> bool {
    let v = v.trim();
    let b = v.as_bytes();
    let drive = b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    let unc = v.starts_with("\\\\") && v.len() > 4;
    (drive || unc)
        && !v.contains(['<', '>', '"', '|', '?', '*'])
        && Path::new(v).file_name().is_some_and(|n| n.to_string_lossy().contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn aria2_out_stays_below_dir() {
        let text = "https://h/a.iso\n dir=C:\\Downloads\n out=../../Windows/evil.dll\nhttps://h/b.iso\n out=C:\\Windows\\System32\\x.dll\nhttps://h/c.iso\n out=..\n";
        let v = parse_aria2(text);
        assert_eq!(v[0].dest_dir.as_deref(), Some("C:\\Downloads\\Windows"));
        assert_eq!(v[0].file_name.as_deref(), Some("evil.dll"));
        let sub = v[1].dest_dir.as_deref().unwrap();
        assert!(!Path::new(sub).is_absolute() && !sub.contains(".."), "{sub}");
        assert_eq!(v[1].file_name.as_deref(), Some("x.dll"));
        assert_eq!((v[2].dest_dir.as_deref(), v[2].file_name.as_deref()), (None, None));
    }

    #[test]
    fn aria2_session() {
        let text = "\
# saved by aria2
https://releases.example.com/os.iso\thttps://mirror.example.net/os.iso
 gid=2089b05ecca3d829
 dir=C:\\Downloads
 out=isos/os-26.04.iso
 referer=https://example.com/download
 header=Cookie: a=b
 checksum=sha-256=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
magnet:?xt=urn:btih:abcdef
 dir=C:\\Torrents
https://cdn.example.org/file%20two.zip

https://example.org/plain.bin
";
        let items = parse_aria2(text);
        assert_eq!(items.len(), 3, "{items:#?}");
        let a = &items[0];
        assert_eq!(a.url, "https://releases.example.com/os.iso", "first mirror");
        assert_eq!(a.dest_dir.as_deref(), Some(Path::new("C:\\Downloads").join("isos").to_str().unwrap()));
        assert_eq!(a.file_name.as_deref(), Some("os-26.04.iso"));
        assert_eq!(a.referer.as_deref(), Some("https://example.com/download"));
        assert_eq!(a.headers, [("Cookie".to_string(), "a=b".to_string())]);
        assert_eq!(a.checksum.as_deref(), Some("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
        // The magnet's options don't leak onto the next entry.
        assert_eq!(items[1].url, "https://cdn.example.org/file%20two.zip");
        assert_eq!(items[1].dest_dir, None);
        assert_eq!(items[2].url, "https://example.org/plain.bin");
    }

    #[test]
    fn links_in_any_text() {
        let text = r#"Here: https://a.example/x.zip, and <a href="https://b.example/y.iso">y</a>.
(see https://a.example/x.zip) ftp://no.example/z http://c.example/q?x=1&y=2."#;
        let urls: Vec<String> = parse_links(text).into_iter().map(|i| i.url).collect();
        assert_eq!(urls, ["https://a.example/x.zip", "https://b.example/y.iso", "http://c.example/q?x=1&y=2"]);
    }

    #[test]
    fn idm_entries() {
        let e = |pairs: &[(&str, &str)]| pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let entries = vec![
            e(&[("Url0", "https://dl.example.com/setup.exe"), ("LocalFileName", "C:\\Users\\me\\Downloads\\Programs\\setup.exe"), ("Referer", "https://example.com/get")]),
            e(&[("url0", " https://x.example/only-link.zip "), ("Something", "not a path"), ("Folder", "C:\\Users\\me\\Downloads")]),
            e(&[("Url0", "javascript:alert(1)")]),
            e(&[("Other", "https://no-url0.example/a")]),
        ];
        let items = from_idm(&entries);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].dest_dir.as_deref(), Some("C:\\Users\\me\\Downloads\\Programs"));
        assert_eq!(items[0].file_name.as_deref(), Some("setup.exe"));
        assert_eq!(items[0].referer.as_deref(), Some("https://example.com/get"));
        assert_eq!(items[1].url, "https://x.example/only-link.zip");
        assert_eq!(items[1].dest_dir, None, "a folder without a file name isn't taken as the save path");
    }
}
