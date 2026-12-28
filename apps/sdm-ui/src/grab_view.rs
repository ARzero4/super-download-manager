//! Link Grabber state: one `GrabView` per list the service holds open (a page's links, a
//! paste, a site crawl), which links are checked, which the user removed, which sets are
//! expanded, and the rows as listed (a multi-part set is one row, its parts under it when
//! expanded). What you see is what gets added: links hidden by a filter are not added even
//! if they were checked.
//!
//! Links are never taken out of `grab.links`: the service adds by index, so a removed link
//! is only marked.

use crate::i18n::{tr, trf, trn};
use sdm_proto::grab::{Grab, GrabInfo, GrabLink};
use sdm_proto::query::Query;
use sdm_proto::{DownloadInfo, Status, category_for, volumes};
use std::collections::{HashMap, HashSet};

/// Extensions of web pages, which the "Files" view leaves out.
const PAGE_EXTS: &[&str] = &["htm", "html", "xhtml", "shtml", "php", "asp", "aspx", "jsp", "cgi"];

/// Row key of a package's heading row (the whole list).
pub const HEADER_KEY: i32 = i32::MIN;

pub struct GrabView {
    pub grab: Grab,
    pub info: Vec<Option<GrabInfo>>,
    pub checked: Vec<bool>,
    /// Taken off the list by the user ("Remove offline").
    pub removed: Vec<bool>,
    /// "files", "all", or a category ("Compressed", "Video", …).
    pub chip: String,
    pub filter: String,
    /// Sets whose parts are listed under them (by set key).
    expanded: HashSet<String>,
    /// Link indices behind each row as last listed, and the set key of set rows.
    rows: Vec<(i32, Vec<usize>)>,
    set_keys: HashMap<i32, String>,
}

/// Status colour of a row: as `GrabRow.tone`.
pub const TONE_TEXT2: i32 = 0;
pub const TONE_TEXT3: i32 = 1;
pub const TONE_WARNING: i32 = 2;
pub const TONE_DANGER: i32 = 3;

/// One listed row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub key: i32,
    pub checked: bool,
    pub partial: bool,
    pub name: String,
    /// After the name: " · 12 parts", a video's length, a model file's folder.
    pub suffix: String,
    pub host: String,
    pub size: Option<u64>,
    pub status: String,
    pub tone: i32,
    pub state: String,
    pub category: String,
    pub set_size: usize,
    pub expanded: bool,
    pub child: bool,
}

impl GrabView {
    pub fn new(grab: Grab, capture_exts: &[String]) -> Self {
        let checked = grab.links.iter().map(|l| checked_at_first(l, capture_exts)).collect();
        let n = grab.links.len();
        Self {
            grab,
            info: vec![None; n],
            checked,
            removed: vec![false; n],
            chip: "files".into(),
            filter: String::new(),
            expanded: HashSet::new(),
            rows: Vec::new(),
            set_keys: HashMap::new(),
        }
    }

    /// More links from a source that is still collecting (a site crawl).
    pub fn push_links(&mut self, links: Vec<GrabLink>, busy: Option<String>, capture_exts: &[String]) {
        for l in links {
            self.checked.push(checked_at_first(&l, capture_exts));
            self.info.push(None);
            self.removed.push(false);
            self.grab.links.push(l);
        }
        self.grab.busy = busy;
    }

    /// The name a link's file will most likely get.
    pub fn name(&self, i: usize) -> String {
        let l = &self.grab.links[i];
        let probed = self.info[i].as_ref().filter(|x| x.state == "file").and_then(|x| x.name.clone());
        l.name.clone().or(probed).unwrap_or_else(|| name_from_url(&l.url))
    }

    fn state(&self, i: usize) -> &str {
        self.info[i].as_ref().map_or("", |x| x.state.as_str())
    }

    fn size(&self, i: usize) -> Option<u64> {
        self.info[i].as_ref().and_then(|x| x.size)
    }

    fn file_like(&self, i: usize) -> bool {
        if matches!(self.state(i), "file" | "skipped") || self.grab.links[i].kind == "media" {
            return true;
        }
        if self.state(i) == "page" && self.grab.links[i].name.is_none() {
            return false;
        }
        let name = self.name(i);
        match name.rsplit_once('.') {
            Some((stem, ext)) => {
                let ext = ext.to_ascii_lowercase();
                !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && !PAGE_EXTS.contains(&ext.as_str())
            }
            None => false,
        }
    }

    pub fn visible(&self, i: usize, query: &Query) -> bool {
        if self.removed[i] {
            return false;
        }
        let name = self.name(i);
        let shown = match self.chip.as_str() {
            "all" => true,
            "files" => self.file_like(i),
            // Video pages are named after their title, without a file type.
            cat => self.file_like(i) && (category_for(&name) == cat || (cat == "Video" && self.grab.links[i].kind == "media")),
        };
        shown && (query.is_empty() || query.matches(&self.as_download(i, &name)))
    }

    fn as_download(&self, i: usize, name: &str) -> DownloadInfo {
        DownloadInfo {
            id: i as i64,
            url: self.grab.links[i].url.clone(),
            file_name: Some(name.to_string()),
            file_path: None,
            dest_dir: String::new(),
            status: Status::Queued,
            total: self.size(i),
            downloaded: 0,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: false,
            error: None,
            category: category_for(name).to_string(),
            created_at: 0,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: String::new(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        }
    }

    fn query(&self, now_ms: i64) -> Query {
        Query::parse(&self.filter, now_ms)
    }

    /// Indices shown under the current chip and filter, in page order.
    pub fn shown(&self, now_ms: i64) -> Vec<usize> {
        let q = self.query(now_ms);
        (0..self.grab.links.len()).filter(|&i| self.visible(i, &q)).collect()
    }

    /// Rebuild the listed rows; sets of two or more shown parts become one row, with their
    /// parts under it while expanded.
    pub fn rows(&mut self, now_ms: i64) -> Vec<Row> {
        let shown = self.shown(now_ms);
        let mut sets: HashMap<String, Vec<usize>> = HashMap::new();
        // Multi-part sets by their names; links the source grouped (one GGUF variant) by group.
        let keys: Vec<Option<(String, u32, String)>> = shown
            .iter()
            .enumerate()
            .map(|(n, &i)| match &self.grab.links[i].group {
                Some(g) => Some((format!("group:{g}"), n as u32, g.clone())),
                None => volumes::parse(&self.name(i)).map(|v| (v.key(), v.index.unwrap_or(u32::MAX), v.stem().to_string())),
            })
            .collect();
        for (n, &i) in shown.iter().enumerate() {
            if let Some((k, ..)) = &keys[n] {
                sets.entry(k.clone()).or_default().push(i);
            }
        }
        sets.retain(|_, v| v.len() > 1);
        let order: HashMap<usize, u32> = shown.iter().zip(&keys).filter_map(|(&i, k)| k.as_ref().map(|k| (i, k.1))).collect();
        for v in sets.values_mut() {
            v.sort_by_key(|i| order.get(i).copied().unwrap_or(0));
        }
        let mut out = Vec::new();
        self.rows.clear();
        self.set_keys.clear();
        let mut done = HashSet::new();
        for (n, &i) in shown.iter().enumerate() {
            match keys[n].as_ref().filter(|k| sets.contains_key(&k.0)) {
                Some((k, _, stem)) => {
                    if !done.insert(k.clone()) {
                        continue;
                    }
                    let members = sets[k].clone();
                    let key = -(members[0] as i32) - 1;
                    let files = k.starts_with("group:");
                    let open = self.expanded.contains(k);
                    out.push(self.set_row(key, stem.clone(), files, open, &members));
                    self.rows.push((key, members.clone()));
                    self.set_keys.insert(key, k.clone());
                    if open {
                        for &m in &members {
                            let mut r = self.link_row(m);
                            r.child = true;
                            out.push(r);
                            self.rows.push((m as i32, vec![m]));
                        }
                    }
                }
                None => {
                    out.push(self.link_row(i));
                    self.rows.push((i as i32, vec![i]));
                }
            }
        }
        out
    }

    /// What the online check found, in the table's words, and its colour.
    fn status(&self, i: usize) -> (String, i32) {
        match self.state(i) {
            "" => (tr("Checking…"), TONE_TEXT2),
            "file" => (tr("Online"), TONE_TEXT2),
            // A file host's page: the browser gets the file (click Download there).
            "page" if self.grab.links[i].name.is_some() => (tr("Download page"), TONE_WARNING),
            "page" => (tr("Web page"), TONE_TEXT3),
            "check" => (tr("Browser check"), TONE_WARNING),
            "offline" => (tr("Offline"), TONE_DANGER),
            "skipped" => match self.info[i].as_ref().and_then(|x| x.note.clone()) {
                Some(n) => (trf!("Skipped: {}", n), TONE_TEXT3),
                None => (tr("Skipped"), TONE_TEXT3),
            },
            _ => match self.info[i].as_ref().and_then(|x| x.note.clone()) {
                Some(n) => (trf!("Error: {}", n), TONE_DANGER),
                None => (tr("Error"), TONE_DANGER),
            },
        }
    }

    fn link_row(&self, i: usize) -> Row {
        let l = &self.grab.links[i];
        // A video's length, or a model file's folder.
        let extra = match (l.kind.as_str(), &l.folder) {
            ("media", _) => l.text.clone(),
            (_, Some(_)) => l.text.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default(),
            _ => String::new(),
        };
        let (status, tone) = self.status(i);
        let name = self.name(i);
        Row {
            key: i as i32,
            checked: self.checked[i],
            partial: false,
            category: if l.kind == "media" { "Video".into() } else { category_for(&name).to_string() },
            name,
            suffix: if extra.is_empty() { String::new() } else { format!(" · {extra}") },
            host: host_of(&l.url),
            size: self.size(i),
            status,
            tone,
            state: self.state(i).to_string(),
            set_size: 0,
            expanded: false,
            child: false,
        }
    }

    fn set_row(&self, key: i32, stem: String, files: bool, expanded: bool, members: &[usize]) -> Row {
        let on = members.iter().filter(|&&i| self.checked[i]).count();
        let n = members.len();
        let count = |s: &str| members.iter().filter(|&&i| self.state(i) == s).count();
        let (checking, online, pages, bad) = (count(""), count("file"), count("page") + count("check"), count("offline") + count("error"));
        let (status, tone) = if checking > 0 {
            (trf!("Checking {} of {}", n - checking, n), TONE_TEXT2)
        } else if pages == n {
            (tr("Download page"), TONE_WARNING)
        } else {
            (trf!("{}/{} online", online, n), if bad > 0 { TONE_DANGER } else { TONE_TEXT2 })
        };
        let suffix = if files { trn!(" · {n} file", " · {n} files", n) } else { trn!(" · {n} part", " · {n} parts", n) };
        Row {
            key,
            checked: on == n,
            partial: on > 0 && on < n,
            category: category_for(&self.name(members[0])).to_string(),
            name: stem,
            suffix,
            host: host_of(&self.grab.links[members[0]].url),
            // The set's size once every part's is known.
            size: members.iter().map(|&i| self.size(i)).sum(),
            status,
            tone,
            // Still checking: nothing to say about the size yet.
            state: if checking > 0 { String::new() } else if pages == n { "page".into() } else { "file".into() },
            set_size: n,
            expanded,
            child: false,
        }
    }

    /// Check or uncheck a row (a set: all its parts, checked if any wasn't).
    pub fn toggle(&mut self, key: i32) {
        let Some((_, members)) = self.rows.iter().find(|(k, _)| *k == key) else { return };
        let on = !members.iter().all(|&i| self.checked[i]);
        for &i in members.clone().iter() {
            self.checked[i] = on;
        }
    }

    /// Show or hide a set's parts.
    pub fn expand(&mut self, key: i32) {
        if let Some(k) = self.set_keys.get(&key).cloned()
            && !self.expanded.remove(&k)
        {
            self.expanded.insert(k);
        }
    }

    /// Check or uncheck everything shown.
    pub fn set_all(&mut self, on: bool, now_ms: i64) {
        for i in self.shown(now_ms) {
            self.checked[i] = on;
        }
    }

    pub fn apply(&mut self, infos: Vec<GrabInfo>) {
        for x in infos {
            if x.index < self.info.len() {
                if matches!(x.state.as_str(), "offline" | "skipped") {
                    self.checked[x.index] = false;
                }
                let i = x.index;
                self.info[i] = Some(x);
            }
        }
    }

    /// The links that will be added: checked and shown.
    pub fn chosen(&self, now_ms: i64) -> Vec<usize> {
        self.shown(now_ms).into_iter().filter(|&i| self.checked[i]).collect()
    }

    /// (links chosen, links shown, known total size, sizes unknown).
    pub fn totals(&self, now_ms: i64) -> (usize, usize, u64, usize) {
        let shown = self.shown(now_ms);
        let chosen: Vec<usize> = shown.iter().copied().filter(|&i| self.checked[i]).collect();
        let size = chosen.iter().filter_map(|&i| self.size(i)).sum();
        let unknown = chosen.iter().filter(|&&i| self.size(i).is_none()).count();
        (chosen.len(), shown.len(), size, unknown)
    }

    /// Links still on the list.
    pub fn count(&self) -> usize {
        self.removed.iter().filter(|r| !**r).count()
    }

    fn dead(&self, i: usize) -> bool {
        matches!(self.state(i), "offline" | "error")
    }

    pub fn has_offline(&self) -> bool {
        (0..self.grab.links.len()).any(|i| !self.removed[i] && self.dead(i))
    }

    /// Take offline and failed links off the list.
    pub fn remove_offline(&mut self) {
        for i in 0..self.grab.links.len() {
            if self.dead(i) {
                self.removed[i] = true;
            }
        }
    }

    /// The same list as a new grab for the service, without `leave_out`: what stays after
    /// some links were added, or everything for a fresh online check. Check marks carry over;
    /// with `keep_sizes`, files already found keep their size (they aren't checked again).
    pub fn reopen(&self, leave_out: &[usize], keep_sizes: bool) -> Option<Grab> {
        let links: Vec<GrabLink> = (0..self.grab.links.len())
            .filter(|i| !self.removed[*i] && !leave_out.contains(i))
            .map(|i| {
                let mut l = self.grab.links[i].clone();
                l.checked = Some(self.checked[i]);
                if keep_sizes && self.state(i) == "file" {
                    l.size = l.size.or(self.size(i));
                    l.name = l.name.clone().or_else(|| self.info[i].as_ref().and_then(|x| x.name.clone()));
                }
                l
            })
            .collect();
        if links.is_empty() {
            return None;
        }
        Some(Grab { id: 0, links, busy: None, ..self.grab.clone() })
    }
}

/// Checked when the list opens: what the source says, else files of the types SDM
/// catches and video pages; URLs found as plain text are offered but not checked.
fn checked_at_first(l: &GrabLink, capture_exts: &[String]) -> bool {
    if let Some(c) = l.checked {
        return c;
    }
    let name = l.name.clone().unwrap_or_else(|| name_from_url(&l.url));
    let ext = volumes::effective_ext(&name);
    l.kind != "text" && (l.kind == "media" || capture_exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)))
}

pub fn host_of(url: &str) -> String {
    url.split("://").nth(1).and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or(url).to_string()
}

/// The last path segment of a link, decoded; the link itself if it has none.
pub fn name_from_url(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let path = no_query.split_once("://").map_or("", |(_, rest)| rest.split_once('/').map_or("", |(_, p)| p));
    let last = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(last);
    if decoded.is_empty() { url.to_string() } else { decoded }
}

fn percent_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdm_proto::grab::GrabLink;

    fn link(url: &str, name: Option<&str>, kind: &str) -> GrabLink {
        GrabLink { url: url.into(), name: name.map(str::to_string), kind: kind.into(), ..Default::default() }
    }

    fn view() -> GrabView {
        let mut links: Vec<GrabLink> = (1..=3).map(|n| link(&format!("https://host/id{n}"), Some(&format!("Set.part{n}.rar")), "link")).collect();
        links.push(link("https://host/about", None, "link"));
        links.push(link("https://cdn/My%20Doc.pdf", None, "link"));
        links.push(link("https://cdn/text.zip", None, "text"));
        let exts: Vec<String> = ["rar", "zip", "pdf"].iter().map(|s| s.to_string()).collect();
        GrabView::new(Grab { id: 1, links, ..Default::default() }, &exts)
    }

    #[test]
    fn defaults_check_files_but_not_pages_or_plain_text() {
        let v = view();
        assert_eq!(v.checked, [true, true, true, false, true, false]);
        assert_eq!(v.name(4), "My Doc.pdf");
        assert_eq!(v.name(0), "Set.part1.rar", "the page's name for the link");
    }

    #[test]
    fn a_set_is_one_row_and_toggles_together() {
        let mut v = view();
        let rows = v.rows(0);
        assert_eq!(rows.len(), 3, "set + pdf + text zip (about is not a file): {rows:?}");
        assert_eq!((rows[0].name.as_str(), rows[0].suffix.as_str()), ("Set", " · 3 parts"));
        assert_eq!((rows[0].host.as_str(), rows[0].status.as_str()), ("host", "Checking 0 of 3"));
        assert!(rows[0].checked);
        v.toggle(rows[0].key);
        assert_eq!(&v.checked[..3], [false, false, false]);
        v.checked[1] = true;
        let rows = v.rows(0);
        assert!(rows[0].partial && !rows[0].checked);
        v.toggle(rows[0].key);
        assert_eq!(&v.checked[..3], [true, true, true], "a partly checked set gets fully checked");
    }

    #[test]
    fn a_set_expands_into_its_parts() {
        let mut v = view();
        let rows = v.rows(0);
        v.expand(rows[0].key);
        let rows = v.rows(0);
        assert!(rows[0].expanded);
        assert_eq!(rows.len(), 6, "set, its 3 parts, pdf, zip: {rows:?}");
        assert!(rows[1].child && rows[1].name == "Set.part1.rar");
        // A part toggles on its own.
        v.toggle(rows[2].key);
        assert_eq!(&v.checked[..3], [true, false, true]);
        v.expand(rows[0].key);
        assert_eq!(v.rows(0).len(), 3);
    }

    #[test]
    fn filters_decide_what_is_added() {
        let mut v = view();
        v.chip = "Documents".into();
        assert_eq!(v.chosen(0), [4]);
        v.chip = "files".into();
        v.filter = "ext:rar".into();
        assert_eq!(v.chosen(0), [0, 1, 2]);
        v.filter.clear();
        v.chip = "all".into();
        assert_eq!(v.shown(0).len(), 6);
        v.set_all(true, 0);
        assert_eq!(v.chosen(0).len(), 6);
    }

    #[test]
    fn check_results_fill_in_sizes_status_and_drop_offline_links() {
        let mut v = view();
        v.apply(vec![
            GrabInfo { index: 4, state: "file".into(), size: Some(2048), name: Some("server.pdf".into()), note: None },
            GrabInfo { index: 0, state: "offline".into(), ..Default::default() },
            GrabInfo { index: 1, state: "page".into(), ..Default::default() },
        ]);
        assert!(!v.checked[0]);
        assert_eq!(v.name(4), "server.pdf");
        let (chosen, _, size, unknown) = v.totals(0);
        assert_eq!((chosen, size, unknown), (3, 2048, 2));
        let rows = v.rows(0);
        assert_eq!((rows[0].status.as_str(), rows[0].tone), ("Checking 2 of 3", TONE_TEXT2));
        assert_eq!((rows[1].status.as_str(), rows[1].tone), ("Online", TONE_TEXT2));
        v.apply(vec![GrabInfo { index: 2, state: "file".into(), size: Some(10), ..Default::default() }]);
        assert_eq!((v.rows(0)[0].status.as_str(), v.rows(0)[0].tone), ("1/3 online", TONE_DANGER));
        // "Remove offline" takes the dead link off; indices stay as the service knows them.
        assert!(v.has_offline());
        v.remove_offline();
        assert!(!v.has_offline());
        assert_eq!((v.count(), v.grab.links.len()), (5, 6));
        assert_eq!(v.rows(0)[0].suffix, " · 2 parts", "the two parts left");
    }

    #[test]
    fn what_is_left_after_an_add_reopens_with_its_checks() {
        let mut v = view();
        v.apply(vec![GrabInfo { index: 4, state: "file".into(), size: Some(2048), name: Some("server.pdf".into()), note: None }]);
        let rest = v.reopen(&[0, 1, 2], true).unwrap();
        assert_eq!(rest.links.len(), 3);
        let pdf = rest.links.iter().find(|l| l.url.ends_with("Doc.pdf")).unwrap();
        assert_eq!((pdf.size, pdf.name.as_deref(), pdf.checked), (Some(2048), Some("server.pdf"), Some(true)));
        assert_eq!(rest.links.iter().find(|l| l.url.ends_with("about")).unwrap().checked, Some(false));
        // A fresh check sends everything again, without sizes found by the last check.
        let all = v.reopen(&[], false).unwrap();
        assert_eq!(all.links.len(), 6);
        assert_eq!(all.links[4].size, None);
        assert!(v.reopen(&[0, 1, 2, 3, 4, 5], true).is_none());
    }

    #[test]
    fn source_defaults_groups_and_appended_links() {
        let model = |path: &str, group: Option<&str>, checked: bool| GrabLink {
            url: format!("https://hf/m/resolve/main/{path}"),
            text: path.into(),
            name: Some(path.rsplit('/').next().unwrap().into()),
            kind: "link".into(),
            size: Some(1000),
            group: group.map(str::to_string),
            checked: Some(checked),
            folder: Some("m".into()),
            ..Default::default()
        };
        let links = vec![
            model("README.md", None, false),
            model("m-Q4_K_M.gguf", Some("Q4_K_M"), true),
            model("Q8_0/m-Q8_0-00001-of-00002.gguf", Some("Q8_0"), false),
            model("Q8_0/m-Q8_0-00002-of-00002.gguf", Some("Q8_0"), false),
        ];
        let mut v = GrabView::new(Grab { id: 1, links, busy: None, ..Default::default() }, &[]);
        assert_eq!(v.checked, [false, true, false, false], "the source's choice");
        let rows = v.rows(0);
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.suffix.as_str())).collect::<Vec<_>>(), [("README.md", ""), ("m-Q4_K_M.gguf", ""), ("Q8_0", " · 2 files")]);
        // One click picks the whole variant.
        v.toggle(rows[2].key);
        assert_eq!(v.chosen(0), [1, 2, 3]);
        // Sizes are known from the source: shown without a check.
        v.apply((0..4).map(|i| GrabInfo { index: i, state: "file".into(), size: Some(1000), ..Default::default() }).collect());
        assert_eq!(v.totals(0).2, 3000);

        // A crawl appends links; a file outside the size limits is unchecked.
        let mut v = GrabView::new(Grab { id: 2, busy: Some("Reading".into()), ..Default::default() }, &["zip".to_string()]);
        v.push_links(vec![link("https://h/a.zip", None, "link"), link("https://h/b.zip", None, "link")], None, &["zip".to_string()]);
        assert_eq!(v.checked, [true, true]);
        assert_eq!(v.grab.busy, None);
        v.apply(vec![GrabInfo { index: 1, state: "skipped".into(), size: Some(5), note: Some("smaller than 1.0 MB".into()), ..Default::default() }]);
        assert_eq!(v.checked, [true, false]);
        assert_eq!(v.rows(0)[1].status, "Skipped: smaller than 1.0 MB");

        // Video pages (a playlist) are checked and count as videos.
        let mut v = GrabView::new(
            Grab { id: 3, links: vec![GrabLink { url: "https://yt/watch?v=1".into(), name: Some("Talk. Part 1".into()), text: "12:34".into(), kind: "media".into(), ..Default::default() }], ..Default::default() },
            &[],
        );
        assert_eq!(v.checked, [true]);
        v.chip = "Video".into();
        assert_eq!(v.chosen(0), [0]);
        assert_eq!((v.rows(0)[0].suffix.as_str(), v.rows(0)[0].category.as_str()), (" · 12:34", "Video"));
    }

    #[test]
    fn names_from_urls() {
        assert_eq!(name_from_url("https://h/a/b%20c.zip?x=1#y"), "b c.zip");
        assert_eq!(name_from_url("https://h/"), "https://h/");
        assert_eq!(name_from_url("https://h"), "https://h");
        assert_eq!(name_from_url("https://host/host"), "host");
        assert_eq!(name_from_url("https://h/%E2%82%AC%zz%"), "€%zz%", "bad escapes are kept as they are");
    }
}
