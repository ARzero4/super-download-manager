//! The download table's columns (docs/UI_REDESIGN.md §3.5): which ones show, in what order
//! and how wide (kept in `ui.json`), and where each one lands for a given table width.
//!
//! The layout is computed here, once, and both the header and every row read the same
//! numbers, so a header ends exactly where its cells end.

use crate::i18n::n_;
use serde::{Deserialize, Serialize};

/// One column the table can show.
pub struct Column {
    pub key: &'static str,
    /// English title (translated where it is shown).
    pub title: &'static str,
    /// Default width in logical px, padding included (Name: its minimum; it stretches).
    pub width: u32,
    /// Numbers and dates: right-aligned.
    pub right: bool,
    pub default_on: bool,
}

const fn col(key: &'static str, title: &'static str, width: u32, right: bool, default_on: bool) -> Column {
    Column { key, title, width, right, default_on }
}

/// Every column, in the default order.
pub const COLUMNS: [Column; 15] = [
    col("name", n_!("Name"), 240, false, true),
    col("size", n_!("Size"), 80, true, true),
    col("progress", n_!("Progress"), 132, false, true),
    col("speed", n_!("Speed"), 88, true, true),
    col("eta", n_!("Time left"), 64, true, true),
    col("status", n_!("Status"), 176, false, true),
    col("added", n_!("Added"), 88, true, true),
    col("downloaded", n_!("Downloaded"), 88, true, false),
    col("connections", n_!("Connections"), 56, true, false),
    col("queue", n_!("Queue"), 96, false, false),
    col("category", n_!("Category"), 96, false, false),
    col("host", n_!("Host"), 140, false, false),
    col("folder", n_!("Saved to"), 200, false, false),
    col("completed", n_!("Completed on"), 112, true, false),
    col("peers", n_!("Peers"), 56, true, false),
];

/// Name never gets narrower than this.
pub const NAME_MIN: u32 = 240;
/// Narrowest any other column can be dragged.
pub const MIN_WIDTH: u32 = 40;
const MAX_WIDTH: u32 = 800;
/// Dropped first when the window is too narrow; Speed, Progress and Status never are.
const AUTO_HIDE: [&str; 3] = ["added", "size", "eta"];

pub fn column(key: &str) -> Option<&'static Column> {
    COLUMNS.iter().find(|c| c.key == key)
}

/// A column as saved in `ui.json`: order is the list's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnPref {
    pub key: String,
    pub width: u32,
    pub visible: bool,
}

pub fn defaults() -> Vec<ColumnPref> {
    COLUMNS.iter().map(|c| ColumnPref { key: c.key.into(), width: c.width, visible: c.default_on }).collect()
}

/// Saved columns made safe: unknown keys and duplicates dropped, missing ones added
/// (hidden) at the end, widths clamped, Name always shown.
pub fn normalize(saved: &[ColumnPref]) -> Vec<ColumnPref> {
    if saved.is_empty() {
        return defaults();
    }
    let mut out: Vec<ColumnPref> = Vec::new();
    for p in saved {
        if column(&p.key).is_some() && !out.iter().any(|o| o.key == p.key) {
            out.push(ColumnPref { key: p.key.clone(), width: p.width.clamp(MIN_WIDTH, MAX_WIDTH), visible: p.visible || p.key == "name" });
        }
    }
    for c in &COLUMNS {
        if !out.iter().any(|o| o.key == c.key) {
            out.push(ColumnPref { key: c.key.into(), width: c.width, visible: false });
        }
    }
    out
}

/// Where one shown column lands.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub key: &'static str,
    pub x: u32,
    pub w: u32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    /// Shown columns, left to right.
    pub cols: Vec<Placed>,
    /// Width of all columns together (more than the table: it scrolls sideways).
    pub total: u32,
}

impl Layout {
    pub fn get(&self, key: &str) -> Option<&Placed> {
        self.cols.iter().find(|c| c.key == key)
    }
}

/// Place the columns in a table `avail` px wide. Name takes what the others leave (at least
/// [`NAME_MIN`]) unless the user set its width (`name_width`). When even that doesn't fit,
/// Added, then Size, then Time left are left out.
pub fn layout(prefs: &[ColumnPref], name_width: Option<u32>, avail: u32) -> Layout {
    let shown: Vec<(&'static Column, u32)> = prefs.iter().filter(|p| p.visible).filter_map(|p| column(&p.key).map(|c| (c, p.width))).collect();
    let mut fixed: u32 = shown.iter().filter(|(c, _)| c.key != "name").map(|(_, w)| w).sum();
    let mut dropped: Vec<&str> = Vec::new();
    for key in AUTO_HIDE {
        if NAME_MIN + fixed <= avail {
            break;
        }
        if let Some((_, w)) = shown.iter().find(|(c, _)| c.key == key) {
            fixed -= w;
            dropped.push(key);
        }
    }
    let name_w = match name_width {
        Some(w) => w.max(NAME_MIN),
        None => avail.saturating_sub(fixed).max(NAME_MIN),
    };
    let mut x = 0;
    let mut cols = Vec::new();
    for (c, w) in shown {
        if dropped.contains(&c.key) {
            continue;
        }
        let w = if c.key == "name" { name_w } else { w };
        cols.push(Placed { key: c.key, x, w });
        x += w;
    }
    Layout { cols, total: x }
}

/// Move `key` to where the header was dropped (`drop_x`, in header coordinates): before the
/// column under the pointer when it's on that column's left half, else after it.
pub fn move_to(prefs: &mut Vec<ColumnPref>, layout: &Layout, key: &str, drop_x: f32) {
    let Some(from) = prefs.iter().position(|p| p.key == key) else { return };
    let target = layout.cols.iter().find(|c| drop_x < (c.x + c.w) as f32).or(layout.cols.last());
    let Some(target) = target else { return };
    if target.key == key {
        return;
    }
    let before = drop_x < target.x as f32 + target.w as f32 / 2.0;
    let item = prefs.remove(from);
    let Some(t) = prefs.iter().position(|p| p.key == target.key) else {
        prefs.insert(from, item);
        return;
    };
    prefs.insert(if before { t } else { t + 1 }, item);
}

/// Width while a divider is dragged (the caller keeps Name's width separately).
/// Drag `key`'s right edge to width `w`. The edge follows the pointer: resizing another
/// column first pins Name at its current width (else Name, which takes the free space,
/// would shrink by as much and the column would grow to the left). A column can't grow so
/// wide that others would be hidden to make room; the table scrolls sideways instead.
pub fn resize(prefs: &mut [ColumnPref], name_width: &mut Option<u32>, layout: &Layout, avail: u32, key: &str, w: f32) {
    if key == "name" {
        *name_width = Some(clamp_width(w).max(NAME_MIN));
        return;
    }
    if name_width.is_none() {
        *name_width = layout.get("name").map(|p| p.w);
    }
    let others: u32 = layout.cols.iter().filter(|c| c.key != "name" && c.key != key).map(|c| c.w).sum();
    let max_w = avail.saturating_sub(NAME_MIN + others).max(MIN_WIDTH);
    if let Some(p) = prefs.iter_mut().find(|p| p.key == key) {
        p.width = clamp_width(w).min(max_w);
    }
}

/// Double-click on a header's edge: Name takes the free space again; another column goes
/// back to its default width.
pub fn reset_width(prefs: &mut [ColumnPref], name_width: &mut Option<u32>, key: &str) {
    if key == "name" {
        *name_width = None;
    } else if let (Some(p), Some(c)) = (prefs.iter_mut().find(|p| p.key == key), column(key)) {
        p.width = c.width;
    }
}

pub fn clamp_width(w: f32) -> u32 {
    (w.round().max(0.0) as u32).clamp(MIN_WIDTH, MAX_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizing_a_column_moves_only_its_right_edge() {
        let mut prefs = defaults();
        let mut name = None;
        let avail = 1400;
        let before = layout(&prefs, name, avail);
        let size = before.get("size").map(|p| Placed { key: p.key, x: p.x, w: p.w }).unwrap();
        let name_w = before.get("name").unwrap().w;
        resize(&mut prefs, &mut name, &before, avail, "size", (size.w + 30) as f32);
        let after = layout(&prefs, name, avail);
        let s2 = after.get("size").unwrap();
        assert_eq!(after.get("name").unwrap().w, name_w, "Name keeps its width");
        assert_eq!((s2.x, s2.w), (size.x, size.w + 30), "the left edge stays, the right edge follows");
        assert_eq!(after.cols.len(), before.cols.len(), "nothing is hidden");
        // Far too wide: capped so every column still shows.
        resize(&mut prefs, &mut name, &after, avail, "size", 5000.0);
        let capped = layout(&prefs, name, avail);
        assert_eq!(capped.cols.len(), before.cols.len());
        // Double-click on the edges: defaults again, Name fills the free space.
        reset_width(&mut prefs, &mut name, "size");
        reset_width(&mut prefs, &mut name, "name");
        assert_eq!(layout(&prefs, name, avail).get("size").unwrap().w, column("size").unwrap().width);
        assert_eq!(name, None);
    }

    fn keys(l: &Layout) -> Vec<&str> {
        l.cols.iter().map(|c| c.key).collect()
    }

    #[test]
    fn name_stretches_and_cells_follow_each_other() {
        let l = layout(&defaults(), None, 1064);
        assert_eq!(keys(&l), ["name", "size", "progress", "speed", "eta", "status", "added"]);
        assert_eq!(l.total, 1064);
        assert_eq!(l.get("name").unwrap().w, 1064 - (80 + 132 + 88 + 64 + 176 + 88));
        for pair in l.cols.windows(2) {
            assert_eq!(pair[0].x + pair[0].w, pair[1].x, "no gaps or overlaps");
        }
    }

    #[test]
    fn narrow_tables_drop_added_then_size_then_time_left() {
        let fixed = 80 + 132 + 88 + 64 + 176 + 88;
        let l = layout(&defaults(), None, NAME_MIN + fixed - 1);
        assert_eq!(keys(&l), ["name", "size", "progress", "speed", "eta", "status"]);
        let l = layout(&defaults(), None, NAME_MIN + fixed - 88 - 1);
        assert_eq!(keys(&l), ["name", "progress", "speed", "eta", "status"]);
        let l = layout(&defaults(), None, 300);
        assert_eq!(keys(&l), ["name", "progress", "speed", "status"], "speed, progress and status stay");
        assert!(l.total > 300, "it scrolls sideways");
    }

    #[test]
    fn a_set_name_width_leaves_the_rest_empty() {
        let l = layout(&defaults(), Some(300), 1400);
        assert_eq!(l.get("name").unwrap().w, 300);
        assert!(l.total < 1400);
        assert_eq!(layout(&defaults(), Some(10), 1400).get("name").unwrap().w, NAME_MIN);
    }

    #[test]
    fn saved_columns_are_made_safe() {
        let saved = vec![
            ColumnPref { key: "speed".into(), width: 5, visible: true },
            ColumnPref { key: "bogus".into(), width: 90, visible: true },
            ColumnPref { key: "name".into(), width: 300, visible: false },
            ColumnPref { key: "speed".into(), width: 90, visible: false },
        ];
        let n = normalize(&saved);
        assert_eq!(n.len(), COLUMNS.len());
        assert_eq!(n[0], ColumnPref { key: "speed".into(), width: MIN_WIDTH, visible: true });
        assert!(n[1].key == "name" && n[1].visible, "name can't be hidden");
        assert!(n[2..].iter().all(|p| !p.visible), "new columns come in hidden");
        assert_eq!(normalize(&[]), defaults());
    }

    #[test]
    fn dropping_a_header_reorders() {
        let mut p = defaults();
        let l = layout(&p, None, 1064);
        let status = l.get("status").unwrap().clone();
        // Speed dropped on the left half of Status: just before it.
        move_to(&mut p, &l, "speed", status.x as f32 + 10.0);
        let order: Vec<&str> = p.iter().filter(|c| c.visible).map(|c| c.key.as_str()).collect();
        assert_eq!(order, ["name", "size", "progress", "eta", "speed", "status", "added"]);
        // Dropped past the end: last.
        let l = layout(&p, None, 1064);
        move_to(&mut p, &l, "name", 5000.0);
        assert_eq!(p.iter().rfind(|c| c.visible).unwrap().key, "name");
    }
}
