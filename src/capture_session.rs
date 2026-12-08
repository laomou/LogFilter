//! Capture lifecycle: start transaction, preview, process reaping and durable finalization.
//! A failed start preserves the old view. Stop is nonblocking; close_state reports
//! when recordings and terminal transport diagnostics are final. Clear only advances
//! the preview.
use crate::filter::FilterSpec;
use crate::lock::MutexExt;
use crate::log_view::LogView;
use crate::model::LogFormat;
use crate::recording::{self, Notify, PreviewBatch, Recording};
use crate::transport::{self, TransportConfig};
use crossbeam_channel::Receiver;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub struct CaptureSession {
    state: State,
    notify: Notify,
    budget: Arc<recording::DiskBudget>,
    parser: crate::platform::Parser,
}
// Only test fixture access exposes this representation. Production callers see
// operations and snapshots, never independently writable lifecycle flags.
#[derive(Default)]
pub(crate) struct State {
    pub session: Option<transport::Session>,
    pub finalizing_sessions: Vec<transport::Session>,
    pub recording: Option<Arc<Recording>>,
    pub last_recording: Option<Arc<Recording>>,
    pub previous_recordings: Vec<Arc<Recording>>,
    pub retired_recording_paths: HashSet<PathBuf>,
    pub recording_error_reported: bool,
    pub session_stderr_notified: String,
    pub preview_rx: Option<Receiver<PreviewBatch>>,
    pub preview_offset: u64,
    pub preview_omitted: u64,
    pub exit_recording_error: Option<String>,
    pub exit_read_error: Option<String>,
    pub recording_directory: Option<recording::RecordingDirectory>,
}
impl State {
    fn queue_stopped_session(&mut self, mut session: transport::Session) {
        session.stop();
        self.finalizing_sessions.push(session);
    }
    fn remember_read_error(&mut self, error: &str) {
        if self.exit_read_error.is_none() {
            self.exit_read_error = Some(error.to_owned());
        }
    }
}
pub struct StartOptions<'a> {
    pub transport: TransportConfig,
    pub device: Option<&'a str>,
    pub command: &'a str,
    pub directory: Option<PathBuf>,
    pub min_free_bytes: u64,
}
pub enum StartError {
    Recording(std::io::Error),
    Device(anyhow::Error),
}
pub enum Event {
    RecordingFailed(String),
    PreviewFailed(String),
    ReadFailed(String),
    Notice(String),
    RecordingDrainTimedOut(String),
    Ended(String),
}
pub struct Update {
    pub appended: bool,
    pub evicted: bool,
    pub needs_poll: bool,
    pub events: Vec<Event>,
}
pub struct Status<'a> {
    pub running: bool,
    pub active: bool,
    pub paused: bool,
    pub path: Option<&'a Path>,
    pub directory: Option<&'a Path>,
    pub omitted: u64,
}
pub struct CloseState {
    pub finished: bool,
    pub error: Option<String>,
}
pub struct ExportSnapshot {
    parser: crate::platform::Parser,
    path: PathBuf,
    length: u64,
    filter: FilterSpec,
}
impl ExportSnapshot {
    pub fn export(&self, destination: &Path) -> std::io::Result<u64> {
        recording::export_with_parser(
            &self.path,
            self.length,
            destination,
            &self.filter,
            &self.parser,
        )
    }
}
impl CaptureSession {
    pub fn new(notify: Notify, budget: Arc<recording::DiskBudget>) -> Self {
        Self {
            state: State::default(),
            parser: crate::platform::Parser::default(),
            notify,
            budget,
        }
    }
    /// Restart capture transactionally; failed initialization leaves the view intact.
    pub fn start(&mut self, options: StartOptions<'_>, view: &LogView) -> Result<(), StartError> {
        let parser = view.parser();
        self.start_with_preview(options, view, |state, start, notify| {
            recording::prepare_preview_with_parser(state, start, notify, parser)
        })
    }
    // Internal fault-injection seam shared with GUI integration tests.
    pub(crate) fn start_with_preview(
        &mut self,
        options: StartOptions<'_>,
        view: &LogView,
        prepare: impl FnOnce(Arc<Recording>, u64, Notify) -> std::io::Result<recording::PreparedPreview>,
    ) -> Result<(), StartError> {
        self.stop();
        self.state.exit_recording_error = None;
        self.state.exit_read_error = None;
        self.budget
            .min_free
            .store(options.min_free_bytes, Ordering::Relaxed);
        if self.state.recording_directory.is_none() {
            let parent = options.directory.ok_or_else(|| {
                StartError::Recording(std::io::Error::other("logs directory is unavailable"))
            })?;
            self.state.recording_directory = Some(
                recording::RecordingDirectory::create(&parent).map_err(StartError::Recording)?,
            );
        }
        let writer = recording::Writer::create_with_budget(
            self.state.recording_directory.as_ref().unwrap().path(),
            self.budget.clone(),
        )
        .map_err(StartError::Recording)?;
        let recorded = writer.state.clone();
        let session = match transport::Session::start_recording(
            options.transport,
            None,
            options.device,
            options.command,
            writer,
        ) {
            Ok(session) => session,
            Err(error) => {
                // No capture started; keep the previous last recording and remove
                // the unused fragment (best effort if a failed worker still owns it).
                let _ = std::fs::remove_file(&recorded.path);
                return Err(StartError::Device(error));
            }
        };
        let prepared = match prepare(recorded.clone(), 0, self.notify.clone()) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.state.queue_stopped_session(session);
                // Bytes may already exist: retain them and wait for final sync on close.
                self.state.previous_recordings.push(recorded);
                return Err(StartError::Recording(error));
            }
        };
        // All fallible initialization precedes the source handover.
        self.retire(view);
        let epoch =
            view.replace_source(None, Some(detect_format_from_cmd(options.command)), |_| {});
        self.state.preview_rx = Some(prepared.activate(epoch, view.source_epoch()));
        self.parser = view.parser();
        self.state.session = Some(session);
        self.state.last_recording = Some(recorded.clone());
        self.state.recording = Some(recorded);
        self.state.recording_error_reported = false;
        self.state.session_stderr_notified.clear();
        self.state.preview_offset = 0;
        self.state.preview_omitted = 0;
        Ok(())
    }
    pub fn stop(&mut self) -> bool {
        if let Some(session) = self.state.session.take() {
            self.state.queue_stopped_session(session);
            true
        } else {
            false
        }
    }
    pub fn toggle_pause(&mut self) -> Option<bool> {
        if let Some(recorded) = &self.state.recording {
            // Once disk recording has finished, pause only controls the remaining
            // preview. Allow a paused preview to resume, but do not re-pause it.
            if recorded.finished.load(Ordering::Acquire) && !recorded.paused.load(Ordering::Acquire)
            {
                return None;
            }
            let paused = !recorded.paused.load(Ordering::Relaxed);
            recorded.paused.store(paused, Ordering::Relaxed);
            Some(paused)
        } else {
            self.state.session.as_ref().map(|session| {
                let paused = !session.is_paused();
                session.set_paused(paused);
                paused
            })
        }
    }
    pub fn clear(&mut self, view: &LogView) -> std::io::Result<()> {
        let epoch = view.replace_source(None, None, |epoch| {
            if let Some(session) = &self.state.session {
                session.set_epoch(epoch);
            }
        });
        if let Some(recorded) = &self.state.recording {
            self.state.preview_offset = recorded.written.load(Ordering::Acquire);
            self.state.preview_omitted = 0;
            // Always disconnect the old preview, including when preparation fails.
            self.state.preview_rx = None;
            self.state.preview_rx = Some(
                recording::prepare_preview_with_parser(
                    recorded.clone(),
                    self.state.preview_offset,
                    self.notify.clone(),
                    self.parser.clone(),
                )?
                .activate(epoch, view.source_epoch()),
            );
        }
        Ok(())
    }
    /// Reinterpret a live or stopped preview without restarting or deleting its recording.
    pub fn reparse(
        &mut self,
        view: &LogView,
        parser: crate::platform::Parser,
    ) -> std::io::Result<()> {
        let prepared = self
            .state
            .recording
            .as_ref()
            .map(|recorded| {
                recording::prepare_preview_with_parser(
                    recorded.clone(),
                    0,
                    self.notify.clone(),
                    parser.clone(),
                )
            })
            .transpose()?;
        view.set_parser(parser.clone());
        if let Some(prepared) = prepared {
            let epoch = view.replace_source(None, None, |_| {});
            self.state.preview_rx = Some(prepared.activate(epoch, view.source_epoch()));
            self.state.preview_offset = 0;
            self.state.preview_omitted = 0;
            self.parser = parser;
        }
        Ok(())
    }
    pub fn retire(&mut self, view: &LogView) {
        self.state.preview_rx = None;
        if let Some(recorded) = self.state.recording.take() {
            view.cancel_source();
            self.state.previous_recordings.push(recorded);
        }
        self.state.recording_error_reported = false;
    }
    pub fn poll(&mut self, view: &LogView, preview_budget: u64) -> Update {
        let state = &mut self.state;
        let mut update = Update {
            appended: false,
            evicted: false,
            needs_poll: false,
            events: Vec::new(),
        };
        // Append truncation warnings after session diagnostics so a following
        // Ended/ReadFailed status cannot hide the fact that the prefix is partial.
        let mut drain_warnings = Vec::new();
        if let Some(rx) = state.preview_rx.as_ref().filter(|_| {
            !state
                .recording
                .as_ref()
                .is_some_and(|r| r.paused.load(Ordering::Relaxed))
        }) {
            // One bounded batch per call; disk backlog never becomes a RAM queue.
            if let Ok(batch) = rx.try_recv() {
                let applied = view.append_preview(batch.epoch, batch.entries, preview_budget);
                if applied.accepted {
                    state.preview_offset = batch.offset;
                    state.preview_omitted += batch.omitted + applied.omitted;
                    update.appended = applied.appended;
                    update.evicted = applied.evicted;
                }
            }
        }
        if let Some(recorded) = &state.recording {
            if !state.recording_error_reported {
                if let Some(error) = recorded.error.lock_recover().clone() {
                    state.recording_error_reported = true;
                    recorded.error_reported.store(true, Ordering::Relaxed);
                    state.exit_recording_error = Some(error.clone());
                    update.events.push(Event::RecordingFailed(error));
                }
            }
            if let Some(error) = recorded.preview_error.lock_recover().take() {
                update.events.push(Event::PreviewFailed(error));
            }
            if recorded.take_drain_warning() {
                drain_warnings.push(recorded.path.display().to_string());
            }
            update.needs_poll |= !recorded.finished.load(Ordering::Acquire);
        }
        state.previous_recordings.retain(|recorded| {
            if !recorded.finished.load(Ordering::Acquire) {
                // Check completion first: a warning published together with the
                // final write must remain observable on a later poll rather
                // than being discarded with this recording's retirement.
                if recorded.take_drain_warning() {
                    drain_warnings.push(recorded.path.display().to_string());
                }
                update.needs_poll = true;
                return true;
            }
            if recorded.take_drain_warning() {
                drain_warnings.push(recorded.path.display().to_string());
            }
            if !recorded.error_reported.swap(true, Ordering::Relaxed) {
                if let Some(error) = recorded.error.lock_recover().clone() {
                    state.exit_recording_error = Some(error.clone());
                    update.events.push(Event::RecordingFailed(error));
                }
            }
            state.retired_recording_paths.insert(
                std::fs::canonicalize(&recorded.path).unwrap_or_else(|_| recorded.path.clone()),
            );
            false
        });
        // A protocol failure ends stdout while the child may stay alive. Once
        // the recording is durable, stop the child instead of waiting for an
        // exit that may never happen; final diagnostics are drained below.
        if state.session.as_ref().is_some_and(|session| {
            session.read_error_text().is_some()
                && state
                    .recording
                    .as_ref()
                    .is_some_and(|r| r.finished.load(Ordering::Acquire))
        }) {
            let session = state.session.take().unwrap();
            state.queue_stopped_session(session);
        }
        // EOF is not process exit. Reaping remains nonblocking for quiet sessions.
        let done = if let Some(session) = state.session.as_mut() {
            update.needs_poll = true;
            match session.try_reap() {
                Ok(done) => done,
                Err(error) => {
                    if let Some(mut session) = state.session.take() {
                        session.stop();
                    }
                    let error = error.to_string();
                    state.remember_read_error(&error);
                    update.events.push(Event::ReadFailed(error));
                    false
                }
            }
        } else {
            false
        };
        if done {
            let session = state.session.take().unwrap();
            let stderr = session.stderr_text();
            if let Some(error) = terminal_read_error(&session, &stderr) {
                state.remember_read_error(&error);
                update.events.push(Event::ReadFailed(error));
            } else {
                update.events.push(Event::Ended(stderr));
            }
        } else if let Some(session) = &state.session {
            if let Some(notice) =
                next_stderr_notice(&session.stderr_text(), &mut state.session_stderr_notified)
            {
                update.events.push(Event::Notice(notice));
            }
        }
        // User-requested stops keep the session until its recording has drained
        // so late protocol failures cannot disappear with the transport handle.
        // A normal stop emits no extra Ended event that would overwrite its status.
        let mut index = 0;
        while index < state.finalizing_sessions.len() {
            match state.finalizing_sessions[index].try_reap() {
                Ok(true) => {
                    let session = state.finalizing_sessions.remove(index);
                    let stderr = session.stderr_text();
                    if let Some(error) = terminal_read_error(&session, &stderr) {
                        state.remember_read_error(&error);
                        update.events.push(Event::ReadFailed(error));
                    }
                }
                Ok(false) => {
                    update.needs_poll = true;
                    index += 1;
                }
                Err(error) => {
                    let mut session = state.finalizing_sessions.remove(index);
                    session.stop();
                    let error = error.to_string();
                    state.remember_read_error(&error);
                    update.events.push(Event::ReadFailed(error));
                }
            }
        }
        update.events.extend(
            drain_warnings
                .into_iter()
                .map(Event::RecordingDrainTimedOut),
        );
        update
    }
    pub fn status(&self) -> Status<'_> {
        let state = &self.state;
        Status {
            running: state.session.is_some(),
            active: state.recording.is_some(),
            paused: state
                .recording
                .as_ref()
                .map(|r| r.paused.load(Ordering::Relaxed))
                .unwrap_or_else(|| state.session.as_ref().is_some_and(|s| s.is_paused())),
            path: state.recording.as_ref().map(|r| r.path.as_path()),
            directory: state.recording_directory.as_ref().map(|d| d.path()),
            omitted: state.preview_omitted,
        }
    }
    pub fn close_state(&self) -> CloseState {
        let state = &self.state;
        CloseState {
            finished: state.session.is_none()
                && state.finalizing_sessions.is_empty()
                && state
                    .recording
                    .iter()
                    .chain(&state.previous_recordings)
                    .all(|r| r.finished.load(Ordering::Acquire)),
            error: state
                .exit_recording_error
                .clone()
                .or_else(|| state.exit_read_error.clone())
                .or_else(|| {
                    state
                        .recording
                        .iter()
                        .chain(&state.previous_recordings)
                        .find_map(|r| r.error.lock_recover().clone())
                }),
        }
    }
    pub fn export_snapshot(&self, filter: FilterSpec) -> Option<ExportSnapshot> {
        self.state
            .recording
            .as_ref()
            .or(self.state.last_recording.as_ref())
            .map(|recorded| ExportSnapshot {
                parser: self.parser.clone(),
                path: recorded.path.clone(),
                length: recorded.written.load(Ordering::Acquire),
                filter,
            })
    }
    pub fn destination_is_protected(&self, dest: &Path) -> bool {
        let canonical = std::fs::canonicalize(dest).ok();
        let existing = std::fs::File::open(dest).ok();
        let same = |source: &Path| {
            source == dest
                || canonical
                    .as_deref()
                    .zip(std::fs::canonicalize(source).ok())
                    .is_some_and(|(a, b)| a == b)
                || existing
                    .as_ref()
                    .zip(std::fs::File::open(source).ok())
                    .is_some_and(|(a, b)| crate::io::same_file(a, &b).unwrap_or(true))
        };
        self.state
            .recording
            .iter()
            .chain(&self.state.previous_recordings)
            .chain(&self.state.last_recording)
            .any(|r| same(&r.path))
            || self
                .state
                .retired_recording_paths
                .iter()
                .any(|path| same(path))
    }
    #[cfg(test)]
    pub(crate) fn test_state(&self) -> &State {
        &self.state
    }
    #[cfg(test)]
    pub(crate) fn test_state_mut(&mut self) -> &mut State {
        &mut self.state
    }
}
impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.state.preview_rx = None;
        self.stop();
        // Session stop and recording finalization run off-thread. Never join here.
    }
}
fn terminal_read_error(session: &transport::Session, stderr: &str) -> Option<String> {
    session.read_error_text().or_else(|| {
        session.exit_error_text().map(|error| {
            if stderr.is_empty() {
                error
            } else {
                format!("{error}: {stderr}")
            }
        })
    })
}

fn next_stderr_notice(err: &str, notified: &mut String) -> Option<String> {
    if err.is_empty() || err == notified.as_str() {
        return None;
    }
    let line = err.lines().rev().find(|line| !line.trim().is_empty())?;
    let mut notice: String = line.chars().take(200).collect();
    if line.chars().count() > 200 {
        notice.push('…');
    }
    *notified = err.to_owned();
    Some(notice)
}

/// The log format a command produces. Built-in commands carry it explicitly;
/// for anything else, fall back to the `-v <fmt>` flag (`/kmsg` → kernel).
fn detect_format_from_cmd(cmd: &str) -> LogFormat {
    if let Some(b) = transport::builtin_command(cmd) {
        return b.format;
    }
    if cmd.contains("/kmsg") {
        return LogFormat::Kernel;
    }
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    for w in parts.windows(2) {
        if w[0] == "-v" {
            return match w[1] {
                // `usec`/`year` only change the timestamp shape, and `epoch`
                // replaces it entirely; all still use the threadtime field order.
                "threadtime" | "long" | "usec" | "year" | "epoch" => LogFormat::ThreadTime,
                "time" => LogFormat::Time,
                "brief" | "process" | "tag" => LogFormat::Brief,
                _ => LogFormat::Unknown,
            };
        }
    }
    LogFormat::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detect_format_from_cmd_variants() {
        assert_eq!(
            detect_format_from_cmd("logcat -v threadtime"),
            LogFormat::ThreadTime
        );
        assert_eq!(
            detect_format_from_cmd("logcat -v long"),
            LogFormat::ThreadTime
        );
        assert_eq!(detect_format_from_cmd("logcat -v time"), LogFormat::Time);
        assert_eq!(detect_format_from_cmd("logcat -v brief"), LogFormat::Brief);
        assert_eq!(
            detect_format_from_cmd("logcat -v process"),
            LogFormat::Brief
        );
        assert_eq!(detect_format_from_cmd("logcat -v tag"), LogFormat::Brief);
        assert_eq!(
            detect_format_from_cmd("shell cat /proc/kmsg"),
            LogFormat::Kernel
        );
        assert_eq!(detect_format_from_cmd("logcat"), LogFormat::Unknown);
        assert_eq!(
            detect_format_from_cmd("logcat -v nonsense"),
            LogFormat::Unknown
        );
        // Real (built-in) hilog commands resolve to HiLog via the command table.
        assert_eq!(detect_format_from_cmd("hilog"), LogFormat::HiLog);
        assert_eq!(detect_format_from_cmd("hilog -v time"), LogFormat::HiLog);
        assert_eq!(
            detect_format_from_cmd("hilog -D 0x2F00 -v time"),
            LogFormat::HiLog
        );
        // A bare, non-shipped string isn't in the table and has no -v flag → Unknown.
        assert_eq!(detect_format_from_cmd("hilog -x"), LogFormat::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn platform_switch_replays_recording_without_changing_disk_or_export_snapshot() {
        let mut f = Fixture::new();
        assert!(f.start("-c 'printf \"host ERROR broken\\n\"'").is_ok());
        f.wait(|f| f.view.read_recover().entries.len() == 1 && f.capture.close_state().finished);
        let filter = FilterSpec {
            allowed_levels: Some(crate::model::LevelMask::E),
            ..Default::default()
        };
        let old = f.capture.export_snapshot(filter.clone()).unwrap();
        let path = f.capture.status().path.unwrap().to_path_buf();
        f.capture
            .reparse(&f.view, crate::platform::test_parser())
            .unwrap();
        f.wait(|f| f.view.read_recover().entries.len() == 1);
        assert_eq!(f.view.read_recover().entries[0].field("host"), "host");
        assert_eq!(f.capture.status().path.unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), b"host ERROR broken\n");
        let output = f.root.join("filtered.log");
        assert_eq!(old.export(&output).unwrap(), 0);
        let new = f.capture.export_snapshot(filter).unwrap();
        assert_eq!(new.export(&output).unwrap(), 1);
        assert_eq!(std::fs::read(output).unwrap(), b"host ERROR broken\n");
    }
    struct Fixture {
        capture: CaptureSession,
        view: LogView,
        root: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "lf_capture_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            let (_, rx) = crossbeam_channel::unbounded();
            Self {
                capture: CaptureSession::new(Notify::default(), recording::DiskBudget::new(0)),
                view: LogView::new(FilterSpec::default(), 1024 * 1024, rx, || {}),
                root,
            }
        }
        #[cfg(unix)]
        fn start(&mut self, command: &str) -> Result<(), StartError> {
            self.start_with_transport(
                command,
                TransportConfig {
                    bin: "/bin/sh".into(),
                    ..Default::default()
                },
            )
        }
        #[cfg(unix)]
        fn start_with_transport(
            &mut self,
            command: &str,
            transport: TransportConfig,
        ) -> Result<(), StartError> {
            self.capture.start(
                StartOptions {
                    transport,
                    device: None,
                    command,
                    directory: Some(self.root.clone()),
                    min_free_bytes: 0,
                },
                &self.view,
            )
        }
        fn poll(&mut self) -> Update {
            self.capture.poll(&self.view, 1024 * 1024)
        }
        fn wait(&mut self, ready: impl Fn(&Self) -> bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                self.poll();
                if ready(self) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "capture did not reach expected state"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.capture.stop();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !self.capture.close_state().finished && std::time::Instant::now() < deadline {
                self.poll();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.view.cancel_source();
            self.capture.state.preview_rx = None;
            if self.capture.close_state().finished {
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn failed_start_preserves_view_and_previous_export() {
        let mut f = Fixture::new();
        assert!(f.start("-c 'printf previous'").is_ok());
        f.wait(|f| f.capture.close_state().finished && !f.capture.status().running);
        let path = f.capture.status().path.unwrap().to_owned();
        let epoch = f.view.source_epoch().load(Ordering::Acquire);
        let generation = f.view.read_recover().source_generation;
        let result = f.capture.start(
            StartOptions {
                transport: TransportConfig {
                    bin: "/definitely/missing/connector".into(),
                    ..Default::default()
                },
                device: None,
                command: "logcat",
                directory: Some(f.root.clone()),
                min_free_bytes: 0,
            },
            &f.view,
        );
        assert!(matches!(result, Err(StartError::Device(_))));
        assert_eq!(f.capture.status().path, Some(path.as_path()));
        assert_eq!(f.view.source_epoch().load(Ordering::Acquire), epoch);
        assert_eq!(f.view.read_recover().source_generation, generation);
        let destination = f.root.join("export.log");
        f.capture
            .export_snapshot(FilterSpec::default())
            .unwrap()
            .export(&destination)
            .unwrap();
        assert_eq!(std::fs::read(destination).unwrap(), b"previous");
    }
    #[cfg(unix)]
    #[test]
    fn preview_preparation_failure_retains_started_bytes_and_finalization() {
        let mut f = Fixture::new();
        f.view
            .replace_source(Some(PathBuf::from("old.log")), None, |_| {});
        let epoch = f.view.source_epoch().load(Ordering::Acquire);
        let mut failed = None;
        let result = f.capture.start_with_preview(
            StartOptions {
                transport: TransportConfig {
                    bin: "/bin/sh".into(),
                    ..Default::default()
                },
                device: None,
                command: "-c 'printf started; exec sleep 30'",
                directory: Some(f.root.clone()),
                min_free_bytes: 0,
            },
            &f.view,
            |recorded, _, _| {
                failed = Some(recorded);
                Err(std::io::Error::other("injected preview failure"))
            },
        );
        assert!(matches!(result, Err(StartError::Recording(_))));
        assert!(!f.capture.status().active);
        assert!(!f.capture.status().running);
        assert_eq!(f.view.source_epoch().load(Ordering::Acquire), epoch);
        assert_eq!(
            f.view.read_recover().file_path.as_deref(),
            Some(Path::new("old.log"))
        );
        f.wait(|f| f.capture.close_state().finished);
        let failed = failed.unwrap();
        assert!(failed.path.exists());
        assert!(f.capture.destination_is_protected(&failed.path));
        assert!(f.capture.export_snapshot(FilterSpec::default()).is_none());
    }
    #[cfg(unix)]
    #[test]
    fn pause_clear_resume_preserves_disk_and_discard_semantics_without_gui() {
        let mut f = Fixture::new();
        let gate1 = f.root.join("gate1");
        let gate2 = f.root.join("gate2");
        let paused_done = f.root.join("paused_done");
        let quote = |p: &Path| shlex::try_quote(p.to_str().unwrap()).unwrap().into_owned();
        let script = format!("printf 'first\n'; while [ ! -e {} ]; do sleep 0.01; done; printf 'second\n'; touch {}; while [ ! -e {} ]; do sleep 0.01; done; printf 'third\n'", quote(&gate1), quote(&paused_done), quote(&gate2));
        let command = format!("-c {}", shlex::try_quote(&script).unwrap());
        assert!(f.start(&command).is_ok());
        f.wait(|f| !f.view.read_recover().entries.is_empty());
        let path = f.capture.status().path.unwrap().to_owned();
        assert_eq!(f.capture.toggle_pause(), Some(true));
        f.capture.clear(&f.view).unwrap();
        std::fs::write(&gate1, b"").unwrap();
        f.wait(|_| paused_done.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"first\n");
        assert!(f.view.read_recover().entries.is_empty());
        assert_eq!(f.capture.toggle_pause(), Some(false));
        std::fs::write(&gate2, b"").unwrap();
        f.wait(|f| {
            f.capture.close_state().finished
                && !f.capture.status().running
                && f.view.read_recover().entries.len() == 1
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nthird\n");
        assert_eq!(f.view.read_recover().entries[0].raw(), "third");
        assert_eq!(f.capture.toggle_pause(), None);
    }
    #[cfg(unix)]
    #[test]
    fn paused_recording_can_resume_preview_after_it_finishes() {
        let mut f = Fixture::new();
        let gate = f.root.join("release");
        let ready = f.root.join("ready");
        let quote = |p: &Path| shlex::try_quote(p.to_str().unwrap()).unwrap().into_owned();
        let script = format!(
            "printf 'first\nsecond\n'; touch {}; while [ ! -e {} ]; do sleep 0.01; done",
            quote(&ready),
            quote(&gate)
        );
        let command = format!("-c {}", shlex::try_quote(&script).unwrap());
        assert!(f.start(&command).is_ok());
        let recorded = f.capture.test_state().recording.as_ref().unwrap().clone();
        let expected = b"first\nsecond\n";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ready.exists() || recorded.written.load(Ordering::Acquire) < expected.len() as u64 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(f.capture.toggle_pause(), Some(true));
        std::fs::write(&gate, b"").unwrap();
        f.wait(|f| f.capture.close_state().finished && !f.capture.status().running);
        assert!(f.view.read_recover().entries.is_empty());
        assert_eq!(f.capture.toggle_pause(), Some(false));
        f.wait(|f| f.view.read_recover().entries.len() == 2);
        let entries = &f.view.read_recover().entries;
        assert_eq!(entries[0].raw(), "first");
        assert_eq!(entries[1].raw(), "second");
    }
    #[cfg(unix)]
    #[test]
    fn nonzero_child_exit_is_reported_as_capture_failure() {
        let mut f = Fixture::new();
        assert!(f
            .start("-c 'printf \"device offline\\n\" >&2; exit 7'")
            .is_ok());
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while f.capture.status().running {
            events.extend(f.poll().events);
            assert!(
                std::time::Instant::now() < deadline,
                "capture did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(events.iter().any(|event| matches!(
            event,
            Event::ReadFailed(error)
                if error.contains("status 7") && error.contains("device offline")
        )));
    }

    #[cfg(unix)]
    #[test]
    fn successful_child_exit_with_stderr_is_reported_as_normal_end() {
        let mut f = Fixture::new();
        assert!(f.start("-c 'printf \"warning\\n\" >&2; exit 0'").is_ok());
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while f.capture.status().running {
            events.extend(f.poll().events);
            assert!(
                std::time::Instant::now() < deadline,
                "capture did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Ended(stderr) if stderr == "warning"
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, Event::ReadFailed(_))));
        assert!(f.capture.close_state().error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn signaled_child_exit_is_reported_as_capture_failure() {
        let mut f = Fixture::new();
        assert!(f.start("-c 'kill -TERM $$'").is_ok());
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while f.capture.status().running {
            events.extend(f.poll().events);
            assert!(
                std::time::Instant::now() < deadline,
                "capture did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(events.iter().any(|event| matches!(
            event,
            Event::ReadFailed(error) if error.contains("terminated by signal 15")
        )));
    }

    #[test]
    fn finalization_error_is_reported_once_and_stays_visible_after_retirement() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected read failure"))
            }
        }
        let mut f = Fixture::new();
        let writer =
            recording::Writer::create_with_budget(&f.root, recording::DiskBudget::new(0)).unwrap();
        let path = writer.state.path.clone();
        f.capture.state.recording = Some(writer.state.clone());
        assert!(!f.capture.close_state().finished);
        writer.record(Broken);
        let update = f.poll();
        assert!(update.events.iter().any(|event| matches!(event, Event::RecordingFailed(e) if e.contains("injected read failure"))));
        assert!(f.poll().events.is_empty());
        assert!(f.capture.close_state().finished);
        assert!(f.capture.close_state().error.is_some());
        f.capture.retire(&f.view);
        assert!(f.poll().events.is_empty());
        assert!(f.capture.state.previous_recordings.is_empty());
        assert!(f.capture.close_state().error.is_some());
        assert!(f.capture.destination_is_protected(&path));
    }
    #[test]
    fn drain_timeout_warning_is_reported_once_across_retirement() {
        let mut f = Fixture::new();
        let writer =
            recording::Writer::create_with_budget(&f.root, recording::DiskBudget::new(0)).unwrap();
        let recorded = writer.state.clone();
        f.capture.state.recording = Some(recorded.clone());
        recorded.drain.request(std::time::Duration::ZERO);
        assert!(recorded.drain.cancel_if_expired());
        writer.record(std::io::empty());

        let update = f.poll();
        assert!(update.events.iter().any(|event| matches!(
            event,
            Event::RecordingDrainTimedOut(path) if path == &recorded.path.display().to_string()
        )));
        assert!(f.poll().events.is_empty());

        f.capture.retire(&f.view);
        assert!(f.poll().events.is_empty());
        assert!(f.capture.state.previous_recordings.is_empty());
    }

    #[test]
    fn retired_drain_warning_survives_finish_racing_the_warning_check() {
        let mut f = Fixture::new();
        let writer =
            recording::Writer::create_with_budget(&f.root, recording::DiskBudget::new(0)).unwrap();
        let recorded = writer.state.clone();
        f.capture.state.previous_recordings.push(recorded.clone());
        let hook = recorded.clone();
        recorded.set_warning_hook(move || {
            hook.drain.request(std::time::Duration::ZERO);
            assert!(hook.drain.cancel_if_expired());
            hook.finished.store(true, Ordering::Release);
        });

        let first = f.poll();
        let second = f.poll();
        let warnings = first
            .events
            .into_iter()
            .chain(second.events)
            .filter(|event| matches!(event, Event::RecordingDrainTimedOut(_)))
            .count();
        assert_eq!(
            warnings, 1,
            "a finish racing the check must not erase the warning"
        );
        assert!(f.capture.state.previous_recordings.is_empty());
    }

    #[test]
    fn export_snapshot_keeps_byte_limit_and_protects_retired_aliases() {
        use std::io::Write;
        let mut f = Fixture::new();
        let writer =
            recording::Writer::create_with_budget(&f.root, recording::DiskBudget::new(0)).unwrap();
        let recorded = writer.state.clone();
        writer.record(std::io::Cursor::new(b"first\r\n"));
        f.capture.state.recording = Some(recorded.clone());
        f.capture.state.last_recording = Some(recorded.clone());
        let snapshot = f.capture.export_snapshot(FilterSpec::default()).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&recorded.path)
            .unwrap()
            .write_all(b"later\n")
            .unwrap();
        f.capture.retire(&f.view);
        f.poll();
        let destination = f.root.join("snapshot.log");
        assert_eq!(snapshot.export(&destination).unwrap(), 1);
        assert_eq!(std::fs::read(&destination).unwrap(), b"first\r\n");
        let alias = f.root.join("alias.log");
        std::fs::hard_link(&recorded.path, &alias).unwrap();
        assert!(f.capture.destination_is_protected(&recorded.path));
        assert!(f.capture.destination_is_protected(&alias));
        assert!(!f.capture.destination_is_protected(&destination));
    }
    #[cfg(unix)]
    #[test]
    fn stop_is_nonblocking_and_finishes_a_quiet_capture() {
        let mut f = Fixture::new();
        assert!(f.start("-c 'printf prefix; exec sleep 30'").is_ok());
        assert!(f.capture.status().running);
        assert!(f.capture.stop());
        assert!(!f.capture.status().running);
        assert!(!f.capture.stop());
        f.wait(|f| f.capture.close_state().finished);
        assert!(f.capture.close_state().error.is_none());
        assert!(f.capture.status().path.unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper process for stop_reports_protocol_failure_during_recording_drain"]
    fn helper_escaped_protocol_failure() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        use std::time::{Duration, Instant};

        let ready = std::env::var_os("LOGFILTER_ESCAPED_HELPER_READY").unwrap();
        let gate = std::env::var_os("LOGFILTER_ESCAPED_HELPER_GATE").unwrap();
        // The fixture redirects the test harness output to /dev/null and duplicates
        // the connector's stdout to fd 3. Detach from the owned process group so
        // Stop can kill the connector tree while this separately managed helper
        // still exercises late diagnostics arriving through an inherited pipe.
        if unsafe { libc::setsid() } == -1 {
            panic!("setsid failed: {}", std::io::Error::last_os_error());
        }
        std::fs::write(ready, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !Path::new(&gate).exists() {
            assert!(Instant::now() < deadline, "helper gate was not released");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut pipe = unsafe { std::fs::File::from_raw_fd(3) };
        pipe.write_all(b"[Fail]late\n").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stop_reports_protocol_failure_during_recording_drain() {
        struct HelperEnv;
        impl Drop for HelperEnv {
            fn drop(&mut self) {
                std::env::remove_var("LOGFILTER_ESCAPED_HELPER_READY");
                std::env::remove_var("LOGFILTER_ESCAPED_HELPER_GATE");
            }
        }

        let mut f = Fixture::new();
        let gate = f.root.join("release_failure");
        let ready = f.root.join("helper_ready");
        let executable = std::env::current_exe().unwrap();
        let quote = |p: &Path| shlex::try_quote(p.to_str().unwrap()).unwrap().into_owned();
        let script = format!(
            "exec 3>&1; {} --exact capture_session::tests::helper_escaped_protocol_failure --ignored --quiet --format terse >/dev/null 2>/dev/null & printf 'good\\n'; wait",
            quote(&executable)
        );
        let command = format!("-c {}", shlex::try_quote(&script).unwrap());
        std::env::set_var("LOGFILTER_ESCAPED_HELPER_READY", &ready);
        std::env::set_var("LOGFILTER_ESCAPED_HELPER_GATE", &gate);
        let _helper_env = HelperEnv;
        assert!(f
            .start_with_transport(
                &command,
                TransportConfig {
                    bin: "/bin/sh".into(),
                    stdout_error_prefixes: vec!["[Fail]".into()],
                    ..Default::default()
                },
            )
            .is_ok());
        let path = f.capture.status().path.unwrap().to_path_buf();
        f.wait(|_| std::fs::read(&path).is_ok_and(|bytes| bytes == b"good\n"));
        f.wait(|_| ready.exists());
        assert!(f.capture.stop());
        std::fs::write(&gate, b"").unwrap();

        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            events.extend(f.poll().events);
            if events.iter().any(
                |event| matches!(event, Event::ReadFailed(error) if error.contains("[Fail]late")),
            ) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "stopped capture did not report protocol failure"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"good\n");
        assert!(f.capture.close_state().finished);
        assert!(f
            .capture
            .close_state()
            .error
            .as_deref()
            .unwrap()
            .contains("[Fail]late"));
    }

    #[cfg(unix)]
    #[test]
    fn protocol_failure_finishes_capture_without_waiting_for_child_exit() {
        let mut f = Fixture::new();
        assert!(f
            .start_with_transport(
                "-c 'printf \"[Fail]early\\n\"; exec sleep 30'",
                TransportConfig {
                    bin: "/bin/sh".into(),
                    stdout_error_prefixes: vec!["[Fail]".into()],
                    ..Default::default()
                },
            )
            .is_ok());

        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !events
            .iter()
            .any(|event| matches!(event, Event::ReadFailed(error) if error.contains("[Fail]early")))
        {
            events.extend(f.poll().events);
            assert!(
                std::time::Instant::now() < deadline,
                "protocol failure did not finish capture"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!f.capture.status().running);
        assert!(f.capture.close_state().finished);
        assert!(f
            .capture
            .close_state()
            .error
            .as_deref()
            .unwrap()
            .contains("[Fail]early"));
        assert_eq!(
            std::fs::read(f.capture.status().path.unwrap()).unwrap(),
            b""
        );
    }

    #[test]
    fn stderr_notices_report_first_and_appended_diagnostics_once() {
        let mut notified = String::new();
        assert_eq!(next_stderr_notice("", &mut notified), None);
        assert_eq!(
            next_stderr_notice("fallback warning", &mut notified).as_deref(),
            Some("fallback warning")
        );
        assert_eq!(next_stderr_notice("fallback warning", &mut notified), None);
        assert_eq!(
            next_stderr_notice("fallback warning\ndevice offline", &mut notified).as_deref(),
            Some("device offline")
        );
        assert_eq!(
            next_stderr_notice("fallback warning\ndevice offline", &mut notified),
            None
        );
    }

    #[test]
    fn stderr_notices_update_partial_lines_and_handle_replaced_snapshots() {
        let mut notified = String::new();
        assert_eq!(
            next_stderr_notice("device", &mut notified).as_deref(),
            Some("device")
        );
        assert_eq!(
            next_stderr_notice("device offline", &mut notified).as_deref(),
            Some("device offline")
        );
        assert_eq!(
            next_stderr_notice("new warning\n\n", &mut notified).as_deref(),
            Some("new warning")
        );
        notified.clear();
        assert_eq!(
            next_stderr_notice("new warning\n\n", &mut notified).as_deref(),
            Some("new warning")
        );
    }

    #[test]
    fn stderr_notices_truncate_unicode_without_repeating_the_notice() {
        let err = "警".repeat(201);
        let mut notified = String::new();
        assert_eq!(
            next_stderr_notice(&err, &mut notified),
            Some("警".repeat(200) + "…")
        );
        assert_eq!(notified, err);
        assert_eq!(next_stderr_notice(&err, &mut notified), None);
    }
}
