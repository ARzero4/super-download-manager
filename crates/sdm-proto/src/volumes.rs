//! Multi-part ("multi-volume") file names: which set a file belongs to and where it sits.
//!
//! | Scheme      | Names                                         | Opened by the tool          |
//! |-------------|-----------------------------------------------|-----------------------------|
//! | `RarNew`    | `x.part1.rar`, `x.part01.rar`, `x.part001.rar`| `part1`                     |
//! | `RarOld`    | `x.rar`, `x.r00`…`x.r99`, `x.s00`… (RAR4)     | `x.rar`                     |
//! | `ZipSpanned`| `x.z01`, `x.z02`…, then `x.zip` (the last)    | `x.zip`                     |
//! | `Split`     | `x.7z.001`, `x.zip.001`, `movie.mkv.001`, `x.001` | plain byte split: join |
//!
//! A plain `x.rar` or `x.zip` also parses (as the first/last piece of a possible set):
//! whether it really is part of a set depends on whether siblings exist, which only the
//! caller can check. A set of one is just an ordinary archive.

/// How the parts of a set are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    RarNew,
    RarOld,
    ZipSpanned,
    Split,
}

/// One file of a multi-part set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// The set's name as written: `Example` for `Example.part01.rar`, `movie.mkv` for `movie.mkv.001`.
    pub base: String,
    pub scheme: Scheme,
    /// 0-based position in the set. `None` only for the `.zip` of a spanned zip, which is
    /// always the last piece (its position isn't known from its name).
    pub index: Option<u32>,
    /// Digits in the part number, to name a missing part the same way.
    pub width: usize,
}

impl Volume {
    /// Identifies the set: parts with the same key in the same folder belong together.
    pub fn key(&self) -> String {
        format!("{}|{:?}", self.base.to_lowercase(), self.scheme)
    }

    /// True for the file an extraction tool must be given (the first volume, or a spanned
    /// zip's `.zip`).
    pub fn is_entry(&self) -> bool {
        match self.scheme {
            Scheme::ZipSpanned => self.index.is_none(),
            _ => self.index == Some(0),
        }
    }

    /// What the joined set is: `rar`, `zip`, `7z`, or the inner extension of a byte split
    /// (`mkv` for `movie.mkv.001`); empty for a bare `x.001`.
    pub fn archive_ext(&self) -> String {
        match self.scheme {
            Scheme::RarNew | Scheme::RarOld => "rar".into(),
            Scheme::ZipSpanned => "zip".into(),
            // Only a real-looking extension: "Report v1.2.001" has none.
            Scheme::Split => self
                .base
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase())
                .filter(|e| e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()) && !e.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or_default(),
        }
    }

    /// The set's name without its archive extension: `x` for `x.7z.001`, `movie.mkv` stays.
    pub fn stem(&self) -> &str {
        match self.scheme {
            Scheme::Split if matches!(self.archive_ext().as_str(), "zip" | "7z" | "rar") => {
                self.base.rsplit_once('.').map(|(s, _)| s).unwrap_or(&self.base)
            }
            _ => &self.base,
        }
    }

    /// The file name of the part at `index` (`None` = a spanned zip's `.zip`), named like this one.
    pub fn name_of(&self, index: Option<u32>) -> String {
        let (b, w) = (&self.base, self.width);
        match (self.scheme, index) {
            (Scheme::ZipSpanned, None) => format!("{b}.zip"),
            (_, None) => format!("{b}.?"),
            (Scheme::RarNew, Some(i)) => format!("{b}.part{:0w$}.rar", i + 1),
            (Scheme::RarOld, Some(0)) => format!("{b}.rar"),
            (Scheme::RarOld, Some(i)) => {
                let k = i - 1;
                let letter = (b'r' + (k / 100).min(8) as u8) as char;
                format!("{b}.{letter}{:02}", k % 100)
            }
            (Scheme::ZipSpanned, Some(i)) => format!("{b}.z{:0w$}", i + 1),
            (Scheme::Split, Some(i)) => format!("{b}.{:0w$}", i + 1),
        }
    }
}

/// Parse a file name (not a path). `None` for anything that can't be part of a set.
pub fn parse(name: &str) -> Option<Volume> {
    // ASCII lower-casing keeps byte offsets valid for slicing `name`.
    let lower = name.to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.')?;
    let base_of = |len: usize| name[..len].to_string();
    if stem.is_empty() {
        return None;
    }
    let digits = |s: &str, min: usize, max: usize| -> Option<u32> {
        (s.len() >= min && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
    };
    if ext == "rar" {
        if let Some((base, part)) = stem.rsplit_once('.')
            && let Some(num) = part.strip_prefix("part")
            && let Some(n) = digits(num, 1, 4)
            && n >= 1
            && !base.is_empty()
        {
            return Some(Volume { base: base_of(base.len()), scheme: Scheme::RarNew, index: Some(n - 1), width: num.len() });
        }
        return Some(Volume { base: base_of(stem.len()), scheme: Scheme::RarOld, index: Some(0), width: 2 });
    }
    if ext == "zip" {
        return Some(Volume { base: base_of(stem.len()), scheme: Scheme::ZipSpanned, index: None, width: 2 });
    }
    if ext.len() < 3 || !ext.is_ascii() {
        return None;
    }
    let (first, rest) = ext.split_at(1);
    if let Some(n) = digits(rest, 2, 2)
        && matches!(first, "r" | "s" | "t" | "u" | "v" | "w" | "x" | "y" | "z")
    {
        if first == "z" {
            // .z01, .z02…: a spanned zip (z00 doesn't exist).
            return (n >= 1).then(|| Volume { base: base_of(stem.len()), scheme: Scheme::ZipSpanned, index: Some(n - 1), width: 2 });
        }
        let letter = first.as_bytes()[0] - b'r';
        return Some(Volume { base: base_of(stem.len()), scheme: Scheme::RarOld, index: Some(letter as u32 * 100 + n + 1), width: 2 });
    }
    if first == "z"
        && let Some(n) = digits(rest, 3, 3)
        && n >= 1
    {
        return Some(Volume { base: base_of(stem.len()), scheme: Scheme::ZipSpanned, index: Some(n - 1), width: 3 });
    }
    if let Some(n) = digits(ext, 3, 4)
        && n >= 1
    {
        return Some(Volume { base: base_of(stem.len()), scheme: Scheme::Split, index: Some(n - 1), width: ext.len() });
    }
    None
}

/// The extension that describes what a file is, looking through volume suffixes:
/// `x.part02.rar` and `x.r07` → `rar`, `x.z03` → `zip`, `x.7z.002` → `7z`,
/// `movie.mkv.001` → `mkv`, a bare `x.001` → `001`. Lower case; empty without one.
pub fn effective_ext(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let name = name.split(['?', '#']).next().unwrap_or(name);
    if let Some(v) = parse(name) {
        let e = v.archive_ext();
        if !e.is_empty() {
            return e;
        }
    }
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str) -> (String, Scheme, Option<u32>) {
        let v = parse(name).unwrap_or_else(|| panic!("{name} should parse"));
        (v.base, v.scheme, v.index)
    }

    #[test]
    fn schemes() {
        use Scheme::*;
        let cases: &[(&str, &str, Scheme, Option<u32>)] = &[
            ("Example.part1.rar", "Example", RarNew, Some(0)),
            ("Example.part01.rar", "Example", RarNew, Some(0)),
            ("Example.part076.rar", "Example", RarNew, Some(75)),
            ("Ex.Ample_–_v2.PART12.RAR", "Ex.Ample_–_v2", RarNew, Some(11)),
            ("old.rar", "old", RarOld, Some(0)),
            ("old.r00", "old", RarOld, Some(1)),
            ("old.r99", "old", RarOld, Some(100)),
            ("old.s00", "old", RarOld, Some(101)),
            ("span.z01", "span", ZipSpanned, Some(0)),
            ("span.z12", "span", ZipSpanned, Some(11)),
            ("span.z100", "span", ZipSpanned, Some(99)),
            ("span.zip", "span", ZipSpanned, None),
            ("a.7z.001", "a.7z", Split, Some(0)),
            ("a.zip.003", "a.zip", Split, Some(2)),
            ("movie.mkv.010", "movie.mkv", Split, Some(9)),
            ("bare.001", "bare", Split, Some(0)),
            ("Report 2024.part2.rar", "Report 2024", RarNew, Some(1)),
        ];
        for (name, base, scheme, index) in cases {
            assert_eq!(v(name), (base.to_string(), *scheme, *index), "{name}");
        }
    }

    #[test]
    fn not_volumes() {
        for name in ["movie.mkv", "a.txt", ".rar", "x.000", "x.", "x.é01", "x.éé", "x.z00", "x.r0", "x.1", "noext", "x.12345", "x.a01"] {
            assert_eq!(parse(name), None, "{name}");
        }
        // Without a base (or with part 0) it's an ordinary old-style name, not a new-style part.
        assert_eq!(v("part1.rar"), ("part1".into(), Scheme::RarOld, Some(0)));
        assert_eq!(v("x.part0.rar"), ("x.part0".into(), Scheme::RarOld, Some(0)));
    }

    #[test]
    fn naming_round_trip() {
        for name in [
            "Example.part01.rar",
            "Example.part76.rar",
            "Example.part001.rar",
            "old.rar",
            "old.r00",
            "old.r42",
            "old.s05",
            "span.z01",
            "span.zip",
            "a.7z.001",
            "movie.mkv.012",
        ] {
            let p = parse(name).unwrap();
            assert_eq!(p.name_of(p.index), name);
        }
        let p = parse("Example.part01.rar").unwrap();
        assert_eq!(p.name_of(Some(75)), "Example.part76.rar");
    }

    #[test]
    fn keys_entries_and_extensions() {
        assert_eq!(parse("A.part01.rar").unwrap().key(), parse("a.part76.rar").unwrap().key());
        assert_ne!(parse("a.part01.rar").unwrap().key(), parse("a.rar").unwrap().key());
        assert!(parse("a.part01.rar").unwrap().is_entry());
        assert!(!parse("a.part02.rar").unwrap().is_entry());
        assert!(parse("a.zip").unwrap().is_entry());
        assert!(!parse("a.z01").unwrap().is_entry());
        assert!(parse("a.7z.001").unwrap().is_entry());
        assert_eq!(parse("a.7z.001").unwrap().stem(), "a");
        assert_eq!(parse("movie.mkv.001").unwrap().stem(), "movie.mkv");
        for (name, ext) in [
            ("x.part02.rar", "rar"),
            ("x.r07", "rar"),
            ("x.z03", "zip"),
            ("x.7z.002", "7z"),
            ("https://h/p/movie.mkv.001?t=1", "mkv"),
            ("x.001", "001"),
            ("Report v1.2.001", "001"),
            ("x.ZIP", "zip"),
            ("x.exe", "exe"),
            ("noext", ""),
        ] {
            assert_eq!(effective_ext(name), ext, "{name}");
        }
    }
}
