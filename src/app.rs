use crate::capture_session::{CaptureSession, Event as CaptureEvent, StartError, StartOptions};
use crate::config::{self, parse_color, ColumnWidths, Config, Language, Theme};
use crate::filter::{FilterSpec, WorkBudget};
use crate::fonts::{bump_global_text_sizes, install_ui_font, list_user_font_stems};
#[cfg(test)]
use crate::io::send_utf8_lines;
use crate::io::{self, LineSender};
#[cfg(test)]
use crate::local_file_source::FailFileLoadSpawnGuard;
use crate::local_file_source::{LocalFileEvent, LocalFileRequest, LocalFileSource};
#[cfg(all(test, unix))]
use crate::lock::MutexExt;
use crate::log_view::{ExportEnd, ExportSnapshot, ExportSnapshotError, LogView};
use crate::memory;
use crate::model::{EncodingChoice, LevelMask, LogFormat, Model};
use crate::paged_document::{Navigation, PagedDocument, Update as PagedUpdate};
use crate::paged_file;
use crate::recording;
#[cfg(test)]
use crate::recording::Recording;
use crate::transport::{self, TransportConfig};
use anyhow::{anyhow, Result};
use crossbeam_channel::{bounded, Receiver};
use egui::text::LayoutJob;
use egui::{Color32, FontId, TextFormat};
use egui_extras::{Column, TableBuilder};
use egui_i18n::tr;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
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
    /// back to streaming) and the user re-runs the export. `source_epoch`
    /// identifies the document that produced the result.
    FileChanged {
        reason: String,
        source_epoch: u64,
    },
}

struct DeviceRefresh {
    transport: String,
    rx: Receiver<Result<Vec<String>, String>>,
}

// Reserve a group's measured size before rendering it so a wrapped parent can
// move the whole group to the next line rather than clip its final controls.
fn toolbar_group(ui: &mut egui::Ui, salt: &str, estimate: f32, add: impl FnOnce(&mut egui::Ui)) {
    let id = egui::Id::unique(salt);
    let width = ui.data(|data| data.get_temp::<f32>(id)).unwrap_or(estimate);
    let response = ui.allocate_ui_with_layout(
        egui::vec2(width, ui.spacing().interact_size.y),
        egui::Layout::left_to_right(egui::Align::Center),
        add,
    );
    let measured = response.response.rect.width();
    ui.data_mut(|data| data.insert_temp(id, measured));
    if (measured - width).abs() > 0.5 {
        ui.ctx().request_discard("toolbar group width changed");
    }
}

fn filter_checkbox_width(ui: &egui::Ui, label: &str) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, ui.visuals().text_color());
    ui.spacing().icon_width + ui.spacing().icon_spacing + text.size().x
}

fn filter_edit(
    ui: &mut egui::Ui,
    enabled: &mut bool,
    text: &mut String,
    label: &str,
    id: &str,
    width: f32,
) -> bool {
    let toggled = ui.checkbox(enabled, label).changed();
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .id(egui::Id::unique(id))
            .font(FontId::monospace(13.0))
            .desired_width(width),
    );
    let changed = response.changed();
    response.on_hover_text(text.as_str());
    toggled || changed
}

pub struct App {
    pub cfg: Config,
    pub model: LogView,
    pub status: String,
    platform_error: Option<String>,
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
    // Populated at startup and refreshed on the rising edge of the Font menu.
    pub user_font_stems: Vec<(String, String)>,

    // Local-file loader line channel (byte- and line-bounded).
    pub line_tx: LineSender,
    capture: CaptureSession,
    closing: bool,
    close_ready: bool,
    recording_directory_override: Option<PathBuf>,
    /// Whether the Recent submenu was open on the previous frame, so the dead-link
    /// prune runs on the rising edge instead of on every repaint.
    recent_menu_open: bool,
    /// Whether the Format → Font submenu was open on the previous frame, so the
    /// directory scan runs on the rising edge instead of on every repaint.
    font_menu_open: bool,
    pub devices: Vec<String>,
    /// Whether a device probe already reported to the status bar. The startup
    /// probe must not replace a message produced while it was in flight.
    devices_probed: bool,
    pub selected_device: String,
    pub selected_cmd: String,
    /// Configured transport key. Explicit platforms override this selection.
    pub transport: String,
    pub auto_scroll: bool,
    /// Resident budget for the in-memory log, sampled once at startup
    /// (see [`crate::memory`]).
    log_budget: u64,
    paged_file_budget: u64,
    /// Local-file preview reached `log_budget`. Live device previews evict old
    /// cache rows instead; this flag never stops disk recording.
    /// Whether the local-file preview-limit notice has already been shown.
    record_full_reported: bool,
    /// Config text as last written by the autosave, so unchanged settings do not
    /// rewrite the file every few seconds.
    last_saved_config: String,
    /// When the next autosave check is due.
    next_config_save: std::time::Instant,
    /// Whether config writes are allowed. False when the original config could
    /// not be read (until an explicit backed-up replacement) and in tests.
    config_save_allowed: bool,
    /// The original unreadable config, kept so the user can explicitly back it
    /// up and replace it. `None` means normal saving is safe.
    config_unreadable: Option<config::UnreadableConfig>,
    /// Whether the backed-up replacement confirmation window is open.
    show_replace_config_confirm: bool,
    /// Result channel for an in-flight device-list probe (`adb devices` /
    /// `hdc list targets`). Keeping the probe off the UI thread prevents startup
    /// and the refresh button from freezing the window when the connector is
    /// slow or unavailable.
    device_refresh: Option<DeviceRefresh>,

    /// egui context, kept so background loaders/tail pollers can request a
    /// repaint and hand typed updates back to the UI thread.
    ctx: egui::Context,
    /// Resident local-file loader/follower. Dropping it after a source change
    /// supersedes the old worker through the shared source epoch.
    file_source: Option<LocalFileSource>,
    /// Encoding actually used for the current file load, resolved by the loader
    /// (notably "Local" → the sniffed UTF-8/legacy codepage). Shown in the status
    /// bar so the user sees the real encoding, not just their menu choice.
    /// `None` until the initial read finishes (or when the source is a device session).
    detected_encoding: Option<String>,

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
    cached_col_widths: ColumnWidths,
    /// Cached pixel-row buckets for the right-side bookmark/error indicator bar.
    indicator_cache: IndicatorCache,
    #[cfg(test)]
    last_gutter_rect: Option<egui::Rect>,
    #[cfg(test)]
    last_gutter_rows: Vec<(usize, u64, egui::Rangef)>,
    #[cfg(test)]
    last_table_scroll_offset_y: f32,
    /// Pending result from a background save_filtered() operation.
    save_result_rx: Option<crossbeam_channel::Receiver<SaveOutcome>>,
    /// Set by the background file-load thread when a mid-stream read error
    /// truncates a load, so the UI can tell the user the file loaded only
    /// partially instead of silently presenting it as complete.
    load_error: Option<String>,
    paged: Option<PagedDocument>,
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
    pub allowed_levels: Option<LevelMask>,

    // Encoding (set via Encoding menu)
    pub encoding: EncodingChoice,

    // Column visibility (View → Columns / right-click column header),
    // scoped by platform and command just like the configured field list.
    pub hidden_columns: config::HiddenColumns,

    pub goto_line: String,

    // Quick-filter toggles
    pub bookmarks_only: bool,

    // Picker panel state (open only when Some).
    pub picker: Option<PickerState>,

    // Help → About modal.
    pub show_about: bool,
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
    fn from_config(cfg: &Config) -> Self {
        Self {
            find: cfg.filters.find.clone(),
            find_on: cfg.filters.find_on,
            remove: cfg.filters.remove.clone(),
            remove_on: cfg.filters.remove_on,
            highlight: cfg.filters.highlight.clone(),
            highlight_on: cfg.filters.highlight_on,
            allowed_pids: None,
            allowed_tids: None,
            allowed_tags: None,
            allowed_levels: None,
            encoding: cfg.view.encoding,
            hidden_columns: cfg.view.hidden_columns.clone(),
            goto_line: String::new(),
            bookmarks_only: false,
            picker: None,
            show_about: false,
        }
    }

    fn column_visible(&self, platform: &str, command: &str, key: &str) -> bool {
        self.hidden_columns
            .get(platform)
            .and_then(|commands| commands.get(command))
            .map_or_else(
                || !config::DEFAULT_HIDDEN_COLUMNS.contains(&key),
                |hidden| !hidden.contains(key),
            )
    }

    fn set_column_visible(&mut self, platform: &str, command: &str, key: &str, visible: bool) {
        let hidden = self
            .hidden_columns
            .entry(platform.to_owned())
            .or_default()
            .entry(command.to_owned())
            .or_insert_with(|| {
                config::DEFAULT_HIDDEN_COLUMNS
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            });
        if visible {
            hidden.remove(key);
        } else {
            hidden.insert(key.to_owned());
        }
    }

    fn to_filter_spec(&self) -> FilterSpec {
        FilterSpec {
            allowed_levels: self.allowed_levels,
            allowed_pids: self.allowed_pids.clone(),
            allowed_tids: self.allowed_tids.clone(),
            allowed_tags: self.allowed_tags.clone(),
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
        cfg.filters.find_on = self.find_on;
        cfg.filters.remove_on = self.remove_on;
        cfg.filters.highlight_on = self.highlight_on;
        cfg.view.encoding = self.encoding;
        cfg.view.hidden_columns = self.hidden_columns.clone();
    }
}

impl App {
    /// Production constructor. `main` loads the config once so it can apply
    /// persisted native-window settings before handing the same config to App.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        loaded: config::ConfigLoad,
        initial_file: Option<PathBuf>,
    ) -> Self {
        let mut app = Self::from_ctx(&cc.egui_ctx, loaded, initial_file);
        // Pre-populate the device combo on startup so the user doesn't have to
        // click ↻ once before they can pick a device. Skipped in the test-only
        // constructor since it shells out to the device connector.
        app.refresh_devices(cc.egui_ctx.clone());
        app
    }

    /// Core constructor shared by the production `new` and the test harness.
    /// Takes an `egui::Context` (not the eframe `CreationContext`) and an
    /// already-loaded configuration result so tests can inject defaults without
    /// touching the user's real config file or spawning a device probe.
    fn from_ctx(
        ctx: &egui::Context,
        loaded: config::ConfigLoad,
        initial_file: Option<PathBuf>,
    ) -> Self {
        let config::ConfigLoad {
            config: mut cfg,
            save_allowed,
            unreadable,
            recovered,
        } = loaded;
        // Fill missing glyphs (notably CJK) from installed system fonts on demand.
        ctx.add_font_provider(Arc::new(
            egui_system_font_provider::SystemFontProvider::new(),
        ));
        apply_theme(ctx, cfg.view.theme);
        tune_table_visuals(ctx);
        init_i18n();
        // Apply the stored language (or auto-detect) at startup.
        resolve_startup_lang(cfg.view.lang);
        let font_stems = list_user_font_stems();
        install_ui_font(ctx, &cfg.view.font, &font_stems);
        bump_global_text_sizes(ctx);
        // egui defaults Ctrl+= / Ctrl+- / Ctrl+0 to changing the global zoom_factor,
        // which scales the entire UI (menus, toolbar, table). We only want those
        // shortcuts to change the table font size, so disable egui's handler and
        // implement our own in `update()`.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        config::ensure_transports(&mut cfg);
        config::ensure_platforms(&mut cfg);
        config::ensure_selection(&mut cfg);
        let transport = cfg
            .platforms
            .get(&cfg.view.platform)
            .map(|platform| platform.transport.clone())
            .unwrap_or_else(|| cfg.device.transport.clone());
        let selected_cmd = cfg.device.selected_cmd.clone();
        let compiled =
            crate::platform::Parser::compile(&cfg.platforms, &cfg.view.platform, &selected_cmd);
        let platform_error = compiled.as_ref().err().cloned().or_else(|| {
            (!cfg.transports.contains_key(&transport)).then(|| missing_transport_error(&transport))
        });
        let ui = UiState::from_config(&cfg);
        // Local-file loaders use this byte- and line-bounded channel. Device
        // output is written directly to disk and has a separate single-slot preview.
        let (line_tx, line_rx) = io::file_line_channel();
        // Snapshot of the settings as loaded, so the autosave below only writes
        // when something actually changed.
        let last_saved_config = config::to_toml(&cfg).unwrap_or_default();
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
        let init_col_widths = cfg.view.columns.clone();
        let disk_budget =
            recording::DiskBudget::new(cfg.recording.min_free_mib.max(64).saturating_mul(1048576));
        let log_budget = memory::log_budget();
        let notify = ctx.clone();
        let model = LogView::new(ui.to_filter_spec(), log_budget, line_rx, move || {
            notify.request_repaint()
        });
        if let Ok(parser) = compiled {
            model.set_parser(parser);
        }
        let mut app = Self {
            platform_error,
            cfg,
            model,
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
            capture: CaptureSession::new(
                recording::Notify::new({
                    let ctx = ctx.clone();
                    move || ctx.request_repaint()
                }),
                disk_budget,
            ),
            closing: false,
            close_ready: false,
            recording_directory_override: None,
            recent_menu_open: false,
            font_menu_open: false,
            devices: Vec::new(),
            devices_probed: false,
            selected_device,
            selected_cmd,
            transport,
            auto_scroll: true,
            log_budget,
            paged_file_budget: memory::paged_file_budget(log_budget),
            record_full_reported: false,
            last_saved_config,
            next_config_save: std::time::Instant::now(),
            config_save_allowed: save_allowed,
            config_unreadable: unreadable,
            show_replace_config_confirm: false,
            device_refresh: None,
            ctx: ctx.clone(),
            file_source: None,
            detected_encoding: None,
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
            indicator_cache: IndicatorCache::default(),
            #[cfg(test)]
            last_gutter_rect: None,
            #[cfg(test)]
            last_gutter_rows: Vec::new(),
            #[cfg(test)]
            last_table_scroll_offset_y: 0.0,
            save_result_rx: None,
            load_error: None,
            paged: None,
        };
        if let Some(unreadable) = &app.config_unreadable {
            app.status = tr!("status_config_unreadable", {
                path: &unreadable.path.display().to_string(),
                e: &unreadable.error
            });
        } else if let Some(recovered) = &recovered {
            let path_str = recovered.path.display().to_string();
            app.status = match &recovered.backup {
                Some(backup) => tr!("status_config_recovered", {
                    path: &path_str,
                    backup: &backup.display().to_string()
                }),
                None => tr!("status_config_recovered_no_backup", { path: &path_str }),
            };
        }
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
        let mut app = Self::from_ctx(ctx, config::ConfigLoad::new(Config::default()), None);
        // Never let a test write the real config file.
        app.config_save_allowed = false;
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
        let mut file = std::fs::File::open(path)?;
        if allow_paged
            && paged_file::should_page_with_fields(
                path,
                self.log_budget,
                self.model.parser().extra_bytes(),
            )?
        {
            if self.encoding_choice() != EncodingChoice::Utf8
                || paged_file::has_utf16_bom(&mut file)?
            {
                return Err(anyhow!(tr!("paged_utf8_only")));
            }
            drop(file);
            return self.open_paged_file(path);
        }
        // Whether this is a switch to a *different* file, as opposed to an
        // automatic reload of the same file after a truncation/rotation. Only a
        // genuine source change should drop the column-picker filters — reloading
        // the same file (or re-opening it) keeps them, since the values (PID/tag/…)
        // still refer to the same data. Captured before `model.clear()` overwrites
        // the stored path below.
        let source_changed = self.model.read_recover().file_path.as_deref() != Some(path);

        // Prepare the reader before committing the new source. Thread creation
        // is the only fallible step: a failure leaves the current document,
        // capture session, and view state untouched. The worker waits until the
        // model has committed the new epoch below.
        let prepared = LocalFileSource::prepare(LocalFileRequest {
            file,
            path: path.to_path_buf(),
            encoding: self.encoding_choice(),
            hold_partial_tail,
            lines: self.line_tx.clone(),
            source_epoch: self.model.source_epoch(),
            notify: {
                let ctx = self.ctx.clone();
                Arc::new(move || ctx.request_repaint())
            },
        })?;

        // Commit the new source only after the loader thread exists. A spawn
        // failure above leaves the current document, capture session, and view
        // state untouched instead of replacing them with a half-loaded file.
        self.paged = None;

        // Stop any device session so its lines don't interleave with the file.
        self.stop_session();
        self.retire_recording();
        self.poll_recording();

        let epoch =
            self.model
                .replace_source(Some(path.to_path_buf()), Some(LogFormat::Unknown), |_| {});
        self.record_full_reported = false;
        self.reset_row_view();
        if source_changed {
            self.reset_column_filters();
        }
        config::add_recent(&mut self.cfg, path);
        // Clear any error from a previous load before starting this one.
        self.load_error = None;
        // Clear the previous file's detected encoding until this load resolves it.
        self.detected_encoding = None;
        self.notify_filter();
        self.file_source = Some(prepared.activate(epoch));
        Ok(())
    }

    fn open_paged_file(&mut self, path: &Path) -> Result<()> {
        let ctx = self.ctx.clone();
        let document = PagedDocument::open_with_parser(
            path,
            self.paged_file_budget,
            paged_file::Notify::new(move || ctx.request_repaint()),
            self.model.parser(),
        )?;
        self.stop_session();
        self.retire_recording();
        self.poll_recording();
        let source_changed = self.model.read_recover().file_path.as_deref() != Some(path);
        self.model
            .replace_source(Some(path.to_path_buf()), Some(LogFormat::Unknown), |_| {});
        self.file_source = None;
        self.reset_row_view();
        // Unlike the in-memory and recording views, the paged view does not
        // follow appends, so tailing has nothing to do here.
        self.auto_scroll = false;
        self.record_full_reported = false;
        self.load_error = None;
        if source_changed {
            self.reset_column_filters();
        }
        config::add_recent(&mut self.cfg, path);
        self.detected_encoding = Some("UTF-8 (paged)".into());
        self.paged = Some(document);
        self.status = tr!("status_paged_indexing");
        self.notify_filter();
        Ok(())
    }

    fn request_paged_page(&mut self, page: u64) -> Result<()> {
        if let Some(paged) = self.paged.as_mut() {
            let outcome = paged.request_page(page)?;
            self.show_paged_navigation(outcome, 0);
        }
        Ok(())
    }

    fn show_paged_navigation(&mut self, outcome: Navigation, line: u64) {
        self.status = match outcome {
            Navigation::Loading(page) => {
                tr!("status_page_loading", { page: &(page + 1).to_string() })
            }
            Navigation::NotIndexed => tr!("status_page_not_indexed"),
            Navigation::Filtered => tr!("status_goto_paged_filtered"),
            Navigation::OutOfRange { total } => tr!("status_goto_out_of_range", {
                n: &line.to_string(), total: &total.to_string()
            }),
        };
    }

    fn poll_paged(&mut self) {
        let Some(paged) = self.paged.as_mut() else {
            return;
        };
        let update = paged.poll();
        let progress = paged.progress();
        if !progress.complete || progress.loading {
            self.ctx.request_repaint_after(Duration::from_millis(100));
        }
        let path = paged.path().to_path_buf();
        match update {
            Some(PagedUpdate::Page {
                page,
                selected_line,
            }) => {
                let bookmarks = self.paged.as_ref().unwrap().cached_bookmarks(&page.entries);
                self.model.replace_page(path, page.entries, bookmarks);
                self.reset_row_view();
                if let Some(line) = selected_line {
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
                    if let Some((visible, len)) = selected {
                        self.select_filtered_row_with_len(visible, len);
                    }
                }
                self.status = tr!("status_page_loaded", {
                    page: &(page.page + 1).to_string(), rows: &page.total_rows.to_string()
                });
            }
            Some(PagedUpdate::Failed(error)) if page_load_saw_a_changed_file(&error) => {
                self.recover_paged_after_file_change(&error.to_string());
            }
            Some(PagedUpdate::Failed(error)) => {
                self.status = tr!("status_page_failed", { e: &error.to_string() });
            }
            Some(PagedUpdate::FilterReverted(error)) => {
                self.status = tr!("status_paged_filter_fallback", { e: &error });
            }
            Some(PagedUpdate::Unusable(error)) => self.fallback_from_paged(&path, &error),
            None => {}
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
        let filter = self.ui.to_filter_spec();
        let utf8 = self.encoding_choice() == EncodingChoice::Utf8;
        let Some(paged) = self.paged.as_mut() else {
            return;
        };
        let path = paged.path().to_path_buf();
        if utf8 && matches!(paged.rebuild_after_change(filter), Ok(true)) {
            self.model
                .replace_source(Some(path), Some(LogFormat::Unknown), |_| {});
            self.reset_row_view();
            self.status = tr!("status_paged_reloading", { e: reason });
        } else {
            self.fallback_from_paged(&path, reason);
        }
    }

    fn encoding_choice(&self) -> EncodingChoice {
        self.ui.encoding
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
        self.model.set_filter(self.ui.to_filter_spec());
        if self.paged.is_some() {
            self.rebuild_paged_filter();
        }
    }

    fn rebuild_paged_filter(&mut self) {
        let spec = self.ui.to_filter_spec();
        let Some(paged) = self.paged.as_mut() else {
            return;
        };
        match paged.set_filter(spec) {
            Ok(false) => {}
            Ok(true) => self.status = tr!("status_page_loading", { page: &"1".to_string() }),
            Err(error) => self.status = tr!("status_page_failed", { e: &error.to_string() }),
        }
    }

    /// Resolve and apply the typed UI language. Auto detects the system locale.
    fn set_lang(&mut self, stored: Language) {
        self.cfg.view.lang = stored;
        let code = match stored {
            Language::Zh => "zh-CN",
            Language::En => "en-US",
            Language::Auto => {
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

    fn switch_theme(&mut self, ctx: &egui::Context, theme: Theme) {
        let old_defaults = config::ColorsConfig::defaults_for(self.cfg.view.theme);
        let new_defaults = config::ColorsConfig::defaults_for(theme);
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
        self.cfg.view.theme = theme;
        apply_theme(ctx, theme);
    }
}

fn missing_transport_error(key: &str) -> String {
    tr!("status_transport_missing", { transport: key })
}

impl App {
    fn transport_config(&self) -> Option<TransportConfig> {
        self.cfg.transport(&self.transport).cloned()
    }

    fn transport_binary(&self) -> String {
        self.cfg
            .transport(&self.transport)
            .map(|transport| transport.bin.clone())
            .unwrap_or_else(|| self.transport.clone())
    }

    /// Start (or restart) a streaming session for the selected transport, device,
    /// and command, replacing any session or file tail currently feeding the view.
    fn run_session(&mut self) {
        self.run_session_using(CaptureSession::start);
    }

    #[cfg(test)]
    fn run_session_with_preview(
        &mut self,
        prepare: impl FnOnce(
            Arc<Recording>,
            u64,
            recording::Notify,
        ) -> std::io::Result<recording::PreparedPreview>,
    ) {
        self.run_session_using(|capture, options, view| {
            capture.start_with_preview(options, view, prepare)
        });
    }
    fn run_session_using(
        &mut self,
        start: impl FnOnce(&mut CaptureSession, StartOptions<'_>, &LogView) -> Result<(), StartError>,
    ) {
        if self.closing {
            return;
        }
        let Some(transport) = self.transport_config() else {
            self.status = missing_transport_error(&self.transport);
            return;
        };
        let result = start(
            &mut self.capture,
            StartOptions {
                transport,
                device: (!self.selected_device.is_empty())
                    .then(|| transport::device_serial(&self.selected_device)),
                command: &self.selected_cmd,
                directory: self
                    .recording_directory_override
                    .clone()
                    .or_else(config::recordings_dir),
                min_free_bytes: self
                    .cfg
                    .recording
                    .min_free_mib
                    .max(64)
                    .saturating_mul(1048576),
            },
            &self.model,
        );
        match result {
            Ok(()) => {
                self.paged = None;
                self.file_source = None;
                self.record_full_reported = false;
                self.reset_row_view();
                self.notify_filter();
                self.status = tr!("status_dev_started", { tool: self.transport_binary(), cmd: &self.selected_cmd });
            }
            Err(StartError::Recording(e)) => {
                self.status = tr!("status_recording_failed", { e: &e.to_string() })
            }
            Err(StartError::Device(e)) => {
                self.status = tr!("status_dev_start_failed", { tool: self.transport_binary(), e: &e.to_string() })
            }
        }
    }
    fn stop_session(&mut self) {
        if self.capture.stop() {
            self.status = tr!("status_dev_stopped", { tool: self.transport_binary() });
        }
    }
    fn toggle_pause(&mut self) {
        if let Some(paused) = self.capture.toggle_pause() {
            self.status = if paused {
                tr!("status_preview_paused")
            } else {
                tr!("status_preview_resumed")
            };
            self.ctx.request_repaint();
        }
    }
    fn clear(&mut self) {
        let had_paged = self.paged.take().is_some();
        if had_paged {
            self.status = tr!("status_cleared_paged");
        }
        if let Err(e) = self.capture.clear(&self.model) {
            self.status = tr!("status_preview_failed", { e: &e.to_string() });
        }
        // clear commits a fresh source epoch even when preview preparation
        // fails, so the old resident follower is no longer current.
        self.file_source = None;
        self.record_full_reported = false;
        self.reset_row_view();
        self.notify_filter();
    }
    fn retire_recording(&mut self) {
        self.capture.retire(&self.model);
    }
    fn poll_recording(&mut self) {
        let budget = memory::preview_budget(self.cfg.recording.cache_mib, self.log_budget);
        let update = self.capture.poll(&self.model, budget);
        if update.evicted {
            self.reset_row_view();
        }
        if update.appended {
            self.ctx.request_repaint();
        }
        if update.needs_poll {
            self.ctx.request_repaint_after(Duration::from_millis(100));
        }
        for event in update.events {
            self.status = match event {
                CaptureEvent::RecordingFailed(e) => tr!("status_recording_failed", { e: &e }),
                CaptureEvent::PreviewFailed(e) => tr!("status_preview_failed", { e: &e }),
                CaptureEvent::ReadFailed(e) => {
                    tr!("status_dev_read_failed", { tool: self.transport_binary(), e: &e })
                }
                CaptureEvent::Notice(e) => {
                    tr!("status_dev_notice", { tool: self.transport_binary(), e: &e })
                }
                CaptureEvent::RecordingDrainTimedOut(path) => {
                    tr!("status_recording_drain_timed_out", { path: &path })
                }
                CaptureEvent::Ended(e) if e.is_empty() => {
                    tr!("status_dev_ended", { tool: self.transport_binary() })
                }
                CaptureEvent::Ended(e) => {
                    tr!("status_dev_ended_err", { tool: self.transport_binary(), e: &e })
                }
            };
        }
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

    fn select_platform(&mut self, selected: String) -> Result<()> {
        self.apply_parser_selection(selected, None)
    }

    fn select_command(&mut self, command: String) -> Result<()> {
        self.apply_parser_selection(self.cfg.view.platform.clone(), Some(command))
    }

    fn apply_parser_selection(
        &mut self,
        platform: String,
        requested_command: Option<String>,
    ) -> Result<()> {
        let transport = self
            .cfg
            .platforms
            .get(&platform)
            .map(|platform| platform.transport.clone())
            .unwrap_or_else(|| self.cfg.device.transport.clone());
        let commands = self.cfg.commands_for(&platform);
        let command = requested_command.unwrap_or_else(|| {
            if commands.contains(&self.selected_cmd) {
                self.selected_cmd.clone()
            } else {
                commands.first().cloned().unwrap_or_default()
            }
        });
        if !commands.contains(&command) {
            return Err(anyhow!(
                "Unknown command {command:?} for log platform {platform}"
            ));
        }
        let parser = crate::platform::Parser::compile(&self.cfg.platforms, &platform, &command)
            .map_err(|e| anyhow!(e))?;
        let path = self.model.read_recover().file_path.clone();
        if path.is_none() {
            self.capture.reparse(&self.model, parser.clone())?;
        } else {
            // Avoid a wasted full-memory re-parse: open_file below reloads from
            // disk under the new parser.
            self.model.set_parser_only(parser.clone());
        }
        // A failed reopen must not later publish pages parsed with the old rules.
        self.paged = None;
        let transport_changed = self.transport != transport;
        self.cfg.view.platform = platform;
        self.cfg.device.transport = transport.clone();
        self.cfg.device.selected_cmd = command.clone();
        self.transport = transport;
        self.selected_cmd = command;
        self.platform_error = self
            .transport_config()
            .is_none()
            .then(|| missing_transport_error(&self.transport));
        self.reset_row_view();
        self.reset_column_filters();
        if transport_changed {
            self.selected_device.clear();
            self.devices.clear();
            self.refresh_devices(self.ctx.clone());
        }
        if let Some(path) = path {
            if let Err(e) = self.open_file(&path) {
                // Keep still-visible in-memory rows aligned with the new parser
                // and surface the file error in the status bar instead of
                // attributing it to the platform/rule configuration.
                self.model.set_parser(parser);
                self.status = tr!("status_failed_open", { e: &format!("{e}") });
            }
        }
        self.notify_filter();
        Ok(())
    }

    fn column_keys(&self) -> Vec<String> {
        let columns = self
            .cfg
            .platforms
            .get(&self.cfg.view.platform)
            .and_then(|platform| platform.command(&self.selected_cmd))
            .map(|command| command.columns.as_slice())
            .unwrap_or_default();
        let mut keys = vec!["bookmark".to_owned()];
        keys.extend(columns.iter().cloned());
        if columns.is_empty() {
            keys.push("message".into());
        }
        keys
    }
    fn column_visible(&self, key: &str) -> bool {
        self.ui
            .column_visible(&self.cfg.view.platform, &self.selected_cmd, key)
    }
    fn set_column_visible(&mut self, key: &str, visible: bool) {
        let platform = self.cfg.view.platform.clone();
        let command = self.selected_cmd.clone();
        self.ui
            .set_column_visible(&platform, &command, key, visible);
    }
    fn column_title(&self, key: &str) -> String {
        // Columns come from the selected command, so custom and standard field
        // names are shown verbatim. Only viewer-owned columns are translated.
        match key {
            "bookmark" => tr!("col_mark"),
            _ => key.to_owned(),
        }
    }
    fn cell_text(&self, entry: &crate::model::LogEntry, key: &str) -> String {
        match key {
            // `level` is a standard capture, not a custom field; show the parsed
            // severity when the command exposes it as a column.
            "level" if entry.field("level").is_empty() => entry.level.as_char().to_string(),
            _ => entry.field(key).to_owned(),
        }
    }

    /// Tab-separated text of an entry's *visible* columns, in display order, so a
    /// copied row matches what the table shows. Notably this omits a hidden column
    /// (e.g. the UID column, off by default) instead of emitting an empty field —
    /// otherwise a normal log copies as `…tid\t\ttag…` with a phantom column.
    fn visible_row_text(&self, e: &crate::model::LogEntry) -> String {
        self.column_keys()
            .iter()
            .filter(|name| self.column_visible(name) && *name != "bookmark")
            .map(|name| self.cell_text(e, name))
            .collect::<Vec<_>>()
            .join("\t")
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
        self.capture.destination_is_protected(dest)
    }

    fn save_filtered(&mut self) {
        // Another export is still running: its result would be dropped with the
        // replaced receiver, and the shutdown flow only tracks the newest one.
        if self.save_result_rx.is_some() {
            return;
        }
        if let Some(paged) = &self.paged {
            if !paged.is_export_ready() {
                self.status = tr!("status_save_failed", {
                    e: &tr!("status_paged_export_not_ready")
                });
                return;
            }
            let snapshot = paged.export_snapshot(self.ui.to_filter_spec());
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
            let source_epoch = self.model.source_epoch().load(Ordering::Acquire);
            if let Err(e) = thread::Builder::new()
                .name("paged-filter-export".into())
                .spawn(move || {
                    let result = match snapshot.export(&destination) {
                        Ok(rows) => SaveOutcome::Saved {
                            rows: rows as usize,
                            path: destination,
                        },
                        // The file changed under the index: recover the view
                        // instead of only reporting a failed save.
                        Err(e) if page_load_saw_a_changed_file(&e) => SaveOutcome::FileChanged {
                            reason: e.to_string(),
                            source_epoch,
                        },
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
        if self.capture.status().active && !self.ui.bookmarks_only {
            self.export_filtered_recording();
        } else {
            self.save_filtered_view();
        }
    }

    fn export_filtered_recording(&mut self) {
        if self.save_result_rx.is_some() {
            return;
        }
        let Some(snapshot) = self.capture.export_snapshot(self.model.filter()) else {
            return;
        };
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
                let result = match snapshot.export(&destination) {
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
        let snapshot = match self.model.export_snapshot() {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                self.status = tr!("status_nothing_to_save");
                return;
            }
            Err(ExportSnapshotError::FilterPending) => {
                self.status = tr!("status_export_filter_pending");
                return;
            }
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
        self.start_view_export(snapshot, dest);
    }

    fn start_view_export(&mut self, snapshot: ExportSnapshot, dest: PathBuf) {
        let ctx = self.ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.save_result_rx = Some(rx);
        if let Err(e) = thread::Builder::new()
            .name("save-filtered".into())
            .spawn(move || {
                let outcome = match snapshot.export(&dest) {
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
        let tsp = self.transport.clone();
        let Some(config) = self.transport_config() else {
            self.device_refresh = None;
            self.devices.clear();
            self.status = missing_transport_error(&tsp);
            return;
        };
        let (tx, rx) = bounded(1);
        self.device_refresh = Some(DeviceRefresh { transport: tsp, rx });
        if let Err(e) = thread::Builder::new()
            .name("device-list".into())
            .spawn(move || {
                let result = transport::list_devices(config, None).map_err(|e| e.to_string());
                let _ = tx.send(result);
                ctx.request_repaint();
            })
        {
            self.device_refresh = None;
            self.status = tr!("status_dev_devices_failed", { tool: self.transport_binary(), e: &format!("{e}") });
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
                        tr!("status_dev_devices", { tool: self.transport_binary(), n: n })
                    };
                }
            }
            Err(e) => {
                self.devices.clear();
                if may_report {
                    self.status = tr!("status_dev_devices_failed", {
                        tool: self.transport_binary(),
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
                    tool: self.transport_binary(),
                    e: &"device probe terminated unexpectedly".to_string()
                });
            }
        }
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
                paged.toggle_bookmark(line_no);
            }
            self.sync_paged_bookmarks();
        } else {
            self.model.toggle_bookmark(entry_idx);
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
        }
    }

    /// Mirror the paged view's bookmarked line numbers into `Model::bookmarks`
    /// (row indices of the loaded page) so the bookmark column and the
    /// "bookmarks only" filter see them.
    fn sync_paged_bookmarks(&self) {
        let Some(paged) = self.paged.as_ref() else {
            return;
        };
        let bookmarks = paged.cached_bookmarks(&self.model.read_recover().entries);
        self.model.set_bookmarks(bookmarks);
    }

    fn toggle_selected_bookmark(&mut self) {
        if self.paged.is_some() {
            let line_nos: Vec<u64> = {
                let m = self.model.read_recover();
                self.selected_rows
                    .iter()
                    .filter_map(|&r| m.filtered.get(r).copied())
                    .filter_map(|ei| m.entries.get(ei as usize).map(|e| e.line_no))
                    .collect()
            };
            if line_nos.is_empty() {
                return;
            }
            if let Some(paged) = self.paged.as_mut() {
                for line_no in line_nos {
                    paged.toggle_bookmark(line_no);
                }
            }
            self.sync_paged_bookmarks();
        } else {
            let entries: Vec<u32> = {
                let m = self.model.read_recover();
                self.selected_rows
                    .iter()
                    .filter_map(|&r| m.filtered.get(r).copied())
                    .collect()
            };
            if entries.is_empty() {
                return;
            }
            self.model.toggle_bookmarks(&entries);
        }
        if self.ui.bookmarks_only {
            self.selected_rows.clear();
            self.selection_anchor = None;
            self.selection_cursor = None;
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

        let area_resp = egui::Area::new(egui::Id::unique("column_picker"))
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
                                PickerCol::Tag => self.ui.allowed_tags = None,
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
                PickerCol::Tag => self.ui.allowed_tags = Some(selected.clone()),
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

fn line_no_digits(line_no: u64) -> usize {
    line_no
        .checked_ilog10()
        .map_or(1, |digits| digits as usize + 1)
}

fn apply_theme(ctx: &egui::Context, theme: Theme) {
    if theme == Theme::Dark {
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

fn resolve_startup_lang(stored: Language) {
    let code = match stored {
        Language::Zh => "zh-CN",
        Language::En => "en-US",
        Language::Auto => {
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
/// `None` means "no level filter" (Reset). Clicking Clear yields
/// `Some(LevelMask::empty())` so all checkboxes stay unchecked (matching the
/// PID/TID/Tag pickers) until the user picks levels or clicks Reset.
fn level_mask_from_selection(selected: &HashSet<String>) -> Option<LevelMask> {
    let masks = crate::model::LEVEL_MASKS;
    let mut mask = LevelMask::empty();
    for (i, label) in ['V', 'D', 'I', 'W', 'E', 'F'].iter().enumerate() {
        if selected.contains(&label.to_string()) {
            mask |= masks[i];
        }
    }
    Some(mask)
}

/// Cached pixel-row buckets for the right-side bookmark/error indicator bar so
/// per-frame rendering stays O(height) even with millions of errors.
#[derive(Default)]
struct IndicatorCache {
    valid: bool,
    source_generation: u64,
    filtered_rev: u64,
    filtered_len: usize,
    bookmarks_rev: u64,
    bookmarks_len: usize,
    error_lines_len: usize,
    buckets: usize,
    bookmark_buckets: Vec<usize>,
    error_buckets: Vec<usize>,
}

impl IndicatorCache {
    fn refresh(&mut self, model: &Model, buckets: usize) {
        let key_matches = self.valid
            && self.source_generation == model.source_generation
            && self.filtered_rev == model.filtered_rev
            && self.filtered_len == model.filtered.len()
            && self.bookmarks_rev == model.bookmarks_rev
            && self.bookmarks_len == model.bookmarks.len()
            && self.error_lines_len == model.error_lines.len()
            && self.buckets == buckets;
        if key_matches {
            return;
        }
        self.valid = true;
        self.source_generation = model.source_generation;
        self.filtered_rev = model.filtered_rev;
        self.filtered_len = model.filtered.len();
        self.bookmarks_rev = model.bookmarks_rev;
        self.bookmarks_len = model.bookmarks.len();
        self.error_lines_len = model.error_lines.len();
        self.buckets = buckets;
        self.bookmark_buckets =
            compute_bookmark_buckets(&model.bookmarks, &model.filtered, buckets);
        self.error_buckets = compute_sorted_buckets(&model.error_lines, &model.filtered, buckets);
    }
}

fn bucket_for_filtered_index(fi: usize, total: usize, buckets: usize) -> usize {
    (((fi as u64).saturating_mul(buckets as u64)) / (total as u64)).min((buckets - 1) as u64)
        as usize
}

fn compute_bookmark_buckets(
    bookmarks: &HashSet<u32>,
    filtered: &[u32],
    buckets: usize,
) -> Vec<usize> {
    let total = filtered.len();
    if total == 0 || bookmarks.is_empty() || buckets == 0 {
        return Vec::new();
    }
    let mut seen = vec![false; buckets];
    let mut out = Vec::new();
    for &ei in bookmarks {
        if let Ok(fi) = filtered.binary_search(&ei) {
            let b = bucket_for_filtered_index(fi, total, buckets);
            if !seen[b] {
                seen[b] = true;
                out.push(b);
            }
        }
    }
    out.sort_unstable();
    out
}

/// Compute the sorted, deduplicated pixel buckets containing at least one entry
/// present in both ascending slices `sorted_entries` (e.g. `error_lines`) and
/// `filtered`.
fn compute_sorted_buckets(sorted_entries: &[u32], filtered: &[u32], buckets: usize) -> Vec<usize> {
    let total = filtered.len();
    if total == 0 || sorted_entries.is_empty() || buckets == 0 {
        return Vec::new();
    }
    // Small sorted_entries: binary-search each entry in filtered.
    if sorted_entries.len() <= buckets.saturating_mul(2) {
        let mut out = Vec::new();
        for &ei in sorted_entries {
            if let Ok(fi) = filtered.binary_search(&ei) {
                let b = bucket_for_filtered_index(fi, total, buckets);
                if out.last().copied() != Some(b) {
                    out.push(b);
                }
            }
        }
        return out;
    }
    // Small filtered slice: binary-search each visible row in sorted_entries.
    if total <= buckets.saturating_mul(2) {
        let mut out = Vec::new();
        for (fi, &ei) in filtered.iter().enumerate() {
            if sorted_entries.binary_search(&ei).is_ok() {
                let b = bucket_for_filtered_index(fi, total, buckets);
                if out.last().copied() != Some(b) {
                    out.push(b);
                }
            }
        }
        return out;
    }
    // Both slices are large: check each pixel bucket directly and exit each
    // bucket on its first matching entry, keeping dense error floods O(buckets * log N).
    let mut out = Vec::new();
    let mut err_cursor = 0usize;
    for b in 0..buckets {
        let fi_lo = ((b as u64).saturating_mul(total as u64)).div_ceil(buckets as u64) as usize;
        let fi_hi = ((((b + 1) as u64).saturating_mul(total as u64)).div_ceil(buckets as u64)
            as usize)
            .min(total);
        if fi_lo >= fi_hi {
            continue;
        }
        let f_slice = &filtered[fi_lo..fi_hi];
        let entry_lo = f_slice[0];
        let entry_hi = f_slice[f_slice.len() - 1];
        err_cursor += sorted_entries[err_cursor..].partition_point(|&e| e < entry_lo);
        let err_end = err_cursor + sorted_entries[err_cursor..].partition_point(|&e| e <= entry_hi);
        let e_slice = &sorted_entries[err_cursor..err_end];
        if e_slice.is_empty() {
            continue;
        }
        let hit = if e_slice.len() <= f_slice.len() {
            e_slice.iter().any(|e| f_slice.binary_search(e).is_ok())
        } else {
            f_slice.iter().any(|f| e_slice.binary_search(f).is_ok())
        };
        if hit {
            out.push(b);
        }
        err_cursor = err_end;
    }
    out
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

/// Bound per-cell highlighting work. Without this cap, one enormous log line
/// allocates lowercase/origin maps, match lists, and layout sections for text
/// that the table can only display as a truncated cell anyway.
const HIGHLIGHT_TEXT_LIMIT: usize = 16 * 1024;

/// Total matcher comparisons plus style-slot writes allowed for one cell.
/// Distinct overlapping tokens can otherwise multiply work by line length.
const HIGHLIGHT_WORK_LIMIT: usize = 1_048_576;

/// Build a LayoutJob rendering `text` with highlight tokens as background spans
/// and find tokens as thin-underlined spans. All tokens are matched case-insensitively.
/// Only the display prefix is searched; an ellipsis marks omitted text.
fn build_highlighted(
    text: &str,
    highlights: &[String],
    finds: &[String],
    fg: Color32,
    font: FontId,
    highlight_palette: &[Color32],
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let truncated = text.len() > HIGHLIGHT_TEXT_LIMIT;
    let text = if truncated {
        let mut end = HIGHLIGHT_TEXT_LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };
    if text.is_empty() {
        return job;
    }
    // Fast path: no tokens → plain text, skip to_lowercase allocation.
    if highlights.is_empty() && finds.is_empty() {
        let format = TextFormat {
            color: fg,
            font_id: font,
            ..Default::default()
        };
        job.append(text, 0.0, format.clone());
        if truncated {
            job.append("…", 0.0, format);
        }
        return job;
    }

    // Keep one bounded style slot per displayed byte instead of one allocation
    // per match. A short line can contain millions of overlapping matches when
    // users paste duplicate tokens; storing those hits made the display cap
    // irrelevant to memory use. The winning Highlight key is the same ordering
    // the endpoint sweep used: start, then end, then configured token order.
    let mut highlight_at = vec![None; text.len()];
    let mut find_at = vec![false; text.len()];

    // Use the same Unicode-lowercase matcher as Find/Remove filtering so
    // Kelvin signs and one-to-many lowercase expansions behave identically.
    // The matcher maps folded byte ranges back to the original text.
    let matcher = crate::filter::CiText::new(text);
    // Reserve half for Highlight when both styles are present so a pathological
    // Highlight set cannot starve Find. Find may use whatever Highlight leaves.
    let highlight_allowance = if highlights.is_empty() || finds.is_empty() {
        HIGHLIGHT_WORK_LIMIT
    } else {
        HIGHLIGHT_WORK_LIMIT / 2
    };
    let highlight_budget = WorkBudget::new(highlight_allowance);
    let mut seen_highlights = HashSet::new();
    for (ti, tok) in highlights.iter().enumerate() {
        if highlight_budget.remaining() == 0 {
            break;
        }
        if !seen_highlights.insert(tok.as_str()) {
            continue;
        }
        if !highlight_budget.spend(1) {
            break;
        }
        matcher.for_each_range(tok, &highlight_budget, |start, end| {
            if !highlight_budget.spend(end - start) {
                return false;
            }
            let key = (start, end, ti);
            for slot in &mut highlight_at[start..end] {
                if slot.is_none_or(|current| key < current) {
                    *slot = Some(key);
                }
            }
            true
        });
    }
    let find_budget = WorkBudget::new(HIGHLIGHT_WORK_LIMIT - highlight_budget.spent());
    let mut seen_finds = HashSet::new();
    for tok in finds {
        if find_budget.remaining() == 0 {
            break;
        }
        if !seen_finds.insert(tok.as_str()) {
            continue;
        }
        if !find_budget.spend(1) {
            break;
        }
        matcher.for_each_range(tok, &find_budget, |start, end| {
            if !find_budget.spend(end - start) {
                return false;
            }
            for slot in &mut find_at[start..end] {
                *slot = true;
            }
            true
        });
    }

    let base = TextFormat {
        color: fg,
        font_id: font.clone(),
        ..Default::default()
    };
    let mut append_run = |start: usize, end: usize, highlight, find| {
        let mut fmt = base.clone();
        if let Some((_, _, hi)) = highlight {
            if !highlight_palette.is_empty() {
                let bg = highlight_palette[hi % highlight_palette.len()];
                fmt.background = bg;
                let lum = bg.r() as u32 * 299 + bg.g() as u32 * 587 + bg.b() as u32 * 114;
                fmt.color = if lum > 128_000 {
                    Color32::BLACK
                } else {
                    Color32::WHITE
                };
            } else {
                // Preserve the existing underline fallback when no highlight color exists.
                fmt.underline = egui::Stroke::new(0.5, fg);
            }
        }
        if find {
            fmt.underline = egui::Stroke::new(0.5, fg);
        }
        job.append(&text[start..end], 0.0, fmt);
    };

    let mut cursor = 0;
    let mut current = (highlight_at[0], find_at[0]);
    for position in 1..text.len() {
        let style = (highlight_at[position], find_at[position]);
        if style != current {
            append_run(cursor, position, current.0, current.1);
            cursor = position;
            current = style;
        }
    }
    append_run(cursor, text.len(), current.0, current.1);
    if truncated {
        job.append("…", 0.0, base);
    }
    job
}

impl Drop for App {
    fn drop(&mut self) {
        self.model.cancel_source();
        // CaptureSession owns nonblocking termination and preview cleanup.
    }
}

impl App {
    fn poll_file_source(&mut self) {
        let events = match &self.file_source {
            Some(source) => source.poll(),
            None => return,
        };
        for event in events {
            match event {
                LocalFileEvent::EncodingDetected { encoding, .. } => {
                    self.detected_encoding = Some(encoding);
                }
                LocalFileEvent::LoadFailed { message, .. } => {
                    self.load_error = Some(message);
                }
                LocalFileEvent::ReloadRequested { epoch, path } => {
                    // The source filters stale epochs already; keep the App
                    // boundary defensive because reload also replaces the
                    // active document and recording state.
                    let current_epoch = self.model.source_epoch().load(Ordering::Acquire);
                    if epoch == current_epoch
                        && self.model.read_recover().file_path.as_deref() == Some(path.as_path())
                    {
                        if let Err(error) = self.reload_followed_file(&path) {
                            self.status = tr!("status_load_failed", {
                                e: &error.to_string()
                            });
                        }
                    }
                }
            }
        }
    }

    fn poll_save_result(&mut self) {
        if let Some(rx) = &self.save_result_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.save_result_rx = None;
                    if let SaveOutcome::FileChanged {
                        reason,
                        source_epoch,
                    } = outcome
                    {
                        // The destination was left untouched by the failed
                        // export. Rebuild only the document that produced this
                        // result; a delayed failure from a previous source must
                        // not reload the file the user has since opened.
                        let current_epoch = self.model.source_epoch().load(Ordering::Acquire);
                        if self.paged.is_some() && source_epoch == current_epoch {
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
                            SaveOutcome::FileChanged { .. } => unreachable!(),
                            SaveOutcome::Failed(e) => tr!("status_save_failed", { e: &e }),
                        };
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    self.ctx.request_repaint_after(Duration::from_millis(100));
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
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Collect even already-finished errors before deciding whether native
        // close is safe; otherwise the error dialog is bypassed entirely.
        self.poll_recording();
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_ready {
            let close = self.capture.close_state();
            if !close.finished || self.save_result_rx.is_some() || close.error.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.closing = true;
                self.stop_session();
            }
        }
        // Capture window inner size each frame so we can persist it on exit.
        self.last_window_size = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());

        // Poll background save result.
        self.poll_save_result();

        self.poll_device_refresh();
        self.poll_paged();

        // Apply typed updates from the resident local-file source. Reloads
        // commit their fresh epoch before the rest of this frame runs.
        self.poll_file_source();

        // Report a log that reached its memory budget: recording has stopped until
        // the user clears the table. Without this the frozen table would be
        // indistinguishable from a device that simply went quiet.
        if self.model.is_full() {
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
        if self.config_save_allowed {
            let now = std::time::Instant::now();
            if now >= self.next_config_save {
                self.sync_config_from_view();
                self.next_config_save = now + Duration::from_secs(5);
                let current = config::to_toml(&self.cfg).unwrap_or_default();
                if current != self.last_saved_config && config::save(&self.cfg).is_ok() {
                    self.last_saved_config = current;
                }
            }
            ctx.request_repaint_after(self.next_config_save.saturating_duration_since(now));
        }

        // Surface a truncated file load (mid-stream read error) once.
        if let Some(msg) = self.load_error.take() {
            self.status = tr!("status_load_truncated", { e: &msg });
        }

        if self.closing {
            let close = self.capture.close_state();
            let saving = self.save_result_rx.is_some();
            if close.finished && !saving && close.error.is_none() {
                self.close_ready = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                // Normal shutdown finishes in the background without a dialog: the
                // pending recording flush and any export simply complete, then the
                // window closes. Only an actual write failure needs a user decision.
                if let Some(error) = &close.error {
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
        self.ui_config_recovery(&ctx);
        self.ui_options_panel(ui);
        self.ui_status_bar(ui);
        self.ui_indicator(ui);
        self.ui_table(ui);
        // Column picker popup (Excel-style) — an Area, shown on the context.
        self.render_picker(&ctx);
        self.ui_about(&ctx);

        // Drag-drop
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(first) = dropped.first().map(|f| f.path().to_path_buf()) {
            if let Err(e) = self.open_file(&first) {
                self.status = tr!("status_failed_open_dropped", { e: &format!("{}", e) });
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.config_save_allowed {
            return;
        }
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
    fn ui_config_recovery(&mut self, ctx: &egui::Context) {
        if !self.show_replace_config_confirm {
            return;
        }
        let Some(unreadable) = self.config_unreadable.clone() else {
            self.show_replace_config_confirm = false;
            return;
        };
        let path = unreadable.path.display().to_string();
        let error = unreadable.error.clone();
        let mut open = true;
        egui::Window::new(tr!("replace_unreadable_config_title"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(tr!("replace_unreadable_config_body", {
                    path: &path,
                    e: &error
                }));
                ui.horizontal(|ui| {
                    if ui.button(tr!("cancel")).clicked() {
                        self.show_replace_config_confirm = false;
                    }
                    if ui
                        .button(tr!("replace_unreadable_config_confirm"))
                        .clicked()
                    {
                        self.show_replace_config_confirm = false;
                        self.sync_config_from_view();
                        match config::replace_unreadable_at(&unreadable.path, &self.cfg) {
                            Ok(backup) => {
                                self.config_save_allowed = true;
                                self.config_unreadable = None;
                                self.last_saved_config =
                                    config::to_toml(&self.cfg).unwrap_or_default();
                                self.next_config_save =
                                    std::time::Instant::now() + Duration::from_secs(5);
                                self.status = tr!("status_config_replaced", {
                                    backup: &backup.display().to_string()
                                });
                            }
                            Err(e) => {
                                self.status = tr!("status_config_replace_failed", {
                                    e: &e.to_string()
                                });
                            }
                        }
                    }
                });
            });
        if !open {
            self.show_replace_config_confirm = false;
        }
    }

    fn ui_about(&mut self, ctx: &egui::Context) {
        if !self.ui.show_about {
            return;
        }

        // Use a regular Window so the dialog gets the standard title-bar close
        // button, but put it above an interactive modal backdrop to block the
        // underlying UI.
        let id = egui::Id::unique("about_dialog");
        let was_open = ctx.data(|data| data.get_temp::<bool>(id.with("was_open")).unwrap_or(false));
        let backdrop_id = id.with("about_backdrop");
        let layer = egui::LayerId::new(egui::Order::Foreground, backdrop_id);
        ctx.memory_mut(|mem| mem.set_modal_layer(layer));

        let rect = ctx.content_rect();
        let backdrop = egui::Area::new(backdrop_id)
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .default_size(rect.size())
            .sense(egui::Sense::click())
            .show(ctx, |ui| {
                ui.allocate_response(rect.size(), egui::Sense::click())
            });
        ctx.layer_painter(layer)
            .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(100));

        let mut open = true;
        egui::Window::new(tr!("about"))
            .id(id)
            .order(egui::Order::Foreground)
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .default_size(egui::vec2(420.0, 200.0))
            .show(ctx, |ui| {
                ui.heading("LogFilter");
                ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                ui.hyperlink_to(
                    "github.com/laomou/LogFilter",
                    "https://github.com/laomou/LogFilter",
                );
            });

        let clicked_outside = was_open && backdrop.inner.clicked();
        let escape = !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        self.ui.show_about = open && !clicked_outside && !escape;
        ctx.data_mut(|data| data.insert_temp(id.with("was_open"), self.ui.show_about));
    }

    fn sync_config_from_view(&mut self) {
        self.ui.write_back(&mut self.cfg);
        if let Some(size) = self.last_window_size {
            self.cfg.window.width = size.x;
            self.cfg.window.height = size.y;
        }
        self.cfg.view.columns = self.cached_col_widths.clone();
        self.cfg.device.selected_cmd = self.selected_cmd.clone();
        self.cfg.device.selected_device = self.selected_device.clone();
        self.cfg.device.transport = self.transport.clone();
    }

    fn ui_menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Menu bar — File · Format · View · Encoding · Help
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
                    if self.config_unreadable.is_some()
                        && ui.button(tr!("replace_unreadable_config")).clicked()
                    {
                        self.show_replace_config_confirm = true;
                        ui.close();
                    }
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
                    let mut font_open_now = false;
                    ui.menu_button(tr!("font"), |ui| {
                        font_open_now = true;
                        if !self.font_menu_open {
                            self.user_font_stems = list_user_font_stems();
                        }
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
                    self.font_menu_open = font_open_now;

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
                        let keys = self.column_keys();
                        let count = keys.iter().filter(|key| self.column_visible(key)).count();
                        for key in &keys {
                            let mut visible = self.column_visible(key);
                            if ui
                                .add_enabled(
                                    !(count == 1 && visible),
                                    egui::Checkbox::new(&mut visible, self.column_title(key)),
                                )
                                .changed()
                            {
                                self.set_column_visible(key, visible);
                            }
                        }
                        ui.separator();
                        if ui.button(tr!("show_all")).clicked() {
                            for key in &keys {
                                self.set_column_visible(key, true);
                            }
                            ui.close();
                        }
                    });
                    ui.menu_button(tr!("language"), |ui| {
                        let cur = self.cfg.view.lang;
                        let opts = [
                            (tr!("lang_auto"), Language::Auto),
                            (tr!("lang_en"), Language::En),
                            (tr!("lang_zh"), Language::Zh),
                        ];
                        for (label, value) in opts {
                            if ui.selectable_label(cur == value, label).clicked() {
                                self.set_lang(value);
                                ui.close();
                            }
                        }
                    });
                    ui.menu_button(tr!("theme"), |ui| {
                        let cur = self.cfg.view.theme;
                        let opts = [
                            (tr!("theme_light"), Theme::Light),
                            (tr!("theme_dark"), Theme::Dark),
                        ];
                        for (label, value) in opts {
                            if ui.selectable_label(cur == value, label).clicked() {
                                self.switch_theme(&ctx, value);
                                ui.close();
                            }
                        }
                    });
                });

                ui.menu_button(tr!("m_encoding"), |ui| {
                    for (label, value) in [
                        (tr!("local"), EncodingChoice::Local),
                        ("UTF-8".to_string(), EncodingChoice::Utf8),
                    ] {
                        let selected = self.ui.encoding == value;
                        if ui.selectable_label(selected, label).clicked() {
                            if self.ui.encoding != value {
                                self.ui.encoding = value;
                                encoding_changed = true;
                            }
                            ui.close();
                        }
                    }
                });

                ui.menu_button(tr!("m_help"), |ui| {
                    if ui.button(tr!("about")).clicked() {
                        self.ui.show_about = true;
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
        let ctx = ui.ctx().clone();
        let mut dirty = false;
        let mut goto_target: Option<usize> = None;
        egui::Panel::top("options").show(ui, |ui| {
            // Account for translated labels, active fonts and widget spacing.
            let widths = [
                tr!("find"),
                tr!("remove"),
                tr!("highlight"),
                tr!("bookmarks_only"),
            ]
            .map(|label| filter_checkbox_width(ui, &label));
            let gap = ui.spacing().item_spacing.x;
            let fixed = widths.iter().sum::<f32>() + gap * 7.0;
            if ui.available_width() >= fixed + 3.0 * 180.0 {
                let width = (ui.available_width() - fixed) / 3.0;
                ui.horizontal(|ui| {
                    dirty |= filter_edit(
                        ui,
                        &mut self.ui.find_on,
                        &mut self.ui.find,
                        &tr!("find"),
                        "filter_find_edit",
                        width,
                    );
                    dirty |= filter_edit(
                        ui,
                        &mut self.ui.remove_on,
                        &mut self.ui.remove,
                        &tr!("remove"),
                        "filter_remove_edit",
                        width,
                    );
                    // Highlight is visual only; do not refilter or drop selection.
                    filter_edit(
                        ui,
                        &mut self.ui.highlight_on,
                        &mut self.ui.highlight,
                        &tr!("highlight"),
                        "filter_highlight_edit",
                        width,
                    );
                    dirty |= ui
                        .checkbox(&mut self.ui.bookmarks_only, tr!("bookmarks_only"))
                        .on_hover_text(tr!("bookmarks_only_hover"))
                        .changed();
                });
            } else {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - widths[0] - gap).max(40.0);
                    dirty |= filter_edit(
                        ui,
                        &mut self.ui.find_on,
                        &mut self.ui.find,
                        &tr!("find"),
                        "filter_find_edit",
                        width,
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    let fixed = widths[1] + widths[2] + widths[3] + gap * 5.0;
                    let width = ((ui.available_width() - fixed) / 2.0).max(80.0);
                    ui.horizontal(|ui| {
                        dirty |= filter_edit(
                            ui,
                            &mut self.ui.remove_on,
                            &mut self.ui.remove,
                            &tr!("remove"),
                            "filter_remove_edit",
                            width,
                        );
                    });
                    ui.horizontal(|ui| {
                        filter_edit(
                            ui,
                            &mut self.ui.highlight_on,
                            &mut self.ui.highlight,
                            &tr!("highlight"),
                            "filter_highlight_edit",
                            width,
                        );
                    });
                    dirty |= ui
                        .checkbox(&mut self.ui.bookmarks_only, tr!("bookmarks_only"))
                        .on_hover_text(tr!("bookmarks_only_hover"))
                        .changed();
                });
            }

            // Capture/navigation row. Keep labels and their controls together when wrapping.
            // The platform owns
            // its transport, so there is no separate automatic mode or transport picker.
            ui.horizontal_wrapped(|ui| {
                if let Some(error) = &self.platform_error {
                    ui.colored_label(Color32::RED, error);
                }
                toolbar_group(ui, "capture_platform", 150.0, |ui| {
                    let mut selected = self.cfg.view.platform.clone();
                    let platform_name = |name: &str| {
                        self.cfg
                            .platforms
                            .get(name)
                            .map(|platform| {
                                if platform.name.is_empty() {
                                    name.to_owned()
                                } else {
                                    platform.name.clone()
                                }
                            })
                            .unwrap_or_else(|| name.to_owned())
                    };
                    egui::ComboBox::from_id_salt("log_platform")
                        .selected_text(platform_name(&selected))
                        .show_ui(ui, |ui| {
                            for name in self.cfg.platforms.keys() {
                                ui.selectable_value(
                                    &mut selected,
                                    name.clone(),
                                    platform_name(name),
                                );
                            }
                        });
                    if selected != self.cfg.view.platform {
                        if let Err(error) = self.select_platform(selected) {
                            self.platform_error = Some(error.to_string());
                        }
                    }
                    ui.label(self.transport_binary());
                });
                let running = self.capture.status().running;
                ui.separator();
                toolbar_group(ui, "capture_command", 300.0, |ui| {
                    let cmds = self.cfg.commands_for(&self.cfg.view.platform);
                    let mut command = self.selected_cmd.clone();
                    ui.label(tr!("cmd"));
                    egui::ComboBox::from_id_salt("cmd")
                        .selected_text(&command)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            for c in &cmds {
                                ui.selectable_value(&mut command, c.clone(), c.clone());
                            }
                        });
                    if command != self.selected_cmd {
                        if let Err(error) = self.select_command(command) {
                            self.platform_error = Some(error.to_string());
                        }
                    }
                });
                toolbar_group(ui, "capture_device", 240.0, |ui| {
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
                });
                ui.separator();
                toolbar_group(ui, "capture_actions", 250.0, |ui| {
                    let run_text = if running { tr!("restart") } else { tr!("run") };
                    if ui
                        .button(egui::RichText::new(format!("▶ {run_text}")).strong())
                        .clicked()
                    {
                        self.run_session();
                    }
                    let paused = self.capture.status().paused;
                    let pause_icon = if paused { "▶" } else { "Ⅱ" };
                    let pause_text = if paused { tr!("resume") } else { tr!("pause") };
                    if ui
                        .add_enabled(
                            running || self.capture.status().active,
                            egui::Button::new(format!("{pause_icon} {pause_text}")),
                        )
                        .clicked()
                    {
                        self.toggle_pause();
                    }
                    if ui
                        .add_enabled(running, egui::Button::new(format!("■ {}", tr!("stop"))))
                        .clicked()
                    {
                        self.stop_session();
                    }
                    if ui
                        .button(tr!("clear"))
                        .on_hover_text(tr!("clear_preview_hover"))
                        .clicked()
                    {
                        self.clear();
                    }
                });
                ui.separator();
                toolbar_group(ui, "capture_navigation", 280.0, |ui| {
                    ui.label(tr!("goto"));
                    let goto_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.ui.goto_line).desired_width(90.0),
                    );
                    let goto_clicked = ui.button("↵").on_hover_text(tr!("goto")).clicked();
                    if goto_clicked
                        || (goto_resp.lost_focus()
                            && ctx.input(|i| i.key_pressed(egui::Key::Enter)))
                    {
                        match self.ui.goto_line.trim().parse::<usize>() {
                            Ok(n) if n > 0 => goto_target = Some(n - 1),
                            _ => self.status = tr!("invalid_line"),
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
            });
            if let Some(paged) = &self.paged {
                let progress = paged.progress();
                let current = progress.page;
                let pages = progress.pages;
                let complete = progress.complete;
                let fraction = progress.fraction;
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
                        .add_enabled(current + 1 < pages, egui::Button::new(tr!("page_next")))
                        .clicked()
                    {
                        requested = Some(current + 1);
                    }
                    if !complete {
                        ui.add(
                            egui::ProgressBar::new(fraction.clamp(0.0, 1.0)).desired_width(160.0),
                        );
                        ui.label(tr!("paged_indexing"));
                    }
                    ui.label(tr!("page_rows", { n: &progress.page_rows.to_string() }));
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
        if let Some(paged) = self.paged.as_mut() {
            let line = row as u64 + 1;
            match paged.goto_line(line, &self.ui.to_filter_spec()) {
                Ok(outcome) => self.show_paged_navigation(outcome, line),
                Err(error) => self.status = tr!("status_page_failed", { e: &error.to_string() }),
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
                .or_else(|| self.capture.status().path.map(Path::to_path_buf))
                .or_else(|| self.capture.status().directory.map(Path::to_path_buf));
            // Counts describe a loaded file, a live stream, or a capture; an
            // idle view has nothing to count, so it shows only "no file".
            let has_content = model.file_path.is_some()
                || self.capture.status().active
                || self.capture.status().running;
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
                    let global_rows = self.paged.as_ref().map(|paged| paged.progress().rows);
                    ui.label(format!(
                        "{} {}",
                        if self.capture.status().active {
                            tr!("cached_rows")
                        } else {
                            tr!("total")
                        },
                        self.paged
                            .as_ref()
                            .map(|paged| paged.progress().source_rows)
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
                    let detected = self.detected_encoding.clone();
                    let enc_label =
                        detected.unwrap_or_else(|| self.ui.encoding.as_str().to_owned());
                    ui.label(enc_label.to_uppercase());
                }
                let n = self.selected_rows.len();
                if n > 0 {
                    ui.separator();
                    ui.label(tr!("selected_n", { n: &n.to_string() }));
                }
                if self.capture.status().active && self.capture.status().omitted > 0 {
                    ui.separator();
                    ui.label(
                        tr!("preview_omitted", { n: &self.capture.status().omitted.to_string() }),
                    );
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
                painter.rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
                response.clone().on_hover_text(tr!("indicator_hover"));
                let model = self.model.read_recover();
                let total = model.filtered.len();
                if total > 0 {
                    let h = rect.height();
                    let buckets = (h.ceil() as usize).max(1);
                    self.indicator_cache.refresh(&model, buckets);
                    let left_col = egui::Rect::from_min_max(
                        rect.min,
                        egui::pos2(rect.min.x + rect.width() * 0.5, rect.max.y),
                    );
                    let right_col = egui::Rect::from_min_max(
                        egui::pos2(rect.min.x + rect.width() * 0.5, rect.min.y),
                        rect.max,
                    );
                    let paint_bucket = |bucket: usize, col: egui::Rect, color: Color32| {
                        let y = col.min.y + h * (bucket as f32) / (buckets as f32);
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(col.min.x, y),
                                egui::vec2(col.width(), 2.0),
                            ),
                            0.0,
                            color,
                        );
                    };
                    for &bucket in &self.indicator_cache.bookmark_buckets {
                        paint_bucket(bucket, left_col, Color32::from_rgb(80, 140, 255));
                    }
                    for &bucket in &self.indicator_cache.error_buckets {
                        paint_bucket(bucket, right_col, Color32::from_rgb(255, 80, 80));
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
        struct GutterRow {
            row_idx: usize,
            line_no: u64,
            selected: bool,
            y_range: egui::Rangef,
        }

        // Log table
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            self.refresh_highlight_caches();
            let column_keys = self.column_keys();
            let mut cols_show: Vec<(bool, String, f32)> = column_keys
                .iter()
                .map(|key| {
                    (
                        self.column_visible(key),
                        self.column_title(key),
                        self.cached_col_widths
                            .get(key)
                            .copied()
                            .unwrap_or_else(|| config::default_column_width(key)),
                    )
                })
                .collect();
            if !cols_show.iter().any(|(visible, _, _)| *visible) {
                let fallback = column_keys
                    .iter()
                    .position(|key| key != "bookmark")
                    .unwrap_or(0);
                cols_show[fallback].0 = true;
            }
            let last_visible = cols_show.iter().rposition(|(v, _, _)| *v);
            let pending_scroll = self.pending_scroll.take();
            let sel = self.selected_rows.clone();

            // Row/header heights scale with the font so larger sizes don't clip.
            // ~1.35× line-height matches egui's default proportions for tables.
            let font = FontId::monospace(self.cfg.view.font_size);
            let row_h = (self.cfg.view.font_size * 1.35).ceil().max(16.0);
            let header_h = (self.cfg.view.font_size * 1.6).ceil().max(20.0);
            let table_style = ui.visuals().table;
            let row_stride = row_h + table_style.cell_margin.sum().y + table_style.row_stroke.width;
            let header_outer_h =
                header_h + table_style.cell_margin.sum().y + table_style.header_stroke.width;

            // Acquire the model read lock once per frame so the gutter width,
            // table rows, and gutter line numbers all observe the same snapshot.
            let model = self.model.read_recover();
            let show_empty_shortcuts = model.entries.is_empty();
            let entries = &model.entries;
            let filtered = &model.filtered;
            let bookmarks = &model.bookmarks;

            let gutter_width = if show_empty_shortcuts {
                0.0
            } else {
                // Entries are strictly ascending by line_no, so the last entry
                // gives the maximum digit count in O(1).
                let max_line_digits =
                    line_no_digits(entries.last().map_or(0, |entry| entry.line_no));
                let digit_width = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, '0'));
                (digit_width * max_line_digits as f32 + 16.0).clamp(36.0, 160.0)
            };
            let available = ui.available_rect_before_wrap();
            let gutter_rect = egui::Rect::from_min_size(
                available.min,
                egui::vec2(gutter_width, available.height()),
            );
            let table_rect = egui::Rect::from_min_size(
                available.min + egui::vec2(gutter_width, 0.0),
                egui::vec2(
                    (available.width() - gutter_width).max(1.0),
                    available.height(),
                ),
            );
            let available_rows = ((table_rect.height() - header_outer_h) / row_stride)
                .floor()
                .max(0.0) as usize;

            // Forward vertical wheel scrolling while hovering the fixed gutter
            // into the table's scroll area.
            let gutter_wheel_y = if !show_empty_shortcuts && ui.rect_contains_pointer(gutter_rect) {
                ctx.input(|i| i.smooth_scroll_delta.y)
            } else {
                0.0
            };
            if gutter_wheel_y != 0.0 {
                ctx.input_mut(|i| i.smooth_scroll_delta.y = 0.0);
            }

            let highlight_palette: &[Color32] = &self.cached_highlight_palette;
            let highlight_tokens: &[String] = &self.cached_highlight_tokens;
            let find_tokens: &[String] = &self.cached_find_tokens;
            let use_highlight = !highlight_tokens.is_empty() || !find_tokens.is_empty();

            let mut clicked_row: Option<usize> = None;
            let mut double_clicked_row: Option<usize> = None;
            let mut alt_left_tag: Option<String> = None;
            let mut copy_cell_text: Option<String> = None;
            let alt = ctx.input(|i| i.modifiers.alt);
            let mut open_picker: Option<(PickerCol, egui::Pos2)> = None;
            let mut hide_col_idx: Option<usize> = None;
            // Widths captured from body.widths() this frame; mapped back to the
            // named cached_col_widths map below (visible columns only).
            let mut new_col_widths: Option<Vec<f32>> = None;
            let mut gutter_rows: Vec<GutterRow> = Vec::new();
            let mut table_output: Option<egui::scroll_area::ScrollAreaOutput<()>> = None;

            let picker_of = |key: &str| -> Option<PickerCol> {
                match key {
                    "level" => Some(PickerCol::Level),
                    "pid" => Some(PickerCol::Pid),
                    "tid" => Some(PickerCol::Tid),
                    "tag" => Some(PickerCol::Tag),
                    _ => None,
                }
            };

            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(table_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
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
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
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
                    if let Some(scroll_to) = pending_scroll {
                        table = table.scroll_to_row(scroll_to, Some(egui::Align::Center));
                    }

                    table_output = Some(
                        table
                            .header(header_h, |mut h| {
                                for (i, (visible, name, _)) in cols_show.iter().enumerate() {
                                    if !*visible {
                                        continue;
                                    }
                                    let pk = picker_of(&column_keys[i]);
                                    // Dropdown marker: use ▼ (U+25BC) — a universally recognized
                                    // "click for menu" symbol rendered from the Proportional
                                    // font fallback chain (Monospace now mirrors Proportional).
                                    let label = if pk.is_some() {
                                        format!("{name} ▼")
                                    } else {
                                        name.to_string()
                                    };
                                    h.col(|ui| {
                                        let resp = ui
                                            .add(
                                                egui::Label::new(
                                                    egui::RichText::new(&label)
                                                        .font(font.clone())
                                                        .strong(),
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                            )
                                            .on_hover_text(&label);
                                        if let Some(p) = pk {
                                            if resp.clicked() {
                                                open_picker = Some((p, resp.rect.left_bottom()));
                                            }
                                        }
                                        resp.context_menu(|ui| {
                                            let can_filter = pk.is_some();
                                            if ui
                                                .add_enabled(
                                                    can_filter,
                                                    egui::Button::new(tr!("filter_this")),
                                                )
                                                .clicked()
                                            {
                                                if let Some(p) = pk {
                                                    open_picker =
                                                        Some((p, resp.rect.left_bottom()));
                                                }
                                                ui.close();
                                            }
                                            ui.separator();
                                            // Forbid hiding the last visible column (keeps the
                                            // table and its headers usable).
                                            let only_one_col =
                                                cols_show.iter().filter(|(v, _, _)| *v).count()
                                                    == 1;
                                            if ui
                                                .add_enabled(
                                                    !only_one_col,
                                                    egui::Button::new(tr!("hide_this")),
                                                )
                                                .clicked()
                                            {
                                                hide_col_idx = Some(i);
                                                ui.close();
                                            }
                                        });
                                    });
                                }
                            })
                            .body(|mut body| {
                                // Capture current column widths (visible columns only) so we
                                // can persist them on exit via cached_col_widths.
                                new_col_widths = Some(body.widths().to_vec());
                                if gutter_wheel_y != 0.0 {
                                    body.ui_mut().scroll_with_delta_animation(
                                        egui::vec2(0.0, gutter_wheel_y),
                                        egui::style::ScrollAnimation::none(),
                                    );
                                }
                                if show_empty_shortcuts {
                                    let shortcut_rows = &self.cached_shortcut_rows;
                                    let row_count =
                                        EMPTY_SHORTCUT_TOP_PADDING_ROWS + shortcut_rows.len();
                                    body.rows(row_h, row_count, |mut row| {
                                        if row.index() < EMPTY_SHORTCUT_TOP_PADDING_ROWS {
                                            for (visible, _, _) in cols_show.iter() {
                                                if *visible {
                                                    row.col(|_| {});
                                                }
                                            }
                                            return;
                                        }
                                        let shortcut = &shortcut_rows
                                            [row.index() - EMPTY_SHORTCUT_TOP_PADDING_ROWS];
                                        let text = |s: &str| {
                                            egui::RichText::new(s)
                                                .font(font.clone())
                                                .color(Color32::DARK_GRAY)
                                        };
                                        for (key, (visible, _, _)) in
                                            column_keys.iter().zip(&cols_show)
                                        {
                                            if !visible {
                                                continue;
                                            }
                                            row.col(|ui| {
                                                let value = match key.as_str() {
                                                    "level" => "I",
                                                    "tag" => &shortcut.tag,
                                                    "message" => &shortcut.message,
                                                    _ => "",
                                                };
                                                ui.add(egui::Label::new(text(value)).truncate());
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
                                                egui::RichText::new(s)
                                                    .font(font.clone())
                                                    .color(col),
                                            )
                                            .truncate(),
                                        );
                                    };

                                    // Capture this frame's outer row y-range directly from the
                                    // cell Ui's max_rect (inner_rect = outer_rect - cell_margin).
                                    // Do NOT use `row.response().rect`: in egui 0.38 `Ui::response`
                                    // reads the *previous* pass's rect, which is `Rect::NOTHING`
                                    // for every newly scrolled-in row during live streaming.
                                    let mut row_y_range: Option<egui::Rangef> = None;
                                    macro_rules! row_col {
                                        (|$ui:ident| $body:expr) => {
                                            row.col(|$ui| {
                                                if row_y_range.is_none() {
                                                    row_y_range = Some(
                                                        ($ui.max_rect() + table_style.cell_margin)
                                                            .y_range(),
                                                    );
                                                }
                                                $body
                                            })
                                        };
                                    }

                                    for (key, (visible, _, _)) in column_keys.iter().zip(&cols_show)
                                    {
                                        if !visible {
                                            continue;
                                        }
                                        match key.as_str() {
                                            "date" => {
                                                row_col!(|ui| {
                                                    render(ui, e.date());
                                                });
                                            }
                                            "time" => {
                                                row_col!(|ui| {
                                                    render(ui, e.time());
                                                });
                                            }
                                            "level" => {
                                                row_col!(|ui| {
                                                    render(ui, &self.cell_text(e, "level"));
                                                });
                                            }
                                            "pid" => {
                                                row_col!(|ui| {
                                                    render(ui, e.pid());
                                                });
                                            }
                                            "tid" => {
                                                row_col!(|ui| {
                                                    render(ui, e.tid());
                                                });
                                            }
                                            "uid" => {
                                                row_col!(|ui| {
                                                    render(ui, e.uid());
                                                });
                                            }
                                            "tag" => {
                                                // Render a plain (non-interactive) label so the *cell*
                                                // keeps the pointer hover — an inner Sense::click label
                                                // would steal it and kill the row-hover highlight.
                                                let (_, resp) = row_col!(|ui| {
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
                                            }
                                            "bookmark" => {
                                                row_col!(|ui| {
                                                    if is_bookmarked {
                                                        ui.add(egui::Label::new(
                                                            egui::RichText::new("★")
                                                                .font(font.clone())
                                                                .color(Color32::from_rgb(
                                                                    80, 140, 255,
                                                                )),
                                                        ));
                                                    }
                                                });
                                            }
                                            "message" => {
                                                let (_, resp) = row_col!(|ui| {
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
                                                            copy_cell_text = Some(
                                                                Self::copy_selected_column_text(
                                                                    entries,
                                                                    filtered,
                                                                    &self.selected_rows,
                                                                    |e| e.message(),
                                                                ),
                                                            );
                                                        } else {
                                                            copy_cell_text =
                                                                Some(e.message().to_string());
                                                        }
                                                        ui.close();
                                                    }
                                                    if ui.button(tr!("copy_row")).clicked() {
                                                        if self.selected_rows.len() > 1 {
                                                            copy_cell_text = Some(
                                                                self.selected_rows_text(&model),
                                                            );
                                                        } else {
                                                            copy_cell_text =
                                                                Some(self.visible_row_text(e));
                                                        }
                                                        ui.close();
                                                    }
                                                });
                                            }
                                            _ => {
                                                let (_, response) =
                                                    row_col!(|ui| render(ui, e.field(key)));
                                                response.context_menu(|ui| {
                                                    if ui.button(tr!("copy_cell")).clicked() {
                                                        copy_cell_text =
                                                            Some(e.field(key).to_owned());
                                                        ui.close();
                                                    }
                                                });
                                            }
                                        }
                                    }

                                    let response = row.response();
                                    if let Some(y_range) = row_y_range {
                                        gutter_rows.push(GutterRow {
                                            row_idx,
                                            line_no: e.line_no,
                                            selected: is_selected,
                                            y_range,
                                        });
                                    }
                                    if response.clicked() {
                                        clicked_row = Some(row_idx);
                                    }
                                    if response.double_clicked() {
                                        double_clicked_row = Some(row_idx);
                                    }
                                });
                            }),
                    );
                },
            );

            drop(model);
            self.visible_table_rows = available_rows.max(1);

            #[cfg(test)]
            {
                self.last_gutter_rect = (!show_empty_shortcuts).then_some(gutter_rect);
                self.last_gutter_rows = gutter_rows
                    .iter()
                    .map(|row| (row.row_idx, row.line_no, row.y_range))
                    .collect();
                self.last_table_scroll_offset_y = table_output
                    .as_ref()
                    .map_or(0.0, |output| output.state.unclamped_offset().y);
            }

            // Render the fixed source-line gutter at the exact screen-space y
            // ranges painted by the table this frame so scrolling and selection
            // highlights never desync by a frame.
            if !show_empty_shortcuts {
                if let Some(output) = table_output {
                    let body_top = output.inner_rect.top();
                    let body_bottom = output.inner_rect.bottom();
                    let full_gutter = egui::Rect::from_min_max(
                        gutter_rect.min,
                        egui::pos2(gutter_rect.right(), body_bottom),
                    );
                    let body_clip = egui::Rect::from_min_max(
                        egui::pos2(gutter_rect.left(), body_top),
                        egui::pos2(gutter_rect.right(), body_bottom),
                    );
                    let divider = ui.visuals().widgets.noninteractive.bg_stroke;
                    let full_painter = ui.painter().with_clip_rect(full_gutter);
                    full_painter.rect_filled(full_gutter, 0.0, ui.visuals().faint_bg_color);

                    let body_painter = ui.painter().with_clip_rect(body_clip);
                    let selected_fill = ui.visuals().table_selected_row_fill();
                    let selected_text = ui.visuals().selection.stroke.color;
                    let normal_text = ui.visuals().text_color();
                    for row in &gutter_rows {
                        let row_rect =
                            egui::Rect::from_x_y_ranges(gutter_rect.x_range(), row.y_range);
                        let hit_rect = row_rect.intersect(body_clip);
                        if hit_rect.is_positive() {
                            let resp = ui.interact(
                                hit_rect,
                                ui.scope_id().with(("gutter_row", row.row_idx)),
                                egui::Sense::click(),
                            );

                            if resp.clicked() {
                                clicked_row = Some(row.row_idx);
                            }
                            if resp.double_clicked() {
                                double_clicked_row = Some(row.row_idx);
                            }
                        }
                        if row.selected {
                            body_painter.rect_filled(row_rect, 0.0, selected_fill);
                        }
                        body_painter.text(
                            egui::pos2(gutter_rect.right() - 8.0, row_rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            row.line_no.to_string(),
                            font.clone(),
                            if row.selected {
                                selected_text
                            } else {
                                normal_text
                            },
                        );
                    }
                    if !divider.is_empty() {
                        let divider_x = full_gutter.right() - divider.width * 0.5;
                        full_painter.line_segment(
                            [
                                egui::pos2(divider_x, full_gutter.top()),
                                egui::pos2(divider_x, full_gutter.bottom()),
                            ],
                            divider,
                        );
                    }
                }
            }

            let ctrl_or_cmd = ctx.input(|i| i.modifiers.command || i.modifiers.ctrl);
            let shift = ctx.input(|i| i.modifiers.shift);

            // Persist visible-column widths by field name, keeping only overrides.
            // Skip the last visible column: it uses Column::remainder() and
            // stretches to fill the viewport, so saving its rendered width back
            // would turn the expanded width into a permanent at_least floor.
            if let Some(widths) = new_col_widths {
                let mut wi = 0usize;
                for (i, (visible, _, _)) in cols_show.iter().enumerate() {
                    if *visible {
                        if Some(i) != last_visible {
                            if let Some(&width) = widths.get(wi) {
                                let key = &column_keys[i];
                                if width == config::default_column_width(key) {
                                    self.cached_col_widths.remove(key);
                                } else {
                                    self.cached_col_widths.insert(key.clone(), width);
                                }
                            }
                        }
                        wi += 1;
                    }
                }
            }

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
            if let Some(txt) = copy_cell_text {
                let n = txt.lines().count();
                self.copy_text_to_clipboard(&txt, n);
            }

            // Hide column requested from column-header context menu.
            if let Some(idx) = hide_col_idx {
                self.set_column_visible(&column_keys[idx], false);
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
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn translation_catalogs() -> (HashMap<String, String>, HashMap<String, String>) {
        let en = egui_i18n::parse_translations(include_str!("../assets/i18n/en-US.egl"), true);
        let zh = egui_i18n::parse_translations(include_str!("../assets/i18n/zh-CN.egl"), true);
        (en, zh)
    }

    fn translation_placeholders(template: &str) -> BTreeSet<String> {
        let placeholders = regex::Regex::new(r"\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
        placeholders
            .captures_iter(template)
            .map(|capture| capture[1].to_string())
            .collect()
    }

    #[test]
    fn translation_catalogs_have_matching_keys_and_placeholders() {
        let (en, zh) = translation_catalogs();
        let en_keys: BTreeSet<_> = en.keys().cloned().collect();
        let zh_keys: BTreeSet<_> = zh.keys().cloned().collect();
        assert_eq!(
            en_keys, zh_keys,
            "translation catalogs must define the same keys"
        );

        for (key, template) in &en {
            assert_eq!(
                translation_placeholders(template),
                translation_placeholders(&zh[key]),
                "translation placeholders differ for {key:?}"
            );
        }
    }

    #[test]
    fn literal_translation_calls_provide_all_template_arguments() {
        let (en, zh) = translation_catalogs();
        let source = include_str!("app.rs");
        let calls =
            regex::Regex::new(r#"\btr!\(\s*"([^"]+)"\s*(?:,\s*\{([^{}]*)\}\s*)?,?\s*\)"#).unwrap();
        let argument_names = regex::Regex::new(r"(?:^|,)\s*([A-Za-z_][A-Za-z0-9_]*)\s*:").unwrap();
        let mut call_count = 0;

        for call in calls.captures_iter(source) {
            let key = &call[1];
            let en_template = en
                .get(key)
                .unwrap_or_else(|| panic!("translation key {key:?} is missing from en-US"));
            assert!(
                zh.contains_key(key),
                "translation key {key:?} is missing from zh-CN"
            );

            let expected = translation_placeholders(en_template);
            let provided: BTreeSet<_> = argument_names
                .captures_iter(call.get(2).map_or("", |arguments| arguments.as_str()))
                .map(|capture| capture[1].to_string())
                .collect();
            assert_eq!(
                provided, expected,
                "translation call {key:?} must provide exactly its template arguments"
            );
            call_count += 1;
        }

        assert!(
            call_count >= 100,
            "expected to inspect at least 100 translation calls"
        );
    }

    #[cfg(unix)]
    pub(super) fn shell_test_transport() -> transport::TransportConfig {
        transport::TransportConfig {
            bin: "custom-tool".into(),
            args: Vec::new(),
            list_args: vec!["list".into()],
            device_flag: "--device".into(),
            list_format: transport::ListFormat::Lines,
            stdout_error_prefixes: Vec::new(),
            list_ignore_prefixes: Vec::new(),
        }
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

    fn tmp_txt(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lf_{tag}_{}.txt", std::process::id()))
    }

    /// Environment-dependent smoke test for the system font fallback installed by
    /// `App::from_ctx`. Kept ignored so CI machines without CJK fonts stay green.
    #[test]
    #[ignore = "Depends on installed system CJK fonts"]
    fn system_font_provider_fills_chinese_and_fullwidth_glyphs() {
        let ctx = egui::Context::default();
        let _app = App::new_for_test(&ctx);

        let mut output = ctx.run_ui(Default::default(), |ui| {
            for family in [
                &egui::FontFamily::Proportional,
                &egui::FontFamily::Monospace,
            ] {
                let font_id = egui::FontId::new(14.0, family.clone());
                for c in [
                    '中', '文', '日', '本', '語', 'Ａ', '＂', '：', '｜', '、', '。', '「', '」',
                    '〜', '￥',
                ] {
                    assert!(
                        ui.fonts_mut(|fonts| fonts.has_glyph(&font_id, c)),
                        "system font provider did not fill {c:?} for {family:?}"
                    );
                }
            }
        });
        output.textures_delta.clear();
    }

    #[cfg(unix)]
    #[test]
    fn clear_discards_a_backlog_queued_during_capture() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        let epoch = app.model.source_epoch().load(Ordering::Acquire);
        let gate = tmp_txt("capture_clear_gate");
        let script = format!(
            "while [ ! -e {} ]; do sleep 0.01; done; printf 'after clear\\n'",
            shlex::try_quote(gate.to_str().unwrap()).unwrap()
        );
        let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());

        // Clearing a live session must discard the backlog and allow its new
        // epoch through immediately, including the very first post-clear line.
        let (session_tx, session_rx) = transport::log_channel();
        let fwd_tx = app.line_tx.clone();
        std::thread::spawn(move || {
            while let Ok((ep, line)) = session_rx.recv() {
                if !fwd_tx.send_line(ep, line) {
                    break;
                }
            }
        });
        let session = transport::Session::start(
            shell_test_transport(),
            Some("/bin/sh"),
            None,
            &cmd,
            session_tx,
            epoch,
        )
        .expect("shell-backed session should start");
        app.capture.test_state_mut().session = Some(session);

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

    #[test]
    fn failed_loader_spawn_preserves_the_current_document() {
        use std::io::Write;

        let old_path = tmp_txt("loader_spawn_old");
        let new_path = tmp_txt("loader_spawn_new");
        std::fs::write(&old_path, "old one\nold two\n").unwrap();
        std::fs::write(&new_path, "new one\nnew two\n").unwrap();

        let mut app = App::new_for_test(&egui::Context::default());
        app.open_file(&old_path).unwrap();
        wait_until(|| app.model.read_recover().filtered.len() == 2);
        let epoch = app.model.source_epoch().load(Ordering::Acquire);
        let recent = app.cfg.recent.files.clone();
        app.selected_rows.insert(0);
        app.selection_anchor = Some(0);
        app.selection_cursor = Some(0);
        app.pending_scroll = Some(0);
        app.record_full_reported = true;
        app.load_error = Some("previous load error".into());
        app.detected_encoding = Some("UTF-8".into());

        let error = {
            let _fail = FailFileLoadSpawnGuard::new();
            app.open_file(&new_path)
                .expect_err("forced loader spawn failure must be reported")
        };
        assert!(error
            .to_string()
            .contains("forced file-load thread spawn failure"));
        assert_eq!(app.model.source_epoch().load(Ordering::Acquire), epoch);
        {
            let model = app.model.read_recover();
            assert_eq!(model.file_path.as_deref(), Some(old_path.as_path()));
            assert_eq!(
                model
                    .entries
                    .iter()
                    .map(|entry| entry.raw())
                    .collect::<Vec<_>>(),
                ["old one", "old two"]
            );
            assert!(app.selected_rows_text(&model).ends_with("old one"));
        }
        assert_eq!(app.selection_anchor, Some(0));
        assert_eq!(app.selection_cursor, Some(0));
        assert_eq!(app.pending_scroll, Some(0));
        assert!(app.record_full_reported);
        assert_eq!(app.load_error.as_deref(), Some("previous load error"));
        assert_eq!(app.detected_encoding.as_deref(), Some("UTF-8"));
        assert_eq!(app.cfg.recent.files, recent);

        // The previous document is not merely still cached: its follower keeps
        // running, so appends remain visible and usable after the failed switch.
        let mut old_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&old_path)
            .unwrap();
        old_file.write_all(b"old three\n").unwrap();
        wait_until(|| app.model.read_recover().entries.len() == 3);
        assert_eq!(app.model.read_recover().entries[2].raw(), "old three");

        app.clear();
        std::fs::remove_file(old_path).unwrap();
        std::fs::remove_file(new_path).unwrap();
    }

    fn wait_until(ready: impl FnMut() -> bool) {
        wait_until_with_timeout(Duration::from_secs(5), ready);
    }

    fn wait_until_with_timeout(timeout: Duration, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + timeout;
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "background work timed out after {timeout:?}"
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
        // Include configured capture spans while retaining one checkpoint per page.
        app.paged_file_budget = 8 * 1024 * 1024;
        app.open_paged_file(&path).unwrap();
        wait_until(|| {
            app.poll_paged();
            app.model.read_recover().entries.len() == paged_file::CHECKPOINT_ROWS as usize
                && app.paged.as_ref().unwrap().progress().complete
        });
        assert_eq!(app.model.read_recover().entries[0].line_no, 1);
        assert_eq!(app.paged.as_ref().unwrap().progress().pages, 3);

        app.request_paged_page(2).unwrap();
        wait_until(|| {
            app.poll_paged();
            !app.paged.as_ref().unwrap().progress().loading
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
            (paged.progress().filtered && paged.progress().complete)
                && !paged.progress().loading
                && !app.model.read_recover().entries.is_empty()
                && app
                    .model
                    .read_recover()
                    .entries
                    .iter()
                    .all(|entry| entry.message().contains("special"))
        });
        assert_eq!(
            app.paged.as_ref().unwrap().progress().rows,
            (paged_file::CHECKPOINT_ROWS * 2 + 26) / 10
        );

        app.ui.find.clear();
        app.ui.find_on = false;
        app.notify_filter();
        wait_until(|| {
            app.poll_paged();
            !app.paged.as_ref().unwrap().progress().loading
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
        // Include configured capture spans while retaining one checkpoint per page.
        app.paged_file_budget = 8 * 1024 * 1024;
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

        // Unbookmarking removes it from both representations.
        app.toggle_bookmark(0);
        assert!(app.model.read_recover().bookmarks.is_empty());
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
        // Include configured capture spans while retaining one checkpoint per page.
        app.paged_file_budget = 8 * 1024 * 1024;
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
        wait_until_with_timeout(Duration::from_secs(15), || {
            app.poll_paged();
            app.paged
                .as_ref()
                .is_some_and(|paged| paged.progress().retried)
        });
        // `retried` is set as soon as the replacement index starts building. Wait
        // for that index to finish before requesting its second page; otherwise a
        // slow rebuild can still reject page 1 as not indexed and never fall back.
        wait_until_with_timeout(Duration::from_secs(15), || {
            app.poll_paged();
            app.paged.as_ref().is_some_and(|paged| {
                let progress = paged.progress();
                progress.retried && progress.complete && !progress.loading
            }) && app.model.read_recover().entries.len() == paged_file::CHECKPOINT_ROWS as usize
        });

        // Second change: the file is still being written, so paging gives up.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"01-01 00:00:00.000  1  2 I Tag: appended twice\n")
            .unwrap();
        app.request_paged_page(1).unwrap();
        wait_until_with_timeout(Duration::from_secs(15), || {
            app.poll_paged();
            app.paged.is_none()
        });
        // The fallback performs a second full streaming load. macOS CI can run
        // this alongside other I/O-heavy tests, so give that work its own budget
        // instead of treating a slow runner as a deadlock.
        wait_until_with_timeout(Duration::from_secs(15), || {
            app.model.read_recover().entries.len() == total as usize + 2
        });
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stale_paged_export_failure_does_not_recover_the_current_document() {
        let path_a = tmp_txt("paged_export_stale_a");
        let path_b = tmp_txt("paged_export_stale_b");
        std::fs::write(&path_a, b"01-01 00:00:00.000  1  2 I Tag: document A\n").unwrap();
        std::fs::write(&path_b, b"01-01 00:00:01.000  3  4 W Tag: document B\n").unwrap();

        let mut app = App::new_for_test(&egui::Context::default());
        app.open_paged_file(&path_a).unwrap();
        wait_paged_page(&mut app);
        let epoch_a = app.model.source_epoch().load(Ordering::Acquire);

        // The export for A is still in flight when the user opens B.
        app.open_paged_file(&path_b).unwrap();
        wait_paged_page(&mut app);
        let epoch_b = app.model.source_epoch().load(Ordering::Acquire);
        assert_ne!(epoch_a, epoch_b, "opening B must replace A's source epoch");
        let entries_before = app
            .model
            .read_recover()
            .entries
            .iter()
            .map(|entry| entry.raw().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(entries_before.len(), 1);
        assert!(entries_before[0].contains("document B"));

        // Deliver A's delayed failure after B is already on screen.
        let reason = "file changed during export";
        let (tx, rx) = bounded(1);
        app.save_result_rx = Some(rx);
        tx.send(SaveOutcome::FileChanged {
            reason: reason.into(),
            source_epoch: epoch_a,
        })
        .unwrap();
        app.poll_save_result();

        assert!(app.save_result_rx.is_none());
        assert_eq!(
            app.model.source_epoch().load(Ordering::Acquire),
            epoch_b,
            "a stale export result must not reload the current document"
        );
        assert_eq!(app.paged.as_ref().unwrap().path(), path_b.as_path());
        assert!(
            !app.paged.as_ref().unwrap().progress().retried,
            "a stale export result must not rebuild B's index"
        );
        assert_eq!(
            app.model.read_recover().file_path.as_deref(),
            Some(path_b.as_path())
        );
        let entries_after = app
            .model
            .read_recover()
            .entries
            .iter()
            .map(|entry| entry.raw().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(entries_after, entries_before);
        assert_eq!(
            app.status,
            tr!("status_save_failed", { e: &reason.to_string() })
        );

        app.clear();
        std::fs::remove_file(path_a).unwrap();
        std::fs::remove_file(path_b).unwrap();
    }

    #[test]
    fn matching_paged_export_failure_recovers_the_current_document() {
        let path = tmp_txt("paged_export_current");
        std::fs::write(&path, b"01-01 00:00:00.000  1  2 I Tag: current\n").unwrap();

        let mut app = App::new_for_test(&egui::Context::default());
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        let epoch = app.model.source_epoch().load(Ordering::Acquire);

        let reason = "file changed during export";
        let (tx, rx) = bounded(1);
        app.save_result_rx = Some(rx);
        tx.send(SaveOutcome::FileChanged {
            reason: reason.into(),
            source_epoch: epoch,
        })
        .unwrap();
        app.poll_save_result();

        assert_ne!(
            app.model.source_epoch().load(Ordering::Acquire),
            epoch,
            "a current export result must replace the changed source"
        );
        assert!(app.paged.as_ref().unwrap().progress().retried);
        assert_eq!(
            app.status,
            tr!("status_paged_reloading", { e: &reason.to_string() })
        );
        wait_paged_page(&mut app);
        assert_eq!(app.model.read_recover().entries.len(), 1);
        assert!(app.model.read_recover().entries[0]
            .raw()
            .contains("current"));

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
            !paged.progress().loading && paged.progress().complete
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
        // Include configured capture spans while retaining one checkpoint per page.
        app.paged_file_budget = 8 * 1024 * 1024; // max line ≈ 2 MiB < 3 MiB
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
    fn paged_bookmark_visibility_keeps_the_current_page_and_filter_index() {
        let path = tmp_txt("paged_bookmarks");
        std::fs::write(&path, b"keep first\nkeep second\nother\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.ui.find = "keep".into();
        app.ui.find_on = true;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        let generation = app.model.read_recover().source_generation;
        app.toggle_bookmark(0);
        app.ui.bookmarks_only = true;
        app.notify_filter();
        wait_paged_page(&mut app);
        wait_until(|| app.model.read_recover().filtered == [0]);
        assert!(app.model.read_recover().bookmarks.contains(&0));
        assert_eq!(app.model.read_recover().source_generation, generation);
        app.ui.bookmarks_only = false;
        app.notify_filter();
        wait_until(|| app.model.read_recover().filtered.len() == 2);
        assert!(app.model.read_recover().bookmarks.contains(&0));
        assert_eq!(app.model.read_recover().source_generation, generation);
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
        app.capture.test_state_mut().recording = Some(state.clone());
        app.model.mark_full_for_test();
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        assert!(app.capture.test_state().recording.is_none());
        assert!(app.capture.test_state().preview_rx.is_none());
        assert!(!app.model.is_full());
        app.goto_line(49);
        app.goto_line(75);
        wait_paged_page(&mut app);
        let model = app.model.read_recover();
        let selected = *app.selected_rows.iter().next().unwrap();
        assert_eq!(model.entries[model.filtered[selected] as usize].line_no, 76);
        assert!(model.estimated_bytes <= app.paged_file_budget);
        assert!(app.paged.as_ref().unwrap().progress().page > 1);
        drop(model);
        app.clear();
        assert!(app.capture.test_state().preview_rx.is_none());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn large_file_mode_requires_utf8() {
        let path = tmp_txt("large_mode_threshold");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(paged_file::FORCE_PAGING_BYTES)
            .unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.ui.encoding = EncodingChoice::Local;
        assert!(app
            .open_file(&path)
            .unwrap_err()
            .to_string()
            .contains("UTF-8"));
        assert!(app.paged.is_none());

        app.ui.encoding = EncodingChoice::Utf8;
        app.open_file(&path).unwrap();
        assert!(app.paged.is_some());
        app.clear();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn large_file_mode_rejects_utf16_boms_but_accepts_utf8_bom() {
        use std::io::Write;

        let mut app = App::new_for_test(&egui::Context::default());
        app.ui.encoding = EncodingChoice::Utf8;

        for (tag, bom) in [
            ("large_mode_utf16le", [0xff, 0xfe]),
            ("large_mode_utf16be", [0xfe, 0xff]),
        ] {
            let path = tmp_txt(tag);
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(&bom).unwrap();
            file.set_len(paged_file::FORCE_PAGING_BYTES).unwrap();
            drop(file);

            let result = app.open_file(&path);
            let entered_paged_mode = app.paged.is_some();
            app.clear();
            std::fs::remove_file(path).unwrap();

            let error = result.expect_err("UTF-16 BOM must not enter UTF-8 paging");
            assert!(!entered_paged_mode);
            assert!(error.to_string().contains("UTF-8"), "{error}");
        }

        let path = tmp_txt("large_mode_utf8_bom");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&[0xef, 0xbb, 0xbf]).unwrap();
        file.set_len(paged_file::FORCE_PAGING_BYTES).unwrap();
        drop(file);

        let result = app.open_file(&path);
        let entered_paged_mode = app.paged.is_some();
        app.clear();
        std::fs::remove_file(path).unwrap();

        result.unwrap();
        assert!(entered_paged_mode);
    }

    #[test]
    fn selected_rows_copy_reuses_the_locked_model_snapshot() {
        let (tx, rx) = bounded(1);
        let worker = thread::spawn(move || {
            let mut app = App::new_for_test(&egui::Context::default());
            app.selected_rows.extend([2, 0]);
            app.set_column_visible("message", true);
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
        app.capture.test_state_mut().recording = Some(state.clone());
        app.capture.test_state_mut().preview_rx = Some(
            recording::preview(
                state.clone(),
                0,
                0,
                app.model.source_epoch(),
                recording::Notify::default(),
            )
            .unwrap(),
        );
        let budget = memory::preview_budget(4, app.log_budget);
        app.selected_rows.insert(0);
        app.selection_anchor = Some(0);
        wait_until(|| {
            app.poll_recording();
            assert!(app.model.read_recover().estimated_bytes <= budget);
            app.capture.test_state().preview_offset == raw.len() as u64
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

        let (tx, rx) = io::line_channel(8, io::MAX_QUEUED_BYTES);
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
        ui.set_column_visible("", "", "uid", true);
        ui.set_column_visible("", "", "date", false);
        ui.set_column_visible("", "", "bookmark", true);
        ui.find = "needle".into();
        ui.find_on = false; // text present but explicitly disabled
        ui.highlight_on = true;

        ui.write_back(&mut cfg);
        let restored = UiState::from_config(&cfg);

        assert!(
            restored.column_visible("", "", "uid"),
            "UID visibility should persist"
        );
        assert!(
            !restored.column_visible("", "", "date"),
            "Date hidden should persist"
        );
        assert!(
            restored.column_visible("", "", "bookmark"),
            "Bookmark column should persist"
        );
        assert_eq!(restored.find, "needle");
        assert!(
            !restored.find_on,
            "a disabled Find must persist even with text present"
        );
        assert!(restored.highlight_on);
    }

    #[test]
    fn missing_filter_flags_default_to_disabled() {
        let mut cfg = Config::default();
        cfg.filters.find = "hello".into();
        cfg.filters.remove = "world".into();
        let ui = UiState::from_config(&cfg);
        assert!(!ui.find_on, "omitted Find flag → off");
        assert!(!ui.remove_on, "omitted Remove flag → off");
    }

    #[test]
    fn scoped_column_visibility_defaults_and_overrides_are_consistent() {
        let mut ui = UiState::from_config(&Config::default());
        assert!(!ui.column_visible("android", "logcat", "uid"));
        assert!(!ui.column_visible("android", "logcat", "bookmark"));
        assert!(ui.column_visible("android", "logcat", "pid"));

        ui.set_column_visible("android", "logcat", "uid", true);
        ui.set_column_visible("android", "logcat", "pid", false);
        assert!(ui.column_visible("android", "logcat", "uid"));
        assert!(!ui.column_visible("android", "logcat", "pid"));
        assert!(ui.column_visible("android", "other", "pid"));
        assert!(!ui.column_visible("android", "other", "uid"));
    }

    #[test]
    fn hidden_field_visibility_round_trips_through_config() {
        let ctx = egui::Context::default();
        let mut app = App::new_for_test(&ctx);
        app.set_column_visible("pid", false);
        app.set_column_visible("tag", false);
        app.sync_config_from_view();

        let text = toml::to_string(&app.cfg).unwrap();
        let restored = App::from_ctx(
            &egui::Context::default(),
            config::ConfigLoad::new(toml::from_str(&text).unwrap()),
            None,
        );

        assert!(!restored.column_visible("pid"));
        assert!(!restored.column_visible("tag"));
    }

    #[test]
    fn column_visibility_is_scoped_by_platform_and_command() {
        let mut app = App::new_for_test(&egui::Context::default());
        let platform = app.cfg.view.platform.clone();
        let command = app.selected_cmd.clone();
        app.set_column_visible("pid", false);

        app.cfg.view.platform = "another-platform".into();
        app.selected_cmd = "another-command".into();
        assert!(app.column_visible("pid"));

        app.cfg.view.platform = platform;
        app.selected_cmd = command;
        assert!(!app.column_visible("pid"));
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
    fn identical_find_and_highlight_spans_keep_both_styles() {
        let text = "before needle after";
        let job = build_highlighted(
            text,
            &["needle".into()],
            &["needle".into()],
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(job.text, text);
        let section = job
            .sections
            .iter()
            .find(|section| {
                &job.text[section.byte_range.start.0..section.byte_range.end.0] == "needle"
            })
            .expect("matched span should have its own layout section");
        assert_eq!(section.format.background, Color32::from_rgb(255, 220, 0));
        assert!(
            section.format.underline.width > 0.0,
            "the Find underline must survive an identical Highlight span"
        );
    }

    #[test]
    fn duplicate_tokens_do_not_multiply_match_scans() {
        let text = "a".repeat(64);
        let highlights = vec!["a".to_string(); 1024];
        let finds = vec!["a".to_string(); 1024];
        crate::filter::reset_range_scans();

        let job = build_highlighted(
            &text,
            &highlights,
            &finds,
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(
            crate::filter::range_scans(),
            2,
            "duplicate tokens must be scanned once per style"
        );
        assert_eq!(job.text, text);
        assert!(!job.sections.is_empty());
        assert!(job.sections.iter().all(|section| {
            section.format.background == Color32::from_rgb(255, 220, 0)
                && section.format.underline.width > 0.0
        }));
    }

    #[test]
    fn long_line_highlighting_stays_bounded_with_duplicate_tokens() {
        let text = "a".repeat(HIGHLIGHT_TEXT_LIMIT);
        let highlights = vec!["a".to_string(); 64];
        let finds = vec!["a".to_string(); 64];
        crate::filter::reset_range_scans();

        let job = build_highlighted(
            &text,
            &highlights,
            &finds,
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(crate::filter::range_scans(), 2);
        assert_eq!(job.text, text);
        assert_eq!(job.sections.len(), 1);
        assert_eq!(
            job.sections[0].format.background,
            Color32::from_rgb(255, 220, 0)
        );
        assert!(job.sections[0].format.underline.width > 0.0);
    }

    #[test]
    fn ordinary_ascii_highlight_survives_an_active_find_on_a_long_line() {
        let sha = "0123456789abcdef".repeat(4);
        let text = format!("request payload={}sha256={sha}", "x".repeat(10_000));
        let highlights = vec![sha.clone()];
        let finds = vec!["request".to_string()];

        let job = build_highlighted(
            &text,
            &highlights,
            &finds,
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(job.text, text);
        let request = job
            .sections
            .iter()
            .find(|section| {
                let range = &section.byte_range;
                &job.text[range.start.0..range.end.0] == "request"
            })
            .expect("Find should underline request");
        assert!(request.format.underline.width > 0.0);
        assert_eq!(request.format.background, Color32::TRANSPARENT);

        let matched_sha = job
            .sections
            .iter()
            .find(|section| {
                let range = &section.byte_range;
                job.text[range.start.0..range.end.0] == *sha
            })
            .expect("ordinary Highlight must not be starved by an active Find");
        assert_eq!(
            matched_sha.format.background,
            Color32::from_rgb(255, 220, 0)
        );
        assert_eq!(matched_sha.format.underline.width, 0.0);
    }

    #[test]
    fn distinct_overlapping_tokens_stay_within_highlight_work_budget() {
        let text = "a".repeat(HIGHLIGHT_TEXT_LIMIT);
        let highlights: Vec<String> = (1..=128).map(|len| "a".repeat(len)).collect();
        crate::filter::reset_work_spent();

        let job = build_highlighted(
            &text,
            &highlights,
            &[],
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        let spent = crate::filter::work_spent();
        assert!(
            spent <= HIGHLIGHT_WORK_LIMIT,
            "overlapping tokens performed {spent} units of highlight work, above the {HIGHLIGHT_WORK_LIMIT} budget"
        );
        assert_eq!(job.text, text);
        assert!(
            job.sections
                .iter()
                .any(|section| section.format.background != Color32::TRANSPARENT),
            "budgeted highlighting should still paint matches"
        );
    }

    #[test]
    fn pathological_highlights_do_not_starve_find_underlines() {
        let text = "a".repeat(HIGHLIGHT_TEXT_LIMIT);
        let highlights: Vec<String> = (1..=128).map(|len| "a".repeat(len)).collect();
        let finds = vec!["a".to_string()];
        crate::filter::reset_work_spent();

        let job = build_highlighted(
            &text,
            &highlights,
            &finds,
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert!(crate::filter::work_spent() <= HIGHLIGHT_WORK_LIMIT);
        assert!(
            job.sections.iter().any(|section| {
                section.format.underline.width > 0.0
                    && section.format.background != Color32::TRANSPARENT
            }),
            "reserved Find budget should still apply underlines over pathological highlights"
        );
    }

    #[test]
    fn unicode_lowercase_expansions_use_original_text_spans() {
        let text = "Kİ";
        let job = build_highlighted(
            text,
            &["k".into(), "i\u{307}".into()],
            &["i".into()],
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(job.text, text);
        for (matched, needs_find_underline) in [("K", false), ("İ", true)] {
            let section = job
                .sections
                .iter()
                .find(|section| {
                    &job.text[section.byte_range.start.0..section.byte_range.end.0] == matched
                })
                .unwrap_or_else(|| {
                    panic!("Unicode match should cover original character {matched}")
                });
            assert_eq!(
                section.format.background,
                Color32::from_rgb(255, 220, 0),
                "Unicode lowercase expansion should preserve Highlight for {matched}"
            );
            assert_eq!(
                section.format.underline.width > 0.0,
                needs_find_underline,
                "Find should match the Unicode lowercase expansion for {matched}"
            );
        }
    }

    #[test]
    fn highlighting_caps_long_text_on_a_utf8_boundary() {
        const DISPLAY_CAP: usize = 16 * 1024;
        let prefix = "x".repeat(DISPLAY_CAP - 1);
        let text = format!("{prefix}{}needle", "😀".repeat(64 * 1024));
        let job = build_highlighted(
            &text,
            &["needle".into()],
            &[],
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );

        assert_eq!(job.text, format!("{prefix}…"));
        assert!(!job.text.contains("needle"));
    }

    #[test]
    fn partial_find_highlight_overlap_splits_styles_at_endpoints() {
        let job = build_highlighted(
            "abc",
            &["bc".into()],
            &["ab".into()],
            Color32::WHITE,
            FontId::monospace(14.0),
            &[Color32::from_rgb(255, 220, 0)],
        );
        let background = Color32::from_rgb(255, 220, 0);
        for (text, highlighted, found) in
            [("a", false, true), ("b", true, true), ("c", true, false)]
        {
            let section = job
                .sections
                .iter()
                .find(|section| {
                    &job.text[section.byte_range.start.0..section.byte_range.end.0] == text
                })
                .unwrap_or_else(|| panic!("partial overlap should split out {text}"));
            assert_eq!(
                section.format.background == background,
                highlighted,
                "background for {text}"
            );
            assert_eq!(
                section.format.underline.width > 0.0,
                found,
                "underline for {text}"
            );
        }
    }

    #[test]
    fn overlapping_find_and_highlight_spans_split_without_style_bleed_in_either_order() {
        for (highlight, find, expected) in [
            (
                "cde",
                "def",
                [("c", true, false), ("de", true, true), ("f", false, true)],
            ),
            (
                "def",
                "cde",
                [("c", false, true), ("de", true, true), ("f", true, false)],
            ),
        ] {
            let job = build_highlighted(
                "abcdef",
                &[highlight.into()],
                &[find.into()],
                Color32::WHITE,
                FontId::monospace(14.0),
                &[Color32::from_rgb(255, 220, 0)],
            );
            let background = Color32::from_rgb(255, 220, 0);
            for (text, highlighted, found) in expected {
                let section = job
                    .sections
                    .iter()
                    .find(|section| {
                        &job.text[section.byte_range.start.0..section.byte_range.end.0] == text
                    })
                    .unwrap_or_else(|| panic!("overlap should split out {text}"));
                assert_eq!(
                    section.format.background == background,
                    highlighted,
                    "background for {text} must not bleed outside Highlight"
                );
                assert_eq!(
                    section.format.underline.width > 0.0,
                    found,
                    "underline for {text} must not bleed outside Find"
                );
            }
        }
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
    fn missing_transport_is_reported_without_running_adb_or_probing() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        crate::config::ensure_platforms(&mut cfg);
        cfg.platforms.get_mut("android").unwrap().transport = "missing".into();
        let mut app = App::from_ctx(&ctx, crate::config::ConfigLoad::new(cfg), None);
        app.config_save_allowed = false;
        assert!(app.platform_error.as_deref().unwrap().contains("missing"));

        app.devices.push("stale".into());
        let (tx, rx) = bounded(1);
        app.device_refresh = Some(DeviceRefresh {
            transport: "adb".into(),
            rx,
        });
        app.refresh_devices(ctx.clone());
        assert!(tx.send(Ok(vec!["stale-result".into()])).is_err());
        assert!(app.device_refresh.is_none());
        assert!(app.devices.is_empty());
        assert!(app.status.contains("missing"));

        app.run_session_with_preview(|_, _, _| {
            panic!("a missing transport must not create a recording or spawn a process")
        });
        assert!(!app.capture.status().running);
        assert!(app.status.contains("missing"));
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
            transport: app.transport.clone(),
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
            transport: "adb".into(),
            rx,
        });
        app.transport = "hdc".into();
        // echo deterministically returns "list targets", a valid hdc list line.
        app.cfg.transports.get_mut("hdc").unwrap().bin = "/bin/echo".into();
        app.refresh_devices(ctx.clone());
        assert!(tx.send(Ok(vec!["stale-adb-serial".into()])).is_err());
        assert_eq!(app.device_refresh.as_ref().unwrap().transport, "hdc");
        wait_until(|| {
            app.poll_device_refresh();
            app.device_refresh.is_none()
        });
        assert_eq!(app.devices, ["list targets"]);

        // Also cover a completed stale error reaching poll before refresh.
        let (tx, rx) = bounded(1);
        tx.send(Err("old adb failure".into())).unwrap();
        app.device_refresh = Some(DeviceRefresh {
            transport: "adb".into(),
            rx,
        });
        app.poll_device_refresh();
        assert!(!app.status.contains("old adb failure"));
        assert_eq!(app.device_refresh.as_ref().unwrap().transport, "hdc");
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
        let path = tmp_txt("paged_bookmark_rebuild");
        std::fs::write(&path, b"keep one\nother\nkeep two\n").unwrap();
        let mut app = App::new_for_test(&egui::Context::default());
        app.ui.find = "keep".into();
        app.ui.find_on = true;
        app.open_paged_file(&path).unwrap();
        wait_paged_page(&mut app);
        let generation = app.model.read_recover().source_generation;
        app.ui.bookmarks_only = true;
        app.notify_filter();
        assert!(!app.paged.as_ref().unwrap().progress().loading);
        assert_eq!(app.model.read_recover().source_generation, generation);
        app.ui.find = "other".into();
        app.notify_filter();
        wait_paged_page(&mut app);
        assert_eq!(app.model.read_recover().entries.len(), 1);
        assert_eq!(app.model.read_recover().entries[0].raw(), "other");
        assert_ne!(app.model.read_recover().source_generation, generation);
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
    fn level_mask_from_selection_preserves_empty_clear_and_nonempty_masks() {
        assert_eq!(
            level_mask_from_selection(&HashSet::new()),
            Some(LevelMask::empty())
        );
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

    #[test]
    fn goto_click_and_enter_navigate_to_same_row() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 100);

        h.state_mut().ui.goto_line = "42".into();
        h.run();
        h.get_by(|node| {
            node.role() == egui::Role::TextInput && node.value().as_deref() == Some("42")
        })
        .click();
        h.run();
        assert!(h
            .get_by(|node| {
                node.role() == egui::Role::TextInput && node.value().as_deref() == Some("42")
            })
            .is_focused());
        h.key_press(egui::Key::Enter);
        h.run();
        assert_eq!(h.state().selection_cursor, Some(41));

        h.state_mut().ui.goto_line = "0".into();
        h.run();
        h.get_by(|node| {
            node.role() == egui::Role::TextInput && node.value().as_deref() == Some("0")
        })
        .click();
        h.run();
        h.key_press(egui::Key::Enter);
        h.run();
        assert_eq!(h.state().selection_cursor, Some(41));
        assert_eq!(h.state().status, tr!("invalid_line"));

        h.state_mut().ui.goto_line = "15".into();
        h.run();
        h.get_by_label("↵").click();
        h.run();
        assert_eq!(h.state().selection_cursor, Some(14));
    }

    #[test]
    fn line_no_digits_counts_base10_width_without_allocation() {
        assert_eq!(line_no_digits(0), 1);
        assert_eq!(line_no_digits(1), 1);
        assert_eq!(line_no_digits(9), 1);
        assert_eq!(line_no_digits(10), 2);
        assert_eq!(line_no_digits(999), 3);
        assert_eq!(line_no_digits(1_000), 4);
        assert_eq!(line_no_digits(u64::MAX), 20);
    }

    #[test]
    fn fixed_gutter_is_hidden_when_empty_and_interactive_with_rows() {
        let mut h = Harness::builder()
            .with_size(egui::vec2(1350.0, 720.0))
            // Realistic 60fps frame step so two clicks fall inside egui's
            // double-click window (0.3s) instead of kittest's 0.25s default.
            .with_step_dt(1.0 / 60.0)
            .with_max_steps(20)
            .with_accessibility_check(false)
            .build_eframe(|cc| App::new_for_test(&cc.egui_ctx));
        h.run();
        assert!(
            h.state().last_gutter_rect.is_none(),
            "empty table should not show a line-number gutter"
        );

        h.state_mut().auto_scroll = false;
        inject(h.state_mut(), 120);
        h.run();
        let gutter = h
            .state()
            .last_gutter_rect
            .expect("non-empty table must render the gutter");
        assert!(gutter.width() >= 36.0);
        let target = h
            .state()
            .last_gutter_rows
            .iter()
            .copied()
            .find(|&(row_idx, _, _)| row_idx == 2)
            .expect("row 2 should be visible in the gutter");
        assert_eq!(target.1, 3);

        let click_pos = egui::pos2(gutter.center().x, target.2.center());
        h.hover_at(click_pos);
        h.event(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.event(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.run();
        assert_eq!(
            h.state().selection_cursor,
            Some(2),
            "clicking a gutter line number must select that row"
        );

        // Let egui's double-click window expire after the prior click on row 2
        // before double-clicking row 4 (otherwise egui classifies the second
        // click on row 4 as a triple-click).
        h.run_steps(25);

        // Double-clicking a gutter line number must toggle the row's bookmark.
        let bookmark_target = h
            .state()
            .last_gutter_rows
            .iter()
            .copied()
            .find(|&(row_idx, _, _)| row_idx == 4)
            .expect("row 4 should be visible in the gutter");
        let dbl_pos = egui::pos2(gutter.center().x, bookmark_target.2.center());
        h.hover_at(dbl_pos);
        for _ in 0..2 {
            h.event(egui::Event::PointerButton {
                pos: dbl_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            h.event(egui::Event::PointerButton {
                pos: dbl_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        h.run();
        assert!(
            h.state().model.read_recover().bookmarks.contains(&4),
            "double-clicking a gutter line number must bookmark that row"
        );

        // Hovering over the gutter and scrolling the mouse wheel must scroll the table.
        let before_scroll = h.state().last_table_scroll_offset_y;
        h.hover_at(click_pos);
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -120.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
        });
        h.run();
        assert!(
            h.state().last_table_scroll_offset_y > before_scroll,
            "mouse-wheel scrolling over the gutter should scroll the table (before={before_scroll}, after={})",
            h.state().last_table_scroll_offset_y
        );
    }

    #[cfg(unix)]
    #[test]
    fn fixed_gutter_paints_line_numbers_on_every_streaming_frame() {
        fn collect_row_texts(
            shape: &egui::epaint::Shape,
            gutter: egui::Rect,
            gutter_nums: &mut Vec<(u64, f32)>,
            table_msgs: &mut Vec<(u64, f32)>,
        ) {
            match shape {
                egui::epaint::Shape::Vec(shapes) => {
                    for child in shapes {
                        collect_row_texts(child, gutter, gutter_nums, table_msgs);
                    }
                }
                egui::epaint::Shape::Text(text) => {
                    let s = text.galley.text();
                    if gutter.contains(text.pos) {
                        if let Ok(n) = s.parse::<u64>() {
                            gutter_nums.push((n, text.pos.y));
                        }
                    } else if let Some(rest) = s.strip_prefix("msg ") {
                        if let Ok(n) = rest.parse::<u64>() {
                            table_msgs.push((n, text.pos.y));
                        }
                    }
                }
                _ => {}
            }
        }

        let mut h = Harness::builder()
            .with_size(egui::vec2(1350.0, 720.0))
            .with_step_dt(1.0 / 60.0)
            .with_max_steps(20)
            .with_accessibility_check(false)
            .build_eframe(|cc| App::new_for_test(&cc.egui_ctx));
        h.run();

        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
        h.state_mut().selected_cmd = r#"-c 'i=1; while [ $i -le 3000 ]; do echo "12-05 10:30:00.123 1234 5678 I MyApp: msg $i"; i=$((i+1)); done'"#.into();
        h.state_mut().run_session();

        let mut checked_streaming_frames = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            h.step();
            let Some(gutter) = h.state().last_gutter_rect else {
                continue;
            };
            let mut gutter_nums = Vec::new();
            let mut table_msgs = Vec::new();
            for clipped in &h.output().shapes {
                collect_row_texts(&clipped.shape, gutter, &mut gutter_nums, &mut table_msgs);
            }
            if !table_msgs.is_empty() {
                checked_streaming_frames += 1;
                assert_eq!(
                    gutter_nums.len(),
                    table_msgs.len(),
                    "every visible table row must have a line number painted on the same frame"
                );
                for ((g_no, g_y), (t_no, t_y)) in gutter_nums.iter().zip(&table_msgs) {
                    assert_eq!(g_no, t_no, "gutter line number must match the table row");
                    assert!(
                        (g_y - t_y).abs() <= 4.0,
                        "gutter y ({g_y}) must stay aligned with table row y ({t_y}) for line {g_no}"
                    );
                }
            }
            let done = {
                let m = h.state().model.read_recover();
                m.entries.len() == 3000 && m.filtered.len() == 3000
            };
            if done && checked_streaming_frames >= 3 {
                break;
            }
        }
        assert!(
            checked_streaming_frames >= 3,
            "expected multiple streaming frames, saw {checked_streaming_frames}"
        );
        h.state_mut().stop_session();
    }

    #[test]
    fn help_about_opens_modal_and_escape_closes_it() {
        let mut h = harness();
        h.run();
        assert!(!h.state().ui.show_about);

        h.get_by_label(&tr!("m_help")).click();
        h.run();
        h.get_by_label(&tr!("about")).click();
        h.run();
        assert!(h.state().ui.show_about);

        h.key_press(egui::Key::Escape);
        h.run();
        assert!(!h.state().ui.show_about);
    }

    #[test]
    fn help_about_title_bar_close_button_closes_it() {
        let mut h = harness();
        h.run();

        h.get_by_label(&tr!("m_help")).click();
        h.run();
        h.get_by_label(&tr!("about")).click();
        h.run();
        assert!(h.state().ui.show_about);

        h.get_by_label("Close window").click();
        h.run();
        assert!(!h.state().ui.show_about);
    }

    #[test]
    fn help_about_backdrop_click_closes_without_touching_underlying_controls() {
        let mut h = harness();
        h.run();
        let auto_scroll = h.state().auto_scroll;

        h.get_by_label(&tr!("m_help")).click();
        h.run();
        h.get_by_label(&tr!("about")).click();
        h.run();
        assert!(h.state().ui.show_about);

        // The click lands on the modal backdrop, not the control underneath it.
        h.get_by_label(&tr!("auto_scroll")).click();
        h.run();
        assert!(!h.state().ui.show_about);
        assert_eq!(h.state().auto_scroll, auto_scroll);
    }

    #[test]
    fn compact_filters_preserve_highlight_selection_and_wrap_at_narrow_width() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        h.state_mut().selected_rows = HashSet::from([2, 3]);
        h.run();
        let find_y = h.get_by_label(&tr!("find")).rect().center().y;
        let remove_y = h.get_by_label(&tr!("remove")).rect().center().y;
        assert!((find_y - remove_y).abs() < 2.0);
        h.get_by_label(&tr!("highlight")).click();
        h.run();
        assert_eq!(h.state().selected_rows, HashSet::from([2, 3]));
        h.set_size(egui::vec2(650.0, 720.0));
        h.run();
        assert!(
            h.get_by_label(&tr!("remove")).rect().center().y
                > h.get_by_label(&tr!("find")).rect().center().y
        );
        for key in [
            "find",
            "remove",
            "highlight",
            "bookmarks_only",
            "auto_scroll",
        ] {
            let rect = h.get_by_label(&tr!(key)).rect();
            assert!(
                rect.max.x <= 650.0,
                "{key} must remain inside viewport: {rect:?}"
            );
        }
        let device_rect = h.get_by_value(&tr!("device_any")).rect();
        assert!(
            device_rect.max.x <= 650.0,
            "device selector clipped: {device_rect:?}"
        );
        assert!(h.get_by_label("↻").rect().max.x <= 650.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Writes native screenshots; run under xvfb-run with --test-threads=1"]
    fn capture_ui_screenshots() {
        use winit::platform::x11::EventLoopBuilderExtX11 as _;
        struct ScreenshotApp {
            app: App,
            stage: usize,
            frames: usize,
            saved: Arc<std::sync::atomic::AtomicBool>,
        }
        impl eframe::App for ScreenshotApp {
            fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
                let ctx = ui.ctx().clone();
                let names = ["wide-dark.png", "wide-light.png", "narrow-dark.png"];
                if self.saved.swap(false, Ordering::Acquire) {
                    self.stage += 1;
                    self.frames = 0;
                }
                if self.stage == names.len() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                if self.frames == 0 {
                    let theme = if self.stage == 1 {
                        Theme::Light
                    } else {
                        Theme::Dark
                    };
                    apply_theme(&ctx, theme);
                    tune_table_visuals(&ctx);
                    let size = if self.stage == 2 {
                        egui::vec2(650.0, 720.0)
                    } else {
                        egui::vec2(1536.0, 900.0)
                    };
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                }
                self.app.ui(ui, frame);
                self.frames += 1;
                if self.frames == 30 {
                    let path = std::path::Path::new("docs/screenshots").join(names[self.stage]);
                    let saved = self.saved.clone();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::ScreenshotCallback::new(move |image| {
                            let pixels: Vec<u8> = image
                                .pixels()
                                .iter()
                                .flat_map(|pixel| pixel.to_array())
                                .collect();
                            image::save_buffer(
                                path,
                                &pixels,
                                image.resolution()[0] as u32,
                                image.resolution()[1] as u32,
                                image::ColorType::Rgba8,
                            )
                            .unwrap();
                            saved.store(true, Ordering::Release);
                        }),
                    ));
                }
                assert!(
                    self.frames < 300,
                    "native screenshot callback did not finish"
                );
                ctx.request_repaint();
            }
        }
        std::fs::create_dir_all("docs/screenshots").unwrap();
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([1536.0, 900.0]),
            event_loop_builder: Some(Box::new(|builder| {
                builder.with_any_thread(true);
            })),
            ..Default::default()
        };
        eframe::run_native(
            "LogFilter UI screenshots",
            options,
            Box::new(|cc| {
                let mut app = App::new_for_test(&cc.egui_ctx);
                inject(&mut app, 40);
                app.auto_scroll = false;
                app.selected_rows = HashSet::from([3]);
                app.ui.highlight = "msg 3".into();
                app.ui.highlight_on = true;
                app.devices = vec!["Pixel 8".into()];
                app.selected_device = "Pixel 8".into();
                app.toggle_bookmark(3);
                app.toggle_bookmark(12);
                Ok(Box::new(ScreenshotApp {
                    app,
                    stage: 0,
                    frames: 0,
                    saved: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                }))
            }),
        )
        .unwrap();
    }

    fn harness<'a>() -> Harness<'a, App> {
        Harness::builder()
            .with_size(egui::vec2(1350.0, 720.0))
            // egui_kittest 0.38 checks accessible names by default. These tests
            // exercise behavior, and several existing controls have no label.
            .with_accessibility_check(false)
            .build_eframe(|cc| App::new_for_test(&cc.egui_ctx))
    }

    #[test]
    fn platform_column_titles_use_configured_field_names() {
        let mut app = App::new_for_test(&egui::Context::default());
        for selected in ["android", "harmonyos"] {
            app.cfg.view.platform = selected.into();
            for key in [
                "date", "time", "level", "pid", "tid", "uid", "tag", "message", "host",
            ] {
                assert_eq!(app.column_title(key), key);
            }
            assert_eq!(app.column_title("bookmark"), tr!("col_mark"));
        }
    }
    #[test]
    fn platform_columns_render_in_configured_order_and_copy_named_fields() {
        let mut h = harness();
        h.step();
        let app = h.state_mut();
        app.cfg.platforms.insert(
            "server".into(),
            crate::platform::PlatformConfig {
                name: "Test server".into(),
                transport: "adb".into(),
                commands: vec![crate::platform::CommandConfig {
                    cmd: "logcat".into(),
                    enabled: true,
                    columns: vec![
                        "message".into(),
                        "host".into(),
                        "level".into(),
                        "missing".into(),
                    ],
                    patterns: vec![r"^(?P<host>\S+) (?P<level>\w+) (?P<message>.*)$".into()],
                }],
            },
        );
        app.select_platform("server".into()).unwrap();
        app.set_column_visible("bookmark", false);
        let entry = app
            .model
            .parser()
            .parse("server-a ERROR broken".into(), LogFormat::Unknown)
            .0;
        app.model.append_preview(
            app.model.source_epoch().load(Ordering::Acquire),
            vec![entry],
            1024 * 1024,
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while h.state().model.read_recover().filtered.len() != 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        h.step();
        assert!(h.query_by_label("server-a").is_some());
        let app = h.state_mut();
        assert_eq!(
            app.column_keys(),
            ["bookmark", "message", "host", "level", "missing"]
        );
        assert_eq!(
            app.visible_row_text(&app.model.read_recover().entries[0]),
            "broken\tserver-a\tERROR\t"
        );
        app.set_column_visible("host", false);
        assert_eq!(
            app.visible_row_text(&app.model.read_recover().entries[0]),
            "broken\tERROR\t"
        );
        app.cfg.platforms.get_mut("server").unwrap().commands[0].patterns = vec!["(".into()];
        assert!(app.select_platform("server".into()).is_err());
        assert_eq!(
            app.model.read_recover().entries[0].field("host"),
            "server-a"
        );
    }
    fn inject(app: &mut App, n: usize) {
        use crate::model::LevelMask;
        let mut m = app.model.write_recover();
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
            h.state().model.read_recover().bookmarks.contains(&7),
            "Ctrl+F2 should bookmark entry at selected row"
        );

        // Press again → un-bookmark
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F2);
        h.run();
        assert!(!h.state().model.read_recover().bookmarks.contains(&7));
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

        assert!(!h.state().model.read_recover().entries.is_empty());

        // Click the "Clear" button in the toolbar
        let label = tr!("clear");
        h.get_by_label(label.as_str()).click();
        h.run();

        assert!(
            h.state().model.read_recover().entries.is_empty(),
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
        h.state_mut().set_column_visible("message", false);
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
        assert!(h.state().capture.test_state().session.is_none());
        let before = h.state().model.source_epoch().load(Ordering::Acquire);
        h.state_mut().clear();
        let after = h.state().model.source_epoch().load(Ordering::Acquire);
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
            h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
            h.state_mut().selected_cmd = "-c 'exec sleep 30'".into();
        }

        // A live session requests periodic repaints to poll process completion.
        // Harness::run waits for repainting to settle, which cannot happen here.
        let label = format!("▶ {}", tr!("run"));
        h.get_by_label(&label).click();
        for _ in 0..6 {
            h.step();
        }

        #[cfg(unix)]
        assert!(
            h.state().capture.test_state().session.is_some(),
            "test process must stay alive"
        );

        assert!(
            !h.state().status.is_empty(),
            "clicking Run should update status (success or error)"
        );

        #[cfg(unix)]
        {
            let pause_label = format!("Ⅱ {}", tr!("pause"));
            h.get_by_label(&pause_label).click();
            h.step();
            h.step();
            assert!(h.state().capture.status().paused);

            let resume_label = format!("▶ {}", tr!("resume"));
            h.get_by_label(&resume_label).click();
            h.step();
            h.step();
            assert!(!h.state().capture.status().paused);

            let stop_label = format!("■ {}", tr!("stop"));
            h.get_by_label(&stop_label).click();
            h.step();
            h.step();
            assert!(h.state().capture.test_state().session.is_none());
        }

        #[cfg(not(unix))]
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
        h.state().model.set_filter(h.state().ui.to_filter_spec());

        // An override that cannot be spawned, so the failure is deterministic
        // and needs no device.
        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin =
            "/nonexistent/path/to/adb".into();
        h.state_mut().transport = "adb".into();
        h.state_mut().selected_cmd = "logcat".into();
        let epoch_before = h.state().model.source_epoch().load(Ordering::Acquire);

        h.state_mut().run_session();

        let app = h.state();
        assert!(
            app.capture.test_state().session.is_none(),
            "no session should be installed"
        );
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
            app.model.source_epoch().load(Ordering::Acquire),
            epoch_before,
            "nothing was replaced, so the epoch must not advance"
        );
        assert!(
            app.capture.test_state().recording.is_none(),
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
        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin =
            "/nonexistent/path/to/adb".into();
        h.state_mut().transport = "adb".into();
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
            h.state().capture.test_state().last_recording.is_none(),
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
        h.state_mut().capture.test_state_mut().last_recording = Some(old.clone());
        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
        h.state_mut().selected_cmd = "-c 'printf captured; exec sleep 30'".into();
        let epoch = h.state().model.source_epoch().load(Ordering::Acquire);
        let mut failed = None;
        h.state_mut().run_session_with_preview(|state, _, _| {
            failed = Some(state);
            Err(std::io::Error::other(
                "injected preview initialization failure",
            ))
        });
        let app = h.state();
        let failed = failed.unwrap();
        assert!(app.capture.test_state().session.is_none());
        assert!(app.capture.test_state().recording.is_none());
        assert_eq!(app.model.source_epoch().load(Ordering::Acquire), epoch);
        assert_eq!(app.model.read_recover().entries.len(), 20);
        assert_eq!(app.model.read_recover().file_path.as_ref(), Some(&viewed));
        assert!(Arc::ptr_eq(
            app.capture.test_state().last_recording.as_ref().unwrap(),
            &old
        ));
        assert!(app
            .capture
            .test_state()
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
        app.ui.encoding = EncodingChoice::Local;
        app.cached_col_widths.insert("message".into(), 155.0);
        app.cached_col_widths.insert("custom_field".into(), 222.0);
        app.last_window_size = Some(egui::vec2(1500.0, 850.0));
        app.transport = "hdc".into();
        app.selected_cmd = "hilog -v time".into();
        app.set_column_visible("uid", true);
        app.set_column_visible("date", false);
        app.selected_device = "new-device".into();
        app.sync_config_from_view();
        let text = config::to_toml(&app.cfg).unwrap();
        let saved: Config = toml::from_str(&text).unwrap();
        assert_eq!(saved.filters.find, "new find");
        assert_eq!(saved.filters.remove, "new remove");
        assert_eq!(saved.filters.highlight, "new highlight");
        assert!(saved.filters.find_on);
        assert!(!saved.filters.remove_on);
        assert!(saved.filters.highlight_on);
        assert_eq!(saved.view.encoding, EncodingChoice::Local);
        let hidden = &saved.view.hidden_columns[&saved.view.platform][&saved.device.selected_cmd];
        assert!(!hidden.contains("uid"));
        assert!(hidden.contains("date"));
        assert_eq!(saved.view.columns.get("message"), Some(&155.0));
        assert_eq!(saved.view.columns.get("custom_field"), Some(&222.0));
        assert!(!saved.view.columns.contains_key("line"));
        assert!(!saved.view.columns.contains_key("bookmark"));
        assert!(!saved.view.columns.contains_key("uid"));
        assert_eq!((saved.window.width, saved.window.height), (1500.0, 850.0));
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert!(value["device"].get("transport").is_none());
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
            .capture
            .test_state_mut()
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
        let snapshot = h.state().model.export_snapshot().unwrap().unwrap();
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
            .start_view_export(snapshot, destination.clone());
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

        let spec = app.model.filter();
        assert_eq!(spec.find, vec!["hello"]);
        assert_eq!(spec.remove, vec!["spam"]);
        assert!(spec.bookmarks_only);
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

        let m = h.state().model.read_recover();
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
            .memory_mut(|m| m.request_focus(egui::Id::unique("filter_highlight_edit")));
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

        assert!(!h.state().model.read_recover().entries.is_empty());
        assert!(!h.state().selected_rows.is_empty());

        // The view is replaced when the session actually starts, and not before:
        // a failed start now keeps the loaded log (see
        // `a_failed_session_start_keeps_the_loaded_log`). Point the transport at
        // a stand-in that is certain to spawn, so the clearing path is exercised
        // without depending on adb being installed — this assertion used to pass
        // on a developer machine with adb on PATH and fail on CI without it.
        #[cfg(unix)]
        {
            h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
            h.state_mut().transport = "adb".into();
            h.state_mut().selected_cmd = "-c 'exec sleep 30'".into();
        }

        h.state_mut().run_session();

        let started = h.state().capture.test_state().session.is_some();
        let cleared = h.state().model.read_recover().entries.is_empty();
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
    }

    #[test]
    fn stop_session_when_no_session_is_noop() {
        let mut h = harness();
        h.run();
        assert!(h.state().capture.test_state().session.is_none());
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
            let (session_tx, _session_rx) = transport::log_channel();
            app.capture.test_state_mut().session = Some(
                transport::Session::start(
                    crate::app::tests::shell_test_transport(),
                    Some("/bin/sh"),
                    None,
                    &cmd,
                    session_tx,
                    app.model.source_epoch().load(Ordering::Acquire),
                )
                .unwrap(),
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !h
                .state()
                .capture
                .test_state()
                .session
                .as_ref()
                .unwrap()
                .stdout_ended()
            {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            // This frame used to block in child.wait(), before handling input.
            h.step();
            assert!(
                h.state().capture.test_state().session.is_some(),
                "live child must remain stoppable"
            );
            h.get_by_label(format!("■ {}", tr!("stop")).as_str())
                .click();
            h.step();
            assert!(h.state().capture.test_state().session.is_none());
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
        assert!(h.state().capture.test_state().session.is_none());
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
        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
        h.state_mut().selected_cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
        h.state_mut().run_session();
        let state = h
            .state()
            .capture
            .test_state()
            .recording
            .as_ref()
            .unwrap()
            .clone();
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
        while !state.finished.load(Ordering::Acquire)
            || h.state().capture.test_state().session.is_some()
        {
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
        assert_ne!(
            h.state()
                .capture
                .test_state()
                .recording
                .as_ref()
                .unwrap()
                .path,
            old_path
        );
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
        assert!(h.state().capture.test_state().session.is_none());
        assert!(h.state().capture.test_state().recording.is_none());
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
        h.state_mut().capture.test_state_mut().recording = Some(state.clone());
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

    #[cfg(unix)]
    #[test]
    fn window_close_finalizes_an_active_session_after_recording_finishes() {
        let mut h = harness();
        h.step();
        h.state_mut().cfg.transports.get_mut("adb").unwrap().bin = "/bin/sh".into();
        h.state_mut().transport = "adb".into();
        h.state_mut().selected_cmd = "-c 'exec 1>&-; exec sleep 30'".into();
        h.state_mut().run_session();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !h
            .state()
            .capture
            .test_state()
            .recording
            .as_ref()
            .is_some_and(|recording| recording.finished.load(Ordering::Acquire))
            || !h
                .state()
                .capture
                .test_state()
                .session
                .as_ref()
                .is_some_and(|session| session.stdout_ended())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "capture did not finish recording while the child stayed alive"
            );
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert!(h.state().capture.status().running);

        h.input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        h.step();

        let assert_close_gate = |app: &App| {
            let close = app.capture.close_state();
            if app.close_ready {
                assert!(close.finished, "native exit must wait for finalization");
                assert!(
                    close.error.is_none(),
                    "failed finalization must block native exit"
                );
            } else {
                assert!(
                    close.finished || !app.capture.test_state().finalizing_sessions.is_empty(),
                    "unfinished capture must remain tracked for finalization"
                );
            }
        };
        assert_close_gate(h.state());
        // A fast background reaper can finish before the next UI poll. Test both
        // scheduling points instead of requiring a transient pending state.
        std::thread::sleep(Duration::from_millis(100));
        h.step();
        assert_close_gate(h.state());
        assert!(h.state().closing, "native close must be intercepted");
        assert!(h.state().capture.test_state().session.is_none());
        assert_close_gate(h.state());

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !h.state().close_ready {
            assert!(
                std::time::Instant::now() < deadline,
                "active session was not finalized after native close"
            );
            assert_close_gate(h.state());
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert!(h.state().capture.close_state().finished);
        assert!(h.state().capture.close_state().error.is_none());
    }

    #[test]
    fn window_close_reports_failure_instead_of_silently_exiting() {
        let mut h = harness();
        h.step();
        let writer =
            recording::Writer::create(h.state().recording_directory_override.as_ref().unwrap())
                .unwrap();
        h.state_mut().capture.test_state_mut().recording = Some(writer.state.clone());
        drop(writer); // An unfinished writer is marked failed, not saved.
        assert!(h
            .state()
            .capture
            .test_state()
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
        assert!(h
            .state()
            .capture
            .test_state()
            .exit_recording_error
            .is_some());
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
        assert!(h.state().detected_encoding.is_none());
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

        let m = h.state().model.read_recover();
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
        // Use non-ASCII text covered by egui's bundled fonts so this encoding
        // test does not depend on CJK fonts being installed on the test host.
        std::fs::write(&tmp, "01-01 10:00:00.000  1  2 I T: café abc\n").unwrap();
        h.state_mut().open_file(&tmp).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        h.step();
        let enc = h.state().detected_encoding.clone();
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
        h.state().model.write_recover().estimated_bytes = u64::MAX;
        let epoch = h.state().model.source_epoch().load(Ordering::Acquire);
        for i in 0..3 {
            h.state()
                .line_tx
                .send((epoch, format!("line {i}")))
                .unwrap();
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !h.state().model.is_full() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            h.state().model.is_full(),
            "reaching the budget must stop recording"
        );
        assert!(
            h.state().line_tx.is_empty(),
            "a full log must still drain the channel, or the device's pipe backs up"
        );
        assert_eq!(
            h.state().model.read_recover().entries.len(),
            0,
            "a full log must not add rows"
        );

        // Clearing frees the budget, so recording resumes with the new epoch.
        h.state_mut().clear();
        assert!(!h.state().model.is_full());
        let epoch = h.state().model.source_epoch().load(Ordering::Acquire);
        h.state()
            .line_tx
            .send((epoch, "after clear".into()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.state().model.read_recover().entries.is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !h.state().model.read_recover().entries.is_empty(),
            "clearing must resume recording"
        );
    }

    #[test]
    fn a_full_log_is_reported_once_and_clearing_resumes_recording() {
        let mut h = harness();
        h.run();

        // The ingest thread sets this once the log reaches its memory budget.
        h.state().model.mark_full_for_test();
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
        assert!(!h.state().model.is_full(), "clearing must lift the cap");

        h.state().model.mark_full_for_test();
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
        while h.state().model.read_recover().entries.len() != 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }
        assert_eq!(h.state().model.read_recover().entries.len(), 2);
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
        while h.state().model.read_recover().entries.len() != 4
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }

        let m = h.state().model.read_recover();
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
        while h.state().model.read_recover().entries.len() != 3
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }
        assert_eq!(
            h.state().model.read_recover().entries.len(),
            3,
            "initial load should ingest 3 lines"
        );

        // Rotate: replace with a shorter file (fewer bytes than already read).
        std::fs::write(&tmp, "01-01 10:10:00.000  100  200 W Tag9: rotated\n").unwrap();

        // Poll until the rotation is picked up: tail poll → typed reload event →
        // reload → ingest the new, shorter file.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            {
                let m = h.state().model.read_recover();
                if m.entries.len() == 1 && m.entries[0].tag() == "Tag9" {
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rotation was not reflected in time; entries = {}",
                h.state().model.read_recover().entries.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.step();
        }

        let m = h.state().model.read_recover();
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
        let m = h.state().model.read_recover();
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
        assert!(h.state().model.read_recover().bookmarks.contains(&5));

        // Toggle again to remove
        h.state_mut().toggle_bookmark(5);
        assert!(!h.state().model.read_recover().bookmarks.contains(&5));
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
            let mut m = h.state().model.write_recover();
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
            let mut m = h.state().model.write_recover();
            m.filtered.clear(); // nothing visible
        }
        h.run();

        h.state_mut().goto_line(5); // exists but nothing is visible
        assert_eq!(h.state().pending_scroll, None);
        assert!(!h.state().status.is_empty());
    }

    #[test]
    fn indicator_buckets_match_naive_scan_across_dense_and_sparse_cases() {
        let naive = |entries: &[u32], filtered: &[u32], buckets: usize| -> Vec<usize> {
            let mut out = Vec::new();
            let total = filtered.len();
            if total == 0 || buckets == 0 {
                return out;
            }
            for &ei in entries {
                if let Ok(fi) = filtered.binary_search(&ei) {
                    let b = bucket_for_filtered_index(fi, total, buckets);
                    if !out.contains(&b) {
                        out.push(b);
                    }
                }
            }
            out.sort_unstable();
            out
        };

        // Dense error flood with strided filtered view (exercises bucketed path).
        let filtered: Vec<u32> = (0..5_000u32).map(|i| i * 2).collect();
        let dense_errors: Vec<u32> = (0..10_000u32).filter(|i| i % 3 == 0).collect();
        for buckets in [1, 7, 64, 500, 1024] {
            assert_eq!(
                compute_sorted_buckets(&dense_errors, &filtered, buckets),
                naive(&dense_errors, &filtered, buckets),
                "bucket mismatch for buckets={buckets}"
            );
        }

        // Sparse errors & small filtered views (exercises fast paths).
        let sparse_errors = vec![0, 4, 200, 9998];
        for buckets in [1, 10, 500] {
            assert_eq!(
                compute_sorted_buckets(&sparse_errors, &filtered, buckets),
                naive(&sparse_errors, &filtered, buckets)
            );
            let bm: std::collections::HashSet<u32> = sparse_errors.iter().copied().collect();
            assert_eq!(
                compute_bookmark_buckets(&bm, &filtered, buckets),
                naive(&sparse_errors, &filtered, buckets)
            );
        }
        let tiny_filtered = vec![0, 2, 4, 6];
        assert_eq!(
            compute_sorted_buckets(&dense_errors, &tiny_filtered, 100),
            naive(&dense_errors, &tiny_filtered, 100)
        );
    }

    #[test]
    fn level_picker_clear_hides_rows_and_reset_restores_all() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 12);
        h.run();
        assert_eq!(h.state().model.read_recover().filtered.len(), 12);

        // Clear produces Some(empty) and keeps every row hidden until the user
        // picks levels or clicks Reset.
        h.state_mut().ui.allowed_levels =
            level_mask_from_selection(&std::collections::HashSet::new());
        assert_eq!(h.state().ui.allowed_levels, Some(LevelMask::empty()));
        h.state_mut().notify_filter();
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.run();
        assert!(h.state().model.read_recover().filtered.is_empty());

        // Reset sets None and restores all rows.
        h.state_mut().ui.allowed_levels = None;
        h.state_mut().notify_filter();
        std::thread::sleep(std::time::Duration::from_millis(50));
        h.run();
        assert_eq!(h.state().model.read_recover().filtered.len(), 12);
    }

    #[test]
    fn last_remainder_column_width_does_not_ratchet_when_window_widens() {
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1800.0, 720.0))
            .with_accessibility_check(false)
            .build_eframe(|cc| {
                let mut app = App::new_for_test(&cc.egui_ctx);
                app.config_save_allowed = false;
                app
            });
        h.run();
        inject(h.state_mut(), 10);
        h.run();
        assert!(
            !h.state().cached_col_widths.contains_key("message"),
            "remainder column expansion must not be saved back as an at_least override: {:?}",
            h.state().cached_col_widths
        );
    }

    #[test]
    fn config_recovery_surfaces_backup_notice_in_status() {
        let ctx = egui::Context::default();
        let mut loaded = crate::config::ConfigLoad::new(Config::default());
        let cfg_path = std::path::PathBuf::from("/tmp/logfilter-test/config.toml");
        let backup_path = std::path::PathBuf::from("/tmp/logfilter-test/config.toml.bak");
        loaded.recovered = Some(crate::config::RecoveredConfig {
            path: cfg_path.clone(),
            backup: Some(backup_path.clone()),
            error: "syntax error".into(),
        });
        let app = App::from_ctx(&ctx, loaded, None);
        assert!(
            app.status.contains("config.toml.bak"),
            "status bar should show backup path: {}",
            app.status
        );

        let mut loaded_no_backup = crate::config::ConfigLoad::new(Config::default());
        loaded_no_backup.recovered = Some(crate::config::RecoveredConfig {
            path: cfg_path,
            backup: None,
            error: "syntax error".into(),
        });
        let app_no_backup = App::from_ctx(&ctx, loaded_no_backup, None);
        assert!(
            app_no_backup.status.contains("config.toml"),
            "status bar should still report recovery when backup failed: {}",
            app_no_backup.status
        );
    }

    #[test]
    fn apply_parser_selection_reports_deleted_file_in_status_not_platform_error() {
        let mut h = harness();
        h.run();
        let path = std::env::temp_dir().join(format!(
            "lf_parser_reopen_missing_{}.log",
            std::process::id()
        ));
        std::fs::write(
            &path,
            b"01-01 00:00:00.000 1 1 I Tag: hello
",
        )
        .unwrap();
        h.state_mut().open_file(&path).unwrap();
        for _ in 0..50 {
            if h.state().model.read_recover().entries.len() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            h.run();
        }
        std::fs::remove_file(&path).unwrap();

        let result = h
            .state_mut()
            .apply_parser_selection("harmonyos".into(), None);
        assert!(result.is_ok());
        assert!(
            h.state().platform_error.is_none(),
            "missing local file must not become a red platform_error: {:?}",
            h.state().platform_error
        );
        assert!(
            !h.state().status.is_empty(),
            "missing local file reopen failure should be shown in status bar"
        );
    }

    #[test]
    fn toggle_selected_bookmark_updates_all_selected_rows_in_one_batch() {
        let mut h = harness();
        h.run();
        inject(h.state_mut(), 10);
        h.run();

        h.state_mut().selected_rows.extend([1, 3, 5]);
        h.state_mut().toggle_selected_bookmark();
        {
            let m = h.state().model.read_recover();
            assert!(m.bookmarks.contains(&1));
            assert!(m.bookmarks.contains(&3));
            assert!(m.bookmarks.contains(&5));
        }

        h.state_mut().toggle_selected_bookmark();
        {
            let m = h.state().model.read_recover();
            assert!(m.bookmarks.is_empty());
        }
    }
}
