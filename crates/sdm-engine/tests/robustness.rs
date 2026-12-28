//! "Never panics on hostile input" for what servers and users hand the engine: file
//! names (Content-Disposition, URLs, sanitizing), raw header bytes, Content-Range and
//! checksums. Thousands of damaged copies of valid samples from a seeded RNG; release
//! builds abort on a panic, so any panic here would be a service crash.

use reqwest::header::{CONTENT_DISPOSITION, HeaderMap, HeaderValue};
use sdm_engine::{checksum, filename, http};

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

const SNIPPETS: [&str; 30] = [
    "\"", "'", ";", "=", "*", "%", "%2", "%E2%82", "%ff", "%00", "\\", "\\\"", "/", "../", "..", ".", " ", "\t", ":", "é", "€", "\u{feff}", "\u{202e}", "\0", "\u{10ffff}",
    "CON", "filename*=", "UTF-8''", "''", "\u{7f}",
];

/// A few random edits: snippets inserted, ranges deleted or duplicated, truncation,
/// raw byte damage (decoded lossily).
fn mutate(rng: &mut Rng, s: &str) -> String {
    let mut s = s.to_string();
    for _ in 0..1 + rng.below(5) {
        let at = |rng: &mut Rng, s: &str| {
            let mut i = rng.below(s.len() + 1);
            while !s.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        match rng.below(6) {
            0 | 1 => {
                let i = at(rng, &s);
                let snip = *rng.pick(&SNIPPETS);
                s.insert_str(i, snip);
            }
            2 => {
                let (a, b) = (at(rng, &s), at(rng, &s));
                s.replace_range(a.min(b)..a.max(b), "");
            }
            3 => {
                let (a, b) = (at(rng, &s), at(rng, &s));
                let dup = s[a.min(b)..a.max(b)].to_string();
                let i = at(rng, &s);
                s.insert_str(i, &dup);
            }
            4 => {
                let i = at(rng, &s);
                s.truncate(i);
            }
            _ => {
                let mut b = s.into_bytes();
                if !b.is_empty() {
                    let i = rng.below(b.len());
                    b[i] = rng.next() as u8;
                }
                s = String::from_utf8_lossy(&b).into_owned();
            }
        }
    }
    s
}

fn no_panic<T: std::fmt::Debug>(what: &str, input: &T, f: impl FnOnce(&T)) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(input))).is_err() {
        panic!("{what} panicked on input: {input:?}");
    }
}

/// The name rules hold for every name that comes out.
fn check_name(n: &str) {
    assert!(!n.is_empty() && n.len() <= 200, "{n:?}");
    assert!(!n.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*']) && !n.chars().any(|c| (c as u32) < 0x20), "{n:?}");
    assert!(!n.ends_with('.') && !n.ends_with(' ') && n != "..", "{n:?}");
}

#[test]
fn file_names_never_panic() {
    let dispositions = [
        r#"attachment; filename="report.pdf""#,
        "attachment; filename=plain.zip",
        r#"attachment; filename="fallback.txt"; filename*=UTF-8''%E2%82%AC%20rates.txt"#,
        r#"attachment; filename="a;b \"q\".txt""#,
        "inline; filename*=iso-8859-1'en'%A3%20rates.txt",
        r#"attachment; filename="..\..\windows\system32\evil.dll""#,
        "attachment; filename=\"CON.txt\"; size=123",
    ];
    let urls = ["https://x.test/files/My%20File.iso?token=1", "https://x.test/a/b/", "https://x.test/%E2%82%AC/d%2F..%2Fx.tar.gz", "ftp://h/x"];
    let mimes = ["application/pdf", "text/plain; charset=utf-8", "", ";", "video/MP4 ;x"];
    let mut rng = Rng(0x5eed_e001);
    for i in 0..4000 {
        let cd = mutate(&mut rng, dispositions[i % dispositions.len()]);
        let url = mutate(&mut rng, urls[i % urls.len()]);
        let mime = *rng.pick(&mimes);
        let mime = mutate(&mut rng, mime);
        let explicit = (i % 5 == 0).then(|| mutate(&mut rng, "My Video [1080p].mp4"));
        no_panic("file name", &(&cd, &url, &mime, &explicit), |(cd, url, mime, explicit)| {
            let _ = filename::from_content_disposition(cd);
            let _ = filename::extension_for_mime(mime);
            check_name(&filename::sanitize(cd));
            check_name(&filename::sanitize(url));
            if let Ok(u) = url::Url::parse(url) {
                let _ = filename::from_url(&u);
                let n = filename::resolve(explicit.as_deref(), Some(cd), &u, Some(mime));
                assert!(!n.is_empty() && !n.contains(['/', '\\']), "{n:?}");
            }
        });
    }
    // Long names in every script: truncation stays on a character boundary.
    for len in [190usize, 199, 200, 201, 202, 203, 250, 1000] {
        for unit in ["a", "é", "€", "😀", "a.", "a ", "a. ", "x.verylongextension"] {
            let name = unit.repeat(len / unit.len() + 1);
            for n in [name.clone(), format!("{name}.zip"), format!("{name}.€€€")] {
                no_panic("sanitize", &n, |n| check_name(&filename::sanitize(n)));
            }
        }
    }
}

#[test]
fn headers_never_panic() {
    let samples = [
        b"attachment; filename=\"caf\xc3\xa9.zip\"".as_slice(),
        b"attachment; filename=\"caf\xe9.zip\"",
        b"attachment; filename*=UTF-8''%e2%82%ac.txt",
    ];
    let ranges = ["bytes 0-99/1000", "bytes 5-9/*", "bytes */1000", "bytes 18446744073709551614-18446744073709551615/18446744073709551616"];
    let mut rng = Rng(0x5eed_e002);
    for i in 0..4000 {
        let mut raw = samples[i % samples.len()].to_vec();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(raw.len() + 1);
            match rng.below(3) {
                0 => raw.insert(at, rng.next() as u8),
                1 if at < raw.len() => raw[at] = rng.next() as u8 | 0x80,
                _ => raw.truncate(at),
            }
        }
        // Only bytes a header can carry get this far.
        if let Ok(v) = HeaderValue::from_bytes(&raw) {
            let mut h = HeaderMap::new();
            h.insert(CONTENT_DISPOSITION, v);
            no_panic("Content-Disposition bytes", &raw, |_| {
                let text = http::header_text(&h, CONTENT_DISPOSITION).unwrap();
                let _ = http::header_str(&h, CONTENT_DISPOSITION);
                if let Some(n) = filename::from_content_disposition(&text) {
                    check_name(&filename::sanitize(&n));
                }
            });
        }
        let r = mutate(&mut rng, ranges[i % ranges.len()]);
        no_panic("Content-Range", &r, |r| {
            if let Some(cr) = http::parse_content_range(r) {
                assert!(cr.first <= cr.last);
            }
        });
    }
}

#[test]
fn checksums_never_panic() {
    let samples = [
        "sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855",
        "d41d8cd98f00b204e9800998ecf8427e",
        "sha-512=:z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==:",
        "sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:, md5=:1B2M2Y8AsgTpgAmY7PhCfg==:",
        "SHA-256=47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
        "md5 = :1B2M2Y8AsgTpgAmY7PhCfg==:",
    ];
    let mut rng = Rng(0x5eed_e003);
    for i in 0..4000 {
        let s = mutate(&mut rng, samples[i % samples.len()]);
        no_panic("checksum", &s, |s| {
            if let Some(e) = checksum::parse_user(s) {
                let _ = (e.hex(), e.algo.name());
            }
            let _ = checksum::parse_given(Some(s));
            if let Some(e) = checksum::parse_header(s) {
                let _ = e.hex();
            }
        });
    }
}
