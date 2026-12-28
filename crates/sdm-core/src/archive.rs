//! Archive extraction for the "Extract" post-download action.
//!
//! zip (including ZipCrypto and AES passwords) and 7z (including AES-256) are read in-process.
//! RAR is handed to an installed 7-Zip or WinRAR (`7z.exe` / `UnRAR.exe`), started directly
//! (never through a shell) with no console window.
//!
//! Multi-part sets ([`extract_set`], names per [`sdm_proto::volumes`]):
//! - RAR volumes (`.part01.rar`, `.rar` + `.r00`): the tool, given the first volume.
//! - Spanned zip (`.z01` … `.zip`): 7-Zip only.
//! - Byte splits (`.7z.001`, `.zip.001`): read in-process through [`Chained`], no temp join.
//! - Any other byte split (`movie.mkv.001`): joined into one file.
//!
//! Safety:
//! - Entry names are sanitised: no absolute paths, drive letters or `..` (zip-slip).
//! - The declared unpacked size is checked against free disk space first.
//! - Files are written to a hidden staging folder next to the archive and moved into place
//!   only when everything succeeded, so a wrong password or a broken archive leaves nothing
//!   half-extracted.
//! - If all entries share one top folder, that folder is placed next to the archive;
//!   otherwise they go into a folder named after the archive. Existing folders are never
//!   merged into: a numbered name is used instead.

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use sdm_proto::volumes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    SevenZ,
    Rar,
    /// `.z01` … `.zip` (needs 7-Zip).
    SpannedZip,
}

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("the archive is password-protected and none of the saved passwords fit")]
    Password,
    #[error("a part is missing: {0}")]
    MissingVolume(String),
    #[error("not enough disk space to extract: needs {need} bytes, {free} free")]
    NoSpace { need: u64, free: u64 },
    #[error("{0}")]
    Unsupported(String),
    #[error("broken archive: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    /// The folder (or single file) created next to the archive.
    pub dest: PathBuf,
    pub files: usize,
    pub bytes: u64,
}

/// Archive type by file name. Only the first volume of a multi-part RAR (`.part1.rar`) counts.
pub fn kind_of(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    if name.ends_with(".zip") {
        return Some(Kind::Zip);
    }
    if name.ends_with(".7z") {
        return Some(Kind::SevenZ);
    }
    if let Some(stem) = name.strip_suffix(".rar") {
        if let Some((_, part)) = stem.rsplit_once(".part")
            && part.chars().all(|c| c.is_ascii_digit())
            && part.trim_start_matches('0') != "1"
        {
            return None;
        }
        return Some(Kind::Rar);
    }
    None
}

/// Extract `archive` next to itself, trying no password and then each of `passwords`.
pub fn extract(archive: &Path, passwords: &[String], free_space: fn(&Path) -> Option<u64>) -> Result<Extracted, ExtractError> {
    let kind = kind_of(archive).ok_or_else(|| ExtractError::Unsupported("not a zip, 7z or rar archive".into()))?;
    let dir = archive.parent().unwrap_or(Path::new(".")).to_path_buf();
    let job = Job { kind, source: Source::File(archive), multi: false };
    run_job(&job, &dir, &archive_stem(archive), passwords, free_space)
}

/// Extract a complete multi-part set next to its parts. `parts` are all the files of one
/// set (any order); the caller checks the set is complete. Nothing is deleted here.
pub fn extract_set(parts: &[PathBuf], passwords: &[String], free_space: fn(&Path) -> Option<u64>) -> Result<Extracted, ExtractError> {
    let mut parts: Vec<(PathBuf, volumes::Volume)> = parts
        .iter()
        .map(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            volumes::parse(&name).map(|v| (p.clone(), v)).ok_or_else(|| ExtractError::Unsupported(format!("{name} isn't part of a set")))
        })
        .collect::<Result<_, _>>()?;
    let Some(first) = parts.first().map(|(_, v)| v.clone()) else {
        return Err(ExtractError::Unsupported("no parts".into()));
    };
    if parts.iter().any(|(_, v)| v.key() != first.key()) {
        return Err(ExtractError::Unsupported("the parts belong to different sets".into()));
    }
    // Spanned zip: ".zip" (no index) sorts last.
    parts.sort_by_key(|(_, v)| v.index.unwrap_or(u32::MAX));
    let entry = parts
        .iter()
        .find(|(_, v)| v.is_entry())
        .map(|(p, _)| p.clone())
        .ok_or_else(|| ExtractError::MissingVolume(first.name_of(if first.scheme == volumes::Scheme::ZipSpanned { None } else { Some(0) })))?;
    let dir = entry.parent().unwrap_or(Path::new(".")).to_path_buf();
    let paths: Vec<PathBuf> = parts.iter().map(|(p, _)| p.clone()).collect();
    let multi = paths.len() > 1;
    let stem = first.stem().to_string();
    let job = match (first.scheme, first.archive_ext().as_str()) {
        (volumes::Scheme::RarNew | volumes::Scheme::RarOld, _) => Job { kind: Kind::Rar, source: Source::File(&entry), multi },
        (volumes::Scheme::ZipSpanned, _) if !multi => Job { kind: Kind::Zip, source: Source::File(&entry), multi },
        (volumes::Scheme::ZipSpanned, _) => Job { kind: Kind::SpannedZip, source: Source::File(&entry), multi },
        (volumes::Scheme::Split, "zip") => Job { kind: Kind::Zip, source: Source::Chain(&paths), multi },
        (volumes::Scheme::Split, "7z") => Job { kind: Kind::SevenZ, source: Source::Chain(&paths), multi },
        (volumes::Scheme::Split, _) => return join(&paths, &dir, &first.base, free_space),
    };
    run_job(&job, &dir, &stem, passwords, free_space)
}

/// What to unpack and how to read it.
struct Job<'a> {
    kind: Kind,
    source: Source<'a>,
    /// Part of a multi-part set (a truncated read then means a missing part).
    multi: bool,
}

enum Source<'a> {
    File(&'a Path),
    /// Byte-split volumes, in order, read as one stream.
    Chain(&'a [PathBuf]),
}

trait ReadSeek: Read + io::Seek {}
impl<T: Read + io::Seek> ReadSeek for T {}

impl Source<'_> {
    fn open(&self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(match self {
            Source::File(p) => Box::new(io::BufReader::new(fs::File::open(p)?)),
            Source::Chain(ps) => Box::new(io::BufReader::new(Chained::open(ps)?)),
        })
    }

    fn path(&self) -> &Path {
        match self {
            Source::File(p) => p,
            Source::Chain(ps) => &ps[0],
        }
    }
}

fn run_job(job: &Job, dir: &Path, stem: &str, passwords: &[String], free_space: fn(&Path) -> Option<u64>) -> Result<Extracted, ExtractError> {
    let dir = dir.to_path_buf();
    let stage = dir.join(format!(".{stem}.sdm-extract"));
    let mut candidates: Vec<Option<&str>> = vec![None];
    candidates.extend(passwords.iter().map(|p| p.as_str()).filter(|p| !p.is_empty()).map(Some));
    let mut last = ExtractError::Password;
    for pw in candidates {
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage)?;
        let r = match job.kind {
            Kind::Zip => job.source.open().map_err(ExtractError::Io).and_then(|r| zip_into(r, &stage, pw, &dir, free_space)),
            Kind::SevenZ => job.source.open().map_err(ExtractError::Io).and_then(|r| sevenz_into(r, &stage, pw, &dir, free_space)),
            Kind::Rar | Kind::SpannedZip => tool_into(job.kind, job.source.path(), &stage, pw, job.multi),
        };
        // A set whose data ends early is missing a part, not broken.
        let r = match r {
            Err(ExtractError::Corrupt(_)) if job.multi && matches!(job.source, Source::Chain(_)) => {
                Err(ExtractError::MissingVolume("the set ends early (the last part is missing or incomplete)".into()))
            }
            Err(ExtractError::Io(e)) if job.multi && e.kind() == io::ErrorKind::UnexpectedEof => {
                Err(ExtractError::MissingVolume("the set ends early (the last part is missing or incomplete)".into()))
            }
            r => r,
        };
        match r {
            Ok((files, bytes)) => {
                if let Some(zone) = zone_of(job.source.path()) {
                    mark_tree(&stage, &zone);
                }
                let dest = settle(&stage, &dir, stem)?;
                return Ok(Extracted { dest, files, bytes });
            }
            Err(ExtractError::Password) => last = ExtractError::Password,
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(e);
            }
        }
    }
    let _ = fs::remove_dir_all(&stage);
    Err(last)
}

/// `path:Zone.Identifier`, the NTFS stream that holds Windows' Mark-of-the-Web.
fn zone_stream(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(":Zone.Identifier");
    PathBuf::from(s)
}

/// The archive's Mark-of-the-Web, if it has one (a downloaded file does once the scan ran).
pub fn zone_of(archive: &Path) -> Option<Vec<u8>> {
    if !cfg!(windows) {
        return None;
    }
    fs::read(zone_stream(archive)).ok().filter(|z| !z.is_empty())
}

/// Give every file under `root` (a folder or one file) the archive's mark, so Windows still
/// warns before running something that came from the internet: extracting must not wash
/// the mark off. Drives without streams (FAT32, exFAT) can't hold it; those are skipped.
/// Returns how many files were marked.
pub fn mark_tree(root: &Path, zone: &[u8]) -> usize {
    let mut n = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                if let Ok(rd) = fs::read_dir(&p) {
                    stack.extend(rd.flatten().map(|e| e.path()));
                }
            }
            Ok(m) if m.is_file() => n += usize::from(fs::write(zone_stream(&p), zone).is_ok()),
            _ => {}
        }
    }
    n
}

/// "photos.zip" → "photos", "backup.part1.rar" → "backup".
fn archive_stem(p: &Path) -> String {
    let name = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".into());
    match rfind_ascii_ci(&name, ".part") {
        Some(i) if name[i + 5..].chars().all(|c| c.is_ascii_digit()) && i > 0 => name[..i].to_string(),
        _ => name,
    }
}

/// Where ASCII `needle` last occurs in `hay`, ignoring ASCII case. The index is valid in
/// `hay` itself (lower-casing other characters can change their length: 'İ').
fn rfind_ascii_ci(hay: &str, needle: &str) -> Option<usize> {
    let n = needle.len();
    (0..=hay.len().checked_sub(n)?).rev().find(|&i| hay.as_bytes()[i..i + n].eq_ignore_ascii_case(needle.as_bytes()))
}

/// [`rfind_ascii_ci`], first occurrence.
fn find_ascii_ci(hay: &str, needle: &str) -> Option<usize> {
    let n = needle.len();
    (0..=hay.len().checked_sub(n)?).find(|&i| hay.as_bytes()[i..i + n].eq_ignore_ascii_case(needle.as_bytes()))
}

/// Move the staged files into place; returns the created folder (or single file).
fn settle(stage: &Path, dir: &Path, stem: &str) -> io::Result<PathBuf> {
    let top: Vec<fs::DirEntry> = fs::read_dir(stage)?.collect::<io::Result<_>>()?;
    let dest = if top.len() == 1 {
        // One top-level entry: place it directly next to the archive.
        let only = top[0].path();
        let dest = unique(&dir.join(top[0].file_name()));
        fs::rename(&only, &dest)?;
        fs::remove_dir(stage)?;
        dest
    } else {
        let dest = unique(&dir.join(stem));
        fs::rename(stage, &dest)?;
        dest
    };
    Ok(dest)
}

/// `path`, or `path (2)`, `path (3)`… whichever doesn't exist yet.
fn unique(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let (stem, ext) = match (path.file_stem(), path.extension()) {
        (Some(s), Some(e)) if path.is_file() => (s.to_string_lossy().into_owned(), format!(".{}", e.to_string_lossy())),
        _ => (path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), String::new()),
    };
    (2..)
        .map(|n| parent.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("some free name")
}

/// Turn an archive entry name into a safe relative path, or None to skip it.
pub fn safe_relative(name: &str) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let mut out = PathBuf::new();
    for part in name.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            p if p.contains(':') => return None,
            p => {
                let clean = sdm_rules::clean_name(p);
                if clean.is_empty() {
                    return None;
                }
                out.push(clean);
            }
        }
    }
    if out.as_os_str().is_empty() || out.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(out)
}

fn check_space(need: u64, dir: &Path, free_space: fn(&Path) -> Option<u64>) -> Result<(), ExtractError> {
    const MARGIN: u64 = 64 << 20;
    if let Some(free) = free_space(dir)
        && free < need.saturating_add(MARGIN)
    {
        return Err(ExtractError::NoSpace { need, free });
    }
    Ok(())
}

fn write_entry(stage: &Path, rel: &Path, mut data: impl Read) -> io::Result<u64> {
    let out = stage.join(rel);
    if let Some(p) = out.parent() {
        fs::create_dir_all(p)?;
    }
    let mut f = fs::File::create(&out)?;
    io::copy(&mut data, &mut f)
}

fn zip_into(
    reader: impl Read + io::Seek,
    stage: &Path,
    pw: Option<&str>,
    dir: &Path,
    free_space: fn(&Path) -> Option<u64>,
) -> Result<(usize, u64), ExtractError> {
    let corrupt = |e: zip::result::ZipError| ExtractError::Corrupt(e.to_string());
    let mut z = zip::ZipArchive::new(reader).map_err(corrupt)?;
    let need: u64 = (0..z.len()).filter_map(|i| z.by_index_raw(i).ok().map(|f| f.size())).sum();
    check_space(need, dir, free_space)?;
    let (mut files, mut bytes) = (0, 0);
    for i in 0..z.len() {
        let entry = match pw {
            Some(p) => z.by_index_decrypt(i, p.as_bytes()),
            None => z.by_index(i),
        };
        let entry = match entry {
            Ok(e) => e,
            Err(zip::result::ZipError::InvalidPassword) => return Err(ExtractError::Password),
            Err(zip::result::ZipError::UnsupportedArchive(m)) if m == zip::result::ZipError::PASSWORD_REQUIRED => {
                return Err(ExtractError::Password);
            }
            Err(e) => return Err(corrupt(e)),
        };
        let encrypted = entry.encrypted();
        let Some(rel) = entry.enclosed_name().and_then(|p| safe_relative(&p.to_string_lossy())) else { continue };
        if entry.is_dir() {
            fs::create_dir_all(stage.join(&rel))?;
            continue;
        }
        match write_entry(stage, &rel, entry) {
            Ok(n) => {
                files += 1;
                bytes += n;
            }
            // ZipCrypto lets ~1 in 256 wrong passwords through the header check; the
            // checksum at the end of the entry catches them.
            Err(_) if encrypted => return Err(ExtractError::Password),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(ExtractError::Corrupt(e.to_string())),
            Err(e) => return Err(e.into()),
        }
    }
    Ok((files, bytes))
}

fn sevenz_into(
    reader: impl Read + io::Seek,
    stage: &Path,
    pw: Option<&str>,
    dir: &Path,
    free_space: fn(&Path) -> Option<u64>,
) -> Result<(usize, u64), ExtractError> {
    use sevenz_rust2::{ArchiveReader, Error as E, Password};
    let map = |e: E| match e {
        E::PasswordRequired | E::MaybeBadPassword(_) => ExtractError::Password,
        E::Io(e, _) => ExtractError::Io(e),
        e => ExtractError::Corrupt(e.to_string()),
    };
    let password = pw.map(Password::from).unwrap_or_else(Password::empty);
    let mut r = ArchiveReader::new(reader, password).map_err(map)?;
    let need: u64 = r.archive().files.iter().map(|f| f.size()).sum();
    check_space(need, dir, free_space)?;
    let (mut files, mut bytes) = (0usize, 0u64);
    let mut io_err: Option<io::Error> = None;
    let res = r.for_each_entries(|entry, data| {
        let Some(rel) = safe_relative(entry.name()) else {
            io::copy(data, &mut io::sink())?;
            return Ok(true);
        };
        if entry.is_directory() {
            fs::create_dir_all(stage.join(&rel)).map_err(|e| E::Io(e, String::new().into()))?;
            return Ok(true);
        }
        match write_entry(stage, &rel, data) {
            Ok(n) => {
                files += 1;
                bytes += n;
                Ok(true)
            }
            Err(e) => {
                let kind = e.kind();
                io_err = Some(e);
                Err(E::Io(io::Error::from(kind), String::new().into()))
            }
        }
    });
    if let Err(e) = res {
        // A wrong AES key shows up as garbage data (bad checksum) while reading.
        if pw.is_some() || matches!(e, E::PasswordRequired | E::MaybeBadPassword(_)) {
            if let Some(io) = io_err.filter(|e| e.kind() != io::ErrorKind::InvalidData) {
                return Err(io.into());
            }
            return Err(ExtractError::Password);
        }
        return Err(io_err.map(ExtractError::Io).unwrap_or_else(|| map(e)));
    }
    Ok((files, bytes))
}

/// The installed 7-Zip, if any.
fn seven_zip() -> Option<PathBuf> {
    program_files().into_iter().map(|b| b.join("7-Zip").join("7z.exe")).find(|p| p.is_file())
}

fn program_files() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"].iter().filter_map(|v| std::env::var_os(v).map(PathBuf::from)).collect()
}

/// An installed tool that can unpack RAR: 7-Zip, else WinRAR's UnRAR. `true` = 7-Zip.
fn rar_tool() -> Option<(PathBuf, bool)> {
    if let Some(p) = seven_zip() {
        return Some((p, true));
    }
    program_files().into_iter().map(|b| b.join("WinRAR").join("UnRAR.exe")).find(|p| p.is_file()).map(|p| (p, false))
}

/// Unpack with an external tool. For a set, `archive` is the first volume: both tools find
/// the next volumes by name.
fn tool_into(kind: Kind, archive: &Path, stage: &Path, pw: Option<&str>, multi: bool) -> Result<(usize, u64), ExtractError> {
    let (tool, is_7z) = match kind {
        Kind::SpannedZip => {
            (seven_zip().ok_or_else(|| ExtractError::Unsupported("extracting a split zip (.z01, .z02…) needs 7-Zip installed".into()))?, true)
        }
        _ => rar_tool().ok_or_else(|| ExtractError::Unsupported("extracting RAR needs 7-Zip or WinRAR installed".into()))?,
    };
    // Always pass a password so the tool never waits for one on the console.
    let pw_arg = format!("-p{}", pw.unwrap_or("-"));
    let mut cmd = std::process::Command::new(&tool);
    if is_7z {
        cmd.arg("x").arg("-y").arg(pw_arg).arg(format!("-o{}", stage.display())).arg("--").arg(archive);
    } else {
        cmd.arg("x").arg("-y").arg(pw_arg).arg("--").arg(archive).arg(format!("{}\\", stage.display()));
    }
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output()?;
    if !out.status.success() {
        let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let name = tool.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(classify(&name, out.status.code(), &text, multi));
    }
    let (mut files, mut bytes) = (0, 0);
    let mut stack = vec![stage.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)? {
            let e = e?;
            let m = e.metadata()?;
            if m.is_dir() {
                stack.push(e.path());
            } else {
                files += 1;
                bytes += m.len();
            }
        }
    }
    Ok((files, bytes))
}

/// Turn a failed 7-Zip / UnRAR run into an error from what it printed.
/// Exit codes alone don't tell: 7-Zip uses 2 ("fatal") for a wrong password, a missing
/// volume and a broken archive alike; UnRAR reports a missing volume as 3 (checksum error).
pub fn classify(tool: &str, code: Option<i32>, output: &str, multi: bool) -> ExtractError {
    let lower = output.to_lowercase();
    // UnRAR: "Cannot find volume x.part3.rar"; 7-Zip: "Missing volume : x.part3.rar".
    for marker in ["cannot find volume", "missing volume"] {
        if let Some(i) = find_ascii_ci(output, marker) {
            let rest = &output[i + marker.len()..];
            let name = rest.trim_start_matches([' ', ':', '\t']).lines().next().unwrap_or("").trim();
            return ExtractError::MissingVolume(if name.is_empty() { "a volume".into() } else { name.to_string() });
        }
    }
    if multi && lower.contains("unexpected end of archive") {
        return ExtractError::MissingVolume("the set ends early (the last part is missing or incomplete)".into());
    }
    if lower.contains("wrong password") || lower.contains("incorrect password") || (code == Some(11) && tool.to_lowercase().starts_with("unrar")) {
        return ExtractError::Password;
    }
    let detail = output
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("Total errors") && !l.chars().all(|c| c == '-'))
        .unwrap_or("");
    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "?".into());
    ExtractError::Corrupt(if detail.is_empty() { format!("{tool} exited with {code}") } else { format!("{tool} exited with {code}: {detail}") })
}

/// Join a plain byte split (`movie.mkv.001`, `.002`…) into `name` next to the parts.
fn join(parts: &[PathBuf], dir: &Path, name: &str, free_space: fn(&Path) -> Option<u64>) -> Result<Extracted, ExtractError> {
    let need: u64 = parts.iter().map(|p| fs::metadata(p).map(|m| m.len())).sum::<io::Result<u64>>()?;
    check_space(need, dir, free_space)?;
    let clean = sdm_rules::clean_name(name);
    let clean = if clean.is_empty() { "joined".to_string() } else { clean };
    let stage = dir.join(format!(".{clean}.sdm-join"));
    let res = (|| -> io::Result<u64> {
        let mut out = io::BufWriter::new(fs::File::create(&stage)?);
        let mut n = 0;
        for p in parts {
            n += io::copy(&mut fs::File::open(p)?, &mut out)?;
        }
        io::Write::flush(&mut out)?;
        Ok(n)
    })();
    let bytes = match res {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_file(&stage);
            return Err(e.into());
        }
    };
    if let Some(zone) = parts.first().and_then(|p| zone_of(p)) {
        mark_tree(&stage, &zone);
    }
    let dest = unique(&dir.join(&clean));
    fs::rename(&stage, &dest)?;
    Ok(Extracted { dest, files: 1, bytes })
}

/// Several files read as one: `Read + Seek` over byte-split volumes, in order.
pub struct Chained {
    files: Vec<fs::File>,
    /// Start offset of each file in the joined stream, plus the total length at the end.
    starts: Vec<u64>,
    pos: u64,
}

impl Chained {
    pub fn open(paths: &[PathBuf]) -> io::Result<Chained> {
        let mut files = Vec::with_capacity(paths.len());
        let mut starts = vec![0u64];
        for p in paths {
            let f = fs::File::open(p)?;
            let len = f.metadata()?.len();
            starts.push(starts.last().copied().unwrap_or(0) + len);
            files.push(f);
        }
        Ok(Chained { files, starts, pos: 0 })
    }

    fn len(&self) -> u64 {
        self.starts.last().copied().unwrap_or(0)
    }
}

impl Read for Chained {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos >= self.len() || buf.is_empty() {
                return Ok(0);
            }
            // The file holding `pos`: the last start that is <= pos.
            let i = self.starts.partition_point(|&s| s <= self.pos) - 1;
            let offset = self.pos - self.starts[i];
            let f = &mut self.files[i];
            io::Seek::seek(f, io::SeekFrom::Start(offset))?;
            let room = (self.starts[i + 1] - self.pos).min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..room])?;
            if n == 0 {
                // The file shrank since it was opened; skip the rest of it.
                self.pos = self.starts[i + 1];
                continue;
            }
            self.pos += n as u64;
            return Ok(n);
        }
    }
}

impl io::Seek for Chained {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let target = match to {
            io::SeekFrom::Start(n) => n as i128,
            io::SeekFrom::End(d) => self.len() as i128 + d as i128,
            io::SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if target < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_whose_lowercase_is_longer_dont_panic() {
        // 'İ' lower-cases to two characters: indices into a lowercased copy don't fit.
        assert_eq!(archive_stem(Path::new("İİİİbackup.PART1.rar")), "İİİİbackup");
        assert_eq!(archive_stem(Path::new("İİİİİİ.part")), "İİİİİİ");
        assert_eq!(archive_stem(Path::new("photos.zip")), "photos");
        match classify("7z", Some(2), "İİİİİİİİ Missing volume : İx.7z.003\n", true) {
            ExtractError::MissingVolume(v) => assert_eq!(v, "İx.7z.003"),
            e => panic!("{e:?}"),
        }
        assert_eq!(find_ascii_ci("aİB", "b"), Some(3));
        assert_eq!(rfind_ascii_ci("ab", "abc"), None);
    }

    #[test]
    #[cfg(windows)]
    fn extracted_files_keep_the_mark_of_the_web() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("tools.zip");
        let mut z = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        // Not an .exe: Defender quarantines a marked fake executable, which is the point of
        // the mark but makes a flaky test.
        z.start_file("tool.bin", opts).unwrap();
        z.write_all(b"data").unwrap();
        z.start_file("docs/readme.txt", opts).unwrap();
        z.write_all(b"hello").unwrap();
        z.finish().unwrap();
        let zone = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/tools.zip\r\n";
        fs::write(zone_stream(&zip_path), zone).unwrap();

        let out = extract(&zip_path, &[], |_| None).unwrap();
        for f in [out.dest.join("tool.bin"), out.dest.join("docs").join("readme.txt")] {
            assert_eq!(fs::read(zone_stream(&f)).unwrap(), zone, "{}", f.display());
        }

        // An archive without a mark gives its files none.
        let plain = tmp.path().join("plain.zip");
        fs::copy(&zip_path, &plain).unwrap();
        let _ = fs::remove_file(zone_stream(&plain));
        assert!(zone_of(&plain).is_none());
        let out = extract(&plain, &[], |_| None).unwrap();
        assert!(fs::read(zone_stream(&out.dest.join("tool.bin"))).is_err());
    }

    #[test]
    fn chained_reads_and_seeks_across_files() {
        let dir = std::env::temp_dir().join(format!("sdm-chain-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let mut paths = Vec::new();
        for (i, chunk) in data.chunks(300).enumerate() {
            let p = dir.join(format!("c.{:03}", i + 1));
            fs::write(&p, chunk).unwrap();
            paths.push(p);
        }
        let mut c = Chained::open(&paths).unwrap();
        let mut all = Vec::new();
        c.read_to_end(&mut all).unwrap();
        assert_eq!(all, data);
        use io::Seek;
        c.seek(io::SeekFrom::Start(295)).unwrap();
        let mut ten = [0u8; 10];
        c.read_exact(&mut ten).unwrap();
        assert_eq!(&ten[..], &data[295..305]);
        assert_eq!(c.seek(io::SeekFrom::End(-1)).unwrap(), 999);
        assert_eq!(c.read(&mut ten).unwrap(), 1);
        assert_eq!(c.read(&mut ten).unwrap(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tool_output_is_classified() {
        let missing = "Extracting from set.part2.rar\nCannot find volume set.part3.rar     \nsrc\\data.bin - checksum error\nTotal errors: 1";
        assert!(matches!(classify("UnRAR.exe", Some(3), missing, true), ExtractError::MissingVolume(n) if n == "set.part3.rar"));
        assert!(matches!(classify("7z.exe", Some(2), "ERROR: Missing volume : x.7z.003", true), ExtractError::MissingVolume(n) if n == "x.7z.003"));
        assert!(matches!(classify("7z.exe", Some(2), "ERROR: Unexpected end of archive", true), ExtractError::MissingVolume(_)));
        assert!(matches!(classify("7z.exe", Some(2), "ERROR: Unexpected end of archive", false), ExtractError::Corrupt(_)));
        assert!(matches!(classify("UnRAR.exe", Some(11), "Incorrect password for src\\data.bin", false), ExtractError::Password));
        assert!(matches!(classify("7z.exe", Some(2), "ERROR: Wrong password : a.txt", false), ExtractError::Password));
        // 7-Zip's exit code 2 alone is not a password problem.
        match classify("7z.exe", Some(2), "ERROR: Headers Error\n\nTotal errors: 1", false) {
            ExtractError::Corrupt(m) => assert!(m.contains("Headers Error"), "{m}"),
            e => panic!("{e:?}"),
        }
    }
}
