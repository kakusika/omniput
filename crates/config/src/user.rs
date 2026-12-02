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

use directories::ProjectDirs;
use omniput_proto::KeyCode;
use serde::{Deserialize, Serialize};

use crate::{Chord, ConfigError, KeyName, atomic_write_file, from_cotomet_str};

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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserConfig {
    /// Display name for this PC (defaults to the OS hostname if omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// UDP listen address (`ip:port`, defaults to `0.0.0.0:24950`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_addr: Option<String>,
    /// Focus-switching hotkeys.
    #[serde(skip_serializing_if = "is_default_hotkeys")]
    pub hotkeys: HotkeyConfig,
    /// Keyboard emergency escape (`Esc` x3 by default).
    #[serde(skip_serializing_if = "is_default_emergency")]
    pub emergency: EmergencyConfig,
    /// Per-target pointer preferences (such as speed multipliers).
    #[serde(skip_serializing_if = "PointerConfig::is_empty")]
    pub pointer: PointerConfig,
    /// Paths to remap rule `.ctmt` files (relative paths resolve against the
    /// directory containing `config.ctmt`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rule_files: Vec<PathBuf>,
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

/// Validates and renders `cfg` to `.ctmt`, verifying that parsing the rendered
/// output produces an identical [`UserConfig`].
pub fn render_user_config(cfg: &UserConfig) -> Result<String, ConfigError> {
    validate_user_config(None, cfg)?;
    let out = if *cfg == UserConfig::default() {
        String::new()
    } else {
        let mut rendered = cotomet::to_string(cfg).map_err(|err| ConfigError::Data {
            file: None,
            key_path: None,
            message: err.to_string(),
        })?;
        if !rendered.is_empty() && !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered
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
    let cfg: UserConfig = from_cotomet_str(file, src)?;
    validate_user_config(file, &cfg)?;
    Ok(cfg)
}

fn validate_user_config(file: Option<&Path>, cfg: &UserConfig) -> Result<(), ConfigError> {
    let err = |rule: &str, message: String| ConfigError::Validation {
        file: file.map(Path::to_path_buf),
        rule: rule.to_string(),
        message,
    };

    if let Some(name) = &cfg.device_name {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(err(
                "device_name",
                "device_name must not be empty".to_string(),
            ));
        }
        if name.bytes().any(|b| b < 0x20 || b == 0x7F) || "name=".len() + name.len() > 255 {
            return Err(err(
                "device_name",
                format!("invalid device_name `{name}` for mDNS advertisement"),
            ));
        }
    }

    if let Some(addr) = &cfg.listen_addr
        && addr.parse::<SocketAddr>().is_err()
    {
        return Err(err(
            "listen_addr",
            format!("invalid socket address `{addr}`"),
        ));
    }

    for (field, opt_chord) in [
        ("hotkeys.switch_up", &cfg.hotkeys.switch_up),
        ("hotkeys.switch_down", &cfg.hotkeys.switch_down),
    ] {
        if let Some(chord) = opt_chord
            && chord.0.is_empty()
        {
            return Err(err(
                field,
                "optional hotkey chord must contain at least one key (omit to disable)".to_string(),
            ));
        }
    }

    if cfg.emergency.count == 0 || cfg.emergency.count > MAX_EMERGENCY_COUNT {
        return Err(err(
            "emergency.count",
            format!(
                "emergency.count must be between 1 and {MAX_EMERGENCY_COUNT} (got {})",
                cfg.emergency.count
            ),
        ));
    }
    if cfg.emergency.window_ms == 0 || cfg.emergency.window_ms > 10_000 {
        return Err(err(
            "emergency.window_ms",
            format!(
                "emergency.window_ms must be between 1 and 10000 ms (got {})",
                cfg.emergency.window_ms
            ),
        ));
    }

    for path in &cfg.rule_files {
        if path.as_os_str().is_empty() {
            return Err(err(
                "rule_files",
                "rule file path must not be empty".to_string(),
            ));
        }
    }

    let mut seen_speed_names = HashSet::new();
    for (pc_name, &factor) in &cfg.pointer.speed {
        let trimmed = pc_name.trim();
        if trimmed.is_empty() {
            return Err(err(
                "pointer.speed",
                "target PC name in pointer.speed must not be empty".to_string(),
            ));
        }
        if trimmed != pc_name {
            return Err(err(
                "pointer.speed",
                format!(
                    "target PC name `{pc_name}` in pointer.speed must not have leading or trailing whitespace"
                ),
            ));
        }
        if !seen_speed_names.insert(pc_name.to_ascii_lowercase()) {
            return Err(err(
                "pointer.speed",
                format!("duplicate target PC `{pc_name}` (case-insensitive) in pointer.speed"),
            ));
        }
        if let Err(msg) = validate_pointer_speed_factor(factor) {
            return Err(err(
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
}
