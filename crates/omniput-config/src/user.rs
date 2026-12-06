//! User-authored `.ctmt` configuration (`config.ctmt`).
//!
//! Read and hot-reloaded by `omniput-core`, and updated atomically when a
//! client explicitly requests persistence (for example `omniput pointer speed
//! <pc> <factor|reset> --save`). Re-rendering from the parsed [`UserConfig`]
//! does not preserve comments.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use cotomet::Value;
use directories::ProjectDirs;
use omniput_proto::{KeyCode, validate_module_name};
use serde::{Deserialize, Serialize};

use crate::{Chord, ConfigError, KeyName, atomic_write_file};

/// Top-level keys reserved for core user configuration (`config.ctmt`).
pub const CORE_CONFIG_KEYS: &[&str] = &[
    "device_name",
    "listen_addr",
    "hotkeys",
    "emergency",
    "pointer",
    "rule_files",
];

/// Returns `true` if `key` is a built-in core configuration field rather than
/// a module section name.
#[must_use]
pub fn is_core_config_key(key: &str) -> bool {
    CORE_CONFIG_KEYS.contains(&key)
}

const USER_CONFIG_FILE_NAME: &str = "config.ctmt";

/// Returns the OS-appropriate per-user path for `config.ctmt`:
/// - Linux / Unix: `$XDG_CONFIG_HOME/omniput/config.ctmt` (`~/.config/omniput/config.ctmt`)
/// - Windows: `%APPDATA%\omniput\config\config.ctmt`
pub fn default_user_config_path() -> Result<PathBuf, ConfigError> {
    let proj = ProjectDirs::from("", "", "omniput").ok_or_else(|| ConfigError::Validation {
        file: None,
        rule: "config_dir".to_string(),
        message: "could not determine per-user config directory".to_string(),
    })?;
    Ok(proj.config_dir().join(USER_CONFIG_FILE_NAME))
}

/// Returns a sensible fallback local PC name from the environment or `/etc/hostname`.
#[must_use]
pub fn default_device_name() -> String {
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    if let Ok(name) = std::env::var("COMPUTERNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    if let Ok(name) = fs::read_to_string("/etc/hostname")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    "omniput".to_string()
}

/// Configurable focus-switching hotkeys (map syntax using canonical key names).
///
/// Defaults from `tmtroot/architecture.tmt`:
/// - `switch_left`: `Super + Alt + Left` (`LeftMeta`, `LeftAlt`, `Left`)
/// - `switch_right`: `Super + Alt + Right` (`LeftMeta`, `LeftAlt`, `Right`)
/// - `home`: `Super + Alt + Home` (`LeftMeta`, `LeftAlt`, `Home`)
/// - `switch_up` / `switch_down`: optional (disabled unless set)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HotkeyConfig {
    pub switch_left: Chord,
    pub switch_right: Chord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_up: Option<Chord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_down: Option<Chord>,
    pub home: Chord,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            switch_left: Chord(vec![
                KeyName(KeyCode::LEFT_META),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::LEFT),
            ]),
            switch_right: Chord(vec![
                KeyName(KeyCode::LEFT_META),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::RIGHT),
            ]),
            switch_up: None,
            switch_down: None,
            home: Chord(vec![
                KeyName(KeyCode::LEFT_META),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::HOME),
            ]),
        }
    }
}

/// Default total window in milliseconds for repeated emergency key presses.
pub const DEFAULT_EMERGENCY_WINDOW_MS: u64 = 600;

/// Maximum configurable press count for the keyboard emergency escape.
pub const MAX_EMERGENCY_COUNT: u32 = 16;

/// Configurable keyboard emergency escape (`config.ctmt`).
///
/// Defaults to pressing `Esc` 3 times within 600 ms total (presses only).
/// Evaluated on raw input before any remap stage runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmergencyConfig {
    /// Canonical key name (never a numeric keycode).
    pub key: KeyName,
    /// Number of presses required within `window_ms` (`1..=16`, default `3`).
    pub count: u32,
    /// Total time window in milliseconds from the first press to the `count`-th press (default `600`).
    pub window_ms: u64,
}

impl Default for EmergencyConfig {
    fn default() -> Self {
        Self {
            key: KeyName(KeyCode::ESC),
            count: 3,
            window_ms: DEFAULT_EMERGENCY_WINDOW_MS,
        }
    }
}

/// Default pointer speed multiplier for any target PC not listed in `pointer.speed`.
pub const DEFAULT_POINTER_SPEED_FACTOR: f64 = 1.0;

/// Maximum allowed per-target pointer speed multiplier.
pub const MAX_POINTER_SPEED_FACTOR: f64 = 20.0;

/// Configurable per-target pointer speed multipliers (`config.ctmt`).
///
/// Keys are target PC names and values are strictly positive, finite multipliers
/// in `(0.0, MAX_POINTER_SPEED_FACTOR]` (`20.0`). Any unlisted PC defaults to `1.0`
/// (unmodified relative motion).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PointerConfig {
    /// Per-target speed multiplier keyed by target PC name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub speed: BTreeMap<String, f64>,
}

impl PointerConfig {
    /// Returns `true` when no pointer settings are customized.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.speed.is_empty()
    }

    /// Sets the configured multiplier for `pc_name`, replacing any existing
    /// case-insensitive entry so canonical casing is used without duplicates.
    pub fn set_speed(&mut self, pc_name: &str, factor: f64) -> Result<(), ConfigError> {
        let trimmed = pc_name.trim();
        if trimmed.is_empty() || trimmed != pc_name {
            return Err(ConfigError::Validation {
                file: None,
                rule: "pointer.speed".to_string(),
                message: format!(
                    "target PC name `{pc_name}` in pointer.speed must be non-empty without surrounding whitespace"
                ),
            });
        }
        validate_pointer_speed_factor(factor).map_err(|msg| ConfigError::Validation {
            file: None,
            rule: "pointer.speed".to_string(),
            message: format!("invalid factor for `{pc_name}`: {msg}"),
        })?;
        self.remove_speed(pc_name);
        self.speed.insert(pc_name.to_string(), factor);
        Ok(())
    }

    /// Removes any configured multiplier matching `pc_name` (exact or ASCII
    /// case-insensitive). Returns `true` if at least one entry was removed.
    pub fn remove_speed(&mut self, pc_name: &str) -> bool {
        let keys: Vec<String> = self
            .speed
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(pc_name))
            .cloned()
            .collect();
        let removed = !keys.is_empty();
        for k in keys {
            self.speed.remove(&k);
        }
        removed
    }

    /// Returns the configured multiplier for `pc_name`, if explicitly listed.
    ///
    /// Matches exact PC name first, then falls back to ASCII case-insensitive
    /// lookup.
    #[must_use]
    pub fn speed_for(&self, pc_name: &str) -> Option<f64> {
        if let Some(&v) = self.speed.get(pc_name) {
            return Some(v);
        }
        self.speed
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(pc_name))
            .map(|(_, &v)| v)
    }

    /// Returns the effective configured multiplier for `pc_name` (`1.0` if unlisted).
    #[must_use]
    pub fn effective_speed_for(&self, pc_name: &str) -> f64 {
        self.speed_for(pc_name)
            .unwrap_or(DEFAULT_POINTER_SPEED_FACTOR)
    }
}

/// Validates a per-target pointer speed multiplier (finite, `> 0.0`, `<= 20.0`).
pub fn validate_pointer_speed_factor(factor: f64) -> Result<(), String> {
    if !factor.is_finite() {
        return Err("pointer speed factor must be finite".to_string());
    }
    if factor <= 0.0 {
        return Err(format!(
            "pointer speed factor must be greater than 0 (got {factor})"
        ));
    }
    if factor > MAX_POINTER_SPEED_FACTOR {
        return Err(format!(
            "pointer speed factor must be <= {MAX_POINTER_SPEED_FACTOR} (got {factor})"
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct PointerSnippet {
    pointer: PointerConfig,
}

/// Renders a ready-to-paste `config.ctmt` snippet for `pointer.speed.<pc_name>`.
#[must_use]
pub fn format_pointer_speed_snippet(pc_name: &str, factor: f64) -> String {
    let mut speed = BTreeMap::new();
    speed.insert(pc_name.to_string(), factor);
    let snippet = PointerSnippet {
        pointer: PointerConfig { speed },
    };
    match cotomet::to_string(&snippet) {
        Ok(s) => s.trim_end().to_string(),
        Err(_) => format!("pointer: (\n  speed: (\n    {pc_name:?}: {factor}\n  )\n)"),
    }
}

fn is_default_hotkeys(h: &HotkeyConfig) -> bool {
    *h == HotkeyConfig::default()
}

fn is_default_emergency(e: &EmergencyConfig) -> bool {
    *e == EmergencyConfig::default()
}

/// User-authored omniput configuration (`config.ctmt`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserConfig {
    /// Display name for this PC (defaults to the OS hostname if omitted).
    pub device_name: Option<String>,
    /// UDP listen address (`ip:port`, defaults to `0.0.0.0:24950`).
    pub listen_addr: Option<String>,
    /// Focus-switching hotkeys.
    pub hotkeys: HotkeyConfig,
    /// Keyboard emergency escape (`Esc` x3 by default).
    pub emergency: EmergencyConfig,
    /// Per-target pointer preferences (such as speed multipliers).
    pub pointer: PointerConfig,
    /// Paths to remap rule `.ctmt` files (relative paths resolve against the
    /// directory containing `config.ctmt`).
    pub rule_files: Vec<PathBuf>,
    /// Opaque top-level sections owned by external modules, keyed by module name.
    pub modules: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CoreUserFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_addr: Option<String>,
    #[serde(skip_serializing_if = "is_default_hotkeys")]
    hotkeys: HotkeyConfig,
    #[serde(skip_serializing_if = "is_default_emergency")]
    emergency: EmergencyConfig,
    #[serde(skip_serializing_if = "PointerConfig::is_empty")]
    pointer: PointerConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rule_files: Vec<PathBuf>,
}

impl From<&UserConfig> for CoreUserFields {
    fn from(cfg: &UserConfig) -> Self {
        Self {
            device_name: cfg.device_name.clone(),
            listen_addr: cfg.listen_addr.clone(),
            hotkeys: cfg.hotkeys.clone(),
            emergency: cfg.emergency.clone(),
            pointer: cfg.pointer.clone(),
            rule_files: cfg.rule_files.clone(),
        }
    }
}

impl UserConfig {
    /// Returns the configured device name, or falls back to [`default_device_name`].
    #[must_use]
    pub fn effective_device_name(&self) -> String {
        self.device_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(default_device_name)
    }

    /// Parses [`UserConfig::listen_addr`] if present.
    pub fn parsed_listen_addr(&self) -> Result<Option<SocketAddr>, ConfigError> {
        self.listen_addr
            .as_deref()
            .map(|s| {
                s.parse::<SocketAddr>()
                    .map_err(|err| ConfigError::Validation {
                        file: None,
                        rule: "listen_addr".to_string(),
                        message: format!("invalid socket address `{s}`: {err}"),
                    })
            })
            .transpose()
    }

    /// Resolves [`UserConfig::rule_files`] relative to `config_path`'s parent directory.
    #[must_use]
    pub fn resolved_rule_files(&self, config_path: &Path) -> Vec<PathBuf> {
        let base = config_path.parent();
        self.rule_files
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else if let Some(dir) = base {
                    dir.join(p)
                } else {
                    p.clone()
                }
            })
            .collect()
    }

    /// Returns the effective list of rule file paths to load and watch.
    ///
    /// When [`UserConfig::rule_files`] is non-empty, those entries are resolved
    /// against `config_path`'s directory. When `rule_files` is empty and
    /// `config_path` is available, returns the default sibling `rules.ctmt`
    /// path so users can manage remap rules without hand-editing `config.ctmt`.
    #[must_use]
    pub fn effective_rule_files(&self, config_path: Option<&Path>) -> Vec<PathBuf> {
        if !self.rule_files.is_empty() {
            return match config_path {
                Some(cp) => self.resolved_rule_files(cp),
                None => self.rule_files.clone(),
            };
        }
        config_path
            .map(crate::default_rules_path)
            .into_iter()
            .collect()
    }

    /// Resolves the primary writable rule file path for programmatic edits
    /// (such as the GUI or local IPC `SetRemapRules`).
    ///
    /// - When [`UserConfig::rule_files`] has entries, returns the last
    ///   (highest-precedence) resolved rule file path.
    /// - When [`UserConfig::rule_files`] is empty, returns the sibling
    ///   `rules.ctmt` next to `config_path` (if `config_path` is available).
    #[must_use]
    pub fn primary_rules_path(&self, config_path: Option<&Path>) -> Option<PathBuf> {
        if !self.rule_files.is_empty() {
            let resolved = match config_path {
                Some(cp) => self.resolved_rule_files(cp),
                None => self.rule_files.clone(),
            };
            return resolved.into_iter().last();
        }
        config_path.map(crate::default_rules_path)
    }

    /// Loads `path` if it exists, returning `Ok(None)` when the file is absent.
    pub fn load_optional(path: &Path) -> Result<Option<Self>, ConfigError> {
        match fs::read_to_string(path) {
            Ok(src) => parse_user_config(Some(path), &src).map(Some),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(ConfigError::Io {
                file: Some(path.to_path_buf()),
                message: format!("failed to read config file: {err}"),
            }),
        }
    }

    /// Validates, renders, round-trip checks, and atomically writes `self` to
    /// `path` (creating parent directories if needed).
    ///
    /// Invalid configs are rejected before any filesystem write occurs.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let rendered = render_user_config(self)?;
        atomic_write_file(path, rendered.as_bytes(), USER_CONFIG_FILE_NAME, None, None).map_err(
            |err| ConfigError::Io {
                file: Some(path.to_path_buf()),
                message: format!("failed to write config file: {err}"),
            },
        )
    }
}

/// Distinguishes whether a configuration layer is a read-only base layer or
/// the writable top layer (`config.ctmt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    Base,
    Top,
}

/// Provenance of an effective configuration value after merging layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ValueOrigin {
    /// Built-in default (no layer set the field or key).
    #[default]
    Default,
    /// Provided by a read-only `--base-config` layer at the given path.
    Base(PathBuf),
    /// Provided by the writable top `config.ctmt` layer at the given path (or
    /// `None` when merged from in-memory layers without a path).
    Top(Option<PathBuf>),
}

impl ValueOrigin {
    /// Returns the file path associated with this origin, if any.
    #[must_use]
    pub fn file_path(&self) -> Option<&Path> {
        match self {
            Self::Default => None,
            Self::Base(p) => Some(p.as_path()),
            Self::Top(p) => p.as_deref(),
        }
    }

    fn from_layer(kind: LayerKind, path: Option<&Path>) -> Self {
        match kind {
            LayerKind::Base => Self::Base(path.map(Path::to_path_buf).unwrap_or_default()),
            LayerKind::Top => Self::Top(path.map(Path::to_path_buf)),
        }
    }
}

/// Per-field provenance for [`HotkeyConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyProvenance {
    pub switch_left: ValueOrigin,
    pub switch_right: ValueOrigin,
    pub switch_up: ValueOrigin,
    pub switch_down: ValueOrigin,
    pub home: ValueOrigin,
}

/// Per-field provenance for [`EmergencyConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmergencyProvenance {
    pub key: ValueOrigin,
    pub count: ValueOrigin,
    pub window_ms: ValueOrigin,
}

/// One layer's contribution to a module configuration section (lowest to highest).
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleSectionLayer {
    pub origin: ValueOrigin,
    pub value: Value,
}

/// Provenance for every effective field in a merged [`UserConfig`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserConfigProvenance {
    pub device_name: ValueOrigin,
    pub listen_addr: ValueOrigin,
    pub hotkeys: HotkeyProvenance,
    pub emergency: EmergencyProvenance,
    /// Provenance per canonical PC name key in `UserConfig::pointer.speed`.
    pub pointer_speed: BTreeMap<String, ValueOrigin>,
    /// Ordered, deduplicated layer origins that contributed entries to `rule_files`.
    pub rule_files_layers: Vec<ValueOrigin>,
    /// Contributing layers (lowest priority first) for each module section.
    pub modules: BTreeMap<String, Vec<ModuleSectionLayer>>,
}

impl UserConfigProvenance {
    /// Returns the provenance for `pc_name` in `pointer.speed` (exact match
    /// first, then ASCII case-insensitive fallback, else [`ValueOrigin::Default`]).
    #[must_use]
    pub fn pointer_speed_origin(&self, pc_name: &str) -> &ValueOrigin {
        if let Some(orig) = self.pointer_speed.get(pc_name) {
            return orig;
        }
        self.pointer_speed
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(pc_name))
            .map_or(&ValueOrigin::Default, |(_, orig)| orig)
    }
}

/// Effective merged configuration along with per-field provenance.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MergedUserConfig {
    pub config: UserConfig,
    pub provenance: UserConfigProvenance,
}

/// Partial (unset-aware) focus-switching hotkeys parsed from a single layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PartialHotkeyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_left: Option<Chord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_right: Option<Chord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_up: Option<Chord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_down: Option<Chord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<Chord>,
}

impl PartialHotkeyConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.switch_left.is_none()
            && self.switch_right.is_none()
            && self.switch_up.is_none()
            && self.switch_down.is_none()
            && self.home.is_none()
    }
}

/// Partial (unset-aware) keyboard emergency escape parsed from a single layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PartialEmergencyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<u64>,
}

impl PartialEmergencyConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.key.is_none() && self.count.is_none() && self.window_ms.is_none()
    }
}

/// Partial (unset-aware) pointer configuration parsed from a single layer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PartialPointerConfig {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub speed: BTreeMap<String, f64>,
}

impl PartialPointerConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.speed.is_empty()
    }

    /// Sets the multiplier for `pc_name` in this layer, replacing any existing
    /// case-insensitive key without creating duplicates.
    pub fn set_speed(&mut self, pc_name: &str, factor: f64) -> Result<(), ConfigError> {
        let mut tmp = PointerConfig {
            speed: std::mem::take(&mut self.speed),
        };
        let res = tmp.set_speed(pc_name, factor);
        self.speed = tmp.speed;
        res
    }

    /// Removes any multiplier matching `pc_name` (exact or ASCII case-insensitive).
    pub fn remove_speed(&mut self, pc_name: &str) -> bool {
        let mut tmp = PointerConfig {
            speed: std::mem::take(&mut self.speed),
        };
        let removed = tmp.remove_speed(pc_name);
        self.speed = tmp.speed;
        removed
    }
}

fn is_none_or_empty_hotkeys(v: &Option<PartialHotkeyConfig>) -> bool {
    v.as_ref().is_none_or(PartialHotkeyConfig::is_empty)
}

fn is_none_or_empty_emergency(v: &Option<PartialEmergencyConfig>) -> bool {
    v.as_ref().is_none_or(PartialEmergencyConfig::is_empty)
}

fn is_none_or_empty_pointer(v: &Option<PartialPointerConfig>) -> bool {
    v.as_ref().is_none_or(PartialPointerConfig::is_empty)
}

/// Partial (unset-aware) representation of a single user config layer.
///
/// Every field distinguishes "not set" (`None`) from "explicitly set to the
/// default value" (`Some(default)`), enabling accurate layer merging and
/// non-destructive top-layer `--save` updates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartialUserConfig {
    pub device_name: Option<String>,
    pub listen_addr: Option<String>,
    pub hotkeys: Option<PartialHotkeyConfig>,
    pub emergency: Option<PartialEmergencyConfig>,
    pub pointer: Option<PartialPointerConfig>,
    pub rule_files: Option<Vec<PathBuf>>,
    /// Opaque top-level sections owned by external modules, keyed by module name.
    pub modules: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialCoreUserFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_addr: Option<String>,
    #[serde(skip_serializing_if = "is_none_or_empty_hotkeys")]
    hotkeys: Option<PartialHotkeyConfig>,
    #[serde(skip_serializing_if = "is_none_or_empty_emergency")]
    emergency: Option<PartialEmergencyConfig>,
    #[serde(skip_serializing_if = "is_none_or_empty_pointer")]
    pointer: Option<PartialPointerConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_files: Option<Vec<PathBuf>>,
}

impl From<&PartialUserConfig> for PartialCoreUserFields {
    fn from(cfg: &PartialUserConfig) -> Self {
        Self {
            device_name: cfg.device_name.clone(),
            listen_addr: cfg.listen_addr.clone(),
            hotkeys: cfg.hotkeys.clone(),
            emergency: cfg.emergency.clone(),
            pointer: cfg.pointer.clone(),
            rule_files: cfg.rule_files.clone(),
        }
    }
}

impl PartialUserConfig {
    /// Normalizes empty sub-blocks (`hotkeys: ()`, `emergency: ()`, `pointer: ()`)
    /// to `None` so serialization and equality remain canonical.
    pub fn normalize_empty_sections(&mut self) {
        if self
            .hotkeys
            .as_ref()
            .is_some_and(PartialHotkeyConfig::is_empty)
        {
            self.hotkeys = None;
        }
        if self
            .emergency
            .as_ref()
            .is_some_and(PartialEmergencyConfig::is_empty)
        {
            self.emergency = None;
        }
        if self
            .pointer
            .as_ref()
            .is_some_and(PartialPointerConfig::is_empty)
        {
            self.pointer = None;
        }
    }

    /// Sets `pointer.speed.<pc_name>` in this layer.
    pub fn set_pointer_speed(&mut self, pc_name: &str, factor: f64) -> Result<(), ConfigError> {
        let ptr = self
            .pointer
            .get_or_insert_with(PartialPointerConfig::default);
        ptr.set_speed(pc_name, factor)
    }

    /// Removes `pointer.speed.<pc_name>` from this layer and drops empty
    /// `pointer` / `speed` blocks.
    pub fn remove_pointer_speed(&mut self, pc_name: &str) -> bool {
        let Some(ptr) = self.pointer.as_mut() else {
            return false;
        };
        let removed = ptr.remove_speed(pc_name);
        if ptr.is_empty() {
            self.pointer = None;
        }
        removed
    }

    /// Sets or removes an opaque top-level module section (`<module_name>: <raw_cotomet>`).
    ///
    /// Passing an empty/whitespace-only `raw_cotomet` removes the section from
    /// this layer.
    pub fn set_module_section(
        &mut self,
        module_name: &str,
        raw_cotomet: &str,
    ) -> Result<(), ConfigError> {
        if let Err(err) = validate_module_name(module_name) {
            return Err(ConfigError::Validation {
                file: None,
                rule: "module".to_string(),
                message: err.to_string(),
            });
        }
        if is_core_config_key(module_name) {
            return Err(ConfigError::Validation {
                file: None,
                rule: "module".to_string(),
                message: format!("'{module_name}' is a reserved core config key"),
            });
        }
        let trimmed = raw_cotomet.trim();
        if trimmed.is_empty() {
            self.modules.remove(module_name);
            return Ok(());
        }
        let snippet = format!("{module_name}: {trimmed}\n");
        let mut parsed = parse_partial_user_config(None, &snippet)?;
        match parsed.modules.remove(module_name) {
            Some(val) => {
                self.modules.insert(module_name.to_string(), val);
                Ok(())
            }
            None => Err(ConfigError::Validation {
                file: None,
                rule: "module".to_string(),
                message: format!("failed to parse section for module '{module_name}'"),
            }),
        }
    }

    /// Loads `path` as a partial layer if it exists, returning `Ok(None)` when absent.
    pub fn load_optional(path: &Path) -> Result<Option<Self>, ConfigError> {
        match fs::read_to_string(path) {
            Ok(src) => parse_partial_user_config(Some(path), &src).map(Some),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(ConfigError::Io {
                file: Some(path.to_path_buf()),
                message: format!("failed to read config file: {err}"),
            }),
        }
    }

    /// Loads `path` as a required partial layer (used for `--base-config` files).
    pub fn load_required(path: &Path) -> Result<Self, ConfigError> {
        let src = fs::read_to_string(path).map_err(|err| ConfigError::Io {
            file: Some(path.to_path_buf()),
            message: if err.kind() == std::io::ErrorKind::NotFound {
                "base config file does not exist".to_string()
            } else {
                format!("failed to read base config file: {err}")
            },
        })?;
        parse_partial_user_config(Some(path), &src)
    }

    /// Renders and atomically writes `self` to `path` (creating parent directories
    /// if needed) after verifying round-trip parsing.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let rendered = render_partial_user_config(self)?;
        atomic_write_file(path, rendered.as_bytes(), USER_CONFIG_FILE_NAME, None, None).map_err(
            |err| ConfigError::Io {
                file: Some(path.to_path_buf()),
                message: format!("failed to write config file: {err}"),
            },
        )
    }
}

/// Input layer passed to [`merge_user_config_layers`].
#[derive(Debug, Clone)]
pub struct ConfigLayerInput<'a> {
    pub partial: PartialUserConfig,
    pub kind: LayerKind,
    pub path: Option<&'a Path>,
}

fn map_cotomet_serde_error(file: Option<&Path>, err: cotomet::SerdeError) -> ConfigError {
    match err {
        cotomet::SerdeError::Syntax(syn) => ConfigError::Syntax {
            file: file.map(Path::to_path_buf),
            line: syn.line,
            column: syn.column,
            offset: syn.offset,
            message: syn.message,
        },
        cotomet::SerdeError::Data { message, path } => {
            let full_display = cotomet::SerdeError::Data {
                message: message.clone(),
                path: path.clone(),
            }
            .to_string();
            let key_path = if path.is_empty() {
                None
            } else {
                full_display
                    .strip_suffix(&format!(": {message}"))
                    .map(str::to_string)
            };
            ConfigError::Data {
                file: file.map(Path::to_path_buf),
                key_path,
                message,
            }
        }
    }
}

fn parse_top_level_with_modules<T: serde::de::DeserializeOwned>(
    file: Option<&Path>,
    src: &str,
) -> Result<(T, BTreeMap<String, Value>), ConfigError> {
    let parsed = cotomet::parse_file(src).map_err(|err| ConfigError::Syntax {
        file: file.map(Path::to_path_buf),
        line: err.line,
        column: err.column,
        offset: err.offset,
        message: err.message,
    })?;

    let Value::Tuple(mut root) = parsed.body else {
        return Err(ConfigError::Data {
            file: file.map(Path::to_path_buf),
            key_path: None,
            message: "top-level config must be a map of `key: value` entries".to_string(),
        });
    };

    let mut module_keys = Vec::new();
    for entry in root.entries() {
        let Some(name) = entry.name() else {
            return Err(ConfigError::Data {
                file: file.map(Path::to_path_buf),
                key_path: None,
                message: "top-level config must contain only named `key: value` entries"
                    .to_string(),
            });
        };
        if !is_core_config_key(name) {
            if let Err(err) = validate_module_name(name) {
                return Err(ConfigError::Data {
                    file: file.map(Path::to_path_buf),
                    key_path: Some(name.to_string()),
                    message: format!("unknown top-level key ({err})"),
                });
            }
            module_keys.push(name.to_string());
        }
    }

    let mut modules = BTreeMap::new();
    for name in module_keys {
        if let Some(val) = root.remove(&name) {
            modules.insert(name, val);
        }
    }

    let core: T = cotomet::from_value(Value::Tuple(root))
        .map_err(|err| map_cotomet_serde_error(file, err))?;
    Ok((core, modules))
}

fn render_top_level_with_modules<T: Serialize>(
    core: &T,
    modules: &BTreeMap<String, Value>,
) -> Result<String, ConfigError> {
    let core_val = cotomet::to_value(core).map_err(|err| ConfigError::Data {
        file: None,
        key_path: None,
        message: err.to_string(),
    })?;
    let mut tuple = match core_val {
        Value::Tuple(t) => t,
        other => {
            return Err(ConfigError::Data {
                file: None,
                key_path: None,
                message: format!("expected tuple from serialized config, got {other:?}"),
            });
        }
    };
    for (name, val) in modules {
        tuple.set(name, val.clone());
    }
    let mut rendered = cotomet::print_value(&Value::Tuple(tuple));
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// Renders a single module config section value as a standalone `.ctmt` snippet
/// (`<module_name>: <value>`).
#[must_use]
pub fn render_module_section_value(module_name: &str, value: &Value) -> String {
    let Value::Tuple(mut tuple) = Value::Tuple(Default::default()) else {
        unreachable!();
    };
    tuple.set(module_name, value.clone());
    cotomet::print_value(&Value::Tuple(tuple))
}

/// Parses a `.ctmt` snippet produced by [`render_module_section_value`] back
/// into the module's opaque [`cotomet::Value`].
pub fn parse_module_section_value(module_name: &str, ctmt: &str) -> Result<Value, ConfigError> {
    let parsed = cotomet::parse_file(ctmt).map_err(|err| ConfigError::Syntax {
        file: None,
        line: err.line,
        column: err.column,
        offset: err.offset,
        message: err.message,
    })?;
    let Value::Tuple(tuple) = parsed.body else {
        return Err(ConfigError::Data {
            file: None,
            key_path: Some(module_name.to_string()),
            message: "expected top-level tuple in module config snippet".to_string(),
        });
    };
    tuple
        .get(module_name)
        .cloned()
        .ok_or_else(|| ConfigError::Data {
            file: None,
            key_path: Some(module_name.to_string()),
            message: format!("missing module section `{module_name}`"),
        })
}

/// Merges two opaque cotomet values according to omniput layer rules:
/// - Records (tuples whose entries are all named) merge recursively per key.
/// - Scalars, lists (tuples with unnamed entries), and calls: the higher layer
///   (`upper`) wins.
#[must_use]
pub fn merge_cotomet_values(lower: Value, upper: Value) -> Value {
    match (lower, upper) {
        (Value::Tuple(mut lt), Value::Tuple(ut)) if lt.has_no_unnamed() && ut.has_no_unnamed() => {
            for (k, uv) in ut.into_named() {
                if let Some(slot) = lt.get_mut(&k) {
                    let prev = std::mem::replace(slot, Value::Tuple(Default::default()));
                    *slot = merge_cotomet_values(prev, uv);
                } else {
                    lt.set(&k, uv);
                }
            }
            Value::Tuple(lt)
        }
        (_, upper) => upper,
    }
}

/// Parses a single config layer into a [`PartialUserConfig`] without applying
/// defaults across omitted fields.
pub fn parse_partial_user_config(
    file: Option<&Path>,
    src: &str,
) -> Result<PartialUserConfig, ConfigError> {
    let (core, modules): (PartialCoreUserFields, BTreeMap<String, Value>) =
        parse_top_level_with_modules(file, src)?;
    let mut partial = PartialUserConfig {
        device_name: core.device_name,
        listen_addr: core.listen_addr,
        hotkeys: core.hotkeys,
        emergency: core.emergency,
        pointer: core.pointer,
        rule_files: core.rule_files,
        modules,
    };
    partial.normalize_empty_sections();
    Ok(partial)
}

/// Renders a [`PartialUserConfig`] to `.ctmt` and verifies that re-parsing it
/// yields an identical [`PartialUserConfig`].
pub fn render_partial_user_config(cfg: &PartialUserConfig) -> Result<String, ConfigError> {
    let mut normalized = cfg.clone();
    normalized.normalize_empty_sections();

    let out = if normalized == PartialUserConfig::default() {
        String::new()
    } else {
        let core = PartialCoreUserFields::from(&normalized);
        render_top_level_with_modules(&core, &normalized.modules)?
    };

    let reparsed = parse_partial_user_config(None, &out)?;
    if reparsed != normalized {
        return Err(ConfigError::Validation {
            file: None,
            rule: "round_trip".to_string(),
            message: "rendered PartialUserConfig did not round-trip identically".to_string(),
        });
    }
    Ok(out)
}

fn resolve_rule_file_for_layer(layer_path: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match layer_path.and_then(Path::parent) {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(path),
        _ => path.to_path_buf(),
    }
}

/// Merges an ordered slice of parsed layers (lowest priority first, highest
/// priority last), then validates and defaults once, returning the effective
/// [`UserConfig`] and per-field [`UserConfigProvenance`].
///
/// Merge rules:
/// - Scalar fields (`device_name`, `listen_addr`, each field of `hotkeys`, and
///   each field of `emergency`): the highest layer that sets the field wins.
/// - `pointer.speed`: merges per target PC key (ASCII case-insensitive match,
///   highest layer wins with its key casing).
/// - `rule_files`: concatenates in layer order (base first, then top),
///   resolving relative paths against each layer's own directory and
///   deduplicating while preserving first-seen order.
pub fn merge_user_config_layers(
    layers: &[ConfigLayerInput<'_>],
) -> Result<MergedUserConfig, ConfigError> {
    let mut device_name: Option<String> = None;
    let mut device_name_origin = ValueOrigin::Default;

    let mut listen_addr: Option<String> = None;
    let mut listen_addr_origin = ValueOrigin::Default;

    let default_hotkeys = HotkeyConfig::default();
    let mut switch_left: Option<Chord> = None;
    let mut switch_left_origin = ValueOrigin::Default;
    let mut switch_right: Option<Chord> = None;
    let mut switch_right_origin = ValueOrigin::Default;
    let mut switch_up: Option<Chord> = None;
    let mut switch_up_origin = ValueOrigin::Default;
    let mut switch_down: Option<Chord> = None;
    let mut switch_down_origin = ValueOrigin::Default;
    let mut home: Option<Chord> = None;
    let mut home_origin = ValueOrigin::Default;

    let default_emergency = EmergencyConfig::default();
    let mut emergency_key: Option<KeyName> = None;
    let mut emergency_key_origin = ValueOrigin::Default;
    let mut emergency_count: Option<u32> = None;
    let mut emergency_count_origin = ValueOrigin::Default;
    let mut emergency_window_ms: Option<u64> = None;
    let mut emergency_window_ms_origin = ValueOrigin::Default;

    let mut speed_map: BTreeMap<String, f64> = BTreeMap::new();
    let mut speed_origins: BTreeMap<String, ValueOrigin> = BTreeMap::new();

    let mut rule_files: Vec<PathBuf> = Vec::new();
    let mut seen_rule_files: HashSet<PathBuf> = HashSet::new();
    let mut rule_files_layers: Vec<ValueOrigin> = Vec::new();

    let mut modules: BTreeMap<String, Value> = BTreeMap::new();
    let mut module_layers: BTreeMap<String, Vec<ModuleSectionLayer>> = BTreeMap::new();

    for layer in layers {
        let origin = ValueOrigin::from_layer(layer.kind, layer.path);
        let p = &layer.partial;

        if let Some(name) = &p.device_name {
            device_name = Some(name.clone());
            device_name_origin = origin.clone();
        }
        if let Some(addr) = &p.listen_addr {
            listen_addr = Some(addr.clone());
            listen_addr_origin = origin.clone();
        }
        if let Some(hk) = &p.hotkeys {
            if let Some(c) = &hk.switch_left {
                switch_left = Some(c.clone());
                switch_left_origin = origin.clone();
            }
            if let Some(c) = &hk.switch_right {
                switch_right = Some(c.clone());
                switch_right_origin = origin.clone();
            }
            if let Some(c) = &hk.switch_up {
                switch_up = Some(c.clone());
                switch_up_origin = origin.clone();
            }
            if let Some(c) = &hk.switch_down {
                switch_down = Some(c.clone());
                switch_down_origin = origin.clone();
            }
            if let Some(c) = &hk.home {
                home = Some(c.clone());
                home_origin = origin.clone();
            }
        }
        if let Some(em) = &p.emergency {
            if let Some(k) = em.key {
                emergency_key = Some(k);
                emergency_key_origin = origin.clone();
            }
            if let Some(c) = em.count {
                emergency_count = Some(c);
                emergency_count_origin = origin.clone();
            }
            if let Some(w) = em.window_ms {
                emergency_window_ms = Some(w);
                emergency_window_ms_origin = origin.clone();
            }
        }
        if let Some(ptr) = &p.pointer {
            // Reject case-insensitive duplicates within a single layer.
            let mut layer_seen_names = HashSet::new();
            for (pc_name, &factor) in &ptr.speed {
                let lower = pc_name.to_ascii_lowercase();
                if !layer_seen_names.insert(lower) {
                    return Err(ConfigError::Validation {
                        file: layer.path.map(Path::to_path_buf),
                        rule: "pointer.speed".to_string(),
                        message: format!(
                            "duplicate target PC `{pc_name}` (case-insensitive) in pointer.speed"
                        ),
                    });
                }
                let existing_keys: Vec<String> = speed_map
                    .keys()
                    .filter(|k| k.eq_ignore_ascii_case(pc_name))
                    .cloned()
                    .collect();
                for old_k in existing_keys {
                    speed_map.remove(&old_k);
                    speed_origins.remove(&old_k);
                }
                speed_map.insert(pc_name.clone(), factor);
                speed_origins.insert(pc_name.clone(), origin.clone());
            }
        }
        if let Some(files) = &p.rule_files {
            let mut contributed = false;
            for path in files {
                if path.as_os_str().is_empty() {
                    return Err(ConfigError::Validation {
                        file: layer.path.map(Path::to_path_buf),
                        rule: "rule_files".to_string(),
                        message: "rule file path must not be empty".to_string(),
                    });
                }
                let resolved = resolve_rule_file_for_layer(layer.path, path);
                if seen_rule_files.insert(resolved.clone()) {
                    rule_files.push(resolved);
                    contributed = true;
                }
            }
            if contributed {
                rule_files_layers.push(origin.clone());
            }
        }
        for (mod_name, mod_val) in &p.modules {
            module_layers
                .entry(mod_name.clone())
                .or_default()
                .push(ModuleSectionLayer {
                    origin: origin.clone(),
                    value: mod_val.clone(),
                });
            match modules.remove(mod_name) {
                Some(prev) => {
                    modules.insert(
                        mod_name.clone(),
                        merge_cotomet_values(prev, mod_val.clone()),
                    );
                }
                None => {
                    modules.insert(mod_name.clone(), mod_val.clone());
                }
            }
        }
    }

    let config = UserConfig {
        device_name,
        listen_addr,
        hotkeys: HotkeyConfig {
            switch_left: switch_left.unwrap_or(default_hotkeys.switch_left),
            switch_right: switch_right.unwrap_or(default_hotkeys.switch_right),
            switch_up,
            switch_down,
            home: home.unwrap_or(default_hotkeys.home),
        },
        emergency: EmergencyConfig {
            key: emergency_key.unwrap_or(default_emergency.key),
            count: emergency_count.unwrap_or(default_emergency.count),
            window_ms: emergency_window_ms.unwrap_or(default_emergency.window_ms),
        },
        pointer: PointerConfig { speed: speed_map },
        rule_files,
        modules,
    };

    let provenance = UserConfigProvenance {
        device_name: device_name_origin,
        listen_addr: listen_addr_origin,
        hotkeys: HotkeyProvenance {
            switch_left: switch_left_origin,
            switch_right: switch_right_origin,
            switch_up: switch_up_origin,
            switch_down: switch_down_origin,
            home: home_origin,
        },
        emergency: EmergencyProvenance {
            key: emergency_key_origin,
            count: emergency_count_origin,
            window_ms: emergency_window_ms_origin,
        },
        pointer_speed: speed_origins,
        rule_files_layers,
        modules: module_layers,
    };

    validate_merged_user_config(&config, &provenance)?;
    Ok(MergedUserConfig { config, provenance })
}

/// Loads zero or more required base config files in order followed by an
/// optional writable top `config.ctmt` file, merges them, and validates once.
pub fn load_layered_user_config(
    base_paths: &[PathBuf],
    top_path: Option<&Path>,
) -> Result<MergedUserConfig, ConfigError> {
    let mut loaded: Vec<(PartialUserConfig, LayerKind, Option<&Path>)> =
        Vec::with_capacity(base_paths.len() + 1);
    for base in base_paths {
        let partial = PartialUserConfig::load_required(base)?;
        loaded.push((partial, LayerKind::Base, Some(base.as_path())));
    }
    if let Some(top) = top_path
        && let Some(partial) = PartialUserConfig::load_optional(top)?
    {
        loaded.push((partial, LayerKind::Top, Some(top)));
    }
    let inputs: Vec<ConfigLayerInput<'_>> = loaded
        .iter()
        .map(|(partial, kind, path)| ConfigLayerInput {
            partial: partial.clone(),
            kind: *kind,
            path: *path,
        })
        .collect();
    merge_user_config_layers(&inputs)
}

/// Validates and renders `cfg` to `.ctmt`, verifying that parsing the rendered
/// output produces an identical [`UserConfig`].
pub fn render_user_config(cfg: &UserConfig) -> Result<String, ConfigError> {
    validate_user_config(None, cfg)?;
    let out = if *cfg == UserConfig::default() {
        String::new()
    } else {
        let core = CoreUserFields::from(cfg);
        render_top_level_with_modules(&core, &cfg.modules)?
    };

    let reparsed = parse_user_config(None, &out)?;
    if reparsed != *cfg {
        return Err(ConfigError::Validation {
            file: None,
            rule: "round_trip".to_string(),
            message: "rendered UserConfig did not round-trip identically".to_string(),
        });
    }
    Ok(out)
}

/// Parses and validates a user-authored `config.ctmt` document.
pub fn parse_user_config(file: Option<&Path>, src: &str) -> Result<UserConfig, ConfigError> {
    let (core, modules): (CoreUserFields, BTreeMap<String, Value>) =
        parse_top_level_with_modules(file, src)?;
    let cfg = UserConfig {
        device_name: core.device_name,
        listen_addr: core.listen_addr,
        hotkeys: core.hotkeys,
        emergency: core.emergency,
        pointer: core.pointer,
        rule_files: core.rule_files,
        modules,
    };
    validate_user_config(file, &cfg)?;
    Ok(cfg)
}

fn validate_merged_user_config(
    cfg: &UserConfig,
    provenance: &UserConfigProvenance,
) -> Result<(), ConfigError> {
    validate_user_config_inner(None, Some(provenance), cfg)
}

fn validate_user_config(file: Option<&Path>, cfg: &UserConfig) -> Result<(), ConfigError> {
    validate_user_config_inner(file, None, cfg)
}

fn validate_user_config_inner(
    fallback_file: Option<&Path>,
    provenance: Option<&UserConfigProvenance>,
    cfg: &UserConfig,
) -> Result<(), ConfigError> {
    let err_at =
        |origin: Option<&ValueOrigin>, rule: &str, message: String| ConfigError::Validation {
            file: origin
                .and_then(ValueOrigin::file_path)
                .or(fallback_file)
                .map(Path::to_path_buf),
            rule: rule.to_string(),
            message,
        };

    if let Some(name) = &cfg.device_name {
        let origin = provenance.map(|p| &p.device_name);
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(err_at(
                origin,
                "device_name",
                "device_name must not be empty".to_string(),
            ));
        }
        if name.bytes().any(|b| b < 0x20 || b == 0x7F) || "name=".len() + name.len() > 255 {
            return Err(err_at(
                origin,
                "device_name",
                format!("invalid device_name `{name}` for mDNS advertisement"),
            ));
        }
    }

    if let Some(addr) = &cfg.listen_addr
        && addr.parse::<SocketAddr>().is_err()
    {
        return Err(err_at(
            provenance.map(|p| &p.listen_addr),
            "listen_addr",
            format!("invalid socket address `{addr}`"),
        ));
    }

    for (field, opt_chord, origin) in [
        (
            "hotkeys.switch_up",
            &cfg.hotkeys.switch_up,
            provenance.map(|p| &p.hotkeys.switch_up),
        ),
        (
            "hotkeys.switch_down",
            &cfg.hotkeys.switch_down,
            provenance.map(|p| &p.hotkeys.switch_down),
        ),
    ] {
        if let Some(chord) = opt_chord
            && chord.0.is_empty()
        {
            return Err(err_at(
                origin,
                field,
                "optional hotkey chord must contain at least one key (omit to disable)".to_string(),
            ));
        }
    }

    if cfg.emergency.count == 0 || cfg.emergency.count > MAX_EMERGENCY_COUNT {
        return Err(err_at(
            provenance.map(|p| &p.emergency.count),
            "emergency.count",
            format!(
                "emergency.count must be between 1 and {MAX_EMERGENCY_COUNT} (got {})",
                cfg.emergency.count
            ),
        ));
    }
    if cfg.emergency.window_ms == 0 || cfg.emergency.window_ms > 10_000 {
        return Err(err_at(
            provenance.map(|p| &p.emergency.window_ms),
            "emergency.window_ms",
            format!(
                "emergency.window_ms must be between 1 and 10000 ms (got {})",
                cfg.emergency.window_ms
            ),
        ));
    }

    for path in &cfg.rule_files {
        if path.as_os_str().is_empty() {
            return Err(err_at(
                provenance.and_then(|p| p.rule_files_layers.first()),
                "rule_files",
                "rule file path must not be empty".to_string(),
            ));
        }
    }

    let mut seen_speed_names = HashSet::new();
    for (pc_name, &factor) in &cfg.pointer.speed {
        let origin = provenance.map(|p| p.pointer_speed_origin(pc_name));
        let trimmed = pc_name.trim();
        if trimmed.is_empty() {
            return Err(err_at(
                origin,
                "pointer.speed",
                "target PC name in pointer.speed must not be empty".to_string(),
            ));
        }
        if trimmed != pc_name {
            return Err(err_at(
                origin,
                "pointer.speed",
                format!(
                    "target PC name `{pc_name}` in pointer.speed must not have leading or trailing whitespace"
                ),
            ));
        }
        if !seen_speed_names.insert(pc_name.to_ascii_lowercase()) {
            return Err(err_at(
                origin,
                "pointer.speed",
                format!("duplicate target PC `{pc_name}` (case-insensitive) in pointer.speed"),
            ));
        }
        if let Err(msg) = validate_pointer_speed_factor(factor) {
            return Err(err_at(
                origin,
                "pointer.speed",
                format!("invalid factor for `{pc_name}`: {msg}"),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_user_config_uses_architecture_defaults() {
        let cfg = parse_user_config(None, "").unwrap();
        assert_eq!(cfg, UserConfig::default());
        assert_eq!(
            cfg.hotkeys.home.0,
            vec![
                KeyName(KeyCode::LEFT_META),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::HOME),
            ]
        );
    }

    #[test]
    fn custom_user_config_parses_and_resolves_relative_rule_files() {
        let src = r#"
device_name: "workstation"
listen_addr: "0.0.0.0:24950"
hotkeys: (
  switch_left: (LeftCtrl, LeftAlt, Left)
  switch_right: (LeftCtrl, LeftAlt, Right)
  switch_up: (LeftMeta, LeftAlt, Up)
  home: (LeftCtrl, LeftAlt, Home)
)
rule_files: ("rules/base.ctmt", "/etc/omniput/win.ctmt")
"#;
        let cfg = parse_user_config(None, src).unwrap();
        assert_eq!(cfg.device_name.as_deref(), Some("workstation"));
        assert_eq!(
            cfg.parsed_listen_addr().unwrap(),
            Some("0.0.0.0:24950".parse().unwrap())
        );
        assert_eq!(
            cfg.hotkeys.switch_left.0,
            vec![
                KeyName(KeyCode::LEFT_CTRL),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::LEFT),
            ]
        );
        assert!(cfg.hotkeys.switch_up.is_some());
        assert!(cfg.hotkeys.switch_down.is_none());

        let resolved = cfg.resolved_rule_files(Path::new("/home/u/.config/omniput/config.ctmt"));
        assert_eq!(
            resolved,
            vec![
                PathBuf::from("/home/u/.config/omniput/rules/base.ctmt"),
                PathBuf::from("/etc/omniput/win.ctmt"),
            ]
        );
    }

    #[test]
    fn rejects_invalid_listen_addr_and_numeric_hotkey() {
        assert!(parse_user_config(None, "listen_addr: \"not-an-addr\"\n").is_err());
        assert!(parse_user_config(None, "hotkeys: (home: (LeftMeta, 102))\n").is_err());
        assert!(parse_user_config(None, "unknown_key: 1\n").is_err());
    }

    #[test]
    fn parses_and_validates_keyboard_emergency_config() {
        let def = parse_user_config(None, "").unwrap();
        assert_eq!(def.emergency.key, KeyName(KeyCode::ESC));
        assert_eq!(def.emergency.count, 3);
        assert_eq!(def.emergency.window_ms, DEFAULT_EMERGENCY_WINDOW_MS);

        let custom = parse_user_config(
            None,
            r#"
emergency: (
  key: F12
  count: 4
  window_ms: 800
)
"#,
        )
        .unwrap();
        assert_eq!(custom.emergency.key, KeyName(KeyCode::F12));
        assert_eq!(custom.emergency.count, 4);
        assert_eq!(custom.emergency.window_ms, 800);

        let partial = parse_user_config(None, "emergency: (key: Pause, count: 2)\n").unwrap();
        assert_eq!(partial.emergency.key, KeyName(KeyCode::PAUSE));
        assert_eq!(partial.emergency.count, 2);
        assert_eq!(partial.emergency.window_ms, DEFAULT_EMERGENCY_WINDOW_MS);

        assert!(parse_user_config(None, "emergency: (key: 1, count: 3)\n").is_err());
        assert!(parse_user_config(None, "emergency: (key: Esc, count: 0)\n").is_err());
        assert!(parse_user_config(None, "emergency: (key: Esc, count: 17)\n").is_err());
        assert!(parse_user_config(None, "emergency: (key: Esc, window_ms: 0)\n").is_err());
        assert!(parse_user_config(None, "emergency: (bogus: 1)\n").is_err());
    }

    #[test]
    fn parses_and_validates_pointer_speed_factors() {
        let def = parse_user_config(None, "").unwrap();
        assert!(def.pointer.speed.is_empty());
        assert_eq!(def.pointer.speed_for("windows"), None);
        assert_eq!(def.pointer.effective_speed_for("windows"), 1.0);

        let cfg = parse_user_config(
            None,
            r#"
pointer: (
  speed: (
    windows: 1.4
    laptop: 0.75
    "my pc": 2
  )
)
"#,
        )
        .unwrap();
        assert_eq!(cfg.pointer.speed_for("windows"), Some(1.4));
        assert_eq!(cfg.pointer.speed_for("WINDOWS"), Some(1.4));
        assert_eq!(cfg.pointer.effective_speed_for("laptop"), 0.75);
        assert_eq!(cfg.pointer.effective_speed_for("my pc"), 2.0);
        assert_eq!(cfg.pointer.effective_speed_for("unlisted"), 1.0);

        // Reject invalid factors and malformed keys.
        assert!(parse_user_config(None, "pointer: (speed: (windows: 0))\n").is_err());
        assert!(parse_user_config(None, "pointer: (speed: (windows: -1.5))\n").is_err());
        assert!(parse_user_config(None, "pointer: (speed: (windows: 20.1))\n").is_err());
        assert!(parse_user_config(None, "pointer: (speed: (windows: \"fast\"))\n").is_err());
        assert!(parse_user_config(None, "pointer: (speed: (\"\": 1.2))\n").is_err());
        assert!(parse_user_config(None, "pointer: (speed: (\" win \": 1.2))\n").is_err());
        assert!(
            parse_user_config(None, "pointer: (speed: (windows: 1.2, Windows: 1.5))\n").is_err()
        );
        assert!(parse_user_config(None, "pointer: (bogus: 1)\n").is_err());

        // Upper bound itself is valid.
        let max_cfg = parse_user_config(None, "pointer: (speed: (windows: 20))\n").unwrap();
        assert_eq!(max_cfg.pointer.effective_speed_for("windows"), 20.0);
    }

    #[test]
    fn pointer_speed_snippet_round_trips_through_parser() {
        for name in ["windows", "work-pc", "my pc", "123pc"] {
            let snippet = format_pointer_speed_snippet(name, 1.4);
            let parsed = parse_user_config(None, &snippet)
                .unwrap_or_else(|e| panic!("failed to parse snippet `{snippet}`: {e}"));
            assert_eq!(parsed.pointer.speed_for(name), Some(1.4));
        }
    }

    #[test]
    fn user_config_render_and_parse_round_trips_defaults_and_populated() {
        let def = UserConfig::default();
        let def_rendered = render_user_config(&def).unwrap();
        assert_eq!(def_rendered, "");
        assert_eq!(parse_user_config(None, &def_rendered).unwrap(), def);

        let mut speed = BTreeMap::new();
        speed.insert("windows".to_string(), 1.4);
        speed.insert("my pc".to_string(), 0.75);
        speed.insert("123pc".to_string(), 2.0);
        let populated = UserConfig {
            device_name: Some("workstation".to_string()),
            listen_addr: Some("127.0.0.1:24950".to_string()),
            hotkeys: HotkeyConfig {
                switch_left: Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::LEFT)]),
                switch_right: Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::RIGHT)]),
                switch_up: Some(Chord(vec![KeyName(KeyCode::F13)])),
                switch_down: Some(Chord(vec![KeyName(KeyCode::F14)])),
                home: Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::HOME)]),
            },
            emergency: EmergencyConfig {
                key: KeyName(KeyCode::F12),
                count: 4,
                window_ms: 800,
            },
            pointer: PointerConfig { speed },
            rule_files: vec![PathBuf::from("rules/base.ctmt")],
            modules: BTreeMap::new(),
        };

        let rendered = render_user_config(&populated).unwrap();
        let reparsed = parse_user_config(None, &rendered).unwrap();
        assert_eq!(reparsed, populated);
    }

    #[test]
    fn pointer_speed_mutations_remove_empty_sections_and_save_atomically_validates() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let dir = std::env::temp_dir().join(format!(
            "omniput-user-cfg-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cfg_path = dir.join("nested").join("config.ctmt");

        let mut cfg = UserConfig::default();
        cfg.pointer.set_speed("Windows", 1.4).unwrap();
        // Updating with canonical lowercase replaces the case-insensitive key without duplicate.
        cfg.pointer.set_speed("windows", 1.75).unwrap();
        assert_eq!(cfg.pointer.speed.len(), 1);
        assert_eq!(cfg.pointer.speed_for("windows"), Some(1.75));

        cfg.save_atomic(&cfg_path).unwrap();
        let on_disk = fs::read_to_string(&cfg_path).unwrap();
        assert!(on_disk.contains("pointer:"));
        assert!(on_disk.contains("speed:"));
        assert!(on_disk.contains("windows:"));
        assert_eq!(parse_user_config(Some(&cfg_path), &on_disk).unwrap(), cfg);

        // Removing the last entry omits empty `pointer` and `speed` sections completely.
        assert!(cfg.pointer.remove_speed("WINDOWS"));
        assert!(cfg.pointer.is_empty());
        cfg.save_atomic(&cfg_path).unwrap();
        let cleared = fs::read_to_string(&cfg_path).unwrap();
        assert!(!cleared.contains("pointer"));
        assert!(!cleared.contains("speed"));
        assert_eq!(parse_user_config(Some(&cfg_path), &cleared).unwrap(), cfg);

        // Attempting to save an invalid UserConfig must fail and leave existing file untouched.
        let before_invalid = fs::read_to_string(&cfg_path).unwrap();
        let mut invalid = cfg.clone();
        invalid.pointer.speed.insert("windows".to_string(), 0.0);
        assert!(invalid.save_atomic(&cfg_path).is_err());
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before_invalid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn layered_merge_rules_scalars_maps_hotkeys_emergency_and_rule_files() {
        let base1_path = PathBuf::from("/nix/store/aaa-base1.ctmt");
        let base2_path = PathBuf::from("/nix/store/bbb-base2.ctmt");
        let top_path = PathBuf::from("/home/u/.config/omniput/config.ctmt");

        let base1 = parse_partial_user_config(
            Some(&base1_path),
            r#"
device_name: "base1-name"
listen_addr: "0.0.0.0:24950"
hotkeys: (
  switch_left: (LeftCtrl, LeftAlt, Left)
  switch_up: (LeftMeta, LeftAlt, Up)
)
emergency: (
  key: F12
  count: 5
)
pointer: (
  speed: (
    windows: 1.2
    laptop: 0.8
  )
)
rule_files: ("rules/shared.ctmt", "/etc/omniput/base1.ctmt")
"#,
        )
        .unwrap();

        let base2 = parse_partial_user_config(
            Some(&base2_path),
            r#"
device_name: "base2-name"
hotkeys: (
  switch_right: (LeftCtrl, LeftAlt, Right)
)
emergency: (
  window_ms: 900
)
pointer: (
  speed: (
    Windows: 1.35
    mac: 1.1
  )
)
rule_files: ("/etc/omniput/base1.ctmt", "rules/base2.ctmt")
"#,
        )
        .unwrap();

        let top = parse_partial_user_config(
            Some(&top_path),
            r#"
hotkeys: (
  home: (LeftCtrl, Home)
)
emergency: (
  count: 2
)
pointer: (
  speed: (
    windows: 1.5
  )
)
rule_files: ("/nix/store/rules/shared.ctmt", "rules/local.ctmt")
"#,
        )
        .unwrap();

        let merged = merge_user_config_layers(&[
            ConfigLayerInput {
                partial: base1,
                kind: LayerKind::Base,
                path: Some(&base1_path),
            },
            ConfigLayerInput {
                partial: base2,
                kind: LayerKind::Base,
                path: Some(&base2_path),
            },
            ConfigLayerInput {
                partial: top,
                kind: LayerKind::Top,
                path: Some(&top_path),
            },
        ])
        .unwrap();

        let c = &merged.config;
        let p = &merged.provenance;

        // Scalars: highest layer wins.
        assert_eq!(c.device_name.as_deref(), Some("base2-name"));
        assert_eq!(p.device_name, ValueOrigin::Base(base2_path.clone()));
        assert_eq!(c.listen_addr.as_deref(), Some("0.0.0.0:24950"));
        assert_eq!(p.listen_addr, ValueOrigin::Base(base1_path.clone()));

        // Hotkeys: each chord field merges independently.
        assert_eq!(
            c.hotkeys.switch_left.0,
            vec![
                KeyName(KeyCode::LEFT_CTRL),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::LEFT)
            ]
        );
        assert_eq!(p.hotkeys.switch_left, ValueOrigin::Base(base1_path.clone()));
        assert_eq!(
            c.hotkeys.switch_right.0,
            vec![
                KeyName(KeyCode::LEFT_CTRL),
                KeyName(KeyCode::LEFT_ALT),
                KeyName(KeyCode::RIGHT)
            ]
        );
        assert_eq!(
            p.hotkeys.switch_right,
            ValueOrigin::Base(base2_path.clone())
        );
        assert!(c.hotkeys.switch_up.is_some());
        assert_eq!(p.hotkeys.switch_up, ValueOrigin::Base(base1_path.clone()));
        assert!(c.hotkeys.switch_down.is_none());
        assert_eq!(p.hotkeys.switch_down, ValueOrigin::Default);
        assert_eq!(
            c.hotkeys.home.0,
            vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::HOME)]
        );
        assert_eq!(p.hotkeys.home, ValueOrigin::Top(Some(top_path.clone())));

        // Emergency: each field merges independently.
        assert_eq!(c.emergency.key, KeyName(KeyCode::F12));
        assert_eq!(p.emergency.key, ValueOrigin::Base(base1_path.clone()));
        assert_eq!(c.emergency.count, 2);
        assert_eq!(p.emergency.count, ValueOrigin::Top(Some(top_path.clone())));
        assert_eq!(c.emergency.window_ms, 900);
        assert_eq!(p.emergency.window_ms, ValueOrigin::Base(base2_path.clone()));

        // Pointer speed: per-key merge (case-insensitive override uses top's key casing).
        assert_eq!(c.pointer.speed.get("windows"), Some(&1.5));
        assert!(!c.pointer.speed.contains_key("Windows"));
        assert_eq!(c.pointer.speed.get("laptop"), Some(&0.8));
        assert_eq!(c.pointer.speed.get("mac"), Some(&1.1));
        assert_eq!(
            p.pointer_speed_origin("windows"),
            &ValueOrigin::Top(Some(top_path.clone()))
        );
        assert_eq!(
            p.pointer_speed_origin("laptop"),
            &ValueOrigin::Base(base1_path.clone())
        );
        assert_eq!(
            p.pointer_speed_origin("mac"),
            &ValueOrigin::Base(base2_path.clone())
        );
        assert_eq!(p.pointer_speed_origin("unlisted"), &ValueOrigin::Default);

        // Rule files: base first, resolved per layer, deduplicated preserving first occurrence.
        assert_eq!(
            c.rule_files,
            vec![
                PathBuf::from("/nix/store/rules/shared.ctmt"),
                PathBuf::from("/etc/omniput/base1.ctmt"),
                PathBuf::from("/nix/store/rules/base2.ctmt"),
                PathBuf::from("/home/u/.config/omniput/rules/local.ctmt"),
            ]
        );
        assert_eq!(
            p.rule_files_layers,
            vec![
                ValueOrigin::Base(base1_path),
                ValueOrigin::Base(base2_path),
                ValueOrigin::Top(Some(top_path)),
            ]
        );
    }

    #[test]
    fn unset_vs_set_to_default_is_distinguished_across_layers() {
        let base_path = PathBuf::from("/nix/store/base.ctmt");
        let top_path = PathBuf::from("/home/u/.config/omniput/config.ctmt");

        let base = parse_partial_user_config(
            Some(&base_path),
            r#"
hotkeys: (
  switch_left: (LeftCtrl, Left)
  home: (LeftCtrl, Home)
)
emergency: (
  key: F12
  count: 5
  window_ms: 900
)
pointer: (
  speed: (
    windows: 1.4
    laptop: 0.8
  )
)
"#,
        )
        .unwrap();

        // Top layer explicitly sets `switch_left`, `emergency.count`, and `pointer.speed.windows`
        // to their built-in default values, while leaving other fields unset.
        let top = parse_partial_user_config(
            Some(&top_path),
            r#"
hotkeys: (
  switch_left: (LeftMeta, LeftAlt, Left)
)
emergency: (
  count: 3
)
pointer: (
  speed: (
    windows: 1.0
  )
)
"#,
        )
        .unwrap();

        let merged = merge_user_config_layers(&[
            ConfigLayerInput {
                partial: base,
                kind: LayerKind::Base,
                path: Some(&base_path),
            },
            ConfigLayerInput {
                partial: top.clone(),
                kind: LayerKind::Top,
                path: Some(&top_path),
            },
        ])
        .unwrap();

        // Top's explicit default values MUST win over base's non-default values.
        assert_eq!(
            merged.config.hotkeys.switch_left,
            HotkeyConfig::default().switch_left
        );
        assert_eq!(
            merged.provenance.hotkeys.switch_left,
            ValueOrigin::Top(Some(top_path.clone()))
        );
        assert_eq!(merged.config.emergency.count, 3);
        assert_eq!(
            merged.provenance.emergency.count,
            ValueOrigin::Top(Some(top_path.clone()))
        );
        assert_eq!(merged.config.pointer.speed_for("windows"), Some(1.0));
        assert_eq!(
            merged.provenance.pointer_speed_origin("windows"),
            &ValueOrigin::Top(Some(top_path))
        );

        // Unset fields in top MUST still inherit from base.
        assert_eq!(
            merged.config.hotkeys.home.0,
            vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::HOME)]
        );
        assert_eq!(
            merged.provenance.hotkeys.home,
            ValueOrigin::Base(base_path.clone())
        );
        assert_eq!(merged.config.emergency.key, KeyName(KeyCode::F12));
        assert_eq!(
            merged.provenance.emergency.key,
            ValueOrigin::Base(base_path.clone())
        );
        assert_eq!(merged.config.emergency.window_ms, 900);
        assert_eq!(
            merged.provenance.emergency.window_ms,
            ValueOrigin::Base(base_path.clone())
        );
        assert_eq!(merged.config.pointer.speed_for("laptop"), Some(0.8));
        assert_eq!(
            merged.provenance.pointer_speed_origin("laptop"),
            &ValueOrigin::Base(base_path)
        );

        // Rendering the top partial layer preserves its explicit defaults.
        let rendered_top = render_partial_user_config(&top).unwrap();
        let reparsed_top = parse_partial_user_config(None, &rendered_top).unwrap();
        assert_eq!(reparsed_top, top);
    }

    #[test]
    fn load_layered_user_config_errors_on_missing_base_allows_missing_top() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-layered-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let missing_base = dir.join("missing-base.ctmt");
        let missing_top = dir.join("missing-top.ctmt");
        let err = load_layered_user_config(std::slice::from_ref(&missing_base), Some(&missing_top))
            .unwrap_err();
        assert_eq!(err.file_path(), Some(missing_base.as_path()));
        assert!(err.to_string().contains("missing-base.ctmt"), "{err}");

        let valid_base = dir.join("base.ctmt");
        fs::write(&valid_base, "pointer: (speed: (windows: 1.4))\n").unwrap();
        let merged =
            load_layered_user_config(std::slice::from_ref(&valid_base), Some(&missing_top))
                .unwrap();
        assert_eq!(merged.config.pointer.speed_for("windows"), Some(1.4));
        assert_eq!(
            merged.provenance.pointer_speed_origin("windows"),
            &ValueOrigin::Base(valid_base)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_home_manager_rendered_cotomet_samples() {
        // Exact output rendered by `nix/modules/home-manager.nix` when all sections are populated,
        // including quoted PC names (with spaces/hyphens), multi-key and 1-key chords,
        // emergency settings, rule_files (1 item and multiple items), and leading `//` comment.
        let hm_full = concat!(
            "// Generated by the omniput home-manager module. Read-only base layer.\n",
            "hotkeys: (\n",
            "  home: (LeftMeta, LeftAlt, Home)\n",
            "  switch_down: (LeftMeta, LeftAlt, Down)\n",
            "  switch_left: (LeftMeta, LeftAlt, Left)\n",
            "  switch_right: (LeftMeta, LeftAlt, Right)\n",
            "  switch_up: (F13)\n",
            ")\n",
            "emergency: (\n",
            "  key: Esc\n",
            "  count: 3\n",
            "  window_ms: 600\n",
            ")\n",
            "pointer: (\n",
            "  speed: (\n",
            "    \"my pc\": 0.8\n",
            "    \"win-2\": 2\n",
            "    \"windows\": 1.4\n",
            "  )\n",
            ")\n",
            "rule_files: (\"/nix/store/00000000000000000000000000000000-rules-a.ctmt\", \"/nix/store/11111111111111111111111111111111-rules-b.ctmt\")\n",
        );

        let partial = parse_partial_user_config(None, hm_full)
            .expect("full home-manager output must parse as PartialUserConfig");
        let full = parse_user_config(None, hm_full)
            .expect("full home-manager output must parse as UserConfig");
        assert_eq!(full.pointer.speed_for("windows"), Some(1.4));
        assert_eq!(full.pointer.speed_for("my pc"), Some(0.8));
        assert_eq!(full.pointer.speed_for("win-2"), Some(2.0));
        assert_eq!(
            full.hotkeys.switch_up.as_ref().map(|c| &c.0),
            Some(&vec![KeyName(KeyCode::F13)])
        );
        assert_eq!(full.rule_files.len(), 2);
        assert_eq!(
            partial.pointer.as_ref().unwrap().speed.get("windows"),
            Some(&1.4)
        );

        // Single-entry `rule_files` rendered by `home-manager.nix`.
        let hm_single_rule = concat!(
            "// Generated by the omniput home-manager module. Read-only base layer.\n",
            "rule_files: (\"/nix/store/00000000000000000000000000000000-rules-a.ctmt\")\n",
        );
        let single_rule_cfg = parse_user_config(None, hm_single_rule)
            .expect("single-item rule_files from home-manager must parse");
        assert_eq!(
            single_rule_cfg.rule_files,
            vec![PathBuf::from(
                "/nix/store/00000000000000000000000000000000-rules-a.ctmt"
            )]
        );

        // Minimal output (only the leading comment when all settings are null/empty).
        let hm_empty = "// Generated by the omniput home-manager module. Read-only base layer.\n";
        let empty_partial = parse_partial_user_config(None, hm_empty)
            .expect("comment-only home-manager output must parse");
        assert_eq!(empty_partial, PartialUserConfig::default());
    }

    #[test]
    fn module_sections_merge_across_layers_and_survive_save_roundtrip() {
        let base_path = PathBuf::from("/nix/store/base.ctmt");
        let top_path = PathBuf::from("/home/u/.config/omniput/config.ctmt");

        let base = parse_partial_user_config(
            Some(&base_path),
            r#"
clipboard: (
  enabled: true
  max_size_mb: 32
  formats: ("text/plain", "image/png")
  nested: (
    keep: "base"
    override_me: 1
  )
)
echo-mod: "from-base"
"#,
        )
        .unwrap();

        let mut top = parse_partial_user_config(
            Some(&top_path),
            r#"
clipboard: (
  max_size_mb: 16
  formats: ("text/plain")
  nested: (
    override_me: 2
    added: true
  )
)
echo-mod: 42
"#,
        )
        .unwrap();

        // Simulate `--save` updating `pointer.speed` on `top` without clobbering module sections.
        top.set_pointer_speed("windows", 1.4).unwrap();
        let rendered_top = render_partial_user_config(&top).unwrap();
        let reparsed_top = parse_partial_user_config(Some(&top_path), &rendered_top).unwrap();
        assert_eq!(reparsed_top, top);
        assert!(reparsed_top.modules.contains_key("clipboard"));
        assert!(reparsed_top.modules.contains_key("echo-mod"));

        let merged = merge_user_config_layers(&[
            ConfigLayerInput {
                partial: base,
                kind: LayerKind::Base,
                path: Some(&base_path),
            },
            ConfigLayerInput {
                partial: reparsed_top,
                kind: LayerKind::Top,
                path: Some(&top_path),
            },
        ])
        .unwrap();

        let clip_val = merged.config.modules.get("clipboard").unwrap();
        #[derive(Debug, PartialEq, Deserialize)]
        struct ClipNested {
            keep: String,
            override_me: i64,
            added: bool,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct ClipCfg {
            enabled: bool,
            max_size_mb: i64,
            formats: Vec<String>,
            nested: ClipNested,
        }
        let clip_cfg: ClipCfg = cotomet::from_value(clip_val.clone()).unwrap();
        assert_eq!(
            clip_cfg,
            ClipCfg {
                enabled: true,
                max_size_mb: 16,
                formats: vec!["text/plain".to_string()],
                nested: ClipNested {
                    keep: "base".to_string(),
                    override_me: 2,
                    added: true,
                },
            }
        );
        let echo_num: i64 =
            cotomet::from_value(merged.config.modules.get("echo-mod").unwrap().clone()).unwrap();
        assert_eq!(echo_num, 42);
        assert_eq!(merged.provenance.modules.get("clipboard").unwrap().len(), 2);

        // Snippet round-trip for both records and scalars.
        for (name, val) in &merged.config.modules {
            let ctmt = render_module_section_value(name, val);
            let reparsed = parse_module_section_value(name, &ctmt).unwrap();
            assert_eq!(&reparsed, val);
        }

        // Invalid module names (underscore, uppercase) are rejected at top level.
        assert!(parse_user_config(None, "InvalidName: (a: 1)\n").is_err());
        assert!(parse_user_config(None, "bad_mod: (a: 1)\n").is_err());
    }
}
