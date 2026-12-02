//! Core-managed `.ctmt` persistent state (`state.ctmt`).
//!
//! Written exclusively by `omniput-core` (atomically, using map-only cotomet
//! syntax so it round-trips cleanly through `serde_cotomet`), with a header
//! comment noting that the file is managed by omniput.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::{ConfigError, from_cotomet_str};

/// Current schema version for `state.ctmt`.
pub const STATE_VERSION: u32 = 1;

const STATE_FILE_NAME: &str = "state.ctmt";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Header prepended to every rendered `state.ctmt` file.
pub const MANAGED_STATE_HEADER: &str =
    "// Managed by omniput. Do not edit manually while the daemon is running.\n";

/// Returns the OS-appropriate per-user path for `state.ctmt`, matching
/// `trust.ctmt`'s state directory:
/// - Linux / Unix: `$XDG_STATE_HOME/omniput/state.ctmt`
/// - Windows: `%LOCALAPPDATA%\omniput\data\state.ctmt`
pub fn default_managed_state_path() -> Result<PathBuf, ConfigError> {
    let proj = ProjectDirs::from("", "", "omniput").ok_or_else(|| ConfigError::Validation {
        file: None,
        rule: "state_dir".to_string(),
        message: "could not determine per-user state directory".to_string(),
    })?;
    let dir = proj.state_dir().unwrap_or_else(|| proj.data_local_dir());
    Ok(dir.join(STATE_FILE_NAME))
}

/// User-facing placement relation (`<subject> <relation> <anchor>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutRelation {
    LeftOf,
    RightOf,
    Above,
    Below,
}

/// Cardinal screen edge / navigation direction in the N-PC adjacency graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Canonical axis of an adjacency link between two PCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LayoutAxis {
    /// `first` is left-of `second` (`first` Right -> `second`, `second` Left -> `first`).
    Horizontal,
    /// `first` is above `second` (`first` Bottom -> `second`, `second` Top -> `first`).
    Vertical,
}

/// Directed-by-axis adjacency between two named PCs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutAdjacency {
    pub first: String,
    pub axis: LayoutAxis,
    pub second: String,
}

/// Core-managed state persisted in `state.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedState {
    pub version: u32,
    #[serde(default)]
    pub adjacencies: Vec<LayoutAdjacency>,
}

impl Default for ManagedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            adjacencies: Vec::new(),
        }
    }
}

impl ManagedState {
    /// Loads `state.ctmt` from `path`, or returns `ManagedState::default()` if absent.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(src) => parse_managed_state(Some(path), &src),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::Validation {
                file: Some(path.to_path_buf()),
                rule: "state".to_string(),
                message: format!("failed to read managed state: {err}"),
            }),
        }
    }

    /// Atomically renders and writes `self` to `path` with [`MANAGED_STATE_HEADER`].
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let rendered = render_managed_state(self)?;
        atomic_write_state(path, rendered.as_bytes()).map_err(|err| ConfigError::Validation {
            file: Some(path.to_path_buf()),
            rule: "state".to_string(),
            message: format!("failed to write managed state: {err}"),
        })
    }

    /// Places `subject` relative to `anchor` (`subject <relation> anchor`),
    /// enforcing 1-to-1 edge adjacency and acyclicity per axis.
    pub fn set_layout(
        &mut self,
        subject: &str,
        relation: LayoutRelation,
        anchor: &str,
    ) -> Result<(), ConfigError> {
        let subject = subject.trim();
        let anchor = anchor.trim();
        if subject.is_empty() || anchor.is_empty() {
            return Err(ConfigError::Validation {
                file: None,
                rule: "layout".to_string(),
                message: "PC names in layout must not be empty".to_string(),
            });
        }
        if subject == anchor {
            return Err(ConfigError::Validation {
                file: None,
                rule: "layout".to_string(),
                message: format!("cannot place `{subject}` relative to itself"),
            });
        }

        let (first, axis, second) = match relation {
            LayoutRelation::LeftOf => (
                subject.to_string(),
                LayoutAxis::Horizontal,
                anchor.to_string(),
            ),
            LayoutRelation::RightOf => (
                anchor.to_string(),
                LayoutAxis::Horizontal,
                subject.to_string(),
            ),
            LayoutRelation::Above => (
                subject.to_string(),
                LayoutAxis::Vertical,
                anchor.to_string(),
            ),
            LayoutRelation::Below => (
                anchor.to_string(),
                LayoutAxis::Vertical,
                subject.to_string(),
            ),
        };

        let mut next = self.adjacencies.clone();
        // Replace any existing link between these two PCs, and any conflicting
        // neighbor already occupying the same outgoing/incoming edge slot.
        next.retain(|adj| {
            let same_pair = (adj.first == first && adj.second == second)
                || (adj.first == second && adj.second == first);
            let conflicts_slot = adj.axis == axis && (adj.first == first || adj.second == second);
            !same_pair && !conflicts_slot
        });

        if would_create_axis_cycle(&next, axis, &first, &second) {
            return Err(ConfigError::Validation {
                file: None,
                rule: "layout".to_string(),
                message: format!(
                    "placing `{first}` before `{second}` on {axis:?} axis creates a cycle"
                ),
            });
        }

        next.push(LayoutAdjacency {
            first,
            axis,
            second,
        });
        next.sort();
        self.adjacencies = next;
        Ok(())
    }

    /// Removes all layout adjacencies referencing `pc`. Returns `true` if any changed.
    pub fn remove_pc(&mut self, pc: &str) -> bool {
        let before = self.adjacencies.len();
        self.adjacencies
            .retain(|adj| adj.first != pc && adj.second != pc);
        self.adjacencies.len() != before
    }

    /// Returns the neighbor PC reached when moving off `pc` in `dir`.
    #[must_use]
    pub fn neighbor_on(&self, pc: &str, dir: LayoutDirection) -> Option<&str> {
        match dir {
            LayoutDirection::Right => self
                .adjacencies
                .iter()
                .find(|a| a.axis == LayoutAxis::Horizontal && a.first == pc)
                .map(|a| a.second.as_str()),
            LayoutDirection::Left => self
                .adjacencies
                .iter()
                .find(|a| a.axis == LayoutAxis::Horizontal && a.second == pc)
                .map(|a| a.first.as_str()),
            LayoutDirection::Down => self
                .adjacencies
                .iter()
                .find(|a| a.axis == LayoutAxis::Vertical && a.first == pc)
                .map(|a| a.second.as_str()),
            LayoutDirection::Up => self
                .adjacencies
                .iter()
                .find(|a| a.axis == LayoutAxis::Vertical && a.second == pc)
                .map(|a| a.first.as_str()),
        }
    }

    /// Lists all directions along which `pc` has a configured neighbor.
    #[must_use]
    pub fn monitored_directions(&self, pc: &str) -> Vec<LayoutDirection> {
        let mut dirs = Vec::new();
        for dir in [
            LayoutDirection::Left,
            LayoutDirection::Right,
            LayoutDirection::Up,
            LayoutDirection::Down,
        ] {
            if self.neighbor_on(pc, dir).is_some() {
                dirs.push(dir);
            }
        }
        dirs
    }
}

fn would_create_axis_cycle(
    adjacencies: &[LayoutAdjacency],
    axis: LayoutAxis,
    first: &str,
    second: &str,
) -> bool {
    // Adding `first -> second` creates a cycle iff `first` is already reachable from `second`.
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(second);
    while let Some(cur) = queue.pop_front() {
        if cur == first {
            return true;
        }
        if !visited.insert(cur) {
            continue;
        }
        for adj in adjacencies {
            if adj.axis == axis && adj.first == cur {
                queue.push_back(adj.second.as_str());
            }
        }
    }
    false
}

/// Parses and validates a `state.ctmt` document.
pub fn parse_managed_state(file: Option<&Path>, src: &str) -> Result<ManagedState, ConfigError> {
    let state: ManagedState = from_cotomet_str(file, src)?;
    validate_managed_state(file, &state)?;
    Ok(state)
}

/// Validates and renders `state` to `.ctmt` with [`MANAGED_STATE_HEADER`].
pub fn render_managed_state(state: &ManagedState) -> Result<String, ConfigError> {
    validate_managed_state(None, state)?;
    let body = cotomet::to_string(state).map_err(|err| ConfigError::Data {
        file: None,
        key_path: None,
        message: err.to_string(),
    })?;
    let mut out = String::with_capacity(MANAGED_STATE_HEADER.len() + body.len() + 1);
    out.push_str(MANAGED_STATE_HEADER);
    out.push_str(&body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn validate_managed_state(file: Option<&Path>, state: &ManagedState) -> Result<(), ConfigError> {
    let err = |rule: &str, message: String| ConfigError::Validation {
        file: file.map(Path::to_path_buf),
        rule: rule.to_string(),
        message,
    };

    if state.version != STATE_VERSION {
        return Err(err(
            "version",
            format!(
                "unsupported managed state version {} (expected {STATE_VERSION})",
                state.version
            ),
        ));
    }

    let mut outgoing = HashSet::new();
    let mut incoming = HashSet::new();
    for adj in &state.adjacencies {
        if adj.first.trim().is_empty() || adj.second.trim().is_empty() {
            return Err(err(
                "adjacencies",
                "PC names in layout adjacency must not be empty".to_string(),
            ));
        }
        if adj.first == adj.second {
            return Err(err(
                "adjacencies",
                format!("self-referential adjacency on `{}`", adj.first),
            ));
        }
        if !outgoing.insert((adj.axis, adj.first.as_str())) {
            return Err(err(
                "adjacencies",
                format!(
                    "duplicate outgoing {:?} neighbor for `{}`",
                    adj.axis, adj.first
                ),
            ));
        }
        if !incoming.insert((adj.axis, adj.second.as_str())) {
            return Err(err(
                "adjacencies",
                format!(
                    "duplicate incoming {:?} neighbor for `{}`",
                    adj.axis, adj.second
                ),
            ));
        }
    }

    Ok(())
}

fn atomic_write_state(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "state path has no parent directory",
        )
    })?;
    if !parent.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(STATE_FILE_NAME);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_state_round_trips_with_header_and_supports_n_pcs() {
        let mut state = ManagedState::default();
        state
            .set_layout("laptop", LayoutRelation::LeftOf, "desktop")
            .unwrap();
        state
            .set_layout("server", LayoutRelation::RightOf, "desktop")
            .unwrap();
        state
            .set_layout("tablet", LayoutRelation::Below, "desktop")
            .unwrap();

        assert_eq!(
            state.neighbor_on("laptop", LayoutDirection::Right),
            Some("desktop")
        );
        assert_eq!(
            state.neighbor_on("desktop", LayoutDirection::Left),
            Some("laptop")
        );
        assert_eq!(
            state.neighbor_on("desktop", LayoutDirection::Right),
            Some("server")
        );
        assert_eq!(
            state.neighbor_on("desktop", LayoutDirection::Down),
            Some("tablet")
        );
        assert_eq!(
            state.neighbor_on("tablet", LayoutDirection::Up),
            Some("desktop")
        );

        let rendered = render_managed_state(&state).unwrap();
        assert!(rendered.starts_with(MANAGED_STATE_HEADER));
        let reparsed = parse_managed_state(None, &rendered).unwrap();
        assert_eq!(reparsed, state);

        // Reject horizontal cycle server left-of laptop (laptop -> desktop -> server -> laptop)
        assert!(
            state
                .set_layout("server", LayoutRelation::LeftOf, "laptop")
                .is_err()
        );

        // Removing a peer removes all its edges cleanly
        assert!(state.remove_pc("desktop"));
        assert!(state.adjacencies.is_empty());
    }
}
