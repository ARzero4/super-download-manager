//! Multi-part sets (`x.part01.rar` …, `x.7z.001` …) shown as one row in the list.
//!
//! A set is worked out from the file names (`sdm_proto::volumes`), per folder, so no
//! grouping is stored: parts added one by one, grabbed together or imported all group
//! the same way. A set needs at least two parts in view to become a row.

use crate::i18n::trn;
use sdm_proto::{DownloadInfo, Status, volumes};

/// The set a download belongs to: (key = folder + set, order within the set, set name).
pub fn set_of(d: &DownloadInfo) -> Option<(String, u32, String)> {
    if d.kind != "http" {
        return None;
    }
    let v = volumes::parse(d.file_name.as_deref()?)?;
    let key = format!("{}|{}", d.dest_dir.to_lowercase(), v.key());
    // A spanned zip's `.zip` is its last volume.
    Some((key, v.index.unwrap_or(u32::MAX), v.stem().to_string()))
}

/// Row id of a set: negative, so it never collides with a download id (and -1 stays "none").
pub fn group_id(first_part: i64) -> i64 {
    -(first_part + 2)
}

/// One download that stands for the whole set, for the list's formatting code.
pub fn summary(parts: &[&DownloadInfo], name: &str) -> DownloadInfo {
    let first = parts[0];
    let count = parts.len();
    let n = |s: Status| parts.iter().filter(|d| d.status == s).count();
    let (done, active, queued, failed) = (n(Status::Completed), n(Status::Downloading), n(Status::Queued), n(Status::Failed));
    let waiting = parts.iter().filter(|d| d.needs_link && d.status != Status::Completed).count();
    let total = parts.iter().map(|d| d.total).sum::<Option<u64>>();
    let downloaded: u64 = parts.iter().map(|d| if d.status == Status::Completed { d.total.unwrap_or(d.downloaded) } else { d.downloaded }).sum();
    let speed: f64 = parts.iter().map(|d| d.speed).sum();
    let status = if done == count {
        Status::Completed
    } else if active > 0 {
        Status::Downloading
    } else if queued > 0 {
        Status::Queued
    } else if failed > 0 && waiting == 0 {
        Status::Failed
    } else {
        Status::Paused
    };
    let note = match status {
        Status::Paused | Status::Failed if waiting > 0 => Some(trn!(
            "{n} part needs the browser · {done} of {count} done",
            "{n} parts need the browser · {done} of {count} done",
            waiting,
            done = done,
            count = count
        )),
        Status::Failed => Some(trn!("{n} part failed · {done} of {count} done", "{n} parts failed · {done} of {count} done", failed, done = done, count = count)),
        Status::Paused => Some(trn!("{done} of {n} part done", "{done} of {n} parts done", count, done = done)),
        _ => None,
    };
    DownloadInfo {
        id: first.id,
        url: first.url.clone(),
        file_name: Some(trn!("{name} ({n} part)", "{name} ({n} parts)", count, name = name)),
        file_path: None,
        dest_dir: first.dest_dir.clone(),
        status,
        total,
        downloaded,
        speed,
        eta_secs: match (total, speed > 0.0) {
            (Some(t), true) => Some(t.saturating_sub(downloaded) as f64 / speed),
            _ => None,
        },
        connections: parts.iter().map(|d| d.connections).sum(),
        resumable: parts.iter().all(|d| d.resumable || d.status == Status::Completed),
        error: note,
        category: first.category.clone(),
        created_at: parts.iter().map(|d| d.created_at).min().unwrap_or(first.created_at),
        completed_at: if done == count { parts.iter().filter_map(|d| d.completed_at).max() } else { None },
        source: first.source.clone(),
        kind: first.kind.clone(),
        queue: first.queue.clone(),
        needs_link: waiting > 0,
        page_url: None,
        needs_login: None,
        speed_limit: None,
    }
}

/// How far the whole set is, 0..=1, even while some parts' sizes are still unknown (parts
/// waiting for a browser link have none): such a part counts as the average known part
/// size, which suits multi-part archives, whose parts are nearly equal. Unknown only when
/// no part's size is known and none is done.
pub fn progress(parts: &[&DownloadInfo]) -> Option<f32> {
    let known: Vec<u64> = parts.iter().filter_map(|d| d.total.filter(|&t| t > 0)).collect();
    if known.is_empty() {
        let done = parts.iter().filter(|d| d.status == Status::Completed).count();
        return (done > 0).then(|| done as f32 / parts.len() as f32);
    }
    let avg = known.iter().sum::<u64>() as f64 / known.len() as f64;
    let (mut got, mut all) = (0.0, 0.0);
    for d in parts {
        let size = d.total.filter(|&t| t > 0).map_or(avg, |t| t as f64);
        all += size;
        got += if d.status == Status::Completed { size } else { (d.downloaded as f64).min(size) };
    }
    Some((got / all) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(id: i64, name: &str, status: Status, total: Option<u64>, downloaded: u64) -> DownloadInfo {
        DownloadInfo {
            id,
            url: format!("https://h/{name}"),
            file_name: Some(name.into()),
            file_path: None,
            dest_dir: "C:\\D".into(),
            status,
            total,
            downloaded,
            speed: if status == Status::Downloading { 100.0 } else { 0.0 },
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: "Compressed".into(),
            created_at: id,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        }
    }

    #[test]
    fn parts_of_one_set_share_a_key_and_sort_in_order() {
        let a = set_of(&part(1, "Big.part02.rar", Status::Queued, None, 0)).unwrap();
        let b = set_of(&part(2, "Big.part10.rar", Status::Queued, None, 0)).unwrap();
        let c = set_of(&part(3, "big.PART01.rar", Status::Queued, None, 0)).unwrap();
        assert_eq!(a.0, b.0);
        assert_eq!(a.0, c.0, "case doesn't split a set");
        assert!(c.1 < a.1 && a.1 < b.1);
        assert_eq!(a.2, "Big");
        let mut other = part(4, "Big.part01.rar", Status::Queued, None, 0);
        other.dest_dir = "C:\\Other".into();
        assert_ne!(set_of(&other).unwrap().0, a.0, "another folder is another set");
        assert!(set_of(&part(5, "movie.mkv", Status::Queued, None, 0)).is_none());
        assert!(group_id(1) < -1);
    }

    #[test]
    fn a_set_row_adds_up_its_parts() {
        let p = [
            part(1, "S.part1.rar", Status::Completed, Some(100), 100),
            part(2, "S.part2.rar", Status::Downloading, Some(100), 40),
            part(3, "S.part3.rar", Status::Queued, Some(50), 0),
        ];
        let refs: Vec<&DownloadInfo> = p.iter().collect();
        let s = summary(&refs, "S");
        assert_eq!(s.status, Status::Downloading);
        assert_eq!(s.total, Some(250));
        assert_eq!(s.downloaded, 140);
        assert_eq!(s.file_name.as_deref(), Some("S (3 parts)"));
        assert_eq!(s.eta_secs, Some(110.0 / 100.0));

        let mut w = p.clone();
        w[1].status = Status::Paused;
        w[1].needs_link = true;
        w[2].status = Status::Paused;
        let refs: Vec<&DownloadInfo> = w.iter().collect();
        let s = summary(&refs, "S");
        assert_eq!(s.status, Status::Paused);
        assert!(s.needs_link);
        assert!(s.error.unwrap().contains("1 part needs the browser"));

        let unknown = [part(1, "S.part1.rar", Status::Queued, None, 0), part(2, "S.part2.rar", Status::Queued, Some(5), 0)];
        let refs: Vec<&DownloadInfo> = unknown.iter().collect();
        assert_eq!(summary(&refs, "S").total, None, "unknown while any part's size is unknown");
    }

    #[test]
    fn a_set_shows_progress_while_some_sizes_are_unknown() {
        let p = [
            part(1, "S.part1.rar", Status::Completed, Some(100), 100),
            part(2, "S.part2.rar", Status::Downloading, Some(100), 50),
            part(3, "S.part3.rar", Status::Paused, None, 0),
            part(4, "S.part4.rar", Status::Paused, None, 0),
        ];
        let refs: Vec<&DownloadInfo> = p.iter().collect();
        assert_eq!(progress(&refs), Some(150.0 / 400.0));
        let none = [part(1, "S.part1.rar", Status::Paused, None, 0)];
        assert_eq!(progress(&none.iter().collect::<Vec<_>>()), None);
    }
}
