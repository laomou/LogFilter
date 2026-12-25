use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(from = "ConfigWire")]
pub struct Config {
    pub window: WindowConfig,
    pub view: ViewConfig,
    pub filters: FiltersConfig,
    pub colors: ColorsConfig,
    pub device: DeviceConfig,
    pub recent: RecentConfig,
    pub recording: RecordingConfig,
    pub platforms: std::collections::BTreeMap<String, crate::platform::PlatformConfig>,
    pub transports: std::collections::BTreeMap<String, crate::transport::TransportConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ConfigWire {
    window: WindowConfig,
    view: ViewConfig,
    filters: FiltersConfig,
    colors: Option<PartialColorsConfig>,
    device: DeviceConfig,
    recent: RecentConfig,
    recording: RecordingConfig,
    #[serde(default, rename = "platform")]
    platforms: std::collections::BTreeMap<String, crate::platform::PlatformConfig>,
    #[serde(default, rename = "transport")]
    transports: std::collections::BTreeMap<String, crate::transport::TransportConfig>,
}

impl From<ConfigWire> for Config {
    fn from(wire: ConfigWire) -> Self {
        let colors = match wire.colors {
            Some(partial) => partial.resolve(wire.view.theme),
            None => ColorsConfig::defaults_for(wire.view.theme),
        };
        Self {
            window: wire.window,
            view: wire.view,
            filters: wire.filters,
            colors,
            device: wire.device,
            recent: wire.recent,
            recording: wire.recording,
            platforms: wire.platforms,
            transports: wire.transports,
        }
    }
}

#[derive(Serialize)]
struct ConfigWireRef<'a> {
    #[serde(skip_serializing_if = "is_default_ref")]
    window: &'a WindowConfig,
    #[serde(skip_serializing_if = "is_default_ref")]
    view: &'a ViewConfig,
    #[serde(skip_serializing_if = "is_default_ref")]
    filters: &'a FiltersConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    colors: Option<PartialColorsConfig>,
    #[serde(skip_serializing_if = "is_device_persisted_empty")]
    device: &'a DeviceConfig,
    #[serde(skip_serializing_if = "is_default_ref")]
    recent: &'a RecentConfig,
    #[serde(skip_serializing_if = "is_default_ref")]
    recording: &'a RecordingConfig,
    #[serde(rename = "platform", skip_serializing_if = "BTreeMap::is_empty")]
    platforms: &'a std::collections::BTreeMap<String, crate::platform::PlatformConfig>,
    #[serde(rename = "transport", skip_serializing_if = "BTreeMap::is_empty")]
    transports: &'a std::collections::BTreeMap<String, crate::transport::TransportConfig>,
}

impl Serialize for Config {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let defaults = ColorsConfig::defaults_for(self.view.theme);
        let wire = ConfigWireRef {
            window: &self.window,
            view: &self.view,
            filters: &self.filters,
            colors: PartialColorsConfig::from_diff(&self.colors, &defaults),
            device: &self.device,
            recent: &self.recent,
            recording: &self.recording,
            platforms: &self.platforms,
            transports: &self.transports,
        };
        wire.serialize(serializer)
    }
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

fn is_default_ref<T: Default + PartialEq>(value: &&T) -> bool {
    *value == &T::default()
}

fn is_device_persisted_empty(value: &&DeviceConfig) -> bool {
    value.is_persisted_empty()
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_default_min_free_mib(value: &u64) -> bool {
    *value == RecordingConfig::default().min_free_mib
}

fn is_default_window_width(value: &f32) -> bool {
    *value == WindowConfig::default().width
}

fn is_default_window_height(value: &f32) -> bool {
    *value == WindowConfig::default().height
}

fn is_default_font_size(value: &f32) -> bool {
    *value == ViewConfig::default().font_size
}

/// The bundled TOML is the single runtime source for platform and transport
/// defaults. Keeping one parsed value also gives parser fallbacks the exact
/// same rules as the configurable parser.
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// Zero selects an automatic preview-cache budget. Raw recordings are on disk.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_mib: u64,
    #[serde(skip_serializing_if = "is_default_min_free_mib")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    #[serde(skip_serializing_if = "is_default_window_width")]
    pub width: f32,
    #[serde(skip_serializing_if = "is_default_window_height")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Auto,
    En,
    Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Light,
    Dark,
}

/// Hidden field names keyed by log platform and command. An absent command
/// entry uses the defaults; a present empty set means every field is visible.
pub type HiddenColumns = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

pub(crate) const DEFAULT_HIDDEN_COLUMNS: [&str; 2] = ["uid", "bookmark"];

/// Column widths keyed by field name. Command configuration still defines the
/// display order; this map only stores user-chosen widths, including custom
/// fields supplied by platforms.
pub type ColumnWidths = BTreeMap<String, f32>;

const STANDARD_COLUMN_KEYS: [&str; 9] = [
    "date", "time", "level", "pid", "tid", "uid", "tag", "bookmark", "message",
];
const LEGACY_POSITIONAL_COLUMN_KEYS: [&str; 10] = [
    "line", "date", "time", "level", "pid", "tid", "uid", "tag", "bookmark", "message",
];
const DEFAULT_COLUMN_WIDTHS: [f32; 9] = [50.0, 100.0, 20.0, 50.0, 50.0, 50.0, 100.0, 0.0, 600.0];
pub(crate) const DEFAULT_CUSTOM_COLUMN_WIDTH: f32 = 120.0;

pub(crate) fn default_column_width(key: &str) -> f32 {
    STANDARD_COLUMN_KEYS
        .iter()
        .position(|candidate| *candidate == key)
        .map(|index| DEFAULT_COLUMN_WIDTHS[index])
        .unwrap_or(DEFAULT_CUSTOM_COLUMN_WIDTH)
}

/// Accept the former positional array so existing current-format configs keep
/// their widths, while all new writes store only non-default named overrides.
fn deserialize_column_widths<'de, D>(deserializer: D) -> Result<ColumnWidths, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Representation {
        Named(ColumnWidths),
        Positional([f32; 10]),
    }

    let mut widths = match Representation::deserialize(deserializer)? {
        Representation::Named(widths) => widths,
        Representation::Positional(widths) => LEGACY_POSITIONAL_COLUMN_KEYS
            .iter()
            .copied()
            .zip(widths)
            .map(|(key, width)| (key.to_owned(), width))
            .collect(),
    };
    widths.remove("line");
    widths.retain(|key, width| *width != default_column_width(key));
    Ok(widths)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewConfig {
    /// Selected log platform. Loading a config always resolves this to a
    /// concrete platform with a concrete command.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub platform: String,
    #[serde(skip_serializing_if = "is_default_font_size")]
    pub font_size: f32,
    #[serde(
        default,
        deserialize_with = "deserialize_column_widths",
        skip_serializing_if = "ColumnWidths::is_empty"
    )]
    pub columns: ColumnWidths,
    /// Authoritative per-platform/command hidden field names.
    #[serde(skip_serializing_if = "HiddenColumns::is_empty")]
    pub hidden_columns: HiddenColumns,
    #[serde(skip_serializing_if = "is_default")]
    pub encoding: crate::model::EncodingChoice,
    /// File stem of the user font to use as the *primary* face for both the
    /// Proportional and Monospace families (e.g. "SarasaMonoSC-Regular"). Empty
    /// = no primary; all loaded fonts are appended as fallbacks in filename
    /// order and egui's built-in fonts stay primary.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub font: String,
    /// UI language: "auto" (detect from system locale), "en", or "zh".
    #[serde(skip_serializing_if = "is_default")]
    pub lang: Language,
    /// Color theme: "light" or "dark".
    #[serde(skip_serializing_if = "is_default")]
    pub theme: Theme,
}

impl Default for ViewConfig {
    fn default() -> Self {
        Self {
            platform: String::new(),
            font_size: 13.0,
            columns: ColumnWidths::new(),
            hidden_columns: BTreeMap::new(),
            encoding: crate::model::EncodingChoice::default(),
            font: String::new(),
            lang: Language::default(),
            theme: Theme::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FiltersConfig {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub find: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub remove: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub highlight: String,
    #[serde(skip_serializing_if = "is_false")]
    pub find_on: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub remove_on: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub highlight_on: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PartialColorsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    level_v: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level_d: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level_i: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level_w: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level_e: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level_f: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    highlights: Option<Vec<String>>,
}

impl PartialColorsConfig {
    fn from_diff(colors: &ColorsConfig, defaults: &ColorsConfig) -> Option<Self> {
        let diff = Self {
            level_v: (colors.level_v != defaults.level_v).then(|| colors.level_v.clone()),
            level_d: (colors.level_d != defaults.level_d).then(|| colors.level_d.clone()),
            level_i: (colors.level_i != defaults.level_i).then(|| colors.level_i.clone()),
            level_w: (colors.level_w != defaults.level_w).then(|| colors.level_w.clone()),
            level_e: (colors.level_e != defaults.level_e).then(|| colors.level_e.clone()),
            level_f: (colors.level_f != defaults.level_f).then(|| colors.level_f.clone()),
            highlights: (colors.highlights != defaults.highlights)
                .then(|| colors.highlights.clone()),
        };
        if diff.is_empty() {
            None
        } else {
            Some(diff)
        }
    }

    fn is_empty(&self) -> bool {
        self.level_v.is_none()
            && self.level_d.is_none()
            && self.level_i.is_none()
            && self.level_w.is_none()
            && self.level_e.is_none()
            && self.level_f.is_none()
            && self.highlights.is_none()
    }

    fn resolve(self, theme: Theme) -> ColorsConfig {
        let mut colors = ColorsConfig::defaults_for(theme);
        if let Some(level_v) = self.level_v {
            colors.level_v = level_v;
        }
        if let Some(level_d) = self.level_d {
            colors.level_d = level_d;
        }
        if let Some(level_i) = self.level_i {
            colors.level_i = level_i;
        }
        if let Some(level_w) = self.level_w {
            colors.level_w = level_w;
        }
        if let Some(level_e) = self.level_e {
            colors.level_e = level_e;
        }
        if let Some(level_f) = self.level_f {
            colors.level_f = level_f;
        }
        if let Some(highlights) = self.highlights {
            colors.highlights = highlights;
        }
        colors
    }
}

impl ColorsConfig {
    pub fn defaults_for(theme: Theme) -> Self {
        match theme {
            Theme::Light => Self::light_defaults(),
            Theme::Dark => Self::dark_defaults(),
        }
    }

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceConfig {
    /// Selected transport key, derived from the selected platform at load time.
    #[serde(skip)]
    pub transport: String,
    /// Last-used command and device, restored on the next launch. Empty command
    /// falls back to the first command of the selected platform.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub selected_cmd: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub selected_device: String,
}

impl DeviceConfig {
    fn is_persisted_empty(&self) -> bool {
        self.selected_cmd.is_empty() && self.selected_device.is_empty()
    }
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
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
    for (name, transport) in default_transports() {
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
    pub recovered: Option<RecoveredConfig>,
}

impl ConfigLoad {
    /// A clean in-memory configuration, used by tests and callers that do not
    /// load from disk.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            save_allowed: true,
            unreadable: None,
            recovered: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnreadableConfig {
    pub path: std::path::PathBuf,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredConfig {
    pub path: std::path::PathBuf,
    pub backup: Option<std::path::PathBuf>,
    pub error: String,
}

pub fn load() -> ConfigLoad {
    let Some(path) = config_path() else {
        return normalize_load(ConfigLoad::new(Config::default()));
    };
    load_at(&path)
}

fn load_at(path: &Path) -> ConfigLoad {
    let (cfg, unreadable, recovered) = load_raw_at(path);
    normalize_load_at(
        ConfigLoad {
            config: cfg,
            save_allowed: unreadable.is_none(),
            unreadable,
            recovered,
        },
        Some(path),
    )
}

fn normalize_load(loaded: ConfigLoad) -> ConfigLoad {
    normalize_load_at(loaded, None)
}

fn normalize_config(cfg: &mut Config) {
    ensure_transports(cfg);
    ensure_platforms(cfg);
    ensure_selection(cfg);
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
        loaded.recovered = None;
    }
    loaded
}

/// What the config file on disk turned out to be.
enum ConfigFile {
    /// Parsed cleanly; nothing to report.
    Loaded(Config),
    /// Some fields were unusable. The readable sections were kept and the bad
    /// file was backed up.
    Recovered(Config, RecoveredConfig),
    /// No config file yet.
    Missing,
    /// The file exists but could not be read. Keep the path and error so the
    /// UI can explain why saves are blocked and offer an explicit replacement.
    Unreadable {
        path: std::path::PathBuf,
        error: String,
    },
}

fn load_raw_at(
    path: &std::path::Path,
) -> (Config, Option<UnreadableConfig>, Option<RecoveredConfig>) {
    match load_config_file(path) {
        ConfigFile::Loaded(cfg) => (cfg, None, None),
        ConfigFile::Recovered(cfg, notice) => (cfg, None, Some(notice)),
        // A file that exists but cannot be read (permissions, a sharing
        // violation, a directory in its place) must keep its error and block
        // saves rather than being mistaken for a fresh install.
        ConfigFile::Unreadable { path, error } => (
            Config::default(),
            Some(UnreadableConfig { path, error }),
            None,
        ),
        ConfigFile::Missing => (Config::default(), None, None),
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
            // a user who changes nothing would be left with no config on disk.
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
            let notice = RecoveredConfig {
                path: path.to_path_buf(),
                backup: kept.ok().map(|()| backup),
                error: e.to_string(),
            };
            ConfigFile::Recovered(cfg, notice)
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
    if let Some(section) = table.get("view") {
        cfg.view = recover_view(section);
    }
    section!("filters", filters);
    cfg.colors = ColorsConfig::defaults_for(cfg.view.theme);
    if let Some(section) = table.get("colors") {
        if let Ok(parsed) = section.clone().try_into::<PartialColorsConfig>() {
            cfg.colors = parsed.resolve(cfg.view.theme);
        }
    }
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

/// Recover readable fields of `[view]` individually when the whole section fails
/// deserialization (e.g. one invalid `lang`, `theme`, or `encoding` value) so
/// unrelated settings like platform, font, and column widths are preserved.
fn recover_view(value: &toml::Value) -> ViewConfig {
    if let Ok(parsed) = value.clone().try_into() {
        return parsed;
    }
    let mut view = ViewConfig::default();
    let Some(table) = value.as_table() else {
        return view;
    };
    macro_rules! field {
        ($name:literal, $target:ident) => {
            if let Some(raw) = table.get($name) {
                if let Ok(parsed) = raw.clone().try_into() {
                    view.$target = parsed;
                }
            }
        };
    }
    field!("platform", platform);
    field!("font_size", font_size);
    field!("hidden_columns", hidden_columns);
    field!("encoding", encoding);
    field!("font", font);
    field!("lang", lang);
    field!("theme", theme);
    if let Some(raw_columns) = table.get("columns") {
        if let Ok(parsed) = deserialize_column_widths(raw_columns.clone()) {
            view.columns = parsed;
        }
    }
    view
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
    // Line numbers are rendered in a fixed viewer gutter, not as a configurable
    // table column. Drop width overrides left by older configurations, non-finite
    // values (which fall back to defaults), and entries equal to the default.
    view.columns.remove("line");
    view.columns.retain(|key, width| {
        if !width.is_finite() {
            return false;
        }
        *width = width.clamp(0.0, MAX_COLUMN_WIDTH);
        *width != default_column_width(key)
    });
}

pub fn save(cfg: &Config) -> Result<()> {
    let Some(path) = config_path() else {
        return Ok(());
    };
    write_config(&path, cfg)
}

/// Serialize the user-facing configuration without copying unchanged bundled
/// platforms or transports. Defaults are restored during normalization, so
/// omitting them keeps the file compact and lets bundled rule updates reach
/// existing users. Modified builtins and custom entries remain explicit.
pub fn to_toml(cfg: &Config) -> Result<String> {
    let mut persisted = cfg.clone();
    let defaults = bundled_config();
    persisted
        .view
        .columns
        .retain(|key, width| key != "line" && *width != default_column_width(key));
    persisted
        .platforms
        .retain(|name, platform| defaults.platforms.get(name) != Some(platform));
    persisted
        .transports
        .retain(|name, transport| defaults.transports.get(name) != Some(transport));
    toml::to_string_pretty(&persisted).context("serialize configuration")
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
    let text = to_toml(cfg)?;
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

        let ConfigFile::Recovered(cfg, _) = load_config_file(&path) else {
            panic!("a partially corrupt config must be recovered, not discarded");
        };
        assert_eq!(cfg.view.font_size, 13.0);
        assert_eq!(cfg.view.theme, Theme::Dark);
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
            assert!(matches!(
                load_config_file(&path),
                ConfigFile::Recovered(_, _)
            ));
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
        // like a fresh install.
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

        let (cfg, unreadable, _) = load_raw_at(&path);
        assert_eq!(
            cfg.view.theme,
            Theme::Light,
            "unreadable config uses defaults"
        );
        let unreadable = unreadable.expect("invalid UTF-8 must be reported as unreadable");
        assert_eq!(unreadable.path, path);
        assert!(unreadable.error.to_lowercase().contains("utf-8"));

        // The app keeps saves blocked until this explicit replacement succeeds.
        // The original bytes must be preserved exactly before the new config is
        // published, even though they are not valid UTF-8 or TOML.
        let mut replacement = cfg;
        replacement.view.theme = Theme::Dark;
        let backup = replace_unreadable_at(&path, &replacement).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert_eq!(backups(&path), vec![backup]);

        let (reloaded, unreadable, _) = load_raw_at(&path);
        assert!(unreadable.is_none());
        assert_eq!(reloaded.view.theme, Theme::Dark);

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
    fn transport_settings_roundtrip_and_device_transport_is_derived() {
        assert_eq!(DeviceConfig::default().transport, "adb");
        // A config without the transport field loads as adb.
        let old: Config = toml::from_str("[device]\n").unwrap();
        assert_eq!(old.device.transport, "adb");

        let mut cfg = Config::default();
        ensure_transports(&mut cfg);
        ensure_platforms(&mut cfg);
        cfg.view.platform = "harmonyos".into();
        cfg.device.selected_cmd = "shell hilog".into();
        ensure_selection(&mut cfg);
        assert_eq!(cfg.device.transport, "hdc");
        cfg.transports.get_mut("hdc").unwrap().bin = "/opt/harmony/hdc".into();

        let text = to_toml(&cfg).unwrap();
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert!(value["device"].get("transport").is_none());
        assert!(text.contains("[transport.hdc]"));
        assert!(!text.contains("[transport.adb]"));

        let mut back: Config = toml::from_str(&text).unwrap();
        ensure_transports(&mut back);
        ensure_platforms(&mut back);
        ensure_selection(&mut back);
        assert_eq!(back.device.transport, "hdc");
        assert_eq!(back.transports["hdc"].bin, "/opt/harmony/hdc");
    }

    #[test]
    fn compact_serialization_omits_unchanged_builtins_and_defaults() {
        let mut cfg = Config::default();
        normalize_config(&mut cfg);

        let text = to_toml(&cfg).unwrap();
        assert!(!text.contains("[platform."));
        assert!(!text.contains("[transport."));
        assert!(text.contains("platform = \"android\""));
        assert!(text.contains("selected_cmd = \"logcat -v threadtime\""));

        let value: toml::Value = toml::from_str(&text).unwrap();
        for section in ["window", "filters", "colors", "recording", "recent"] {
            assert!(value.get(section).is_none(), "{section} should be omitted");
        }
        assert!(value["device"].get("transport").is_none());
        for field in ["columns", "font_size", "encoding", "lang", "theme"] {
            assert!(
                value["view"].get(field).is_none(),
                "{field} should be omitted"
            );
        }

        let mut back: Config = toml::from_str(&text).unwrap();
        normalize_config(&mut back);
        assert_eq!(back, cfg);
    }

    #[test]
    fn compact_serialization_keeps_modified_builtins_and_custom_entries() {
        let mut cfg = Config::default();
        normalize_config(&mut cfg);
        cfg.platforms.get_mut("android").unwrap().commands[0].enabled = false;
        cfg.transports.get_mut("adb").unwrap().bin = "/opt/adb".into();
        let mut custom_platform = default_platforms()["android"].clone();
        custom_platform.name = "Custom".into();
        custom_platform.transport = "custom".into();
        cfg.platforms.insert("custom".into(), custom_platform);
        let mut custom_transport = default_transports()["adb"].clone();
        custom_transport.bin = "custom-tool".into();
        cfg.transports.insert("custom".into(), custom_transport);

        let text = to_toml(&cfg).unwrap();
        assert!(text.contains("[platform.android]"));
        assert!(text.contains("[transport.adb]"));
        assert!(text.contains("[platform.custom]"));
        assert!(text.contains("[transport.custom]"));
        assert!(!text.contains("[platform.harmonyos]"));
        assert!(!text.contains("[transport.hdc]"));

        let mut back: Config = toml::from_str(&text).unwrap();
        normalize_config(&mut back);
        assert!(!back.platforms["android"].commands[0].enabled);
        assert_eq!(back.transports["adb"].bin, "/opt/adb");
        assert_eq!(back.platforms["custom"].name, "Custom");
        assert_eq!(back.transports["custom"].bin, "custom-tool");
        assert_eq!(
            back.platforms["harmonyos"],
            default_platforms()["harmonyos"]
        );
        assert_eq!(back.transports["hdc"], default_transports()["hdc"]);
    }

    #[test]
    fn compact_serialization_skips_false_flags_and_empty_fields() {
        let mut cfg = Config::default();
        normalize_config(&mut cfg);
        cfg.filters.find = "needle".into();
        cfg.filters.find_on = false;
        cfg.view.font_size = 18.0;

        let text = to_toml(&cfg).unwrap();
        assert!(text.contains("find = \"needle\""));
        assert!(text.contains("font_size = 18.0"));
        assert!(!text.contains("find_on"));
        assert!(!text.contains("remove_on"));
        assert!(!text.contains("highlight_on"));
        assert!(!text.contains("selected_device"));

        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.filters.find, "needle");
        assert!(!back.filters.find_on);
        assert_eq!(back.view.font_size, 18.0);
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
        cfg.filters.find_on = false;
        cfg.filters.highlight_on = true;
        cfg.device.selected_cmd = "logcat -b radio -v time".into();
        cfg.device.selected_device = "emulator-5554".into();

        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.view.hidden_columns, cfg.view.hidden_columns);
        assert!(!back.filters.find_on);
        assert!(back.filters.highlight_on);
        assert_eq!(back.device.selected_cmd, "logcat -b radio -v time");
        assert_eq!(back.device.selected_device, "emulator-5554");
    }

    #[test]
    fn config_missing_optional_fields_uses_defaults() {
        // Omitted filter flags default to disabled.
        let cfg: Config = toml::from_str("[filters]\nfind = \"hello\"\n").unwrap();
        assert_eq!(cfg.filters.find, "hello");
        assert!(!cfg.filters.find_on);
        assert!(cfg.view.hidden_columns.is_empty());
        assert_eq!(cfg.device.selected_cmd, "");
    }

    #[test]
    fn removed_legacy_fields_are_ignored_and_not_serialized() {
        let mut cfg: Config = toml::from_str(
            r#"
            [view]
            columns_visible = [true, true, true, true, false, true, true, false, true, true]

            [device]
            adb_commands = ["logcat -v threadtime"]
            hdc_commands = ["hilog"]
            adb_path = "/legacy/adb"
            hdc_path = "/legacy/hdc"
            "#,
        )
        .unwrap();
        assert!(cfg.view.hidden_columns.is_empty());
        assert!(cfg.transports.is_empty());
        assert!(cfg.platforms.is_empty());

        normalize_config(&mut cfg);
        assert_eq!(cfg.transports, default_transports());
        assert_eq!(cfg.platforms, default_platforms());

        let encoded = toml::to_string_pretty(&cfg).unwrap();
        for removed in [
            "columns_visible",
            "adb_commands",
            "hdc_commands",
            "adb_path",
            "hdc_path",
        ] {
            assert!(!encoded.contains(removed), "{removed} must not be saved");
        }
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
        assert!(matches!(
            load_config_file(&path),
            ConfigFile::Recovered(_, _)
        ));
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
        // place so the recovered settings survive the next launch.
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
        // Syntactically valid TOML, but `selected_device` has the wrong type, so
        // only `[device]` is discarded. (A *syntax* error anywhere makes
        // `recover_config` bail to defaults wholesale — see line 377.)
        std::fs::write(
            &path,
            "[view]\nfont_size = 16.0\ntheme = \"dark\"\n\n[device]\nselected_device = 42\n",
        )
        .unwrap();

        let recovered = match load_config_file(&path) {
            ConfigFile::Recovered(cfg, _) => cfg,
            other => panic!(
                "expected Recovered, got {:?}",
                std::mem::discriminant(&other)
            ),
        };
        assert_eq!(recovered.view.font_size, 16.0);
        assert_eq!(recovered.view.theme, Theme::Dark);

        // Those sections must survive a restart without any further save.
        let reloaded = match load_config_file(&path) {
            ConfigFile::Loaded(cfg) => cfg,
            _ => panic!("the written-back config must parse cleanly"),
        };
        assert_eq!(reloaded.view.font_size, 16.0);
        assert_eq!(reloaded.view.theme, Theme::Dark);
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

        // Columns: "line" dropped, finite overrides clamped, non-finite and
        // default-valued entries removed so they fall back to defaults.
        let mut view = defaults.clone();
        view.columns.insert("line".into(), 80.0);
        view.columns.insert("pid".into(), -5.0);
        view.columns.insert("date".into(), 1.0e9);
        view.columns.insert("time".into(), f32::NAN);
        view.columns
            .insert("tag".into(), default_column_width("tag"));
        sanitize_view(&mut view);
        assert!(!view.columns.contains_key("line"));
        assert_eq!(view.columns["pid"], 0.0);
        assert_eq!(view.columns["date"], MAX_COLUMN_WIDTH);
        assert!(!view.columns.contains_key("time"));
        assert!(!view.columns.contains_key("tag"));

        // A valid config with non-default overrides must pass through untouched.
        let mut view = defaults.clone();
        view.columns.insert("message".into(), 720.0);
        sanitize_view(&mut view);
        assert_eq!(view.font_size, defaults.font_size);
        assert_eq!(view.columns.get("message"), Some(&720.0));
        assert_eq!(view.columns.len(), 1);
    }

    #[test]
    fn typed_view_strings_round_trip_and_reject_unknown_values() {
        let cfg: Config = toml::from_str(
            r#"
                [view]
                lang = "zh"
                theme = "dark"
                encoding = "local"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.view.lang, Language::Zh);
        assert_eq!(cfg.view.theme, Theme::Dark);
        assert_eq!(cfg.view.encoding, crate::model::EncodingChoice::Local);

        let serialized = toml::to_string_pretty(&cfg).unwrap();
        assert!(serialized.contains(r#"lang = "zh""#));
        assert!(serialized.contains(r#"theme = "dark""#));
        assert!(serialized.contains(r#"encoding = "local""#));
        let round_trip: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(round_trip.view, cfg.view);

        for invalid in [
            r#"[view]
lang = "klingon""#,
            r#"[view]
theme = "sepia""#,
            r#"[view]
encoding = "ascii""#,
        ] {
            assert!(toml::from_str::<Config>(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn named_column_widths_round_trip_and_accept_legacy_arrays() {
        let named: Config = toml::from_str(
            r#"
                [view.columns]
                line = 90.0
                date = 50.0
                message = 155.0
                custom_field = 222.0
            "#,
        )
        .unwrap();
        assert_eq!(named.view.columns.get("message"), Some(&155.0));
        assert_eq!(named.view.columns.get("custom_field"), Some(&222.0));
        assert!(!named.view.columns.contains_key("line"));
        assert!(!named.view.columns.contains_key("date"));

        let serialized = to_toml(&named).unwrap();
        assert!(serialized.contains("[view.columns]"));
        assert!(!serialized.contains("date ="));
        assert!(!serialized.contains("bookmark ="));
        let round_trip: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(round_trip.view.columns, named.view.columns);

        // Legacy positional array with only `date` changed must persist only `date`.
        let positional: Config = toml::from_str(
            r#"
                [view]
                columns = [155.0, 75.0, 100.0, 20.0, 50.0, 50.0, 50.0, 100.0, 0.0, 600.0]
            "#,
        )
        .unwrap();
        assert_eq!(positional.view.columns.len(), 1);
        assert_eq!(positional.view.columns.get("date"), Some(&75.0));
        assert!(!positional.view.columns.contains_key("line"));
        let serialized = to_toml(&positional).unwrap();
        assert!(serialized.contains("[view.columns]"));
        assert!(serialized.contains("date = 75.0"));
        assert!(!serialized.contains("time ="));
        assert!(!serialized.contains("bookmark ="));
        assert!(!serialized.contains("columns = ["));

        // Default-only column overrides are stripped completely on save.
        let mut defaults_only = Config::default();
        defaults_only.view.columns.insert("date".into(), 50.0);
        defaults_only
            .view
            .columns
            .insert("custom".into(), DEFAULT_CUSTOM_COLUMN_WIDTH);
        let serialized = to_toml(&defaults_only).unwrap();
        assert!(!serialized.contains("columns"));
    }

    #[test]
    fn device_section_is_omitted_when_only_derived_transport_differs() {
        let mut cfg = Config::default();
        cfg.device.transport = "hdc".into();
        let text = to_toml(&cfg).unwrap();
        assert!(
            !text.contains("[device]"),
            "empty [device] section must not be emitted: {text}"
        );
    }

    #[test]
    fn dark_theme_uses_and_omits_dark_default_colors() {
        let cfg: Config = toml::from_str(
            r#"
                [view]
                theme = "dark"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.view.theme, Theme::Dark);
        assert_eq!(cfg.colors, ColorsConfig::dark_defaults());

        let text = to_toml(&cfg).unwrap();
        assert!(text.contains(r#"theme = "dark""#));
        assert!(
            !text.contains("[colors]"),
            "unchanged dark theme defaults must be omitted: {text}"
        );

        let partial: Config = toml::from_str(
            r#"
                [view]
                theme = "dark"
                [colors]
                level_e = "0x112233"
            "#,
        )
        .unwrap();
        assert_eq!(partial.colors.level_e, "0x112233");
        assert_eq!(
            partial.colors.level_v,
            ColorsConfig::dark_defaults().level_v
        );
        let partial_text = to_toml(&partial).unwrap();
        assert!(partial_text.contains(r#"level_e = "0x112233""#));
        assert!(!partial_text.contains("level_v"));
        let round_trip: Config = toml::from_str(&partial_text).unwrap();
        assert_eq!(round_trip.colors, partial.colors);
    }

    #[test]
    fn recover_config_preserves_valid_view_fields_when_one_enum_is_invalid() {
        let cfg = recover_config(
            r#"
                [view]
                platform = "harmonyos"
                font_size = 16.0
                font = "SarasaMonoSC-Regular"
                theme = "dark"
                encoding = "local"
                lang = "klingon"

                [view.columns]
                message = 720.0
            "#,
        );
        assert_eq!(cfg.view.platform, "harmonyos");
        assert_eq!(cfg.view.font_size, 16.0);
        assert_eq!(cfg.view.font, "SarasaMonoSC-Regular");
        assert_eq!(cfg.view.theme, Theme::Dark);
        assert_eq!(cfg.view.encoding, crate::model::EncodingChoice::Local);
        assert_eq!(cfg.view.lang, Language::Auto);
        assert_eq!(cfg.view.columns.get("message"), Some(&720.0));
        assert_eq!(cfg.colors, ColorsConfig::dark_defaults());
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
