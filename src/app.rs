use crate::config::{self, parse_color, Config};
use crate::filter::FilterSpec;
use crate::fonts::{bump_global_text_sizes, install_ui_font, list_user_font_stems};
use crate::io::{
    file_changed_since, read_appended_checked, send_decoded_lines, send_utf8_lines,
    PermanentTailReadError, Tail,
};
use crate::lock::{MutexExt, RwLockExt};
use crate::memory;
use crate::model::{EncodingChoice, LevelMask, LogFormat, Model};
use crate::paged_file::{self, PageLoad, PagedSource};
use crate::parser::parse_line_hinted;
use crate::recording::{self, PreviewBatch, Recording};
use crate::transport::{self, Transport};
use anyhow::{anyhow, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use egui::text::LayoutJob;
use egui::{Color32, FontId, TextFormat};
use egui_extras::{Column, TableBuilder};
use egui_i18n::tr;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

/// Result of a background `save_filtered()` export.
enum SaveOutcome {
    /// Every requested row was written.
    Saved {
        rows: usize,
        path: PathBuf,
    },
    /// The log was cleared or reloaded mid-export. The file holds the rows written
    /// before that; the rest were deliberately left out rather than taken from the
    /// new dataset.
    Interrupted {
        rows: usize,
        path: PathBuf,
    },
    Failed(String),
    /// A paged export failed because the file changed under the index while it
    /// ran. The destination is untouched; the UI rebuilds the index (or falls
    /// back to streaming) and the user re-runs the export.
    FileChanged(String),
}

struct DeviceRefresh {
    transport: Transport,
    rx: Receiver<Result<Vec<String>, String>>,
}

struct PagedView {
    source: PagedSource,
    page: u64,
    page_rx: Option<PageLoad>,
    filter_initialized: bool,
    filter: Option<FilterSpec>,
    goto_line: Option<u64>,
    /// Bookmarked source lines (1-based, global across the file).
    ///
    /// A paged row index only means something inside its own page — the cache is
    /// replaced on every page change — so bookmarks are keyed by line number and
    /// mirrored into `Model::bookmarks` for the current page (see
    /// [`App::sync_paged_bookmarks`]). Otherwise navigating away from a page
    /// silently discarded its bookmarks.
    bookmarks: std::collections::HashSet<u64>,
    /// Set when this index was built by [`App::recover_paged_after_file_change`].
    ///
    /// Paged browsing cannot follow a file that keeps changing, so a second
    /// change in a row switches to the streaming loader instead of rebuilding
    /// the whole index again.
    reload_attempted: bool,
}

pub struct App {
    pub cfg: Config,
    pub model: Arc<RwLock<Model>>,
    pub shared_filter: Arc<RwLock<FilterSpec>>,
    pub gen: Arc<AtomicU64>,
    /// Monotonic id of the current line source (file load or device session). Each
    /// new load/adb-run bumps it; the ingest thread drops any queued line whose
    /// epoch != this, so a superseded load can't interleave into the new one.
    pub source_epoch: Arc<AtomicU64>,
    /// Expected format for the current source; changed together with its epoch
    /// under the model lock.
    source_format_hint: Arc<Mutex<LogFormat>>,
    pub wake: Arc<(Mutex<bool>, Condvar)>,
    pub status: String,
    pub ui: UiState,

    pub selected_rows: HashSet<usize>,
    /// Fixed end of a range selection (set on plain click / single-row moves).
    pub selection_anchor: Option<usize>,
    /// Moving end of a range selection — the row that Shift+Arrow / Shift+Click
    /// extends toward. Distinct from the anchor so that repeatedly pressing
    /// Shift+↓ always moves the leading edge forward, not a random HashSet element.
    pub selection_cursor: Option<usize>,
    pub pending_scroll: Option<usize>,
    pub visible_table_rows: usize,
    /// Window inner size captured each frame, saved on exit.
    last_window_size: Option<egui::Vec2>,

    // All font stems found in config/fonts — just metadata, no bytes loaded.
    // Populated once at startup via list_user_font_stems().
    pub user_font_stems: Vec<(String, String)>,

    // device session (adb / hdc)
    pub line_tx: Sender<(u64, String)>,
    pub session: Option<transport::Session>,
    recording: Option<Arc<Recording>>,
    last_recording: Option<Arc<Recording>>,
    /// Recordings that are still being polled: either unfinished, or finished
    /// with a final error not yet shown. Entries leave once there is nothing
    /// left to report, so this stays short (normally empty or one).
    previous_recordings: Vec<Arc<Recording>>,
    /// Canonical paths of raw recordings that have left `previous_recordings`.
    ///
    /// Their `Recording` state is only needed until the last error is reported,
    /// but the overwrite guard must keep protecting the files forever: they hold
    /// captured data the user cannot re-obtain. Canonicalised on insert so the
    /// guard is a hash lookup rather than two `canonicalize` syscalls per
    /// retired recording per save attempt.
    retired_recording_paths: std::collections::HashSet<PathBuf>,
    recording_error_reported: bool,
    /// stderr already surfaced as a live notice for the current device session,
    /// so a growing buffer (e.g. the hilogcat fallback warning) updates the
    /// status once per new content instead of every frame.
    session_stderr_notified: String,
    preview_rx: Option<Receiver<PreviewBatch>>,
    preview_offset: u64,
    preview_omitted: u64,
    closing: bool,
    close_ready: bool,
    exit_recording_error: Option<String>,
    recording_directory: Option<recording::RecordingDirectory>,
    recording_directory_override: Option<PathBuf>,
    /// Whether the Recent submenu was open on the previous frame, so the dead-link
    /// prune runs on the rising edge instead of on every repaint.
    recent_menu_open: bool,
    disk_budget: Arc<recording::DiskBudget>,
    pub devices: Vec<String>,
    /// Whether a device probe already reported to the status bar. The startup
    /// probe must not replace a message produced while it was in flight.
    devices_probed: bool,
    pub selected_device: String,
    pub selected_cmd: String,
    /// Device-connector backend (adb / hdc). Chosen in the toolbar, persisted.
    pub transport: Transport,
    pub auto_scroll: bool,
    /// Resident budget for the in-memory log, sampled once at startup
    /// (see [`crate::memory`]).
    log_budget: u64,
    paged_file_budget: u64,
    /// Local-file preview reached `log_budget`. Live device previews evict old
    /// cache rows instead; this flag never stops disk recording.
    recording_full: Arc<AtomicBool>,
    /// Whether the local-file preview-limit notice has already been shown.
    record_full_reported: bool,
    /// Config text as last written by the autosave, so unchanged settings do not
    /// rewrite the file every few seconds.
    last_saved_config: String,
    /// When the next autosave check is due.
    next_config_save: std::time::Instant,
    /// Whether the periodic config autosave may write. Tests turn this off so they
    /// never touch the developer's real config file.
    autosave_config: bool,
    /// Result channel for an in-flight device-list probe (`adb devices` /
    /// `hdc list targets`). Keeping the probe off the UI thread prevents startup
    /// and the refresh button from freezing the window when the connector is
    /// slow or unavailable.
    device_refresh: Option<DeviceRefresh>,

    /// egui context, kept so background loaders/tail pollers can request a
    /// repaint and hand reload requests back to the UI thread.
    ctx: egui::Context,
    /// Set by the tail poller when the followed file is rotated/truncated (or
    /// grows under a reload-only encoding). Carries the load's epoch so the UI
    /// can discard a request superseded by a newer open/clear before it lands.
    /// The UI thread picks it up and does a full reload. `None` = nothing pending.
    reload_request: Arc<Mutex<Option<(PathBuf, u64)>>>,
    /// Encoding actually used for the current file load, resolved by the loader
    /// (notably "Local" → the sniffed UTF-8/legacy codepage). Shown in the status
    /// bar so the user sees the real encoding, not just their menu choice.
    /// `None` until the initial read finishes (or when the source is a device session).
    detected_encoding: Arc<Mutex<Option<String>>>,

    // Per-frame caches: recomputed lazily when source data changes.
    cached_highlight_palette: Vec<Color32>,
    /// Raw palette values used to build `cached_highlight_palette`. Keeping this
    /// alongside the parsed colors lets us invalidate on a color-value change,
    /// not merely when the number of configured colors changes.
    cached_highlight_palette_raw: Vec<String>,
    cached_highlight_tokens: Vec<String>,
    cached_find_tokens: Vec<String>,
    /// Raw highlight/find strings that were used to produce the token caches above.
    cached_highlight_raw: String,
    cached_find_raw: String,
    /// Pre-parsed level colors (V/D/I/W/E/F) to avoid per-cell string parsing.
    cached_level_colors: [Color32; 6],
    /// Picker panel option cache: column type last cached for.
    cached_picker_col: Option<PickerCol>,
    /// Picker panel option cache: pre-built sorted option list.
    cached_picker_options: Vec<(String, usize)>,
    /// entries.len() at the time picker options were cached — used as invalidation key.
    cached_picker_entries_len: usize,
    /// Cached shortcut-rows for the empty-table view. Invalidated on language switch.
    cached_shortcut_rows: Vec<EmptyShortcutRow>,
    /// Column widths mirrored from the table each frame; persisted to config on exit.
    cached_col_widths: [f32; 10],
    /// Pending result from a background save_filtered() operation.
    save_result_rx: Option<crossbeam_channel::Receiver<SaveOutcome>>,
    /// Set by the background file-load thread when a mid-stream read error
    /// truncates a load, so the UI can tell the user the file loaded only
    /// partially instead of silently presenting it as complete.
    load_error: Arc<Mutex<Option<String>>>,
    paged: Option<PagedView>,
}

pub struct UiState {
    // Text filters (bottom search bar)
    pub find: String,
    pub find_on: bool,
    pub remove: String,
    pub remove_on: bool,
    pub highlight: String,
    pub highlight_on: bool,

    // Column-picker filter state. None = 通过所有值；Some(set) = 只保留 set 里的。
    pub allowed_pids: Option<std::collections::HashSet<String>>,
    pub allowed_tids: Option<std::collections::HashSet<String>>,
    pub allowed_tags: Option<std::collections::HashSet<String>>,
    /// Tags explicitly excluded via Alt+right-click — applied even when
    /// `allowed_tags` is None so newly streamed tags are also blocked.
    pub disallowed_tags: std::collections::HashSet<String>,
    pub allowed_levels: Option<LevelMask>,

    // Encoding (set via Encoding menu)
    pub encoding: String,

    // Column visibility (View → Columns / right-click column header)
    pub col_bookmark: bool,
    pub col_line: bool,
    pub col_date: bool,
    pub col_time: bool,
    pub col_loglv: bool,
    pub col_pid: bool,
    pub col_thread: bool,
    pub col_uid: bool,
    pub col_tag: bool,
    pub col_message: bool,

    pub goto_line: String,

    // Quick-filter toggles
    pub bookmarks_only: bool,

    // Picker panel state (open only when Some).
    pub picker: Option<PickerState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerCol {
    Level,
    Pid,
    Tid,
    Tag,
}

/// Result of checking an export destination against the file in the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestCheck {
    /// Provably a different file, or nothing there at all.
    Distinct,
    /// Provably the same file as the one on screen.
    SameAsViewed,
    /// Could not be determined. Treated as a refusal, but with its own message
    /// so the user is not told the destination is the viewed file when what
    /// actually happened is that it could not be inspected.
    Unverifiable,
}

impl DestCheck {
    /// The message to show when the export must not proceed, or `None` to allow it.
    fn refusal(self) -> Option<String> {
        match self {
            DestCheck::Distinct => None,
            DestCheck::SameAsViewed => Some(tr!("view_no_overwrite")),
            DestCheck::Unverifiable => Some(tr!("view_overwrite_unverifiable")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PickerState {
    pub col: PickerCol,
    pub search: String,
    pub anchor: egui::Pos2,
    /// True on the frame the picker is first shown. The same click that opened
    /// it (a header click or a context-menu item) lands outside the freshly
    /// created panel, so without this guard the "click outside → close" check
    /// would close it the instant it opens.
    pub just_opened: bool,
}

impl UiState {
    /// Number of currently-visible table columns. Used to forbid hiding the last
    /// one, which would leave an empty, unusable table.
    fn visible_column_count(&self) -> usize {
        [
            self.col_bookmark,
            self.col_line,
            self.col_date,
            self.col_time,
            self.col_loglv,
            self.col_pid,
            self.col_thread,
            self.col_uid,
            self.col_tag,
            self.col_message,
        ]
        .into_iter()
        .filter(|&v| v)
        .count()
    }

    fn from_config(cfg: &Config) -> Self {
        // Columns-visible order matches ViewConfig::columns:
        // line, date, time, level, pid, thread, uid, tag, bookmark, message.
        let cv = cfg.view.columns_visible;
        Self {
            find: cfg.filters.find.clone(),
            find_on: cfg.filters.find_on.unwrap_or(!cfg.filters.find.is_empty()),
            remove: cfg.filters.remove.clone(),
            remove_on: cfg
                .filters
                .remove_on
                .unwrap_or(!cfg.filters.remove.is_empty()),
            highlight: cfg.filters.highlight.clone(),
            highlight_on: cfg
                .filters
                .highlight_on
                .unwrap_or(!cfg.filters.highlight.is_empty()),
            allowed_pids: None,
            allowed_tids: None,
            allowed_tags: None,
            disallowed_tags: std::collections::HashSet::new(),
            allowed_levels: None,
            encoding: cfg.view.encoding.clone(),
            col_line: cv[0],
            col_date: cv[1],
            col_time: cv[2],
            col_loglv: cv[3],
            col_pid: cv[4],
            col_thread: cv[5],
            col_uid: cv[6],
            col_tag: cv[7],
            col_bookmark: cv[8],
            col_message: cv[9],
            goto_line: String::new(),
            bookmarks_only: false,
            picker: None,
        }
    }

    fn to_filter_spec(&self) -> FilterSpec {
        FilterSpec {
            allowed_levels: self.allowed_levels,
            allowed_pids: self.allowed_pids.clone(),
            allowed_tids: self.allowed_tids.clone(),
            allowed_tags: self.allowed_tags.clone(),
            disallowed_tags: self.disallowed_tags.clone(),
            find: if self.find_on {
                FilterSpec::tokens(&self.find)
            } else {
                vec![]
            },
            remove: if self.remove_on {
                FilterSpec::tokens(&self.remove)
            } else {
                vec![]
            },
            bookmarks_only: self.bookmarks_only,
        }
    }

    fn write_back(&self, cfg: &mut Config) {
        cfg.filters.find = self.find.clone();
        cfg.filters.remove = self.remove.clone();
        cfg.filters.highlight = self.highlight.clone();
        cfg.filters.find_on = Some(self.find_on);
        cfg.filters.remove_on = Some(self.remove_on);
        cfg.filters.highlight_on = Some(self.highlight_on);
        cfg.view.encoding = self.encoding.clone();
        // Same order as ViewConfig::columns / columns_visible.
        cfg.view.columns_visible = [
            self.col_line,
            self.col_date,
            self.col_time,
            self.col_loglv,
            self.col_pid,
            self.col_thread,
            self.col_uid,
            self.col_tag,
            self.col_bookmark,
            self.col_message,
        ];
    }
}

impl App {
    /// Production constructor. `main` loads the config once so it can apply
    /// persisted native-window settings before handing the same config to App.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cfg: Config,
        initial_file: Option<PathBuf>,
    ) -> Self {
        let mut app = Self::from_ctx(&cc.egui_ctx, cfg, initial_file);
        // Pre-populate the device combo on startup so the user doesn't have to
        // click ↻ once before they can pick a device. Skipped in the test-only
        // constructor since it shells out to the device connector.
        app.refresh_devices(cc.egui_ctx.clone());
        app
    }

    /// Core constructor shared by the production `new` and the test harness.
    /// Takes an `egui::Context` (not the eframe `CreationContext`) and an
    /// already-loaded `Config` so tests can inject a default config without
    /// touching the user's real config file or spawning a device probe.
    fn from_ctx(ctx: &egui::Context, cfg: Config, initial_file: Option<PathBuf>) -> Self {
        apply_theme(ctx, &cfg.view.theme);
        tune_table_visuals(ctx);
        init_i18n();
        // Apply the stored language (or auto-detect) at startup.
        resolve_startup_lang(&cfg.view.lang);
        let font_stems = list_user_font_stems();
        install_ui_font(ctx, &cfg.view.font, &font_stems);
        bump_global_text_sizes(ctx);
        // egui defaults Ctrl+= / Ctrl+- / Ctrl+0 to changing the global zoom_factor,
        // which scales the entire UI (menus, toolbar, table). We only want those
        // shortcuts to change the table font size, so disable egui's handler and
        // implement our own in `update()`.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let ui = UiState::from_config(&cfg);
        let shared_filter = Arc::new(RwLock::new(ui.to_filter_spec()));
        // Local-file loaders use this throttled channel. Device output is written
        // directly to disk and has a separate, single-slot preview channel.
        let (line_tx, line_rx) = transport::log_channel();
        // Snapshot of the settings as loaded, so the autosave below only writes
        // when something actually changed.
        let last_saved_config = toml::to_string(&cfg).unwrap_or_default();
        // Restore the last-used command/device; fall back to the first command
        // of the saved backend / "(any)" device when not previously saved.
        let transport = cfg.device.transport;
        let selected_cmd = if !cfg.device.selected_cmd.is_empty() {
            cfg.device.selected_cmd.clone()
        } else {
            cfg.device
                .commands(transport)
                .first()
                .cloned()
                .unwrap_or_else(|| "logcat -v threadtime".into())
        };
        let selected_device = cfg.device.selected_device.clone();
        // Prime caches from the initial config so the first frame doesn't reallocate.
        let init_hl_raw = if ui.highlight_on {
            ui.highlight.clone()
        } else {
            String::new()
        };
        let init_find_raw = if ui.find_on {
            ui.find.clone()
        } else {
            String::new()
        };
        let init_palette: Vec<Color32> = cfg
            .colors
            .highlights
            .iter()
            .map(|s| parse_color(s))
            .collect();
        let init_palette_raw = cfg.colors.highlights.clone();
        let init_level_colors = parse_level_colors(&cfg);
        let init_col_widths = cfg.view.columns;
        let disk_budget =
            recording::DiskBudget::new(cfg.recording.min_free_mib.max(64).saturating_mul(1048576));
        let log_budget = memory::log_budget();
        let mut app = Self {
            cfg,
            model: Arc::new(RwLock::new(Model::default())),
            shared_filter,
            gen: Arc::new(AtomicU64::new(0)),
            source_epoch: Arc::new(AtomicU64::new(0)),
            source_format_hint: Arc::new(Mutex::new(LogFormat::Unknown)),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            status: String::new(),
            ui,
            selected_rows: HashSet::new(),
            selection_anchor: None,
            selection_cursor: None,
            pending_scroll: None,
            visible_table_rows: 1,
            last_window_size: None,
            user_font_stems: font_stems,
            line_tx,
            session: None,
            recording: None,
            last_recording: None,
            previous_recordings: Vec::new(),
            retired_recording_paths: std::collections::HashSet::new(),
            recording_error_reported: false,
            session_stderr_notified: String::new(),
            preview_rx: None,
            preview_offset: 0,
            preview_omitted: 0,
            closing: false,
            close_ready: false,
            exit_recording_error: None,
            recording_directory: None,
            recording_directory_override: None,
            recent_menu_open: false,
            disk_budget,
            devices: Vec::new(),
            devices_probed: false,
            selected_device,
            selected_cmd,
            transport,
            auto_scroll: true,
            log_budget,
            paged_file_budget: memory::paged_file_budget(log_budget),
            recording_full: Arc::new(AtomicBool::new(false)),
            record_full_reported: false,
            last_saved_config,
            next_config_save: std::time::Instant::now(),
            autosave_config: true,
            device_refresh: None,
            ctx: ctx.clone(),
            reload_request: Arc::new(Mutex::new(None)),
            detected_encoding: Arc::new(Mutex::new(None)),
            cached_highlight_palette: init_palette,
            cached_highlight_palette_raw: init_palette_raw,
            cached_highlight_tokens: if init_hl_raw.is_empty() {
                vec![]
            } else {
                FilterSpec::tokens(&init_hl_raw)
            },
            cached_find_tokens: if init_find_raw.is_empty() {
                vec![]
            } else {
                FilterSpec::tokens(&init_find_raw)
            },
            cached_highlight_raw: init_hl_raw,
            cached_find_raw: init_find_raw,
            cached_level_colors: init_level_colors,
            cached_picker_col: None,
            cached_picker_options: Vec::new(),
            cached_picker_entries_len: 0,
            cached_shortcut_rows: empty_shortcut_rows(),
            cached_col_widths: init_col_widths,
            save_result_rx: None,
            load_error: Arc::new(Mutex::new(None)),
            paged: None,
        };
        app.spawn_filter_thread(ctx.clone());
        app.spawn_ingest_thread(ctx.clone(), line_rx);
        if let Some(path) = initial_file {
            if let Err(e) = app.open_file(&path) {
                app.status =
                    tr!("status_failed_open", { e: &format!("{}: {}", path.display(), e) });
            }
        }
        app.notify_filter();
        app
    }

    /// Test-only constructor: builds an `App` on the given egui context with a
    /// default `Config`, skipping config-file I/O and the device probe so
    /// UI tests run hermetically.
    #[cfg(test)]
    pub fn new_for_test(ctx: &egui::Context) -> Self {
        let mut app = Self::from_ctx(ctx, Config::default(), None);
        // Never let a test write the real config file.
        app.autosave_config = false;
        static TEST_INSTANCE: AtomicU64 = AtomicU64::new(0);
        app.recording_directory_override = Some(std::env::temp_dir().join(format!(
            "lf_recording_test_{}_{}",
            std::process::id(),
            TEST_INSTANCE.fetch_add(1, Ordering::Relaxed)
        )));
        app
    }

    pub fn open_file(&mut self, path: &Path) -> Result<()> {
        self.open_file_impl(path, true, false)
    }

    /// Reopen a *followed* file after its follower detected a truncation or
    /// rotation. The reload pass holds the tentative final line out of the
    /// model and anchors the tail at its start, so a live writer cannot re-arm
    /// `ReloadOnChange` and trigger another whole-file reload on every change.
    pub(crate) fn reload_followed_file(&mut self, path: &Path) -> Result<()> {
        self.open_file_impl(path, true, true)
    }

    /// Open a file for the view. `allow_paged` selects the bounded-memory paged
    /// viewer when the file outgrows the in-memory budget. A failed paged index
    /// build retries through this method with `allow_paged = false` (see
    /// [`Self::poll_paged`]); the flag keeps that retry from re-entering the
    /// paged path and looping. `hold_partial_tail` is the reload behavior above.
    fn open_file_impl(
        &mut self,
        path: &Path,
        allow_paged: bool,
        hold_partial_tail: bool,
    ) -> Result<()> {
        // Open the file here to validate access and hold the handle through the
        // background load — avoids TOCTOU (open-to-use race) and eliminates the
        // duplicate open in the reader thread.
        let file = std::fs::File::open(path)?;
        if allow_paged && paged_file::should_page(path, self.log_budget)? {
            if self.encoding_choice() != EncodingChoice::Utf8 {
                return Err(anyhow!(tr!("paged_utf8_only")));
            }
            drop(file);
            return self.open_paged_file(path);
        }
        self.paged = None;

        // Stop any device session so its lines don't interleave with the file.
        self.stop_session();
        self.retire_recording();
        self.poll_recording();

        // Whether this is a switch to a *different* file, as opposed to an
        // automatic reload of the same file after a truncation/rotation. Only a
        // genuine source change should drop the column-picker filters — reloading
        // the same file (or re-opening it) keeps them, since the values (PID/tag/…)
        // still refer to the same data. Captured before `model.clear()` overwrites
        // the stored path below.
        let source_changed = self.model.read_recover().file_path.as_deref() != Some(path);

        // Reset the model synchronously (cheap) and let lines stream in.
        let epoch = {
            let mut model = self.model.write_recover();
            *self.source_format_hint.lock_recover() = LogFormat::Unknown;
            let epoch = self.source_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            model.clear();
            model.file_path = Some(path.to_path_buf());
            self.recording_full.store(false, Ordering::Relaxed);
            epoch
        };
        self.record_full_reported = false;
        self.reset_row_view();
        if source_changed {
            self.reset_column_filters();
        }
        config::add_recent(&mut self.cfg, path);
        self.notify_filter();

        // Background reader: read + decode, then feed lines through the existing
        // ingest channel so parsing/appending/repaint happen incrementally on
        // the ingest thread — the UI stays responsive for large files. The
        // reader bails out early if a newer load supersedes this epoch. After the
        // initial read it keeps the thread alive to follow (tail) appends.
        let tx = self.line_tx.clone();
        let source_epoch = self.source_epoch.clone();
        let choice = self.encoding_choice();
        let load_error = self.load_error.clone();
        let reload_request = self.reload_request.clone();
        let detected_encoding = self.detected_encoding.clone();
        let ctx = self.ctx.clone();
        let follow_path = path.to_path_buf();
        let src = path.display().to_string();
        // Clear any error from a previous load before starting this one.
        *self.load_error.lock_recover() = None;
        // Clear the previous file's detected encoding until this load resolves it.
        *self.detected_encoding.lock_recover() = None;
        thread::Builder::new()
            .name("file-load".into())
            .spawn(move || {
                let res = match choice {
                    EncodingChoice::Utf8 => send_utf8_lines(
                        file,
                        tx.clone(),
                        epoch,
                        source_epoch.clone(),
                        hold_partial_tail,
                    ),
                    EncodingChoice::Local => send_decoded_lines(
                        file,
                        tx.clone(),
                        epoch,
                        source_epoch.clone(),
                        choice,
                        hold_partial_tail,
                    ),
                };
                let tail = match res {
                    Ok(t) => t,
                    Err(e) => {
                        // A mid-stream read error truncated the load; record it so
                        // the UI surfaces "partially loaded" rather than silence.
                        let mut slot = load_error.lock_recover();
                        if source_epoch.load(Ordering::Acquire) == epoch {
                            *slot = Some(format!("{src}: {e}"));
                            ctx.request_repaint();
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
                ctx.request_repaint();
                follow_file(
                    &follow_path,
                    tail,
                    &tx,
                    epoch,
                    &source_epoch,
                    &reload_request,
                    &load_error,
                    &ctx,
                );
            })?;
        Ok(())
    }

    fn open_paged_file(&mut self, path: &Path) -> Result<()> {
        let index = paged_file::build_index(path, self.paged_file_budget, self.ctx.clone())?;
        self.stop_session();
        self.retire_recording();
        self.poll_recording();
        let source_changed = self.model.read_recover().file_path.as_deref() != Some(path);
        {
            let mut model = self.model.write_recover();
            self.source_epoch.fetch_add(1, Ordering::AcqRel);
            *self.source_format_hint.lock_recover() = LogFormat::Unknown;
            self.recording_full.store(false, Ordering::Relaxed);
            model.clear();
            model.file_path = Some(path.to_path_buf());
        }
        self.reset_row_view();
        // Unlike the in-memory and recording views, the paged view does not
        // follow appends, so tailing has nothing to do here.
        self.auto_scroll = false;
        self.record_full_reported = false;
        *self.load_error.lock_recover() = None;
        *self.reload_request.lock_recover() = None;
        if source_changed {
            self.reset_column_filters();
        }
        config::add_recent(&mut self.cfg, path);
        *self.detected_encoding.lock_recover() = Some("UTF-8 (paged)".into());
        self.paged = Some(PagedView {
            source: PagedSource {
                base: index,
                filtered: None,
            },
            page: 0,
            page_rx: None,
            filter_initialized: false,
            filter: None,
            goto_line: None,
            bookmarks: std::collections::HashSet::new(),
            reload_attempted: false,
        });
        self.status = tr!("status_paged_indexing");
        self.notify_filter();
        Ok(())
    }

    fn request_paged_page(&mut self, page: u64) -> Result<()> {
        let Some(paged) = self.paged.as_mut() else {
            return Ok(());
        };
        let active = paged.source.active().clone();
        if !active.has_page(page) {
            self.status = tr!("status_page_not_indexed");
            return Ok(());
        }
        // Drop the old request before scheduling its replacement. Its worker
        // observes cancellation before the shared page gate admits this one.
        paged.page_rx = None;
        paged.page_rx = Some(paged_file::load_page(
            active,
            page,
            paged.filter.clone(),
            self.ctx.clone(),
        )?);
        paged.page = page;
        self.status = tr!("status_page_loading", { page: &(page + 1).to_string() });
        Ok(())
    }

    fn poll_paged(&mut self) {
        let mut loaded = None;
        let mut disconnected = false;
        if let Some(paged) = self.paged.as_mut() {
            if let Some(rx) = &paged.page_rx {
                match rx.try_recv() {
                    Ok(result) => {
                        loaded = Some(result);
                        paged.page_rx = None;
                    }
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        disconnected = true;
                        paged.page_rx = None;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => {}
                }
            }
            if !paged.source.active().complete.load(Ordering::Acquire) {
                self.ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        if disconnected {
            self.status = tr!("status_page_failed", { e: &"page worker terminated".to_string() });
        }
        if let Some(result) = loaded {
            match result {
                Ok(page) => {
                    let path = self
                        .paged
                        .as_ref()
                        .map(|p| p.source.base.path.clone())
                        .unwrap();
                    let goto = self.paged.as_mut().and_then(|p| p.goto_line.take());
                    self.model.write_recover().replace_page(path, page.entries);
                    // `replace_page` clears row-index bookmarks with the rest of the
                    // cache; restore the ones that belong to this page.
                    self.sync_paged_bookmarks();
                    self.reset_row_view();
                    self.refilter();
                    if let Some(line) = goto {
                        let selected = {
                            let m = self.model.read_recover();
                            m.entries
                                .iter()
                                .position(|entry| entry.line_no == line)
                                .and_then(|entry_row| {
                                    m.filtered
                                        .iter()
                                        .position(|&row| row as usize == entry_row)
                                        .map(|visible| (visible, m.filtered.len()))
                                })
                        };
                        // `select_filtered_row_with_len` takes a *visible* row, so
                        // the entry index must be mapped through `filtered` — using
                        // the entry index directly selected an unrelated row
                        // whenever the page was filtered.
                        if let Some((visible, len)) = selected {
                            self.select_filtered_row_with_len(visible, len);
                        }
                    }
                    self.status = tr!("status_page_loaded", {
                        page: &(page.page + 1).to_string(),
                        rows: &page.total_rows.to_string()
                    });
                }
                Err(e) => {
                    if page_load_saw_a_changed_file(&e) {
                        self.recover_paged_after_file_change(&e.to_string());
                    } else {
                        self.status = tr!("status_page_failed", { e: &e.to_string() });
                    }
                }
            }
        }
        // A *completed* index error is a dead end: every further page request
        // fails and nothing in the view can recover it. Recover by construction:
        //  * failed *filtered* index — the base index is still usable, so drop
        //    the filter claim and keep browsing unfiltered pages;
        //  * failed *base* index — the file is unviewable in paged mode, so
        //    fall back to the streaming load, which tolerates what broke the
        //    sparse index (notably a single over-budget line) with a partial
        //    load and a clear status instead of an empty, stuck view.
        // Collect the decision under the immutable borrow, then act, so the
        // guards do not live across the &mut self recovery calls.
        let recovery = self.paged.as_ref().and_then(|paged| {
            let active = paged.source.active();
            if !active.complete.load(Ordering::Acquire) {
                return None;
            }
            let error = active.error.lock_recover().clone()?;
            let base = paged.source.base.path.clone();
            let base_broken = paged.source.base.complete.load(Ordering::Acquire)
                && paged.source.base.error.lock_recover().is_some();
            let filtered_active = paged.source.filtered.is_some();
            Some((base, error, filtered_active && !base_broken))
        });
        if let Some((base, error, keep_paged)) = recovery {
            if keep_paged {
                self.revert_paged_filter(&error);
            } else {
                self.fallback_from_paged(&base, &error);
            }
        }
    }

    /// The base index is unusable, so the paged view has no data source. Reopen
    /// the same file through the streaming loader, which bounds memory
    /// differently and reports what it could read.
    fn fallback_from_paged(&mut self, path: &Path, index_error: &str) {
        // Cancels the failed indexes and their workers.
        self.paged = None;
        match self.open_file_impl(path, false, false) {
            Ok(()) => {
                self.status = tr!("status_paged_fallback", { e: index_error });
            }
            Err(e) => {
                self.status = tr!("status_failed_open", { e: &e.to_string() });
            }
        }
    }

    /// A page load failed because the file on disk no longer matches the index
    /// (it was appended to, rotated or replaced).
    ///
    /// Paged browsing cannot follow a changing file: the sparse index and every
    /// page offset are bound to one snapshot. Rebuild the index once, and if the
    /// file changes again switch to the streaming loader, which reads whatever
    /// the file currently contains.
    fn recover_paged_after_file_change(&mut self, reason: &str) {
        let Some((path, already_retried)) = self
            .paged
            .as_ref()
            .map(|paged| (paged.source.base.path.clone(), paged.reload_attempted))
        else {
            return;
        };
        if already_retried {
            self.fallback_from_paged(&path, reason);
            return;
        }
        // Rebuild the sparse index (paging is UTF-8 only). Re-evaluating the
        // memory estimate would be pointless: the view is already paged, and the
        // file is exactly as large as it was a moment ago.
        if self.encoding_choice() != EncodingChoice::Utf8 {
            self.fallback_from_paged(&path, reason);
            return;
        }
        match self.open_paged_file(&path) {
            Ok(()) => {
                if let Some(paged) = self.paged.as_mut() {
                    paged.reload_attempted = true;
                }
                self.status = tr!("status_paged_reloading", { e: reason });
            }
            // The rebuild failed as well (the file changed during the scan, or a
            // row outgrew the page budget): stream it instead.
            Err(_) => self.fallback_from_paged(&path, reason),
        }
    }

    /// The filtered index is unusable but the base one is not: stop claiming a
    /// filter and reload page 0 of the base index. The next filter edit
    /// rebuilds (and retries) the filtered index.
    fn revert_paged_filter(&mut self, filter_error: &str) {
        if let Some(paged) = self.paged.as_mut() {
            if let Some(old) = paged.source.filtered.take() {
                old.cancel();
            }
            paged.filter = None;
            paged.filter_initialized = false;
            paged.page = 0;
            paged.goto_line = None;
        }
        let _ = self.request_paged_page(0);
        self.status = tr!("status_paged_filter_fallback", { e: filter_error });
    }

    fn encoding_choice(&self) -> EncodingChoice {
        match self.ui.encoding.as_str() {
            "local" => EncodingChoice::Local,
            _ => EncodingChoice::Utf8,
        }
    }

    fn notify_filter(&mut self) {
        // A filter-spec change rebuilds `filtered` (asynchronously, on the filter
        // thread), so the current selection positions — which index into the OLD
        // `filtered` — become meaningless. Clear them rather than let stale/out-of
        // -range indices repoint at unrelated rows (wrong Ctrl+C / F2 target) or
        // inflate the "Selected N" status count.
        self.selected_rows.clear();
        self.selection_anchor = None;
        self.selection_cursor = None;
        *self.shared_filter.write_recover() = self.ui.to_filter_spec();
        if self.paged.is_some() {
            self.rebuild_paged_filter();
            return;
        }
        self.refilter();
    }

    fn rebuild_paged_filter(&mut self) {
        let spec = self.ui.to_filter_spec();
        let mut disk_spec = spec.clone();
        disk_spec.bookmarks_only = false;
        let Some(paged) = self.paged.as_mut() else {
            return;
        };
        let desired = (!disk_spec.is_passthrough()).then_some(disk_spec);
        // Bookmarks refer to the current cache, and `replace_page` clears it, so
        // toggling their *visibility* must not reload that cache. That is already
        // covered by comparing `desired` — which excludes `bookmarks_only` — and
        // NOT by short-circuiting on `spec.bookmarks_only`: doing that also
        // skipped rebuilds after a real filter change (Find/level/PID/…), leaving
        // pages filtered by the old spec while the UI claimed the new one.
        if paged.filter_initialized && paged.filter == desired {
            self.refilter();
            return;
        }
        paged.page_rx = None;
        if let Some(old) = paged.source.filtered.take() {
            old.cancel();
        }
        // Never claim a filter that has no index behind it: that would leave
        // unfiltered base pages on screen while the view believes it is
        // filtered. On a build failure (worker spawn error) drop the claim and
        // fall through to reload page 0 of the base index; the next filter
        // edit retries the build.
        let mut claimed = desired;
        let mut build_error: Option<String> = None;
        if let Some(filter) = claimed.clone() {
            match paged_file::build_filter_index(&paged.source.base, filter, self.ctx.clone()) {
                Ok(index) => paged.source.filtered = Some(index),
                Err(e) => {
                    build_error = Some(e.to_string());
                    claimed = None;
                }
            }
        }
        paged.filter = claimed;
        paged.filter_initialized = true;
        paged.page = 0;
        paged.goto_line = None;
        if let Err(e) = self.request_paged_page(0) {
            self.status = tr!("status_page_failed", { e: &e.to_string() });
        }
        if let Some(e) = build_error {
            self.status = tr!("status_page_failed", { e: &e });
        }
    }

    /// Bump the filter generation and wake the filter thread to recompute
    /// `filtered` from scratch, WITHOUT clearing the selection or rewriting the
    /// shared spec. Used when the underlying data a filter depends on changed
    /// but the spec itself didn't — e.g. a bookmark toggled while the
    /// "bookmarks only" filter is active.
    fn refilter(&self) {
        self.gen.fetch_add(1, Ordering::AcqRel);
        let (lock, cvar) = &*self.wake;
        *lock.lock_recover() = true;
        cvar.notify_one();
    }

    /// Resolve and apply the UI language from a stored config value
    /// ("auto"/"en"/"zh"). "auto" detects from the system locale.
    fn set_lang(&mut self, stored: &str) {
        self.cfg.view.lang = stored.into();
        let code = match stored {
            "zh" => "zh-CN",
            "en" => "en-US",
            _ => {
                let loc = sys_locale::get_locale()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if loc.starts_with("zh") {
                    "zh-CN"
                } else {
                    "en-US"
                }
            }
        };
        egui_i18n::set_language(code);
        // Rebuild: shortcut-row strings embed translated labels.
        self.cached_shortcut_rows = empty_shortcut_rows();
    }

    fn switch_theme(&mut self, ctx: &egui::Context, theme: &str) {
        let old_defaults = if self.cfg.view.theme == "dark" {
            config::ColorsConfig::dark_defaults()
        } else {
            config::ColorsConfig::light_defaults()
        };
        let new_defaults = if theme == "dark" {
            config::ColorsConfig::dark_defaults()
        } else {
            config::ColorsConfig::light_defaults()
        };
        self.cfg.colors.migrate(&old_defaults, &new_defaults);
        self.cached_level_colors = parse_level_colors(&self.cfg);
        self.cached_highlight_palette = self
            .cfg
            .colors
            .highlights
            .iter()
            .map(|s| parse_color(s))
            .collect();
        self.cached_highlight_palette_raw = self.cfg.colors.highlights.clone();
        self.cfg.view.theme = theme.into();
        apply_theme(ctx, theme);
    }
    fn spawn_ingest_thread(&self, ctx: egui::Context, rx: Receiver<(u64, String)>) {
        let model = self.model.clone();
        let wake = self.wake.clone();
        let budget = self.log_budget;
        let full = self.recording_full.clone();
        let source_epoch = self.source_epoch.clone();
        let source_format_hint = self.source_format_hint.clone();
        thread::Builder::new()
            .name("ingest".into())
            .spawn(move || {
                let mut batch: Vec<(u64, String)> = Vec::with_capacity(256);
                // Cached hint to avoid locking on every line; refreshed when the
                // epoch changes. Locked to the first non-Unknown format seen so
                // we skip the full 4-regex scan for homogeneous streams.
                let mut hint = (u64::MAX, LogFormat::Unknown);
                loop {
                    // block for first line
                    let Ok(first) = rx.recv() else {
                        return;
                    };
                    batch.clear();
                    batch.push(first);
                    // drain more if available (up to 512 lines / 25ms)
                    let deadline = std::time::Instant::now() + Duration::from_millis(25);
                    while batch.len() < 512 {
                        let remain = deadline.saturating_duration_since(std::time::Instant::now());
                        if remain.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(remain) {
                            Ok(l) => batch.push(l),
                            Err(_) => break,
                        }
                    }
                    let was_full = full.load(Ordering::Relaxed);
                    let appended = append_batch(
                        &model,
                        &mut batch,
                        &BatchContext {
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
                        ctx.request_repaint();
                    }
                    if appended {
                        // Wake the filter thread for an append-only pass. Deliberately
                        // do NOT bump `gen` — that's reserved for filter-spec changes,
                        // which force a full recompute (see spawn_filter_thread).
                        let (lock, cvar) = &*wake;
                        *lock.lock_recover() = true;
                        cvar.notify_one();
                        ctx.request_repaint();
                    }
                }
            })
            .expect("spawn ingest thread");
    }
}

/// Append a received batch to the model, returning whether anything was added.
///
/// Clear and source replacement advance the epoch under the same model lock.
/// A batch can straddle that boundary: retain each new line and drop each old
/// line using its producer's epoch, without discarding the rest of the queue.
struct BatchContext<'a> {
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
    if hint.0 != epoch {
        *hint = (epoch, *ctx.source_format_hint.lock_recover());
    }
    for (ep, line) in batch.drain(..) {
        if ep != epoch {
            continue;
        }
        // Check every row before parsing/allocating its entry. Once a row no
        // longer fits, stop recording until clear, but keep draining the pipe.
        let cost = (line.len() as u64).saturating_add(crate::model::ENTRY_OVERHEAD);
        if ctx.full.load(Ordering::Relaxed) || cost > ctx.budget.saturating_sub(m.estimated_bytes) {
            ctx.full.store(true, Ordering::Relaxed);
            continue;
        }
        let (entry, fmt) = parse_line_hinted(line, hint.1);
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

/// Poll a followed file every 500 ms and stream appended lines through `tx`,
/// keeping the current epoch. Runs on the file-load thread after the initial
/// read. Exits when the epoch changes (a new file/adb load superseded this one)
/// or the receiver is gone. On rotation/truncation (or growth under a
/// reload-only encoding like UTF-16) it records a reload request and exits;
/// the UI thread performs the actual `open_file` reload. On a permanent read
/// failure it records the error and stops, so the UI can report it instead of
/// silently retrying a read that can never succeed.
#[allow(clippy::too_many_arguments)]
fn follow_file(
    path: &Path,
    tail: Tail,
    tx: &Sender<(u64, String)>,
    epoch: u64,
    source_epoch: &Arc<AtomicU64>,
    reload_request: &Arc<Mutex<Option<(PathBuf, u64)>>>,
    load_error: &Arc<Mutex<Option<String>>>,
    ctx: &egui::Context,
) {
    const POLL: Duration = Duration::from_millis(500);
    // The epoch is carried so the UI can discard the request if a newer load
    // (open or clear) superseded this follower before it got to the slot.
    let request_reload = || {
        *reload_request.lock_recover() = Some((path.to_path_buf(), epoch));
        ctx.request_repaint();
    };
    match tail {
        Tail::Append {
            mut offset,
            enc,
            identity,
        } => {
            // `Appended::more` means the file still holds data this poll
            // deliberately did not read (reads are chunked). Drain that backlog
            // without waiting for the next tick: the memory per read stays
            // bounded while the tail still catches up at disk speed.
            //
            // The bytes just before `offset`, re-captured after every advance:
            // they prove the consumed prefix is still the same file content, so a
            // `copytruncate` rewrite (same inode, possibly the same length) is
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
                    tx,
                    epoch,
                    Some(identity),
                    &anchor,
                    skip,
                ) {
                    Ok(a) if a.truncated => {
                        request_reload();
                        return;
                    }
                    Ok(a) => {
                        fragment_pending_newline = a.fragment_pending_newline;
                        if a.offset != offset {
                            offset = a.offset;
                            anchor = crate::io::tail_anchor(path, offset);
                            ctx.request_repaint();
                        }
                        if a.more {
                            wait = Duration::ZERO;
                        }
                    }
                    // A permanent failure — the buffer for the next chunk could
                    // not be allocated, or the range is unaddressable — cannot
                    // resolve by waiting: the file only grows, so retrying every
                    // 500 ms would spin forever without showing anything. Report
                    // it and stop following.
                    Err(e) if permanent_read_error(&e) => {
                        *load_error.lock_recover() = Some(format!("{}: {e}", path.display()));
                        ctx.request_repaint();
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
/// Classification is by *origin*, not by `std::io::ErrorKind`. The kind is a
/// coarse vocabulary shared with the OS, so a `read`/`seek` failure that happens
/// to report `InvalidData` (or even `OutOfMemory`) would otherwise stop the
/// follower even though reloading the file can recover it. Only errors built
/// with `io::permanent_io_error` stop the follower; every other failure keeps
/// polling, exactly as a transient rotation gap does.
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

fn permanent_read_error(e: &std::io::Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.is::<PermanentTailReadError>())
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
enum ExportEnd {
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

impl App {
    /// Binary path override for the current transport (adb_path / hdc_path).
    fn transport_override(&self) -> Option<String> {
        self.cfg
            .device
            .binary_override(self.transport)
            .map(str::to_string)
    }

    /// Start (or restart) a streaming session for the selected transport, device,
    /// and command, replacing any session or file tail currently feeding the view.
    fn run_session(&mut self) {
        self.run_session_with_preview(recording::prepare_preview);
    }

    fn run_session_with_preview(
        &mut self,
        prepare: impl FnOnce(
            Arc<Recording>,
            u64,
            egui::Context,
        ) -> std::io::Result<recording::PreparedPreview>,
    ) {
        if self.closing {
            return;
        }
        self.exit_recording_error = None;
        // Replacing the session is the point of Run/Restart, so the old one goes
        // regardless. Everything that destroys the *view* waits until every
        // failable step below has succeeded — see the comment at the handover.
        self.stop_session();
        self.disk_budget.min_free.store(
            self.cfg
                .recording
                .min_free_mib
                .max(64)
                .saturating_mul(1048576),
            Ordering::Relaxed,
        );
        let writer = (|| {
            if self.recording_directory.is_none() {
                let parent = self
                    .recording_directory_override
                    .clone()
                    .or_else(config::recordings_dir)
                    .ok_or_else(|| std::io::Error::other("logs directory is unavailable"))?;
                self.recording_directory = Some(recording::RecordingDirectory::create(&parent)?);
            }
            recording::Writer::create_with_budget(
                self.recording_directory.as_ref().unwrap().path(),
                self.disk_budget.clone(),
            )
        })();
        let writer = match writer {
            Ok(writer) => writer,
            Err(e) => {
                self.status = tr!("status_recording_failed", { e: &e.to_string() });
                return;
            }
        };
        let recorded = writer.state.clone();
        let previous_last_recording = self.last_recording.clone();
        self.last_recording = Some(recorded.clone());

        let device = if self.selected_device.is_empty() {
            None
        } else {
            // The list may label a device "SERIAL (unauthorized)"; -s needs the serial.
            Some(transport::device_serial(&self.selected_device))
        };
        // Spawn before touching the view. This is the step that actually fails in
        // practice — device unauthorized, serial gone stale, adb missing, a typo
        // in the command — and it used to fail *after* the view had been cleared
        // and the paged index dropped, so a 4 GiB file that took minutes to index
        // was gone with nothing but a status line to explain it. The session only
        // writes bytes to the recording file, and the preview below reads that
        // file from offset 0, so starting it first loses nothing.
        let session = match transport::Session::start_recording(
            self.transport,
            self.transport_override().as_deref(),
            device,
            &self.selected_cmd,
            writer,
        ) {
            Ok(s) => s,
            Err(e) => {
                // The writer was consumed by the spawn attempt and no session
                // will ever write to its file, so the fragment it created can
                // never receive a line: don't leave it in the recordings
                // directory. In the rare stderr-worker spawn failure a still-
                // draining reader can hold the file open; the removal then
                // fails silently and the file stays, as before.
                let _ = std::fs::remove_file(&recorded.path);
                // A failed start destroys nothing (see the handover comment):
                // a recording that never started is not the last one.
                self.last_recording = previous_last_recording;
                self.status = tr!("status_dev_start_failed", { tool: self.transport.binary(), e: &format!("{}", e) });
                return;
            }
        };

        let preview = match prepare(recorded.clone(), 0, self.ctx.clone()) {
            Ok(preview) => preview,
            Err(e) => {
                let mut session = session;
                session.stop();
                // Capture has already started: keep its bytes and track final
                // sync on close, without replacing the previous view/last capture.
                self.previous_recordings.push(recorded);
                self.last_recording = previous_last_recording;
                self.status = tr!("status_recording_failed", { e: &e.to_string() });
                return;
            }
        };

        // Handover: all fallible initialization succeeded before replacing the view.
        self.paged = None;
        self.retire_recording();
        self.poll_recording();
        // Install the source and empty dataset atomically with respect to ingest.
        let epoch = {
            let mut model = self.model.write_recover();
            *self.source_format_hint.lock_recover() = detect_format_from_cmd(&self.selected_cmd);
            let epoch = self.source_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            model.clear();
            self.recording_full.store(false, Ordering::Relaxed);
            epoch
        };
        self.record_full_reported = false;
        self.reset_row_view();
        // Keep the column-picker filters (level/PID/TID/tag): Run/Restart
        // re-monitor the same device/app, so the values stay relevant — unlike a
        // file open, which switches to an unrelated source.
        self.notify_filter();

        let preview = preview.activate(epoch, self.source_epoch.clone());
        self.session = Some(session);
        self.preview_rx = Some(preview);
        self.recording = Some(recorded);
        self.recording_error_reported = false;
        self.session_stderr_notified.clear();
        self.preview_offset = 0;
        self.preview_omitted = 0;
        self.status =
            tr!("status_dev_started", { tool: self.transport.binary(), cmd: &self.selected_cmd });
    }

    fn stop_session(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.stop();
            self.status = tr!("status_dev_stopped", { tool: self.transport.binary() });
        }
    }

    fn toggle_pause(&mut self) {
        if let Some(recorded) = &self.recording {
            // A finished capture holds nothing left to pause: toggling would
            // only flip a flag and announce a pause that has no effect.
            if recorded.finished.load(Ordering::Acquire) {
                return;
            }
            let paused = !recorded.paused.load(Ordering::Relaxed);
            recorded.paused.store(paused, Ordering::Relaxed);
            self.status = if paused {
                tr!("status_preview_paused")
            } else {
                tr!("status_preview_resumed")
            };
            return;
        }
        if let Some(s) = &self.session {
            let new = !s.is_paused();
            s.set_paused(new);
            self.status = if new {
                tr!("status_preview_paused")
            } else {
                tr!("status_preview_resumed")
            };
        }
    }

    fn clear(&mut self) {
        // Dropping a paged view discards its snapshot and index without any
        // fallback load — say so, or the empty table looks like a failure.
        let had_paged = self.paged.is_some();
        self.paged = None;
        let epoch = {
            let mut m = self.model.write_recover();
            let epoch = self.source_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            // Queued lines keep their old epoch. A live device tags future
            // lines with the new one; file readers are cancelled by the bump.
            if let Some(session) = &self.session {
                session.set_epoch(epoch);
            }
            m.clear();
            self.recording_full.store(false, Ordering::Relaxed);
            epoch
        };
        if had_paged {
            self.status = tr!("status_cleared_paged");
        }
        if let Some(recorded) = &self.recording {
            self.preview_offset = recorded.written.load(Ordering::Acquire);
            self.preview_omitted = 0;
            // Continue from the clear boundary; the recording file is untouched.
            match recording::preview(
                recorded.clone(),
                self.preview_offset,
                epoch,
                self.source_epoch.clone(),
                self.ctx.clone(),
            ) {
                Ok(rx) => self.preview_rx = Some(rx),
                Err(e) => self.status = tr!("status_preview_failed", { e: &e.to_string() }),
            }
        }
        self.record_full_reported = false;
        self.reset_row_view();
        self.notify_filter();
    }

    fn retire_recording(&mut self) {
        self.preview_rx = None;
        if let Some(recorded) = self.recording.take() {
            // Cancel even a paused preview if the next capture fails to start.
            let _model = self.model.write_recover();
            self.source_epoch.fetch_add(1, Ordering::AcqRel);
            self.previous_recordings.push(recorded);
        }
        self.recording_error_reported = false;
    }

    fn poll_recording(&mut self) {
        let mut evicted = false;
        let mut appended = false;
        let budget = memory::preview_budget(self.cfg.recording.cache_mib, self.log_budget);
        if let Some(rx) = self.preview_rx.as_ref().filter(|_| {
            !self
                .recording
                .as_ref()
                .is_some_and(|r| r.paused.load(Ordering::Relaxed))
        }) {
            // Process one bounded batch per frame; the next frame is requested
            // immediately while catching up, and no disk backlog is held in RAM.
            if let Ok(batch) = rx.try_recv() {
                if batch.epoch == self.source_epoch.load(Ordering::Acquire) {
                    self.preview_offset = batch.offset;
                    self.preview_omitted += batch.omitted;
                    let mut m = self.model.write_recover();
                    for entry in batch.entries {
                        let cost = entry.estimated_bytes();
                        if cost > budget {
                            self.preview_omitted += 1;
                            continue;
                        }
                        if m.estimated_bytes.saturating_add(cost) > budget {
                            let target = (budget * 3 / 4).min(budget.saturating_sub(cost));
                            evicted |= m.evict_to(target) > 0;
                        }
                        m.append(entry);
                        appended = true;
                    }
                }
            }
        }
        if evicted {
            self.reset_row_view();
            self.refilter();
        } else if appended {
            let (lock, wake) = &*self.wake;
            *lock.lock_recover() = true;
            wake.notify_one();
        }
        if appended {
            self.ctx.request_repaint();
        }
        if let Some(recorded) = &self.recording {
            if !self.recording_error_reported {
                if let Some(e) = recorded.error.lock_recover().clone() {
                    self.recording_error_reported = true;
                    recorded.error_reported.store(true, Ordering::Relaxed);
                    self.exit_recording_error = Some(e.clone());
                    self.status = tr!("status_recording_failed", { e: &e });
                }
            }
            if let Some(e) = recorded.preview_error.lock_recover().take() {
                self.status = tr!("status_preview_failed", { e: &e });
            }
            if !recorded.finished.load(Ordering::Acquire) {
                self.ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.previous_recordings.retain(|recorded| {
            if !recorded.finished.load(Ordering::Acquire) {
                self.ctx.request_repaint_after(Duration::from_millis(100));
                return true;
            }
            if !recorded.error_reported.swap(true, Ordering::Relaxed) {
                if let Some(e) = recorded.error.lock_recover().clone() {
                    self.exit_recording_error = Some(e.clone());
                    self.status = tr!("status_recording_failed", { e: &e });
                }
            }
            // Finished and reported: nothing is ever polled from it again. Both
            // arms used to return `true`, making this a `for_each` in the shape
            // of a `retain` — one entry accumulated per Run/Restart for the life
            // of the process, and every save attempt scanned the whole list with
            // two `canonicalize` syscalls per entry. Keep only the path, which
            // the overwrite guard still needs.
            self.retired_recording_paths.insert(
                std::fs::canonicalize(&recorded.path).unwrap_or_else(|_| recorded.path.clone()),
            );
            false
        });
    }

    /// Reset the value-based column-picker filters (PID/TID/tag/level). These
    /// hold literal string/level values captured from one source; carrying them
    /// into a *different* file silently filters the new data by unrelated values
    /// (often leaving a blank table with no visible cause). Text filters
    /// (find/remove/highlight) are content patterns and are kept.
    ///
    /// Only genuine source changes reset: opening a different file does, but
    /// reloading the same file (truncation/rotation) and adb Run/Restart do not —
    /// those keep watching the same data, so the values stay relevant.
    fn reset_column_filters(&mut self) {
        self.ui.allowed_pids = None;
        self.ui.allowed_tids = None;
        self.ui.allowed_tags = None;
        self.ui.disallowed_tags.clear();
        self.ui.allowed_levels = None;
    }

    /// Drop everything that refers to a row by its index.
    ///
    /// Every caller is about to invalidate those indices — by clearing the
    /// model, replacing the paged window, or evicting from the front of the
    /// cache — and a surviving index does not fail, it silently points at an
    /// unrelated row: a selection the user never made, or a scroll to an
    /// arbitrary position.
    ///
    /// This deliberately excludes the source-level state (epoch, format hint,
    /// `recording_full`) and `auto_scroll`, which the paged view turns off
    /// because it does not tail while the in-memory and recording views keep
    /// following appends. The column-picker cache is keyed on
    /// `(column, entry count)` and so usually self-invalidates, but two
    /// datasets can share a count; dropping it here closes that window.
    fn reset_row_view(&mut self) {
        self.selected_rows.clear();
        self.selection_anchor = None;
        self.selection_cursor = None;
        self.pending_scroll = None;
        self.cached_picker_col = None;
    }

    /// Tab-separated text of an entry's *visible* columns, in display order, so a
    /// copied row matches what the table shows. Notably this omits a hidden column
    /// (e.g. the UID column, off by default) instead of emitting an empty field —
    /// otherwise a normal log copies as `…tid\t\ttag…` with a phantom column.
    fn visible_row_text(&self, e: &crate::model::LogEntry) -> String {
        let mut fields: Vec<String> = Vec::with_capacity(9);
        if self.ui.col_line {
            fields.push(e.line_no.to_string());
        }
        if self.ui.col_date {
            fields.push(e.date().to_string());
        }
        if self.ui.col_time {
            fields.push(e.time().to_string());
        }
        if self.ui.col_loglv {
            fields.push(e.level.as_char().to_string());
        }
        if self.ui.col_pid {
            fields.push(e.pid().to_string());
        }
        if self.ui.col_thread {
            fields.push(e.tid().to_string());
        }
        if self.ui.col_uid {
            fields.push(e.uid().to_string());
        }
        if self.ui.col_tag {
            fields.push(e.tag().to_string());
        }
        if self.ui.col_message {
            fields.push(e.message().to_string());
        }
        fields.join("\t")
    }

    fn copy_selected_rows_text(&self) -> String {
        let m = self.model.read_recover();
        self.selected_rows_text(&m)
    }

    /// Reuse the table's locked snapshot; acquiring another model read lock
    /// here can deadlock when an ingest/filter writer is already waiting.
    fn selected_rows_text(&self, m: &Model) -> String {
        let mut rows: Vec<&usize> = self.selected_rows.iter().collect();
        rows.sort();
        let texts: Vec<String> = rows
            .iter()
            .filter_map(|&&r| {
                let &ei = m.filtered.get(r)?;
                Some(self.visible_row_text(&m.entries[ei as usize]))
            })
            .collect();
        texts.join("\n")
    }

    /// Copy a single column from all selected rows, one line per row.
    fn copy_selected_column_text(
        entries: &[crate::model::LogEntry],
        filtered: &[u32],
        selected_rows: &HashSet<usize>,
        col: fn(&crate::model::LogEntry) -> &str,
    ) -> String {
        let mut rows: Vec<&usize> = selected_rows.iter().collect();
        rows.sort();
        let texts: Vec<&str> = rows
            .iter()
            .filter_map(|&&r| {
                let &ei = filtered.get(r)?;
                Some(col(&entries[ei as usize]))
            })
            .collect();
        texts.join("\n")
    }

    fn copy_selected_row(&mut self) {
        if self.selected_rows.is_empty() {
            return;
        }
        let text = self.copy_selected_rows_text();
        let n = text.lines().count();
        self.copy_text_to_clipboard(&text, n);
    }

    /// Copy `text` to the system clipboard and set the status bar accordingly.
    fn copy_text_to_clipboard(&mut self, text: &str, n: usize) {
        match arboard::Clipboard::new() {
            Ok(mut c) => {
                if let Err(e) = c.set_text(text) {
                    self.status = tr!("status_clipboard_error", { e: &format!("{e}") });
                } else {
                    self.status = if n > 1 {
                        tr!("status_copied_rows", { n: &n.to_string() })
                    } else {
                        tr!("status_copied_row")
                    };
                }
            }
            Err(e) => self.status = tr!("status_clipboard_error", { e: &format!("{e}") }),
        }
    }

    /// Whether `dest` is the local file currently shown in the table.
    ///
    /// Identity (device/inode, or volume/file index on Windows) is compared
    /// rather than the path text, so a symlink, a hardlink or a differently
    /// spelled path to the same file is still recognised.
    ///
    /// The undecidable cases return [`DestCheck::Unverifiable`] rather than
    /// "distinct". The entire point of the check is that the viewed file is the
    /// user's only copy of the source log, so an error must not be read as
    /// permission to overwrite it — a `stat` failure on a network mount used to
    /// be enough to disable the guard. A missing destination is the exception
    /// and is genuinely distinct: it is the normal "save under a new name" case,
    /// and there is nothing there to overwrite.
    fn view_file_is(&self, dest: &Path) -> DestCheck {
        let Some(viewed) = self.model.read_recover().file_path.clone() else {
            return DestCheck::Distinct;
        };
        let dest_file = match std::fs::File::open(dest) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DestCheck::Distinct,
            Err(_) => return DestCheck::Unverifiable,
        };
        let Ok(viewed_file) = std::fs::File::open(&viewed) else {
            return DestCheck::Unverifiable;
        };
        match crate::io::same_file(&dest_file, &viewed_file) {
            Ok(true) => DestCheck::SameAsViewed,
            Ok(false) => DestCheck::Distinct,
            Err(_) => DestCheck::Unverifiable,
        }
    }

    fn recording_destination_is_protected(&self, dest: &Path) -> bool {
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
        self.recording
            .iter()
            .chain(&self.previous_recordings)
            .chain(&self.last_recording)
            .any(|r| same(&r.path))
            || self.retired_recording_paths.iter().any(|path| same(path))
    }

    fn save_filtered(&mut self) {
        // Another export is still running: its result would be dropped with the
        // replaced receiver, and the shutdown flow only tracks the newest one.
        if self.save_result_rx.is_some() {
            return;
        }
        if let Some(paged) = &self.paged {
            let source = paged.source.base.clone();
            let bookmarked_lines = paged.bookmarks.clone();
            let spec = self.ui.to_filter_spec();
            let default_name = format!(
                "logfilter_filtered_{}.txt",
                chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")
            );
            let Some(destination) = rfd::FileDialog::new()
                .set_file_name(default_name)
                .save_file()
            else {
                return;
            };
            if self.recording_destination_is_protected(&destination) {
                self.status = tr!("status_save_failed", { e: &tr!("recording_no_overwrite") });
                return;
            }
            if let Some(reason) = self.view_file_is(&destination).refusal() {
                self.status = tr!("status_save_failed", { e: &reason });
                return;
            }
            let (tx, rx) = bounded(1);
            self.save_result_rx = Some(rx);
            let ctx = self.ctx.clone();
            if let Err(e) = thread::Builder::new()
                .name("paged-filter-export".into())
                .spawn(move || {
                    let result = match paged_file::export_with_bookmarks(
                        &source,
                        &destination,
                        &spec,
                        &bookmarked_lines,
                    ) {
                        Ok(rows) => SaveOutcome::Saved {
                            rows: rows as usize,
                            path: destination,
                        },
                        // The file changed under the index: recover the view
                        // instead of only reporting a failed save.
                        Err(e) if page_load_saw_a_changed_file(&e) => {
                            SaveOutcome::FileChanged(e.to_string())
                        }
                        Err(e) => SaveOutcome::Failed(e.to_string()),
                    };
                    let _ = tx.send(result);
                    ctx.request_repaint();
                })
            {
                // The OS refused to create the thread (EAGAIN under memory
                // or thread limits). Report a failed export instead of
                // panicking the whole GUI process.
                self.save_result_rx = None;
                self.status = tr!("status_save_failed", { e: &format!("{e}") });
                return;
            }
            return;
        }
        if self.recording.is_some() && !self.ui.bookmarks_only {
            self.export_filtered_recording();
        } else {
            self.save_filtered_view();
        }
    }

    fn export_filtered_recording(&mut self) {
        if self.save_result_rx.is_some() {
            return;
        }
        let Some(recorded) = self.recording.as_ref().or(self.last_recording.as_ref()) else {
            return;
        };
        let source = recorded.path.clone();
        let length = recorded.written.load(Ordering::Acquire);
        let filter = self.shared_filter.read_recover().clone();
        let name = format!(
            "logfilter_filtered_{}.log",
            chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")
        );
        let Some(destination) = rfd::FileDialog::new().set_file_name(name).save_file() else {
            return;
        };
        if self.recording_destination_is_protected(&destination) {
            self.status = tr!("status_save_failed", { e: &tr!("recording_no_overwrite") });
            return;
        }
        let (tx, rx) = bounded(1);
        self.save_result_rx = Some(rx);
        let ctx = self.ctx.clone();
        if let Err(e) = thread::Builder::new()
            .name("recording-export".into())
            .spawn(move || {
                let result = match recording::export(&source, length, &destination, &filter) {
                    Ok(rows) => SaveOutcome::Saved {
                        rows: rows as usize,
                        path: destination,
                    },
                    Err(e) => SaveOutcome::Failed(e.to_string()),
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            })
        {
            // The OS refused to create the thread (EAGAIN under memory or
            // thread limits). Report a failed export instead of panicking the
            // whole GUI process.
            self.save_result_rx = None;
            self.status = tr!("status_save_failed", { e: &format!("{e}") });
        }
    }

    fn save_filtered_view(&mut self) {
        if self.save_result_rx.is_some() {
            return;
        }
        // Snapshot, under one short lock, *which* rows to export and which
        // dataset they belong to. Re-reading `filtered` per chunk instead would
        // let a filter change mid-export swap in a different selection, mixing two
        // results into one file. The file dialog below is modal and can stay open
        // indefinitely, so no guard may be held across it either — that would
        // stall the ingest thread's write lock and, with a device session running,
        // drop incoming lines.
        let (source_generation, indices) = {
            let m = self.model.read_recover();
            if m.filtered.is_empty() && m.entries.is_empty() {
                self.status = tr!("status_nothing_to_save");
                return;
            }
            (m.source_generation, m.filtered.clone())
        };

        let default_name = format!(
            "logfilter_{}.txt",
            chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")
        );
        let path = rfd::FileDialog::new()
            .set_file_name(default_name)
            .save_file();
        let Some(dest) = path else { return };
        if self.recording_destination_is_protected(&dest) {
            self.status = tr!("status_save_failed", { e: &tr!("recording_no_overwrite") });
            return;
        }
        // The export replaces the destination, so it must never be the file the
        // viewer is reading: that file is the user's only copy of the source log,
        // and the save dialog opens in its directory with a name that invites
        // picking it. The recording paths protect themselves the same way (see
        // `recording::export`); this is the local-file equivalent.
        if let Some(reason) = self.view_file_is(&dest).refusal() {
            self.status = tr!("status_save_failed", { e: &reason });
            return;
        }

        // The background thread streams the rows out in chunks. The snapshot
        // costs 4 bytes per row; the rows themselves are never all copied at once
        // (5 GB of matches used to mean 5 GB of extra allocations on the UI
        // thread). Each row is saved verbatim so the output preserves the source
        // format (adb stream / original file) rather than a re-joined table.
        self.start_view_export(source_generation, indices, dest);
    }

    fn start_view_export(&mut self, source_generation: u64, indices: Vec<u32>, dest: PathBuf) {
        let model = self.model.clone();
        let ctx = self.ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.save_result_rx = Some(rx);
        if let Err(e) = thread::Builder::new()
            .name("save-filtered".into())
            .spawn(move || {
                let outcome = match write_filtered_rows(&model, source_generation, &indices, &dest)
                {
                    Ok((rows, ExportEnd::Complete)) => SaveOutcome::Saved { rows, path: dest },
                    Ok((rows, ExportEnd::SourceChanged)) => {
                        SaveOutcome::Interrupted { rows, path: dest }
                    }
                    Err(e) => SaveOutcome::Failed(format!("{e}")),
                };
                let _ = tx.send(outcome);
                ctx.request_repaint();
            })
        {
            // Report thread creation failures without panicking the GUI.
            self.save_result_rx = None;
            self.status = tr!("status_save_failed", { e: &e.to_string() });
        }
    }

    /// Alt+left-click on a Tag cell → "only this tag".
    fn add_show_tag(&mut self, tag: &str) {
        if tag.is_empty() {
            return;
        }
        let mut set = std::collections::HashSet::new();
        set.insert(tag.to_string());
        self.ui.allowed_tags = Some(set);
        self.notify_filter();
    }

    /// Alt+right-click on a Tag cell → exclude this tag.
    fn add_remove_tag(&mut self, tag: &str) {
        if tag.is_empty() {
            return;
        }
        // Add to the blacklist; also remove from allowed_tags if it's an explicit
        // allowlist so the two sets stay consistent.
        self.ui.disallowed_tags.insert(tag.to_string());
        if let Some(ref mut set) = self.ui.allowed_tags {
            set.remove(tag);
        }
        self.notify_filter();
    }

    /// Reuse an active probe only for the same backend. Dropping an obsolete
    /// receiver prevents its result from overwriting the new backend's devices.
    fn refresh_devices(&mut self, ctx: egui::Context) {
        if self
            .device_refresh
            .as_ref()
            .is_some_and(|p| p.transport == self.transport)
        {
            return;
        }
        let tsp = self.transport;
        let override_path = self.transport_override();
        let (tx, rx) = bounded(1);
        self.device_refresh = Some(DeviceRefresh { transport: tsp, rx });
        if let Err(e) = thread::Builder::new()
            .name("device-list".into())
            .spawn(move || {
                let result = transport::list_devices(tsp, override_path.as_deref())
                    .map_err(|e| e.to_string());
                let _ = tx.send(result);
                ctx.request_repaint();
            })
        {
            self.device_refresh = None;
            self.status = tr!("status_dev_devices_failed", { tool: self.transport.binary(), e: &format!("{e}") });
        }
    }

    /// Apply a completed device probe without disturbing a still-valid explicit
    /// selection. Called only from the UI thread.
    fn apply_devices_result(&mut self, result: Result<Vec<String>, String>) {
        // The startup probe runs while the initial file open is still reporting;
        // its result must not replace that (or any other) message, because the
        // file error is the only place the user would ever see it. Later probes
        // (the device picker, a transport switch) always report as before.
        let may_report = self.devices_probed || self.status.is_empty();
        self.devices_probed = true;
        match result {
            Ok(list) => {
                let n = list.len();
                self.devices = list;
                // Preserve current selection if still present; otherwise pick
                // first device but never overwrite an explicit user choice
                // unless it disappeared.
                if !self.selected_device.is_empty()
                    && !self.devices.iter().any(|d| d == &self.selected_device)
                {
                    self.selected_device = String::new();
                }
                if may_report {
                    self.status = if n == 0 {
                        tr!("status_dev_devices_zero")
                    } else {
                        tr!("status_dev_devices", { tool: self.transport.binary(), n: n })
                    };
                }
            }
            Err(e) => {
                self.devices.clear();
                if may_report {
                    self.status = tr!("status_dev_devices_failed", {
                        tool: self.transport.binary(),
                        e: &e
                    });
                }
            }
        }
    }

    /// Poll the background device probe, if any. A disconnected channel means
    /// the worker failed before reporting, so clear the busy state and surface
    /// a diagnostic rather than leaving the refresh control disabled forever.
    fn poll_device_refresh(&mut self) {
        let Some(pending) = &self.device_refresh else {
            return;
        };
        if pending.transport != self.transport {
            self.refresh_devices(self.ctx.clone());
            return;
        }
        match pending.rx.try_recv() {
            Ok(result) => {
                self.device_refresh = None;
                self.apply_devices_result(result);
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.device_refresh = None;
                self.status = tr!("status_dev_devices_failed", {
                    tool: self.transport.binary(),
                    e: &"device probe terminated unexpectedly".to_string()
                });
            }
        }
    }

    fn spawn_filter_thread(&self, ctx: egui::Context) {
        let model = self.model.clone();
        let spec_lock = self.shared_filter.clone();
        let gen = self.gen.clone();
        let wake = self.wake.clone();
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
                    while !*pending {
                        // Recover the guard on poisoning rather than crashing the
                        // filter thread if another thread panicked while holding it.
                        let (p, _) = cvar
                            .wait_timeout(pending, Duration::from_secs(60))
                            .unwrap_or_else(|e| e.into_inner());
                        pending = p;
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
                    } else {
                        m.filtered.extend(out);
                    }
                    drop(m);
                    processed_len = entries_len;
                    last_spec_gen = spec_gen;
                    last_source_generation = source_generation;
                    ctx.request_repaint();
                }
            })
            .expect("spawn filter thread");
    }

    fn toggle_bookmark(&mut self, entry_idx: u32) {
        if self.paged.is_some() {
            let Some(line_no) = self
                .model
                .read_recover()
                .entries
                .get(entry_idx as usize)
                .map(|entry| entry.line_no)
            else {
                return;
            };
            if let Some(paged) = self.paged.as_mut() {
                if !paged.bookmarks.remove(&line_no) {
                    paged.bookmarks.insert(line_no);
                }
            }
            self.sync_paged_bookmarks();
        } else {
            let mut m = self.model.write_recover();
            if m.bookmarks.contains(&entry_idx) {
                m.bookmarks.remove(&entry_idx);
            } else {
                m.bookmarks.insert(entry_idx);
            }
        }
        // When the "bookmarks only" filter is active, the set of matching rows
        // just changed, so the filtered view must be recomputed — otherwise an
        // unbookmarked row lingers (or a newly bookmarked one stays hidden).
        // The recompute is asynchronous and renumbers every visible row, so the
        // selection (which holds row positions) no longer designates the same
        // log lines; drop it exactly as a filter-spec change does, instead of
        // letting Ctrl+C / Ctrl+F2 act on the wrong rows.
        if self.ui.bookmarks_only {
            self.selected_rows.clear();
            self.selection_anchor = None;
            self.selection_cursor = None;
            self.refilter();
        }
    }

    /// Mirror the paged view's bookmarked line numbers into `Model::bookmarks`
    /// (row indices of the loaded page) so the bookmark column and the
    /// "bookmarks only" filter see them.
    fn sync_paged_bookmarks(&self) {
        let Some(paged) = self.paged.as_ref() else {
            return;
        };
        let lines = paged.bookmarks.clone();
        let mut m = self.model.write_recover();
        m.bookmarks = m
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| lines.contains(&entry.line_no))
            .map(|(row, _)| row as u32)
            .collect();
    }

    fn toggle_selected_bookmark(&mut self) {
        let entries: Vec<u32> = {
            let m = self.model.read_recover();
            self.selected_rows
                .iter()
                .filter_map(|&r| m.filtered.get(r).copied())
                .collect()
        };
        for entry_idx in entries {
            self.toggle_bookmark(entry_idx);
        }
    }

    fn select_filtered_row_with_len(&mut self, row: usize, len: usize) {
        if let Some(row) = clamp_filtered_row(row, len) {
            self.selected_rows.clear();
            self.selected_rows.insert(row);
            self.pending_scroll = Some(row);
            self.selection_anchor = Some(row);
            self.selection_cursor = Some(row);
        }
    }

    fn page_selected_row(&mut self, forward: bool) {
        let len = self.model.read_recover().filtered.len();
        // Page from the deterministic cursor (like the arrow keys), not an
        // arbitrary HashSet element — otherwise a multi-row selection pages from
        // a random member and the jump distance is non-deterministic.
        let cursor = self.selection_cursor.or(self.selection_anchor);
        let Some(row) = page_row(cursor, len, self.visible_table_rows, forward) else {
            return;
        };
        self.select_filtered_row_with_len(row, len);
    }

    /// Move selection by `delta` rows (±1) and update the selection anchor.
    fn move_selected_row(&mut self, delta: isize) {
        let m = self.model.read_recover();
        let len = m.filtered.len();
        if len == 0 {
            return;
        }
        drop(m);
        let new = match self.selection_cursor {
            // No current row yet: the first Arrow (either direction) lands on row
            // 0 — otherwise Down would skip past it to row 1.
            None => 0,
            Some(cur) => {
                let cur = cur.min(len - 1);
                if delta < 0 {
                    cur.saturating_sub(1)
                } else {
                    (cur + 1).min(len - 1)
                }
            }
        };
        self.selected_rows.clear();
        self.selected_rows.insert(new);
        self.pending_scroll = Some(new);
        self.selection_anchor = Some(new);
        self.selection_cursor = Some(new);
    }

    /// Extend the selection range from `selection_anchor` by `delta` rows (±1).
    fn extend_selection(&mut self, delta: isize) {
        let m = self.model.read_recover();
        let len = m.filtered.len();
        if len == 0 {
            return;
        }
        let anchor = self
            .selection_anchor
            .unwrap_or(0)
            .min(len.saturating_sub(1));
        // Use the explicit cursor (moving end) rather than an arbitrary HashSet
        // element — HashSet iteration order is non-deterministic.
        let cur = self
            .selection_cursor
            .unwrap_or(anchor)
            .min(len.saturating_sub(1));
        drop(m);
        let new = if delta < 0 {
            cur.saturating_sub(1)
        } else {
            (cur + 1).min(len.saturating_sub(1))
        };
        let (lo, hi) = if new < anchor {
            (new, anchor)
        } else {
            (anchor, new)
        };
        self.selected_rows.clear();
        for i in lo..=hi {
            self.selected_rows.insert(i);
        }
        self.pending_scroll = Some(new);
        self.selection_cursor = Some(new);
    }

    /// Extend the selection to the clicked visible row (shift+click).
    ///
    /// Mirrors [`Self::extend_selection`]: the anchor is the fixed end and the
    /// clicked row the moving end, and the range is rebuilt rather than only added
    /// to — so clicking closer to the anchor shrinks the selection, and a stale
    /// anchor can never expand it past the last visible row.
    fn extend_selection_to(&mut self, row: usize) {
        let len = self.model.read_recover().filtered.len();
        if len == 0 {
            return;
        }
        let max = len.saturating_sub(1);
        let clicked = row.min(max);
        // Without a stored anchor (startup, or right after a filter change) the
        // range starts at the clicked row.
        let anchor = self
            .selection_anchor
            .or(self.selection_cursor)
            .unwrap_or(clicked)
            .min(max);
        let (lo, hi) = if clicked < anchor {
            (clicked, anchor)
        } else {
            (anchor, clicked)
        };
        self.selected_rows.clear();
        for i in lo..=hi {
            self.selected_rows.insert(i);
        }
        self.selection_anchor = Some(anchor);
        self.selection_cursor = Some(clicked);
        self.status = tr!("status_shift_click", { n: &self.selected_rows.len().to_string() });
    }

    fn adjust_table_font_size(&mut self, delta: f32) {
        self.cfg.view.font_size = adjusted_table_font_size(self.cfg.view.font_size, delta);
    }

    fn reset_table_font_size(&mut self) {
        self.cfg.view.font_size = Config::default().view.font_size;
    }

    /// Recompute caches for highlight palette & tokens only when source data changed.
    fn refresh_highlight_caches(&mut self) {
        // Palette changes are rare, but comparing the raw configuration is
        // necessary: a user may replace one color with another while keeping
        // the same number of palette entries.
        let palette_raw = &self.cfg.colors.highlights;
        if self.cached_highlight_palette_raw != *palette_raw {
            self.cached_highlight_palette = palette_raw.iter().map(|s| parse_color(s)).collect();
            self.cached_highlight_palette_raw = palette_raw.clone();
        }

        // Token caches: only invalidate when the raw filter text changes.
        let hl_raw = if self.ui.highlight_on {
            self.ui.highlight.as_str()
        } else {
            ""
        };
        let f_raw = if self.ui.find_on {
            self.ui.find.as_str()
        } else {
            ""
        };
        if self.cached_highlight_raw.as_str() != hl_raw {
            self.cached_highlight_tokens = if hl_raw.is_empty() {
                vec![]
            } else {
                FilterSpec::tokens(hl_raw)
            };
            self.cached_highlight_raw = hl_raw.to_string();
        }
        if self.cached_find_raw.as_str() != f_raw {
            self.cached_find_tokens = if f_raw.is_empty() {
                vec![]
            } else {
                FilterSpec::tokens(f_raw)
            };
            self.cached_find_raw = f_raw.to_string();
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, KeyboardShortcut, Modifiers};

        let cmd = Modifiers::COMMAND;
        let shortcut = |key| KeyboardShortcut::new(cmd, key);

        // egui/winit deliver Ctrl/Cmd+C as a semantic egui::Event::Copy, not a
        // Key::C press — so matching a Key::C keyboard shortcut never fires on the
        // real app (notably on Windows). Detect the Copy event instead.
        let copy_event = ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));

        // When a text field is focused, let it keep its own editing shortcuts
        // (copy/cut/paste, arrows, etc.); row/table shortcuts below don't fire.
        if ctx.egui_wants_keyboard_input() {
            return;
        }

        // No field focused: Ctrl/Cmd+C copies the selected log row(s). (Clicking a
        // row clears field focus, so the common "select row → copy" path lands
        // here.)
        if copy_event {
            if !self.selected_rows.is_empty() {
                self.copy_selected_row();
            }
            return;
        }

        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::S))) {
            self.save_filtered();
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::Equals))) {
            self.adjust_table_font_size(1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::Minus))) {
            self.adjust_table_font_size(-1.0);
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::Num0))) {
            self.reset_table_font_size();
            return;
        }

        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::F2))) {
            self.toggle_selected_bookmark();
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2)) {
            self.jump_bookmark(false);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3)) {
            self.jump_bookmark(true);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
            self.page_selected_row(false);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
            self.page_selected_row(true);
            return;
        }
        // ArrowUp/ArrowDown: move selection by 1 row; Shift extends the range.
        // Two separate consume_key calls are needed — consume_key does an EXACT
        // modifier match, so NONE only fires without Shift and SHIFT only fires
        // with Shift. Reading the modifier first then consuming with NONE is wrong
        // because the consume always returns false when Shift is actually held.
        {
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowUp)) {
                self.extend_selection(-1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.move_selected_row(-1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::ArrowDown)) {
                self.extend_selection(1);
                return;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.move_selected_row(1);
            }
        }
    }

    fn jump_bookmark(&mut self, forward: bool) {
        let m = self.model.read_recover();
        if m.filtered.is_empty() {
            return;
        }
        let cur = self
            .selection_cursor
            .or(self.selection_anchor)
            .unwrap_or(0)
            .min(m.filtered.len().saturating_sub(1));
        let indices: Vec<usize> = (0..m.filtered.len())
            .filter(|&i| m.bookmarks.contains(&m.filtered[i]))
            .collect();
        if indices.is_empty() {
            return;
        }
        let next = if forward {
            indices
                .iter()
                .find(|&&i| i > cur)
                .copied()
                .or_else(|| indices.first().copied())
        } else {
            indices
                .iter()
                .rev()
                .find(|&&i| i < cur)
                .copied()
                .or_else(|| indices.last().copied())
        };
        if let Some(n) = next {
            self.selected_rows.clear();
            self.selected_rows.insert(n);
            self.pending_scroll = Some(n);
            self.selection_anchor = Some(n);
            self.selection_cursor = Some(n);
        }
    }

    /// Build a sorted Vec of (label, count) pairs for a picker column.
    /// Called only when the cached list is stale, not per frame.
    fn build_sorted_options(model: &Model, col: PickerCol) -> Vec<(String, usize)> {
        let mut v = match col {
            PickerCol::Pid => model
                .pid_counts
                .iter()
                .map(|(k, &c)| (k.clone(), c))
                .collect::<Vec<_>>(),
            PickerCol::Tid => model
                .tid_counts
                .iter()
                .map(|(k, &c)| (k.clone(), c))
                .collect(),
            PickerCol::Tag => model
                .tag_counts
                .iter()
                .map(|(k, &c)| (k.clone(), c))
                .collect(),
            PickerCol::Level => {
                let labels = ['V', 'D', 'I', 'W', 'E', 'F'];
                labels
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| model.level_counts[i] > 0)
                    .map(|(i, &lb)| (lb.to_string(), model.level_counts[i]))
                    .collect()
            }
        };
        match col {
            PickerCol::Level => {}
            _ => v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0))),
        }
        v
    }

    fn render_picker(&mut self, ctx: &egui::Context) {
        let Some(picker) = self.ui.picker.clone() else {
            return;
        };

        // Build/reuse cached option list (sorted by count desc, then key).
        // The sorted list invalidates only when the picker column changes or new
        // entries were appended (entries.len() differs). This avoids a full
        // clone+sort per frame while the picker is open.
        {
            let m = self.model.read_recover();
            let entries_len = m.entries.len();
            if self.cached_picker_col != Some(picker.col)
                || self.cached_picker_entries_len != entries_len
            {
                self.cached_picker_options = Self::build_sorted_options(&m, picker.col);
                self.cached_picker_col = Some(picker.col);
                self.cached_picker_entries_len = entries_len;
            }
        }
        let options: Vec<(String, usize)> = self.cached_picker_options.clone();

        let (title, current_selected) =
            {
                match picker.col {
                    PickerCol::Pid => {
                        let sel =
                            self.ui.allowed_pids.clone().unwrap_or_else(|| {
                                options.iter().map(|(k, _)| k.clone()).collect()
                            });
                        (tr!("filter_pid"), sel)
                    }
                    PickerCol::Tid => {
                        let sel =
                            self.ui.allowed_tids.clone().unwrap_or_else(|| {
                                options.iter().map(|(k, _)| k.clone()).collect()
                            });
                        (tr!("filter_thread"), sel)
                    }
                    PickerCol::Tag => {
                        let sel =
                            self.ui.allowed_tags.clone().unwrap_or_else(|| {
                                options.iter().map(|(k, _)| k.clone()).collect()
                            });
                        (tr!("filter_tag"), sel)
                    }
                    PickerCol::Level => {
                        let masks = crate::model::LEVEL_MASKS;
                        let labels = ['V', 'D', 'I', 'W', 'E', 'F'];
                        let current_mask = self.ui.allowed_levels.unwrap_or(LevelMask::ALL);
                        let sel: std::collections::HashSet<String> = (0..6)
                            .filter(|&i| current_mask.contains(masks[i]))
                            .map(|i| labels[i].to_string())
                            .collect();
                        (tr!("filter_lv"), sel)
                    }
                }
            };

        // Draw the popup as a floating Area.
        let mut selected = current_selected;
        let mut search = picker.search.clone();
        let mut close = false;
        let mut changed = false;

        let area_resp = egui::Area::new(egui::Id::new("column_picker"))
            .order(egui::Order::Foreground)
            .fixed_pos(picker.anchor + egui::vec2(0.0, 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(240.0);
                    ui.set_max_width(320.0);
                    ui.horizontal(|ui| {
                        ui.strong(title);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("✕").on_hover_text(tr!("close")).clicked() {
                                close = true;
                            }
                        });
                    });
                    ui.separator();

                    ui.horizontal(|ui| {
                        ui.label("🔍");
                        ui.add(
                            egui::TextEdit::singleline(&mut search)
                                .font(egui::FontId::new(13.0, egui::FontFamily::Monospace))
                                .desired_width(f32::INFINITY),
                        );
                    });

                    ui.horizontal(|ui| {
                        if ui.small_button(tr!("select_all")).clicked() {
                            selected = options.iter().map(|(k, _)| k.clone()).collect();
                            changed = true;
                        }
                        if ui.small_button(tr!("clear")).clicked() {
                            selected.clear();
                            changed = true;
                        }
                        if ui
                            .small_button(tr!("reset"))
                            .on_hover_text(tr!("reset_hover"))
                            .clicked()
                        {
                            match picker.col {
                                PickerCol::Pid => self.ui.allowed_pids = None,
                                PickerCol::Tid => self.ui.allowed_tids = None,
                                PickerCol::Tag => {
                                    self.ui.allowed_tags = None;
                                    self.ui.disallowed_tags.clear();
                                }
                                PickerCol::Level => self.ui.allowed_levels = None,
                            }
                            close = true;
                            self.notify_filter();
                        }
                    });
                    ui.separator();

                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            let search_lower = search.to_lowercase();
                            for (val, cnt) in &options {
                                if !search_lower.is_empty()
                                    && !val.to_lowercase().contains(&search_lower)
                                {
                                    continue;
                                }
                                let mut on = selected.contains(val);
                                let label = format!("{val}    ({cnt})");
                                if ui.checkbox(&mut on, label).changed() {
                                    if on {
                                        selected.insert(val.clone());
                                    } else {
                                        selected.remove(val);
                                    }
                                    changed = true;
                                }
                            }
                        });
                });
            });

        // Persist picker search text; clear the just-opened guard after the
        // first frame so subsequent outside-clicks close the panel normally.
        if let Some(p) = self.ui.picker.as_mut() {
            p.search = search;
            p.just_opened = false;
        }

        // If user clicked outside the picker, close it — but not on the very
        // frame it opened (the opening click itself lands outside the panel).
        let clicked_outside = !picker.just_opened
            && ctx.input(|i| i.pointer.any_click())
            && !area_resp
                .response
                .rect
                .contains(ctx.input(|i| i.pointer.interact_pos().unwrap_or(egui::Pos2::ZERO)));
        if clicked_outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }

        // Apply changes to filter state.
        if changed {
            match picker.col {
                PickerCol::Pid => self.ui.allowed_pids = Some(selected.clone()),
                PickerCol::Tid => self.ui.allowed_tids = Some(selected.clone()),
                PickerCol::Tag => {
                    // Keep disallowed_tags in sync: anything visible in the picker
                    // but not selected is explicitly excluded.
                    self.ui.disallowed_tags = options
                        .iter()
                        .map(|(k, _)| k.clone())
                        .filter(|k| !selected.contains(k))
                        .collect();
                    self.ui.allowed_tags = Some(selected.clone());
                }
                PickerCol::Level => {
                    self.ui.allowed_levels = level_mask_from_selection(&selected);
                }
            }
            self.notify_filter();
        }

        if close {
            self.ui.picker = None;
        }
    }
}

fn apply_theme(ctx: &egui::Context, theme: &str) {
    if theme == "dark" {
        ctx.set_theme(egui::Theme::Dark);
    } else {
        ctx.set_theme(egui::Theme::Light);
    }
}

fn tune_table_visuals(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.visuals.widgets.hovered.expansion = 0.0;
        style.interaction.selectable_labels = false;
    });
}

fn init_i18n() {
    let en = include_str!("../assets/i18n/en-US.egl");
    let zh = include_str!("../assets/i18n/zh-CN.egl");
    egui_i18n::set_fallback("en-US");
    egui_i18n::load_translations_from_text("en-US", en).unwrap();
    egui_i18n::load_translations_from_text("zh-CN", zh).unwrap();
}

fn resolve_startup_lang(stored: &str) {
    let code = match stored {
        "zh" => "zh-CN",
        "en" => "en-US",
        _ => {
            let loc = sys_locale::get_locale()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if loc.starts_with("zh") {
                "zh-CN"
            } else {
                "en-US"
            }
        }
    };
    egui_i18n::set_language(code);
}

fn open_dir(path: &std::path::Path) {
    #[cfg(target_os = "windows")]
    let opener = "explorer";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let opener = "xdg-open";
    let _ = std::process::Command::new(opener).arg(path).spawn();
}

/// Hide Windows' canonical-path prefix in labels only. Keep the original
/// PathBuf for filesystem calls, including long paths and network shares.
fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    {
        if let Some(tail) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{tail}");
        }
        if let Some(tail) = text.strip_prefix(r"\\?\") {
            let bytes = tail.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return tail.to_owned();
            }
        }
    }
    text
}

fn fit_middle(ui: &egui::Ui, s: &str, max_width: f32) -> String {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let width = |t: &str| -> f32 {
        ui.painter()
            .layout_no_wrap(t.to_string(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    };
    if width(s) <= max_width {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let join = |keep: usize| -> String {
        let head_len = keep.div_ceil(2);
        let tail_len = keep - head_len;
        let head: String = chars[..head_len].iter().collect();
        let tail: String = chars[chars.len() - tail_len..].iter().collect();
        format!("{head}…{tail}")
    };
    let (mut lo, mut hi, mut best) = (0usize, chars.len().saturating_sub(1), String::from("…"));
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let cand = join(mid);
        if width(&cand) <= max_width {
            best = cand;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best
}

fn level_color(lv: LevelMask, colors: &[Color32; 6]) -> Color32 {
    let idx = crate::model::level_index(lv).unwrap_or(0);
    colors[idx]
}

/// Parse the 6 level colors from Config into an array (once at startup).
fn parse_level_colors(cfg: &Config) -> [Color32; 6] {
    let masks = crate::model::LEVEL_MASKS;
    let strings: [&str; 6] = [
        &cfg.colors.level_v,
        &cfg.colors.level_d,
        &cfg.colors.level_i,
        &cfg.colors.level_w,
        &cfg.colors.level_e,
        &cfg.colors.level_f,
    ];
    let mut colors = [Color32::BLACK; 6];
    for (i, s) in strings.iter().enumerate() {
        colors[i] = parse_color(s);
    }
    // Keep unused binding for future-proofing — ensure masks aligns with strings.
    let _ = masks;
    colors
}

const EMPTY_SHORTCUT_TOP_PADDING_ROWS: usize = 3;

struct EmptyShortcutRow {
    tag: String,
    message: String,
}

fn empty_shortcut_rows() -> Vec<EmptyShortcutRow> {
    let rows = [
        (
            tr!("shortcut_file"),
            format!("Ctrl/Cmd+S - {}", tr!("sh_save")),
        ),
        (
            tr!("shortcut_bookmarks"),
            format!("Ctrl/Cmd+F2 - {}", tr!("sh_toggle_bookmark")),
        ),
        (
            tr!("shortcut_bookmarks"),
            format!("F2 - {}", tr!("sh_prev_bookmark")),
        ),
        (
            tr!("shortcut_bookmarks"),
            format!("F3 - {}", tr!("sh_next_bookmark")),
        ),
        (
            tr!("shortcut_line"),
            format!("Ctrl/Cmd+C - {}", tr!("sh_copy_selected")),
        ),
        (
            tr!("shortcut_line"),
            format!("PageUp / PageDown - {}", tr!("sh_page_up_down")),
        ),
        (
            tr!("shortcut_line"),
            format!(
                "{} - {}",
                tr!("sh_double_click_lbl"),
                tr!("sh_double_click")
            ),
        ),
        (
            tr!("shortcut_line"),
            format!("{} - {}", tr!("sh_alt_click_lbl"), tr!("sh_alt_click")),
        ),
        (
            tr!("shortcut_font"),
            format!("Ctrl/Cmd+Plus / Ctrl/Cmd+Minus - {}", tr!("sh_font_size")),
        ),
        (
            tr!("shortcut_font"),
            format!("Ctrl/Cmd+0 - {}", tr!("sh_reset_font")),
        ),
    ];
    rows.into_iter()
        .map(|(tag, message)| EmptyShortcutRow { tag, message })
        .collect()
}

fn adjusted_table_font_size(current: f32, delta: f32) -> f32 {
    (current + delta).clamp(config::MIN_FONT_SIZE, config::MAX_FONT_SIZE)
}

/// The level filter for a picker selection.
///
/// `None` means "no level filter"; an *empty* mask would intersect no level at
/// all and hide every row, so an empty selection must map to `None` rather than
/// to `Some(LevelMask::empty())`.
fn level_mask_from_selection(selected: &HashSet<String>) -> Option<LevelMask> {
    let masks = crate::model::LEVEL_MASKS;
    let mut mask = LevelMask::empty();
    for (i, label) in ['V', 'D', 'I', 'W', 'E', 'F'].iter().enumerate() {
        if selected.contains(&label.to_string()) {
            mask |= masks[i];
        }
    }
    (!mask.is_empty()).then_some(mask)
}

/// Whether a page load failed because the file's content changed under the index.
fn page_load_saw_a_changed_file(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<paged_file::FileChangedError>())
}

fn clamp_filtered_row(row: usize, len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else {
        Some(row.min(len - 1))
    }
}

fn page_row(
    selected: Option<usize>,
    len: usize,
    visible_rows: usize,
    forward: bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = selected.unwrap_or(0).min(len - 1);
    let page = visible_rows.max(1);
    Some(if forward {
        current.saturating_add(page).min(len - 1)
    } else {
        current.saturating_sub(page)
    })
}

/// Surface changed diagnostics once, including the first snapshot and updates
/// to a partial line. Show the latest line, not the first warning forever.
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

/// Build a LayoutJob rendering `text` with highlight tokens as background spans
/// and find tokens as thin-underlined spans. All tokens are matched case-insensitively.
fn build_highlighted(
    text: &str,
    highlights: &[String],
    finds: &[String],
    fg: Color32,
    font: FontId,
    highlight_palette: &[Color32],
) -> LayoutJob {
    let mut job = LayoutJob::default();
    if text.is_empty() {
        return job;
    }
    // Fast path: no tokens → plain text, skip to_lowercase allocation.
    if highlights.is_empty() && finds.is_empty() {
        job.append(
            text,
            0.0,
            TextFormat {
                color: fg,
                font_id: font,
                ..Default::default()
            },
        );
        return job;
    }

    // Collect matches: (start, end, kind) where kind=Some(hi_index) = highlight, None = find-underline
    let mut hits: Vec<(usize, usize, Option<usize>)> = Vec::new();

    // Fast(er) path: when all tokens and text are pure ASCII, use byte-level
    // case folding with to_ascii_lowercase — zero allocation, unlike
    // text.to_lowercase() which allocates a new String every call.
    let all_ascii = text.is_ascii()
        && highlights.iter().all(|t| t.is_ascii())
        && finds.iter().all(|t| t.is_ascii());
    if all_ascii {
        let hay = text.as_bytes();
        for (ti, tok) in highlights.iter().enumerate() {
            if tok.is_empty() {
                continue;
            }
            let nee = tok.as_bytes();
            if nee.len() > hay.len() {
                continue;
            }
            'outer: for start in 0..=hay.len() - nee.len() {
                for (j, &nb) in nee.iter().enumerate() {
                    if hay[start + j].to_ascii_lowercase() != nb {
                        continue 'outer;
                    }
                }
                hits.push((start, start + nee.len(), Some(ti)));
            }
        }
        for tok in finds {
            if tok.is_empty() {
                continue;
            }
            let nee = tok.as_bytes();
            if nee.len() > hay.len() {
                continue;
            }
            'outer: for start in 0..=hay.len() - nee.len() {
                for (j, &nb) in nee.iter().enumerate() {
                    if hay[start + j].to_ascii_lowercase() != nb {
                        continue 'outer;
                    }
                }
                hits.push((start, start + nee.len(), None));
            }
        }
    } else {
        // Fallback: Unicode-correct case-insensitive search.
        // We search the *original* `text` char-by-char so that all byte offsets
        // we record are valid indices into `text` — unlike searching a
        // `text.to_lowercase()` copy, which can change byte lengths for
        // characters such as ẞ (3 bytes) → ß (2 bytes), making offsets from the
        // lowercased copy invalid when applied back to `text`.
        let all_tokens: Vec<(Option<usize>, &str)> = highlights
            .iter()
            .enumerate()
            .map(|(i, t)| (Some(i), t.as_str()))
            .chain(finds.iter().map(|t| (None, t.as_str())))
            .collect();

        for (kind, tok) in &all_tokens {
            if tok.is_empty() {
                continue;
            }
            // Collect the token's chars lowercased once.
            let tok_chars: Vec<char> = tok.chars().collect();
            let tok_char_count = tok_chars.len();
            // Slide a window of tok_char_count chars over text.
            // Use char_indices so we always have valid byte positions.
            let char_positions: Vec<(usize, char)> = text.char_indices().collect();
            let n = char_positions.len();
            if tok_char_count > n {
                continue;
            }
            let mut i = 0;
            while i + tok_char_count <= n {
                let matches = char_positions[i..i + tok_char_count]
                    .iter()
                    .zip(tok_chars.iter())
                    .all(|((_, tc), nc)| tc.to_lowercase().eq(nc.to_lowercase()));
                if matches {
                    let s = char_positions[i].0;
                    let e = if i + tok_char_count < n {
                        char_positions[i + tok_char_count].0
                    } else {
                        text.len()
                    };
                    hits.push((s, e, *kind));
                    // Advance past this match; always move at least 1 char.
                    i += tok_char_count.max(1);
                } else {
                    i += 1;
                }
            }
        }
    }

    hits.sort_by_key(|h| (h.0, h.1));

    // Merge overlaps: keep earliest-start, longest span; later hits inside get dropped.
    let mut merged: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for h in hits {
        if let Some(last) = merged.last_mut() {
            if h.0 < last.1 {
                if h.1 > last.1 {
                    last.1 = h.1;
                }
                continue;
            }
        }
        merged.push(h);
    }

    let base = TextFormat {
        color: fg,
        font_id: font.clone(),
        ..Default::default()
    };
    let mut cursor = 0;
    for (s, e, kind) in merged {
        if s > cursor {
            job.append(&text[cursor..s], 0.0, base.clone());
        }
        let mut fmt = base.clone();
        match kind {
            Some(hi) if !highlight_palette.is_empty() => {
                let bg = highlight_palette[hi % highlight_palette.len()];
                fmt.background = bg;
                let lum = bg.r() as u32 * 299 + bg.g() as u32 * 587 + bg.b() as u32 * 114;
                fmt.color = if lum > 128_000 {
                    Color32::BLACK
                } else {
                    Color32::WHITE
                };
            }
            // Find matches get a thin underline to mark the matched substring.
            _ => {
                fmt.underline = egui::Stroke::new(0.5, fg);
            }
        }
        job.append(&text[s..e], 0.0, fmt);
        cursor = e;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, base);
    }
    job
}

impl Drop for App {
    fn drop(&mut self) {
        self.source_epoch.fetch_add(1, Ordering::AcqRel);
        self.preview_rx = None;
        // Session::drop only requests termination; final disk cleanup runs off
        // the UI thread. Normal window close waits for recording.finished first.
        self.session = None;
        self.recording = None;
        self.previous_recordings.clear();
        self.recording_directory = None;
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Collect even already-finished errors before deciding whether native
        // close is safe; otherwise the error dialog is bypassed entirely.
        self.poll_recording();
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_ready {
            let unfinished = self
                .recording
                .as_ref()
                .is_some_and(|r| !r.finished.load(Ordering::Acquire))
                || self
                    .previous_recordings
                    .iter()
                    .any(|r| !r.finished.load(Ordering::Acquire));
            if self.exit_recording_error.is_none() {
                self.exit_recording_error = self
                    .recording
                    .iter()
                    .chain(&self.previous_recordings)
                    .find_map(|r| r.error.lock_recover().clone());
            }
            if unfinished || self.save_result_rx.is_some() || self.exit_recording_error.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.closing = true;
                self.stop_session();
            }
        }
        // Capture window inner size each frame so we can persist it on exit.
        self.last_window_size = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());

        // Poll background save result.
        if let Some(rx) = &self.save_result_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.save_result_rx = None;
                    if let SaveOutcome::FileChanged(reason) = outcome {
                        // The destination was left untouched by the failed
                        // export. Rebuild the view on the new file; the user
                        // re-runs the export against the rebuilt index.
                        if self.paged.is_some() {
                            self.recover_paged_after_file_change(&reason);
                        } else {
                            self.status = tr!("status_save_failed", { e: &reason });
                        }
                    } else {
                        self.status = match outcome {
                            SaveOutcome::Saved { rows, path } => tr!(
                                "status_saved",
                                { n: &rows.to_string(), path: &path.display().to_string() }
                            ),
                            SaveOutcome::Interrupted { rows, path } => tr!(
                                "status_saved_incomplete",
                                { n: &rows.to_string(), path: &path.display().to_string() }
                            ),
                            SaveOutcome::FileChanged(_) => unreachable!(),
                            SaveOutcome::Failed(e) => tr!("status_save_failed", { e: &e }),
                        };
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    // The save thread dropped its sender without sending a result
                    // (it panicked). Surface a failure rather than spin forever
                    // treating it as "in progress".
                    self.status = tr!("status_save_failed", { e: &"save thread terminated unexpectedly".to_string() });
                    self.save_result_rx = None;
                }
            }
        }

        self.poll_device_refresh();
        self.poll_paged();

        // A followed file was rotated/truncated: reload it from scratch. Taken
        // before other work so the fresh epoch is in place for this frame.
        let reload = self.reload_request.lock_recover().take();
        if let Some((path, req_epoch)) = reload {
            // Only reload if it's still the file we're viewing (guards against a
            // stale request landing after the user opened something else) AND
            // the load that raised it hasn't been superseded (a newer open or a
            // clear bumped the epoch, so the request is stale and must not
            // re-open the old file over the new model).
            let still_current = self
                .model
                .read_recover()
                .file_path
                .as_ref()
                .is_some_and(|p| p == &path);
            let still_current_epoch = req_epoch == self.source_epoch.load(Ordering::Acquire);
            if still_current && still_current_epoch {
                if let Err(e) = self.reload_followed_file(&path) {
                    self.status = tr!("status_failed_open", { e: &format!("{}", e) });
                }
            }
        }

        // Report a log that reached its memory budget: recording has stopped until
        // the user clears the table. Without this the frozen table would be
        // indistinguishable from a device that simply went quiet.
        if self.recording_full.load(Ordering::Relaxed) {
            if !self.record_full_reported {
                self.record_full_reported = true;
                self.status = tr!("status_log_full");
            }
        } else {
            self.record_full_reported = false;
        }

        // Autosave the settings. They used to be written only on a clean exit, so a
        // crash silently dropped every change made during the session. Serializing
        // is cheap and only a real change is written.
        if self.autosave_config {
            let now = std::time::Instant::now();
            if now >= self.next_config_save {
                self.sync_config_from_view();
                self.next_config_save = now + Duration::from_secs(5);
                let current = toml::to_string(&self.cfg).unwrap_or_default();
                if current != self.last_saved_config && config::save(&self.cfg).is_ok() {
                    self.last_saved_config = current;
                }
            }
            ctx.request_repaint_after(self.next_config_save.saturating_duration_since(now));
        }

        // Surface a truncated file load (mid-stream read error) once.
        if let Some(msg) = self.load_error.lock_recover().take() {
            self.status = tr!("status_load_truncated", { e: &msg });
        }

        // EOF is not process exit. Poll without blocking, including while idle,
        // so a quiet or stderr-only command remains stoppable and its eventual
        // exit is noticed without mouse/keyboard activity.
        let session_done = if let Some(session) = self.session.as_mut() {
            ctx.request_repaint_after(Duration::from_millis(100));
            match session.try_reap() {
                Ok(done) => done,
                Err(e) => {
                    self.stop_session();
                    self.status = tr!("status_dev_read_failed", { tool: self.transport.binary(), e: &e.to_string() });
                    false
                }
            }
        } else {
            false
        };
        // While the session runs, surface new stderr as a live notice: the
        // hilogcat fallback warning and device diagnostics must not wait for
        // the stream to end to be seen.
        if !session_done {
            if let Some(session) = self.session.as_ref() {
                let err = session.stderr_text();
                if let Some(notice) = next_stderr_notice(&err, &mut self.session_stderr_notified) {
                    self.status = tr!("status_dev_notice", { e: &notice });
                }
            }
        }
        if session_done {
            let s = self.session.take().expect("completed session exists");
            let err = s.stderr_text();
            // A failed read and a finished stream both just stop producing bytes,
            // so report the recorded I/O error distinctly when there is one
            // instead of calling every stop an ordinary "session ended".
            self.status = match s.read_error_text() {
                Some(read_err) => {
                    tr!("status_dev_read_failed", { tool: self.transport.binary(), e: &read_err })
                }
                None if err.is_empty() => {
                    tr!("status_dev_ended", { tool: self.transport.binary() })
                }
                None => tr!("status_dev_ended_err", { tool: self.transport.binary(), e: &err }),
            };
        }

        if self.closing {
            let finished = self
                .recording
                .as_ref()
                .is_none_or(|r| r.finished.load(Ordering::Acquire))
                && self
                    .previous_recordings
                    .iter()
                    .all(|r| r.finished.load(Ordering::Acquire));
            if self.exit_recording_error.is_none() {
                self.exit_recording_error = self
                    .recording
                    .iter()
                    .chain(&self.previous_recordings)
                    .find_map(|r| r.error.lock_recover().clone());
            }
            let saving = self.save_result_rx.is_some();
            if finished && !saving && self.exit_recording_error.is_none() {
                self.close_ready = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                // Normal shutdown finishes in the background without a dialog: the
                // pending recording flush and any export simply complete, then the
                // window closes. Only an actual write failure needs a user decision.
                if let Some(error) = &self.exit_recording_error {
                    egui::Window::new(tr!("close"))
                        .collapsible(false)
                        .show(&ctx, |ui| {
                            ui.label(error);
                            if ui
                                .add_enabled(
                                    !saving,
                                    egui::Button::new(tr!("recording_force_exit")),
                                )
                                .clicked()
                            {
                                self.close_ready = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if ui.button(tr!("recording_cancel_exit")).clicked() {
                                self.closing = false;
                            }
                        });
                }
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.handle_shortcuts(&ctx);
        self.ui_menu_bar(ui);
        self.ui_options_panel(ui);
        self.ui_status_bar(ui);
        self.ui_indicator(ui);
        self.ui_table(ui);
        // Column picker popup (Excel-style) — an Area, shown on the context.
        self.render_picker(&ctx);

        // Drag-drop
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(first) = dropped.into_iter().find_map(|f| f.path) {
            if let Err(e) = self.open_file(&first) {
                self.status = tr!("status_failed_open_dropped", { e: &format!("{}", e) });
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.sync_config_from_view();
        // On exit there's no UI left to surface a status, but a failed save
        // silently loses the user's window size / filters / column widths /
        // recent files. Log it so it's at least diagnosable rather than invisible.
        if let Err(e) = config::save(&self.cfg) {
            eprintln!("logfilter: failed to save config on exit: {e}");
        }
    }
}

impl App {
    fn sync_config_from_view(&mut self) {
        self.ui.write_back(&mut self.cfg);
        if let Some(size) = self.last_window_size {
            self.cfg.window.width = size.x;
            self.cfg.window.height = size.y;
        }
        self.cfg.view.columns = self.cached_col_widths;
        self.cfg.device.selected_cmd = self.selected_cmd.clone();
        self.cfg.device.selected_device = self.selected_device.clone();
        self.cfg.device.transport = self.transport;
    }

    fn ui_menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Menu bar — File · Format · View · Encoding
        let mut recent_open: Option<PathBuf> = None;
        // Set when the Encoding menu changes value; handled after the menu closure
        // to re-decode the currently open file (can't call open_file mid-borrow).
        let mut encoding_changed = false;
        egui::Panel::top("menu_bar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button(tr!("m_file"), |ui| {
                    if ui.button(tr!("open")).clicked() {
                        if let Some(path) = rfd::FileDialog::new().pick_file() {
                            if let Err(e) = self.open_file(&path) {
                                self.status = tr!("status_failed_open", { e: &format!("{}", e) });
                            }
                        }
                        ui.close();
                    }
                    let mut recent_open_now = false;
                    ui.menu_button(tr!("recent"), |ui| {
                        recent_open_now = true;
                        // Prune entries whose file no longer exists so the list
                        // doesn't accumulate dead links.
                        //
                        // Only when the submenu opens. This is one `exists()`
                        // per entry, and it ran on every repaint while the menu
                        // was on screen — around 600 `stat` calls a second at
                        // 60 fps. On a path into an unmounted network share or
                        // an unplugged drive, `exists()` blocks until the kernel
                        // gives up, so the window froze for as long as the
                        // pointer rested on the one menu whose whole purpose is
                        // to list such paths.
                        if !self.recent_menu_open {
                            config::prune_missing_recent(&mut self.cfg);
                        }
                        if self.cfg.recent.files.is_empty() {
                            ui.label(tr!("recent_empty"));
                        }
                        // Borrowed, not cloned: this used to copy up to ten
                        // PathBufs per frame.
                        for p in &self.cfg.recent.files {
                            if ui.button(p.display().to_string()).clicked() {
                                recent_open = Some(p.clone());
                                ui.close();
                            }
                        }
                    });
                    self.recent_menu_open = recent_open_now;
                    ui.separator();
                    if ui.button(tr!("save_filtered")).clicked() {
                        self.save_filtered();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(tr!("exit")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });

                ui.menu_button(tr!("m_format"), |ui| {
                    // ── Font submenu: lists imported fonts ────────────────
                    ui.menu_button(tr!("font"), |ui| {
                        ui.set_min_width(220.0);
                        if let Some(dir) = config::fonts_dir() {
                            // Clearly-a-button shortcut to the fonts folder so the
                            // user can drop .ttf files in without leaving the app.
                            if ui.button(tr!("open_folder")).clicked() {
                                let _ = std::fs::create_dir_all(&dir);
                                open_dir(&dir);
                                ui.close();
                            }
                            ui.separator();

                            // No empty-state label: an empty folder simply shows
                            // Open-folder above and Default below with nothing
                            // listed between them.
                            egui::ScrollArea::vertical()
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    for (stem, name) in &self.user_font_stems {
                                        let sel = self.cfg.view.font == *stem;
                                        let label = name.to_string();
                                        let resp = ui.selectable_label(sel, label);
                                        if resp.clicked() && !sel {
                                            self.cfg.view.font = stem.clone();
                                            install_ui_font(
                                                &ctx,
                                                &self.cfg.view.font,
                                                &self.user_font_stems,
                                            );
                                            ui.close();
                                        }
                                    }
                                });

                            ui.separator();
                            // Default (bottom): no user font selected — the table
                            // falls back to the built-in Ubuntu-Light face, the
                            // same as the menu.
                            let is_default = self.cfg.view.font.is_empty();
                            if ui.selectable_label(is_default, tr!("default")).clicked()
                                && !is_default
                            {
                                self.cfg.view.font.clear();
                                install_ui_font(&ctx, &self.cfg.view.font, &self.user_font_stems);
                                ui.close();
                            }
                        } else {
                            ui.label(tr!("config_unavailable"));
                        }
                    });

                    // ── Size submenu: preset point sizes ──────────────────
                    ui.menu_button(tr!("size"), |ui| {
                        let presets = [13.0, 14.0, 15.0, 16.0, 17.0, 18.0];
                        for &p in &presets {
                            let sel = (self.cfg.view.font_size - p).abs() < 0.01;
                            if ui.selectable_label(sel, format!("{:.0} pt", p)).clicked() {
                                self.cfg.view.font_size = p;
                                ui.close();
                            }
                        }
                    });
                });

                ui.menu_button(tr!("m_view"), |ui| {
                    ui.menu_button(tr!("columns"), |ui| {
                        // Keep at least one column visible: when only one remains,
                        // disable its checkbox so it can't be unchecked (hiding
                        // every column leaves an empty, dead-looking table).
                        let only_one = self.ui.visible_column_count() == 1;
                        ui.add_enabled(
                            !(only_one && self.ui.col_bookmark),
                            egui::Checkbox::new(&mut self.ui.col_bookmark, tr!("col_mark")),
                        )
                        .on_hover_text(tr!("col_mark_hover"));
                        ui.add_enabled(
                            !(only_one && self.ui.col_line),
                            egui::Checkbox::new(&mut self.ui.col_line, tr!("col_line")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_date),
                            egui::Checkbox::new(&mut self.ui.col_date, tr!("col_date")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_time),
                            egui::Checkbox::new(&mut self.ui.col_time, tr!("col_time")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_loglv),
                            egui::Checkbox::new(&mut self.ui.col_loglv, tr!("col_lv")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_pid),
                            egui::Checkbox::new(&mut self.ui.col_pid, tr!("col_pid")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_thread),
                            egui::Checkbox::new(&mut self.ui.col_thread, tr!("col_thread")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_uid),
                            egui::Checkbox::new(&mut self.ui.col_uid, tr!("col_uid")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_tag),
                            egui::Checkbox::new(&mut self.ui.col_tag, tr!("col_tag")),
                        );
                        ui.add_enabled(
                            !(only_one && self.ui.col_message),
                            egui::Checkbox::new(&mut self.ui.col_message, tr!("col_msg")),
                        );
                        ui.separator();
                        if ui.button(tr!("show_all")).clicked() {
                            self.ui.col_bookmark = true;
                            self.ui.col_line = true;
                            self.ui.col_date = true;
                            self.ui.col_time = true;
                            self.ui.col_loglv = true;
                            self.ui.col_pid = true;
                            self.ui.col_thread = true;
                            self.ui.col_uid = true;
                            self.ui.col_tag = true;
                            self.ui.col_message = true;
                            ui.close();
                        }
                    });
                    ui.menu_button(tr!("language"), |ui| {
                        let cur = self.cfg.view.lang.clone();
                        let opts: [(String, &str); 3] = [
                            (tr!("lang_auto"), "auto"),
                            (tr!("lang_en"), "en"),
                            (tr!("lang_zh"), "zh"),
                        ];
                        for (label, code) in &opts {
                            if ui.selectable_label(cur == *code, label.as_str()).clicked() {
                                self.set_lang(code);
                                ui.close();
                            }
                        }
                    });
                    ui.menu_button(tr!("theme"), |ui| {
                        let cur = self.cfg.view.theme.clone();
                        let opts: [(&str, &str); 2] =
                            [("theme_light", "light"), ("theme_dark", "dark")];
                        for (label_key, value) in &opts {
                            if ui.selectable_label(cur == *value, tr!(label_key)).clicked() {
                                self.switch_theme(&ctx, value);
                                ui.close();
                            }
                        }
                    });
                });

                ui.menu_button(tr!("m_encoding"), |ui| {
                    for (label, value) in [(tr!("local"), "local"), ("UTF-8".to_string(), "utf-8")]
                    {
                        let selected = self.ui.encoding == value;
                        if ui.selectable_label(selected, label).clicked() {
                            if self.ui.encoding != value {
                                self.ui.encoding = value.into();
                                encoding_changed = true;
                            }
                            ui.close();
                        }
                    }
                });

                ui.menu_button(tr!("m_help"), |ui| {
                    if ui.link("LogFilter").clicked() {
                        ui.ctx().open_url(egui::OpenUrl {
                            url: "https://github.com/laomou/LogFilter".into(),
                            new_tab: true,
                        });
                        ui.close();
                    }
                });
            });
        });
        if let Some(p) = recent_open {
            if let Err(e) = self.open_file(&p) {
                self.status = tr!("status_failed_open", { e: &format!("{}", e) });
            }
        }
        // Re-decode the open file under the newly chosen encoding. open_file keeps
        // the column filters for the same path, so only the decoding changes.
        if encoding_changed {
            let current = self.model.read_recover().file_path.clone();
            if let Some(p) = current {
                if let Err(e) = self.open_file(&p) {
                    self.status = tr!("status_failed_open", { e: &format!("{}", e) });
                }
            }
        }
    }

    fn ui_options_panel(&mut self, ui: &mut egui::Ui) {
        // Option panel — 3 rows:
        //   Row 1: 🔍 Find (fills width)
        //   Row 2: Remove (half) · Highlight (half)
        //   Row 3: adb toolbar · Goto · Auto-scroll
        let ctx = ui.ctx().clone();
        let mut dirty = false;
        let mut goto_target: Option<usize> = None;
        egui::Panel::top("options").show(ui, |ui| {
            // Row 1: Find
            ui.horizontal(|ui| {
                dirty |= ui.checkbox(&mut self.ui.find_on, tr!("find")).changed();
                let w = (ui.available_width() - 8.0).max(200.0);
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.ui.find)
                        .id(egui::Id::new("filter_find_edit"))
                        .font(egui::FontId::new(13.0, egui::FontFamily::Monospace))
                        .desired_width(w),
                );
                dirty |= r.changed();
            });

            // Row 2: Remove | Highlight | Bookmarks-only, all on one line.
            // Bookmarks-only is right-anchored, so egui reserves exactly its
            // natural size — it can never be clipped, at any font size / locale,
            // with no manual width math — while the two inputs fill the space to
            // its left.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    dirty |= ui
                        .checkbox(&mut self.ui.bookmarks_only, tr!("bookmarks_only"))
                        .on_hover_text(tr!("bookmarks_only_hover"))
                        .changed();
                    ui.separator();
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let text_w = (ui.available_width() / 2.0 - 100.0).max(120.0);
                        dirty |= ui.checkbox(&mut self.ui.remove_on, tr!("remove")).changed();
                        dirty |= ui
                            .add(
                                egui::TextEdit::singleline(&mut self.ui.remove)
                                    .font(egui::FontId::new(13.0, egui::FontFamily::Monospace))
                                    .desired_width(text_w),
                            )
                            .changed();
                        ui.separator();
                        // Highlight is purely visual — it must NOT feed
                        // `dirty`/notify_filter (that clears the row selection and
                        // forces a full refilter); refresh_highlight_caches() picks
                        // up the new tokens every frame on its own.
                        ui.checkbox(&mut self.ui.highlight_on, tr!("highlight"));
                        // Fill the rest so there's no dead space before the
                        // right-anchored Bookmarks-only checkbox.
                        ui.add(
                            egui::TextEdit::singleline(&mut self.ui.highlight)
                                .id(egui::Id::new("filter_highlight_edit"))
                                .font(egui::FontId::new(13.0, egui::FontFamily::Monospace))
                                .desired_width(ui.available_width()),
                        );
                    });
                });
            });

            // Row 3: transport + adb/hdc toolbar + Goto + Auto-scroll
            ui.horizontal_wrapped(|ui| {
                let running = self.session.is_some();
                // Transport picker: adb (Android) vs hdc (HarmonyOS). Switching
                // changes the binary, the device-list command, and the -s/-t flag.
                let mut new_transport = self.transport;
                egui::ComboBox::from_id_salt("transport")
                    .selected_text(self.transport.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut new_transport,
                            Transport::Adb,
                            Transport::Adb.label(),
                        );
                        ui.selectable_value(
                            &mut new_transport,
                            Transport::Hdc,
                            Transport::Hdc.label(),
                        );
                    });
                if new_transport != self.transport {
                    self.transport = new_transport;
                    // Devices/keys differ per backend — drop the stale selection
                    // and re-probe with the new transport's list command.
                    self.selected_device.clear();
                    self.devices.clear();
                    // Also switch the command to one for the new backend (e.g.
                    // hilog for HarmonyOS) instead of leaving a logcat command
                    // selected that hdc can't run.
                    let new_cmds = self.cfg.device.commands(new_transport);
                    if !new_cmds.iter().any(|c| c == &self.selected_cmd) {
                        self.selected_cmd = new_cmds.first().cloned().unwrap_or_default();
                    }
                    self.refresh_devices(ctx.clone());
                }
                ui.separator();
                let cmds = self.cfg.device.commands(self.transport).to_vec();
                ui.label(tr!("cmd"));
                egui::ComboBox::from_id_salt("cmd")
                    .selected_text(transport::display_command(&self.selected_cmd).as_ref())
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for c in &cmds {
                            ui.selectable_value(
                                &mut self.selected_cmd,
                                c.clone(),
                                transport::display_command(c).into_owned(),
                            );
                        }
                    });
                ui.label(tr!("device"));
                let devices = self.devices.clone();
                egui::ComboBox::from_id_salt("device")
                    .selected_text(if self.selected_device.is_empty() {
                        tr!("device_any")
                    } else {
                        self.selected_device.clone()
                    })
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.selected_device,
                            String::new(),
                            tr!("device_any"),
                        );
                        for d in &devices {
                            ui.selectable_value(&mut self.selected_device, d.clone(), d);
                        }
                    });
                let refreshing_devices = self.device_refresh.is_some();
                if ui
                    .add_enabled(!refreshing_devices, egui::Button::new("↻"))
                    .on_hover_text(tr!("refresh_devices"))
                    .clicked()
                {
                    self.refresh_devices(ctx.clone());
                }
                ui.separator();
                if ui
                    .button(if running { tr!("restart") } else { tr!("run") })
                    .clicked()
                {
                    self.run_session();
                }
                let paused = self
                    .recording
                    .as_ref()
                    .map(|r| r.paused.load(Ordering::Relaxed))
                    .unwrap_or_else(|| self.session.as_ref().is_some_and(|s| s.is_paused()));
                let pause_label = if paused { tr!("resume") } else { tr!("pause") };
                if ui
                    .add_enabled(
                        running || self.recording.is_some(),
                        egui::Button::new(pause_label),
                    )
                    .clicked()
                {
                    self.toggle_pause();
                }
                if ui
                    .add_enabled(running, egui::Button::new(tr!("stop")))
                    .clicked()
                {
                    self.stop_session();
                }
                if ui.button(tr!("clear")).clicked() {
                    self.clear();
                }
                ui.separator();
                ui.label(tr!("goto"));
                let goto_resp =
                    ui.add(egui::TextEdit::singleline(&mut self.ui.goto_line).desired_width(90.0));
                if goto_resp.has_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if let Ok(n) = self.ui.goto_line.trim().parse::<usize>() {
                        if n > 0 {
                            goto_target = Some(n - 1);
                        }
                    }
                }
                // Toggling Auto-scroll ON jumps to the bottom right away, so the
                // switch takes effect immediately even when scrolled up (egui's
                // stick-to-bottom otherwise only re-engages once you're already at
                // the end). The table consumes pending_scroll later this same frame.
                if ui
                    .checkbox(&mut self.auto_scroll, tr!("auto_scroll"))
                    .changed()
                    && self.auto_scroll
                {
                    let len = self.model.read_recover().filtered.len();
                    if len > 0 {
                        self.pending_scroll = Some(len - 1);
                    }
                }
            });
            if let Some(paged) = &self.paged {
                let active = paged.source.active();
                let current = paged.page;
                let pages = active.pages();
                let complete = active.complete.load(Ordering::Acquire);
                let progress = if active.file_len == 0 {
                    1.0
                } else {
                    active.indexed_bytes.load(Ordering::Acquire) as f32 / active.file_len as f32
                };
                let mut requested = None;
                let mut page_number = current + 1;
                ui.horizontal(|ui| {
                    ui.label(tr!("paged_mode"));
                    if ui
                        .add_enabled(current > 0, egui::Button::new(tr!("page_previous")))
                        .clicked()
                    {
                        requested = Some(current - 1);
                    }
                    ui.label(tr!("page_label"));
                    if ui
                        .add(
                            egui::DragValue::new(&mut page_number)
                                .range(1..=pages)
                                .speed(1),
                        )
                        .changed()
                    {
                        requested = Some(page_number - 1);
                    }
                    ui.label(format!("/ {pages}"));
                    if ui
                        .add_enabled(
                            current + 1 < pages && active.has_page(current + 1),
                            egui::Button::new(tr!("page_next")),
                        )
                        .clicked()
                    {
                        requested = Some(current + 1);
                    }
                    if !complete {
                        ui.add(
                            egui::ProgressBar::new(progress.clamp(0.0, 1.0)).desired_width(160.0),
                        );
                        ui.label(tr!("paged_indexing"));
                    }
                    ui.label(tr!("page_rows", { n: &active.page_rows().to_string() }));
                });
                if let Some(page) = requested {
                    if let Err(e) = self.request_paged_page(page) {
                        self.status = tr!("status_page_failed", { e: &e.to_string() });
                    }
                }
            }
        });
        if dirty {
            self.notify_filter();
        }
        if let Some(row) = goto_target {
            self.goto_line(row);
        }
    }

    /// Jump to the entry at zero-based index `row` (the user typed `row + 1`).
    /// Three outcomes, each with explicit feedback instead of silently no-oping:
    ///   * out of range          → status message, no scroll
    ///   * visible in `filtered` → select + scroll to it
    ///   * hidden by the filter  → status message + scroll to nearest visible row
    fn goto_line(&mut self, row: usize) {
        if self.paged.is_some() {
            // Paged goto maps a source line to a page, and the row it selects must
            // be a position in the *unfiltered* page. Refuse whenever the view is
            // filtered: a disk filter index, the bookmarks-only view, or a UI
            // filter that has no index behind it (the state a failed filter-index
            // build reverts to).
            if self.ui.bookmarks_only
                || self
                    .paged
                    .as_ref()
                    .is_some_and(|paged| paged.filter.is_some())
                || !self.ui.to_filter_spec().is_passthrough()
            {
                self.status = tr!("status_goto_paged_filtered");
                return;
            }
            let line = row as u64 + 1;
            let total = self
                .paged
                .as_ref()
                .unwrap()
                .source
                .base
                .total_rows
                .load(Ordering::Acquire);
            if self
                .paged
                .as_ref()
                .unwrap()
                .source
                .base
                .complete
                .load(Ordering::Acquire)
                && line > total
            {
                self.status = tr!("status_goto_out_of_range", {
                    n: &line.to_string(),
                    total: &total.to_string()
                });
                return;
            }
            let Some(page) = self
                .paged
                .as_ref()
                .unwrap()
                .source
                .base
                .page_for_source_row(row as u64)
            else {
                self.status = tr!("status_page_not_indexed");
                return;
            };
            self.paged.as_mut().unwrap().goto_line = Some(line);
            if let Err(e) = self.request_paged_page(page) {
                self.status = tr!("status_page_failed", { e: &e.to_string() });
            }
            return;
        }
        let m = self.model.read_recover();
        let total = m.entries.len();
        // `row` is a global display line number, so the range message must speak
        // in the same units: a live preview's cache starts at `first_line`, and
        // reporting only the resident rows would understate the log's length.
        let total_lines = m.first_line + total;
        let line_no = row + 1;
        let before_cache = row < m.first_line;
        let row = row.saturating_sub(m.first_line);
        if before_cache || row >= total {
            drop(m);
            self.status = tr!("status_goto_out_of_range", {
                n: &line_no.to_string(),
                total: &total_lines.to_string()
            });
        } else if let Some(pos) = m.filtered.iter().position(|&e| e as usize == row) {
            drop(m);
            self.pending_scroll = Some(pos);
            self.selected_rows.clear();
            self.selected_rows.insert(pos);
            // Anchor/cursor must follow the jump too, or subsequent Arrow /
            // Shift+Arrow navigation moves from the stale previous position
            // instead of the row the user just jumped to.
            self.selection_anchor = Some(pos);
            self.selection_cursor = Some(pos);
        } else {
            // The line exists but is hidden by the active filter. Rather than
            // silently doing nothing, tell the user and scroll to the nearest
            // visible row so they still get spatial context. `filtered` is
            // strictly ascending (built by scanning entries in order), so a
            // partition point locates the neighbour without a linear scan.
            if !m.filtered.is_empty() {
                let nearest = m
                    .filtered
                    .partition_point(|&e| (e as usize) < row)
                    .min(m.filtered.len() - 1);
                self.pending_scroll = Some(nearest);
            }
            drop(m);
            self.status = tr!("status_goto_filtered", { n: &line_no.to_string() });
        }
    }

    fn ui_status_bar(&mut self, ui: &mut egui::Ui) {
        // Status bar
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            let model = self.model.read_recover();
            // File viewing identifies that file; capture identifies its actual
            // output, including after Stop/Clear. An idle view has no source.
            let source_path = model
                .file_path
                .clone()
                .or_else(|| {
                    self.recording
                        .as_ref()
                        .map(|recorded| recorded.path.clone())
                })
                .or_else(|| {
                    self.recording_directory
                        .as_ref()
                        .map(|directory| directory.path().to_path_buf())
                });
            // Counts describe a loaded file, a live stream, or a capture; an
            // idle view has nothing to count, so it shows only "no file".
            let has_content =
                model.file_path.is_some() || self.recording.is_some() || self.session.is_some();
            ui.horizontal(|ui| {
                if let Some(path) = source_path {
                    let full = display_path(&path);
                    let budget = (ui.available_width() * 0.5).max(80.0);
                    ui.label(fit_middle(ui, &full, budget)).on_hover_ui(|ui| {
                        ui.add(egui::Label::new(full).wrap_mode(egui::TextWrapMode::Extend));
                    });
                } else {
                    ui.label(tr!("no_file"));
                }
                if has_content {
                    ui.separator();
                    let global_rows = self
                        .paged
                        .as_ref()
                        .map(|paged| paged.source.active().total_rows.load(Ordering::Acquire));
                    ui.label(format!(
                        "{} {}",
                        if self.recording.is_some() {
                            tr!("cached_rows")
                        } else {
                            tr!("total")
                        },
                        self.paged
                            .as_ref()
                            .map(|paged| paged.source.base.total_rows.load(Ordering::Acquire))
                            .unwrap_or(model.entries.len() as u64)
                    ));
                    if model.first_line > 0 {
                        ui.label(tr!("preview_evicted", { n: &model.first_line.to_string() }));
                    }
                    ui.separator();
                    // When entries are loaded but the active filters hide every one of
                    // them, color the filtered count so the empty table has a visible
                    // cause (a typo'd Find, a stale column filter, or "bookmarks only"
                    // with no bookmarks all otherwise look identical).
                    let filtered_text = format!(
                        "{} {}",
                        tr!("filtered"),
                        if self.ui.bookmarks_only {
                            model.filtered.len() as u64
                        } else {
                            global_rows.unwrap_or(model.filtered.len() as u64)
                        }
                    );
                    if !model.entries.is_empty() && model.filtered.is_empty() {
                        ui.label(
                            egui::RichText::new(filtered_text)
                                .color(Color32::from_rgb(230, 126, 34))
                                .strong(),
                        );
                    } else {
                        ui.label(filtered_text);
                    }
                    if !model.bookmarks.is_empty() {
                        ui.separator();
                        ui.label(format!("{} {}", tr!("bookmarks"), model.bookmarks.len()));
                    }
                }
                // Encoding only applies to a loaded file (resolves "Local" to the
                // sniffed codepage). An adb stream is always UTF-8-lossy and an
                // empty view has no source, so showing an encoding there is stale
                // or misleading — omit it unless a file is loaded.
                if model.file_path.is_some() {
                    ui.separator();
                    let detected = self.detected_encoding.lock_recover().clone();
                    let enc_label = detected.unwrap_or_else(|| self.ui.encoding.clone());
                    ui.label(enc_label.to_uppercase());
                }
                let n = self.selected_rows.len();
                if n > 0 {
                    ui.separator();
                    ui.label(tr!("selected_n", { n: &n.to_string() }));
                }
                if self.recording.is_some() && self.preview_omitted > 0 {
                    ui.separator();
                    ui.label(tr!("preview_omitted", { n: &self.preview_omitted.to_string() }));
                }
                // Shown alongside the selection count, not instead of it, so a
                // message never hides the count (and needs no expiry to reveal it).
                if !self.status.is_empty() {
                    ui.separator();
                    ui.label(&self.status);
                }
            });
        });
    }

    fn ui_indicator(&mut self, ui: &mut egui::Ui) {
        // Indicator panel (mini-scrollbar)
        egui::Panel::right("indicator")
            .exact_size(24.0)
            .resizable(false)
            .show(ui, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 0.0, Color32::from_gray(30));
                let model = self.model.read_recover();
                let total = model.filtered.len();
                if total > 0 {
                    let h = rect.height();
                    let left_col = egui::Rect::from_min_max(
                        rect.min,
                        egui::pos2(rect.min.x + rect.width() * 0.5, rect.max.y),
                    );
                    let right_col = egui::Rect::from_min_max(
                        egui::pos2(rect.min.x + rect.width() * 0.5, rect.min.y),
                        rect.max,
                    );
                    let paint_mark = |fi: usize, col: egui::Rect, color: Color32| {
                        let y = col.min.y + h * (fi as f32) / (total as f32);
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(col.min.x, y),
                                egui::vec2(col.width(), 2.0),
                            ),
                            0.0,
                            color,
                        );
                    };
                    for &ei in &model.bookmarks {
                        // `filtered` is built by scanning entries in ascending order.
                        if let Ok(fi) = model.filtered.binary_search(&ei) {
                            paint_mark(fi, left_col, Color32::from_rgb(80, 140, 255));
                        }
                    }
                    for &ei in &model.error_lines {
                        // `filtered` is built by scanning entries in ascending order.
                        if let Ok(fi) = model.filtered.binary_search(&ei) {
                            paint_mark(fi, right_col, Color32::from_rgb(255, 80, 80));
                        }
                    }
                    // Handle click to jump
                    if let Some(pos) = response.interact_pointer_pos() {
                        let frac = ((pos.y - rect.min.y) / h).clamp(0.0, 1.0);
                        let target = (frac * total as f32) as usize;
                        self.pending_scroll = Some(target.min(total.saturating_sub(1)));
                        self.selected_rows.clear();
                        self.selected_rows.insert(self.pending_scroll.unwrap_or(0));
                        self.selection_anchor = self.pending_scroll;
                        self.selection_cursor = self.pending_scroll;
                    }
                }
            });
    }

    fn ui_table(&mut self, ui: &mut egui::Ui) {
        // Log table
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            let font = FontId::monospace(self.cfg.view.font_size);
            self.refresh_highlight_caches();
            let highlight_palette: &[Color32] = &self.cached_highlight_palette;
            let highlight_tokens: &[String] = &self.cached_highlight_tokens;
            let find_tokens: &[String] = &self.cached_find_tokens;

            let (cl, cd, ct, clv, cpi, cth, cui, cta, cmk, cms) = (
                tr!("col_line"),
                tr!("col_date"),
                tr!("col_time"),
                tr!("col_lv"),
                tr!("col_pid"),
                tr!("col_thread"),
                tr!("col_uid"),
                tr!("col_tag"),
                tr!("col_mark"),
                tr!("col_message"),
            );
            let cols_show: [(bool, &str, f32); 10] = [
                (self.ui.col_line, &cl, self.cached_col_widths[0]),
                (self.ui.col_date, &cd, self.cached_col_widths[1]),
                (self.ui.col_time, &ct, self.cached_col_widths[2]),
                (self.ui.col_loglv, &clv, self.cached_col_widths[3]),
                (self.ui.col_pid, &cpi, self.cached_col_widths[4]),
                (self.ui.col_thread, &cth, self.cached_col_widths[5]),
                (self.ui.col_uid, &cui, self.cached_col_widths[6]),
                (self.ui.col_tag, &cta, self.cached_col_widths[7]),
                (self.ui.col_bookmark, &cmk, self.cached_col_widths[8]),
                (self.ui.col_message, &cms, self.cached_col_widths[9]),
            ];
            let last_visible = cols_show.iter().rposition(|(v, _, _)| *v);
            let table_available_height = ui.available_height();
            let mut table = TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                // Follow new rows as they stream in (adb / file tailing) while
                // "Auto-scroll" is on. egui only pins to the bottom while the view
                // is already there, releases the moment the user scrolls up, and
                // defers to an explicit scroll_to_row (goto/arrows) — so it never
                // fights manual navigation.
                .stick_to_bottom(self.auto_scroll)
                // Fill all available vertical space instead of egui_extras'
                // default 800px cap / content-shrink, so the table uses the whole
                // available window.
                .auto_shrink([false, false])
                .max_scroll_height(f32::INFINITY)
                // Always show the vertical scrollbar: keeps a stable gutter (no
                // remainder-column reflow when it would otherwise toggle) and is
                // the preferred look here.
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .sense(egui::Sense::click());
            for (i, (visible, _, w)) in cols_show.iter().enumerate() {
                if !*visible {
                    continue;
                }
                if Some(i) == last_visible {
                    table = table.column(Column::remainder().at_least(*w));
                } else {
                    table = table.column(Column::initial(*w).at_least(*w * 0.5));
                }
            }
            if let Some(scroll_to) = self.pending_scroll.take() {
                table = table.scroll_to_row(scroll_to, Some(egui::Align::Center));
            }
            let sel = self.selected_rows.clone();

            let model = self.model.read_recover();
            let show_empty_shortcuts = model.entries.is_empty();
            let entries = &model.entries;
            let filtered = &model.filtered;
            let bookmarks = &model.bookmarks;
            let use_highlight = !highlight_tokens.is_empty() || !find_tokens.is_empty();

            let mut clicked_row: Option<usize> = None;
            let mut double_clicked_row: Option<usize> = None;
            let mut alt_left_tag: Option<String> = None;
            let mut alt_right_tag: Option<String> = None;
            let mut copy_cell_text: Option<String> = None;
            let alt = ctx.input(|i| i.modifiers.alt);
            let mut open_picker: Option<(PickerCol, egui::Pos2)> = None;
            let mut hide_col_idx: Option<usize> = None;
            // Widths captured from body.widths() this frame; mapped back to the
            // 10-slot cached_col_widths array below (visible columns only).
            let mut new_col_widths: Option<Vec<f32>> = None;

            // Column meta for header interactions
            #[derive(Clone, Copy)]
            enum ColKind {
                Line,
                Date,
                Time,
                Lv,
                Pid,
                Thread,
                Uid,
                Tag,
                Bookmark,
                Message,
            }
            let col_kinds: [ColKind; 10] = [
                ColKind::Line,
                ColKind::Date,
                ColKind::Time,
                ColKind::Lv,
                ColKind::Pid,
                ColKind::Thread,
                ColKind::Uid,
                ColKind::Tag,
                ColKind::Bookmark,
                ColKind::Message,
            ];
            let picker_of = |k: ColKind| -> Option<PickerCol> {
                match k {
                    ColKind::Lv => Some(PickerCol::Level),
                    ColKind::Pid => Some(PickerCol::Pid),
                    ColKind::Thread => Some(PickerCol::Tid),
                    ColKind::Tag => Some(PickerCol::Tag),
                    _ => None,
                }
            };

            // Row/header heights scale with the font so larger sizes don't clip.
            // ~1.35× line-height matches egui's default proportions for tables.
            let font_size = self.cfg.view.font_size;
            let row_h = (font_size * 1.35).ceil().max(16.0);
            let header_h = (font_size * 1.6).ceil().max(20.0);
            let available_rows = ((table_available_height - header_h) / row_h).floor() as usize;
            self.visible_table_rows = available_rows.max(1);

            table
                .header(header_h, |mut h| {
                    for (i, (visible, name, _)) in cols_show.iter().enumerate() {
                        if !*visible {
                            continue;
                        }
                        let kind = col_kinds[i];
                        let pk = picker_of(kind);
                        // Dropdown marker: use ▼ (U+25BC) — a universally recognized
                        // "click for menu" symbol rendered from the Proportional
                        // font fallback chain (Monospace now mirrors Proportional).
                        let label = if pk.is_some() {
                            format!("{name} ▼")
                        } else {
                            name.to_string()
                        };
                        h.col(|ui| {
                            let resp = ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&label).font(font.clone()).strong(),
                                )
                                .sense(egui::Sense::click()),
                            );
                            if let Some(p) = pk {
                                if resp.clicked() {
                                    open_picker = Some((p, resp.rect.left_bottom()));
                                }
                            }
                            resp.context_menu(|ui| {
                                let can_filter = pk.is_some();
                                if ui
                                    .add_enabled(can_filter, egui::Button::new(tr!("filter_this")))
                                    .clicked()
                                {
                                    if let Some(p) = pk {
                                        open_picker = Some((p, resp.rect.left_bottom()));
                                    }
                                    ui.close();
                                }
                                ui.separator();
                                // Forbid hiding the last visible column (keeps the
                                // table and its headers usable).
                                let only_one_col =
                                    cols_show.iter().filter(|(v, _, _)| *v).count() == 1;
                                if ui
                                    .add_enabled(!only_one_col, egui::Button::new(tr!("hide_this")))
                                    .clicked()
                                {
                                    hide_col_idx = Some(i);
                                    ui.close();
                                }
                            });
                        });
                    }
                })
                .body(|body| {
                    // Capture current column widths (visible columns only) so we
                    // can persist them on exit via cached_col_widths.
                    new_col_widths = Some(body.widths().to_vec());
                    if show_empty_shortcuts {
                        let shortcut_rows = &self.cached_shortcut_rows;
                        let row_count = EMPTY_SHORTCUT_TOP_PADDING_ROWS + shortcut_rows.len();
                        body.rows(row_h, row_count, |mut row| {
                            if row.index() < EMPTY_SHORTCUT_TOP_PADDING_ROWS {
                                for (visible, _, _) in cols_show.iter() {
                                    if *visible {
                                        row.col(|_| {});
                                    }
                                }
                                return;
                            }
                            let shortcut =
                                &shortcut_rows[row.index() - EMPTY_SHORTCUT_TOP_PADDING_ROWS];
                            let text = |s: &str| {
                                egui::RichText::new(s)
                                    .font(font.clone())
                                    .color(Color32::DARK_GRAY)
                            };
                            if self.ui.col_line {
                                row.col(|_| {});
                            }
                            if self.ui.col_date {
                                row.col(|_| {});
                            }
                            if self.ui.col_time {
                                row.col(|_| {});
                            }
                            if self.ui.col_loglv {
                                row.col(|ui| {
                                    ui.add(egui::Label::new(text("I")).truncate());
                                });
                            }
                            if self.ui.col_pid {
                                row.col(|_| {});
                            }
                            if self.ui.col_thread {
                                row.col(|_| {});
                            }
                            if self.ui.col_uid {
                                row.col(|_| {});
                            }
                            if self.ui.col_tag {
                                row.col(|ui| {
                                    ui.add(egui::Label::new(text(&shortcut.tag)).truncate());
                                });
                            }
                            if self.ui.col_bookmark {
                                row.col(|_| {});
                            }
                            if self.ui.col_message {
                                row.col(|ui| {
                                    ui.add(egui::Label::new(text(&shortcut.message)).truncate());
                                });
                            }
                        });
                        return;
                    }
                    body.rows(row_h, filtered.len(), |mut row| {
                        let row_idx = row.index();
                        let entry_idx = filtered[row_idx];
                        let e = &entries[entry_idx as usize];
                        let col = level_color(e.level, &self.cached_level_colors);
                        let is_selected = sel.contains(&row_idx);
                        let is_bookmarked = bookmarks.contains(&entry_idx);
                        row.set_selected(is_selected);

                        // Render each cell with the configured monospace font so
                        // View → Font size affects *every* column, not just Tag/Message.
                        // truncate() keeps every cell on a single line (… on overflow).
                        let render = |ui: &mut egui::Ui, s: &str| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(s).font(font.clone()).color(col),
                                )
                                .truncate(),
                            );
                        };

                        if self.ui.col_line {
                            row.col(|ui| {
                                render(ui, &e.line_no.to_string());
                            });
                        }
                        if self.ui.col_date {
                            row.col(|ui| {
                                render(ui, e.date());
                            });
                        }
                        if self.ui.col_time {
                            row.col(|ui| {
                                render(ui, e.time());
                            });
                        }
                        if self.ui.col_loglv {
                            row.col(|ui| {
                                render(ui, &e.level.as_char().to_string());
                            });
                        }
                        if self.ui.col_pid {
                            row.col(|ui| {
                                render(ui, e.pid());
                            });
                        }
                        if self.ui.col_thread {
                            row.col(|ui| {
                                render(ui, e.tid());
                            });
                        }
                        if self.ui.col_uid {
                            row.col(|ui| {
                                render(ui, e.uid());
                            });
                        }
                        if self.ui.col_tag {
                            // Render a plain (non-interactive) label so the *cell*
                            // keeps the pointer hover — an inner Sense::click label
                            // would steal it and kill the row-hover highlight.
                            let (_, resp) = row.col(|ui| {
                                if use_highlight {
                                    let job = build_highlighted(
                                        e.tag(),
                                        highlight_tokens,
                                        find_tokens,
                                        col,
                                        font.clone(),
                                        highlight_palette,
                                    );
                                    ui.add(egui::Label::new(job).truncate());
                                } else {
                                    render(ui, e.tag());
                                }
                            });
                            if alt && resp.clicked() {
                                alt_left_tag = Some(e.tag().to_string());
                            } else if resp.clicked() {
                                // Plain click on the Tag cell selects the row.
                                clicked_row = Some(row_idx);
                            }
                            if resp.double_clicked() {
                                double_clicked_row = Some(row_idx);
                            }
                            if alt && resp.secondary_clicked() {
                                alt_right_tag = Some(e.tag().to_string());
                            }
                        }
                        if self.ui.col_bookmark {
                            row.col(|ui| {
                                if is_bookmarked {
                                    ui.add(egui::Label::new(
                                        egui::RichText::new("★")
                                            .font(font.clone())
                                            .color(Color32::from_rgb(80, 140, 255)),
                                    ));
                                }
                            });
                        }
                        if self.ui.col_message {
                            let (_, resp) = row.col(|ui| {
                                if use_highlight {
                                    let job = build_highlighted(
                                        e.message(),
                                        highlight_tokens,
                                        find_tokens,
                                        col,
                                        font.clone(),
                                        highlight_palette,
                                    );
                                    ui.add(egui::Label::new(job).truncate());
                                } else {
                                    render(ui, e.message());
                                }
                            });
                            // The cell senses clicks (table Sense::click); a plain
                            // left-click selects the row.
                            if resp.clicked() {
                                clicked_row = Some(row_idx);
                            }
                            if resp.double_clicked() {
                                double_clicked_row = Some(row_idx);
                            }
                            resp.context_menu(|ui| {
                                if ui.button(tr!("copy_message")).clicked() {
                                    if self.selected_rows.len() > 1 {
                                        copy_cell_text = Some(Self::copy_selected_column_text(
                                            entries,
                                            filtered,
                                            &self.selected_rows,
                                            |e| e.message(),
                                        ));
                                    } else {
                                        copy_cell_text = Some(e.message().to_string());
                                    }
                                    ui.close();
                                }
                                if ui.button(tr!("copy_row")).clicked() {
                                    if self.selected_rows.len() > 1 {
                                        copy_cell_text = Some(self.selected_rows_text(&model));
                                    } else {
                                        copy_cell_text = Some(self.visible_row_text(e));
                                    }
                                    ui.close();
                                }
                            });
                        }

                        let response = row.response();
                        if response.clicked() {
                            clicked_row = Some(row_idx);
                        }
                        if response.double_clicked() {
                            double_clicked_row = Some(row_idx);
                        }
                    });
                });

            let ctrl_or_cmd = ctx.input(|i| i.modifiers.command || i.modifiers.ctrl);
            let shift = ctx.input(|i| i.modifiers.shift);

            // Map visible-column widths back to the 10-slot array.
            if let Some(widths) = new_col_widths {
                let mut wi = 0usize;
                for (i, (visible, _, _)) in cols_show.iter().enumerate() {
                    if *visible {
                        if let Some(&w) = widths.get(wi) {
                            self.cached_col_widths[i] = w;
                        }
                        wi += 1;
                    }
                }
            }

            drop(model);
            // Multi-select: Ctrl/Cmd+click toggles; Shift+click selects range;
            // plain click replaces selection with single row.
            if let Some(r) = clicked_row {
                if ctrl_or_cmd {
                    if self.selected_rows.contains(&r) {
                        self.selected_rows.remove(&r);
                    } else {
                        self.selected_rows.insert(r);
                    }
                    self.status =
                        tr!("status_ctrl_click", { n: &self.selected_rows.len().to_string() });
                } else if shift {
                    self.extend_selection_to(r);
                } else {
                    self.selected_rows.clear();
                    self.selected_rows.insert(r);
                    self.selection_anchor = Some(r);
                    self.selection_cursor = Some(r);
                }
            }
            if let Some(r) = double_clicked_row {
                let entry_idx = self.model.read_recover().filtered.get(r).copied();
                if let Some(i) = entry_idx {
                    self.toggle_bookmark(i);
                }
                // In "bookmarks only" mode the toggle just re-filtered
                // asynchronously and renumbered every visible row, so `r` no
                // longer designates the same line; toggle_bookmark already
                // dropped the selection, so do not re-select a stale row.
                if !self.ui.bookmarks_only {
                    self.selected_rows.clear();
                    self.selected_rows.insert(r);
                    self.selection_anchor = Some(r);
                    self.selection_cursor = Some(r);
                }
            }
            if let Some(t) = alt_left_tag {
                self.add_show_tag(&t);
            }
            if let Some(t) = alt_right_tag {
                self.add_remove_tag(&t);
            }
            if let Some(txt) = copy_cell_text {
                let n = txt.lines().count();
                self.copy_text_to_clipboard(&txt, n);
            }

            // Hide column requested from column-header context menu.
            if let Some(idx) = hide_col_idx {
                match idx {
                    0 => self.ui.col_line = false,
                    1 => self.ui.col_date = false,
                    2 => self.ui.col_time = false,
                    3 => self.ui.col_loglv = false,
                    4 => self.ui.col_pid = false,
                    5 => self.ui.col_thread = false,
                    6 => self.ui.col_uid = false,
                    7 => self.ui.col_tag = false,
                    8 => self.ui.col_bookmark = false,
                    9 => self.ui.col_message = false,
                    _ => {}
                }
            }
            // Open picker requested from column-header click or context menu.
            if let Some((col, anchor)) = open_picker {
                self.ui.picker = Some(PickerState {
                    col,
                    search: String::new(),
                    anchor,
                    just_opened: true,
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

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

    #[cfg(unix)]
    #[test]
    fn clear_discards_a_backlog_queued_during_capture() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        let epoch = app.source_epoch.load(Ordering::Acquire);
        let gate = tmp_txt("capture_clear_gate");
        let script = format!(
            "while [ ! -e {} ]; do sleep 0.01; done; printf 'after clear\\n'",
            shlex::try_quote(gate.to_str().unwrap()).unwrap()
        );
        let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());

        // Clearing a live session must discard the backlog and allow its new
        // epoch through immediately, including the very first post-clear line.
        let session = transport::Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            &cmd,
            app.line_tx.clone(),
            epoch,
        )
        .expect("shell-backed session should start");
        app.session = Some(session);

        // A burst far larger than one ingest batch, sent immediately before the
        // clear, so most of it is still queued (or in the batch the ingest thread
        // is assembling) when the clear lands.
        for i in 0..50_000 {
            app.line_tx.send((epoch, format!("line {i}"))).unwrap();
        }
        app.clear();
        // Release the actual device reader after clear: this also checks that
        // App updates the live session, rather than only its own source epoch.
        std::fs::write(&gate, b"").unwrap();

        wait_until(|| !app.model.read_recover().entries.is_empty());
        let m = app.model.read_recover();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].raw(), "after clear");
        drop(m);
        app.stop_session();
        std::fs::remove_file(gate).unwrap();
    }

    #[test]
    fn clear_then_open_preserves_every_line_of_the_new_file() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.line_tx.send((0, "initial".into())).unwrap();
        wait_until(|| app.model.read_recover().entries.len() == 1);
        app.clear();
        let path = tmp_txt("clear_then_open");
        std::fs::write(&path, "new one\nnew two\nnew three\n").unwrap();
        app.open_file(&path).unwrap();
        wait_until(|| app.model.read_recover().filtered.len() == 3);
        let m = app.model.read_recover();
        assert_eq!(
            m.entries.iter().map(|e| e.raw()).collect::<Vec<_>>(),
            ["new one", "new two", "new three"]
        );
        drop(m);
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "background work timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn paged_file_browses_filters_and_jumps_without_loading_the_whole_file() {
        use std::io::Write;
        let path = tmp_txt("paged_integration");
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..(paged_file::CHECKPOINT_ROWS * 2 + 17) {
            let word = if i.is_multiple_of(10) {
                "special"
            } else {
                "ordinary"
            };
            writeln!(file, "01-01 00:00:00.000  1  2 I Tag{}: {word} {i}", i % 3).unwrap();
        }
        drop(file);

        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.paged_file_budget = 6 * 1024 * 1024;
        app.open_paged_file(&path).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.model.read_recover().entries.len() == paged_file::CHECKPOINT_ROWS as usize
                && app
                    .paged
                    .as_ref()
                    .unwrap()
                    .source
                    .base
                    .complete
                    .load(Ordering::Acquire)
        });
        assert_eq!(app.model.read_recover().entries[0].line_no, 1);
        assert_eq!(app.paged.as_ref().unwrap().source.base.pages(), 3);

        app.request_paged_page(2).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.paged.as_ref().unwrap().page_rx.is_none()
                && app.model.read_recover().entries.len() == 17
        });
        assert_eq!(
            app.model.read_recover().entries[0].line_no,
            paged_file::CHECKPOINT_ROWS * 2 + 1
        );

        app.ui.find = "special".into();
        app.ui.find_on = true;
        app.notify_filter();
        wait_until(|| {
            app.poll_paged();
            let paged = app.paged.as_ref().unwrap();
            paged
                .source
                .filtered
                .as_ref()
                .is_some_and(|index| index.complete.load(Ordering::Acquire))
                && paged.page_rx.is_none()
                && !app.model.read_recover().entries.is_empty()
                && app
                    .model
                    .read_recover()
                    .entries
                    .iter()
                    .all(|entry| entry.message().contains("special"))
        });
        assert_eq!(
            app.paged
                .as_ref()
                .unwrap()
                .source
                .active()
                .total_rows
                .load(Ordering::Acquire),
            (paged_file::CHECKPOINT_ROWS * 2 + 26) / 10
        );

        app.ui.find.clear();
        app.ui.find_on = false;
        app.notify_filter();
        wait_until(|| {
            app.poll_paged();
            app.paged.as_ref().unwrap().page_rx.is_none()
        });
        app.goto_line(paged_file::CHECKPOINT_ROWS as usize + 5);
        wait_until(|| {
            app.poll_paged();
            !app.selected_rows.is_empty()
        });
        let selected = *app.selected_rows.iter().next().unwrap();
        assert_eq!(
            app.model.read_recover().entries[selected].line_no,
            paged_file::CHECKPOINT_ROWS + 6
        );

        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paged_bookmarks_survive_page_navigation() {
        // Row indices are page-local: `replace_page` clears the cache on every
        // page change. Bookmarks are keyed by source line so they survive.
        use std::io::Write;
        let path = tmp_txt("paged_bookmark_pages");
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..(paged_file::CHECKPOINT_ROWS * 2 + 17) {
            writeln!(file, "01-01 00:00:00.000  1  2 I Tag: row {i}").unwrap();
        }
        drop(file);

        let mut app = App::new_for_test(&egui::Context::default());
        app.paged_file_budget = 6 * 1024 * 1024;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);

        app.toggle_bookmark(0);
        assert!(app.model.read_recover().bookmarks.contains(&0));
        app.ui.bookmarks_only = true;
        app.notify_filter();
        wait_until(|| app.model.read_recover().filtered == [0]);

        // Page 1 has none of the bookmarked rows, but the bookmark itself lives on.
        app.request_paged_page(1).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.model
                .read_recover()
                .entries
                .first()
                .is_some_and(|entry| entry.line_no == paged_file::CHECKPOINT_ROWS + 1)
        });
        assert!(app.model.read_recover().bookmarks.is_empty());

        // Going back restores the row-index bookmark from the line identity.
        app.request_paged_page(0).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.model
                .read_recover()
                .entries
                .first()
                .is_some_and(|entry| entry.line_no == 1)
        });
        assert!(
            app.model.read_recover().bookmarks.contains(&0),
            "the bookmark must survive a page change"
        );
        assert!(
            app.paged.as_ref().unwrap().bookmarks.contains(&1u64),
            "the line identity is what persists"
        );

        // Unbookmarking removes it from both representations.
        app.toggle_bookmark(0);
        assert!(app.model.read_recover().bookmarks.is_empty());
        assert!(app.paged.as_ref().unwrap().bookmarks.is_empty());
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_file_changed_after_indexing_rebuilds_then_falls_back_to_streaming() {
        // Paged offsets belong to one snapshot, so a file that grows after the
        // index was built fails every page load. The view must rebuild once, and
        // if the file changes again (it is still being written) switch to the
        // streaming loader instead of dying on "file changed".
        use std::io::Write;
        let path = tmp_txt("paged_rebuild");
        let total = paged_file::CHECKPOINT_ROWS * 2 + 17;
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..total {
            writeln!(file, "01-01 00:00:00.000  1  2 I Tag: row {i}").unwrap();
        }
        drop(file);

        let mut app = App::new_for_test(&egui::Context::default());
        app.paged_file_budget = 6 * 1024 * 1024;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);

        // First change: the next page load fails its stamp check.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"01-01 00:00:00.000  1  2 I Tag: appended once\n")
            .unwrap();
        app.request_paged_page(1).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.paged
                .as_ref()
                .is_some_and(|paged| paged.reload_attempted)
        });
        // The rebuilt index serves pages again.
        wait_until(|| {
            app.poll_paged();
            app.paged.is_some()
                && app.model.read_recover().entries.len() == paged_file::CHECKPOINT_ROWS as usize
        });

        // Second change: the file is still being written, so paging gives up.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"01-01 00:00:00.000  1  2 I Tag: appended twice\n")
            .unwrap();
        app.request_paged_page(1).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.paged.is_none()
        });
        wait_until(|| app.model.read_recover().entries.len() == total as usize + 2);
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paged_goto_is_refused_while_a_ui_filter_has_no_index() {
        // The state a failed filter-index build reverts to: the UI is filtered but
        // `paged.filter` is None. Goto used to pass the guard and then select an
        // unrelated row because the entry index was used as a visible position.
        let path = tmp_txt("paged_goto_guard");
        std::fs::write(&path, b"alpha\nbeta\ngamma\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);

        app.ui.find = "alpha".into();
        app.ui.find_on = true;
        app.goto_line(0);
        assert_eq!(app.status, tr!("status_goto_paged_filtered"));
        assert!(app.selected_rows.is_empty());

        // Clearing the filter makes goto work again.
        app.ui.find.clear();
        app.ui.find_on = false;
        app.goto_line(1);
        wait_until(|| {
            app.poll_paged();
            !app.selected_rows.is_empty()
        });
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    fn wait_paged_page(app: &mut App) {
        wait_until(|| {
            app.poll_paged();
            let paged = app.paged.as_ref().unwrap();
            paged.page_rx.is_none() && paged.source.active().complete.load(Ordering::Acquire)
        });
    }

    #[test]
    fn a_failed_base_index_falls_back_to_the_streaming_load() {
        // A single line over the paged line budget used to leave the view stuck:
        // an empty table, a persistent error, and every page control operating
        // on a dead index. The recovery is to reopen the same file through the
        // streaming loader, which tolerates the line (it is far below the
        // streaming 64 MiB decoded cap). The failure is detected and acted on
        // within one poll, so wait for the end state: no paged view, and every
        // row (including the 3 MiB one) in the model. No retry loop is possible
        // because the fallback opens with paging disabled.
        use std::io::Write;
        let path = tmp_txt("paged_fallback");
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "01-01 00:00:00.000  1  2 I Tag: before").unwrap();
        // 3 MiB of one line: over the paged budget below, under the streaming cap.
        file.write_all(&vec![b'x'; 3 * 1024 * 1024]).unwrap();
        file.write_all(b"\n").unwrap();
        writeln!(file, "01-01 00:00:00.001  1  2 I Tag: after").unwrap();
        drop(file);

        let mut app = App::new_for_test(&egui::Context::default());
        app.paged_file_budget = 6 * 1024 * 1024; // max line ≈ 2 MiB < 3 MiB
        app.open_paged_file(&path).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.paged.is_none() && app.model.read_recover().entries.len() == 3
        });
        assert_eq!(
            app.model.read_recover().file_path.as_deref(),
            Some(path.as_path())
        );
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_failed_filtered_index_reverts_to_the_unfiltered_base_pages() {
        // A failed *filtered* index must not drag the view down with it: the
        // base index is still healthy, so the view drops the filter claim and
        // goes back to unfiltered base pages, and the next filter change
        // rebuilds (retries) the filtered index. The async failure itself
        // (a `thread::spawn` error inside `build_filter_index`, or a scan that
        // dies mid-flight) cannot be forced hermetically, so the test sets up
        // the exact end state that failure leaves — a completed index that now
        // carries an error — and drives the recovery through `poll_paged`,
        // which is the code path that notices it.
        use std::io::Write;
        let path = tmp_txt("paged_filter_revert");
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..(paged_file::CHECKPOINT_ROWS * 2 + 17) {
            let word = if i.is_multiple_of(10) {
                "special"
            } else {
                "ordinary"
            };
            writeln!(file, "01-01 00:00:00.000  1  2 I Tag: {word} {i}").unwrap();
        }
        drop(file);

        let mut app = App::new_for_test(&egui::Context::default());
        app.paged_file_budget = 6 * 1024 * 1024;
        app.open_paged_file(&path).unwrap();
        // Base index completes and page 0 (unfiltered) loads.
        wait_until(|| {
            app.poll_paged();
            let paged = app.paged.as_ref().unwrap();
            paged.page_rx.is_none()
                && paged.source.base.complete.load(Ordering::Acquire)
                && app.model.read_recover().entries.len() as u64 == paged_file::CHECKPOINT_ROWS
        });

        // Activate a filter; the filtered index builds and its page 0 replaces
        // the model with only the matching rows.
        app.ui.find = "special".into();
        app.ui.find_on = true;
        app.notify_filter();
        wait_until(|| {
            app.poll_paged();
            let paged = app.paged.as_ref().unwrap();
            paged
                .source
                .filtered
                .as_ref()
                .is_some_and(|index| index.complete.load(Ordering::Acquire))
                && paged.page_rx.is_none()
                && !app.model.read_recover().entries.is_empty()
                && app
                    .model
                    .read_recover()
                    .entries
                    .iter()
                    .all(|entry| entry.message().contains("special"))
        });
        let old_filtered = app
            .paged
            .as_ref()
            .unwrap()
            .source
            .filtered
            .clone()
            .expect("a filtered index should be active");

        // Simulate the end state of the async failure: the index is complete
        // and now reports an error, while the base index is untouched.
        *old_filtered.error.lock_recover() = Some("simulated filter index failure".into());

        // The next poll notices the completed-but-failed active (filtered)
        // index with a healthy base and reverts to unfiltered base pages.
        app.poll_paged();
        wait_until(|| {
            app.poll_paged();
            let paged = app.paged.as_ref().unwrap();
            paged.page_rx.is_none()
                && paged.source.filtered.is_none()
                && app.model.read_recover().entries.len() as u64 == paged_file::CHECKPOINT_ROWS
        });

        let paged = app.paged.as_ref().unwrap();
        // The base index survived and is the active source again.
        assert!(paged.source.base.complete.load(Ordering::Acquire));
        assert!(paged.source.base.error.lock_recover().is_none());
        assert!(Arc::ptr_eq(paged.source.active(), &paged.source.base));
        // The filter claim was dropped, so a later change can rebuild.
        assert!(paged.filter.is_none());
        assert!(!paged.filter_initialized);
        assert_eq!(paged.page, 0);
        // The page holds unfiltered content, not the stale filtered rows.
        let has_ordinary = app
            .model
            .read_recover()
            .entries
            .iter()
            .any(|entry| entry.message().contains("ordinary"));
        assert!(has_ordinary, "page must be unfiltered base content");

        // A later filter change must retry: the revert reset `filter_initialized`,
        // so the rebuild is not short-circuited and spawns a fresh index.
        app.ui.find = "ordinary".into();
        app.notify_filter();
        let new_filtered = app
            .paged
            .as_ref()
            .unwrap()
            .source
            .filtered
            .as_ref()
            .expect("a filter change after the revert must retry the filtered index");
        assert!(
            !Arc::ptr_eq(new_filtered, &old_filtered),
            "the retry must build a new index, not reuse the failed one"
        );

        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paged_bookmark_visibility_keeps_the_current_page_and_filter_index() {
        let path = tmp_txt("paged_bookmarks");
        std::fs::write(&path, b"keep first\nkeep second\nother\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.ui.find = "keep".into();
        app.ui.find_on = true;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        let index = app.paged.as_ref().unwrap().source.active().clone();
        app.toggle_bookmark(0);
        app.ui.bookmarks_only = true;
        app.notify_filter();
        wait_paged_page(&mut app);
        wait_until(|| app.model.read_recover().filtered == [0]);
        assert!(app.model.read_recover().bookmarks.contains(&0));
        assert!(Arc::ptr_eq(
            &index,
            app.paged.as_ref().unwrap().source.active()
        ));
        app.ui.bookmarks_only = false;
        app.notify_filter();
        wait_until(|| app.model.read_recover().filtered.len() == 2);
        assert!(app.model.read_recover().bookmarks.contains(&0));
        assert!(Arc::ptr_eq(
            &index,
            app.paged.as_ref().unwrap().source.active()
        ));
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paged_goto_uses_byte_boundaries_and_open_retires_the_old_capture() {
        let path = tmp_txt("paged_byte_goto");
        let mut text = String::new();
        for i in 0..100 {
            text.push_str(&format!(
                "{i}: {}\n",
                "x".repeat(if i < 50 { 10 } else { 1000 })
            ));
        }
        std::fs::write(&path, text).unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.paged_file_budget = 4096;
        let directory = app.recording_directory_override.as_ref().unwrap().clone();
        let writer = recording::Writer::create(&directory).unwrap();
        let state = writer.state.clone();
        writer.record(std::io::Cursor::new(b"old capture\n"));
        app.recording = Some(state.clone());
        app.recording_full.store(true, Ordering::Relaxed);
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        assert!(app.recording.is_none());
        assert!(app.preview_rx.is_none());
        assert!(!app.recording_full.load(Ordering::Relaxed));
        app.goto_line(49);
        app.goto_line(75);
        wait_paged_page(&mut app);
        let model = app.model.read_recover();
        let selected = *app.selected_rows.iter().next().unwrap();
        assert_eq!(model.entries[model.filtered[selected] as usize].line_no, 76);
        assert!(model.estimated_bytes <= app.paged_file_budget);
        assert!(app.paged.as_ref().unwrap().page > 1);
        drop(model);
        app.clear();
        assert!(app.preview_rx.is_none());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn automatic_large_file_mode_requires_utf8() {
        let path = tmp_txt("large_mode_threshold");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(paged_file::FORCE_PAGING_BYTES)
            .unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.ui.encoding = "local".into();
        assert!(app
            .open_file(&path)
            .unwrap_err()
            .to_string()
            .contains("UTF-8"));
        assert!(app.paged.is_none());

        app.ui.encoding = "utf-8".into();
        app.open_file(&path).unwrap();
        assert!(app.paged.is_some());
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn selected_rows_copy_reuses_the_locked_model_snapshot() {
        let (tx, rx) = bounded(1);
        let worker = thread::spawn(move || {
            let mut app = App::new_for_test(&egui::Context::default());
            app.selected_rows.extend([2, 0]);
            app.ui.col_message = true;
            // An exclusive guard makes any accidental model reacquisition
            // block on every platform, including recursive-reader friendly ones.
            let mut m = app.model.write_recover();
            append_rows(&mut m, 3, "copy");
            m.filtered = vec![0, 1, 2];
            let expected = format!(
                "{}\n{}",
                app.visible_row_text(&m.entries[0]),
                app.visible_row_text(&m.entries[2])
            );
            assert_eq!(app.selected_rows_text(&m), expected);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("copy tried to reacquire the model lock");
        worker.join().unwrap();
    }

    #[test]
    fn rolling_preview_keeps_memory_bounded_without_changing_the_recording() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.cfg.recording.cache_mib = 4;
        let writer =
            recording::Writer::create(app.recording_directory_override.as_ref().unwrap()).unwrap();
        let state = writer.state.clone();
        let line = "x".repeat(4095) + "\n";
        let raw = line.repeat(2500);
        writer.record(std::io::Cursor::new(raw.as_bytes()));
        app.recording = Some(state.clone());
        app.preview_rx =
            Some(recording::preview(state.clone(), 0, 0, app.source_epoch.clone(), ctx).unwrap());
        let budget = memory::preview_budget(4, app.log_budget);
        app.selected_rows.insert(0);
        app.selection_anchor = Some(0);
        wait_until(|| {
            app.poll_recording();
            assert!(app.model.read_recover().estimated_bytes <= budget);
            app.preview_offset == raw.len() as u64
        });
        let m = app.model.read_recover();
        assert!(m.first_line > 0);
        assert_eq!(m.first_line + m.entries.len(), 2500);
        assert_eq!(m.entries.last().unwrap().line_no, 2500);
        assert!(app.selected_rows.is_empty());
        assert_eq!(app.selection_anchor, None);
        drop(m);
        wait_until(|| {
            let m = app.model.read_recover();
            m.filtered.len() == m.entries.len()
        });
        assert_eq!(std::fs::read(&state.path).unwrap(), raw.as_bytes());
        let export = state.path.with_extension("filtered");
        let spec = FilterSpec {
            find: vec!["x".into()],
            ..Default::default()
        };
        assert_eq!(
            recording::export(&state.path, raw.len() as u64, &export, &spec).unwrap(),
            2500
        );
        assert_eq!(std::fs::read(&export).unwrap(), raw.as_bytes());
        std::fs::remove_file(export).unwrap();
        app.clear();
        assert_eq!(std::fs::read(&state.path).unwrap(), raw.as_bytes());
    }

    #[test]
    fn an_allocation_failure_stops_the_follower_instead_of_looping() {
        // Chain both halves of the guarantee: the tail read really does report a
        // refused buffer reservation, and that error is classified permanent — so
        // `follow_file` returns instead of retrying a range that only grows.
        let err = crate::io::reserve_buffer(usize::MAX).unwrap_err();
        assert!(
            permanent_read_error(&err),
            "a failed reservation must stop the follower, not loop on it"
        );
    }

    #[test]
    fn permanent_read_errors_stop_the_follower_instead_of_retrying_forever() {
        use crate::io::permanent_io_error;
        use std::io::{Error, ErrorKind};

        // Our own marker: the tail buffer could not be allocated. Reported and
        // stopped rather than retried in silence.
        assert!(permanent_read_error(&permanent_io_error("no memory")));

        // Anything the OS reports must keep the follower polling, even when the
        // kind *looks* permanent. Classification is by origin, not by
        // `ErrorKind`: a failure we did not construct may well be recoverable by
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
    fn send_utf8_lines_replaces_invalid_bytes_and_continues() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "logfilter-invalid-utf8-{}-{unique}.log",
            std::process::id()
        ));
        std::fs::write(
            &path,
            [
                &[0xEF, 0xBB, 0xBF, b'f', b'i', b'r', b's', b't', b'\r', b'\n'][..],
                &[b'b', b'a', b'd', b' ', 0xFF, b'\r', b'\n'][..],
                b"last",
            ]
            .concat(),
        )
        .unwrap();

        let (tx, rx) = bounded(8);
        let source_epoch = Arc::new(AtomicU64::new(42));
        let file = std::fs::File::open(&path).unwrap();
        send_utf8_lines(file, tx, 42, source_epoch, false).expect("clean read should return Ok");
        let lines: Vec<String> = rx.try_iter().map(|(_, line)| line).collect();

        let _ = std::fs::remove_file(path);
        assert_eq!(lines, vec!["first", "bad \u{fffd}", "last"]);
    }

    #[test]
    fn adjusted_table_font_size_clamps_to_bounds() {
        assert_eq!(adjusted_table_font_size(13.0, 1.0), 14.0);
        assert_eq!(adjusted_table_font_size(12.0, 0.0), 13.0);
        assert_eq!(adjusted_table_font_size(17.5, 2.0), 18.0);
    }

    #[test]
    fn reset_table_font_size_uses_config_default() {
        assert_eq!(Config::default().view.font_size, 13.0);
    }

    #[test]
    fn ui_state_round_trips_columns_and_filter_toggles() {
        let mut cfg = Config::default();
        let mut ui = UiState::from_config(&cfg);
        // Tweak column visibility and filter toggles away from defaults.
        ui.col_uid = true; // was hidden
        ui.col_date = false; // was shown
        ui.col_bookmark = true; // was hidden
        ui.find = "needle".into();
        ui.find_on = false; // text present but explicitly disabled
        ui.highlight_on = true;

        ui.write_back(&mut cfg);
        let restored = UiState::from_config(&cfg);

        assert!(restored.col_uid, "UID visibility should persist");
        assert!(!restored.col_date, "Date hidden should persist");
        assert!(restored.col_bookmark, "Bookmark column should persist");
        assert_eq!(restored.find, "needle");
        assert!(
            !restored.find_on,
            "a disabled Find must persist even with text present"
        );
        assert!(restored.highlight_on);
    }

    #[test]
    fn old_config_infers_filter_on_from_text() {
        // find_on == None (old config) → derive from whether the text is non-empty.
        let mut cfg = Config::default();
        cfg.filters.find = "hello".into();
        cfg.filters.find_on = None;
        cfg.filters.remove = String::new();
        cfg.filters.remove_on = None;
        let ui = UiState::from_config(&cfg);
        assert!(ui.find_on, "non-empty Find text → on");
        assert!(!ui.remove_on, "empty Remove text → off");
    }

    #[test]
    fn visible_column_count_tracks_visible_columns() {
        let mut ui = UiState::from_config(&Config::default());
        // Hide everything, then reveal one at a time.
        ui.col_bookmark = false;
        ui.col_line = false;
        ui.col_date = false;
        ui.col_time = false;
        ui.col_loglv = false;
        ui.col_pid = false;
        ui.col_thread = false;
        ui.col_uid = false;
        ui.col_tag = false;
        ui.col_message = false;
        assert_eq!(ui.visible_column_count(), 0);

        ui.col_message = true;
        assert_eq!(ui.visible_column_count(), 1);
        // With one column left, the guard disables its checkbox / "Hide this":
        // `only_one && col_message` is true, so add_enabled(false) is passed.
        assert!(ui.visible_column_count() == 1 && ui.col_message);

        ui.col_tag = true;
        assert_eq!(ui.visible_column_count(), 2);
    }

    #[test]
    fn highlight_palette_cache_refreshes_when_same_length_colors_change() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);

        app.cfg.colors.highlights = vec!["0xFF0000".into()];
        app.refresh_highlight_caches();
        assert_eq!(
            app.cached_highlight_palette,
            vec![Color32::from_rgb(255, 0, 0)]
        );

        // Regression: changing a color without changing the number of palette
        // entries must invalidate the parsed-color cache.
        app.cfg.colors.highlights = vec!["0x0000FF".into()];
        app.refresh_highlight_caches();
        assert_eq!(
            app.cached_highlight_palette,
            vec![Color32::from_rgb(0, 0, 255)]
        );
        assert_eq!(app.cached_highlight_palette_raw, vec!["0x0000FF"]);
    }

    #[test]
    fn clamp_filtered_row_handles_empty_and_bounds() {
        assert_eq!(clamp_filtered_row(0, 0), None);
        assert_eq!(clamp_filtered_row(0, 3), Some(0));
        assert_eq!(clamp_filtered_row(2, 3), Some(2));
        assert_eq!(clamp_filtered_row(usize::MAX, 3), Some(2));
    }

    #[test]
    fn page_row_moves_by_visible_rows_and_clamps() {
        assert_eq!(page_row(None, 0, 10, true), None);
        assert_eq!(page_row(None, 100, 10, true), Some(10));
        assert_eq!(page_row(Some(50), 100, 10, false), Some(40));
        assert_eq!(page_row(Some(95), 100, 10, true), Some(99));
        assert_eq!(page_row(Some(5), 100, 10, false), Some(0));
        assert_eq!(page_row(Some(5), 100, 0, true), Some(6));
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

    #[test]
    fn device_refresh_result_preserves_existing_selection_when_present() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.selected_device = "keep".into();

        app.apply_devices_result(Ok(vec!["other".into(), "keep".into()]));

        assert_eq!(app.devices, vec!["other", "keep"]);
        assert_eq!(app.selected_device, "keep");
    }

    #[test]
    fn poll_device_refresh_applies_completed_result() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        let (tx, rx) = bounded(1);
        tx.send(Ok(vec!["serial-1".into()])).unwrap();
        app.device_refresh = Some(DeviceRefresh {
            transport: app.transport,
            rx,
        });

        app.poll_device_refresh();

        assert_eq!(app.devices, vec!["serial-1"]);
        assert!(app.device_refresh.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn switching_backend_replaces_an_in_flight_device_probe() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        let (tx, rx) = bounded(1);
        app.device_refresh = Some(DeviceRefresh {
            transport: Transport::Adb,
            rx,
        });
        app.transport = Transport::Hdc;
        // echo deterministically returns "list targets", a valid hdc list line.
        app.cfg.device.hdc_path = Some("/bin/echo".into());
        app.refresh_devices(ctx.clone());
        assert!(tx.send(Ok(vec!["stale-adb-serial".into()])).is_err());
        assert_eq!(
            app.device_refresh.as_ref().unwrap().transport,
            Transport::Hdc
        );
        wait_until(|| {
            app.poll_device_refresh();
            app.device_refresh.is_none()
        });
        assert_eq!(app.devices, ["list targets"]);

        // Also cover a completed stale error reaching poll before refresh.
        let (tx, rx) = bounded(1);
        tx.send(Err("old adb failure".into())).unwrap();
        app.device_refresh = Some(DeviceRefresh {
            transport: Transport::Adb,
            rx,
        });
        app.poll_device_refresh();
        assert!(!app.status.contains("old adb failure"));
        assert_eq!(
            app.device_refresh.as_ref().unwrap().transport,
            Transport::Hdc
        );
    }

    #[test]
    fn view_file_is_recognises_the_open_log_through_any_path() {
        let path = tmp_txt("view_guard");
        std::fs::write(&path, b"x\n").unwrap();
        let app = App::new_for_test(&egui::Context::default());
        app.model.write_recover().file_path = Some(path.clone());
        assert_eq!(
            app.view_file_is(&path),
            DestCheck::SameAsViewed,
            "the viewed file must be refused"
        );
        assert_eq!(
            app.view_file_is(&tmp_txt("view_guard_other")),
            DestCheck::Distinct,
            "a destination that does not exist is the normal save-as case"
        );
        #[cfg(unix)]
        {
            let link = tmp_txt("view_guard_link");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(
                app.view_file_is(&link),
                DestCheck::SameAsViewed,
                "a symlink to the viewed file must be refused too"
            );
            std::fs::remove_file(&link).unwrap();
        }
        // The guard must fail closed: when the viewed file can no longer be
        // inspected, "can't tell" must not be reported as "safe to overwrite".
        app.model.write_recover().file_path = Some(tmp_txt("view_guard_vanished"));
        assert_eq!(
            app.view_file_is(&path),
            DestCheck::Unverifiable,
            "an uninspectable viewed file must not disable the guard"
        );
        app.model.write_recover().file_path = None;
        assert_eq!(
            app.view_file_is(&path),
            DestCheck::Distinct,
            "no viewed file → nothing to protect"
        );
        std::fs::remove_file(path).unwrap();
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

    #[test]
    fn toggling_a_bookmark_drops_row_positions_when_bookmarks_only_is_active() {
        // Row positions index the *old* filtered list; the bookmarks-only
        // recompute renumbers it, so a surviving selection would designate
        // different log lines (wrong Ctrl+C / Ctrl+F2 target).
        let path = tmp_txt("bookmark_selection");
        std::fs::write(&path, b"a\nb\nc\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.open_file(&path).unwrap();
        wait_until(|| app.model.read_recover().entries.len() == 3);
        app.ui.bookmarks_only = true;
        app.selected_rows.insert(1);
        app.selection_anchor = Some(1);
        app.selection_cursor = Some(1);

        app.toggle_bookmark(1);

        assert!(
            app.selected_rows.is_empty(),
            "stale row positions must not survive the recompute"
        );
        assert!(app.selection_anchor.is_none());
        assert!(app.selection_cursor.is_none());
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paged_filter_rebuilds_while_bookmarks_only_is_active() {
        // Regression: the bookmarks-only short-circuit used to skip *every*
        // rebuild, so changing Find while it was on kept the old pages and the
        // table showed nothing.
        let path = tmp_txt("paged_bookmark_rebuild");
        std::fs::write(&path, b"keep one\nother\nkeep two\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.ui.find = "keep".into();
        app.ui.find_on = true;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        let original = app
            .paged
            .as_ref()
            .unwrap()
            .source
            .filtered
            .clone()
            .expect("a filtered index should exist");

        // Turning bookmarks-only on alone must not reload the page cache.
        app.ui.bookmarks_only = true;
        app.notify_filter();
        assert!(
            Arc::ptr_eq(
                app.paged
                    .as_ref()
                    .unwrap()
                    .source
                    .filtered
                    .as_ref()
                    .unwrap(),
                &original
            ),
            "a bookmarks-only toggle must not rebuild the paged index"
        );

        // A real filter change while it is on must rebuild.
        app.ui.find = "other".into();
        app.notify_filter();
        let rebuilt = app
            .paged
            .as_ref()
            .unwrap()
            .source
            .filtered
            .clone()
            .expect("a filter change must recreate the paged index");
        assert!(
            !Arc::ptr_eq(&rebuilt, &original),
            "a Find change during bookmarks-only must rebuild the paged index"
        );
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_first_device_probe_does_not_replace_a_startup_message() {
        let mut app = App::new_for_test(&egui::Context::default());
        app.status = "startup error".into();
        app.apply_devices_result(Ok(vec!["serial (device)".into()]));
        assert_eq!(
            app.status, "startup error",
            "the startup probe must not hide the message it raced with"
        );
        // A later probe (refresh button, transport switch) reports as usual.
        app.apply_devices_result(Ok(vec!["serial (device)".into()]));
        assert_ne!(app.status, "startup error");
    }

    #[test]
    fn an_empty_level_selection_means_no_level_filter() {
        assert_eq!(level_mask_from_selection(&HashSet::new()), None);
        let selected: HashSet<String> = ["E".to_string()].into();
        assert_eq!(level_mask_from_selection(&selected), Some(LevelMask::E));
        let both: HashSet<String> = ["E".to_string(), "W".to_string()].into();
        assert_eq!(
            level_mask_from_selection(&both),
            Some(LevelMask::E | LevelMask::W)
        );
    }
}

/// Integration tests using egui_kittest to drive real user interactions
/// (key presses, button clicks) through the full egui event → App::ui →
/// state change pipeline. These test what actually broke before: shortcuts,
/// selection, bookmarks, toolbar buttons.
///
/// Tests that drive background work (a file load, a device session) advance the
/// harness with `Harness::step` rather than `Harness::run`: `run` keeps stepping
/// until the app stops requesting repaints, and this app's load, ingest and filter
/// threads legitimately request them while they work, so `run` intermittently trips
/// its `max_steps` guard and flakes CI. `step` runs exactly one frame, and these
/// tests already poll with their own deadline.
#[cfg(test)]
mod ui_tests {
    use super::*;
    use crate::model::LogEntry;
    use egui_kittest::kittest::Queryable as _;
    use egui_kittest::Harness;

    fn harness<'a>() -> Harness<'a, App> {
        Harness::builder()
            .with_size(egui::vec2(1350.0, 720.0))
            .build_eframe(|cc| App::new_for_test(&cc.egui_ctx))
    }

    fn inject(app: &mut App, n: usize) {
        use crate::model::LevelMask;
        let mut m = app.model.write().unwrap();
        for i in 0..n {
            let lv = if i % 5 == 0 {
                LevelMask::E
            } else {
                LevelMask::I
            };
            let tag = format!("Tag{}", i % 3);
            m.append(LogEntry::from_fields(
                "07-20",
                "12:00:00.000",
                lv,
                "100",
                "200",
                &tag,
                &format!("msg {i}"),
            ));
        }
        m.filtered = (0..n as u32).collect();
    }

    // ─── Keyboard event simulation (full pipeline) ───────────────────────

    #[test]
    fn arrow_down_key_moves_selection() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        // Give the app a starting selection so ArrowDown has somewhere to go
        h.state_mut().select_filtered_row_with_len(0, 20);
        h.run();

        // Simulate pressing the Down arrow key — goes through egui's event
        // system → App::handle_shortcuts → consume_key → move_selected_row
        h.key_press(egui::Key::ArrowDown);
        h.run();

        assert!(
            h.state().selected_rows.contains(&1),
            "ArrowDown from row 0 should select row 1, got {:?}",
            h.state().selected_rows
        );
        assert_eq!(h.state().selection_cursor, Some(1));
    }

    #[test]
    fn first_arrow_down_selects_row_zero() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.run();
        // No selection yet (fresh load).
        assert!(h.state().selected_rows.is_empty());
        assert_eq!(h.state().selection_cursor, None);

        h.key_press(egui::Key::ArrowDown);
        h.run();

        assert!(
            h.state().selected_rows.contains(&0),
            "first ArrowDown with no selection should land on row 0, got {:?}",
            h.state().selected_rows
        );
        assert_eq!(h.state().selection_cursor, Some(0));
    }

    #[test]
    fn arrow_up_key_clamps_at_zero() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        h.state_mut().select_filtered_row_with_len(0, 10);
        h.run();

        h.key_press(egui::Key::ArrowUp);
        h.run();

        assert!(h.state().selected_rows.contains(&0), "should stay at 0");
    }

    fn sorted_rows(rows: &std::collections::HashSet<usize>) -> Vec<usize> {
        let mut rows: Vec<usize> = rows.iter().copied().collect();
        rows.sort_unstable();
        rows
    }

    #[test]
    fn shift_click_ranges_shrink_like_the_keyboard() {
        // Shift+click used to only ever *add* rows: clicking back towards the
        // anchor kept the wider range, and with no stored anchor (right after a
        // filter change) two clicks selected two disjoint single rows.
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);

        let app = h.state_mut();
        app.selected_rows.clear();
        app.selected_rows.insert(2);
        app.selection_anchor = Some(2);
        app.selection_cursor = Some(2);

        app.extend_selection_to(6);
        assert_eq!(sorted_rows(&app.selected_rows), vec![2, 3, 4, 5, 6]);
        // Towards the anchor: the range shrinks instead of accumulating.
        app.extend_selection_to(4);
        assert_eq!(sorted_rows(&app.selected_rows), vec![2, 3, 4]);
        assert_eq!(app.selection_anchor, Some(2), "the anchor stays fixed");
        assert_eq!(app.selection_cursor, Some(4), "the click moves the cursor");
        // Extending backwards rebuilds from the same anchor.
        app.extend_selection_to(0);
        assert_eq!(sorted_rows(&app.selected_rows), vec![0, 1, 2]);

        // Without an anchor the first shift+click starts a new range.
        app.selection_anchor = None;
        app.selection_cursor = None;
        app.selected_rows.clear();
        app.extend_selection_to(3);
        assert_eq!(sorted_rows(&app.selected_rows), vec![3]);
        app.extend_selection_to(6);
        assert_eq!(sorted_rows(&app.selected_rows), vec![3, 4, 5, 6]);
    }

    #[test]
    fn shift_arrow_down_extends_selection() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.state_mut().select_filtered_row_with_len(5, 20);
        h.run();

        // Shift+Down × 3 — through real egui event pipeline
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        h.run();
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        h.run();
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        h.run();

        // Should have 4 rows selected: 5,6,7,8
        let sel = &h.state().selected_rows;
        assert_eq!(sel.len(), 4, "expected 4 selected rows, got {}", sel.len());
        for r in 5..=8 {
            assert!(sel.contains(&r), "row {r} should be selected");
        }
        assert_eq!(h.state().selection_anchor, Some(5));
        assert_eq!(h.state().selection_cursor, Some(8));
    }

    #[test]
    fn shift_arrow_up_extends_backward() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.state_mut().select_filtered_row_with_len(10, 20);
        h.run();

        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowUp);
        h.run();
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowUp);
        h.run();

        let sel = &h.state().selected_rows;
        assert_eq!(sel.len(), 3); // 8,9,10
        for r in 8..=10 {
            assert!(sel.contains(&r));
        }
    }

    #[test]
    fn ctrl_f2_toggles_bookmark_via_keyboard() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.state_mut().select_filtered_row_with_len(7, 20);
        h.run();

        // Ctrl+F2 → toggle_selected_bookmark
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F2);
        h.run();

        // Entry 7 should now be bookmarked
        assert!(
            h.state().model.read().unwrap().bookmarks.contains(&7),
            "Ctrl+F2 should bookmark entry at selected row"
        );

        // Press again → un-bookmark
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F2);
        h.run();
        assert!(!h.state().model.read().unwrap().bookmarks.contains(&7));
    }

    #[test]
    fn f3_jumps_to_next_bookmark() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 30);
        h.state_mut().toggle_bookmark(10);
        h.state_mut().toggle_bookmark(20);
        h.state_mut().select_filtered_row_with_len(0, 30);
        h.run();

        // F3 = next bookmark
        h.key_press(egui::Key::F3);
        h.run();
        assert!(
            h.state().selected_rows.contains(&10),
            "F3 should jump to bookmark at 10"
        );

        h.key_press(egui::Key::F3);
        h.run();
        assert!(
            h.state().selected_rows.contains(&20),
            "F3 again should jump to bookmark at 20"
        );
    }

    // ─── Button clicks (real egui hit-test) ──────────────────────────────

    #[test]
    fn copy_event_copies_selected_row() {
        // egui/winit deliver Ctrl/Cmd+C as Event::Copy, not a Key::C press.
        // Simulate the real event and verify the row-copy path runs — status
        // reflects a copy attempt ("copied" on success, or a headless clipboard
        // error), never left blank as it was when we matched the wrong key.
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        h.state_mut().select_filtered_row_with_len(3, 10);
        h.run();
        h.state_mut().status.clear();

        h.event(egui::Event::Copy);
        h.run();

        assert!(
            !h.state().status.is_empty(),
            "Event::Copy with a row selected should run the copy path"
        );
    }

    #[test]
    fn click_clear_button_empties_model() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 50);
        h.run();

        assert!(!h.state().model.read().unwrap().entries.is_empty());

        // Click the "Clear" button in the toolbar
        let label = tr!("clear");
        h.get_by_label(label.as_str()).click();
        h.run();

        assert!(
            h.state().model.read().unwrap().entries.is_empty(),
            "clicking Clear should empty the model"
        );
    }

    #[test]
    fn status_message_persists_and_does_not_hide_selection_count() {
        // Status messages are not auto-expired: an error like a failed device
        // probe must stay readable until the next action replaces it. The
        // selection count is rendered alongside it, so nothing is hidden and no
        // expiry timer (and its idle repaints) is needed.
        let mut h = harness();
        h.run();
        h.state_mut().status = "hdc devices failed: no device".into();
        h.state_mut().selected_rows.insert(0);

        for _ in 0..3 {
            h.run();
        }

        assert_eq!(
            h.state().status,
            "hdc devices failed: no device",
            "status must not be cleared on a timer"
        );
        assert_eq!(h.state().selected_rows.len(), 1);
    }

    #[test]
    fn copy_row_respects_visible_columns() {
        // Exercises the real App::copy_selected_rows_text / visible_row_text.
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 3); // pid 100, tid 200, tag Tag{i%3}, msg "msg {i}"
        h.state_mut().selected_rows.insert(0);
        h.state_mut().selected_rows.insert(2);

        let text = h.state().copy_selected_rows_text();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 2, "rows 0 and 2 → 2 lines, got {lines:?}");
        assert!(lines[0].contains("msg 0"), "first line: {:?}", lines[0]);
        assert!(lines[1].contains("msg 2"), "second line: {:?}", lines[1]);
        // UID column is hidden by default → no phantom empty field.
        assert!(
            !lines[0].contains("\t\t"),
            "hidden UID must not leave an empty column: {:?}",
            lines[0]
        );

        // Hiding a column drops it from the copy (WYSIWYG).
        h.state_mut().ui.col_message = false;
        let text2 = h.state().copy_selected_rows_text();
        assert!(
            !text2.contains("msg"),
            "hidden Message column must not be copied: {text2:?}"
        );
    }

    #[test]
    fn clear_in_file_mode_bumps_epoch_to_stop_tail() {
        // With no device session, Clear must bump the source epoch so the file-tail
        // poller stops feeding the just-emptied view. Live capture's epoch update
        // is covered by clear_discards_a_backlog_queued_during_capture.
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        assert!(h.state().session.is_none());
        let before = h.state().source_epoch.load(Ordering::Acquire);
        h.state_mut().clear();
        let after = h.state().source_epoch.load(Ordering::Acquire);
        assert!(
            after > before,
            "file-mode Clear should bump the epoch (was {before}, now {after})"
        );
    }

    #[test]
    fn click_run_no_panic_and_status_updates() {
        let mut h = harness();
        h.step();

        #[cfg(unix)]
        {
            // Keep a deterministic session alive on Linux and macOS, without
            // depending on adb availability or how fast a missing device exits.
            // exec avoids leaving a sleeping grandchild after test cleanup.
            h.state_mut().cfg.device.adb_path = Some("/bin/sh".into());
            h.state_mut().selected_cmd = "-c 'exec sleep 30'".into();
        }

        // A live session requests periodic repaints to poll process completion.
        // Harness::run waits for repainting to settle, which cannot happen here.
        let label = tr!("run");
        h.get_by_label(label.as_str()).click();
        for _ in 0..6 {
            h.step();
        }

        #[cfg(unix)]
        assert!(h.state().session.is_some(), "test process must stay alive");

        assert!(
            !h.state().status.is_empty(),
            "clicking Run should update status (success or error)"
        );
        h.state_mut().stop_session();
    }

    /// A device session that fails to start must not take the loaded log with
    /// it. The destructive steps (dropping the paged index, bumping the source
    /// epoch, clearing the model) used to run *before* the spawn, so the most
    /// common failure there — device unauthorized, stale serial, adb missing, a
    /// typo in the command — left an empty table and a one-line status, with a
    /// large file's index gone and nothing to do but open it again.
    #[test]
    fn a_failed_session_start_keeps_the_loaded_log() {
        let mut h = harness();
        h.step();
        inject(h.state_mut(), 20);
        let viewed = std::env::temp_dir().join("lf_failed_run_source.log");
        h.state_mut().model.write_recover().file_path = Some(viewed.clone());
        h.state_mut().refilter();

        // An override that cannot be spawned, so the failure is deterministic
        // and needs no device.
        h.state_mut().cfg.device.adb_path = Some("/nonexistent/path/to/adb".into());
        h.state_mut().transport = Transport::Adb;
        h.state_mut().selected_cmd = "logcat".into();
        let epoch_before = h.state().source_epoch.load(Ordering::Acquire);

        h.state_mut().run_session();

        let app = h.state();
        assert!(app.session.is_none(), "no session should be installed");
        assert!(!app.status.is_empty(), "the failure must be reported");
        assert_eq!(
            app.model.read_recover().entries.len(),
            20,
            "the loaded log must survive a failed session start"
        );
        assert_eq!(
            app.model.read_recover().file_path.as_deref(),
            Some(viewed.as_path()),
            "the source must still be the file the user had open"
        );
        assert_eq!(
            app.source_epoch.load(Ordering::Acquire),
            epoch_before,
            "nothing was replaced, so the epoch must not advance"
        );
        assert!(
            app.recording.is_none(),
            "no recording should be installed either"
        );
    }

    /// A failed Run must not leave an empty fragment of the recording file it
    /// created behind. The writer is created before the spawn — the step that
    /// actually fails — so without cleanup every aborted Run littered the
    /// recordings directory with a zero-byte file that looks like a capture.
    #[test]
    fn a_failed_session_start_leaves_no_recording_fragment() {
        let mut h = harness();
        h.step();
        // An override that cannot be spawned, so the failure is deterministic
        // and needs no device.
        h.state_mut().cfg.device.adb_path = Some("/nonexistent/path/to/adb".into());
        h.state_mut().transport = Transport::Adb;
        h.state_mut().selected_cmd = "logcat".into();

        h.state_mut().run_session();

        let dir = h
            .state()
            .recording_directory_override
            .as_ref()
            .unwrap()
            .clone();
        let leftover = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with("logfilter_"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            leftover, 0,
            "a failed start must not leave a fragment in the recordings directory {dir:?}"
        );
        assert!(
            h.state().last_recording.is_none(),
            "a recording that never started is not the last one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn preview_initialization_failure_preserves_view_and_tracks_finalization() {
        let mut h = harness();
        h.step();
        inject(h.state_mut(), 20);
        let viewed = PathBuf::from("previous.log");
        h.state_mut().model.write_recover().file_path = Some(viewed.clone());
        let old_writer =
            recording::Writer::create(h.state().recording_directory_override.as_ref().unwrap())
                .unwrap();
        let old = old_writer.state.clone();
        old_writer.record(std::io::Cursor::new(b"previous capture\n"));
        h.state_mut().last_recording = Some(old.clone());
        h.state_mut().cfg.device.adb_path = Some("/bin/sh".into());
        h.state_mut().selected_cmd = "-c 'printf captured; exec sleep 30'".into();
        let epoch = h.state().source_epoch.load(Ordering::Acquire);
        let mut failed = None;
        h.state_mut().run_session_with_preview(|state, _, _| {
            failed = Some(state);
            Err(std::io::Error::other(
                "injected preview initialization failure",
            ))
        });
        let app = h.state();
        let failed = failed.unwrap();
        assert!(app.session.is_none());
        assert!(app.recording.is_none());
        assert_eq!(app.source_epoch.load(Ordering::Acquire), epoch);
        assert_eq!(app.model.read_recover().entries.len(), 20);
        assert_eq!(app.model.read_recover().file_path.as_ref(), Some(&viewed));
        assert!(Arc::ptr_eq(app.last_recording.as_ref().unwrap(), &old));
        assert!(app
            .previous_recordings
            .iter()
            .any(|r| Arc::ptr_eq(r, &failed)));
        assert!(failed.path.exists(), "started captures must not be deleted");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !failed.finished.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(failed.error.lock_recover().is_none());
    }

    // ─── FilterSpec sync ─────────────────────────────────────────────────

    #[test]
    fn configuration_snapshot_includes_current_ui_and_device_state() {
        let mut h = harness();
        h.step();
        let app = h.state_mut();
        app.ui.find = "new find".into();
        app.ui.remove = "new remove".into();
        app.ui.highlight = "new highlight".into();
        app.ui.find_on = true;
        app.ui.remove_on = false;
        app.ui.highlight_on = true;
        app.ui.encoding = "local".into();
        app.ui.col_uid = true;
        app.ui.col_date = false;
        app.cached_col_widths[0] = 155.0;
        app.last_window_size = Some(egui::vec2(1500.0, 850.0));
        app.transport = Transport::Hdc;
        app.selected_cmd = "hilog -v time".into();
        app.selected_device = "new-device".into();
        app.sync_config_from_view();
        let text = toml::to_string(&app.cfg).unwrap();
        let saved: Config = toml::from_str(&text).unwrap();
        assert_eq!(saved.filters.find, "new find");
        assert_eq!(saved.filters.remove, "new remove");
        assert_eq!(saved.filters.highlight, "new highlight");
        assert_eq!(saved.filters.find_on, Some(true));
        assert_eq!(saved.filters.remove_on, Some(false));
        assert_eq!(saved.filters.highlight_on, Some(true));
        assert_eq!(saved.view.encoding, "local");
        assert!(saved.view.columns_visible[6]);
        assert!(!saved.view.columns_visible[1]);
        assert_eq!(saved.view.columns[0], 155.0);
        assert_eq!((saved.window.width, saved.window.height), (1500.0, 850.0));
        assert_eq!(saved.device.transport, Transport::Hdc);
        assert_eq!(saved.device.selected_device, "new-device");
        assert_eq!(saved.device.selected_cmd, "hilog -v time");
    }

    #[test]
    fn export_destination_guard_protects_previous_recordings() {
        let mut h = harness();
        h.step();
        let writer =
            recording::Writer::create(h.state().recording_directory_override.as_ref().unwrap())
                .unwrap();
        let recorded = writer.state.clone();
        writer.record(std::io::Cursor::new(b"original\n"));
        h.state_mut()
            .retired_recording_paths
            .insert(recorded.path.clone());
        assert!(h.state().recording_destination_is_protected(&recorded.path));
        let alias = recorded.path.with_extension("alias");
        std::fs::hard_link(&recorded.path, &alias).unwrap();
        assert!(h.state().recording_destination_is_protected(&alias));
        let ordinary = recorded.path.with_extension("export");
        std::fs::write(&ordinary, b"old export").unwrap();
        assert!(!h.state().recording_destination_is_protected(&ordinary));
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_file(ordinary).unwrap();
    }

    #[test]
    fn local_view_export_requests_repaint_on_completion() {
        let mut h = harness();
        h.step();
        inject(h.state_mut(), 3);
        let (generation, indices) = {
            let model = h.state().model.read_recover();
            (model.source_generation, model.filtered.clone())
        };
        let destination = h
            .state()
            .recording_directory_override
            .as_ref()
            .unwrap()
            .with_extension("export");
        let (tx, rx) = crossbeam_channel::unbounded();
        h.state().ctx.set_request_repaint_callback(move |_| {
            let _ = tx.send(());
        });
        h.state_mut()
            .start_view_export(generation, indices, destination.clone());
        // The export must (a) request a repaint while the UI is idle and (b)
        // have its result consumed by a subsequent frame. Neither is race-free
        // to observe in one shot: an unrelated background repaint (e.g. the
        // initial filter pass) can fire the callback before the export
        // finishes, and egui's one-shot repaint state can defer the export's
        // own callback until the next frame runs. So keep stepping until the
        // result is consumed, then assert a repaint was requested somewhere
        // along the way.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while h.state().save_result_rx.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "export result was never consumed"
            );
            h.step();
        }
        assert!(
            rx.try_recv().is_ok(),
            "export completion must request a repaint of the idle UI"
        );
        assert!(destination.exists());
        std::fs::remove_file(destination).unwrap();
    }

    #[test]
    fn filter_spec_reflects_ui_state_after_notify() {
        let mut h = harness();
        h.run();

        let app = h.state_mut();
        app.ui.find = "hello".into();
        app.ui.find_on = true;
        app.ui.remove = "spam".into();
        app.ui.remove_on = true;
        app.ui.bookmarks_only = true;
        app.notify_filter();

        let spec = app.shared_filter.read().unwrap();
        assert_eq!(spec.find, vec!["hello"]);
        assert_eq!(spec.remove, vec!["spam"]);
        assert!(spec.bookmarks_only);
    }

    #[test]
    fn disallowed_tags_propagates_to_spec() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        h.run();

        h.state_mut().add_remove_tag("BadTag");

        let spec = h.state().shared_filter.read().unwrap();
        assert!(spec.disallowed_tags.contains("BadTag"));
        assert!(h.state().ui.allowed_tags.is_none());
    }

    // ─── Render with data (smoke) ────────────────────────────────────────

    #[test]
    fn render_200_entries_with_filters_no_panic() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 200);
        h.state_mut().ui.find = "msg 1".into();
        h.state_mut().ui.find_on = true;
        h.state_mut().ui.highlight = "Tag".into();
        h.state_mut().ui.highlight_on = true;
        h.state_mut().notify_filter();
        // Drive multiple frames with active filters + highlights
        h.run();
        h.run();
        h.run();
    }

    #[test]
    fn all_rows_filtered_out_renders_no_matches_hint_without_panic() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.run();
        // A Find term that matches nothing hides every row.
        h.state_mut().ui.find = "zzz_no_such_token_zzz".into();
        h.state_mut().ui.find_on = true;
        h.state_mut().notify_filter();
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.run(); // renders the no-matches hint (must not panic)

        let m = h.state().model.read().unwrap();
        assert!(!m.entries.is_empty(), "entries stay loaded");
        assert!(
            m.filtered.is_empty(),
            "a non-matching Find should hide every row, got {} visible",
            m.filtered.len()
        );
    }

    #[test]
    fn f2_jumps_to_previous_bookmark() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 30);
        h.state_mut().toggle_bookmark(5);
        h.state_mut().toggle_bookmark(20);
        h.state_mut().select_filtered_row_with_len(25, 30);
        h.run();

        // F2 = previous bookmark
        h.key_press(egui::Key::F2);
        h.run();
        assert!(
            h.state().selected_rows.contains(&20),
            "F2 should jump back to bookmark 20"
        );

        h.key_press(egui::Key::F2);
        h.run();
        assert!(
            h.state().selected_rows.contains(&5),
            "F2 again should jump back to bookmark 5"
        );
    }

    #[test]
    fn page_down_key_jumps_forward() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 200);
        h.state_mut().select_filtered_row_with_len(0, 200);
        h.run(); // let the table render and set visible_table_rows

        h.key_press(egui::Key::PageDown);
        h.run();

        let pos = *h.state().selected_rows.iter().next().unwrap();
        // Should jump forward by at least 1 row (actual page size depends on harness layout)
        assert!(pos > 0, "PageDown should move forward from 0, got {pos}");
    }

    #[test]
    fn page_down_pages_from_cursor_not_arbitrary_selection() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 300);
        // Selection member at row 0, but the cursor is far away at 100. Paging
        // must follow the cursor (deterministic), not the HashSet member.
        h.state_mut().selected_rows.clear();
        h.state_mut().selected_rows.insert(0);
        h.state_mut().selection_cursor = Some(100);
        h.state_mut().selection_anchor = Some(100);
        h.run(); // set visible_table_rows

        h.key_press(egui::Key::PageDown);
        h.run();

        let pos = *h.state().selected_rows.iter().next().unwrap();
        assert!(
            pos > 100,
            "PageDown must page from the cursor (100), not the selection member (0); got {pos}"
        );
    }

    #[test]
    fn f3_bookmark_jump_starts_from_cursor_not_arbitrary_selection() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 300);
        h.state_mut().toggle_bookmark(50);
        h.state_mut().toggle_bookmark(150);
        // Selection member at row 0, cursor at 100. Forward jump from the cursor
        // should reach bookmark 150 — not 50 (which is what a jump from row 0 gives).
        h.state_mut().selected_rows.clear();
        h.state_mut().selected_rows.insert(0);
        h.state_mut().selection_cursor = Some(100);
        h.state_mut().selection_anchor = Some(100);
        h.run();

        h.key_press(egui::Key::F3);
        h.run();

        assert!(
            h.state().selected_rows.contains(&150),
            "F3 should jump from the cursor (100) to bookmark 150, got {:?}",
            h.state().selected_rows
        );
    }

    #[test]
    fn editing_highlight_keeps_selection() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.state_mut().select_filtered_row_with_len(5, 20);
        h.run();
        assert!(h.state().selected_rows.contains(&5));

        // Simulate the user typing into the Highlight field. Highlight is visual
        // only, so it must not clear the row selection (which notify_filter does).
        h.ctx
            .memory_mut(|m| m.request_focus(egui::Id::new("filter_highlight_edit")));
        h.run();
        h.event(egui::Event::Text("err".into()));
        h.run();

        assert_eq!(
            h.state().ui.highlight,
            "err",
            "highlight text should update"
        );
        assert!(
            h.state().selected_rows.contains(&5),
            "editing Highlight must not clear the row selection"
        );
    }

    #[test]
    fn page_up_key_jumps_back() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 200);
        h.state_mut().select_filtered_row_with_len(100, 200);
        h.run();

        h.key_press(egui::Key::PageUp);
        h.run();

        let pos = *h.state().selected_rows.iter().next().unwrap();
        assert!(pos < 100, "PageUp from 100 should move backward, got {pos}");
    }

    #[test]
    fn ctrl_plus_minus_changes_font_size() {
        let mut h = harness();
        h.run();
        let initial = h.state().cfg.view.font_size;

        // Ctrl+= (plus) should increase
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Equals);
        h.run();
        assert!(
            h.state().cfg.view.font_size > initial,
            "Ctrl+= should increase font size from {initial}, got {}",
            h.state().cfg.view.font_size
        );

        // Ctrl+- should decrease
        let before_minus = h.state().cfg.view.font_size;
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Minus);
        h.run();
        assert!(
            h.state().cfg.view.font_size < before_minus,
            "Ctrl+- should decrease font size from {before_minus}, got {}",
            h.state().cfg.view.font_size
        );
    }

    #[test]
    fn ctrl_zero_resets_font_size() {
        let mut h = harness();
        h.run();
        // Increase font first
        h.state_mut().cfg.view.font_size = 17.0;
        h.run();

        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num0);
        h.run();

        assert_eq!(
            h.state().cfg.view.font_size,
            13.0,
            "Ctrl+0 should reset to default 13.0"
        );
    }

    // ─── Edge cases ──────────────────────────────────────────────────────

    #[test]
    fn arrow_down_on_empty_table_no_panic() {
        let mut h = harness();
        h.run();
        // No data injected — table is empty
        h.key_press(egui::Key::ArrowDown);
        h.run();
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        h.run();
        // No panic = success
        assert!(h.state().selected_rows.is_empty());
    }

    #[test]
    fn shift_arrow_direction_change_shrinks_range() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 30);
        h.state_mut().select_filtered_row_with_len(15, 30);
        h.run();

        // Extend down 3
        for _ in 0..3 {
            h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
            h.run();
        }
        assert_eq!(h.state().selected_rows.len(), 4); // 15..=18

        // Now reverse: up 2 — range should shrink to 15..=16
        for _ in 0..2 {
            h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowUp);
            h.run();
        }
        assert_eq!(h.state().selected_rows.len(), 2); // 15..=16
        assert_eq!(h.state().selection_cursor, Some(16));
    }

    #[test]
    fn rapid_arrow_down_moves_multiple_rows() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 50);
        h.state_mut().select_filtered_row_with_len(0, 50);
        h.run();

        for _ in 0..10 {
            h.key_press(egui::Key::ArrowDown);
            h.run();
        }
        assert!(h.state().selected_rows.contains(&10));
    }

    // ─── adb Run / Pause / Stop lifecycle ────────────────────────────────

    #[test]
    fn run_session_clears_model_and_selection() {
        let mut h = harness();
        h.step();
        inject(h.state_mut(), 50);
        h.state_mut().select_filtered_row_with_len(10, 50);
        h.step();

        assert!(!h.state().model.read().unwrap().entries.is_empty());
        assert!(!h.state().selected_rows.is_empty());

        // The view is replaced when the session actually starts, and not before:
        // a failed start now keeps the loaded log (see
        // `a_failed_session_start_keeps_the_loaded_log`). Point the transport at
        // a stand-in that is certain to spawn, so the clearing path is exercised
        // without depending on adb being installed — this assertion used to pass
        // on a developer machine with adb on PATH and fail on CI without it.
        #[cfg(unix)]
        {
            h.state_mut().cfg.device.adb_path = Some("/bin/sh".into());
            h.state_mut().transport = Transport::Adb;
            h.state_mut().selected_cmd = "-c 'exec sleep 30'".into();
        }

        h.state_mut().run_session();

        let started = h.state().session.is_some();
        let cleared = h.state().model.read().unwrap().entries.is_empty();
        assert_eq!(
            started, cleared,
            "the view must be replaced exactly when the session starts"
        );
        #[cfg(unix)]
        assert!(started, "the stand-in binary must have spawned");
        if started {
            assert!(h.state().selected_rows.is_empty());
            assert_eq!(h.state().selection_anchor, None);
        }
        h.state_mut().stop_session();
    }

    #[test]
    fn run_session_preserves_column_filters() {
        use crate::model::LevelMask;
        let mut h = harness();
        h.step();

        // User narrows the view by level/PID/TID/tag before restarting capture.
        h.state_mut().ui.allowed_levels = Some(LevelMask::E);
        h.state_mut().ui.allowed_pids = Some(std::collections::HashSet::from(["100".to_string()]));
        h.state_mut().ui.allowed_tids = Some(std::collections::HashSet::from(["200".to_string()]));
        h.state_mut().ui.allowed_tags = Some(std::collections::HashSet::from(["Tag0".to_string()]));
        h.state_mut().ui.disallowed_tags.insert("Tag1".to_string());

        // Run/Restart re-monitors the same source: filters must survive.
        h.state_mut().run_session();

        assert_eq!(h.state().ui.allowed_levels, Some(LevelMask::E));
        assert_eq!(
            h.state().ui.allowed_pids,
            Some(std::collections::HashSet::from(["100".to_string()]))
        );
        assert_eq!(
            h.state().ui.allowed_tids,
            Some(std::collections::HashSet::from(["200".to_string()]))
        );
        assert_eq!(
            h.state().ui.allowed_tags,
            Some(std::collections::HashSet::from(["Tag0".to_string()]))
        );
        assert!(h.state().ui.disallowed_tags.contains("Tag1"));
    }

    #[test]
    fn stop_session_when_no_session_is_noop() {
        let mut h = harness();
        h.run();
        assert!(h.state().session.is_none());
        h.state_mut().stop_session();
        // No panic, status unchanged
    }

    #[cfg(unix)]
    #[test]
    fn stdout_eof_keeps_the_ui_responsive_and_stop_enabled() {
        let gate =
            std::env::temp_dir().join(format!("lf_ui_stdout_eof_{}.gate", std::process::id()));
        let worker_gate = gate.clone();
        let (done_tx, done_rx) = bounded(1);
        let worker = std::thread::spawn(move || {
            let mut h = harness();
            h.step();
            let script = format!(
                "exec 1>&-; while [ ! -e {} ]; do sleep 0.01; done",
                shlex::try_quote(worker_gate.to_str().unwrap()).unwrap()
            );
            let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
            let app = h.state_mut();
            app.session = Some(
                transport::Session::start(
                    Transport::Adb,
                    Some("/bin/sh"),
                    None,
                    &cmd,
                    app.line_tx.clone(),
                    app.source_epoch.load(Ordering::Acquire),
                )
                .unwrap(),
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !h.state().session.as_ref().unwrap().stdout_ended() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            // This frame used to block in child.wait(), before handling input.
            h.step();
            assert!(
                h.state().session.is_some(),
                "live child must remain stoppable"
            );
            h.get_by_label(tr!("stop").as_str()).click();
            h.step();
            assert!(h.state().session.is_none());
            done_tx.send(()).unwrap();
        });
        let result = done_rx.recv_timeout(Duration::from_secs(10));
        // Release the mock process even if a regression blocks the UI worker.
        std::fs::write(&gate, b"").unwrap();
        result.expect("UI blocked after stdout EOF");
        worker.join().unwrap();
        std::fs::remove_file(gate).unwrap();
    }

    #[test]
    fn toggle_pause_when_no_session_is_noop() {
        let mut h = harness();
        h.run();
        assert!(h.state().session.is_none());
        h.state_mut().toggle_pause();
        // No panic
    }

    // ─── Open local file ─────────────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn disk_recording_survives_pause_clear_and_resume_after_process_exit() {
        let mut h = harness();
        h.step();
        let gate1 = std::env::temp_dir().join(format!("lf_disk_ui_gate1_{}", std::process::id()));
        let gate2 = std::env::temp_dir().join(format!("lf_disk_ui_gate2_{}", std::process::id()));
        let paused_done =
            std::env::temp_dir().join(format!("lf_disk_ui_paused_done_{}", std::process::id()));
        let script = format!(
            "printf 'first\\n'; while [ ! -e {} ]; do sleep 0.01; done; printf 'second\\n'; touch {}; while [ ! -e {} ]; do sleep 0.01; done; printf 'third\\n'",
            shlex::try_quote(gate1.to_str().unwrap()).unwrap(),
            shlex::try_quote(paused_done.to_str().unwrap()).unwrap(),
            shlex::try_quote(gate2.to_str().unwrap()).unwrap()
        );
        h.state_mut().cfg.device.adb_path = Some("/bin/sh".into());
        h.state_mut().selected_cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
        h.state_mut().run_session();
        let state = h.state().recording.as_ref().unwrap().clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while h.state().model.read_recover().entries.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        h.state_mut().toggle_pause();
        h.state_mut().clear();
        std::fs::write(&gate1, b"").unwrap();
        while !paused_done.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert_eq!(std::fs::read(&state.path).unwrap(), b"first\n");
        h.state_mut().toggle_pause();
        std::fs::write(&gate2, b"").unwrap();
        while !state.finished.load(Ordering::Acquire) || h.state().session.is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert_eq!(std::fs::read(&state.path).unwrap(), b"first\nthird\n");
        while h.state().model.read_recover().entries.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        let m = h.state().model.read_recover();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].raw(), "third");
        drop(m);
        assert!(state.error.lock_recover().is_none());
        let old_path = state.path.clone();
        h.state_mut().run_session();
        assert_ne!(h.state().recording.as_ref().unwrap().path, old_path);
        assert_eq!(std::fs::read(&old_path).unwrap(), b"first\nthird\n");
        h.state_mut().stop_session();
        std::fs::remove_file(gate1).unwrap();
        std::fs::remove_file(gate2).unwrap();
        std::fs::remove_file(paused_done).unwrap();
    }

    #[test]
    fn unavailable_recording_directory_prevents_capture_start() {
        let mut h = harness();
        h.step();
        let blocked = h
            .state()
            .recording_directory_override
            .as_ref()
            .unwrap()
            .with_extension("file");
        std::fs::write(&blocked, b"not a directory").unwrap();
        h.state_mut().recording_directory_override = Some(blocked.clone());
        h.state_mut().run_session();
        assert!(h.state().session.is_none());
        assert!(h.state().recording.is_none());
        assert!(!h.state().status.is_empty());
        std::fs::remove_file(blocked).unwrap();
    }

    #[test]
    fn window_close_waits_for_recording_finalization_without_blocking_frames() {
        let mut h = harness();
        h.step();
        let writer =
            recording::Writer::create(h.state().recording_directory_override.as_ref().unwrap())
                .unwrap();
        let state = writer.state.clone();
        h.state_mut().recording = Some(state.clone());
        h.input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        h.step();
        assert!(h.state().closing);
        assert!(!h.state().close_ready);
        writer.record(std::io::Cursor::new(b"final bytes\n"));
        h.step();
        assert!(h.state().close_ready);
        assert_eq!(std::fs::read(&state.path).unwrap(), b"final bytes\n");
    }

    #[test]
    fn window_close_reports_failure_instead_of_silently_exiting() {
        let mut h = harness();
        h.step();
        let writer =
            recording::Writer::create(h.state().recording_directory_override.as_ref().unwrap())
                .unwrap();
        h.state_mut().recording = Some(writer.state.clone());
        drop(writer); // An unfinished writer is marked failed, not saved.
        assert!(h
            .state()
            .recording
            .as_ref()
            .unwrap()
            .finished
            .load(Ordering::Acquire));
        h.input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        h.step();
        assert!(h.state().closing);
        assert!(!h.state().close_ready);
        assert!(h.state().exit_recording_error.is_some());
    }

    #[test]
    fn oversized_initial_line_reports_a_load_error_in_the_ui() {
        let mut h = harness();
        h.step();
        let path = std::env::temp_dir().join(format!("lf_oversized_ui_{}.log", std::process::id()));
        std::fs::File::create(&path)
            .unwrap()
            .set_len(100 * 1024 * 1024)
            .unwrap();
        h.state_mut().open_file(&path).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !h.state().status.contains("decoded limit") {
            assert!(
                std::time::Instant::now() < deadline,
                "load error was not displayed"
            );
            std::thread::sleep(Duration::from_millis(10));
            h.step();
        }
        assert!(h.state().model.read_recover().entries.is_empty());
        assert!(h.state().detected_encoding.lock_recover().is_none());
        h.state_mut().clear();
        std::fs::remove_file(path).unwrap();
    }

    /// Switching source must not leave the view pointing at rows that no longer
    /// exist. The selection, the scroll request and the column-picker cache are
    /// all keyed on a row index or an entry count, and every one of them used to
    /// be cleared at some reset sites but not others; see `reset_row_view`.
    #[test]
    fn opening_a_file_drops_a_selection_and_scroll_from_the_previous_source() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.run();

        // Establish a selection, a cursor, an anchor and a pending scroll.
        h.state_mut().goto_line(7);
        h.state_mut().selection_anchor = Some(7);
        h.state_mut().cached_picker_col = Some(PickerCol::Tag);
        assert!(h.state().selected_rows.contains(&7));
        assert_eq!(h.state().pending_scroll, Some(7));

        let tmp =
            std::env::temp_dir().join(format!("lf_reset_row_view_{}.log", std::process::id()));
        std::fs::write(&tmp, "01-01 10:00:00.000  100  200 I Other: only line\n").unwrap();
        h.state_mut().open_file(&tmp).unwrap();

        let app = h.state();
        assert!(
            app.selected_rows.is_empty(),
            "a selection from the previous source must not survive"
        );
        assert_eq!(app.selection_anchor, None, "anchor must not survive");
        assert_eq!(app.selection_cursor, None, "cursor must not survive");
        assert_eq!(
            app.pending_scroll, None,
            "a scroll to a row of the previous source must not survive"
        );
        assert_eq!(
            app.cached_picker_col, None,
            "the picker cache is keyed on entry count, which two sources can share"
        );

        std::fs::remove_file(tmp).unwrap();
    }

    #[test]
    fn open_file_loads_entries_into_model() {
        let mut h = harness();
        h.step();

        // Write a small threadtime logcat file
        let tmp = std::env::temp_dir().join(format!("lf_open_{}.log", std::process::id()));
        std::fs::write(
            &tmp,
            "\
01-01 10:00:00.000  100  200 I Tag1: first line\n\
01-01 10:00:01.000  100  200 W Tag2: second line\n\
01-01 10:00:02.000  100  200 E Tag1: third line\n\
",
        )
        .unwrap();

        let result = h.state_mut().open_file(&tmp);
        assert!(
            result.is_ok(),
            "open_file should succeed: {:?}",
            result.err()
        );

        // Give the ingest thread time to process
        std::thread::sleep(std::time::Duration::from_millis(100));
        h.step();

        let m = h.state().model.read().unwrap();
        assert_eq!(
            m.entries.len(),
            3,
            "should have 3 entries, got {}",
            m.entries.len()
        );
        assert_eq!(m.file_path.as_ref().unwrap(), &tmp);
        assert_eq!(m.entries[0].tag(), "Tag1");
        assert_eq!(m.entries[1].tag(), "Tag2");
        assert_eq!(m.entries[2].level, crate::model::LevelMask::E);
        drop(m);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn open_file_populates_detected_encoding() {
        let mut h = harness();
        h.step();
        let tmp = std::env::temp_dir().join(format!("lf_enc_disp_{}.log", std::process::id()));
        std::fs::write(&tmp, "01-01 10:00:00.000  1  2 I T: 中文 abc\n").unwrap();
        h.state_mut().open_file(&tmp).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        h.step();
        let enc = h.state().detected_encoding.lock_recover().clone();
        assert_eq!(
            enc.as_deref(),
            Some("UTF-8"),
            "status bar should reflect the actually-used encoding"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn a_full_log_stops_recording_but_keeps_draining_the_channel() {
        let mut h = harness();
        h.run();

        // Pretend the log has already reached its budget.
        h.state().model.write().unwrap().estimated_bytes = u64::MAX;
        let epoch = h.state().source_epoch.load(Ordering::Acquire);
        for i in 0..3 {
            h.state()
                .line_tx
                .send((epoch, format!("line {i}")))
                .unwrap();
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !h.state().recording_full.load(Ordering::Relaxed)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            h.state().recording_full.load(Ordering::Relaxed),
            "reaching the budget must stop recording"
        );
        assert!(
            h.state().line_tx.is_empty(),
            "a full log must still drain the channel, or the device's pipe backs up"
        );
        assert_eq!(
            h.state().model.read().unwrap().entries.len(),
            0,
            "a full log must not add rows"
        );

        // Clearing frees the budget, so recording resumes with the new epoch.
        h.state_mut().clear();
        assert!(!h.state().recording_full.load(Ordering::Relaxed));
        let epoch = h.state().source_epoch.load(Ordering::Acquire);
        h.state()
            .line_tx
            .send((epoch, "after clear".into()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.state().model.read().unwrap().entries.is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !h.state().model.read().unwrap().entries.is_empty(),
            "clearing must resume recording"
        );
    }

    #[test]
    fn a_full_log_is_reported_once_and_clearing_resumes_recording() {
        let mut h = harness();
        h.run();

        // The ingest thread sets this once the log reaches its memory budget.
        h.state().recording_full.store(true, Ordering::Relaxed);
        h.run();
        assert_eq!(
            h.state().status,
            tr!("status_log_full"),
            "stopped recording must say so, not just freeze the table"
        );

        // Reported once: it must not keep overwriting later statuses every frame.
        h.state_mut().status = "other".into();
        h.run();
        assert_eq!(h.state().status, "other");

        // Clearing frees the budget, so recording resumes and the notice can fire again.
        h.state_mut().clear();
        h.run();
        assert!(
            !h.state().recording_full.load(Ordering::Relaxed),
            "clearing must lift the cap"
        );

        h.state().recording_full.store(true, Ordering::Relaxed);
        h.run();
        assert_eq!(h.state().status, tr!("status_log_full"));
    }

    #[test]
    fn toggling_auto_scroll_on_runs_jump_path_without_panic() {
        // Turning Auto-scroll ON requests a jump to the bottom (pending_scroll),
        // which the table then consumes within the same frame — so it can't be
        // observed after run(). This exercises the toggle path end-to-end and
        // guards it against panics (e.g. the model read / empty-filtered guard).
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 50);
        h.state_mut().auto_scroll = false;
        h.run();

        let label = tr!("auto_scroll");
        h.get_by_label(label.as_str()).click();
        h.run();
        assert!(h.state().auto_scroll, "clicking should turn Auto-scroll on");
    }

    #[test]
    fn open_file_tails_appended_lines_without_moving_scroll() {
        let mut h = harness();
        h.step();

        let tmp = std::env::temp_dir().join(format!("lf_tail_e2e_{}.log", std::process::id()));
        std::fs::write(
            &tmp,
            "01-01 10:00:00.000  100  200 I Tag1: first\n\
             01-01 10:00:01.000  100  200 W Tag2: second\n",
        )
        .unwrap();

        h.state_mut().open_file(&tmp).unwrap();
        // Poll for the initial 2 lines rather than a fixed sleep (flakes on CI).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while h.state().model.read().unwrap().entries.len() != 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }
        assert_eq!(h.state().model.read().unwrap().entries.len(), 2);
        // Tailing must not hijack the viewport.
        assert_eq!(
            h.state().pending_scroll,
            None,
            "tail must not force a scroll"
        );

        // Append two more lines to the file on disk.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(b"01-01 10:00:02.000  100  200 E Tag1: third\n")
                .unwrap();
            f.write_all(b"01-01 10:00:03.000  100  200 I Tag3: fourth\n")
                .unwrap();
        }

        // Poll until the appended lines are tailed in (500ms poll + ingest).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while h.state().model.read().unwrap().entries.len() != 4
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }

        let m = h.state().model.read().unwrap();
        assert_eq!(
            m.entries.len(),
            4,
            "appended lines should be tailed in, got {}",
            m.entries.len()
        );
        assert_eq!(m.entries[3].tag(), "Tag3");
        drop(m);
        assert_eq!(
            h.state().pending_scroll,
            None,
            "tail still must not move scroll"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn open_file_reloads_on_truncation() {
        let mut h = harness();
        h.step();

        let tmp = std::env::temp_dir().join(format!("lf_tail_rot_{}.log", std::process::id()));
        std::fs::write(
            &tmp,
            "01-01 10:00:00.000  100  200 I Tag1: alpha\n\
             01-01 10:00:01.000  100  200 I Tag1: beta\n\
             01-01 10:00:02.000  100  200 I Tag1: gamma\n",
        )
        .unwrap();
        h.state_mut().open_file(&tmp).unwrap();

        // Poll for the initial 3 lines to ingest rather than assuming a fixed
        // delay — the tail poll (500ms) + ingest thread run at their own pace, so
        // fixed sleeps flake on slow/loaded CI.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while h.state().model.read().unwrap().entries.len() != 3
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }
        assert_eq!(
            h.state().model.read().unwrap().entries.len(),
            3,
            "initial load should ingest 3 lines"
        );

        // Rotate: replace with a shorter file (fewer bytes than already read).
        std::fs::write(&tmp, "01-01 10:10:00.000  100  200 W Tag9: rotated\n").unwrap();

        // Poll until the rotation is picked up: tail poll → reload_request →
        // reload → ingest the new, shorter file.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            {
                let m = h.state().model.read().unwrap();
                if m.entries.len() == 1 && m.entries[0].tag() == "Tag9" {
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rotation was not reflected in time; entries = {}",
                h.state().model.read().unwrap().entries.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }

        let m = h.state().model.read().unwrap();
        assert_eq!(
            m.entries.len(),
            1,
            "after rotation the model reflects the new, shorter file"
        );
        assert_eq!(m.entries[0].tag(), "Tag9");
        drop(m);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn open_file_nonexistent_returns_error() {
        let mut h = harness();
        h.step();

        let result = h.state_mut().open_file(std::path::Path::new(
            "/tmp/nonexistent_logfilter_test_xyz.log",
        ));
        assert!(result.is_err(), "open_file on nonexistent path should fail");
    }

    #[test]
    fn open_file_clears_previous_data() {
        let mut h = harness();
        h.step();
        inject(h.state_mut(), 50);
        h.state_mut().toggle_bookmark(10);
        h.state_mut().select_filtered_row_with_len(20, 50);
        h.step();

        // Write a new file and open it
        let tmp = std::env::temp_dir().join(format!("lf_open2_{}.log", std::process::id()));
        std::fs::write(&tmp, "01-01 10:00:00.000  1  1 I T: msg\n").unwrap();

        h.state_mut().open_file(&tmp).unwrap();

        // Previous selection and bookmarks must be gone
        assert!(h.state().selected_rows.is_empty());
        assert_eq!(h.state().selection_anchor, None);
        // Model was cleared (old entries gone; new file loading in background)
        let m = h.state().model.read().unwrap();
        assert!(m.bookmarks.is_empty());
        drop(m);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn open_different_file_resets_column_filters() {
        use crate::model::LevelMask;
        let mut h = harness();
        h.step();

        let a = std::env::temp_dir().join(format!("lf_srcA_{}.log", std::process::id()));
        std::fs::write(&a, "01-01 10:00:00.000  1  1 I T: msg\n").unwrap();
        h.state_mut().open_file(&a).unwrap();

        // Filters set against file A, then a *different* file B is opened.
        h.state_mut().ui.allowed_levels = Some(LevelMask::E);
        h.state_mut().ui.allowed_pids = Some(std::collections::HashSet::from(["1".to_string()]));

        let b = std::env::temp_dir().join(format!("lf_srcB_{}.log", std::process::id()));
        std::fs::write(&b, "02-02 11:00:00.000  9  9 W T: other\n").unwrap();
        h.state_mut().open_file(&b).unwrap();

        // Unrelated values would hide the new file's data — must be cleared.
        assert_eq!(h.state().ui.allowed_levels, None);
        assert_eq!(h.state().ui.allowed_pids, None);

        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    #[test]
    fn reopen_same_file_keeps_column_filters() {
        use crate::model::LevelMask;
        let mut h = harness();
        h.step();

        let p = std::env::temp_dir().join(format!("lf_same_{}.log", std::process::id()));
        std::fs::write(&p, "01-01 10:00:00.000  1  1 I T: msg\n").unwrap();
        h.state_mut().open_file(&p).unwrap();

        h.state_mut().ui.allowed_levels = Some(LevelMask::I);
        h.state_mut().ui.allowed_tags = Some(std::collections::HashSet::from(["T".to_string()]));

        // Reloading the same path (mirrors a truncation/rotation reload) keeps
        // filters, since the values still refer to the same source.
        h.state_mut().open_file(&p).unwrap();

        assert_eq!(h.state().ui.allowed_levels, Some(LevelMask::I));
        assert_eq!(
            h.state().ui.allowed_tags,
            Some(std::collections::HashSet::from(["T".to_string()]))
        );

        let _ = std::fs::remove_file(&p);
    }

    // ─── Bookmarks + filter interaction ──────────────────────────────────

    #[test]
    fn bookmark_toggle_with_bookmarks_only_active() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.run();

        // Enable bookmarks_only
        h.state_mut().ui.bookmarks_only = true;
        h.state_mut().notify_filter();
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.run();

        // Toggle bookmark — should not panic regardless of bookmarks_only state
        h.state_mut().toggle_bookmark(5);
        assert!(h.state().model.read().unwrap().bookmarks.contains(&5));

        // Toggle again to remove
        h.state_mut().toggle_bookmark(5);
        assert!(!h.state().model.read().unwrap().bookmarks.contains(&5));
    }

    #[test]
    fn goto_visible_row_selects_and_scrolls() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20); // filtered = 0..20, all visible
        h.run();

        h.state_mut().goto_line(7); // user typed line 8
        assert!(h.state().selected_rows.contains(&7));
        assert_eq!(h.state().pending_scroll, Some(7));
        assert_eq!(h.state().selection_cursor, Some(7));
        assert!(h.state().status.is_empty(), "no error status on a hit");
    }

    #[test]
    fn goto_out_of_range_reports_and_does_not_select() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        h.run();

        h.state_mut().goto_line(999);
        assert!(
            h.state().selected_rows.is_empty(),
            "out-of-range goto must not select"
        );
        assert_eq!(h.state().pending_scroll, None);
        assert!(!h.state().status.is_empty(), "should report out of range");
    }

    #[test]
    fn goto_filtered_row_reports_and_scrolls_to_nearest() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        // Hide odd rows: filtered keeps only even entry indices (0,2,4,...,18).
        {
            let mut m = h.state().model.write().unwrap();
            m.filtered = (0..20u32).filter(|i| i % 2 == 0).collect();
        }
        h.run();

        // Line 10 (row index 9) is odd → hidden. Nearest visible by
        // partition_point is entry 10, which sits at position 5 in `filtered`.
        h.state_mut().goto_line(9);
        assert!(
            h.state().selected_rows.is_empty(),
            "hidden goto must not select"
        );
        assert!(
            !h.state().status.is_empty(),
            "should report filtered-hidden"
        );
        assert_eq!(
            h.state().pending_scroll,
            Some(5),
            "should scroll to nearest visible row"
        );
    }

    #[test]
    fn goto_filtered_with_empty_filtered_no_panic() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 20);
        {
            let mut m = h.state().model.write().unwrap();
            m.filtered.clear(); // nothing visible
        }
        h.run();

        h.state_mut().goto_line(5); // exists but nothing is visible
        assert_eq!(h.state().pending_scroll, None);
        assert!(!h.state().status.is_empty());
    }
}
