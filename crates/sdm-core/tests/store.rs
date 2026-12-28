//! Catalog search, History and the full-text index.

use sdm_core::store::{Record, Scope, Store};
use sdm_proto::query::Query;
use sdm_proto::{DownloadInfo, Status};
use std::time::Instant;

const DAY: i64 = 86_400_000;
const NOW: i64 = 1_795_000_000_000;

fn rec(name: &str, url: &str, size: u64, status: Status, created: i64) -> Record {
    Record {
        info: DownloadInfo {
            id: 0,
            url: url.into(),
            file_name: Some(name.into()),
            file_path: Some(format!("C:/dl/{name}")),
            dest_dir: "C:/dl".into(),
            status,
            total: Some(size),
            downloaded: if status == Status::Completed { size } else { 0 },
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: sdm_proto::category_for(name).into(),
            created_at: created,
            completed_at: (status == Status::Completed).then_some(created + 1000),
            source: Some("ui".into()),
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        },
        headers: vec![],
        state_path: None,
        requested_name: None,
        checksum: None,
        post: vec![],
        quality: None,
        form: None,
    }
}

fn names(v: &[DownloadInfo]) -> Vec<&str> {
    v.iter().map(|d| d.file_name.as_deref().unwrap_or("")).collect()
}

fn find(s: &Store, q: &str) -> Vec<String> {
    names(&s.search(&Query::parse(q, NOW), Scope::All, 100).unwrap()).into_iter().map(String::from).collect()
}

#[test]
fn search_uses_words_filters_and_newest_first() {
    let s = Store::open_in_memory().unwrap();
    s.insert(&rec("ubuntu-26.04-desktop-amd64.iso", "https://releases.ubuntu.com/26.04/u.iso", 6 << 30, Status::Completed, NOW - 3 * DAY)).unwrap();
    s.insert(&rec("Annual Report 2026.pdf", "https://cdn.example.org/r.pdf", 2 << 20, Status::Failed, NOW - 40 * DAY)).unwrap();
    s.insert(&rec("数据集-2026年度报告.zip", "https://data.example.cn/d.zip", 120 << 20, Status::Completed, NOW - DAY)).unwrap();
    s.insert(&rec("ubuntu-server.iso", "https://releases.ubuntu.com/s.iso", 2 << 30, Status::Paused, NOW)).unwrap();

    assert_eq!(find(&s, "ubuntu"), ["ubuntu-server.iso", "ubuntu-26.04-desktop-amd64.iso"]);
    assert_eq!(find(&s, "UBUNTU desktop"), ["ubuntu-26.04-desktop-amd64.iso"]);
    // Substrings in the middle of a word, and CJK names without spaces.
    assert_eq!(find(&s, "nnual"), ["Annual Report 2026.pdf"]);
    assert_eq!(find(&s, "年度报告"), ["数据集-2026年度报告.zip"]);
    // Short words are not indexed but still checked.
    assert_eq!(find(&s, "26 pdf"), ["Annual Report 2026.pdf"]);
    assert_eq!(find(&s, "2026 -report"), ["数据集-2026年度报告.zip"]);
    // Filters only.
    assert_eq!(find(&s, "size:>1GB is:done"), ["ubuntu-26.04-desktop-amd64.iso"]);
    assert_eq!(find(&s, "site:example.org"), ["Annual Report 2026.pdf"]);
    assert_eq!(find(&s, "before:30d"), ["Annual Report 2026.pdf"]);
    assert_eq!(find(&s, "ext:zip"), ["数据集-2026年度报告.zip"]);
    assert!(find(&s, "nothing-like-this").is_empty());
    assert_eq!(find(&s, "").len(), 4);
    // A quote inside a word can't break the full-text query.
    assert!(find(&s, "ab\"c\"d'e").is_empty());
}

#[test]
fn renames_reindex_and_history_is_separate() {
    let s = Store::open_in_memory().unwrap();
    let a = s.insert(&rec("old-name.bin", "https://h.example/a", 10, Status::Completed, NOW - 90 * DAY)).unwrap();
    let b = s.insert(&rec("keep.bin", "https://h.example/b", 10, Status::Completed, NOW - 2 * DAY)).unwrap();
    let mut r = s.get(a).unwrap().unwrap().0;
    r.info.file_name = Some("renamed-file.bin".into());
    s.update(&r).unwrap();
    assert!(find(&s, "old-name").is_empty());
    assert_eq!(find(&s, "renamed"), ["renamed-file.bin"]);

    s.archive(&[a]).unwrap();
    assert_eq!(s.load_all().unwrap().len(), 1, "History rows are not loaded into the list");
    assert_eq!(s.history_count().unwrap(), 1);
    let hist = s.search(&Query::default(), Scope::History, 10).unwrap();
    assert_eq!(names(&hist), ["renamed-file.bin"]);
    assert!(s.get(a).unwrap().unwrap().1, "flagged as History");
    assert!(!s.delete_history(b).unwrap(), "list entries are not History");

    assert_eq!(s.purge_history(Some(NOW - 100 * DAY)).unwrap(), 0, "too recent");
    assert_eq!(s.purge_history(Some(NOW)).unwrap(), 1);
    assert!(s.get(a).unwrap().is_none());
    assert!(find(&s, "renamed").is_empty(), "the index forgets deleted rows");
    assert_eq!(find(&s, "keep"), ["keep.bin"]);
}

#[test]
fn an_old_catalog_gets_indexed_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("old.sqlite");
    {
        // A catalog from before the index existed.
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE downloads (id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, dest_dir TEXT NOT NULL,
               file_name TEXT, requested_name TEXT, file_path TEXT, state_path TEXT, status TEXT NOT NULL, total INTEGER,
               downloaded INTEGER NOT NULL DEFAULT 0, resumable INTEGER NOT NULL DEFAULT 0, error TEXT,
               category TEXT NOT NULL DEFAULT 'General', headers TEXT NOT NULL DEFAULT '[]', source TEXT,
               created_at INTEGER NOT NULL, completed_at INTEGER);
             INSERT INTO downloads (url, dest_dir, file_name, status, created_at)
               VALUES ('https://example.com/legacy.zip', 'C:/dl', 'legacy-archive.zip', 'completed', 1);",
        )
        .unwrap();
    }
    let s = Store::open(&db).unwrap();
    assert_eq!(find(&s, "legacy"), ["legacy-archive.zip"]);
    assert_eq!(s.load_all().unwrap().len(), 1);
}

/// Roadmap 4.6: search across 100k rows in under 50 ms (release build).
#[test]
fn search_100k_rows_is_fast() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("big.sqlite")).unwrap();
    let words = ["report", "ubuntu", "setup", "podcast", "lecture", "dataset", "backup", "photos", "invoice", "driver"];
    let exts = ["zip", "iso", "exe", "mp3", "mp4", "pdf"];
    let t = Instant::now();
    s.bulk(|ins| {
        for i in 0..100_000u64 {
            let w = words[(i % 10) as usize];
            let e = exts[(i % 6) as usize];
            let name = format!("{w}-{i:06}-v{}.{e}", i % 97);
            let url = format!("https://cdn{}.site{}.example/{w}/{i}.{e}", i % 7, i % 50);
            let status = if i % 13 == 0 { Status::Failed } else { Status::Completed };
            ins(&rec(&name, &url, (i % 5000) << 20, status, NOW - (i as i64) * 60_000));
        }
    })
    .unwrap();
    eprintln!("inserted 100k rows in {:?}", t.elapsed());
    let budget = if cfg!(debug_assertions) { 2_000 } else { 50 };
    for q in ["invoice-0123", "site:site7.example ext:pdf", "lecture size:>4GB is:failed", "042"] {
        let parsed = Query::parse(q, NOW);
        // Best of three, so a busy machine doesn't fail the budget.
        let mut ms = u128::MAX;
        let mut found = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            found = s.search(&parsed, Scope::All, 200).unwrap();
            ms = ms.min(t.elapsed().as_millis());
        }
        eprintln!("{q:40} {:>4} hits in {ms} ms", found.len());
        assert!(!found.is_empty(), "{q}");
        assert!(found.iter().all(|d| parsed.matches(d)));
        assert!(ms < budget, "{q} took {ms} ms (budget {budget} ms)");
    }
}


/// One saved rule, profile or queue this version can't read (written by a newer SDM) costs
/// only that entry, and the saved text is kept so saving the list doesn't lose it.
#[test]
fn an_unreadable_entry_doesnt_empty_the_list() {
    let s = Store::open_in_memory().unwrap();
    let good = serde_json::to_value(sdm_proto::Queue { id: "night".into(), name: "Night".into(), ..Default::default() }).unwrap();
    let raw = serde_json::json!([good, { "id": 5, "name": ["not", "a", "queue"] }]);
    s.save_value("queues", &raw).unwrap();
    let q = s.load_queues();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].id, "night");
    assert_eq!(s.load_value::<serde_json::Value>("queues.unreadable"), Some(raw));
    // Rules and site profiles the same way.
    s.save_value("rules", &serde_json::json!([42])).unwrap();
    assert!(s.load_rules().is_empty());
    assert!(s.load_value::<serde_json::Value>("rules.unreadable").is_some());
    s.save_value("profiles", &serde_json::json!({ "not": "a list" })).unwrap();
    assert!(s.load_profiles().is_empty());
    assert!(s.load_value::<serde_json::Value>("profiles.unreadable").is_some());
}
