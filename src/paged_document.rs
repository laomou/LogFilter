//! A paged document owns index replacement, request cancellation and source-line identity.
//! Polling never performs disk I/O. Dropping the document cancels its workers.
use crate::filter::FilterSpec;
use crate::lock::MutexExt;
use crate::model::LogEntry;
use crate::paged_file::{self, Notify, Page, PageLoad, PagedIndex, PagedSource};
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub struct PagedDocument {
    source: PagedSource,
    request: Option<PageLoad>,
    page: u64,
    filter: Option<FilterSpec>,
    initialized: bool,
    goto: Option<u64>,
    bookmarks: HashSet<u64>,
    notify: Notify,
    budget: u64,
    retried: bool,
    failure_reported: bool,
}

/// A read-only observation; counts may grow while indexing is in progress.
pub struct Progress {
    pub page: u64,
    pub pages: u64,
    pub page_rows: u64,
    pub rows: u64,
    pub source_rows: u64,
    pub complete: bool,
    pub loading: bool,
    pub fraction: f32,
    #[cfg(test)]
    pub filtered: bool,
    #[cfg(test)]
    pub retried: bool,
}

pub enum Update {
    Page {
        page: Page,
        selected_line: Option<u64>,
    },
    Failed(io::Error),
    FilterReverted(String),
    Unusable(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Navigation {
    Loading(u64),
    NotIndexed,
    Filtered,
    OutOfRange { total: u64 },
}

pub struct ExportSnapshot {
    index: Arc<PagedIndex>,
    filter: FilterSpec,
    bookmarks: HashSet<u64>,
}

impl ExportSnapshot {
    pub fn export(&self, destination: &Path) -> io::Result<u64> {
        paged_file::export_with_bookmarks(&self.index, destination, &self.filter, &self.bookmarks)
    }
}

impl PagedDocument {
    #[cfg(test)]
    pub fn open(path: &Path, budget: u64, notify: Notify) -> io::Result<Self> {
        Self::open_with_parser(path, budget, notify, crate::platform::Parser::default())
    }
    pub fn open_with_parser(
        path: &Path,
        budget: u64,
        notify: Notify,
        parser: crate::platform::Parser,
    ) -> io::Result<Self> {
        let base = paged_file::build_index_with_parser(path, budget, notify.clone(), parser)?;
        Ok(Self {
            source: PagedSource {
                base,
                filtered: None,
            },
            request: None,
            page: 0,
            filter: None,
            initialized: false,
            goto: None,
            bookmarks: HashSet::new(),
            notify,
            budget,
            retried: false,
            failure_reported: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.source.base.path
    }

    pub fn progress(&self) -> Progress {
        let active = self.source.active();
        // Acquire completion before reading the final counts it publishes.
        let complete = active.complete.load(Ordering::Acquire);
        Progress {
            page: self.page,
            pages: active.pages(),
            page_rows: active.page_rows(),
            rows: active.total_rows.load(Ordering::Acquire),
            source_rows: self.source.base.total_rows.load(Ordering::Acquire),
            complete,
            loading: self.request.is_some(),
            fraction: if active.file_len == 0 {
                1.0
            } else {
                active.indexed_bytes.load(Ordering::Acquire) as f32 / active.file_len as f32
            },
            #[cfg(test)]
            filtered: self.filter.is_some(),
            #[cfg(test)]
            retried: self.retried,
        }
    }

    /// Replace the requested page, cancelling the old worker before starting another.
    pub fn request_page(&mut self, page: u64) -> io::Result<Navigation> {
        if !self.source.active().has_page(page) {
            return Ok(Navigation::NotIndexed);
        }
        self.request = None;
        self.goto = None;
        self.request = Some(paged_file::load_page(
            self.source.active().clone(),
            page,
            self.filter.clone(),
            self.notify.clone(),
        )?);
        self.page = page;
        Ok(Navigation::Loading(page))
    }

    /// Bookmark visibility is cache-local and never replaces a disk index.
    /// Returns false when only the cache needs refiltering. On spawn failure the
    /// base page is requested and the error is returned, without claiming a filter.
    pub fn set_filter(&mut self, mut spec: FilterSpec) -> io::Result<bool> {
        spec.bookmarks_only = false;
        let desired = (!spec.is_passthrough()).then_some(spec);
        if self.initialized && self.filter == desired {
            return Ok(false);
        }
        self.request = None;
        if let Some(old) = self.source.filtered.take() {
            old.cancel();
        }
        self.filter = None;
        self.goto = None;
        let mut failure = None;
        if let Some(spec) = desired {
            match paged_file::build_filter_index(
                &self.source.base,
                spec.clone(),
                self.notify.clone(),
            ) {
                Ok(index) => {
                    self.source.filtered = Some(index);
                    self.filter = Some(spec);
                }
                Err(error) => failure = Some(error),
            }
        }
        self.initialized = true;
        self.failure_reported = false;
        let result = self.request_page(0);
        if let Some(error) = failure {
            return Err(error);
        }
        result?;
        Ok(true)
    }

    pub fn goto_line(&mut self, line: u64, visible_filter: &FilterSpec) -> io::Result<Navigation> {
        if self.filter.is_some() || !visible_filter.is_passthrough() {
            return Ok(Navigation::Filtered);
        }
        let complete = self.source.base.complete.load(Ordering::Acquire);
        let total = self.source.base.total_rows.load(Ordering::Acquire);
        if line == 0 || (complete && line > total) {
            return Ok(Navigation::OutOfRange { total });
        }
        let Some(page) = self.source.base.page_for_source_row(line - 1) else {
            return Ok(Navigation::NotIndexed);
        };
        let result = self.request_page(page)?;
        self.goto = Some(line);
        Ok(result)
    }

    pub fn toggle_bookmark(&mut self, line: u64) {
        if !self.bookmarks.remove(&line) {
            self.bookmarks.insert(line);
        }
    }

    pub fn cached_bookmarks(&self, entries: &[LogEntry]) -> HashSet<u32> {
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.bookmarks.contains(&entry.line_no))
            .map(|(row, _)| row as u32)
            .collect()
    }

    pub fn is_export_ready(&self) -> bool {
        self.source.base.is_export_ready()
    }

    pub fn export_snapshot(&self, filter: FilterSpec) -> ExportSnapshot {
        ExportSnapshot {
            index: self.source.base.clone(),
            filter,
            bookmarks: self.bookmarks.clone(),
        }
    }

    /// Retry a changed file once; false asks the caller to switch loading mode.
    /// Construction is transactional: an open failure leaves this document intact.
    pub fn rebuild_after_change(&mut self, filter: FilterSpec) -> io::Result<bool> {
        if self.retried {
            return Ok(false);
        }
        let mut replacement = Self::open_with_parser(
            self.path(),
            self.budget,
            self.notify.clone(),
            self.source.base.parser.clone(),
        )?;
        replacement.retried = true;
        replacement.set_filter(filter)?;
        *self = replacement;
        Ok(true)
    }

    pub fn poll(&mut self) -> Option<Update> {
        // Recover a failed index before publishing a page produced by that index.
        let error = if self.source.active().complete.load(Ordering::Acquire) {
            self.source.active().error.lock_recover().clone()
        } else {
            None
        };
        if let Some(error) = error {
            let base_broken = self.source.base.complete.load(Ordering::Acquire)
                && self.source.base.error.lock_recover().is_some();
            if self.source.filtered.is_some() && !base_broken {
                self.request = None;
                self.source.filtered.take().unwrap().cancel();
                self.filter = None;
                self.initialized = false;
                self.goto = None;
                // Report the indexing failure; a later user request can retry a
                // page worker if this spawn also failed.
                let _ = self.request_page(0);
                return Some(Update::FilterReverted(error));
            }
            if !self.failure_reported {
                self.failure_reported = true;
                self.request = None;
                return Some(Update::Unusable(error));
            }
        }
        let result = match self.request.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Err(io::Error::other("page worker terminated"))
            }
        };
        self.request = None;
        Some(match result {
            Ok(page) => Update::Page {
                page,
                selected_line: self.goto.take(),
            },
            Err(error) => {
                self.goto = None;
                Update::Failed(error)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    #[test]
    fn platform_rules_drive_paged_columns_filter_and_export_from_one_snapshot() {
        let fixture = Fixture::new(b"alpha INFO normal\nbeta ERROR broken\n");
        let parser = crate::platform::test_parser();
        let mut document =
            PagedDocument::open_with_parser(&fixture.0, 6 * 1024 * 1024, Notify::default(), parser)
                .unwrap();
        document.set_filter(FilterSpec::default()).unwrap();
        let (loaded, _) = page(&mut document);
        assert_eq!(loaded.entries[1].field("host"), "beta");
        drop(loaded);
        let filter = FilterSpec {
            allowed_levels: Some(crate::model::LevelMask::E),
            ..Default::default()
        };
        document.set_filter(filter.clone()).unwrap();
        let (loaded, _) = page(&mut document);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].message(), "broken");
        drop(loaded);
        let snapshot = document.export_snapshot(filter);
        drop(document);
        let output = Fixture::new(b"old destination");
        assert_eq!(snapshot.export(&output.0).unwrap(), 1);
        assert_eq!(std::fs::read(&output.0).unwrap(), b"beta ERROR broken\n");
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(bytes: &[u8]) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lf_document_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, bytes).unwrap();
            Self(path)
        }
        fn open(&self) -> PagedDocument {
            PagedDocument::open(&self.0, 6 * 1024 * 1024, Notify::default()).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn wait(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "document worker timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn page(document: &mut PagedDocument) -> (Page, Option<u64>) {
        let mut result = None;
        wait(|| {
            if let Some(update) = document.poll() {
                match update {
                    Update::Page {
                        page,
                        selected_line,
                    } => result = Some((page, selected_line)),
                    Update::Failed(error) => panic!("{error}"),
                    Update::FilterReverted(error) | Update::Unusable(error) => panic!("{error}"),
                }
            }
            result.is_some()
        });
        result.unwrap()
    }
    fn find(text: &str) -> FilterSpec {
        FilterSpec {
            find: vec![text.into()],
            ..Default::default()
        }
    }

    #[test]
    fn latest_filter_and_page_request_win_without_a_gui() {
        let fixture = Fixture::new(b"keep one\nother\nkeep two\n");
        let mut document = fixture.open();
        document.set_filter(find("keep")).unwrap();
        document.set_filter(find("other")).unwrap();
        assert_eq!(page(&mut document).0.entries[0].raw(), "other");
        document.set_filter(FilterSpec::default()).unwrap();
        wait(|| document.progress().complete);
        document.goto_line(2, &FilterSpec::default()).unwrap();
        document.request_page(0).unwrap();
        let (page, selected) = page(&mut document);
        assert_eq!(page.entries.len(), 3);
        assert_eq!(selected, None, "replacement cancels the pending jump");
        assert!(
            document.poll().is_none(),
            "old requests must not publish later"
        );
    }

    #[test]
    fn bookmarks_are_source_identities_and_visibility_does_not_reload() {
        let fixture = Fixture::new(b"keep one\nother\nkeep two\n");
        let mut document = fixture.open();
        document.set_filter(FilterSpec::default()).unwrap();
        let initial = page(&mut document).0;
        document.toggle_bookmark(3);
        assert_eq!(
            document.cached_bookmarks(&initial.entries),
            HashSet::from([2])
        );
        drop(initial);
        let only_bookmarks = FilterSpec {
            bookmarks_only: true,
            ..Default::default()
        };
        assert!(!document.set_filter(only_bookmarks.clone()).unwrap());
        assert!(!document.progress().loading);
        let snapshot = document.export_snapshot(only_bookmarks);
        document.set_filter(find("keep")).unwrap();
        let filtered = page(&mut document).0;
        assert_eq!(
            document.cached_bookmarks(&filtered.entries),
            HashSet::from([1])
        );
        drop(filtered);
        document.toggle_bookmark(3);
        drop(document);
        let destination = Fixture::new(b"old");
        assert_eq!(snapshot.export(&destination.0).unwrap(), 1);
        assert_eq!(std::fs::read(&destination.0).unwrap(), b"keep two\n");
    }

    #[test]
    fn failed_filtered_index_reverts_then_the_same_filter_can_retry() {
        let fixture = Fixture::new(b"keep one\nother\nkeep two\n");
        let mut document = fixture.open();
        wait(|| document.progress().complete);
        document.set_filter(find("keep")).unwrap();
        wait(|| document.progress().complete);
        // Private fault seam: a completed worker that published an error.
        *document
            .source
            .filtered
            .as_ref()
            .unwrap()
            .error
            .lock_recover() = Some("injected scan failure".into());
        assert!(
            matches!(document.poll(), Some(Update::FilterReverted(error)) if error == "injected scan failure")
        );
        assert_eq!(page(&mut document).0.entries.len(), 3);
        assert_eq!(
            document.goto_line(1, &find("keep")).unwrap(),
            Navigation::Filtered
        );
        assert!(document.set_filter(find("keep")).unwrap());
        assert_eq!(page(&mut document).0.entries.len(), 2);
    }

    #[test]
    fn failed_base_index_is_reported_once_without_publishing_a_page() {
        let fixture = Fixture::new(b"one\ntwo\n");
        let mut document = fixture.open();
        document.set_filter(FilterSpec::default()).unwrap();
        wait(|| document.progress().complete);
        *document.source.base.error.lock_recover() = Some("injected base failure".into());
        assert!(
            matches!(document.poll(), Some(Update::Unusable(error)) if error == "injected base failure")
        );
        assert!(!document.progress().loading);
        assert!(document.poll().is_none());
    }

    #[test]
    fn paged_open_and_rebuild_reject_utf16_boms() {
        for bom in [&[0xff, 0xfe][..], &[0xfe, 0xff][..]] {
            let fixture = Fixture::new(bom);
            let error = PagedDocument::open(&fixture.0, 6 * 1024 * 1024, Notify::default())
                .err()
                .expect("UTF-16 BOM must not enter UTF-8 paging");
            assert!(error.to_string().contains("UTF-8"), "{error}");
        }

        let fixture = Fixture::new(b"one\ntwo\n");
        let mut document = fixture.open();
        std::fs::write(
            &fixture.0,
            [0xff, 0xfe, b'o', 0, b'n', 0, b'e', 0, b'\n', 0],
        )
        .unwrap();
        let error = document
            .rebuild_after_change(FilterSpec::default())
            .expect_err("automatic rebuild must reject a UTF-16 replacement");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    #[test]
    fn changed_file_gets_one_rebuild_and_clears_old_bookmarks() {
        let fixture = Fixture::new(b"one\ntwo\n");
        let mut document = fixture.open();
        document.set_filter(FilterSpec::default()).unwrap();
        page(&mut document);
        wait(|| document.progress().complete);
        document.toggle_bookmark(1);
        std::fs::write(&fixture.0, b"replacement\nsecond\nthird\n").unwrap();
        document.request_page(0).unwrap();
        let mut changed = false;
        wait(|| {
            if let Some(Update::Failed(error)) = document.poll() {
                changed = error
                    .get_ref()
                    .is_some_and(|error| error.is::<paged_file::FileChangedError>());
                assert!(changed, "unexpected page error: {error}");
            }
            changed
        });
        assert!(document
            .rebuild_after_change(FilterSpec::default())
            .unwrap());
        let rebuilt = page(&mut document).0;
        assert_eq!(rebuilt.entries.len(), 3);
        assert!(document.cached_bookmarks(&rebuilt.entries).is_empty());
        assert!(!document
            .rebuild_after_change(FilterSpec::default())
            .unwrap());
    }

    #[test]
    fn goto_returns_selected_source_line_and_rejects_invalid_or_filtered_requests() {
        let fixture = Fixture::new(b"one\ntwo\n");
        let mut document = fixture.open();
        wait(|| document.progress().complete);
        assert_eq!(
            document.goto_line(0, &FilterSpec::default()).unwrap(),
            Navigation::OutOfRange { total: 2 }
        );
        assert_eq!(
            document.goto_line(3, &FilterSpec::default()).unwrap(),
            Navigation::OutOfRange { total: 2 }
        );
        assert_eq!(
            document.goto_line(1, &find("one")).unwrap(),
            Navigation::Filtered
        );
        assert_eq!(
            document.goto_line(2, &FilterSpec::default()).unwrap(),
            Navigation::Loading(0)
        );
        assert_eq!(page(&mut document).1, Some(2));
    }
}
