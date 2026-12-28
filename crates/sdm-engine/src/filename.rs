//! File name resolution (RFC 6266 Content-Disposition, URL fallback) and sanitization.

use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};

const MAX_NAME_BYTES: usize = 200;

/// Parse a Content-Disposition header value and return the advertised file name.
/// `filename*` (RFC 5987/8187 ext-value) takes precedence over `filename`.
pub fn from_content_disposition(value: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    let mut ext: Option<String> = None;
    for param in split_params(value).into_iter().skip(1) {
        let Some((k, v)) = param.split_once('=') else { continue };
        let key = k.trim().to_ascii_lowercase();
        let v = v.trim();
        match key.as_str() {
            "filename*" => {
                // charset'lang'percent-encoded
                let mut parts = v.splitn(3, '\'');
                let charset = parts.next().unwrap_or("").to_ascii_lowercase();
                let _lang = parts.next();
                if let Some(enc) = parts.next() {
                    let bytes: Vec<u8> = percent_decode_str(unquote(enc).as_str()).collect();
                    let s = if charset == "utf-8" || charset.is_empty() {
                        String::from_utf8_lossy(&bytes).into_owned()
                    } else {
                        // ISO-8859-1: each byte is a code point.
                        bytes.iter().map(|&b| b as char).collect()
                    };
                    if !s.trim().is_empty() {
                        ext = Some(s);
                    }
                }
            }
            "filename" => {
                let s = unquote(v);
                // Some servers percent-encode plain filename too.
                let s = if s.contains('%') {
                    percent_decode_str(&s).decode_utf8_lossy().into_owned()
                } else {
                    s
                };
                if !s.trim().is_empty() {
                    plain = Some(s);
                }
            }
            _ => {}
        }
    }
    ext.or(plain)
}

/// Split on `;` while respecting double-quoted strings.
fn split_params(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        match c {
            '\\' if in_q => {
                cur.push(c);
                esc = true;
            }
            '"' => {
                in_q = !in_q;
                cur.push(c);
            }
            ';' if !in_q => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut esc = false;
        for c in inner.chars() {
            if esc {
                out.push(c);
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_string()
    }
}

/// Derive a name from the last non-empty URL path segment.
pub fn from_url(url: &url::Url) -> Option<String> {
    let seg = url.path_segments()?.rev().find(|s| !s.is_empty())?;
    let s = percent_decode_str(seg).decode_utf8_lossy().into_owned();
    if s.trim().is_empty() { None } else { Some(s) }
}

/// Extension for common MIME types, used when a name has no extension.
pub fn extension_for_mime(mime: &str) -> Option<&'static str> {
    let m = mime.split(';').next()?.trim().to_ascii_lowercase();
    Some(match m.as_str() {
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/x-msdownload" | "application/vnd.microsoft.portable-executable" => "exe",
        "application/x-msi" => "msi",
        "application/x-iso9660-image" => "iso",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/csv" => "csv",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        "application/x-bittorrent" => "torrent",
        _ => return None,
    })
}

/// Make a name safe for every mainstream filesystem (Windows rules are the strictest).
pub fn sanitize(name: &str) -> String {
    // Never trust directory components from the server.
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 || c == '\u{7f}' => '_',
            c => c,
        })
        .collect();
    // Windows strips trailing dots/spaces; leading spaces are confusing.
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    let s2 = s.trim_start().to_string();
    s = s2;
    if s.is_empty() || s == "." || s == ".." {
        s = "download".to_string();
    }
    // Reserved device names (with or without extension).
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let is_reserved = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if is_reserved {
        s.insert(0, '_');
    }
    truncate_preserving_ext(&s, MAX_NAME_BYTES)
}

fn truncate_preserving_ext(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let (stem, ext) = match s.rfind('.') {
        Some(i) if s.len() - i <= 16 && i > 0 => (&s[..i], &s[i..]),
        _ => (s, ""),
    };
    let mut budget = max.saturating_sub(ext.len());
    while !stem.is_char_boundary(budget) {
        budget -= 1;
    }
    // The cut may leave a trailing dot or space, which Windows would strip from the
    // name on disk (so the file would not be where the engine thinks it is).
    let stem = stem[..budget].trim_end_matches(['.', ' ']);
    if stem.is_empty() && ext.is_empty() {
        return "download".to_string();
    }
    format!("{stem}{ext}")
}

/// Return `dir/name`, or `dir/name (n).ext` if that (or its partial file) already exists.
pub fn unique_path(dir: &Path, name: &str, part_suffix: &str) -> PathBuf {
    let taken = |p: &Path| p.exists() || with_suffix(p, part_suffix).exists();
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1.. {
        let p = dir.join(format!("{stem} ({n}){ext}"));
        if !taken(&p) {
            return p;
        }
    }
    unreachable!()
}

pub fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Pick the final file name from all available signals.
pub fn resolve(
    explicit: Option<&str>,
    content_disposition: Option<&str>,
    final_url: &url::Url,
    content_type: Option<&str>,
) -> String {
    let raw = explicit
        .map(str::to_string)
        .or_else(|| content_disposition.and_then(from_content_disposition))
        .or_else(|| from_url(final_url))
        .unwrap_or_else(|| "download".to_string());
    let mut name = sanitize(&raw);
    if explicit.is_none() && !name.contains('.')
        && let Some(ext) = content_type.and_then(extension_for_mime) {
            name = format!("{name}.{ext}");
        }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_variants() {
        assert_eq!(
            from_content_disposition(r#"attachment; filename="report.pdf""#).as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            from_content_disposition("attachment; filename=plain.zip").as_deref(),
            Some("plain.zip")
        );
        assert_eq!(
            from_content_disposition(
                r#"attachment; filename="fallback.txt"; filename*=UTF-8''%E2%82%AC%20rates.txt"#
            )
            .as_deref(),
            Some("€ rates.txt")
        );
        assert_eq!(
            from_content_disposition(r#"attachment; filename="a;b \"q\".txt""#).as_deref(),
            Some(r#"a;b "q".txt"#)
        );
        assert_eq!(from_content_disposition("inline").as_deref(), None);
    }

    #[test]
    fn sanitize_rules() {
        assert_eq!(sanitize("../../etc/passwd"), "passwd");
        assert_eq!(sanitize(r"C:\Windows\evil.exe"), "evil.exe");
        assert_eq!(sanitize("a<b>c:d\"e|f?g*.txt"), "a_b_c_d_e_f_g_.txt");
        assert_eq!(sanitize("CON"), "_CON");
        assert_eq!(sanitize("com1.txt"), "_com1.txt");
        assert_eq!(sanitize("name. . "), "name");
        assert_eq!(sanitize(""), "download");
        let long = format!("{}.zip", "x".repeat(300));
        let s = sanitize(&long);
        assert!(s.len() <= 200 && s.ends_with(".zip"));
    }

    #[test]
    fn resolve_from_url_and_mime() {
        let u = url::Url::parse("https://x.test/files/My%20File.iso?token=1").unwrap();
        assert_eq!(resolve(None, None, &u, None), "My File.iso");
        let u = url::Url::parse("https://x.test/download").unwrap();
        assert_eq!(resolve(None, None, &u, Some("application/pdf")), "download.pdf");
        let u = url::Url::parse("https://x.test/").unwrap();
        assert_eq!(resolve(None, None, &u, None), "download");
    }

    #[test]
    fn unique_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("a (1).txt.sdmpart"), b"x").unwrap();
        assert_eq!(unique_path(dir.path(), "a.txt", ".sdmpart"), dir.path().join("a (2).txt"));
        assert_eq!(unique_path(dir.path(), "b", ".sdmpart"), dir.path().join("b"));
    }
}
