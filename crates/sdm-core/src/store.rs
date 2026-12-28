//! SQLite catalog of downloads and settings (WAL mode).

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use sdm_proto::query::Query;
use sdm_proto::{DownloadId, DownloadInfo, Settings, Status};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Record {
    pub info: DownloadInfo,
    pub headers: Vec<(String, String)>,
    /// Engine resume state file, once known.
    pub state_path: Option<String>,
    /// File name requested by the user (overrides server name).
    pub requested_name: Option<String>,
    /// Expected checksum supplied by the user.
    pub checksum: Option<String>,
    /// Post-download actions from the request and the rules.
    pub post: Vec<sdm_proto::PostAction>,
    /// Chosen video quality (`AddRequest::quality`).
    pub quality: Option<String>,
    /// A form download's method and body (base64).
    pub form: Option<Form>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Form {
    pub method: String,
    pub body: String,
}

pub struct Store {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS downloads (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    url           TEXT NOT NULL,
    dest_dir      TEXT NOT NULL,
    file_name     TEXT,
    requested_name TEXT,
    file_path     TEXT,
    state_path    TEXT,
    status        TEXT NOT NULL,
    total         INTEGER,
    downloaded    INTEGER NOT NULL DEFAULT 0,
    resumable     INTEGER NOT NULL DEFAULT 0,
    error         TEXT,
    category      TEXT NOT NULL DEFAULT 'General',
    headers       TEXT NOT NULL DEFAULT '[]',
    source        TEXT,
    created_at    INTEGER NOT NULL,
    completed_at  INTEGER
);
CREATE INDEX IF NOT EXISTS downloads_status ON downloads(status);
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

/// Full-text index over name + link. The trigram tokenizer matches any substring of 3+
/// characters (including CJK names, which have no spaces); kept in sync by triggers.
const FTS: &str = r#"
CREATE INDEX IF NOT EXISTS downloads_archived ON downloads(archived, created_at);
CREATE INDEX IF NOT EXISTS downloads_created ON downloads(created_at);
CREATE INDEX IF NOT EXISTS downloads_rhost ON downloads(rhost);
CREATE INDEX IF NOT EXISTS downloads_ext ON downloads(ext, created_at);
CREATE VIRTUAL TABLE IF NOT EXISTS downloads_fts USING fts5(
    file_name, url, content='downloads', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS downloads_fts_ai AFTER INSERT ON downloads BEGIN
    INSERT INTO downloads_fts(rowid, file_name, url) VALUES (new.id, new.file_name, new.url);
END;
CREATE TRIGGER IF NOT EXISTS downloads_fts_ad AFTER DELETE ON downloads BEGIN
    INSERT INTO downloads_fts(downloads_fts, rowid, file_name, url) VALUES ('delete', old.id, old.file_name, old.url);
END;
CREATE TRIGGER IF NOT EXISTS downloads_fts_au AFTER UPDATE OF file_name, url ON downloads
WHEN old.file_name IS NOT new.file_name OR old.url IS NOT new.url BEGIN
    INSERT INTO downloads_fts(downloads_fts, rowid, file_name, url) VALUES ('delete', old.id, old.file_name, old.url);
    INSERT INTO downloads_fts(rowid, file_name, url) VALUES (new.id, new.file_name, new.url);
END;
"#;

const COLUMNS: &str = "d.id, d.url, d.dest_dir, d.file_name, d.requested_name, d.file_path, d.state_path, d.status, d.total,
    d.downloaded, d.resumable, d.error, d.category, d.headers, d.source, d.created_at, d.completed_at, d.kind, d.checksum, d.post, d.queue, d.needs_link, d.page_url, d.quality, d.needs_login, d.form, d.speed_limit";

/// Number of columns in [`COLUMNS`]; a query can select extra ones after them.
const COLUMN_COUNT: usize = 27;

fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Record> {
    let headers: String = row.get(13)?;
    Ok(Record {
        info: DownloadInfo {
            id: row.get(0)?,
            url: row.get(1)?,
            dest_dir: row.get(2)?,
            file_name: row.get(3)?,
            file_path: row.get(5)?,
            status: Status::parse(&row.get::<_, String>(7)?),
            total: row.get::<_, Option<i64>>(8)?.map(|t| t as u64),
            downloaded: row.get::<_, i64>(9)? as u64,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: row.get(10)?,
            error: row.get(11)?,
            category: row.get(12)?,
            created_at: row.get(15)?,
            completed_at: row.get(16)?,
            source: row.get(14)?,
            kind: row.get(17)?,
            queue: row.get(20)?,
            needs_link: row.get(21)?,
            page_url: row.get(22)?,
            needs_login: row.get(24)?,
            speed_limit: row.get::<_, Option<i64>>(26)?.map(|v| v.max(0) as u64),
        },
        checksum: row.get(18)?,
        post: serde_json::from_str(&row.get::<_, String>(19)?).unwrap_or_default(),
        requested_name: row.get(4)?,
        quality: row.get(23)?,
        form: row.get::<_, Option<String>>(25)?.and_then(|f| serde_json::from_str(&f).ok()),
        state_path: row.get(6)?,
        headers: serde_json::from_str(&headers).unwrap_or_default(),
    })
}

/// Bare host reversed ("dl.example.com" → "moc.elpmaxe.ld") so a site and all its
/// sub-domains form one index range.
fn rhost(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).chars().rev().collect()
}

fn ext(name: Option<&str>) -> Option<String> {
    name?.rsplit_once('.').map(|(_, e)| e.to_lowercase()).filter(|e| !e.is_empty() && e.len() <= 16)
}

fn update_row(c: &Connection, r: &Record) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE downloads SET dest_dir=?2, file_name=?3, file_path=?4, state_path=?5, status=?6,
            total=?7, downloaded=?8, resumable=?9, error=?10, category=?11, completed_at=?12, url=?13,
            headers=?14, requested_name=?15, rhost=?16, ext=?17, post=?18, queue=?19, needs_link=?20, page_url=?21, quality=?22, needs_login=?23, speed_limit=?24
         WHERE id=?1",
        params![
            r.info.id,
            r.info.dest_dir,
            r.info.file_name,
            r.info.file_path,
            r.state_path,
            r.info.status.as_str(),
            r.info.total.map(|t| t as i64),
            r.info.downloaded as i64,
            r.info.resumable,
            r.info.error,
            r.info.category,
            r.info.completed_at,
            r.info.url,
            serde_json::to_string(&r.headers).unwrap_or_else(|_| "[]".into()),
            r.requested_name,
            rhost(&r.info.url),
            ext(r.info.file_name.as_deref()),
            serde_json::to_string(&r.post).unwrap_or_else(|_| "[]".into()),
            r.info.queue,
            r.info.needs_link,
            r.info.page_url,
            r.quality,
            r.info.needs_login,
            r.info.speed_limit.map(|v| v.min(i64::MAX as u64) as i64),
        ],
    )?;
    Ok(())
}

fn insert_row(c: &Connection, r: &Record) -> rusqlite::Result<DownloadId> {
    c.prepare_cached(
        "INSERT INTO downloads (url, dest_dir, file_name, requested_name, file_path, state_path, status,
            total, downloaded, resumable, error, category, headers, source, created_at, completed_at, kind, checksum, rhost, ext, post, queue, needs_link, page_url, quality, needs_login, form, speed_limit)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
    )?
    .execute(params![
            r.info.url,
            r.info.dest_dir,
            r.info.file_name,
            r.requested_name,
            r.info.file_path,
            r.state_path,
            r.info.status.as_str(),
            r.info.total.map(|t| t as i64),
            r.info.downloaded as i64,
            r.info.resumable,
            r.info.error,
            r.info.category,
            serde_json::to_string(&r.headers).unwrap_or_else(|_| "[]".into()),
            r.info.source,
            r.info.created_at,
            r.info.completed_at,
            r.info.kind,
            r.checksum,
            rhost(&r.info.url),
            ext(r.info.file_name.as_deref()),
            serde_json::to_string(&r.post).unwrap_or_else(|_| "[]".into()),
            r.info.queue,
            r.info.needs_link,
            r.info.page_url,
            r.quality,
            r.info.needs_login,
            r.form.as_ref().and_then(|f| serde_json::to_string(f).ok()),
            r.info.speed_limit.map(|v| v.min(i64::MAX as u64) as i64),
        ])?;
    Ok(c.last_insert_rowid())
}

/// Which rows a history search looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only downloads moved out of the list.
    History,
    /// Everything, list and history.
    All,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Searches touch rows all over a large catalog; map it instead of copying pages
        // (file-backed, so it doesn't count as the service's private memory).
        conn.pragma_update(None, "mmap_size", 256i64 << 20)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(SCHEMA)?;
        // Additive migrations for catalogs created by older versions.
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('downloads')")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (col, ddl) in [
            ("kind", "ALTER TABLE downloads ADD COLUMN kind TEXT NOT NULL DEFAULT 'http'"),
            ("checksum", "ALTER TABLE downloads ADD COLUMN checksum TEXT"),
            ("archived", "ALTER TABLE downloads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0"),
            ("rhost", "ALTER TABLE downloads ADD COLUMN rhost TEXT"),
            ("ext", "ALTER TABLE downloads ADD COLUMN ext TEXT"),
            ("post", "ALTER TABLE downloads ADD COLUMN post TEXT NOT NULL DEFAULT '[]'"),
            ("queue", "ALTER TABLE downloads ADD COLUMN queue TEXT NOT NULL DEFAULT 'main'"),
            ("needs_link", "ALTER TABLE downloads ADD COLUMN needs_link INTEGER NOT NULL DEFAULT 0"),
            ("page_url", "ALTER TABLE downloads ADD COLUMN page_url TEXT"),
            ("quality", "ALTER TABLE downloads ADD COLUMN quality TEXT"),
            ("needs_login", "ALTER TABLE downloads ADD COLUMN needs_login TEXT"),
            ("form", "ALTER TABLE downloads ADD COLUMN form TEXT"),
            ("speed_limit", "ALTER TABLE downloads ADD COLUMN speed_limit INTEGER"),
        ] {
            if !cols.iter().any(|c| c == col) {
                conn.execute_batch(ddl)?;
            }
        }
        let had_fts: bool = conn
            .query_row("SELECT 1 FROM sqlite_master WHERE name='downloads_fts'", [], |_| Ok(()))
            .optional()?
            .is_some();
        conn.execute_batch(FTS)?;
        if !had_fts {
            conn.execute_batch("INSERT INTO downloads_fts(downloads_fts) VALUES('rebuild')")?;
        }
        // Fill the search keys of rows written by older versions.
        let stale: Vec<(i64, String, Option<String>)> = conn
            .prepare("SELECT id, url, file_name FROM downloads WHERE rhost IS NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if !stale.is_empty() {
            let tx = conn.unchecked_transaction()?;
            for (id, url, name) in stale {
                tx.execute("UPDATE downloads SET rhost=?2, ext=?3 WHERE id=?1", params![id, rhost(&url), ext(name.as_deref())])?;
            }
            tx.commit()?;
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn insert(&self, r: &Record) -> rusqlite::Result<DownloadId> {
        insert_row(&self.conn.lock(), r)
    }

    /// Insert many rows in one transaction (imports, tests).
    pub fn bulk(&self, f: impl FnOnce(&mut dyn FnMut(&Record))) -> rusqlite::Result<()> {
        let mut c = self.conn.lock();
        let tx = c.transaction()?;
        let mut err = None;
        f(&mut |r| {
            if err.is_none()
                && let Err(e) = insert_row(&tx, r)
            {
                err = Some(e);
            }
        });
        match err {
            Some(e) => Err(e),
            None => tx.commit(),
        }
    }

    pub fn update(&self, r: &Record) -> rusqlite::Result<()> {
        update_row(&self.conn.lock(), r)
    }

    /// Update many rows in one transaction, in order (a row given twice ends as the last).
    pub fn update_many(&self, rows: &[Record]) -> rusqlite::Result<()> {
        let mut c = self.conn.lock();
        let tx = c.transaction()?;
        for r in rows {
            update_row(&tx, r)?;
        }
        tx.commit()
    }

    pub fn delete(&self, id: DownloadId) -> rusqlite::Result<()> {
        self.conn.lock().execute("DELETE FROM downloads WHERE id=?1", [id])?;
        Ok(())
    }

    /// Downloads in the list (not moved to History).
    pub fn load_all(&self) -> rusqlite::Result<Vec<Record>> {
        let c = self.conn.lock();
        let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM downloads d WHERE d.archived = 0 ORDER BY d.id"))?;
        let rows = st.query_map([], record)?;
        rows.collect()
    }

    /// One download, in the list or in History.
    pub fn get(&self, id: DownloadId) -> rusqlite::Result<Option<(Record, bool)>> {
        let c = self.conn.lock();
        c.query_row(&format!("SELECT {COLUMNS}, d.archived FROM downloads d WHERE d.id = ?1"), [id], |row| {
            Ok((record(row)?, row.get::<_, bool>(COLUMN_COUNT)?))
        })
        .optional()
    }

    /// Newest first, at most `limit` rows. Words of 3+ characters use the full-text index;
    /// every other part of the query is checked on the candidate rows.
    pub fn search(&self, q: &Query, scope: Scope, limit: usize) -> rusqlite::Result<Vec<DownloadInfo>> {
        let phrase = |w: &str| format!("\"{}\"", w.replace('"', "\"\""));
        let fts: Vec<String> = q.indexable_words().map(phrase).collect();

        let mut sql = format!("SELECT {COLUMNS} FROM downloads d");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        let mut cond: Vec<String> = Vec::new();
        if !fts.is_empty() {
            // Run the full-text query once (not once per candidate row).
            cond.push("d.id IN (SELECT rowid FROM downloads_fts WHERE downloads_fts MATCH ?)".into());
            args.push(fts.join(" AND ").into());
        }
        if scope == Scope::History {
            cond.push("d.archived = 1".into());
        }
        if !q.sites.is_empty() {
            let mut any = Vec::new();
            for site in &q.sites {
                let r: String = site.chars().rev().collect();
                // The site itself, or any sub-domain ("moc.elpmaxe." … "moc.elpmaxe/").
                any.push("d.rhost = ? OR (d.rhost >= ? AND d.rhost < ?)");
                args.push(r.clone().into());
                args.push(format!("{r}.").into());
                args.push(format!("{r}/").into());
            }
            cond.push(format!("({})", any.join(" OR ")));
        }
        if !q.statuses.is_empty() {
            let all = [Status::Queued, Status::Downloading, Status::Paused, Status::Completed, Status::Failed];
            let want: Vec<&str> = all.iter().filter(|s| q.statuses.iter().any(|f| f.matches(**s))).map(|s| s.as_str()).collect();
            cond.push(format!("d.status IN ({})", vec!["?"; want.len()].join(",")));
            args.extend(want.into_iter().map(|s| s.to_string().into()));
        }
        if !q.exts.is_empty() {
            cond.push(format!("d.ext IN ({})", vec!["?"; q.exts.len()].join(",")));
            args.extend(q.exts.iter().map(|e| e.clone().into()));
        }
        if let Some(t) = q.after {
            cond.push("d.created_at >= ?".into());
            args.push(t.into());
        }
        if let Some(t) = q.before {
            cond.push("d.created_at < ?".into());
            args.push(t.into());
        }
        if let Some(n) = q.min_size {
            cond.push("d.total >= ?".into());
            args.push((n as i64).into());
        }
        if let Some(n) = q.max_size {
            cond.push("d.total <= ?".into());
            args.push((n as i64).into());
        }
        if !cond.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&cond.join(" AND "));
        }
        sql.push_str(" ORDER BY d.created_at DESC, d.id DESC");
        let c = self.conn.lock();
        let mut st = c.prepare(&sql)?;
        let mut rows = st.query(rusqlite::params_from_iter(args))?;
        let mut out = Vec::new();
        while out.len() < limit
            && let Some(row) = rows.next()?
        {
            let info = record(row)?.info;
            if q.matches(&info) {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Mark these downloads as moved to History.
    pub fn archive(&self, ids: &[DownloadId]) -> rusqlite::Result<()> {
        let mut c = self.conn.lock();
        let tx = c.transaction()?;
        for id in ids {
            tx.execute("UPDATE downloads SET archived = 1 WHERE id = ?1", [id])?;
        }
        tx.commit()
    }

    /// Forget History entries finished before `before` (unix ms; None = all). Files stay on disk.
    pub fn purge_history(&self, before: Option<i64>) -> rusqlite::Result<usize> {
        let c = self.conn.lock();
        match before {
            Some(t) => c.execute("DELETE FROM downloads WHERE archived = 1 AND COALESCE(completed_at, created_at) < ?1", [t]),
            None => c.execute("DELETE FROM downloads WHERE archived = 1", []),
        }
    }

    /// The engine ids (`state_path`, "torrent:…") of the History torrents that
    /// `purge_history(before)` forgets.
    pub fn history_torrents(&self, before: Option<i64>) -> rusqlite::Result<Vec<String>> {
        let c = self.conn.lock();
        let mut st = c.prepare(
            "SELECT state_path FROM downloads WHERE archived = 1 AND state_path LIKE 'torrent:%'
             AND (?1 IS NULL OR COALESCE(completed_at, created_at) < ?1)",
        )?;
        let rows = st.query_map([before], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    /// Whether a download other than `except`, in the list or in History, has this file.
    pub fn file_path_used(&self, path: &str, except: DownloadId) -> rusqlite::Result<bool> {
        self.conn.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM downloads WHERE id != ?1 AND file_path = ?2 COLLATE NOCASE)",
            params![except, path],
            |r| r.get(0),
        )
    }

    /// Remove one History entry; false if it isn't in History.
    pub fn delete_history(&self, id: DownloadId) -> rusqlite::Result<bool> {
        Ok(self.conn.lock().execute("DELETE FROM downloads WHERE id = ?1 AND archived = 1", [id])? > 0)
    }

    pub fn history_count(&self) -> rusqlite::Result<u64> {
        self.conn.lock().query_row("SELECT COUNT(*) FROM downloads WHERE archived = 1", [], |r| r.get::<_, i64>(0)).map(|n| n as u64)
    }

    pub fn load_settings(&self) -> Option<Settings> {
        let c = self.conn.lock();
        let v: Option<String> = c
            .query_row("SELECT value FROM settings WHERE key='settings'", [], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        v.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn save_settings(&self, s: &Settings) -> rusqlite::Result<()> {
        let json = serde_json::to_string(s).unwrap_or_default();
        self.conn.lock().execute(
            "INSERT INTO settings(key, value) VALUES('settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [json],
        )?;
        Ok(())
    }

    pub fn load_queues(&self) -> Vec<sdm_proto::Queue> {
        self.load_list("queues")
    }

    pub fn save_queues(&self, q: &[sdm_proto::Queue]) -> rusqlite::Result<()> {
        let json = serde_json::to_string(q).unwrap_or_else(|_| "[]".into());
        self.conn.lock().execute(
            "INSERT INTO settings(key, value) VALUES('queues', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [json],
        )?;
        Ok(())
    }

    /// Move every download of `from` to `to` (a queue was deleted).
    pub fn requeue(&self, from: &str, to: &str) -> rusqlite::Result<usize> {
        self.conn.lock().execute("UPDATE downloads SET queue=?2 WHERE queue=?1", [from, to])
    }

    pub fn load_profiles(&self) -> Vec<sdm_proto::SiteProfile> {
        self.load_list("profiles")
    }

    pub fn save_profiles(&self, p: &[sdm_proto::SiteProfile]) -> rusqlite::Result<()> {
        let json = serde_json::to_string(p).unwrap_or_else(|_| "[]".into());
        self.conn.lock().execute(
            "INSERT INTO settings(key, value) VALUES('profiles', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [json],
        )?;
        Ok(())
    }

    /// A list kept as JSON under `key`, read entry by entry: an entry this version can't
    /// read (from a newer SDM, or damaged) is skipped instead of the whole list. The stored
    /// text is then kept under `<key>.unreadable` too, so saving the list later loses nothing.
    fn load_list<T: serde::de::DeserializeOwned>(&self, key: &str) -> Vec<T> {
        let c = self.conn.lock();
        let Some(raw) = c.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get::<_, String>(0)).optional().ok().flatten() else {
            return Vec::new();
        };
        let mut unreadable = false;
        let list = match serde_json::from_str::<Vec<serde_json::Value>>(&raw) {
            Ok(items) => items
                .into_iter()
                .filter_map(|v| match serde_json::from_value(v) {
                    Ok(x) => Some(x),
                    Err(e) => {
                        tracing::warn!(key, error = %e, "skipped an entry that can't be read");
                        unreadable = true;
                        None
                    }
                })
                .collect(),
            Err(e) => {
                tracing::warn!(key, error = %e, "the saved list can't be read");
                unreadable = true;
                Vec::new()
            }
        };
        if unreadable {
            let backup = format!("{key}.unreadable");
            if let Err(e) = c.execute(
                "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [backup.as_str(), raw.as_str()],
            ) {
                tracing::warn!(key, error = %e, "could not keep the unreadable list");
            }
        }
        list
    }

    /// A JSON value kept under `key` in the settings table.
    pub fn load_value<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let c = self.conn.lock();
        let v: Option<String> = c.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).optional().ok().flatten();
        v.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn save_value<T: serde::Serialize>(&self, key: &str, v: &T) -> rusqlite::Result<()> {
        let json = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
        self.conn.lock().execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [key, json.as_str()],
        )?;
        Ok(())
    }

    pub fn load_rules(&self) -> Vec<sdm_proto::Rule> {
        self.load_list("rules")
    }

    pub fn save_rules(&self, rules: &[sdm_proto::Rule]) -> rusqlite::Result<()> {
        let json = serde_json::to_string(rules).unwrap_or_else(|_| "[]".into());
        self.conn.lock().execute(
            "INSERT INTO settings(key, value) VALUES('rules', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [json],
        )?;
        Ok(())
    }
}
