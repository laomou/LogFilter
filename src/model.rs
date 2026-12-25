use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct LevelMask: u8 {
        const V = 1 << 0;
        const D = 1 << 1;
        const I = 1 << 2;
        const W = 1 << 3;
        const E = 1 << 4;
        const F = 1 << 5;
    }
}

impl LevelMask {
    pub const ALL: LevelMask = LevelMask::all();

    pub fn from_char(c: char) -> Option<Self> {
        match c {
            'V' | 'v' => Some(Self::V),
            'D' | 'd' => Some(Self::D),
            'I' | 'i' => Some(Self::I),
            'W' | 'w' => Some(Self::W),
            'E' | 'e' => Some(Self::E),
            'F' | 'f' | 'A' | 'a' => Some(Self::F),
            _ => None,
        }
    }

    pub fn as_char(self) -> char {
        match self {
            Self::V => 'V',
            Self::D => 'D',
            Self::I => 'I',
            Self::W => 'W',
            Self::E => 'E',
            Self::F => 'F',
            _ => '?',
        }
    }

    pub fn from_kernel_digit(d: u8) -> Self {
        match d {
            0..=2 => Self::F,
            3 => Self::E,
            4 => Self::W,
            5 | 6 => Self::I,
            _ => Self::D,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Brief,
    Time,
    ThreadTime,
    /// HarmonyOS `hilog`: like threadtime but with a `Domain/Tag` field and a
    /// timestamp that may carry more than 3 fractional-second digits.
    HiLog,
    Kernel,
    Unknown,
}

/// Byte range `[start, end)` into a [`LogEntry::raw`] line.
type Span = (u32, u32);

/// One parsed log line. To keep memory low on large files, the whole original
/// line is stored once as a single `Box<str>` and each field is a byte range
/// into it (accessed via the methods below) — one allocation per entry instead
/// of six separate `String`s.
#[derive(Debug, Clone)]
pub struct LogEntry {
    raw: Box<str>,
    pub line_no: u64,
    pub level: LevelMask,
    date: Span,
    time: Span,
    pid: Span,
    tid: Span,
    uid: Span,
    tag: Span,
    message: Span,
    fields: Option<Box<Fields>>,
}

#[derive(Debug, Clone)]
struct Fields {
    names: std::sync::Arc<[String]>,
    spans: Box<[Span]>,
}

/// Estimated per-entry overhead beyond the line text: the fixed struct (the
/// `Box<str>` fat pointer, line number, level and seven spans) plus the
/// allocator's per-allocation header and size-class rounding.
pub const ENTRY_OVERHEAD: u64 = 128;

impl LogEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        raw: Box<str>,
        level: LevelMask,
        date: Span,
        time: Span,
        pid: Span,
        tid: Span,
        uid: Span,
        tag: Span,
        message: Span,
    ) -> Self {
        Self {
            raw,
            line_no: 0u64,
            level,
            date,
            time,
            pid,
            tid,
            uid,
            tag,
            message,
            fields: None,
        }
    }

    #[inline]
    fn slice(&self, s: Span) -> &str {
        &self.raw[s.0 as usize..s.1 as usize]
    }

    /// The complete original log line as ingested (from a file or the adb
    /// stream), before it was split into fields. Used when saving so the output
    /// preserves the source format instead of a re-joined table.
    #[inline]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Estimated resident cost of this entry, for the memory budget.
    #[inline]
    pub fn estimated_bytes(&self) -> u64 {
        self.raw.len() as u64
            + ENTRY_OVERHEAD
            + self
                .fields
                .as_ref()
                .map_or(0, |f| 64 + f.spans.len() as u64 * 8)
    }

    #[inline]
    pub fn date(&self) -> &str {
        self.slice(self.date)
    }
    #[inline]
    pub fn time(&self) -> &str {
        self.slice(self.time)
    }
    #[inline]
    pub fn pid(&self) -> &str {
        self.slice(self.pid)
    }
    #[inline]
    pub fn tid(&self) -> &str {
        self.slice(self.tid)
    }
    #[inline]
    pub fn uid(&self) -> &str {
        self.slice(self.uid)
    }
    #[inline]
    pub fn tag(&self) -> &str {
        self.slice(self.tag)
    }
    #[inline]
    pub fn message(&self) -> &str {
        self.slice(self.message)
    }

    pub(crate) fn set_fields(&mut self, names: std::sync::Arc<[String]>, spans: Box<[Span]>) {
        if !names.is_empty() {
            self.fields = Some(Box::new(Fields { names, spans }));
        }
    }
    /// Named text captured by the selected platform. Unknown fields stay blank.
    pub fn field(&self, name: &str) -> &str {
        match name {
            "date" => self.date(),
            "time" => self.time(),
            // lv is the documented short alias for level. Patterns that capture
            // it need a level column to show the text, not just the LevelMask.
            "level" => {
                let level = self.named_field("level");
                if level.is_empty() {
                    self.named_field("lv")
                } else {
                    level
                }
            }
            "pid" => self.pid(),
            "tid" => self.tid(),
            "uid" => self.uid(),
            "tag" => self.tag(),
            "message" => self.message(),
            _ => self.named_field(name),
        }
    }
    fn named_field(&self, name: &str) -> &str {
        self.fields
            .as_ref()
            .and_then(|f| {
                f.names
                    .iter()
                    .position(|n| n == name)
                    .map(|i| self.slice(f.spans[i]))
            })
            .unwrap_or("")
    }

    /// Build an entry from separate field strings (tests / synthetic data):
    /// concatenates the fields into one backing buffer and records their spans.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn from_fields(
        date: &str,
        time: &str,
        level: LevelMask,
        pid: &str,
        tid: &str,
        tag: &str,
        message: &str,
    ) -> Self {
        let mut raw = String::new();
        let push = |raw: &mut String, s: &str| {
            let start = raw.len() as u32;
            raw.push_str(s);
            (start, raw.len() as u32)
        };
        let d = push(&mut raw, date);
        let t = push(&mut raw, time);
        let p = push(&mut raw, pid);
        let i = push(&mut raw, tid);
        let g = push(&mut raw, tag);
        let m = push(&mut raw, message);
        Self {
            raw: raw.into_boxed_str(),
            line_no: 1u64,
            level,
            date: d,
            time: t,
            pid: p,
            tid: i,
            uid: (0, 0),
            tag: g,
            message: m,
            fields: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncodingChoice {
    #[default]
    #[serde(rename = "utf-8")]
    Utf8,
    Local,
}

impl EncodingChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Default)]
pub struct Model {
    pub entries: Vec<LogEntry>,
    pub filtered: Vec<u32>,
    pub bookmarks: HashSet<u32>,
    pub error_lines: Vec<u32>,
    pub file_path: Option<PathBuf>,
    /// Estimated resident bytes of `entries` (see [`LogEntry::estimated_bytes`]).
    /// Bumped by [`Model::append`], reset by [`Model::clear`]; the ingest thread
    /// stops recording once it reaches the budget from [`crate::memory`].
    pub estimated_bytes: u64,
    /// Bumped whenever the dataset is replaced wholesale (`clear()`).
    ///
    /// Entries are addressed by index, so a reader that snapshots indices needs a
    /// way to tell that a later index now refers to a *different* log — otherwise
    /// it would silently mix two datasets into one result.
    pub source_generation: u64,
    /// Entries evicted from the front of a live preview. Displayed line numbers
    /// keep advancing while all in-memory indices remain relative to the cache.
    pub first_line: usize,
    /// Bumped whenever `filtered` changes so UI caches (e.g. indicator buckets)
    /// invalidate accurately without hashing the index vector.
    pub filtered_rev: u64,
    /// Bumped whenever `bookmarks` changes.
    pub bookmarks_rev: u64,

    // Cached distinct-value counts for column picker panels.
    pub pid_counts: HashMap<String, usize>,
    pub tid_counts: HashMap<String, usize>,
    pub tag_counts: HashMap<String, usize>,
    pub level_counts: [usize; 6], // V/D/I/W/E/F
}

impl Model {
    pub fn replace_page(&mut self, path: PathBuf, entries: Vec<LogEntry>) {
        self.clear();
        self.file_path = Some(path);
        self.entries = entries;
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.level.contains(LevelMask::E) || entry.level.contains(LevelMask::F) {
                self.error_lines.push(index as u32);
            }
            bump_count(&mut self.pid_counts, entry.pid());
            bump_count(&mut self.tid_counts, entry.tid());
            bump_count(&mut self.tag_counts, entry.tag());
            if let Some(i) = level_index(entry.level) {
                self.level_counts[i] += 1;
            }
            self.estimated_bytes = self.estimated_bytes.saturating_add(entry.estimated_bytes());
        }
        self.filtered = (0..self.entries.len() as u32).collect();
        self.filtered_rev = self.filtered_rev.wrapping_add(1);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.filtered.clear();
        self.bookmarks.clear();
        self.error_lines.clear();
        self.file_path = None;
        self.estimated_bytes = 0;
        self.source_generation = self.source_generation.wrapping_add(1);
        self.filtered_rev = self.filtered_rev.wrapping_add(1);
        self.bookmarks_rev = self.bookmarks_rev.wrapping_add(1);
        self.pid_counts.clear();
        self.tid_counts.clear();
        self.tag_counts.clear();
        self.level_counts = [0; 6];
        self.first_line = 0;
    }

    pub fn append(&mut self, mut entry: LogEntry) {
        entry.line_no = (self.first_line + self.entries.len()) as u64 + 1;
        if entry.level.contains(LevelMask::E) || entry.level.contains(LevelMask::F) {
            self.error_lines.push(self.entries.len() as u32);
        }
        // Bump per-value counts. Clone the key only when it's a new distinct
        // value (cardinality is tiny), not once per line.
        bump_count(&mut self.pid_counts, entry.pid());
        bump_count(&mut self.tid_counts, entry.tid());
        bump_count(&mut self.tag_counts, entry.tag());
        if let Some(idx) = level_index(entry.level) {
            self.level_counts[idx] += 1;
        }
        // Saturating: the budget stops appends long before this could saturate, and
        // saturating_add keeps a debug build from panicking on the theoretical wrap.
        self.estimated_bytes = self.estimated_bytes.saturating_add(entry.estimated_bytes());
        self.entries.push(entry);
    }

    /// Evict in chunks to amortize Vec compaction. Every dependent index/count
    /// moves with the cache, and generation changes invalidate export snapshots.
    pub fn evict_to(&mut self, target_bytes: u64) -> usize {
        let mut count = 0;
        let mut remaining = self.estimated_bytes;
        while remaining > target_bytes && count < self.entries.len() {
            remaining = remaining.saturating_sub(self.entries[count].estimated_bytes());
            count += 1;
        }
        if count == 0 {
            return 0;
        }
        for entry in self.entries.drain(..count) {
            for (map, key) in [
                (&mut self.pid_counts, entry.pid()),
                (&mut self.tid_counts, entry.tid()),
                (&mut self.tag_counts, entry.tag()),
            ] {
                if let Some(value) = map.get_mut(key) {
                    *value -= 1;
                    if *value == 0 {
                        map.remove(key);
                    }
                }
            }
            if let Some(i) = level_index(entry.level) {
                self.level_counts[i] -= 1;
            }
        }
        self.estimated_bytes = remaining;
        self.first_line += count;
        let shift = count as u32;
        self.filtered = self
            .filtered
            .iter()
            .filter_map(|n| n.checked_sub(shift))
            .collect();
        self.bookmarks = self
            .bookmarks
            .iter()
            .filter_map(|n| n.checked_sub(shift))
            .collect();
        self.error_lines = self
            .error_lines
            .iter()
            .filter_map(|n| n.checked_sub(shift))
            .collect();
        self.source_generation = self.source_generation.wrapping_add(1);
        self.filtered_rev = self.filtered_rev.wrapping_add(1);
        self.bookmarks_rev = self.bookmarks_rev.wrapping_add(1);
        count
    }
}

/// Increment `map[key]`, allocating the key string only on first insert.
fn bump_count(map: &mut HashMap<String, usize>, key: &str) {
    if key.is_empty() {
        return;
    }
    if let Some(v) = map.get_mut(key) {
        *v += 1;
    } else {
        map.insert(key.to_string(), 1);
    }
}

pub fn level_index(lv: LevelMask) -> Option<usize> {
    if lv.contains(LevelMask::V) {
        Some(0)
    } else if lv.contains(LevelMask::D) {
        Some(1)
    } else if lv.contains(LevelMask::I) {
        Some(2)
    } else if lv.contains(LevelMask::W) {
        Some(3)
    } else if lv.contains(LevelMask::E) {
        Some(4)
    } else if lv.contains(LevelMask::F) {
        Some(5)
    } else {
        None
    }
}

pub const LEVEL_MASKS: [LevelMask; 6] = [
    LevelMask::V,
    LevelMask::D,
    LevelMask::I,
    LevelMask::W,
    LevelMask::E,
    LevelMask::F,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_rebases_indices_counts_and_preserves_line_numbers() {
        let mut m = Model::default();
        for tag in ["old", "old", "new", "new"] {
            m.append(LogEntry::from_fields(
                "",
                "",
                LevelMask::E,
                "1",
                "2",
                tag,
                "message",
            ));
        }
        m.filtered = vec![0, 1, 2, 3];
        m.bookmarks = [0, 2, 3].into();
        let generation = m.source_generation;
        let target = m.entries[2..].iter().map(LogEntry::estimated_bytes).sum();
        assert_eq!(m.evict_to(target), 2);
        assert_eq!(m.filtered, [0, 1]);
        assert_eq!(m.bookmarks, [0, 1].into());
        assert_eq!(m.error_lines, [0, 1]);
        assert_eq!(m.first_line, 2);
        assert_eq!(m.entries[0].line_no, 3);
        assert_eq!(m.tag_counts.get("old"), None);
        assert_eq!(m.tag_counts.get("new"), Some(&2));
        assert_eq!(m.level_counts[4], 2);
        assert_ne!(m.source_generation, generation);
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::E,
            "1",
            "2",
            "new",
            "last",
        ));
        assert_eq!(m.entries[2].line_no, 5);
        assert_eq!(m.error_lines, [0, 1, 2]);
        assert_eq!(
            m.estimated_bytes,
            m.entries.iter().map(LogEntry::estimated_bytes).sum()
        );
    }

    #[test]
    fn append_sets_line_no_sequentially() {
        let mut m = Model::default();
        for _ in 0..3 {
            m.append(LogEntry::from_fields(
                "",
                "",
                LevelMask::I,
                "1",
                "1",
                "T",
                "x",
            ));
        }
        assert_eq!(m.entries[0].line_no, 1);
        assert_eq!(m.entries[1].line_no, 2);
        assert_eq!(m.entries[2].line_no, 3);
    }

    #[test]
    fn append_tracks_error_lines() {
        let mut m = Model::default();
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "1",
            "1",
            "T",
            "info",
        ));
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::E,
            "1",
            "1",
            "T",
            "err",
        ));
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::W,
            "1",
            "1",
            "T",
            "warn",
        ));
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::F,
            "1",
            "1",
            "T",
            "fatal",
        ));
        // error_lines stores entry indices of E/F entries
        assert_eq!(m.error_lines, vec![1, 3]);
    }

    #[test]
    fn append_bumps_counts() {
        let mut m = Model::default();
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "100",
            "200",
            "TagA",
            "x",
        ));
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "100",
            "200",
            "TagA",
            "x",
        ));
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::E,
            "100",
            "300",
            "TagB",
            "x",
        ));
        assert_eq!(m.pid_counts["100"], 3);
        assert_eq!(m.tid_counts["200"], 2);
        assert_eq!(m.tid_counts["300"], 1);
        assert_eq!(m.tag_counts["TagA"], 2);
        assert_eq!(m.tag_counts["TagB"], 1);
        assert_eq!(m.level_counts[2], 2); // I
        assert_eq!(m.level_counts[4], 1); // E
    }

    #[test]
    fn estimated_bytes_tracks_appends_and_resets_on_clear() {
        let mut m = Model::default();
        assert_eq!(m.estimated_bytes, 0);

        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "",
            "",
            "",
            "abcd",
        ));
        assert_eq!(m.estimated_bytes, 4 + ENTRY_OVERHEAD);

        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "",
            "",
            "",
            "abcdefgh",
        ));
        assert_eq!(m.estimated_bytes, 4 + 8 + 2 * ENTRY_OVERHEAD);

        m.clear();
        assert_eq!(m.estimated_bytes, 0, "clearing must free the budget");
    }

    #[test]
    fn clear_resets_everything() {
        let mut m = Model::default();
        m.append(LogEntry::from_fields(
            "",
            "",
            LevelMask::E,
            "1",
            "1",
            "T",
            "x",
        ));
        m.bookmarks.insert(0);
        m.filtered.push(0);
        m.clear();
        assert!(m.entries.is_empty());
        assert!(m.filtered.is_empty());
        assert!(m.bookmarks.is_empty());
        assert!(m.error_lines.is_empty());
        assert!(m.pid_counts.is_empty());
        assert_eq!(m.level_counts, [0; 6]);
    }

    #[test]
    fn level_mask_from_char_variants() {
        assert_eq!(LevelMask::from_char('V'), Some(LevelMask::V));
        assert_eq!(LevelMask::from_char('v'), Some(LevelMask::V));
        assert_eq!(LevelMask::from_char('E'), Some(LevelMask::E));
        assert_eq!(LevelMask::from_char('A'), Some(LevelMask::F)); // alias
        assert_eq!(LevelMask::from_char('a'), Some(LevelMask::F));
        assert_eq!(LevelMask::from_char('X'), None);
    }

    #[test]
    fn level_index_maps_correctly() {
        assert_eq!(level_index(LevelMask::V), Some(0));
        assert_eq!(level_index(LevelMask::D), Some(1));
        assert_eq!(level_index(LevelMask::I), Some(2));
        assert_eq!(level_index(LevelMask::W), Some(3));
        assert_eq!(level_index(LevelMask::E), Some(4));
        assert_eq!(level_index(LevelMask::F), Some(5));
        assert_eq!(level_index(LevelMask::empty()), None);
    }
}
