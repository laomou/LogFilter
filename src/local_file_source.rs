//! Resident local-file loading and following.
//!
//! The worker owns the full lifecycle behind a small two-phase interface: it is
//! prepared before the view switches sources, then activated with the epoch
//! committed by `LogView::replace_source`. This keeps a failed thread spawn from
//! disturbing the document that is currently on screen.

use crate::io::{
    file_changed_since, read_appended_checked, send_decoded_lines, send_utf8_lines,
    PermanentTailReadError, Tail,
};
use crate::model::EncodingChoice;
use crate::transport::LogLine;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

/// Callback used to wake the UI after a background load or tail update.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// A typed update from a resident local-file worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalFileEvent {
    /// The initial read completed and resolved the encoding actually used.
    EncodingDetected { epoch: u64, encoding: String },
    /// The followed file changed in a way that requires a full reload.
    ReloadRequested { epoch: u64, path: PathBuf },
    /// The initial read or follower stopped because the file could not be read.
    LoadFailed { epoch: u64, message: String },
}

impl LocalFileEvent {
    fn epoch(&self) -> u64 {
        match self {
            Self::EncodingDetected { epoch, .. }
            | Self::ReloadRequested { epoch, .. }
            | Self::LoadFailed { epoch, .. } => *epoch,
        }
    }
}

/// Inputs for preparing a resident local-file source.
pub struct LocalFileRequest {
    pub file: File,
    pub path: PathBuf,
    pub encoding: EncodingChoice,
    pub hold_partial_tail: bool,
    pub lines: Sender<LogLine>,
    pub source_epoch: Arc<AtomicU64>,
    pub notify: Notify,
}

/// A prepared worker that has not started reading yet.
pub struct PreparedLocalFileSource {
    source: LocalFileSource,
    start_tx: mpsc::SyncSender<u64>,
}

impl PreparedLocalFileSource {
    /// Start the worker with the epoch committed by the new document.
    pub fn activate(self, epoch: u64) -> LocalFileSource {
        self.start_tx
            .send(epoch)
            .expect("newly spawned file loader is waiting for its source epoch");
        self.source
    }
}

/// Handle for an activated local-file source.
pub struct LocalFileSource {
    events: Receiver<LocalFileEvent>,
    source_epoch: Arc<AtomicU64>,
}

impl LocalFileSource {
    /// Spawn a worker blocked until `PreparedLocalFileSource::activate` is called.
    /// Thread creation is the only fallible step, so callers can commit the new
    /// source without rolling back view state on failure.
    pub fn prepare(request: LocalFileRequest) -> io::Result<PreparedLocalFileSource> {
        let LocalFileRequest {
            file,
            path,
            encoding,
            hold_partial_tail,
            lines,
            source_epoch,
            notify,
        } = request;
        let follow_path = path.clone();
        let src = path.display().to_string();
        let source_epoch_for_handle = source_epoch.clone();
        let (event_tx, event_rx) = bounded(4);
        let (start_tx, start_rx) = mpsc::sync_channel(1);
        spawn_file_loader(move || {
            let epoch = match start_rx.recv() {
                Ok(epoch) => epoch,
                Err(_) => return,
            };
            let res = match encoding {
                EncodingChoice::Utf8 => send_utf8_lines(
                    file,
                    lines.clone(),
                    epoch,
                    source_epoch.clone(),
                    hold_partial_tail,
                ),
                EncodingChoice::Local => send_decoded_lines(
                    file,
                    lines.clone(),
                    epoch,
                    source_epoch.clone(),
                    encoding,
                    hold_partial_tail,
                ),
            };
            let tail = match res {
                Ok(tail) => tail,
                Err(error) => {
                    // A mid-stream read error truncated the load; report it so the
                    // UI surfaces partially loaded rather than silence.
                    let event = LocalFileEvent::LoadFailed {
                        epoch,
                        message: format!("{src}: {error}"),
                    };
                    if send_event(&event_tx, &source_epoch, event) {
                        notify();
                    }
                    return;
                }
            };
            // Publish the encoding actually used (resolves Local to the sniffed
            // codepage) so the status bar can show it.
            let event = LocalFileEvent::EncodingDetected {
                epoch,
                encoding: tail.encoding_name().to_string(),
            };
            if !send_event(&event_tx, &source_epoch, event) {
                return;
            }
            notify();
            follow_file(
                &follow_path,
                tail,
                &lines,
                epoch,
                &source_epoch,
                &event_tx,
                &notify,
            );
        })?;
        Ok(PreparedLocalFileSource {
            source: LocalFileSource {
                events: event_rx,
                source_epoch: source_epoch_for_handle,
            },
            start_tx,
        })
    }

    /// Drain queued worker events, discarding any superseded by a source change.
    pub fn poll(&self) -> Vec<LocalFileEvent> {
        let current_epoch = self.source_epoch.load(Ordering::Acquire);
        self.events
            .try_iter()
            .filter(|event| event.epoch() == current_epoch)
            .collect()
    }
}

/// Send an event only while its worker still owns the current source epoch.
fn send_event(
    events: &Sender<LocalFileEvent>,
    source_epoch: &AtomicU64,
    event: LocalFileEvent,
) -> bool {
    if source_epoch.load(Ordering::Acquire) != event.epoch() {
        return false;
    }
    events.send(event).is_ok()
}

/// Poll a followed file every 500 ms and stream appended lines through lines,
/// keeping the current epoch. Runs on the file-load thread after the initial
/// read. Exits when the epoch changes (a new file/adb load superseded this one)
/// or the receiver is gone. On rotation/truncation (or growth under a
/// reload-only encoding like UTF-16) it emits a reload request and exits; the
/// UI thread performs the actual reload. On a permanent read failure it emits
/// the error and stops, so the UI can report it instead of silently retrying a
/// read that can never succeed.
#[allow(clippy::too_many_arguments)]
fn follow_file(
    path: &Path,
    tail: Tail,
    lines: &Sender<LogLine>,
    epoch: u64,
    source_epoch: &Arc<AtomicU64>,
    events: &Sender<LocalFileEvent>,
    notify: &Notify,
) {
    const POLL: Duration = Duration::from_millis(500);
    let request_reload = || {
        let event = LocalFileEvent::ReloadRequested {
            epoch,
            path: path.to_path_buf(),
        };
        if send_event(events, source_epoch, event) {
            notify();
        }
    };
    match tail {
        Tail::Append {
            mut offset,
            enc,
            identity,
        } => {
            // Appended::more means the file still holds data this poll
            // deliberately did not read (reads are chunked). Drain that backlog
            // without waiting for the next tick: the memory per read stays
            // bounded while the tail still catches up at disk speed.
            //
            // The bytes just before offset, re-captured after every advance:
            // they prove the consumed prefix is still the same file content, so a
            // copytruncate rewrite (same inode, possibly the same length) is
            // detected instead of being spliced onto the old offset.
            let mut anchor = crate::io::tail_anchor(path, offset);
            // Carries the fragment-terminator state between reads: after a read
            // emits an over-long line's fragment, the next read must drop one
            // leading newline if the stream happens to start exactly there.
            let mut fragment_pending_newline = false;
            let mut wait = POLL;
            loop {
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
                wait = POLL;
                if source_epoch.load(Ordering::Acquire) != epoch {
                    return; // superseded by a newer load
                }
                let skip = fragment_pending_newline;
                match read_appended_checked(
                    path,
                    offset,
                    enc,
                    lines,
                    epoch,
                    Some(identity),
                    &anchor,
                    skip,
                ) {
                    Ok(appended) if appended.truncated => {
                        request_reload();
                        return;
                    }
                    Ok(appended) => {
                        fragment_pending_newline = appended.fragment_pending_newline;
                        if appended.offset != offset {
                            offset = appended.offset;
                            anchor = crate::io::tail_anchor(path, offset);
                            notify();
                        }
                        if appended.more {
                            wait = Duration::ZERO;
                        }
                    }
                    // A permanent failure — the buffer for the next chunk could
                    // not be allocated, or the range is unaddressable — cannot
                    // resolve by waiting: the file only grows, so retrying every
                    // 500 ms would spin forever without showing anything. Report
                    // it and stop following.
                    Err(error) if permanent_read_error(&error) => {
                        let event = LocalFileEvent::LoadFailed {
                            epoch,
                            message: format!("{}: {error}", path.display()),
                        };
                        if send_event(events, source_epoch, event) {
                            notify();
                        }
                        return;
                    }
                    // Transient read error (e.g. file briefly missing during
                    // rotation): keep polling rather than giving up.
                    Err(_) => {}
                }
            }
        }
        Tail::ReloadOnChange {
            loaded_len,
            modified,
            identity,
            ..
        } => loop {
            thread::sleep(POLL);
            if source_epoch.load(Ordering::Acquire) != epoch {
                return;
            }
            if let Ok(true) = file_changed_since(path, loaded_len, modified, identity) {
                request_reload();
                return;
            }
        },
    }
}

/// Whether a tail read failure is one we deliberately marked as permanent.
///
/// Classification is by origin, not by std::io::ErrorKind. The kind is a
/// coarse vocabulary shared with the OS, so a read/seek failure that happens
/// to report InvalidData (or even OutOfMemory) would otherwise stop the
/// follower even though reloading the file can recover it. Only errors built
/// with io::permanent_io_error stop the follower; every other failure keeps
/// polling, exactly as a transient rotation gap does.
fn permanent_read_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<PermanentTailReadError>())
}

#[cfg(test)]
thread_local! {
    static FAIL_FILE_LOAD_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct FailFileLoadSpawnGuard;

#[cfg(test)]
impl FailFileLoadSpawnGuard {
    pub(crate) fn new() -> Self {
        FAIL_FILE_LOAD_SPAWN.with(|fail| fail.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for FailFileLoadSpawnGuard {
    fn drop(&mut self) {
        FAIL_FILE_LOAD_SPAWN.with(|fail| fail.set(false));
    }
}

fn spawn_file_loader<F>(f: F) -> io::Result<thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    #[cfg(test)]
    if FAIL_FILE_LOAD_SPAWN.with(|fail| fail.get()) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "forced file-load thread spawn failure",
        ));
    }
    thread::Builder::new().name("file-load".into()).spawn(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::fs;
    use std::io::Write;

    struct Cleanup {
        path: PathBuf,
        source_epoch: Arc<AtomicU64>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            self.source_epoch.fetch_add(1, Ordering::Release);
            let _ = fs::remove_file(&self.path);
        }
    }

    struct PreparedTestSource {
        prepared: PreparedLocalFileSource,
        lines: Receiver<LogLine>,
        cleanup: Cleanup,
    }

    impl PreparedTestSource {
        fn activate(self) -> TestSource {
            TestSource {
                source: self.prepared.activate(1),
                lines: self.lines,
                cleanup: self.cleanup,
            }
        }
    }

    struct TestSource {
        source: LocalFileSource,
        lines: Receiver<LogLine>,
        cleanup: Cleanup,
    }

    fn temp_path(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "lf_source_{label}_{}_{}.log",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn request(path: &Path, source_epoch: Arc<AtomicU64>) -> (LocalFileRequest, Receiver<LogLine>) {
        let (lines_tx, lines_rx) = unbounded();
        let request = LocalFileRequest {
            file: File::open(path).unwrap(),
            path: path.to_path_buf(),
            encoding: EncodingChoice::Utf8,
            hold_partial_tail: false,
            lines: lines_tx,
            source_epoch,
            notify: Arc::new(|| {}),
        };
        (request, lines_rx)
    }

    fn prepare_file(label: &str, contents: &str) -> PreparedTestSource {
        let path = temp_path(label);
        fs::write(&path, contents).unwrap();
        let source_epoch = Arc::new(AtomicU64::new(1));
        let (request, lines) = request(&path, source_epoch.clone());
        let prepared = LocalFileSource::prepare(request).unwrap();
        PreparedTestSource {
            prepared,
            lines,
            cleanup: Cleanup { path, source_epoch },
        }
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for local-file source"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_event(
        source: &LocalFileSource,
        predicate: impl Fn(&LocalFileEvent) -> bool,
    ) -> LocalFileEvent {
        let mut selected = None;
        wait_until(|| {
            for event in source.poll() {
                if predicate(&event) {
                    selected = Some(event);
                    return true;
                }
            }
            false
        });
        selected.expect("event wait returned without its event")
    }

    fn wait_for_line(lines: &Receiver<LogLine>) -> LogLine {
        let mut selected = None;
        wait_until(|| match lines.try_recv() {
            Ok(line) => {
                selected = Some(line);
                true
            }
            Err(_) => false,
        });
        selected.expect("line wait returned without its line")
    }

    #[test]
    fn prepare_does_no_work_until_activate() {
        let prepared = prepare_file("inactive", "one\n");
        thread::sleep(Duration::from_millis(50));
        assert!(prepared.lines.try_recv().is_err());
        assert!(prepared.prepared.source.poll().is_empty());

        let source = prepared.activate();
        let event = wait_for_event(&source.source, |event| {
            matches!(event, LocalFileEvent::EncodingDetected { epoch: 1, .. })
        });
        assert!(matches!(event, LocalFileEvent::EncodingDetected { .. }));
        assert_eq!(wait_for_line(&source.lines), (1, "one".to_string()));
    }

    #[test]
    fn initial_load_emits_lines_and_detected_encoding() {
        let source = prepare_file("initial", "one\ntwo\n").activate();
        let event = wait_for_event(
            &source.source,
            |event| matches!(event, LocalFileEvent::EncodingDetected { encoding, .. } if encoding == "UTF-8"),
        );
        assert_eq!(
            event,
            LocalFileEvent::EncodingDetected {
                epoch: 1,
                encoding: "UTF-8".to_string()
            }
        );
        assert_eq!(wait_for_line(&source.lines), (1, "one".to_string()));
        assert_eq!(wait_for_line(&source.lines), (1, "two".to_string()));
    }

    #[test]
    fn follows_appended_lines() {
        let source = prepare_file("append", "one\n").activate();
        wait_for_event(&source.source, |event| {
            matches!(event, LocalFileEvent::EncodingDetected { .. })
        });
        assert_eq!(wait_for_line(&source.lines), (1, "one".to_string()));

        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&source.cleanup.path)
            .unwrap();
        file.write_all(b"two\n").unwrap();
        assert_eq!(wait_for_line(&source.lines), (1, "two".to_string()));
    }

    #[test]
    fn truncation_requests_reload_for_the_active_epoch() {
        let source = prepare_file("truncate", "one\ntwo\n").activate();
        wait_for_event(&source.source, |event| {
            matches!(event, LocalFileEvent::EncodingDetected { .. })
        });
        fs::write(&source.cleanup.path, "new\n").unwrap();
        let event = wait_for_event(&source.source, |event| {
            matches!(event, LocalFileEvent::ReloadRequested { .. })
        });
        assert_eq!(
            event,
            LocalFileEvent::ReloadRequested {
                epoch: 1,
                path: source.cleanup.path.clone()
            }
        );
    }

    #[test]
    fn queued_events_from_a_superseded_epoch_are_filtered() {
        let (event_tx, event_rx) = bounded(4);
        let source_epoch = Arc::new(AtomicU64::new(2));
        let source = LocalFileSource {
            events: event_rx,
            source_epoch,
        };
        event_tx
            .send(LocalFileEvent::EncodingDetected {
                epoch: 1,
                encoding: "GBK".to_string(),
            })
            .unwrap();
        event_tx
            .send(LocalFileEvent::LoadFailed {
                epoch: 1,
                message: "stale".to_string(),
            })
            .unwrap();
        event_tx
            .send(LocalFileEvent::EncodingDetected {
                epoch: 2,
                encoding: "UTF-8".to_string(),
            })
            .unwrap();
        assert_eq!(
            source.poll(),
            vec![LocalFileEvent::EncodingDetected {
                epoch: 2,
                encoding: "UTF-8".to_string()
            }]
        );
    }

    #[test]
    fn superseded_worker_events_are_not_queued() {
        let (event_tx, event_rx) = bounded(4);
        let source_epoch = AtomicU64::new(2);
        assert!(!send_event(
            &event_tx,
            &source_epoch,
            LocalFileEvent::LoadFailed {
                epoch: 1,
                message: "stale".to_string()
            }
        ));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn prepare_reports_thread_spawn_failure() {
        let path = temp_path("spawn_failure");
        fs::write(&path, "one\n").unwrap();
        let (request, _lines) = request(&path, Arc::new(AtomicU64::new(1)));
        let error = {
            let _fail = FailFileLoadSpawnGuard::new();
            LocalFileSource::prepare(request)
                .err()
                .expect("forced loader spawn failure must be reported")
        };
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(error
            .to_string()
            .contains("forced file-load thread spawn failure"));
        fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn initial_read_failure_emits_load_failed() {
        let path = std::env::temp_dir();
        let source_epoch = Arc::new(AtomicU64::new(1));
        let (request, _lines) = request(&path, source_epoch.clone());
        let source = LocalFileSource::prepare(request).unwrap().activate(1);
        let event = wait_for_event(&source, |event| {
            matches!(event, LocalFileEvent::LoadFailed { epoch: 1, .. })
        });
        match event {
            LocalFileEvent::LoadFailed { epoch, message } => {
                assert_eq!(epoch, 1);
                assert!(message.contains("Is a directory"));
            }
            other => panic!("expected LoadFailed, got {other:?}"),
        }
        source_epoch.fetch_add(1, Ordering::Release);
    }

    #[test]
    fn an_allocation_failure_stops_the_follower_instead_of_looping() {
        // Chain both halves of the guarantee: the tail read really does report a
        // refused buffer reservation, and that error is classified permanent — so
        // the follower returns instead of retrying a range that only grows.
        let err = crate::io::reserve_buffer(usize::MAX).unwrap_err();
        assert!(
            permanent_read_error(&err),
            "a failed reservation must stop the follower, not loop on it"
        );
    }

    #[test]
    fn permanent_read_errors_stop_the_follower_instead_of_retrying_forever() {
        use std::io::{Error, ErrorKind};

        // Our own marker: the tail buffer could not be allocated. Reported and
        // stopped rather than retried in silence.
        assert!(permanent_read_error(&crate::io::permanent_io_error(
            "no memory"
        )));

        // Anything the OS reports must keep the follower polling, even when the
        // kind looks permanent. Classification is by origin, not by ErrorKind:
        // a failure we did not construct may well be recoverable by reloading the
        // file, so stopping would be wrong.
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::OutOfMemory,
            ErrorKind::Interrupted,
        ] {
            assert!(
                !permanent_read_error(&Error::from(kind)),
                "{kind:?} did not come from our permanent-error marker"
            );
        }
    }
}
