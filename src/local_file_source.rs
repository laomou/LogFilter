//! Resident local-file loading and following.
//!
//! The worker owns the full lifecycle behind a small two-phase interface: it is
//! prepared before the view switches sources, then activated with the epoch
//! committed by [LogView::replace_source]. This keeps a failed thread spawn from
//! disturbing the document that is currently on screen.

use crate::io::{
    file_changed_since, read_appended_checked, send_decoded_lines, send_utf8_lines,
    PermanentTailReadError, Tail,
};
use crate::lock::MutexExt;
use crate::model::EncodingChoice;
use crate::transport::LogLine;
use crossbeam_channel::Sender;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Callback used to wake the UI after a background load or tail update.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// Inputs for preparing a resident local-file source.
pub struct LocalFileRequest {
    pub file: File,
    pub path: PathBuf,
    pub encoding: EncodingChoice,
    pub hold_partial_tail: bool,
    pub lines: Sender<LogLine>,
    pub source_epoch: Arc<AtomicU64>,
    pub reload_request: Arc<Mutex<Option<(PathBuf, u64)>>>,
    pub detected_encoding: Arc<Mutex<Option<String>>>,
    pub load_error: Arc<Mutex<Option<String>>>,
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
    _private: (),
}

impl LocalFileSource {
    /// Spawn a worker blocked until [PreparedLocalFileSource::activate] is
    /// called. Thread creation is the only fallible step, so callers can commit
    /// the new source without rolling back view state on failure.
    pub fn prepare(request: LocalFileRequest) -> io::Result<PreparedLocalFileSource> {
        let LocalFileRequest {
            file,
            path,
            encoding,
            hold_partial_tail,
            lines,
            source_epoch,
            reload_request,
            detected_encoding,
            load_error,
            notify,
        } = request;
        let follow_path = path.clone();
        let src = path.display().to_string();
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
                    // A mid-stream read error truncated the load; record it so
                    // the UI surfaces "partially loaded" rather than silence.
                    let mut slot = load_error.lock_recover();
                    if source_epoch.load(Ordering::Acquire) == epoch {
                        *slot = Some(format!("{src}: {error}"));
                        notify();
                    }
                    return;
                }
            };
            // Publish the encoding actually used (resolves "Local" to the
            // sniffed codepage) so the status bar can show it.
            if !publish_detected_encoding(
                &detected_encoding,
                &source_epoch,
                epoch,
                tail.encoding_name(),
            ) {
                return;
            }
            notify();
            follow_file(
                &follow_path,
                tail,
                &lines,
                epoch,
                &source_epoch,
                &reload_request,
                &load_error,
                &notify,
            );
        })?;
        Ok(PreparedLocalFileSource {
            source: LocalFileSource { _private: () },
            start_tx,
        })
    }
}

/// Poll a followed file every 500 ms and stream appended lines through lines,
/// keeping the current epoch. Runs on the file-load thread after the initial
/// read. Exits when the epoch changes (a new file/adb load superseded this one)
/// or the receiver is gone. On rotation/truncation (or growth under a
/// reload-only encoding like UTF-16) it records a reload request and exits;
/// the UI thread performs the actual reload. On a permanent read failure it
/// records the error and stops, so the UI can report it instead of silently
/// retrying a read that can never succeed.
#[allow(clippy::too_many_arguments)]
fn follow_file(
    path: &Path,
    tail: Tail,
    lines: &Sender<LogLine>,
    epoch: u64,
    source_epoch: &Arc<AtomicU64>,
    reload_request: &Arc<Mutex<Option<(PathBuf, u64)>>>,
    load_error: &Arc<Mutex<Option<String>>>,
    notify: &Notify,
) {
    const POLL: Duration = Duration::from_millis(500);
    // The epoch is carried so the UI can discard the request if a newer load
    // (open or clear) superseded this follower before it got to the slot.
    let request_reload = || {
        *reload_request.lock_recover() = Some((path.to_path_buf(), epoch));
        notify();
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
                        *load_error.lock_recover() = Some(format!("{}: {error}", path.display()));
                        notify();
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

/// Publish the detected encoding only if this load still owns the source.
fn publish_detected_encoding(
    detected: &Mutex<Option<String>>,
    source_epoch: &AtomicU64,
    epoch: u64,
    encoding: &str,
) -> bool {
    let mut slot = detected.lock_recover();
    if source_epoch.load(Ordering::Acquire) != epoch {
        return false;
    }
    *slot = Some(encoding.to_string());
    true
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
    use std::sync::atomic::AtomicU64;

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
        // kind looks permanent. Classification is by origin, not by
        // ErrorKind: a failure we did not construct may well be recoverable by
        // reloading the file, so stopping would be wrong.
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

    #[test]
    fn superseded_load_cannot_publish_detected_encoding() {
        let detected = Mutex::new(Some("UTF-8 (paged)".into()));
        let epoch = AtomicU64::new(2);
        assert!(!publish_detected_encoding(&detected, &epoch, 1, "GBK"));
        assert_eq!(detected.lock_recover().as_deref(), Some("UTF-8 (paged)"));
        assert!(publish_detected_encoding(&detected, &epoch, 2, "UTF-16LE"));
        assert_eq!(detected.lock_recover().as_deref(), Some("UTF-16LE"));
    }
}
