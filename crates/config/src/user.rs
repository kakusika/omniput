//! User-authored `.ctmt` configuration (`config.ctmt`).
//!
//! This file is strictly **read-only** for `omniput-core`: the daemon never
//! writes or reformats it, preserving all user comments and ordering.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use omniput_proto::KeyCode;
use serde::{Deserialize, Serialize};

use crate::{Chord, ConfigError, KeyName, from_cotomet_str};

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
    pub switch_up: Option<Chord>,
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

/// User-authored omniput configuration (`config.ctmt`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserConfig {
    /// Display name for this PC (defaults to the OS hostname if omitted).
    pub device_name: Option<String>,
    /// UDP listen address (`ip:port`, defaults to `0.0.0.0:24950`).
    pub listen_addr: Option<String>,
    /// Focus-switching hotkeys.
    pub hotkeys: HotkeyConfig,
    /// Keyboard emergency escape (`Esc` x3 by default).
    pub emergency: EmergencyConfig,
    /// Paths to remap rule `.ctmt` files (relative paths resolve against the
    /// directory containing `config.ctmt`).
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
            Err(err) => Err(ConfigError::Validation {
                file: Some(path.to_path_buf()),
                rule: "config".to_string(),
                message: format!("failed to read config file: {err}"),
            }),
        }
    }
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
}
