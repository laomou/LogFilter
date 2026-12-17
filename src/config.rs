use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub window: WindowConfig,
    pub view: ViewConfig,
    pub filters: FiltersConfig,
    pub colors: ColorsConfig,
    pub device: DeviceConfig,
    pub recent: RecentConfig,
    pub recording: RecordingConfig,
    #[serde(default, rename = "platform")]
    pub platforms: std::collections::BTreeMap<String, crate::platform::PlatformConfig>,
    #[serde(default, rename = "transport")]
    pub transports: std::collections::BTreeMap<String, crate::transport::TransportConfig>,
}

/// The bundled TOML is the single runtime source for platform and transport
/// defaults. Keeping one parsed value also gives legacy parsing helpers the
/// exact same rules as the configurable parser.
pub(crate) fn bundled_config() -> &'static Config {
    static BUNDLED: OnceLock<Config> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        let cfg: Config = toml::from_str(include_str!("../config.default.toml"))
            .expect("bundled configuration must parse");
        if let Err(error) = validate(&cfg) {
            panic!("bundled configuration must be valid: {error}");
        }
        cfg
    })
}

pub(crate) fn default_platforms() -> BTreeMap<String, crate::platform::PlatformConfig> {
    bundled_config().platforms.clone()
}

pub(crate) fn default_transports() -> BTreeMap<String, crate::transport::TransportConfig> {
    bundled_config().transports.clone()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// Zero selects an automatic preview-cache budget. Raw recordings are on disk.
    pub cache_mib: u64,
    pub min_free_mib: u64,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            cache_mib: 0,
            min_free_mib: 1024,
        }
    }
}

/// Where raw captures are written.
///
/// A per-user data directory, not the process working directory: launched from a
/// desktop shortcut or start-menu entry the CWD is the install directory (often
/// not writable), which made recording fail outright, and launching from
/// different shells scattered the recordings across directories.
pub fn recordings_dir() -> Option<PathBuf> {
    Some(
        ProjectDirs::from("", "", "logfilter")?
            .data_local_dir()
            .join("logs"),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    pub width: f32,
    pub height: f32,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: 1100.0,
            height: 732.0,
        }
    }
}

/// Hidden field names keyed by log platform and command. An absent command
/// entry uses the defaults; a present empty set means every field is visible.
pub type HiddenColumns = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

pub(crate) const DEFAULT_HIDDEN_COLUMNS: [&str; 2] = ["uid", "bookmark"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewConfig {
    /// Selected log platform. Loading a config always resolves this to a
    /// concrete platform with a concrete command.
    pub platform: String,
    pub font_size: f32,
    pub columns: [f32; 10],
    /// Legacy per-column visibility, same order as `columns`:
    /// line, date, time, level, pid, thread, uid, tag, bookmark, message.
    /// Read only for migration into `hidden_columns`; new saves omit it.
    #[serde(default, skip_serializing)]
    pub columns_visible: Option<[bool; 10]>,
    /// Authoritative per-platform/command hidden field names.
    pub hidden_columns: HiddenColumns,
    pub encoding: String,
    /// File stem of the user font to use as the *primary* face for both the
    /// Proportional and Monospace families (e.g. "SarasaMonoSC-Regular"). Empty
    /// = no primary; all loaded fonts are appended as fallbacks in filename
    /// order and egui's built-in fonts stay primary.
    pub font: String,
    /// UI language: "auto" (detect from system locale), "en", or "zh".
    pub lang: String,
    /// Color theme: "light" or "dark".
    pub theme: String,
}

impl Default for ViewConfig {
    fn default() -> Self {
        Self {
            platform: String::new(),
            font_size: 13.0,
            columns: [50.0, 50.0, 100.0, 20.0, 50.0, 50.0, 50.0, 100.0, 0.0, 600.0],
            columns_visible: None,
            hidden_columns: BTreeMap::new(),
            encoding: "utf-8".into(),
            font: String::new(),
            lang: "auto".into(),
            theme: "light".into(),
        }
    }
}

impl ViewConfig {
    /// Return visibility state with the legacy boolean array migrated into the
    /// current platform/command when no newer scoped entry exists yet.
    pub(crate) fn migrated_hidden_columns(&self, platform: &str, command: &str) -> HiddenColumns {
        let mut hidden = self.hidden_columns.clone();
        if let Some(visible) = self.columns_visible {
            hidden
                .entry(platform.to_owned())
                .or_default()
                .entry(command.to_owned())
                .or_insert_with(|| {
                    [
                        "line", "date", "time", "level", "pid", "tid", "uid", "tag", "bookmark",
                        "message",
                    ]
                    .into_iter()
                    .zip(visible)
                    .filter(|&(_, visible)| !visible)
                    .map(|(key, _)| key.to_owned())
                    .collect()
                });
        }
        hidden
    }

    pub(crate) fn migrate_legacy_columns(&mut self, platform: &str, command: &str) {
        if self.columns_visible.is_some() {
            self.hidden_columns = self.migrated_hidden_columns(platform, command);
            self.columns_visible = None;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FiltersConfig {
    pub find: String,
    pub remove: String,
    pub highlight: String,
    /// Enabled state of each filter. `None` = field absent in an older config →
    /// fall back to "on when the text is non-empty" (the historical behavior).
    pub find_on: Option<bool>,
    pub remove_on: Option<bool>,
    pub highlight_on: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorsConfig {
    pub level_v: String,
    pub level_d: String,
    pub level_i: String,
    pub level_w: String,
    pub level_e: String,
    pub level_f: String,
    pub highlights: Vec<String>,
}

impl Default for ColorsConfig {
    fn default() -> Self {
        Self::light_defaults()
    }
}

impl ColorsConfig {
    pub fn light_defaults() -> Self {
        Self {
            level_v: "0x000000".into(),
            level_d: "0x0000AA".into(),
            level_i: "0x009A00".into(),
            level_w: "0xFF9A00".into(),
            level_e: "0xFF0000".into(),
            level_f: "0xFF0000".into(),
            highlights: vec!["0xFFFF00".into()],
        }
    }

    pub fn migrate(&mut self, old: &Self, new: &Self) {
        for (cur, o, n) in [
            (&mut self.level_v, &old.level_v, &new.level_v),
            (&mut self.level_d, &old.level_d, &new.level_d),
            (&mut self.level_i, &old.level_i, &new.level_i),
            (&mut self.level_w, &old.level_w, &new.level_w),
            (&mut self.level_e, &old.level_e, &new.level_e),
            (&mut self.level_f, &old.level_f, &new.level_f),
        ] {
            if *cur == *o {
                *cur = n.clone();
            }
        }
        if self.highlights == old.highlights {
            self.highlights = new.highlights.clone();
        }
    }

    pub fn dark_defaults() -> Self {
        Self {
            level_v: "0x888888".into(),
            level_d: "0x5599FF".into(),
            level_i: "0x48B048".into(),
            level_w: "0xFFBB33".into(),
            level_e: "0xFF5555".into(),
            level_f: "0xFF55FF".into(),
            highlights: vec!["0x665500".into()],
        }
    }
}

use crate::transport::{self, Transport};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceConfig {
    /// Legacy command lists accepted from older configs. New configs keep
    /// commands with their platform; these are never serialized.
    #[serde(default, skip_serializing)]
    pub adb_commands: Vec<String>,
    #[serde(default, skip_serializing)]
    pub hdc_commands: Vec<String>,
    /// Legacy binary overrides migrated into [transport.NAME].bin.
    #[serde(default, skip_serializing)]
    pub adb_path: Option<String>,
    #[serde(default, skip_serializing)]
    pub hdc_path: Option<String>,
    /// Selected transport key, derived from the selected platform at load time.
    pub transport: String,
    /// Last-used command and device, restored on the next launch. Empty command
    /// falls back to the first command of the selected platform.
    pub selected_cmd: String,
    pub selected_device: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            adb_commands: transport::default_commands(Transport::Adb),
            hdc_commands: transport::default_commands(Transport::Hdc),
            adb_path: None,
            hdc_path: None,
            transport: "adb".into(),
            selected_cmd: String::new(),
            selected_device: String::new(),
        }
    }
}

impl Config {
    pub fn transport(&self, key: &str) -> Option<&crate::transport::TransportConfig> {
        self.transports.get(key)
    }

    /// Commands shown for a platform, in configuration order and without
    /// duplicates. There is no cross-platform fallback: the toolbar always
    /// selects one concrete platform and one of its commands.
    pub fn commands_for(&self, platform: &str) -> Vec<String> {
        let mut commands = Vec::new();
        if let Some(platform) = self.platforms.get(platform) {
            for command in platform.commands.iter().filter(|command| command.enabled) {
                if !commands.contains(&command.cmd) {
                    commands.push(command.cmd.clone());
                }
            }
        }
        commands
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentConfig {
    pub files: Vec<PathBuf>,
}

/// Root config directory. Linux: `~/.config/logfilter/`, Windows:
/// `%APPDATA%/logfilter/config/`, macOS: `~/Library/Application Support/logfilter/`.
pub fn config_dir() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("", "", "logfilter")?;
    Some(dirs.config_dir().to_path_buf())
}

pub fn config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("config.toml"))
}

/// User-supplied font drop-in directory. Any `.ttf` / `.otf` / `.ttc` file here
/// is loaded at startup and registered as a selectable face.
pub fn fonts_dir() -> Option<PathBuf> {
    Some(config_dir()?.join("fonts"))
}
pub fn ensure_transports(cfg: &mut Config) {
    // Migrate legacy path fields into *defaults*, then let an explicitly
    // configured [transport.NAME] win. Applying them to cfg.transports after
    // inserting defaults (the old order) overwrote a user's new bin setting.
    let mut defaults = default_transports();
    if let Some(path) = cfg.device.adb_path.take() {
        defaults.get_mut("adb").expect("bundled adb transport").bin = path;
    }
    if let Some(path) = cfg.device.hdc_path.take() {
        defaults.get_mut("hdc").expect("bundled hdc transport").bin = path;
    }
    for (name, transport) in defaults {
        cfg.transports.entry(name).or_insert(transport);
    }
}

pub fn ensure_platforms(cfg: &mut Config) {
    for (name, mut defaults) in default_platforms() {
        match cfg.platforms.entry(name) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(defaults);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let platform = entry.get_mut();
                if platform.name.is_empty() {
                    platform.name = defaults.name.clone();
                }
                if platform.transport.is_empty() {
                    platform.transport = defaults.transport.clone();
                }
                for command in defaults.commands.drain(..) {
                    if let Some(existing) = platform
                        .commands
                        .iter_mut()
                        .find(|existing| existing.cmd == command.cmd)
                    {
                        if existing.columns.is_empty() {
                            existing.columns = command.columns;
                        }
                        if existing.patterns.is_empty() {
                            existing.patterns = command.patterns;
                        }
                    } else {
                        platform.commands.push(command);
                    }
                }
            }
        }
    }
    // Legacy lists may have carried kmsg first; keep the broad built-in last
    // after missing commands have been appended.
    if let Some(platform) = cfg.platforms.get_mut("android") {
        if let Some(index) = platform
            .commands
            .iter()
            .position(|command| command.cmd == "shell cat /proc/kmsg")
        {
            if index + 1 != platform.commands.len() {
                let command = platform.commands.remove(index);
                platform.commands.push(command);
            }
        }
    }
}

/// Resolve the saved platform and command to a concrete selection.
///
/// There is no automatic mode: a config with no platform, or with a platform
/// that no longer exists, falls back to Android when it is available and to the
/// first configured platform otherwise. The saved command is preserved only
/// when it still belongs to that platform.
pub fn ensure_selection(cfg: &mut Config) {
    let platform = if cfg.platforms.contains_key(&cfg.view.platform) {
        cfg.view.platform.clone()
    } else if cfg.platforms.contains_key("android") {
        "android".to_owned()
    } else {
        cfg.platforms.keys().next().cloned().unwrap_or_default()
    };
    cfg.view.platform = platform.clone();
    let Some(selected) = cfg.platforms.get(&platform) else {
        return;
    };
    cfg.device.transport = selected.transport.clone();
    let commands = cfg.commands_for(&platform);
    if !commands.contains(&cfg.device.selected_cmd) {
        cfg.device.selected_cmd = commands.first().cloned().unwrap_or_default();
    }
}

fn parse_config(text: &str) -> Result<Config, toml::de::Error> {
    toml::from_str(text)
}

/// Configuration plus the save policy established while loading it.
///
/// An unreadable file is not a fresh install: the app may use defaults for the
/// current run, but it must not overwrite the original until the user explicitly
/// asks for a backed-up replacement.
#[derive(Debug, Clone)]
pub struct ConfigLoad {
    pub config: Config,
    pub save_allowed: bool,
    pub unreadable: Option<UnreadableConfig>,
}

impl ConfigLoad {
    /// A clean in-memory configuration, used by tests and callers that do not
    /// load from disk.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            save_allowed: true,
            unreadable: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnreadableConfig {
    pub path: std::path::PathBuf,
    pub error: String,
}

pub fn load() -> ConfigLoad {
    let Some(path) = config_path() else {
        return normalize_load(ConfigLoad::new(Config::default()));
    };
    let (cfg, unreadable, missing) = load_raw_at(&path);
    // Fall back to INI migration only when there is no config at all. An
    // unreadable file must never be mistaken for a fresh install.
    if missing {
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(cfg) = import_from_ini(&cwd) {
                let _ = save(&cfg);
                return normalize_load_at(ConfigLoad::new(cfg), Some(&path));
            }
        }
    }
    normalize_load_at(
        ConfigLoad {
            config: cfg,
            save_allowed: unreadable.is_none(),
            unreadable,
        },
        Some(&path),
    )
}

fn normalize_load(loaded: ConfigLoad) -> ConfigLoad {
    normalize_load_at(loaded, None)
}

fn normalize_config(cfg: &mut Config) {
    ensure_transports(cfg);
    // Install the bundled command order first; legacy custom commands append to it.
    ensure_platforms(cfg);
    ensure_builtin_commands(cfg);
    ensure_selection(cfg);
    let platform = cfg.view.platform.clone();
    let command = cfg.device.selected_cmd.clone();
    cfg.view.migrate_legacy_columns(&platform, &command);
    sanitize_view(&mut cfg.view);
}

fn validate(cfg: &Config) -> Result<(), String> {
    for (platform_name, platform) in &cfg.platforms {
        if !cfg.transports.contains_key(&platform.transport) {
            return Err(format!(
                "platform.{platform_name}.transport references unknown transport {:?}",
                platform.transport
            ));
        }
        let mut seen = BTreeSet::new();
        for (command_index, command) in platform.commands.iter().enumerate() {
            if !seen.insert(&command.cmd) {
                return Err(format!(
                    "platform.{platform_name}.commands[{command_index}].cmd duplicates command {:?}",
                    command.cmd
                ));
            }
            if !command.enabled {
                continue;
            }
            for (pattern_index, pattern) in command.patterns.iter().enumerate() {
                regex::Regex::new(pattern).map_err(|error| {
                    format!(
                        "platform.{platform_name}.commands[{command_index}].patterns[{pattern_index}] invalid regex {pattern:?}: {error}"
                    )
                })?;
            }
        }
    }
    Ok(())
}

fn normalize_load_at(mut loaded: ConfigLoad, path: Option<&Path>) -> ConfigLoad {
    normalize_config(&mut loaded.config);
    if let Err(error) = validate(&loaded.config) {
        let path = path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("<memory>"));
        eprintln!(
            "logfilter: invalid config at {} ({error}); using defaults for this run",
            path.display()
        );
        loaded.config = Config::default();
        normalize_config(&mut loaded.config);
        if let Err(default_error) = validate(&loaded.config) {
            panic!("bundled default configuration must be valid: {default_error}");
        }
        loaded.save_allowed = false;
        loaded.unreadable = Some(UnreadableConfig { path, error });
    }
    loaded
}

/// What the config file on disk turned out to be.
enum ConfigFile {
    /// Parsed cleanly; nothing to report.
    Loaded(Config),
    /// Some fields were unusable. The readable sections were kept and the bad
    /// file was backed up.
    Recovered(Config),
    /// No config file yet.
    Missing,
    /// The file exists but could not be read. Keep the path and error so the
    /// UI can explain why saves are blocked and offer an explicit replacement.
    Unreadable {
        path: std::path::PathBuf,
        error: String,
    },
}

fn load_raw_at(path: &std::path::Path) -> (Config, Option<UnreadableConfig>, bool) {
    match load_config_file(path) {
        ConfigFile::Loaded(cfg) | ConfigFile::Recovered(cfg) => (cfg, None, false),
        // A file that exists but cannot be read (permissions, a sharing
        // violation, a directory in its place) must not be mistaken for a
        // fresh install: falling through to the INI migration would write a
        // config from decade-old values over the real one.
        ConfigFile::Unreadable { path, error } => (
            Config::default(),
            Some(UnreadableConfig { path, error }),
            false,
        ),
        ConfigFile::Missing => (Config::default(), None, true),
    }
}

fn load_config_file(path: &std::path::Path) -> ConfigFile {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConfigFile::Missing,
        Err(e) => {
            eprintln!(
                "logfilter: cannot read config at {} ({e}); using defaults for this run",
                path.display()
            );
            return ConfigFile::Unreadable {
                path: path.to_path_buf(),
                error: e.to_string(),
            };
        }
    };
    match parse_config(&text) {
        Ok(cfg) => ConfigFile::Loaded(cfg),
        Err(e) => {
            let cfg = recover_config(&text);
            let backup = backup_path(path);
            let kept = move_to_backup(path, &backup);
            // Write the recovered settings back immediately. The rename above
            // moved the only config away, and the caller only saves when the
            // serialized config *differs* from what it loaded — so without this
            // a user who changes nothing is left with no config on disk, and
            // the next launch sees `Missing` and runs the legacy INI import over
            // the recovered settings. That is exactly what the `Unreadable`
            // branch below exists to prevent.
            let restored = write_config(path, &cfg);
            eprintln!(
                "logfilter: failed to parse config at {} ({e}); kept the readable sections{}{}",
                path.display(),
                match &kept {
                    Ok(()) => format!(" and saved the original to {}", backup.display()),
                    Err(rename_error) => format!(" (could not back it up: {rename_error})"),
                },
                match &restored {
                    Ok(()) => String::new(),
                    Err(write_error) => {
                        format!(" (could not write the recovered config: {write_error})")
                    }
                }
            );
            ConfigFile::Recovered(cfg)
        }
    }
}

/// A timestamped backup path, so a second failure cannot destroy the only copy of
/// the user's original settings.
///
/// The name is *reserved*, not merely tested. `exists()` followed by a `rename`
/// by the caller is a race: two instances failing inside the same second both
/// see the same name free, and the second rename then overwrites the first
/// backup — precisely the loss this function exists to prevent. Creating the
/// file with `create_new` makes the winner unambiguous, and the caller's rename
/// replaces the empty placeholder. When that rename fails, the caller removes
/// the placeholder again (see `move_to_backup`), so a failed backup cannot
/// leave behind an empty file that looks like a backup.
///
/// The process id is in the name as well, so concurrent instances do not even
/// contend in the common case.
///
/// Old backups are deliberately never deleted. One accumulates per failed load,
/// which is rare, and each is a copy of settings the user may not have anywhere
/// else; a few kilobytes is the cheaper side of that trade.
fn backup_path(path: &std::path::Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let pid = std::process::id();
    let mut candidate = path.with_file_name(format!("{name}.{stamp}.{pid}.bak"));
    for sequence in 1..1000 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                candidate = path.with_file_name(format!("{name}.{stamp}.{pid}.{sequence}.bak"));
            }
            // The name cannot be reserved for some other reason (read-only
            // directory, no permission). Hand it back and let the caller's
            // rename surface the real problem rather than masking it here.
            Err(_) => return candidate,
        }
    }
    candidate
}

/// Move the corrupt `original` onto its reserved `backup` name.
///
/// When the move fails, the empty placeholder `backup_path` reserved is
/// removed again: a failed rename means the original never left its place,
/// and an empty file named `*.bak` is exactly what a user would mistake for
/// a backup of their settings — the opposite of what this exists to ensure.
fn move_to_backup(original: &std::path::Path, backup: &std::path::Path) -> std::io::Result<()> {
    match std::fs::rename(original, backup) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(backup);
            Err(e)
        }
    }
}

/// Build a config from whatever part of a corrupt file still parses.
///
/// Every section is read independently and falls back to its own default, so one
/// bad field (a mistyped number, an array whose length changed between versions)
/// no longer resets the theme, fonts, filters, colors and recent files with it.
fn recover_config(text: &str) -> Config {
    let mut cfg = Config::default();
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return cfg;
    };
    let Some(table) = value.as_table() else {
        return cfg;
    };
    macro_rules! section {
        ($name:literal, $field:ident) => {
            if let Some(section) = table.get($name) {
                if let Ok(parsed) = section.clone().try_into() {
                    cfg.$field = parsed;
                }
            }
        };
    }
    section!("window", window);
    section!("view", view);
    section!("filters", filters);
    section!("colors", colors);
    section!("device", device);
    section!("recent", recent);
    section!("recording", recording);
    // Recover entries independently: one malformed connector or platform must not
    // discard every other user-defined entry in the same table.
    for (name, value) in table
        .get("platform")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
    {
        if let Ok(parsed) = value.clone().try_into() {
            cfg.platforms.insert(name.clone(), parsed);
        }
    }
    for (name, value) in table
        .get("transport")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
    {
        if let Ok(parsed) = value.clone().try_into() {
            cfg.transports.insert(name.clone(), parsed);
        }
    }
    cfg
}

/// Table font-size bounds. These are the *only* definition of a valid font
/// size: the size submenu offers exactly this range, `adjusted_table_font_size`
/// clamps keyboard changes to it, and `sanitize_view` clamps whatever is on
/// disk to it. Keeping one range means a hand-edited value can never land
/// somewhere the UI is unable to represent or change.
pub const MIN_FONT_SIZE: f32 = 13.0;
pub const MAX_FONT_SIZE: f32 = 18.0;

/// Upper bound for a saved column width. Far beyond any usable layout, but
/// finite: an absurd width otherwise propagates into the table layout.
const MAX_COLUMN_WIDTH: f32 = 5000.0;

/// Clamp view values that reach the renderer directly.
///
/// A hand-edited (or truncated, or merged-from-a-backup) config parses as valid
/// TOML while still holding a value no code path can survive: `font_size` is
/// passed straight to `FontId::monospace` and a large enough glyph trips
/// epaint's texture-atlas assertion, i.e. a panic on *every* launch with no way
/// to fix it from inside the app. The recovery path cannot help — the file
/// parses fine, so it is never backed up. Non-finite values are equally fatal
/// (NaN widths collapse the layout) and cannot be clamped, so they fall back to
/// the default. Window size already gets this treatment in `main`.
fn sanitize_view(view: &mut ViewConfig) {
    let defaults = ViewConfig::default();
    view.font_size = if view.font_size.is_finite() {
        view.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    } else {
        defaults.font_size
    };
    for (width, default) in view.columns.iter_mut().zip(defaults.columns) {
        *width = if width.is_finite() {
            width.clamp(0.0, MAX_COLUMN_WIDTH)
        } else {
            default
        };
    }
}

/// Migrate legacy per-backend command lists into platform-owned commands.
/// Missing built-ins are merged later by ensure_platforms.
fn ensure_builtin_commands(cfg: &mut Config) {
    let defaults = default_platforms();
    let android = defaults.get("android").expect("bundled android platform");
    let harmony = defaults
        .get("harmonyos")
        .expect("bundled harmonyos platform");
    let android_template = &android.commands[0];
    let harmony_template = &harmony.commands[0];
    let legacy = [
        (
            "android",
            "adb",
            android_template,
            cfg.device.adb_commands.clone(),
        ),
        (
            "harmonyos",
            "hdc",
            harmony_template,
            cfg.device.hdc_commands.clone(),
        ),
    ];
    for (name, transport, template, commands) in legacy {
        let platform = cfg.platforms.entry(name.to_owned()).or_insert_with(|| {
            crate::platform::PlatformConfig {
                name: name.to_owned(),
                transport: transport.to_owned(),
                commands: Vec::new(),
            }
        });
        // The broad kernel pattern must stay last so it cannot shadow logcat rows.
        let mut commands = commands;
        commands.sort_by_key(|old| migrate_legacy_command(old) == "shell cat /proc/kmsg");
        for old in commands {
            let cmd = migrate_legacy_command(&old);
            if !platform.commands.iter().any(|command| command.cmd == cmd) {
                let mut command = template.clone();
                command.cmd = cmd;
                platform.commands.push(command);
            }
        }
    }
    cfg.device.selected_cmd = migrate_legacy_command(&cfg.device.selected_cmd);
}

fn migrate_legacy_command(command: &str) -> String {
    if let Some(replacement) = transport::legacy_hdc_preset(command) {
        format!("shell {replacement}")
    } else if command == "hilog" || command.starts_with("hilog ") {
        format!("shell {command}")
    } else {
        command.to_owned()
    }
}

pub fn save(cfg: &Config) -> Result<()> {
    let Some(path) = config_path() else {
        return Ok(());
    };
    write_config(&path, cfg)
}

/// Replace an unreadable config only after preserving its exact bytes in a
/// sibling backup. The backup is fully written and synced before the atomic
/// config replacement begins, so a failed read/backup leaves the original in
/// place and a failed replacement still leaves the backup available.
pub fn replace_unreadable_at(path: &std::path::Path, cfg: &Config) -> Result<PathBuf> {
    use std::io::Write as _;

    let original = std::fs::read(path).with_context(|| {
        format!(
            "cannot read unreadable config at {} for backup",
            path.display()
        )
    })?;
    let backup = backup_path(path);
    let backup_result: std::io::Result<()> = (|| {
        let mut output = crate::atomic_output::AtomicOutput::create(&backup)?;
        output.write_all(&original)?;
        output.commit()?;
        Ok(())
    })();
    if let Err(error) = backup_result {
        let _ = std::fs::remove_file(&backup);
        return Err(error).with_context(|| {
            format!(
                "cannot back up unreadable config at {}; original left untouched",
                path.display()
            )
        });
    }
    write_config(path, cfg).with_context(|| {
        format!(
            "backup saved to {}, but config replacement failed",
            backup.display()
        )
    })?;
    Ok(backup)
}

/// Write the config atomically: a crash/power-loss mid-write would otherwise
/// leave a truncated (unparseable) file that wipes every setting on next launch.
/// Write and `fsync` a sibling temp file, rename it over the target, then flush
/// the directory entry — a rename whose data never reached the disk is exactly
/// the empty config the loader would treat as corrupt.
fn write_config(path: &std::path::Path, cfg: &Config) -> Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(cfg)?;
    let mut output = crate::atomic_output::AtomicOutput::create(path)?;
    output.write_all(text.as_bytes())?;
    output.commit()?;
    Ok(())
}

#[cfg(test)]
mod platform_tests {
    use super::*;
    #[test]
    fn bundled_defaults_are_directly_usable_as_user_configuration() {
        let cfg: Config = toml::from_str(include_str!("../config.default.toml")).unwrap();
        assert_eq!(cfg.platforms, default_platforms());
        assert_eq!(cfg.transports, default_transports());
        assert_eq!(cfg.platforms["android"].commands.len(), 8);
        assert_eq!(cfg.platforms["harmonyos"].commands.len(), 5);
        assert!(!cfg.platforms.contains_key("kernel"));
        for (platform, command) in [
            ("android", "logcat -v threadtime"),
            ("harmonyos", "shell hilog -v time"),
        ] {
            crate::platform::Parser::compile(&cfg.platforms, platform, command).unwrap();
        }
    }
    #[test]
    fn loading_resolves_empty_or_unknown_platforms_to_a_concrete_selection() {
        let mut cfg: Config = toml::from_str("[view]\nplatform = \"server\"\n").unwrap();
        ensure_platforms(&mut cfg);
        ensure_selection(&mut cfg);
        assert_eq!(cfg.view.platform, "android");
        assert_eq!(cfg.device.transport, "adb");
        assert_eq!(cfg.device.selected_cmd, "logcat -v threadtime");

        cfg.view.platform = "harmonyos".into();
        cfg.device.selected_cmd = "shell hilog".into();
        ensure_selection(&mut cfg);
        assert_eq!(cfg.view.platform, "harmonyos");
        assert_eq!(cfg.device.transport, "hdc");
        assert_eq!(cfg.device.selected_cmd, "shell hilog");

        cfg.device.selected_cmd = "logcat -v threadtime".into();
        ensure_selection(&mut cfg);
        assert_eq!(cfg.view.platform, "harmonyos");
        assert_eq!(cfg.device.selected_cmd, "shell hilog");

        cfg.platforms.remove("android");
        cfg.view.platform.clear();
        cfg.device.selected_cmd.clear();
        ensure_selection(&mut cfg);
        assert_eq!(cfg.view.platform, "harmonyos");
        assert_eq!(cfg.device.transport, "hdc");
        assert_eq!(cfg.device.selected_cmd, "shell hilog");
    }
    #[test]
    fn fresh_defaults_keep_the_bundled_command_order() {
        let mut cfg = Config::default();
        // Same normalization order as load().
        ensure_transports(&mut cfg);
        ensure_platforms(&mut cfg);
        ensure_builtin_commands(&mut cfg);
        assert_eq!(cfg.platforms, default_platforms());
        assert_eq!(cfg.transports, default_transports());
    }

    #[test]
    fn disabled_builtin_command_stays_disabled_and_selection_uses_next_enabled() {
        let mut cfg = parse_config(
            r#"
            [platform.android]
            name = "Android"
            transport = "adb"
            [[platform.android.commands]]
            cmd = "logcat -v threadtime"
            enabled = false
            columns = []
            patterns = []
            "#,
        )
        .unwrap();
        normalize_config(&mut cfg);
        let android = &cfg.platforms["android"];
        assert!(android.command("logcat -v threadtime").is_none());
        assert!(
            !android
                .commands
                .iter()
                .find(|command| command.cmd == "logcat -v threadtime")
                .expect("disabled builtin remains in config")
                .enabled
        );
        assert!(!cfg
            .commands_for("android")
            .iter()
            .any(|command| command == "logcat -v threadtime"));
        assert_eq!(cfg.device.selected_cmd, "logcat -v long");
        assert!(crate::platform::Parser::compile(
            &cfg.platforms,
            "android",
            "logcat -v threadtime"
        )
        .is_err());

        let encoded = toml::to_string_pretty(&cfg).unwrap();
        assert!(encoded.contains("enabled = false"));
        let restored: Config = toml::from_str(&encoded).unwrap();
        assert!(restored.platforms["android"]
            .command("logcat -v threadtime")
            .is_none());
    }

    #[test]
    fn command_enabled_defaults_to_true_and_is_omitted_when_serializing() {
        let command: crate::platform::CommandConfig = toml::from_str("cmd = \"read\"").unwrap();
        assert!(command.enabled);
        assert!(!toml::to_string(&command).unwrap().contains("enabled"));

        let disabled = crate::platform::CommandConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(toml::to_string(&disabled)
            .unwrap()
            .contains("enabled = false"));
    }

    #[test]
    fn validation_rejects_duplicate_commands_with_the_config_path() {
        let mut cfg = bundled_config().clone();
        let command = cfg.platforms["android"].commands[0].clone();
        cfg.platforms
            .get_mut("android")
            .expect("bundled android")
            .commands
            .push(command);
        let error = validate(&cfg).expect_err("duplicate command must be rejected");
        assert!(
            error.contains("platform.android.commands[8].cmd"),
            "{error}"
        );
        assert!(error.contains("duplicates command"), "{error}");
    }

    #[test]
    fn validation_rejects_unknown_transport_references_with_the_config_path() {
        let mut cfg = bundled_config().clone();
        cfg.platforms
            .get_mut("android")
            .expect("bundled android")
            .transport = "missing".into();
        let error = validate(&cfg).expect_err("unknown transport must be rejected");
        assert_eq!(
            error,
            "platform.android.transport references unknown transport \"missing\""
        );
    }

    #[test]
    fn validation_rejects_invalid_enabled_regexes_with_the_config_path() {
        let mut cfg = bundled_config().clone();
        cfg.platforms.insert(
            "server".into(),
            crate::platform::PlatformConfig {
                name: "Server".into(),
                transport: "adb".into(),
                commands: vec![crate::platform::CommandConfig {
                    cmd: "read-server".into(),
                    enabled: true,
                    columns: vec!["message".into()],
                    patterns: vec!["(".into()],
                }],
            },
        );
        let error = validate(&cfg).expect_err("invalid regex must be rejected");
        assert!(
            error.contains("platform.server.commands[0].patterns[0] invalid regex"),
            "{error}"
        );
    }

    #[test]
    fn validation_ignores_disabled_command_regexes() {
        let mut cfg = bundled_config().clone();
        cfg.platforms.insert(
            "server".into(),
            crate::platform::PlatformConfig {
                name: "Server".into(),
                transport: "adb".into(),
                commands: vec![crate::platform::CommandConfig {
                    cmd: "read-server".into(),
                    enabled: false,
                    columns: vec!["message".into()],
                    patterns: vec!["(".into()],
                }],
            },
        );
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn invalid_config_becomes_unreadable_and_uses_defaults_for_the_run() {
        let mut cfg = bundled_config().clone();
        cfg.platforms
            .get_mut("android")
            .expect("bundled android")
            .commands[0]
            .patterns
            .push("(".into());
        let path = PathBuf::from("config.toml");
        let loaded = normalize_load_at(ConfigLoad::new(cfg), Some(&path));
        assert!(!loaded.save_allowed);
        let unreadable = loaded.unreadable.expect("invalid config is unreadable");
        assert_eq!(unreadable.path, path);
        assert!(unreadable
            .error
            .contains("platform.android.commands[0].patterns[1] invalid regex"));
        assert_eq!(loaded.config.platforms, default_platforms());
        assert_eq!(loaded.config.transports, default_transports());
        assert!(validate(&loaded.config).is_ok());
    }

    #[test]
    fn mixed_schema_recovery_keeps_new_edits_and_valid_entries() {
        let cfg = recover_config(
            r#"
            [window]
            width = "invalid"
            [device]
            selected_cmd = "logcat -v threadtime"
            [android]
            columns = ["old_message"]
            patterns = ['^(?P<message>old)$']
            [platform.android]
            name = "Android"
            transport = "adb"
            [[platform.android.commands]]
            cmd = "logcat -v threadtime"
            columns = ["new_message"]
            patterns = ['^(?P<message>new)$']
            [platform.server]
            name = "Server"
            transport = "custom"
            [[platform.server.commands]]
            cmd = "read-server"
            columns = ["message"]
            patterns = ['^(?P<message>.*)$']
            [platform.broken]
            commands = "not an array"
            [transport.custom]
            bin = "/bin/echo"
            list_args = ["targets"]
            device_flag = "--device"
            list_format = "lines"
            [transport.broken]
            bin = 7
            "#,
        );
        let command = &cfg.platforms["android"].commands[0];
        assert_eq!(command.columns, ["new_message"]);
        assert_eq!(command.patterns, [r"^(?P<message>new)$"]);
        assert_eq!(cfg.platforms["server"].commands[0].cmd, "read-server");
        assert_eq!(cfg.transports["custom"].bin, "/bin/echo");
        assert!(!cfg.platforms.contains_key("broken"));
        assert!(!cfg.transports.contains_key("broken"));
    }

    #[test]
    fn legacy_top_level_platform_tables_are_ignored() {
        let cfg = parse_config(
            r#"
[android]
columns = ["old_message"]
patterns = ['^(?P<message>old)$']
[kernel]
columns = ["time", "tid", "level", "message"]
patterns = ['^<(?P<level>\d+)>\[(?P<time>[^\]]+)\] (?P<message>.*)$']
[platform.android]
name = "New Android"
transport = "adb"
[[platform.android.commands]]
cmd = "new-log"
columns = []
patterns = []
"#,
        )
        .unwrap();
        let android = &cfg.platforms["android"];
        assert_eq!(android.name, "New Android");
        assert_eq!(android.commands.len(), 1);
        assert_eq!(android.commands[0].cmd, "new-log");
        assert!(android.commands[0].columns.is_empty());
        assert!(android.commands[0].patterns.is_empty());
        assert!(!cfg.platforms.contains_key("kernel"));

        let legacy_only = parse_config("[android]\ncolumns = [\"message\"]\n").unwrap();
        assert!(legacy_only.platforms.is_empty());
    }

    #[test]
    fn platform_config_roundtrips_new_tables_and_single_line_patterns() {
        let text = r#"
[view]
platform = "server"
[platform.server]
name = "Server"
transport = "adb"
[[platform.server.commands]]
cmd = "read-server"
columns = ["host", "level", "message"]
patterns = ['^(?P<host>\S+) (?P<level>\w+) (?P<message>.*)$']
"#;
        let mut cfg = parse_config(text).unwrap();
        let custom = cfg.platforms["server"].clone();
        ensure_platforms(&mut cfg);
        assert_eq!(cfg.platforms["server"], custom);
        assert!(cfg.platforms.contains_key("android"));
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        assert!(encoded.contains("[platform.server]"));
        assert!(!encoded.contains("[platforms"));
        let restored: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(restored.platforms, cfg.platforms);
        assert_eq!(restored.view.platform, "server");
        crate::platform::Parser::compile(&restored.platforms, "server", "read-server").unwrap();
        for platform in restored.platforms.values() {
            for command in &platform.commands {
                assert!(command
                    .patterns
                    .iter()
                    .all(|pattern| !pattern.contains('\n')));
            }
        }
    }
    #[test]
    fn platform_defaults_do_not_overwrite_edits_and_recovery_preserves_custom_rules() {
        let text = r#"
[window]
width = "invalid"
[platform.android]
name = "Android"
transport = "adb"
[[platform.android.commands]]
cmd = "logcat -v threadtime"
columns = ["message"]
patterns = ['^(?P<message>.*)$']
[platform.server]
name = "Server"
transport = "adb"
[[platform.server.commands]]
cmd = "read-server"
columns = ["host"]
patterns = ['(']
"#;
        let mut cfg = recover_config(text);
        ensure_platforms(&mut cfg);
        assert_eq!(cfg.platforms["android"].commands[0].columns, ["message"]);
        assert_eq!(cfg.platforms["server"].commands[0].patterns, ["("]);
        assert!(crate::platform::Parser::compile(&cfg.platforms, "server", "read-server").is_err());
        let saved = toml::to_string_pretty(&cfg).unwrap();
        assert_eq!(
            toml::from_str::<Config>(&saved).unwrap().platforms,
            cfg.platforms
        );
    }
}

pub fn parse_color(s: &str) -> egui::Color32 {
    let s = s
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .trim_start_matches('#');
    let n = u32::from_str_radix(s, 16).unwrap_or(0);
    let r = ((n >> 16) & 0xFF) as u8;
    let g = ((n >> 8) & 0xFF) as u8;
    let b = (n & 0xFF) as u8;
    egui::Color32::from_rgb(r, g, b)
}

/// Very small `java.util.Properties` reader: `key=value` lines, `\` escapes,
/// `#` and `!` comments. Ignores line continuations (Java allows trailing `\`).
fn parse_properties(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for raw in text.lines() {
        let line = raw.trim_start();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        // Find first unescaped '=' or ':'
        let mut split_at = None;
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'=' || c == b':' {
                split_at = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = split_at else {
            continue;
        };
        let key = line[..idx].trim().to_string();
        let value_raw = line[idx + 1..].trim_start();
        let mut value = String::with_capacity(value_raw.len());
        let mut chars = value_raw.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => value.push('\n'),
                    Some('t') => value.push('\t'),
                    Some('r') => value.push('\r'),
                    Some(other) => value.push(other),
                    None => {}
                }
            } else {
                value.push(c);
            }
        }
        out.insert(key, value);
    }
    out
}

/// Upper bound on the element count one legacy INI list may declare.
///
/// The old Java tool wrote small lists; a corrupt or hostile count must not size
/// an allocation (or drive a loop) from an untrusted file.
const MAX_IMPORTED_ENTRIES: usize = 1000;

/// Look for LogFilter.ini + siblings in `dir`; if present, produce a new Config
/// mirroring the Java Properties values. Missing keys keep Config defaults.
pub fn import_from_ini(dir: &std::path::Path) -> Option<Config> {
    let main = dir.join("LogFilter.ini");
    if !main.exists() {
        return None;
    }
    let mut cfg = Config::default();

    if let Ok(text) = std::fs::read_to_string(&main) {
        let p = parse_properties(&text);
        if let Some(v) = p.get("INI_WIDTH").and_then(|s| s.parse().ok()) {
            cfg.window.width = v;
        }
        if let Some(v) = p.get("INI_HEIGHT").and_then(|s| s.parse().ok()) {
            cfg.window.height = v;
        }
        for i in 0..10 {
            if let Some(v) = p
                .get(&format!("INI_COMUMN_{i}"))
                .and_then(|s| s.parse().ok())
            {
                cfg.view.columns[i] = v;
            }
        }
        for (java_key, dst) in [
            ("WORD_FIND", &mut cfg.filters.find),
            ("WORD_REMOVE", &mut cfg.filters.remove),
            ("HIGHLIGHT", &mut cfg.filters.highlight),
        ] {
            if let Some(v) = p.get(java_key) {
                *dst = v.clone();
            }
        }
    }

    if let Ok(text) = std::fs::read_to_string(dir.join("LogFilterColor.ini")) {
        let p = parse_properties(&text);
        for (java_key, dst) in [
            ("INI_COLOR_0", &mut cfg.colors.level_v),
            ("INI_COLOR_7(D)", &mut cfg.colors.level_d),
            ("INI_COLOR_6(I)", &mut cfg.colors.level_i),
            ("INI_COLOR_4(W)", &mut cfg.colors.level_w),
            ("INI_COLOR_3(E)", &mut cfg.colors.level_e),
            ("INI_COLOR_8(F)", &mut cfg.colors.level_f),
        ] {
            if let Some(v) = p.get(java_key) {
                *dst = v.clone();
            }
        }
        // Bounded: a corrupt/hostile count must not size an allocation from an
        // untrusted file (the loop would also spin for that many entries).
        let count: usize = p
            .get("INI_HIGILIGHT_COUNT")
            .and_then(|s| s.parse().ok())
            .map_or(0, |n: usize| n.min(MAX_IMPORTED_ENTRIES));
        if count > 0 {
            let mut hls = Vec::with_capacity(count);
            for i in 0..count {
                if let Some(v) = p.get(&format!("INI_HIGILIGHT_{i}")) {
                    hls.push(v.clone());
                }
            }
            if !hls.is_empty() {
                cfg.colors.highlights = hls;
            }
        }
    }

    if let Ok(text) = std::fs::read_to_string(dir.join("LogFilterCmd.ini")) {
        let p = parse_properties(&text);
        let count: usize = p
            .get("CMD_COUNT")
            .and_then(|s| s.parse().ok())
            .map_or(0, |n: usize| n.min(MAX_IMPORTED_ENTRIES));
        if count > 0 {
            let mut cmds = Vec::with_capacity(count);
            for i in 0..count {
                if let Some(v) = p.get(&format!("CMD_{i}")) {
                    cmds.push(v.clone());
                }
            }
            if !cmds.is_empty() {
                // The old C++ LogFilter predates HarmonyOS, so its command list is
                // all adb commands.
                cfg.device.adb_commands = cmds;
            }
        }
    }

    if let Ok(text) = std::fs::read_to_string(dir.join("RecentFile.ini")) {
        cfg.recent.files = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
    }

    Some(cfg)
}

pub fn add_recent(cfg: &mut Config, path: &std::path::Path) {
    cfg.recent.files.retain(|p| p != path);
    cfg.recent.files.insert(0, path.to_path_buf());
    cfg.recent.files.truncate(10);
}

/// Drop recent-files entries whose file no longer exists, so the list doesn't
/// accumulate dead links that only error when clicked. Returns true if anything
/// was removed.
pub fn prune_missing_recent(cfg: &mut Config) -> bool {
    let before = cfg.recent.files.len();
    cfg.recent.files.retain(|p| p.exists());
    cfg.recent.files.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lf_cfg_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    fn backups(path: &std::path::Path) -> Vec<PathBuf> {
        let prefix = format!("{}.(", path.file_name().unwrap().to_string_lossy());
        let _ = prefix;
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|candidate| {
                let file = candidate
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                file.starts_with(&format!("{name}.")) && file.ends_with(".bak")
            })
            .collect()
    }

    #[test]
    fn a_corrupt_field_only_resets_its_own_section() {
        // One unusable value (here a string where a number belongs) used to reset
        // the theme, fonts, filters, colors and recent files along with it.
        let path = temp_config("section");
        std::fs::write(
            &path,
            "view = { font_size = 13.0, theme = \"dark\" }\nrecording = { cache_mib = \"nope\" }\n",
        )
        .unwrap();

        let ConfigFile::Recovered(cfg) = load_config_file(&path) else {
            panic!("a partially corrupt config must be recovered, not discarded");
        };
        assert_eq!(cfg.view.font_size, 13.0);
        assert_eq!(cfg.view.theme, "dark");
        // The broken section falls back to its default.
        assert_eq!(cfg.recording.cache_mib, 0);
        assert_eq!(cfg.recording.min_free_mib, 1024);
        assert_eq!(backups(&path).len(), 1, "the bad file must be backed up");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn repeated_corruption_never_overwrites_the_first_backup() {
        let path = temp_config("twice");
        for attempt in 0..2 {
            std::fs::write(
                &path,
                format!("view = {{ font_size = \"bad{attempt}\" }}\n"),
            )
            .unwrap();
            assert!(matches!(load_config_file(&path), ConfigFile::Recovered(_)));
        }
        assert_eq!(
            backups(&path).len(),
            2,
            "each failed load must keep its own backup"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// A failed backup move must remove the reserved placeholder again: an
    /// empty `*.bak` file is exactly what a user would mistake for a copy of
    /// their settings, the opposite of what the backup exists to ensure.
    ///
    /// A source that does not exist is the stand-in for a failed rename: it
    /// fails identically on every platform, unlike renaming a directory onto a
    /// file, which unix rejects but Windows allows.
    #[test]
    fn a_failed_backup_move_leaves_no_empty_placeholder() {
        let dir = tempdir_new();
        // The reserved placeholder, as `backup_path` would create it.
        let backup = dir.join("config.toml.1.1.bak");
        std::fs::write(&backup, b"").unwrap();
        let original = dir.join("config.toml");

        assert!(
            move_to_backup(&original, &backup).is_err(),
            "renaming a source that does not exist must fail"
        );
        assert!(
            !backup.exists(),
            "a failed move must not leave the empty placeholder behind"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_config_is_distinct_from_an_unreadable_one() {
        let path = temp_config("missing");
        assert!(matches!(load_config_file(&path), ConfigFile::Missing));
        // A directory where the file belongs cannot be read; that must not look
        // like a fresh install (which would trigger the legacy INI migration).
        std::fs::create_dir_all(&path).unwrap();
        assert!(matches!(
            load_config_file(&path),
            ConfigFile::Unreadable { .. }
        ));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn unreadable_config_is_not_overwritten_without_a_backup() {
        let path = temp_config("unreadable_overwrite");
        let original = b"view = { theme = \"dark\" }\n\xff\xfe";
        std::fs::write(&path, original).unwrap();

        let (cfg, unreadable, missing) = load_raw_at(&path);
        assert!(!missing);
        assert_eq!(cfg.view.theme, "light", "unreadable config uses defaults");
        let unreadable = unreadable.expect("invalid UTF-8 must be reported as unreadable");
        assert_eq!(unreadable.path, path);
        assert!(unreadable.error.to_lowercase().contains("utf-8"));

        // The app keeps saves blocked until this explicit replacement succeeds.
        // The original bytes must be preserved exactly before the new config is
        // published, even though they are not valid UTF-8 or TOML.
        let mut replacement = cfg;
        replacement.view.theme = "dark".into();
        let backup = replace_unreadable_at(&path, &replacement).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert_eq!(backups(&path), vec![backup]);

        let (reloaded, unreadable, missing) = load_raw_at(&path);
        assert!(!missing);
        assert!(unreadable.is_none());
        assert_eq!(reloaded.view.theme, "dark");

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn replacing_an_unreadable_config_that_disappeared_fails_without_writing() {
        let path = temp_config("unreadable_disappeared");
        std::fs::write(&path, b"\xff").unwrap();
        assert!(load_raw_at(&path).1.is_some());
        std::fs::remove_file(&path).unwrap();

        assert!(replace_unreadable_at(&path, &Config::default()).is_err());
        assert!(
            !path.exists(),
            "a failed backup must not create a replacement"
        );
        assert!(backups(&path).is_empty());

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn recordings_default_to_the_user_data_directory() {
        // Not the process CWD: a desktop-shortcut launch has a CWD that may not
        // be writable, and recordings must not scatter across directories.
        let dir = recordings_dir().unwrap();
        assert_eq!(dir.file_name().unwrap(), "logs");
        assert_ne!(dir.parent().unwrap(), std::env::current_dir().unwrap());
        assert_eq!(
            dir,
            ProjectDirs::from("", "", "logfilter")
                .unwrap()
                .data_local_dir()
                .join("logs")
        );
    }

    #[test]
    fn ini_import_clamps_an_absurd_list_count() {
        // A corrupt/hostile legacy INI must not size an allocation (or drive a
        // loop) from an untrusted count; the import has to clamp it and keep the
        // entries it actually finds.
        let dir = std::env::temp_dir().join(format!("lf_ini_counts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("LogFilter.ini"), "INI_WIDTH=800\n").unwrap();
        std::fs::write(
            dir.join("LogFilterColor.ini"),
            "INI_HIGILIGHT_COUNT=4000000000\nINI_HIGILIGHT_0=alpha\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("LogFilterCmd.ini"),
            "CMD_COUNT=4000000000\nCMD_0=logcat -v threadtime\n",
        )
        .unwrap();

        let cfg = import_from_ini(&dir).expect("legacy INI should import");
        assert_eq!(cfg.window.width, 800.0);
        assert_eq!(cfg.colors.highlights, vec!["alpha".to_string()]);
        assert_eq!(
            cfg.device.adb_commands,
            vec!["logcat -v threadtime".to_string()]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn props_basic_kv() {
        let p = parse_properties("A=1\nB : two\n#comment\n!bang\nC=x\\:y");
        assert_eq!(p.get("A").unwrap(), "1");
        assert_eq!(p.get("B").unwrap(), "two");
        assert!(!p.contains_key("#comment"));
        assert_eq!(p.get("C").unwrap(), "x:y");
    }

    #[test]
    fn ini_migration_reads_main_ini() {
        let dir = tempdir_new();
        std::fs::write(
            dir.join("LogFilter.ini"),
            "INI_WIDTH=1200\nINI_HEIGHT=800\nWORD_FIND=hello\nINI_COMUMN_0=42\n",
        )
        .unwrap();
        let cfg = import_from_ini(&dir).expect("main ini present");
        assert_eq!(cfg.window.width, 1200.0);
        assert_eq!(cfg.window.height, 800.0);
        assert_eq!(cfg.filters.find, "hello");
        assert_eq!(cfg.view.columns[0], 42.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_builtin_commands_injects_hilog_into_old_config() {
        // Legacy backend lists migrate into platform-owned commands; missing
        // built-ins are then merged without duplicating migrated entries.
        let mut cfg = Config::default();
        cfg.device.adb_commands = vec!["logcat -v threadtime".into()];
        cfg.device.hdc_commands = vec![];
        ensure_builtin_commands(&mut cfg);
        ensure_platforms(&mut cfg);
        assert!(
            cfg.platforms["harmonyos"]
                .commands
                .iter()
                .any(|command| command.cmd.contains("hilog")),
            "hilog command added to HarmonyOS platform"
        );
        // Idempotent — a second pass doesn't duplicate either platform.
        let (na, nh) = (
            cfg.platforms["android"].commands.len(),
            cfg.platforms["harmonyos"].commands.len(),
        );
        ensure_builtin_commands(&mut cfg);
        ensure_platforms(&mut cfg);
        assert_eq!(
            (
                cfg.platforms["android"].commands.len(),
                cfg.platforms["harmonyos"].commands.len(),
            ),
            (na, nh),
            "no duplicate on re-run"
        );
    }

    #[test]
    fn ensure_builtin_commands_migrates_legacy_hdc_presets() {
        // A config saved before the preset fix still carries the old strings,
        // whose `-r` flag would clear the device buffer at capture start.
        let mut cfg = Config::default();
        cfg.device.hdc_commands = vec!["hilog -v threadtime -r".into(), "hilog -v time -r".into()];
        cfg.device.selected_cmd = "hilog -v time -r".into();
        ensure_builtin_commands(&mut cfg);
        ensure_platforms(&mut cfg);
        let commands: Vec<&str> = cfg.platforms["harmonyos"]
            .commands
            .iter()
            .map(|command| command.cmd.as_str())
            .collect();
        assert!(
            !commands.iter().any(|command| command.contains("-r")),
            "no destructive preset survives: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|command| command.contains("threadtime")),
            "invalid -v option removed: {commands:?}"
        );
        assert_eq!(cfg.device.selected_cmd, "shell hilog -v time");
        // Replacement must not duplicate the injected builtins.
        assert_eq!(
            commands
                .iter()
                .filter(|command| **command == "shell hilog")
                .count(),
            1
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| **command == "shell hilog -v time")
                .count(),
            1
        );
        // Idempotent: a second run changes nothing.
        let before = cfg.platforms["harmonyos"].commands.clone();
        ensure_builtin_commands(&mut cfg);
        ensure_platforms(&mut cfg);
        assert_eq!(cfg.platforms["harmonyos"].commands, before);
    }

    #[test]
    fn ensure_builtin_commands_keeps_kmsg_last() {
        // A saved config with the kernel-log command stranded before the other
        // adb builtins: the migrated platform must keep it last so its broad
        // pattern cannot shadow the logcat parsers.
        let mut cfg = Config::default();
        cfg.device.adb_commands =
            vec!["shell cat /proc/kmsg".into(), "logcat -v threadtime".into()];
        ensure_builtin_commands(&mut cfg);
        ensure_platforms(&mut cfg);
        assert_eq!(
            cfg.platforms["android"]
                .commands
                .last()
                .map(|command| command.cmd.as_str()),
            Some("shell cat /proc/kmsg"),
            "kernel-log command stays last"
        );
    }

    #[test]
    fn transport_roundtrips_and_defaults_to_adb() {
        assert_eq!(DeviceConfig::default().transport, "adb");
        // A config without the transport field loads as adb.
        let old: Config = toml::from_str("[device]\n").unwrap();
        assert_eq!(old.device.transport, "adb");
        // Connector settings round-trip under their configured key.
        let mut cfg = Config::default();
        ensure_transports(&mut cfg);
        cfg.device.transport = "hdc".into();
        cfg.transports.get_mut("hdc").unwrap().bin = "/opt/harmony/hdc".into();
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.device.transport, "hdc");
        assert_eq!(back.transports["hdc"].bin, "/opt/harmony/hdc");

        // The old path field is accepted, but an explicit [transport.hdc]
        // always wins and the legacy field is never serialized.
        cfg.device.hdc_path = Some("/legacy/hdc".into());
        ensure_transports(&mut cfg);
        assert_eq!(cfg.device.hdc_path, None);
        assert_eq!(cfg.transports["hdc"].bin, "/opt/harmony/hdc");
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        assert!(!encoded.contains("hdc_path"));

        // Without a new transport table, the legacy path still seeds the
        // default connector so old configurations keep working.
        let mut legacy = Config::default();
        legacy.transports.remove("hdc");
        legacy.device.hdc_path = Some("/legacy/hdc".into());
        ensure_transports(&mut legacy);
        assert_eq!(legacy.transports["hdc"].bin, "/legacy/hdc");
    }

    #[test]
    fn config_toml_roundtrips_new_persisted_fields() {
        let mut cfg = Config::default();
        cfg.view.platform = "android".into();
        cfg.device.selected_cmd = "logcat -b radio -v time".into();
        cfg.view
            .hidden_columns
            .entry(cfg.view.platform.clone())
            .or_default()
            .entry(cfg.device.selected_cmd.clone())
            .or_default()
            .extend(["date".to_owned(), "tag".to_owned()]);
        cfg.filters.find_on = Some(false);
        cfg.filters.highlight_on = Some(true);
        cfg.device.selected_cmd = "logcat -b radio -v time".into();
        cfg.device.selected_device = "emulator-5554".into();

        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.view.hidden_columns, cfg.view.hidden_columns);
        assert_eq!(back.view.columns_visible, None);
        assert!(!text.contains("columns_visible"));
        assert_eq!(back.filters.find_on, Some(false));
        assert_eq!(back.filters.highlight_on, Some(true));
        assert_eq!(back.device.selected_cmd, "logcat -b radio -v time");
        assert_eq!(back.device.selected_device, "emulator-5554");
    }

    #[test]
    fn old_config_missing_new_fields_uses_defaults() {
        // An older config that predates the new fields must still load, with the
        // new fields defaulting (find_on = None so the app infers from the text).
        let cfg: Config = toml::from_str("[filters]\nfind = \"hello\"\n").unwrap();
        assert_eq!(cfg.filters.find, "hello");
        assert_eq!(cfg.filters.find_on, None);
        assert_eq!(cfg.view.columns_visible, None);
        assert!(cfg.view.hidden_columns.is_empty());
        assert_eq!(cfg.device.selected_cmd, "");
    }

    #[test]
    fn legacy_visibility_migrates_without_overwriting_newer_scoped_state() {
        let mut cfg: Config = toml::from_str(
            r#"
            [view]
            platform = "android"
            columns_visible = [true, true, true, true, false, true, true, false, true, true]

            [device]
            selected_cmd = "logcat"
            "#,
        )
        .unwrap();
        let platform = cfg.view.platform.clone();
        let command = cfg.device.selected_cmd.clone();
        cfg.view.migrate_legacy_columns(&platform, &command);
        assert_eq!(cfg.view.columns_visible, None);
        let hidden = &cfg.view.hidden_columns[&platform][&command];
        assert!(hidden.contains("pid"));
        assert!(hidden.contains("tag"));
        assert!(!hidden.contains("uid"));

        cfg.view.columns_visible = Some([false; 10]);
        cfg.view.hidden_columns.clear();
        cfg.view
            .hidden_columns
            .entry(platform.clone())
            .or_default()
            .entry(command.clone())
            .or_default()
            .insert("message".to_owned());
        cfg.view.migrate_legacy_columns(&platform, &command);
        let hidden = &cfg.view.hidden_columns[&platform][&command];
        assert_eq!(hidden.len(), 1);
        assert!(hidden.contains("message"));
    }

    #[test]
    fn write_config_atomic_roundtrips_and_leaves_no_temp() {
        let dir = tempdir_new();
        let path = dir.join("rt_config.toml");
        let mut cfg = Config::default();
        cfg.device.selected_device = "dev1".into();
        cfg.view.platform = "android".into();
        cfg.device.selected_cmd = "logcat".into();
        cfg.view
            .hidden_columns
            .entry(cfg.view.platform.clone())
            .or_default()
            .entry(cfg.device.selected_cmd.clone())
            .or_default()
            .insert("tag".to_owned()); // UID is absent, so it is visible.

        write_config(&path, &cfg).unwrap();
        assert!(path.exists(), "config file written");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A second save replaces the existing file without leaving a sibling.
        cfg.device.selected_device = "dev2".into();
        write_config(&path, &cfg).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let back = match load_config_file(&path) {
            ConfigFile::Loaded(cfg) => cfg,
            _ => panic!("a written config must parse cleanly"),
        };
        assert_eq!(back.device.selected_device, "dev2");
        let hidden = &back.view.hidden_columns[&back.view.platform][&back.device.selected_cmd];
        assert!(hidden.contains("tag"));
        assert!(!hidden.contains("uid"));

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_corrupt_config_file_is_backed_up_not_lost() {
        let dir = tempdir_new();
        let path = dir.join("bad_config.toml");
        std::fs::write(&path, "this is = not valid toml ][").unwrap();

        // Nothing is recoverable from this one, so it becomes defaults — but the
        // original must survive in a timestamped backup.
        assert!(matches!(load_config_file(&path), ConfigFile::Recovered(_)));
        let saved = backups(&path);
        assert_eq!(
            saved.len(),
            1,
            "corrupt config must be preserved: {saved:?}"
        );
        assert!(std::fs::read_to_string(&saved[0])
            .unwrap()
            .contains("not valid toml"));
        // The bad content is moved aside, but a parseable config must take its
        // place: leaving no config behind would make the next launch treat this
        // as a fresh install and run the legacy INI import.
        assert!(path.exists(), "the recovered config is written back");
        assert!(
            matches!(load_config_file(&path), ConfigFile::Loaded(_)),
            "the written-back config must parse cleanly"
        );
        assert_eq!(
            backups(&path).len(),
            1,
            "re-reading a valid config must not create another backup"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recovered_config_keeps_readable_sections_on_disk() {
        let dir = tempdir_new();
        let path = dir.join("partial_config.toml");
        // Syntactically valid TOML, but `adb_commands` has the wrong type, so
        // only `[device]` is discarded. (A *syntax* error anywhere makes
        // `recover_config` bail to defaults wholesale — see line 377.)
        std::fs::write(
            &path,
            "[view]\nfont_size = 16.0\ntheme = \"dark\"\n\n[device]\nadb_commands = 42\n",
        )
        .unwrap();

        let recovered = match load_config_file(&path) {
            ConfigFile::Recovered(cfg) => cfg,
            other => panic!(
                "expected Recovered, got {:?}",
                std::mem::discriminant(&other)
            ),
        };
        assert_eq!(recovered.view.font_size, 16.0);
        assert_eq!(recovered.view.theme, "dark");

        // Those sections must survive a restart without any further save.
        let reloaded = match load_config_file(&path) {
            ConfigFile::Loaded(cfg) => cfg,
            _ => panic!("the written-back config must parse cleanly"),
        };
        assert_eq!(reloaded.view.font_size, 16.0);
        assert_eq!(reloaded.view.theme, "dark");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitize_view_clamps_values_that_reach_the_renderer() {
        let defaults = ViewConfig::default();

        // A font size large enough to trip epaint's texture-atlas assertion.
        let mut view = ViewConfig {
            font_size: 5000.0,
            ..defaults.clone()
        };
        sanitize_view(&mut view);
        assert_eq!(view.font_size, MAX_FONT_SIZE);

        // Zero/negative would make the table unreadable with no way back.
        for bad in [0.0, -12.0] {
            let mut view = ViewConfig {
                font_size: bad,
                ..defaults.clone()
            };
            sanitize_view(&mut view);
            assert_eq!(view.font_size, MIN_FONT_SIZE, "font_size {bad} clamped");
        }

        // Non-finite cannot be clamped, so it falls back to the default.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut view = ViewConfig {
                font_size: bad,
                ..defaults.clone()
            };
            sanitize_view(&mut view);
            assert_eq!(view.font_size, defaults.font_size);
        }

        // Columns: clamped when finite, replaced per-column when not.
        let mut view = defaults.clone();
        view.columns[0] = -5.0;
        view.columns[1] = 1.0e9;
        view.columns[2] = f32::NAN;
        sanitize_view(&mut view);
        assert_eq!(view.columns[0], 0.0);
        assert_eq!(view.columns[1], MAX_COLUMN_WIDTH);
        assert_eq!(view.columns[2], defaults.columns[2]);

        // A valid config must pass through untouched.
        let mut view = defaults.clone();
        sanitize_view(&mut view);
        assert_eq!(view.font_size, defaults.font_size);
        assert_eq!(view.columns, defaults.columns);
    }

    #[test]
    fn prune_missing_recent_drops_dead_entries() {
        let dir = tempdir_new();
        let alive = dir.join("alive.log");
        std::fs::write(&alive, "x").unwrap();
        let dead = dir.join("dead.log"); // never created

        let mut cfg = Config::default();
        cfg.recent.files = vec![alive.clone(), dead.clone()];
        let removed = prune_missing_recent(&mut cfg);

        assert!(removed, "a missing entry should be reported as removed");
        assert_eq!(cfg.recent.files, vec![alive.clone()], "dead entry pruned");
        // Nothing to remove the second time.
        assert!(!prune_missing_recent(&mut cfg));

        let _ = std::fs::remove_file(&alive);
    }

    fn tempdir_new() -> std::path::PathBuf {
        // Unique per call so tests don't share a directory — ini_migration_reads_main_ini
        // does remove_dir_all(), which would otherwise race the file-based tests
        // running in parallel and wipe their files mid-test.
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("lf_test_{}_{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }
}
