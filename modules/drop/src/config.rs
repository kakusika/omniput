//! Declarative `drop: (...)` module configuration parsing and validation.

use std::env;
use std::path::PathBuf;

use directories::UserDirs;
use omniput_module_sdk::{MAX_BLOB_BYTES, ModuleConfigSection, ModuleValidationError};
use serde::Deserialize;

pub const DROP_MODULE_NAME: &str = "drop";
pub const DROP_PROTOCOL_VERSION: u32 = 1;

/// Which screen edge hosts the invisible file-drag sensor strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DropEdge {
    Off,
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DropConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub save_dir: Option<String>,
    #[serde(default = "default_true")]
    pub auto_send_single_peer: bool,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default)]
    pub edge_trigger: DropEdge,
}

const fn default_true() -> bool {
    true
}

const fn default_max_bytes() -> u64 {
    MAX_BLOB_BYTES as u64
}

impl Default for DropConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            save_dir: None,
            auto_send_single_peer: true,
            max_bytes: default_max_bytes(),
            edge_trigger: DropEdge::default(),
        }
    }
}

impl DropConfig {
    /// Resolves the effective directory where received files are saved.
    pub fn resolved_save_dir(&self) -> PathBuf {
        if let Some(raw) = self
            .save_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return expand_tilde(raw);
        }
        default_downloads_drop_dir()
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn home_dir() -> Option<PathBuf> {
    UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

/// `omniput-drop` in the download folder the user has set up: `user-dirs.dirs`
/// on Linux, the known folder on Windows. A PC without one uses the home folder,
/// as the XDG user directories prescribe, so no folder name is ever invented.
fn default_downloads_drop_dir() -> PathBuf {
    UserDirs::new()
        .map_or_else(env::temp_dir, |dirs| {
            dirs.download_dir()
                .unwrap_or_else(|| dirs.home_dir())
                .to_path_buf()
        })
        .join("omniput-drop")
}

/// Parses and validates the `drop:` config section from core.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<DropConfig, Vec<ModuleValidationError>> {
    if !sec.present {
        return Ok(DropConfig::default());
    }
    let file = sec.primary_source_file().unwrap_or("config.ctmt");
    let cfg: DropConfig = match sec.deserialize() {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(DropConfig::default()),
        Err(err) => {
            return Err(vec![ModuleValidationError::new(
                file,
                "drop",
                err.to_string(),
            )]);
        }
    };

    let mut errors = Vec::new();
    if cfg.max_bytes == 0 || cfg.max_bytes > MAX_BLOB_BYTES as u64 {
        errors.push(ModuleValidationError::new(
            file,
            "drop.max_bytes",
            format!("must be between 1 and {} bytes", MAX_BLOB_BYTES),
        ));
    }
    if errors.is_empty() {
        Ok(cfg)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_drop_config_enables_auto_send_and_uses_downloads_drop() {
        let cfg = DropConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.auto_send_single_peer);
        assert_eq!(cfg.max_bytes, MAX_BLOB_BYTES as u64);
        assert!(cfg.resolved_save_dir().ends_with("omniput-drop"));
    }
}
