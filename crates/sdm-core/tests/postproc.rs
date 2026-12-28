//! Post-download actions and archive extraction (roadmap 4.3).

use sdm_core::archive::{self, ExtractError, Kind};
use sdm_core::postproc::{self, Env};
use sdm_proto::{DownloadInfo, PostAction, Settings, Status};
use std::io::Write;
use std::path::{Path, PathBuf};

fn roomy(_: &Path) -> Option<u64> {
    Some(u64::MAX / 2)
}

fn tiny(_: &Path) -> Option<u64> {
    Some(1000)
}

fn no_open(_: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("no desktop in tests"))
}

fn env() -> Env {
    Env { client: sdm_engine::reqwest::Client::new(), open: no_open, free_space: roomy }
}

/// Build a zip: (name, data); `pw` = None plain, Some((pw, aes)) encrypted.
fn make_zip(path: &Path, files: &[(&str, &[u8])], pw: Option<(&str, bool)>) {
    use zip::write::SimpleFileOptions;
    if let Some((p, false)) = pw {
        return make_zipcrypto(path, files, p);
    }
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in files {
        let mut o = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        if let Some((p, _)) = pw {
            o = o.with_aes_encryption(zip::AesMode::Aes256, p);
        }
        z.start_file(*name, o).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap();
}

fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (i, v) in t.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *v = c;
    }
    t
}

/// The legacy "ZipCrypto" format (what most old password-protected zips use). The zip
/// crate can read it but deliberately won't write it, so the test writes it by hand.
fn make_zipcrypto(path: &Path, files: &[(&str, &[u8])], pw: &str) {
    let t = crc_table();
    let upd = |c: u32, b: u8| t[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    let crc32 = |d: &[u8]| !d.iter().fold(!0u32, |c, &b| upd(c, b));
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in files {
        let crc = crc32(data);
        let (mut k0, mut k1, mut k2) = (0x1234_5678u32, 0x2345_6789u32, 0x3456_7890u32);
        let update = |b: u8, k0: &mut u32, k1: &mut u32, k2: &mut u32| {
            *k0 = upd(*k0, b);
            *k1 = k1.wrapping_add(*k0 & 0xff).wrapping_mul(134_775_813).wrapping_add(1);
            *k2 = upd(*k2, (*k1 >> 24) as u8);
        };
        for b in pw.bytes() {
            update(b, &mut k0, &mut k1, &mut k2);
        }
        let mut header = [0x5Au8; 12];
        header[11] = (crc >> 24) as u8;
        let mut enc = Vec::with_capacity(12 + data.len());
        for &b in header.iter().chain(data.iter()) {
            let tmp = (k2 | 2) & 0xffff;
            enc.push(b ^ ((tmp.wrapping_mul(tmp ^ 1) >> 8) & 0xff) as u8);
            update(b, &mut k0, &mut k1, &mut k2);
        }
        let offset = out.len() as u32;
        let fields = |v: &mut Vec<u8>| {
            v.extend_from_slice(&20u16.to_le_bytes()); // version needed
            v.extend_from_slice(&1u16.to_le_bytes()); // flags: encrypted
            v.extend_from_slice(&0u16.to_le_bytes()); // stored
            v.extend_from_slice(&0u16.to_le_bytes()); // time
            v.extend_from_slice(&0x21u16.to_le_bytes()); // date 1980-01-01
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes()); // extra
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        fields(&mut out);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&enc);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // made by
        fields(&mut central);
        central.extend_from_slice(&[0u8; 8]); // comment len, disk, internal attrs, external attrs (low)
        central.extend_from_slice(&[0u8; 2]); // external attrs (high)
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(path, out).unwrap();
}

fn make_7z(path: &Path, src_dir: &Path, pw: Option<&str>) {
    match pw {
        Some(p) => sevenz_rust2::compress_to_path_encrypted(src_dir, path, p.into()).unwrap(),
        None => sevenz_rust2::compress_to_path(src_dir, path).unwrap(),
    }
}

fn read(p: impl AsRef<Path>) -> String {
    String::from_utf8(std::fs::read(p).unwrap()).unwrap()
}

#[test]
fn kinds_and_safe_names() {
    assert_eq!(archive::kind_of(Path::new("a/b/Photos.ZIP")), Some(Kind::Zip));
    assert_eq!(archive::kind_of(Path::new("x.7z")), Some(Kind::SevenZ));
    assert_eq!(archive::kind_of(Path::new("movie.part1.rar")), Some(Kind::Rar));
    assert_eq!(archive::kind_of(Path::new("movie.part01.rar")), Some(Kind::Rar));
    assert_eq!(archive::kind_of(Path::new("movie.part2.rar")), None, "later volumes are skipped");
    assert_eq!(archive::kind_of(Path::new("notes.txt")), None);
    assert_eq!(archive::safe_relative("dir/sub/file.txt"), Some(PathBuf::from("dir").join("sub").join("file.txt")));
    assert_eq!(archive::safe_relative("dir\\file.txt"), Some(PathBuf::from("dir").join("file.txt")));
    assert_eq!(archive::safe_relative("../evil.exe"), None);
    assert_eq!(archive::safe_relative("a/../../evil.exe"), None);
    assert_eq!(archive::safe_relative("C:/Windows/evil.exe"), None);
    assert_eq!(archive::safe_relative("/etc/passwd"), Some(PathBuf::from("etc").join("passwd")), "made relative");
    assert_eq!(archive::safe_relative("./"), None);
}

#[test]
fn zip_plain_goes_into_a_folder_named_after_it() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("photos.zip");
    make_zip(&a, &[("one.txt", b"1"), ("sub/two.txt", b"22")], None);
    let x = archive::extract(&a, &[], roomy).unwrap();
    assert_eq!(x.dest, d.path().join("photos"));
    assert_eq!((x.files, x.bytes), (2, 3));
    assert_eq!(read(d.path().join("photos/sub/two.txt")), "22");
    // Again: never merges into an existing folder.
    let x = archive::extract(&a, &[], roomy).unwrap();
    assert_eq!(x.dest, d.path().join("photos (2)"));
    // No staging folder left behind.
    assert!(!std::fs::read_dir(d.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("sdm-extract")));
}

#[test]
fn single_top_folder_is_not_nested_twice() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("release-1.2.zip");
    make_zip(&a, &[("app-1.2/readme.md", b"hi"), ("app-1.2/bin/app.exe", b"MZ")], None);
    let x = archive::extract(&a, &[], roomy).unwrap();
    assert_eq!(x.dest, d.path().join("app-1.2"));
    assert_eq!(read(d.path().join("app-1.2/readme.md")), "hi");
}

#[test]
fn password_protected_zips_use_the_saved_passwords() {
    for aes in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("secret.zip");
        let body = vec![b'x'; 200_000];
        make_zip(&a, &[("secret.bin", &body), ("note.txt", b"ok")], Some(("hunter2", aes)));
        // No passwords: refused, nothing left behind.
        assert!(matches!(archive::extract(&a, &[], roomy), Err(ExtractError::Password)), "aes={aes}");
        // Wrong ones first, then the right one.
        let pws: Vec<String> = ["letmein", "", "password1", "hunter2"].iter().map(|s| s.to_string()).collect();
        let x = archive::extract(&a, &pws, roomy).unwrap();
        assert_eq!(x.files, 2, "aes={aes}");
        assert_eq!(std::fs::read(x.dest.join("secret.bin")).unwrap(), body);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2, "archive + one folder");
    }
}

#[test]
fn sevenz_plain_and_encrypted() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(src.join("inner")).unwrap();
    std::fs::write(src.join("a.txt"), "alpha").unwrap();
    std::fs::write(src.join("inner/b.txt"), "beta").unwrap();
    let out = d.path().join("out");
    std::fs::create_dir_all(&out).unwrap();

    let plain = out.join("bundle.7z");
    make_7z(&plain, &src, None);
    let x = archive::extract(&plain, &[], roomy).unwrap();
    assert_eq!(x.files, 2);
    assert_eq!(read(x.dest.join("inner/b.txt")), "beta");

    let locked = out.join("locked.7z");
    make_7z(&locked, &src, Some("s3cret"));
    assert!(matches!(archive::extract(&locked, &["nope".into()], roomy), Err(ExtractError::Password)));
    let x = archive::extract(&locked, &["nope".into(), "s3cret".into()], roomy).unwrap();
    assert_eq!(read(x.dest.join("a.txt")), "alpha");
}

/// RAR goes through an installed WinRAR / 7-Zip; skipped when neither is installed.
#[test]
fn rar_via_installed_tool() {
    let rar = ["ProgramFiles", "ProgramW6432"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("WinRAR").join("Rar.exe"))
        .find(|p| p.is_file());
    let Some(rar) = rar else {
        eprintln!("WinRAR not installed; skipping");
        return;
    };
    let d = tempfile::tempdir().unwrap();
    // Source outside the archive's folder, so "docs" is free there.
    let src = d.path().join("src").join("docs");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "from rar").unwrap();
    let a = d.path().join("docs-pack.rar");
    let st = std::process::Command::new(&rar)
        .args(["a", "-ep1", "-idq", "-pRarPass1"])
        .arg(&a)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    assert!(matches!(archive::extract(&a, &["wrong".into()], roomy), Err(ExtractError::Password)));
    let x = archive::extract(&a, &["wrong".into(), "RarPass1".into()], roomy).unwrap();
    assert_eq!(x.dest, d.path().join("docs"), "single top folder kept");
    assert_eq!(read(x.dest.join("a.txt")), "from rar");
}

#[test]
fn refuses_when_the_disk_is_too_small() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("big.zip");
    make_zip(&a, &[("big.bin", &vec![0u8; 100_000])], None);
    assert!(matches!(archive::extract(&a, &[], tiny), Err(ExtractError::NoSpace { need: 100_000, .. })));
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "nothing extracted");
}

#[test]
fn broken_archives_are_reported() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("broken.zip");
    std::fs::write(&a, b"PK\x03\x04 definitely not a zip").unwrap();
    assert!(matches!(archive::extract(&a, &[], roomy), Err(ExtractError::Corrupt(_))));
}

fn info(path: &Path) -> DownloadInfo {
    DownloadInfo {
        id: 7,
        url: "https://dl.example.com/files/pack.zip".into(),
        file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
        file_path: Some(path.to_string_lossy().into_owned()),
        dest_dir: path.parent().unwrap().to_string_lossy().into_owned(),
        status: Status::Completed,
        total: Some(10),
        downloaded: 10,
        speed: 0.0,
        eta_secs: None,
        connections: 0,
        resumable: true,
        error: None,
        category: "Compressed".into(),
        created_at: 0,
        completed_at: Some(0),
        source: None,
        kind: "http".into(),
        queue: "main".into(),
        needs_link: false,
        page_url: None,
        needs_login: None,
        speed_limit: None,
    }
}

#[tokio::test]
async fn actions_run_in_order_and_failures_are_reported_not_fatal() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("pack.zip");
    make_zip(&a, &[("x.txt", b"x"), ("y.txt", b"y")], Some(("pw", true)));
    let s = Settings {
        download_dir: d.path().to_string_lossy().into_owned(),
        archive_passwords: vec!["pw".into()],
        ..Settings::default()
    };
    let actions = vec![
        PostAction::Extract { delete_archive: false },
        PostAction::Open,
        PostAction::Run { program: r"C:\Windows\System32\cmd.exe".into(), args: vec!["/c".into(), "echo {path}".into()] },
        PostAction::Move { folder: "Archives/{host}".into() },
        PostAction::Copy { folder: "Backup".into() },
    ];
    let (reports, path) = postproc::run(&info(&a), &actions, &s, &env()).await;
    let oks: Vec<(&str, bool)> = reports.iter().map(|r| (r.action, r.ok)).collect();
    assert_eq!(oks, [("extract", true), ("open", false), ("run", false), ("move", true), ("copy", true)], "{reports:#?}");
    assert!(reports[2].message.contains("Allowed programs"), "not allow-listed: {}", reports[2].message);
    assert_eq!(read(d.path().join("pack/x.txt")), "x");
    let moved = d.path().join("Archives").join("dl.example.com").join("pack.zip");
    assert_eq!(path.as_deref(), Some(moved.as_path()));
    assert!(moved.exists() && !a.exists());
    assert!(d.path().join("Backup/pack.zip").exists());
}

#[tokio::test]
async fn delete_after_extract_and_non_archives_are_skipped() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("pack.zip");
    make_zip(&a, &[("x.txt", b"x"), ("y.txt", b"y")], None);
    let s = Settings { download_dir: d.path().to_string_lossy().into_owned(), ..Settings::default() };
    let (reports, path) = postproc::run(&info(&a), &[PostAction::Extract { delete_archive: true }], &s, &env()).await;
    assert!(reports[0].ok && reports[0].message.contains("deleted the archive"), "{reports:?}");
    assert!(!a.exists() && path.is_none());

    let txt = d.path().join("readme.txt");
    std::fs::write(&txt, "hi").unwrap();
    let (reports, _) = postproc::run(&info(&txt), &[PostAction::Extract { delete_archive: true }], &s, &env()).await;
    assert!(reports.is_empty(), "plain files are left alone silently");
    assert!(txt.exists());
}

#[test]
fn program_allow_list_and_placeholders() {
    let s = Settings { allowed_programs: vec![r#""C:\Tools\scan.exe""#.into()], ..Settings::default() };
    assert!(postproc::program_allowed(r"c:/tools/SCAN.exe", &s));
    assert!(!postproc::program_allowed(r"C:\Tools\other.exe", &s));
    assert!(!postproc::program_allowed("", &s));
    let p = Path::new(r"C:\dl\my file.iso");
    let d = info(p);
    assert_eq!(postproc::expand_arg("--in={path}", p, &d), r"--in=C:\dl\my file.iso");
    assert_eq!(postproc::expand_arg("{dir}|{name}|{id}|{category}", p, &d), r"C:\dl|my file.iso|7|Compressed");
    // A malicious name stays one argument (no shell is involved).
    let evil = Path::new(r"C:\dl\a & del x.iso");
    assert_eq!(postproc::expand_arg("{name}", evil, &d), "a & del x.iso");
}

#[tokio::test]
async fn webhook_posts_json_and_retries_server_errors() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut bodies = Vec::new();
        // First attempt gets a 503, the retry a 200.
        for status in ["503 Service Unavailable", "200 OK"] {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let mut got = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some(i) = text.find("\r\n\r\n") {
                    let len: usize = text
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0);
                    if got.len() >= i + 4 + len {
                        bodies.push(text[i + 4..].to_string());
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let resp = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
        bodies
    });
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("report.pdf");
    std::fs::write(&f, "x").unwrap();
    let s = Settings::default();
    let hook = PostAction::Webhook { url: format!("http://127.0.0.1:{port}/sdm") };
    let (reports, _) = postproc::run(&info(&f), &[hook], &s, &env()).await;
    assert!(reports[0].ok, "{reports:?}");
    let bodies = server.await.unwrap();
    assert_eq!(bodies.len(), 2);
    let v: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(v["event"], "download.completed");
    assert_eq!(v["id"], 7);
    assert_eq!(v["name"], "report.pdf");

    let (reports, _) = postproc::run(&info(&f), &[PostAction::Webhook { url: "file:///etc/passwd".into() }], &s, &env()).await;
    assert!(!reports[0].ok);
}

// ------------------------------------------------------------------ multi-part sets

/// Deterministic, poorly compressible bytes.
fn noise(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// Split `file` into `parts` byte pieces named `{prefix}.001`…, removing the original.
fn split(file: &Path, parts: usize) -> Vec<PathBuf> {
    let data = std::fs::read(file).unwrap();
    std::fs::remove_file(file).unwrap();
    let size = data.len().div_ceil(parts);
    data.chunks(size)
        .enumerate()
        .map(|(i, c)| {
            let p = PathBuf::from(format!("{}.{:03}", file.display(), i + 1));
            std::fs::write(&p, c).unwrap();
            p
        })
        .collect()
}

fn part_info(path: &Path, id: i64, status: Status) -> DownloadInfo {
    DownloadInfo { id, status, ..info(path) }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn split_7z_extracts_once_after_the_last_part_in_any_order() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src").join("game");
    std::fs::create_dir_all(&src).unwrap();
    let big = noise(200_000, 1);
    std::fs::write(src.join("data.bin"), &big).unwrap();
    std::fs::write(src.join("readme.txt"), "hello").unwrap();
    let dl = d.path().join("dl");
    std::fs::create_dir_all(&dl).unwrap();
    let a = dl.join("Example.7z");
    make_7z(&a, &src, None);
    let parts = split(&a, 3);
    // Hide the parts as if still downloading; they "finish" in the order 3, 1, 2.
    let hidden: Vec<Vec<u8>> = parts.iter().map(|p| std::fs::read(p).unwrap()).collect();
    for p in &parts {
        std::fs::remove_file(p).unwrap();
    }
    let s = Settings { download_dir: dl.to_string_lossy().into_owned(), ..Settings::default() };
    let extract = [PostAction::Extract { delete_archive: true }];
    let mut sets = postproc::Sets::default();
    let mut done = [false; 3];
    let mut all_reports = Vec::new();
    for i in [2usize, 0, 1] {
        std::fs::write(&parts[i], &hidden[i]).unwrap();
        done[i] = true;
        let others: Vec<DownloadInfo> = (0..3)
            .map(|j| part_info(&parts[j], j as i64 + 1, if done[j] { Status::Completed } else { Status::Downloading }))
            .collect();
        let me = part_info(&parts[i], i as i64 + 1, Status::Completed);
        let (reports, _) = postproc::run_in(&me, &extract, &s, &env(), &others, &mut sets).await;
        all_reports.extend(reports);
    }
    assert_eq!(all_reports.len(), 1, "silent while waiting, one report at the end: {all_reports:#?}");
    assert!(all_reports[0].ok && all_reports[0].message.contains("3 parts") && all_reports[0].message.contains("deleted the parts"), "{all_reports:?}");
    // Two top-level entries → a folder named after the set ("Example", not "Example.7z").
    assert_eq!(std::fs::read(dl.join("Example").join("data.bin")).unwrap(), big);
    assert_eq!(names(&dl), ["Example"], "all parts deleted, nothing else touched");

    // A second part reporting in afterwards (two finished together) stays quiet.
    let me = part_info(&parts[1], 2, Status::Completed);
    let (reports, path) = postproc::run_in(&me, &extract, &s, &env(), &[], &mut sets).await;
    assert!(reports.is_empty() && path.is_none(), "{reports:?}");
}

#[tokio::test]
async fn a_later_part_picks_up_the_wait_without_its_own_extract_action() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("pack.zip");
    make_zip(&a, &[("x.bin", &noise(50_000, 2))], None);
    let parts = split(&a, 2);
    let s = Settings { download_dir: d.path().to_string_lossy().into_owned(), ..Settings::default() };
    let mut sets = postproc::Sets::default();
    let first = part_info(&parts[0], 1, Status::Completed);
    let second_running = part_info(&parts[1], 2, Status::Downloading);
    let (reports, _) =
        postproc::run_in(&first, &[PostAction::Extract { delete_archive: true }], &s, &env(), &[first.clone(), second_running], &mut sets).await;
    assert!(reports.is_empty(), "{reports:?}");
    let second = part_info(&parts[1], 2, Status::Completed);
    // The worker adds Extract (with the waiting part's delete choice) to a part that has none.
    assert_eq!(sets.waiting_on(&second), Some(true));
    let (reports, _) =
        postproc::run_in(&second, &[PostAction::Extract { delete_archive: false }], &s, &env(), &[first, second.clone()], &mut sets).await;
    assert!(reports[0].ok, "{reports:?}");
    assert_eq!(names(d.path()), ["x.bin"]);
    assert_eq!(sets.waiting_on(&second), None);
}

#[tokio::test]
async fn missing_parts_are_named_not_reported_as_a_wrong_password() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("pack.zip");
    make_zip(&a, &[("x.bin", &noise(90_000, 3))], None);
    let parts = split(&a, 3);
    let held = std::fs::read(&parts[1]).unwrap();
    std::fs::remove_file(&parts[1]).unwrap();
    let s = Settings { download_dir: d.path().to_string_lossy().into_owned(), ..Settings::default() };
    let (reports, _) = postproc::run(&part_info(&parts[2], 3, Status::Completed), &[PostAction::Extract { delete_archive: true }], &s, &env()).await;
    assert!(!reports[0].ok && reports[0].message.contains("missing pack.zip.002"), "{reports:?}");
    assert_eq!(names(d.path()), ["pack.zip.001", "pack.zip.003"], "nothing deleted");

    // The last part missing can't be seen from the names: the read ends early instead.
    std::fs::write(&parts[1], held).unwrap();
    std::fs::remove_file(&parts[2]).unwrap();
    let r = archive::extract_set(&parts[..2], &[], roomy);
    assert!(matches!(r, Err(ExtractError::MissingVolume(_))), "{r:?}");
}

#[test]
fn a_byte_split_plain_file_is_joined() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("movie.mkv");
    let data = noise(10_000, 4);
    std::fs::write(&f, &data).unwrap();
    let parts = split(&f, 4);
    let x = archive::extract_set(&parts, &[], roomy).unwrap();
    assert_eq!(x.dest, f);
    assert_eq!(std::fs::read(&f).unwrap(), data);
    assert!(matches!(archive::extract_set(&parts, &[], tiny), Err(ExtractError::NoSpace { .. })));
}

/// Multi-volume RAR through an installed WinRAR / 7-Zip; skipped when WinRAR isn't installed
/// (its Rar.exe makes the test set).
#[test]
fn rar_volumes_via_installed_tool() {
    let rar = ["ProgramFiles", "ProgramW6432"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("WinRAR").join("Rar.exe"))
        .find(|p| p.is_file());
    let Some(rar) = rar else {
        eprintln!("WinRAR not installed; skipping");
        return;
    };
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src").join("game");
    std::fs::create_dir_all(&src).unwrap();
    let big = noise(250_000, 5);
    std::fs::write(src.join("data.bin"), &big).unwrap();
    let dl = d.path().join("dl");
    std::fs::create_dir_all(&dl).unwrap();
    for (name, pw) in [("Example.rar", "-p-"), ("Secret.rar", "-pRarPass1")] {
        let st = std::process::Command::new(&rar).args(["a", "-v100k", "-m0", "-ep1", "-idq", pw]).arg(dl.join(name)).arg(&src).status().unwrap();
        assert!(st.success());
    }
    let set = |stem: &str| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = names(&dl).into_iter().filter(|n| n.starts_with(stem)).map(|n| dl.join(n)).collect();
        v.sort();
        v
    };
    let parts = set("Example.part");
    assert_eq!(parts.len(), 3, "{parts:?}");

    // Middle volume missing: named by the tool, not mistaken for a password problem.
    let hold = d.path().join("hold");
    std::fs::rename(&parts[1], &hold).unwrap();
    let r = archive::extract_set(&[parts[0].clone(), parts[2].clone()], &[], roomy);
    assert!(matches!(&r, Err(ExtractError::MissingVolume(n)) if n.contains("Example.part2.rar")), "{r:?}");
    std::fs::rename(&hold, &parts[1]).unwrap();

    // Given in any order, extraction starts from the first volume.
    let shuffled = [parts[2].clone(), parts[0].clone(), parts[1].clone()];
    let x = archive::extract_set(&shuffled, &[], roomy).unwrap();
    assert_eq!(std::fs::read(x.dest.join("data.bin")).unwrap(), big);

    let secret = set("Secret.part");
    assert!(matches!(archive::extract_set(&secret, &["nope".into()], roomy), Err(ExtractError::Password)));
    let x = archive::extract_set(&secret, &["nope".into(), "RarPass1".into()], roomy).unwrap();
    assert_eq!(std::fs::read(x.dest.join("data.bin")).unwrap(), big);
}
