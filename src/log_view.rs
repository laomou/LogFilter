//! Resident log state and its ingestion/filtering protocol behind a read-only view.
//! Writers never expose the model lock: source replacement, cache eviction and
//! bookmark edits invalidate filtering here. Renderers borrow a short read guard.
use crate::filter::FilterSpec;
use crate::io::{LineReceiver, LineRecvTimeoutError};
use crate::lock::{MutexExt, RwLockExt};
use crate::model::{LogEntry, LogFormat, Model};
use crate::platform::Parser;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};
use std::thread;
use std::time::Duration;

type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct LogView {
    inner: Arc<Inner>,
}
struct Inner {
    parser: Arc<RwLock<Parser>>,
    model: Arc<RwLock<Model>>,
    shared_filter: Arc<RwLock<FilterSpec>>,
    gen: Arc<AtomicU64>,
    filtered_gen: Arc<AtomicU64>,
    source_epoch: Arc<AtomicU64>,
    source_format_hint: Arc<Mutex<LogFormat>>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    log_budget: u64,
    recording_full: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.source_epoch.fetch_add(1, Ordering::AcqRel);
        let (lock, wake) = &*self.wake;
        let _guard = lock.lock_recover();
        self.stopped.store(true, Ordering::Release);
        wake.notify_one();
    }
}

pub struct PreviewUpdate {
    pub accepted: bool,
    pub appended: bool,
    pub evicted: bool,
    pub omitted: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportSnapshotError {
    /// The installed filtered result belongs to an older filter revision.
    FilterPending,
}

pub struct ExportSnapshot {
    model: Arc<RwLock<Model>>,
    generation: u64,
    indices: Vec<u32>,
}
impl ExportSnapshot {
    pub fn export(&self, destination: &Path) -> std::io::Result<(usize, ExportEnd)> {
        write_filtered_rows(&self.model, self.generation, &self.indices, destination)
    }
}

impl LogView {
    pub fn new(
        filter: FilterSpec,
        budget: u64,
        input: LineReceiver,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let view = Self {
            inner: Arc::new(Inner {
                parser: Arc::new(RwLock::new(Parser::default())),
                model: Arc::new(RwLock::new(Model::default())),
                shared_filter: Arc::new(RwLock::new(filter)),
                gen: Arc::new(AtomicU64::new(0)),
                filtered_gen: Arc::new(AtomicU64::new(u64::MAX)),
                source_epoch: Arc::new(AtomicU64::new(0)),
                source_format_hint: Arc::new(Mutex::new(LogFormat::Unknown)),
                wake: Arc::new((Mutex::new(false), Condvar::new())),
                log_budget: budget,
                recording_full: Arc::new(AtomicBool::new(false)),
                stopped: Arc::new(AtomicBool::new(false)),
            }),
        };
        let notify: Notify = Arc::new(notify);
        view.spawn_filter_thread(notify.clone());
        view.spawn_ingest_thread(notify, input);
        view.refilter();
        view
    }
    pub fn read_recover(&self) -> RwLockReadGuard<'_, Model> {
        self.inner.model.read_recover()
    }
    #[cfg(test)]
    pub fn mark_full_for_test(&self) {
        self.inner.recording_full.store(true, Ordering::Relaxed);
    }
    pub fn parser(&self) -> Parser {
        self.inner.parser.read_recover().clone()
    }
    /// Replace the active parser without re-parsing currently cached entries.
    /// Used when a local file is about to be reloaded from disk under the new rules.
    pub fn set_parser_only(&self, parser: Parser) {
        let _model = self.inner.model.write_recover();
        *self.inner.parser.write_recover() = parser;
    }
    /// Reinterpret cached text atomically; in-flight ingestion acquires this same
    /// lock before using the parser, so results cannot mix rule snapshots.
    pub fn set_parser(&self, parser: Parser) {
        let mut model = self.inner.model.write_recover();
        *self.inner.parser.write_recover() = parser.clone();
        let entries = model
            .entries
            .iter()
            .map(|entry| {
                let mut parsed = parser.parse(entry.raw().to_owned(), LogFormat::Unknown).0;
                parsed.line_no = entry.line_no;
                parsed
            })
            .collect();
        let path = model.file_path.clone();
        let first_line = model.first_line;
        let bookmarks = model.bookmarks.clone();
        model.replace_page(path.clone().unwrap_or_default(), entries);
        model.file_path = path;
        model.first_line = first_line;
        model.bookmarks = bookmarks;
        model.bookmarks_rev = model.bookmarks_rev.wrapping_add(1);
        model.evict_to(self.inner.log_budget);
        self.refilter();
    }
    pub fn filter(&self) -> FilterSpec {
        self.inner.shared_filter.read_recover().clone()
    }
    /// Cancellation token shared with file readers and disk preview workers.
    pub fn source_epoch(&self) -> Arc<AtomicU64> {
        self.inner.source_epoch.clone()
    }
    pub fn is_full(&self) -> bool {
        self.inner.recording_full.load(Ordering::Relaxed)
    }
    pub fn set_filter(&self, filter: FilterSpec) {
        // Serialize the revision with commits and bookmark/source mutations.
        let _model = self.inner.model.write_recover();
        *self.inner.shared_filter.write_recover() = filter;
        self.refilter();
    }
    fn wake(&self) {
        let (lock, wake) = &*self.inner.wake;
        *lock.lock_recover() = true;
        wake.notify_one();
    }
    fn refilter(&self) {
        self.inner.gen.fetch_add(1, Ordering::AcqRel);
        self.wake();
    }
    /// The callback retags a live producer before the write lock is released.
    /// File readers are cancelled by the epoch increment; queued old rows are rejected.
    pub fn replace_source(
        &self,
        path: Option<PathBuf>,
        format: Option<LogFormat>,
        retag: impl FnOnce(u64),
    ) -> u64 {
        let mut model = self.inner.model.write_recover();
        if let Some(format) = format {
            *self.inner.source_format_hint.lock_recover() = format;
        }
        let epoch = self.inner.source_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        retag(epoch);
        model.clear();
        model.file_path = path;
        self.inner.recording_full.store(false, Ordering::Relaxed);
        self.refilter();
        epoch
    }
    pub fn cancel_source(&self) {
        let _model = self.inner.model.write_recover();
        self.inner.source_epoch.fetch_add(1, Ordering::AcqRel);
    }
    pub fn replace_page(&self, path: PathBuf, entries: Vec<LogEntry>, bookmarks: HashSet<u32>) {
        let mut model = self.inner.model.write_recover();
        model.replace_page(path, entries);
        model.bookmarks = bookmarks;
        model.bookmarks_rev = model.bookmarks_rev.wrapping_add(1);
        self.refilter();
    }
    pub fn set_bookmarks(&self, bookmarks: HashSet<u32>) {
        let mut model = self.inner.model.write_recover();
        model.bookmarks = bookmarks;
        model.bookmarks_rev = model.bookmarks_rev.wrapping_add(1);
        self.refilter();
    }
    pub fn toggle_bookmark(&self, row: u32) {
        self.toggle_bookmarks(&[row]);
    }
    pub fn toggle_bookmarks(&self, rows: &[u32]) {
        let mut model = self.inner.model.write_recover();
        let len = model.entries.len();
        let mut changed = false;
        for &row in rows {
            if (row as usize) >= len {
                continue;
            }
            if !model.bookmarks.remove(&row) {
                model.bookmarks.insert(row);
            }
            changed = true;
        }
        if !changed {
            return;
        }
        model.bookmarks_rev = model.bookmarks_rev.wrapping_add(1);
        if self.inner.shared_filter.read_recover().bookmarks_only {
            self.refilter();
        }
    }
    /// Append already-parsed disk-preview rows, evicting old rows in bounded chunks.
    /// The returned eviction flag invalidates UI row selections, not filter state.
    pub fn append_preview(&self, epoch: u64, entries: Vec<LogEntry>, budget: u64) -> PreviewUpdate {
        let mut model = self.inner.model.write_recover();
        let mut result = PreviewUpdate {
            accepted: epoch == self.inner.source_epoch.load(Ordering::Acquire),
            appended: false,
            evicted: false,
            omitted: 0,
        };
        if !result.accepted {
            return result;
        }
        for entry in entries {
            let cost = entry.estimated_bytes();
            if cost > budget {
                result.omitted += 1;
                continue;
            }
            if model.estimated_bytes.saturating_add(cost) > budget {
                let target = (budget * 3 / 4).min(budget.saturating_sub(cost));
                result.evicted |= model.evict_to(target) > 0;
            }
            model.append(entry);
            result.appended = true;
        }
        if result.evicted {
            self.refilter();
        } else if result.appended {
            self.wake();
        }
        result
    }
    /// None means the source has no rows. An empty filtered result still exports an empty file.
    /// A pending filter revision is rejected instead of exporting stale rows.
    pub fn export_snapshot(&self) -> Result<Option<ExportSnapshot>, ExportSnapshotError> {
        let model = self.inner.model.read_recover();
        if model.entries.is_empty() && model.filtered.is_empty() {
            return Ok(None);
        }
        if self.inner.gen.load(Ordering::Acquire) != self.inner.filtered_gen.load(Ordering::Acquire)
        {
            return Err(ExportSnapshotError::FilterPending);
        }
        Ok(Some(ExportSnapshot {
            model: self.inner.model.clone(),
            generation: model.source_generation,
            indices: model.filtered.clone(),
        }))
    }
    /// Internal fixture seam for UI tests; production callers cannot mutate state directly.
    #[cfg(test)]
    pub fn write_recover(&self) -> std::sync::RwLockWriteGuard<'_, Model> {
        self.inner.model.write_recover()
    }
    fn spawn_ingest_thread(&self, notify: Notify, rx: LineReceiver) {
        let model = self.inner.model.clone();
        let parser = self.inner.parser.clone();
        let wake = self.inner.wake.clone();
        let budget = self.inner.log_budget;
        let full = self.inner.recording_full.clone();
        let source_epoch = self.inner.source_epoch.clone();
        let source_format_hint = self.inner.source_format_hint.clone();
        let stopped = self.inner.stopped.clone();
        thread::Builder::new()
            .name("ingest".into())
            .spawn(move || {
                let mut batch: Vec<(u64, String)> = Vec::with_capacity(256);
                let mut pending: Option<(u64, String)> = None;
                // Cached hint to avoid locking on every line; refreshed when the
                // epoch changes. Locked to the first non-Unknown format seen so
                // we skip the full 4-regex scan for homogeneous streams.
                let mut hint = (u64::MAX, LogFormat::Unknown);
                loop {
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let first = match pending.take() {
                        Some(line) => line,
                        None => match rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(first) => first,
                            Err(LineRecvTimeoutError::Timeout) => continue,
                            Err(LineRecvTimeoutError::Disconnected) => return,
                        },
                    };
                    batch.clear();
                    let mut batch_bytes = first.1.len();
                    batch.push(first);
                    // Drain at most 512 lines / 25ms and 256 MiB of text. Keep a
                    // line that would cross the byte budget for the next batch;
                    // otherwise draining the bounded channel into this Vec would
                    // merely move the unbounded memory peak downstream.
                    let deadline = std::time::Instant::now() + Duration::from_millis(25);
                    while batch.len() < 512 && batch_bytes < crate::io::MAX_QUEUED_BYTES {
                        let remain = deadline.saturating_duration_since(std::time::Instant::now());
                        if remain.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(remain) {
                            Ok(line) => {
                                if batch_bytes.saturating_add(line.1.len())
                                    > crate::io::MAX_QUEUED_BYTES
                                {
                                    pending = Some(line);
                                    break;
                                }
                                batch_bytes += line.1.len();
                                batch.push(line);
                            }
                            Err(_) => break,
                        }
                    }
                    let was_full = full.load(Ordering::Relaxed);
                    let appended = append_batch(
                        &model,
                        &mut batch,
                        &BatchContext {
                            parser: &parser,
                            source_epoch: &source_epoch,
                            source_format_hint: &source_format_hint,
                            budget,
                            full: &full,
                        },
                        &mut hint,
                    );
                    if full.load(Ordering::Relaxed) && !was_full {
                        // Nothing was added, but the notice must reach the screen:
                        // a frozen table looks exactly like a device gone quiet.
                        notify();
                    }
                    if appended {
                        // Wake the filter thread for an append-only pass. Deliberately
                        // do NOT bump `gen` — that's reserved for filter-spec changes,
                        // which force a full recompute (see spawn_filter_thread).
                        let (lock, cvar) = &*wake;
                        *lock.lock_recover() = true;
                        cvar.notify_one();
                        notify();
                    }
                }
            })
            .expect("spawn ingest thread");
    }
    fn spawn_filter_thread(&self, notify: Notify) {
        let model = self.inner.model.clone();
        let spec_lock = self.inner.shared_filter.clone();
        let gen = self.inner.gen.clone();
        let filtered_gen = self.inner.filtered_gen.clone();
        let wake = self.inner.wake.clone();
        let stopped = self.inner.stopped.clone();
        thread::Builder::new()
            .name("filter".into())
            .spawn(move || {
                let (lock, cvar) = &*wake;
                // Incremental state carried across wakes:
                //  * `last_spec_gen` — the `gen` the current `filtered` was built for.
                //  * `processed_len` — how many entries are already reflected in it.
                // A wake does a full recompute only when the spec changed or the log
                // shrank (clear/reload); otherwise it just filters the appended tail
                // and extends `filtered`, so streaming stays O(N) overall instead of
                // O(N²) (which is what re-scanning from 0 every batch would cost).
                let mut last_spec_gen: u64 = u64::MAX;
                let mut processed_len: usize = 0;
                let mut last_source_generation = u64::MAX;
                loop {
                    let mut pending = lock.lock_recover();
                    while !*pending && !stopped.load(Ordering::Acquire) {
                        // Recover the guard on poisoning rather than crashing the
                        // filter thread if another thread panicked while holding it.
                        let (p, _) = cvar
                            .wait_timeout(pending, Duration::from_secs(60))
                            .unwrap_or_else(|e| e.into_inner());
                        pending = p;
                    }
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    *pending = false;
                    drop(pending);

                    let spec_gen = gen.load(Ordering::Acquire);
                    let spec = spec_lock.read_recover().clone();
                    let (entries_len, source_generation) = {
                        let m = model.read_recover();
                        (m.entries.len(), m.source_generation)
                    };

                    let full = spec_gen != last_spec_gen
                        || entries_len < processed_len
                        || source_generation != last_source_generation;
                    let start = if full { 0 } else { processed_len };

                    let cap = if full {
                        entries_len / 4
                    } else {
                        (entries_len - start) / 2 + 1
                    };
                    let mut out: Vec<u32> = Vec::with_capacity(cap);
                    let mut aborted = false;
                    // Process in chunks holding the read lock once per chunk instead
                    // of once per row: amortizes lock cost while still yielding to
                    // writers (ingest/clear) and checking abort between chunks.
                    const CHUNK: usize = 4096;
                    let mut i = start;
                    while i < entries_len {
                        // Abort only on a *spec* change; data growth is picked up by
                        // the next wake continuing from `processed_len`.
                        if gen.load(Ordering::Acquire) != spec_gen {
                            aborted = true;
                            break;
                        }
                        let end = (i + CHUNK).min(entries_len);
                        let m = model.read_recover();
                        if m.source_generation != source_generation {
                            aborted = true;
                            break;
                        }
                        let hi = end.min(m.entries.len());
                        for j in i..hi {
                            if spec.matches(&m.entries[j], j as u32, &m.bookmarks) {
                                out.push(j as u32);
                            }
                        }
                        drop(m);
                        if hi < end {
                            aborted = true; // entries shrank (cleared) — stop early
                            break;
                        }
                        i = end;
                    }

                    if aborted {
                        // Discard the partial result and force a full redo next wake.
                        processed_len = 0;
                        last_spec_gen = u64::MAX;
                        continue;
                    }

                    // Commit under the write lock, re-validating against a clear that
                    // could have landed since we snapshotted `entries_len` — otherwise
                    // `filtered` could hold indices past the end of a shrunk log.
                    let mut m = model.write_recover();
                    if gen.load(Ordering::Acquire) != spec_gen
                        || m.entries.len() < entries_len
                        || m.source_generation != source_generation
                    {
                        drop(m);
                        processed_len = 0;
                        last_spec_gen = u64::MAX;
                        continue;
                    }
                    if full {
                        m.filtered = out;
                        m.filtered_rev = m.filtered_rev.wrapping_add(1);
                    } else if !out.is_empty() {
                        m.filtered.extend(out);
                        m.filtered_rev = m.filtered_rev.wrapping_add(1);
                    }
                    filtered_gen.store(spec_gen, Ordering::Release);
                    drop(m);
                    processed_len = entries_len;
                    last_spec_gen = spec_gen;
                    last_source_generation = source_generation;
                    notify();
                }
            })
            .expect("spawn filter thread");
    }
}

/// Append a received batch to the model, returning whether anything was added.
///
/// Clear and source replacement advance the epoch under the same model lock.
/// A batch can straddle that boundary: retain each new line and drop each old
/// line using its producer's epoch, without discarding the rest of the queue.
struct BatchContext<'a> {
    parser: &'a RwLock<Parser>,
    source_epoch: &'a AtomicU64,
    source_format_hint: &'a Mutex<LogFormat>,
    /// Resident budget for the in-memory log.
    budget: u64,
    /// Set when the budget stopped this batch, so the UI can say so.
    full: &'a AtomicBool,
}

fn append_batch(
    model: &RwLock<Model>,
    batch: &mut Vec<(u64, String)>,
    ctx: &BatchContext<'_>,
    hint: &mut (u64, LogFormat),
) -> bool {
    let mut appended = false;
    let mut m = model.write_recover();
    let epoch = ctx.source_epoch.load(Ordering::Acquire);
    let parser = ctx.parser.read_recover();
    if hint.0 != epoch {
        *hint = (epoch, *ctx.source_format_hint.lock_recover());
    }
    for (ep, line) in batch.drain(..) {
        if ep != epoch {
            continue;
        }
        // Check every row before parsing/allocating its entry. Once a row no
        // longer fits, stop recording until clear, but keep draining the pipe.
        let cost = (line.len() as u64)
            .saturating_add(crate::model::ENTRY_OVERHEAD)
            .saturating_add(parser.extra_bytes());
        if ctx.full.load(Ordering::Relaxed) || cost > ctx.budget.saturating_sub(m.estimated_bytes) {
            ctx.full.store(true, Ordering::Relaxed);
            continue;
        }
        let (entry, fmt) = parser.parse(line, hint.1);
        // Lock in the format on the first matched line so subsequent lines skip
        // the full scan entirely.
        if hint.1 == LogFormat::Unknown && fmt != LogFormat::Unknown {
            hint.1 = fmt;
        }
        m.append(entry);
        if m.estimated_bytes >= ctx.budget {
            ctx.full.store(true, Ordering::Relaxed);
        }
        appended = true;
    }
    appended
}

/// Rows copied out of the model per read-lock acquisition while exporting.
const SAVE_CHUNK_ROWS: usize = 4096;

/// Soft per-chunk byte target, so a chunk normally stays a few MiB.
///
/// *Soft* because an individual row longer than this is still copied whole — it
/// has to be in memory to be written — so this bounds every chunk except one
/// holding such a row.
const SAVE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// How an export finished.
pub enum ExportEnd {
    /// Every row in the snapshot was written.
    Complete,
    /// The dataset was replaced (cleared / reloaded) mid-export. The rows written
    /// so far belong to the old log; the rest are left out rather than silently
    /// appended from the new one.
    SourceChanged,
}

/// Copy at most `max_rows` rows (and normally at most `max_bytes`) of the
/// snapshot starting at `start`, under one short read lock.
///
/// `indices` is a snapshot of the rows to export, so a filter change mid-export
/// cannot swap in a different selection. A `None` return means the dataset was
/// replaced — the caller must stop, because those indices now address a
/// different log.
fn read_export_chunk(
    model: &RwLock<Model>,
    source_generation: u64,
    indices: &[u32],
    start: usize,
    max_rows: usize,
    max_bytes: usize,
) -> Option<Vec<String>> {
    let m = model.read_recover();
    if m.source_generation != source_generation {
        return None;
    }
    let mut chunk: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut i = start;
    while i < indices.len() && chunk.len() < max_rows {
        let line = m.entries.get(indices[i] as usize)?.raw();
        // Stop before exceeding the target, unless the chunk is still empty: an
        // oversized row has to be taken whole for the export to make progress.
        if !chunk.is_empty() && bytes + line.len() > max_bytes {
            break;
        }
        bytes += line.len();
        chunk.push(line.to_string());
        i += 1;
    }
    Some(chunk)
}

/// Write the snapshot `indices` to `dest`, streaming it in chunks.
///
/// Each chunk holds the model read lock only long enough to copy its own lines,
/// so the ingest thread keeps appending between chunks. Holding the lock for the
/// whole write would stall it and, with a device session running, drop incoming
/// lines. Extra memory is one chunk plus the index snapshot (4 bytes per row)
/// instead of a copy of the whole export.
fn write_filtered_rows(
    model: &RwLock<Model>,
    source_generation: u64,
    indices: &[u32],
    dest: &Path,
) -> std::io::Result<(usize, ExportEnd)> {
    // Stream into a sibling temp file and rename it over `dest` only after the
    // write finished: an I/O failure must not leave a truncated file where an
    // existing export used to be, and a crash must not expose a half-written
    // export under the user's chosen name. A *partial* export is different: it
    // is the documented result of a source change mid-export, so it is renamed
    // into place and reported to the user as incomplete.
    use std::io::Write;

    let mut writer = crate::atomic_output::AtomicOutput::create(dest)?;
    let mut written = 0usize;
    let mut end = ExportEnd::Complete;
    while written < indices.len() {
        let Some(chunk) = read_export_chunk(
            model,
            source_generation,
            indices,
            written,
            SAVE_CHUNK_ROWS,
            SAVE_CHUNK_BYTES,
        ) else {
            end = ExportEnd::SourceChanged;
            break;
        };
        if chunk.is_empty() {
            break;
        }
        for line in &chunk {
            writeln!(writer, "{line}")?;
        }
        written += chunk.len();
    }
    writer.commit()?;
    Ok((written, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LevelMask;
    fn view(budget: u64) -> (LogView, crate::io::LineSender) {
        let (tx, rx) = crate::io::file_line_channel();
        (LogView::new(FilterSpec::default(), budget, rx, || {}), tx)
    }
    fn wait(mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "view worker timed out"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn platform_switch_reinterprets_cached_and_incoming_rows_and_refilters() {
        let (view, tx) = view(1024 * 1024);
        tx.send((0, "host ERROR broken".into())).unwrap();
        wait(|| view.read_recover().entries.len() == 1);
        view.toggle_bookmark(0);
        view.set_filter(FilterSpec {
            allowed_levels: Some(LevelMask::E),
            ..Default::default()
        });
        wait(|| view.read_recover().filtered.is_empty());
        view.set_parser(crate::platform::test_parser());
        wait(|| view.read_recover().filtered == [0]);
        {
            let model = view.read_recover();
            assert_eq!(model.entries[0].field("host"), "host");
            assert_eq!(model.entries[0].line_no, 1);
            assert!(model.bookmarks.contains(&0));
        }
        tx.send((0, "next ERROR after switch".into())).unwrap();
        wait(|| view.read_recover().filtered.len() == 2);
        assert_eq!(view.read_recover().entries[1].message(), "after switch");
    }
    fn row(text: &str) -> LogEntry {
        crate::parser::parse_line(text.to_owned()).0
    }
    #[test]
    fn source_handover_discards_old_rows_and_retags_before_publication() {
        let (view, tx) = view(u64::MAX);
        let old = view.source_epoch().load(Ordering::Acquire);
        let retagged = AtomicU64::new(old);
        let new = view.replace_source(Some("next.log".into()), Some(LogFormat::Unknown), |epoch| {
            assert!(view.inner.model.try_read().is_err());
            retagged.store(epoch, Ordering::Release);
        });
        assert_eq!(retagged.load(Ordering::Acquire), new);
        tx.send((old, "discard".into())).unwrap();
        tx.send((new, "retain".into())).unwrap();
        wait(|| view.read_recover().filtered.len() == 1);
        let m = view.read_recover();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].raw(), "retain");
        assert_eq!(m.file_path.as_deref(), Some(Path::new("next.log")));
    }
    #[test]
    fn filter_and_bookmark_changes_recompute_without_caller_wakeups() {
        let (view, tx) = view(u64::MAX);
        tx.send((0, "keep".into())).unwrap();
        tx.send((0, "other".into())).unwrap();
        wait(|| view.read_recover().filtered.len() == 2);
        view.set_filter(FilterSpec {
            find: vec!["keep".into()],
            ..Default::default()
        });
        wait(|| view.read_recover().filtered == [0]);
        view.set_filter(FilterSpec {
            bookmarks_only: true,
            ..Default::default()
        });
        wait(|| view.read_recover().filtered.is_empty());
        view.toggle_bookmark(1);
        wait(|| view.read_recover().filtered == [1]);
        view.toggle_bookmark(1);
        wait(|| view.read_recover().filtered.is_empty());
    }
    #[test]
    fn export_rejects_filter_results_from_an_older_revision() {
        let (view, tx) = view(u64::MAX);
        tx.send((0, "keep".into())).unwrap();
        tx.send((0, "drop".into())).unwrap();
        view.set_filter(FilterSpec {
            find: vec!["keep".into()],
            ..Default::default()
        });
        wait(|| view.read_recover().filtered == [0]);

        // Simulate the interval after a new filter revision is published but
        // before its asynchronous recompute commits. Do not wake the worker,
        // so the old filtered result remains installed deterministically.
        {
            let _model = view.inner.model.write_recover();
            *view.inner.shared_filter.write_recover() = FilterSpec {
                find: vec!["drop".into()],
                ..Default::default()
            };
            view.inner.gen.fetch_add(1, Ordering::AcqRel);
        }

        assert!(matches!(
            view.export_snapshot(),
            Err(ExportSnapshotError::FilterPending)
        ));
        view.refilter();
        wait(|| view.read_recover().filtered == [1]);

        let snapshot = view.export_snapshot().unwrap().unwrap();
        let destination = tmp_txt("stale_filter_export");
        let (written, end) = snapshot.export(&destination).unwrap();
        let text = std::fs::read_to_string(&destination).unwrap();
        std::fs::remove_file(destination).unwrap();

        assert!(matches!(end, ExportEnd::Complete));
        assert_eq!(written, 1);
        assert_eq!(text, "drop\n");
    }

    #[test]
    fn preview_eviction_rebases_bookmarks_and_invalidates_export() {
        let (view, _tx) = view(u64::MAX);
        let budget = row("aaa").estimated_bytes() * 3;
        view.append_preview(0, vec![row("aaa"), row("bbb"), row("ccc")], budget);
        wait(|| view.read_recover().filtered.len() == 3);
        let snapshot = view.export_snapshot().unwrap().unwrap();
        view.toggle_bookmark(2);
        let update = view.append_preview(0, vec![row("ddd")], budget);
        assert!(update.accepted && update.evicted && update.appended);
        wait(|| view.read_recover().filtered.len() == 3);
        {
            let m = view.read_recover();
            assert_eq!(m.entries[0].raw(), "bbb");
            assert_eq!(m.bookmarks, HashSet::from([1]));
            assert!(m.estimated_bytes <= budget);
        }
        let destination = tmp_txt("view_evicted_snapshot");
        let (written, end) = snapshot.export(&destination).unwrap();
        assert_eq!(written, 0);
        assert!(matches!(end, ExportEnd::SourceChanged));
        std::fs::remove_file(destination).unwrap();
        assert!(!view.append_preview(9, vec![row("stale")], budget).accepted);
    }
    #[test]
    fn source_replacement_recovers_a_full_budget() {
        let budget = row("a").estimated_bytes();
        let (view, tx) = view(budget);
        tx.send((0, "a".into())).unwrap();
        wait(|| view.is_full());
        let epoch = view.replace_source(None, None, |_| {});
        assert!(!view.is_full());
        tx.send((0, "stale".into())).unwrap();
        tx.send((epoch, "b".into())).unwrap();
        wait(|| view.read_recover().filtered.len() == 1);
        assert_eq!(view.read_recover().entries[0].raw(), "b");
    }
    #[test]
    fn page_replacement_applies_bookmarks_and_current_filter_together() {
        let (view, _tx) = view(u64::MAX);
        view.set_filter(FilterSpec {
            bookmarks_only: true,
            ..Default::default()
        });
        view.replace_page(
            "paged.log".into(),
            vec![row("first"), row("second")],
            HashSet::from([1]),
        );
        wait(|| view.read_recover().filtered == [1]);
        view.set_bookmarks(HashSet::from([0]));
        wait(|| view.read_recover().filtered == [0]);
    }
    #[test]
    fn dropping_view_stops_workers_even_when_sender_survives() {
        let (view, tx) = view(u64::MAX);
        let model = Arc::downgrade(&view.inner.model);
        let epoch = view.source_epoch();
        drop(view);
        wait(|| model.upgrade().is_none());
        assert_eq!(epoch.load(Ordering::Acquire), 1);
        assert!(tx.send((0, "late".into())).is_err());
    }

    /// Append `n` rows tagged `tag`, so each row's text is exactly `<tag>-NNNNN`.
    fn append_rows(model: &mut Model, n: u32, tag: &str) {
        for i in 0..n {
            // Everything in one field, so `raw()` is exactly the row text.
            model.append(crate::model::LogEntry::from_fields(
                "",
                "",
                LevelMask::I,
                "",
                "",
                "",
                &format!("{tag}-{i:05}"),
            ));
        }
    }

    /// Build a model whose filtered list is every entry, with `n` predictable rows.
    fn model_with_rows(n: u32) -> RwLock<Model> {
        let mut model = Model::default();
        append_rows(&mut model, n, "row");
        model.filtered = (0..n).collect();
        RwLock::new(model)
    }

    /// The row indices and source generation an export would snapshot.
    fn snapshot(model: &RwLock<Model>) -> (u64, Vec<u32>) {
        let m = model.read_recover();
        (m.source_generation, m.filtered.clone())
    }

    fn tmp_txt(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lf_{tag}_{}.txt", std::process::id()))
    }

    #[test]
    fn write_filtered_rows_streams_every_row_in_order_across_chunks() {
        let model = model_with_rows(10_000);
        let (generation, indices) = snapshot(&model);
        let tmp = tmp_txt("save_rows");

        let (written, end) = write_filtered_rows(&model, generation, &indices, &tmp).unwrap();
        let text = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(matches!(end, ExportEnd::Complete));
        assert_eq!(written, 10_000);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            10_000,
            "every row must be written exactly once"
        );
        assert_eq!(lines[0], "row-00000");
        assert_eq!(lines[SAVE_CHUNK_ROWS - 1], "row-04095");
        assert_eq!(
            lines[SAVE_CHUNK_ROWS], "row-04096",
            "the chunk boundary must not drop, duplicate or reorder a row"
        );
        assert_eq!(lines[9_999], "row-09999");
    }

    #[test]
    fn write_filtered_rows_cleans_up_after_publish_failure() {
        let model = model_with_rows(3);
        let (generation, indices) = snapshot(&model);
        let directory = tmp_txt("save_publish_failure");
        std::fs::create_dir(&directory).unwrap();
        let destination = directory.join("destination");
        std::fs::create_dir(&destination).unwrap();
        let marker = destination.join("keep");
        std::fs::write(&marker, b"original").unwrap();

        assert!(write_filtered_rows(&model, generation, &indices, &destination).is_err());
        assert_eq!(std::fs::read(&marker).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_dir(destination).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn write_filtered_rows_uses_the_snapshot_indices_when_the_filter_changes() {
        // A filter change replaces `m.filtered` while the export runs. The export
        // must keep writing the rows it snapshotted, not whatever `filtered`
        // happens to say at the next chunk boundary.
        let model = model_with_rows(10);
        let (generation, indices) = snapshot(&model);
        model.write_recover().filtered = (0..10).rev().collect();

        let tmp = tmp_txt("save_filter_changed");
        let (written, end) = write_filtered_rows(&model, generation, &indices, &tmp).unwrap();
        let text = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(matches!(end, ExportEnd::Complete));
        assert_eq!(written, 10);
        assert_eq!(
            text.lines().next(),
            Some("row-00000"),
            "the snapshot order must win over the new filter"
        );
        assert_eq!(text.lines().last(), Some("row-00009"));
    }

    #[test]
    fn read_export_chunk_stops_after_the_dataset_is_replaced() {
        // A clear/reload between two chunks. A length check alone would happily
        // continue, because the replacement can have just as many rows — silently
        // mixing the new log into the old export.
        let model = model_with_rows(10);
        let (generation, indices) = snapshot(&model);
        assert!(read_export_chunk(&model, generation, &indices, 0, 2, SAVE_CHUNK_BYTES).is_some());

        {
            let mut m = model.write_recover();
            m.clear();
            append_rows(&mut m, 10, "other");
            m.filtered = (0..10).collect();
        }

        assert!(
            read_export_chunk(&model, generation, &indices, 2, 2, SAVE_CHUNK_BYTES).is_none(),
            "a replaced dataset must stop the export, not be appended to it"
        );
    }

    #[test]
    fn write_filtered_rows_reports_an_interrupted_export_and_writes_nothing_new() {
        let model = model_with_rows(10);
        let (generation, indices) = snapshot(&model);
        {
            let mut m = model.write_recover();
            m.clear();
            append_rows(&mut m, 10, "other");
            m.filtered = (0..10).collect();
        }

        let tmp = tmp_txt("save_interrupted");
        let (written, end) = write_filtered_rows(&model, generation, &indices, &tmp).unwrap();
        let text = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(matches!(end, ExportEnd::SourceChanged));
        assert_eq!(written, 0);
        assert!(
            text.is_empty(),
            "nothing from the new dataset may leak into the export: {text:?}"
        );
    }

    #[test]
    fn read_export_chunk_treats_the_byte_target_as_soft() {
        let mut model = Model::default();
        append_rows(&mut model, 1, "small");
        model.append(crate::model::LogEntry::from_fields(
            "",
            "",
            LevelMask::I,
            "",
            "",
            "",
            &"x".repeat(8000),
        ));
        append_rows(&mut model, 1, "tail");
        model.filtered = (0..3).collect();
        let model = RwLock::new(model);
        let (generation, indices) = snapshot(&model);

        // A following row that would exceed the target is left for the next chunk.
        let first = read_export_chunk(&model, generation, &indices, 0, 10, 100).unwrap();
        assert_eq!(first, vec!["small-00000".to_string()]);

        // A row larger than the whole target is still taken, or the export could
        // never advance past it.
        let second = read_export_chunk(&model, generation, &indices, 1, 10, 100).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].len(), 8000);
    }

    #[test]
    fn append_batch_keeps_only_new_epoch_lines_after_source_replacement() {
        let model = RwLock::new(Model::default());
        let mut hint = (1, LogFormat::ThreadTime);
        let source_epoch = AtomicU64::new(1);
        let format = Mutex::new(LogFormat::Unknown);
        let full = AtomicBool::new(false);
        // Context and parsed-format cache were acquired before the source switch.
        let context = BatchContext {
            parser: &RwLock::new(Parser::default()),
            source_epoch: &source_epoch,
            source_format_hint: &format,
            budget: u64::MAX,
            full: &full,
        };

        let mut batch = vec![(1u64, "a".to_string()), (1u64, "b".to_string())];
        assert!(append_batch(&model, &mut batch, &context, &mut hint));
        assert_eq!(model.read_recover().entries.len(), 2);

        // Hold the lock through replacement while the worker starts appending.
        // It must read the epoch after acquiring the lock, not before it.
        let mut guard = model.write_recover();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut batch = vec![(1, "stale".into()), (2, "fresh".into())];
                assert!(append_batch(&model, &mut batch, &context, &mut hint));
                assert!(batch.is_empty());
            });
            source_epoch.store(2, Ordering::Release);
            guard.clear();
            drop(guard);
            worker.join().unwrap();
        });
        let m = model.read_recover();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].raw(), "fresh");
        assert_eq!(hint, (2, LogFormat::Unknown));
    }

    #[test]
    fn append_batch_stops_at_the_memory_budget_and_reports_it() {
        let model = RwLock::new(Model::default());
        let mut hint = (1, LogFormat::ThreadTime);
        let source_epoch = AtomicU64::new(1);
        let format = Mutex::new(LogFormat::Unknown);
        let full = AtomicBool::new(false);

        // The check compares the log's current usage against the budget, so start
        // already over it.
        model.write_recover().estimated_bytes = 100;
        let budget = 1;
        let mut batch = vec![(1u64, "a".to_string())];
        assert!(!append_batch(
            &model,
            &mut batch,
            &BatchContext {
                parser: &RwLock::new(Parser::default()),
                source_epoch: &source_epoch,
                source_format_hint: &format,
                budget,
                full: &full,
            },
            &mut hint
        ));
        assert!(
            model.read_recover().entries.is_empty(),
            "nothing may be appended past the budget"
        );
        assert!(
            full.load(Ordering::Relaxed),
            "the caller must learn it stopped"
        );

        // Clearing frees the budget, so the next batch lands.
        model.write_recover().clear();
        full.store(false, Ordering::Relaxed);
        let mut batch = vec![(1u64, "b".to_string())];
        assert!(append_batch(
            &model,
            &mut batch,
            &BatchContext {
                parser: &RwLock::new(Parser::default()),
                source_epoch: &source_epoch,
                source_format_hint: &format,
                budget: u64::MAX,
                full: &full,
            },
            &mut hint
        ));
        assert_eq!(model.read_recover().entries.len(), 1);
    }

    #[test]
    fn memory_budget_is_enforced_within_a_batch_and_stays_full() {
        let model = RwLock::new(Model::default());
        let epoch = AtomicU64::new(1);
        let format = Mutex::new(LogFormat::Unknown);
        let full = AtomicBool::new(false);
        let context = BatchContext {
            parser: &RwLock::new(Parser::default()),
            source_epoch: &epoch,
            source_format_hint: &format,
            budget: 8192,
            full: &full,
        };
        let mut hint = (u64::MAX, LogFormat::Unknown);
        let mut batch = (0..512).map(|_| (1, "x".repeat(4096))).collect();
        assert!(append_batch(&model, &mut batch, &context, &mut hint));
        assert!(batch.is_empty(), "all excess rows must still be drained");
        assert!(full.load(Ordering::Relaxed));
        let m = model.read_recover();
        assert_eq!(m.entries.len(), 1);
        assert!(m.estimated_bytes <= context.budget);
        drop(m);
        let mut batch = vec![(1, "small row that would fit".into())];
        assert!(!append_batch(&model, &mut batch, &context, &mut hint));
        assert!(batch.is_empty());
    }

    #[test]
    fn memory_budget_reports_exact_fit_and_rejects_an_oversized_first_row() {
        for line_len in [1, 1024] {
            let model = RwLock::new(Model::default());
            let epoch = AtomicU64::new(1);
            let format = Mutex::new(LogFormat::Unknown);
            let full = AtomicBool::new(false);
            let context = BatchContext {
                parser: &RwLock::new(Parser::default()),
                source_epoch: &epoch,
                source_format_hint: &format,
                budget: crate::model::ENTRY_OVERHEAD + 1,
                full: &full,
            };
            let mut batch = vec![(1, "x".repeat(line_len))];
            let appended = append_batch(&model, &mut batch, &context, &mut (0, LogFormat::Unknown));
            assert_eq!(appended, line_len == 1);
            assert!(
                full.load(Ordering::Relaxed),
                "no extra batch needed to report full"
            );
            assert!(model.read_recover().estimated_bytes <= context.budget);
        }
    }

    #[test]
    fn saving_a_filtered_view_replaces_the_destination_without_leaving_a_temp_file() {
        let model = model_with_rows(3);
        let (generation, indices) = snapshot(&model);
        let dest = tmp_txt("save_atomic");
        std::fs::write(&dest, b"stale content\n").unwrap();

        let (written, end) = write_filtered_rows(&model, generation, &indices, &dest).unwrap();
        assert!(matches!(end, ExportEnd::Complete));
        assert_eq!(written, 3);
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "row-00000\nrow-00001\nrow-00002\n",
            "the destination must hold exactly the export"
        );

        // The sibling temp file the export streams into must be renamed away.
        let prefix = format!("{}.", dest.file_name().unwrap().to_string_lossy());
        let leftovers: Vec<String> = std::fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp export file left behind: {leftovers:?}"
        );
        std::fs::remove_file(dest).unwrap();
    }
}
