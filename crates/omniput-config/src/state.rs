//! Core-managed `.ctmt` persistent state (`state.ctmt`).
//!
//! Written exclusively by `omniput-core` (atomically, using map-only cotomet
//! syntax so it round-trips cleanly through `serde_cotomet`), with a header
//! comment noting that the file is managed by omniput.
//!
//! # Sync & Convergence Model
//!
//! [`ManagedState`] syncs only what must agree across a group: its members
//! ([`GroupMemberState`]), where each one sits in the shared plane
//! ([`MemberPosition`]) and which displays it has ([`MemberDisplays`]). Members
//! form a versioned Last-Writer-Wins Element Set (LWW-Element-Set) with explicit
//! tombstones (`removed`); each field group carries its own stamp from a
//! per-node persisted Lamport clock ([`SyncStamp`] = `(seq, actor_fingerprint)`),
//! so moving a PC never competes with renaming it.
//!
//! - Merging two states takes the maximum `SyncStamp` per key (commutative,
//!   associative, idempotent), guaranteeing strong eventual consistency across
//!   online, offline/reconnecting, and concurrently editing nodes.
//! - [`ManagedState::plane`] derives the effective layout from that alone, so
//!   every PC sees the same one. Positions are stored as the user chose them;
//!   conflicts are settled when deriving, never written back.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::plane::{PcDisplays, Plane, PlaneRect};
use crate::{ConfigError, GroupInfo, atomic_write_file, from_cotomet_str};

/// Current schema version for `state.ctmt`.
pub const STATE_VERSION: u32 = 3;

const STATE_FILE_NAME: &str = "state.ctmt";
/// Largest coordinate or size accepted in a layout.
const MAX_COORDINATE: i32 = 1_000_000;

/// Header prepended to every rendered `state.ctmt` file.
pub const MANAGED_STATE_HEADER: &str =
    "// Managed by omniput. Do not edit manually while the daemon is running.\n";

/// Returns the OS-appropriate per-user path for `state.ctmt`, next to
/// `trust.ctmt` in the data directory (the group state must survive reboots,
/// and some systems clear `$XDG_STATE_HOME` at boot):
/// - Linux / Unix: `$XDG_DATA_HOME/omniput/state.ctmt`
/// - Windows: `%LOCALAPPDATA%\omniput\data\state.ctmt`
pub fn default_managed_state_path() -> Result<PathBuf, ConfigError> {
    let proj = ProjectDirs::from("", "", "omniput").ok_or_else(|| ConfigError::Validation {
        file: None,
        rule: "data_dir".to_string(),
        message: "could not determine per-user data directory".to_string(),
    })?;
    let dir = proj.data_local_dir();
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

/// Side of a display, and direction in which to look for another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Deterministic causal version stamp: `(lamport_seq, actor_fingerprint)`.
///
/// Ordered lexicographically so every mutation across distinct PCs has a total
/// strict order independent of wall-clock skew.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncStamp {
    pub seq: u64,
    pub actor: String,
}

/// Synced group member record (or tombstone when `removed == true`).
///
/// `stamp` governs membership identity and active/removed status; `addrs_stamp`
/// governs `addr_hints` separately so address-hint updates never resurrect a
/// removed member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupMemberState {
    pub fingerprint: String,
    pub name: String,
    pub public_key_hex: String,
    pub introduced_by: Option<String>,
    pub removed: bool,
    pub stamp: SyncStamp,
    #[serde(default)]
    pub addr_hints: Vec<String>,
    pub addrs_stamp: SyncStamp,
    /// Chosen place in the shared plane; `None` until someone arranges it.
    #[serde(default)]
    pub position: Option<MemberPosition>,
    /// Last reported displays; `None` until the PC reports them.
    #[serde(default)]
    pub displays: Option<MemberDisplays>,
}

/// Chosen top-left corner of a member's displays in the shared plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberPosition {
    pub x: i32,
    pub y: i32,
    pub stamp: SyncStamp,
}

/// Displays a member last reported, kept so that it can be drawn and arranged
/// while it is offline. Only the member itself writes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberDisplays {
    pub list: Vec<MemberDisplay>,
    pub stamp: SyncStamp,
}

/// One display in its PC's own desktop coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberDisplay {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Summary of changes observed while merging a remote [`ManagedState`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOutcome {
    /// `true` if any field of local state changed.
    pub changed: bool,
    /// `true` if the effective layout ([`ManagedState::plane`]) changed.
    pub layout_changed: bool,
    /// Fingerprints of members that transitioned to active (newly joined or re-added).
    pub joined_members: Vec<String>,
    /// Fingerprints of members that transitioned from active to removed.
    pub removed_members: Vec<String>,
    /// `true` if active members' names, keys, or address hints changed.
    pub membership_updated: bool,
}

/// Core-managed state persisted in `state.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedState {
    pub version: u32,
    pub group: Option<GroupInfo>,
    #[serde(default)]
    pub lamport: u64,
    #[serde(default)]
    pub members: Vec<GroupMemberState>,
}

impl Default for ManagedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            group: None,
            lamport: 0,
            members: Vec::new(),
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

    /// Allocates and persists the next Lamport [`SyncStamp`] for `actor_fp`.
    pub fn next_stamp(&mut self, actor_fp: &str) -> SyncStamp {
        self.lamport = self.lamport.saturating_add(1);
        SyncStamp {
            seq: self.lamport,
            actor: actor_fp.to_string(),
        }
    }

    /// Returns all active (non-removed) group members.
    pub fn active_members(&self) -> impl Iterator<Item = &GroupMemberState> {
        self.members.iter().filter(|m| !m.removed)
    }

    /// Looks up a member record (active or tombstone) by fingerprint hex.
    #[must_use]
    pub fn member(&self, fp_hex: &str) -> Option<&GroupMemberState> {
        self.members.iter().find(|m| m.fingerprint == fp_hex)
    }

    /// Returns `true` if `fp_hex` is currently an active (non-removed) member.
    #[must_use]
    pub fn is_active_member(&self, fp_hex: &str) -> bool {
        self.member(fp_hex).is_some_and(|m| !m.removed)
    }

    /// Sets the group identity if not already set (or updates it).
    pub fn set_group(&mut self, group: Option<GroupInfo>) {
        self.group = group;
    }

    /// Inserts or updates an active group member, advancing the Lamport clock
    /// if identity/status or address hints changed. Returns `true` if changed.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_member(
        &mut self,
        fingerprint: String,
        name: String,
        public_key_hex: String,
        introduced_by: Option<String>,
        addr_hints: Vec<String>,
        actor_fp: &str,
    ) -> bool {
        let mut normalized_hints = normalize_addr_hints(addr_hints);
        if let Some(idx) = self
            .members
            .iter()
            .position(|m| m.fingerprint == fingerprint)
        {
            let existing = &self.members[idx];
            let was_removed = existing.removed;
            let identity_changed = was_removed
                || existing.name != name
                || existing.public_key_hex != public_key_hex
                || existing.introduced_by != introduced_by;
            let hints_changed =
                !normalized_hints.is_empty() && existing.addr_hints != normalized_hints;
            if !identity_changed && !hints_changed {
                return false;
            }
            if normalized_hints.is_empty() {
                normalized_hints = existing.addr_hints.clone();
            }
            let stamp = self.next_stamp(actor_fp);
            let entry = &mut self.members[idx];
            if identity_changed {
                entry.name = name;
                entry.public_key_hex = public_key_hex;
                entry.introduced_by = introduced_by;
                entry.removed = false;
                entry.stamp = stamp.clone();
            }
            if hints_changed || was_removed {
                entry.addr_hints = normalized_hints;
                entry.addrs_stamp = stamp;
            }
        } else {
            let stamp = self.next_stamp(actor_fp);
            self.members.push(GroupMemberState {
                fingerprint,
                name,
                public_key_hex,
                introduced_by,
                removed: false,
                stamp: stamp.clone(),
                addr_hints: normalized_hints,
                addrs_stamp: stamp,
                position: None,
                displays: None,
            });
            self.members
                .sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        }
        true
    }

    /// Updates only a member's `addr_hints` if active and hints actually differ.
    pub fn update_member_addr_hints(
        &mut self,
        fingerprint: &str,
        addr_hints: Vec<String>,
        actor_fp: &str,
    ) -> bool {
        let normalized = normalize_addr_hints(addr_hints);
        if normalized.is_empty() {
            return false;
        }
        let Some(idx) = self
            .members
            .iter()
            .position(|m| m.fingerprint == fingerprint && !m.removed)
        else {
            return false;
        };
        if self.members[idx].addr_hints == normalized {
            return false;
        }
        let stamp = self.next_stamp(actor_fp);
        self.members[idx].addr_hints = normalized;
        self.members[idx].addrs_stamp = stamp;
        true
    }

    /// Marks `fingerprint` as removed (tombstone). Returns the removed member's
    /// name if it was active.
    pub fn remove_member(&mut self, fingerprint: &str, actor_fp: &str) -> Option<String> {
        let idx = self.active_index(fingerprint)?;
        let stamp = self.next_stamp(actor_fp);
        let member = &mut self.members[idx];
        member.removed = true;
        member.stamp = stamp;
        Some(member.name.clone())
    }

    /// Gives `to` the place `from` was put in, unless `to` already has one. Used
    /// when a PC joins again under a new identity. The place keeps its stamp,
    /// so it keeps its precedence over the PCs that were arranged later.
    pub fn inherit_position(&mut self, from: &str, to: &str) {
        let inherited = self.member(from).and_then(|m| m.position.clone());
        if let Some(idx) = self.active_index(to)
            && self.members[idx].position.is_none()
        {
            self.members[idx].position = inherited;
        }
    }

    fn active_index(&self, fingerprint: &str) -> Option<usize> {
        self.members
            .iter()
            .position(|m| m.fingerprint == fingerprint && !m.removed)
    }

    /// The effective layout of all active members with known displays.
    ///
    /// The PC placed last gives way: a move is settled against the PCs that
    /// were already in place.
    #[must_use]
    pub fn plane(&self) -> Plane {
        let mut members: Vec<&GroupMemberState> = self.active_members().collect();
        members.sort_by_key(|m| {
            let stamp = m.position.as_ref().map(|p| &p.stamp);
            (stamp.is_none(), stamp, &m.fingerprint)
        });
        let pcs: Vec<PcDisplays> = members
            .into_iter()
            .map(|m| PcDisplays {
                pc: m.fingerprint.clone(),
                displays: m
                    .displays
                    .iter()
                    .flat_map(|d| &d.list)
                    .map(|d| PlaneRect {
                        x: d.x,
                        y: d.y,
                        width: d.width,
                        height: d.height,
                    })
                    .collect(),
                position: m.position.as_ref().map(|p| (p.x, p.y)),
            })
            .collect();
        Plane::settle(&pcs)
    }

    /// Records the displays of `fingerprint`. Returns `true` if they changed.
    pub fn set_displays(
        &mut self,
        fingerprint: &str,
        list: Vec<MemberDisplay>,
        actor_fp: &str,
    ) -> bool {
        let Some(idx) = self.active_index(fingerprint) else {
            return false;
        };
        if self.members[idx]
            .displays
            .as_ref()
            .is_some_and(|d| d.list == list)
        {
            return false;
        }
        let stamp = self.next_stamp(actor_fp);
        self.members[idx].displays = Some(MemberDisplays { list, stamp });
        true
    }

    /// Puts the top-left corner of `subject`'s displays at `(x, y)`, or as close
    /// to it as the other PCs allow.
    pub fn set_position(
        &mut self,
        subject: &str,
        position: (i32, i32),
        actor_fp: &str,
    ) -> Result<(), ConfigError> {
        let plane = self.plane();
        self.placed(&plane, subject)?;
        // PCs nobody arranged yet are shown somewhere too. Pin them there first,
        // or they would settle after, and around, the one being moved.
        for pc in plane.pcs() {
            if pc.pc != subject
                && self
                    .member(&pc.pc)
                    .is_some_and(|member| member.position.is_none())
            {
                self.pin(&pc.pc, pc.position(), actor_fp);
            }
        }
        self.pin(subject, position, actor_fp);
        Ok(())
    }

    /// Places `subject` next to `anchor`, lined up with its top or left border.
    /// PCs that are in the way move aside, so the relation always holds.
    pub fn place_beside(
        &mut self,
        subject: &str,
        relation: LayoutRelation,
        anchor: &str,
        actor_fp: &str,
    ) -> Result<(), ConfigError> {
        let plane = self.plane();
        let own = self.placed(&plane, subject)?;
        let at = self.placed(&plane, anchor)?;
        if subject == anchor {
            return Err(layout_error("cannot place a PC relative to itself".into()));
        }
        let position = match relation {
            LayoutRelation::LeftOf => (at.x - own.width, at.y),
            LayoutRelation::RightOf => (at.x + at.width, at.y),
            LayoutRelation::Above => (at.x, at.y - own.height),
            LayoutRelation::Below => (at.x, at.y + at.height),
        };
        // Later pins give way to earlier ones.
        self.pin(anchor, (at.x, at.y), actor_fp);
        self.pin(subject, position, actor_fp);
        for pc in plane.pcs() {
            if pc.pc != anchor && pc.pc != subject {
                self.pin(&pc.pc, pc.position(), actor_fp);
            }
        }
        Ok(())
    }

    fn pin(&mut self, fingerprint: &str, (x, y): (i32, i32), actor_fp: &str) {
        if let Some(idx) = self.active_index(fingerprint) {
            let stamp = self.next_stamp(actor_fp);
            self.members[idx].position = Some(MemberPosition { x, y, stamp });
        }
    }

    /// Bounding box of `fingerprint` in `plane`, or why it has none.
    fn placed(&self, plane: &Plane, fingerprint: &str) -> Result<PlaneRect, ConfigError> {
        plane
            .pc(fingerprint)
            .and_then(|pc| pc.bounds())
            .ok_or_else(|| {
                let name = self
                    .member(fingerprint)
                    .map_or(fingerprint, |m| m.name.as_str());
                layout_error(format!(
                    "the displays of `{name}` are not known yet; connect it once first"
                ))
            })
    }

    /// Merges a remote [`ManagedState`] into `self` using LWW-Element-Set CRDT
    /// semantics.
    ///
    /// Returns an error if `remote` carries no group or belongs to a different
    /// group when `self` already belongs to one.
    pub fn merge_from(&mut self, remote: &Self) -> Result<MergeOutcome, ConfigError> {
        let Some(remote_group) = &remote.group else {
            return Err(ConfigError::Validation {
                file: None,
                rule: "sync.group".to_string(),
                message: "remote sync state has no group identity".to_string(),
            });
        };
        if let Some(local_group) = &self.group
            && local_group.id != remote_group.id
        {
            return Err(ConfigError::Validation {
                file: None,
                rule: "sync.group".to_string(),
                message: format!(
                    "group mismatch: local `{}` vs remote `{}`",
                    local_group.id, remote_group.id
                ),
            });
        }

        let mut outcome = MergeOutcome::default();
        if self.group.is_none() {
            self.group = Some(remote_group.clone());
            outcome.changed = true;
        }

        let prev_plane = self.plane();
        let mut max_seq = self.lamport.max(remote.lamport);
        for m in &remote.members {
            max_seq = max_seq
                .max(m.stamp.seq)
                .max(m.addrs_stamp.seq)
                .max(m.position.as_ref().map_or(0, |p| p.stamp.seq))
                .max(m.displays.as_ref().map_or(0, |d| d.stamp.seq));
        }
        if max_seq > self.lamport {
            self.lamport = max_seq;
        }

        let mut member_map: BTreeMap<String, GroupMemberState> = self
            .members
            .drain(..)
            .map(|m| (m.fingerprint.clone(), m))
            .collect();

        for r in &remote.members {
            if let Some(l) = member_map.get_mut(&r.fingerprint) {
                let was_removed = l.removed;
                if r.stamp > l.stamp {
                    if l.name != r.name
                        || l.public_key_hex != r.public_key_hex
                        || l.introduced_by != r.introduced_by
                        || l.removed != r.removed
                    {
                        outcome.changed = true;
                        outcome.membership_updated = true;
                    }
                    l.name = r.name.clone();
                    l.public_key_hex = r.public_key_hex.clone();
                    l.introduced_by = r.introduced_by.clone();
                    l.removed = r.removed;
                    l.stamp = r.stamp.clone();
                    if was_removed && !l.removed {
                        outcome.joined_members.push(l.fingerprint.clone());
                    } else if !was_removed && l.removed {
                        outcome.removed_members.push(l.fingerprint.clone());
                    }
                }
                if r.addrs_stamp > l.addrs_stamp {
                    if l.addr_hints != r.addr_hints {
                        outcome.changed = true;
                        outcome.membership_updated = true;
                    }
                    l.addr_hints = r.addr_hints.clone();
                    l.addrs_stamp = r.addrs_stamp.clone();
                }
                if r.position.as_ref().map(|p| &p.stamp) > l.position.as_ref().map(|p| &p.stamp) {
                    l.position = r.position.clone();
                    outcome.changed = true;
                }
                if r.displays.as_ref().map(|d| &d.stamp) > l.displays.as_ref().map(|d| &d.stamp) {
                    l.displays = r.displays.clone();
                    outcome.changed = true;
                }
            } else {
                outcome.changed = true;
                outcome.membership_updated = true;
                if !r.removed {
                    outcome.joined_members.push(r.fingerprint.clone());
                }
                member_map.insert(r.fingerprint.clone(), r.clone());
            }
        }
        self.members = member_map.into_values().collect();

        if self.plane() != prev_plane {
            outcome.layout_changed = true;
        }
        Ok(outcome)
    }
}

fn layout_error(message: String) -> ConfigError {
    ConfigError::Validation {
        file: None,
        rule: "layout".to_string(),
        message,
    }
}

fn normalize_addr_hints(hints: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for h in hints {
        let trimmed = h.trim();
        if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out.sort();
    out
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

/// Validates semantic invariants on a [`ManagedState`].
pub fn validate_managed_state(
    file: Option<&Path>,
    state: &ManagedState,
) -> Result<(), ConfigError> {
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

    if let Some(group) = &state.group
        && group.id.trim().is_empty()
    {
        return Err(err("group.id", "group id must not be empty".to_string()));
    }

    let mut seen_members = HashSet::new();
    let mut seen_pks = HashSet::new();
    for member in &state.members {
        if !is_valid_hex(&member.fingerprint, 32) {
            return Err(err(
                "members.fingerprint",
                format!("member `{}` fingerprint must be 32 hex chars", member.name),
            ));
        }
        if !is_valid_hex(&member.public_key_hex, 64) {
            return Err(err(
                "members.public_key_hex",
                format!(
                    "member `{}` public_key_hex must be 64 hex chars",
                    member.name
                ),
            ));
        }
        if member.name.trim().is_empty() {
            return Err(err(
                "members.name",
                "member name must not be empty".to_string(),
            ));
        }
        if let Some(intro) = &member.introduced_by
            && !is_valid_hex(intro, 32)
        {
            return Err(err(
                "members.introduced_by",
                format!("invalid introduced_by fingerprint for `{}`", member.name),
            ));
        }
        let stamps = [
            Some(&member.stamp),
            Some(&member.addrs_stamp),
            member.position.as_ref().map(|p| &p.stamp),
            member.displays.as_ref().map(|d| &d.stamp),
        ];
        if !stamps.iter().flatten().all(|s| is_valid_hex(&s.actor, 32)) {
            return Err(err(
                "members.stamp",
                format!("invalid stamp actor for `{}`", member.name),
            ));
        }
        // Bounds what arithmetic on a synced layout has to cope with.
        let in_range = |v: i32| v.abs() <= MAX_COORDINATE;
        let position_ok = member
            .position
            .as_ref()
            .is_none_or(|p| in_range(p.x) && in_range(p.y));
        let displays_ok = member.displays.iter().flat_map(|d| &d.list).all(|d| {
            in_range(d.x)
                && in_range(d.y)
                && (1..=MAX_COORDINATE).contains(&d.width)
                && (1..=MAX_COORDINATE).contains(&d.height)
        });
        if !position_ok || !displays_ok {
            return Err(err(
                "members.displays",
                format!("layout of `{}` is out of range", member.name),
            ));
        }
        if !seen_members.insert(member.fingerprint.as_str()) {
            return Err(err(
                "members.fingerprint",
                format!("duplicate member fingerprint `{}`", member.fingerprint),
            ));
        }
        if !seen_pks.insert(member.public_key_hex.as_str()) {
            return Err(err(
                "members.public_key_hex",
                format!("duplicate member public key for `{}`", member.name),
            ));
        }
    }

    Ok(())
}

fn is_valid_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn atomic_write_state(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_file(path, bytes, STATE_FILE_NAME, Some(0o700), Some(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(tag: u8) -> String {
        format!("{tag:02x}").repeat(16)
    }

    fn pk(tag: u8) -> String {
        format!("{tag:02x}").repeat(32)
    }

    fn screen(width: i32, height: i32) -> Vec<MemberDisplay> {
        vec![MemberDisplay {
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width,
            height,
        }]
    }

    /// A group of PCs `1..=count`, all with one Full HD display.
    fn group(count: u8) -> ManagedState {
        let mut state = ManagedState::default();
        state.set_group(Some(GroupInfo {
            id: "grp-1".to_string(),
            name: "desk".to_string(),
        }));
        for tag in 1..=count {
            state.upsert_member(
                fp(tag),
                format!("pc-{tag}"),
                pk(tag),
                None,
                vec![format!("127.0.0.1:{}", 1000 + u16::from(tag))],
                &fp(1),
            );
            state.set_displays(&fp(tag), screen(1920, 1080), &fp(tag));
        }
        state
    }

    fn position(state: &ManagedState, tag: u8) -> (i32, i32) {
        state.plane().pc(&fp(tag)).unwrap().position()
    }

    #[test]
    fn relations_place_pcs_and_survive_a_round_trip() {
        let mut state = group(4);
        let me = fp(1);
        state
            .place_beside(&fp(2), LayoutRelation::LeftOf, &fp(1), &me)
            .unwrap();
        state
            .place_beside(&fp(3), LayoutRelation::RightOf, &fp(1), &me)
            .unwrap();
        state
            .place_beside(&fp(4), LayoutRelation::Below, &fp(1), &me)
            .unwrap();
        let plane = state.plane();
        let neighbor = |tag, side| plane.neighbor(&fp(tag), side).map(str::to_string);
        assert_eq!(neighbor(1, LayoutDirection::Left), Some(fp(2)));
        assert_eq!(neighbor(1, LayoutDirection::Right), Some(fp(3)));
        assert_eq!(neighbor(1, LayoutDirection::Down), Some(fp(4)));
        assert_eq!(neighbor(4, LayoutDirection::Up), Some(fp(1)));

        let rendered = render_managed_state(&state).unwrap();
        assert!(rendered.starts_with(MANAGED_STATE_HEADER));
        assert_eq!(parse_managed_state(None, &rendered).unwrap(), state);

        state.remove_member(&fp(3), &me);
        assert!(state.plane().pc(&fp(3)).is_none());
        assert!(
            state
                .place_beside(&fp(3), LayoutRelation::Above, &fp(1), &me)
                .is_err()
        );
    }

    #[test]
    fn moving_a_pc_leaves_the_others_where_they_were_shown() {
        let mut state = group(3);
        // Nobody arranged anything: side by side.
        assert_eq!(position(&state, 3), (3840, 0));
        state.set_position(&fp(1), (3000, 1080), &fp(1)).unwrap();
        assert_eq!(position(&state, 2), (1920, 0));
        assert_eq!(position(&state, 3), (3840, 0));
        assert_eq!(position(&state, 1), (3000, 1080));
    }

    #[test]
    fn a_relation_holds_even_if_its_place_is_taken() {
        let mut state = group(3);
        let me = fp(1);
        // PC 1 is already where PC 3 is asked to go.
        state
            .place_beside(&fp(3), LayoutRelation::LeftOf, &fp(2), &me)
            .unwrap();
        let (two, three) = (position(&state, 2), position(&state, 3));
        assert_eq!(three, (two.0 - 1920, two.1));
        assert!(state.plane().pc(&fp(1)).is_some());
    }

    #[test]
    fn a_pc_without_known_displays_cannot_be_placed() {
        let mut state = group(1);
        state.upsert_member(fp(9), "new".into(), pk(9), None, Vec::new(), &fp(1));
        let err = state.set_position(&fp(9), (0, 0), &fp(1)).unwrap_err();
        assert!(err.to_string().contains("`new`"), "{err}");
    }

    #[test]
    fn merging_converges_in_any_order_and_keeps_tombstones() {
        let base = group(3);
        let (mut a, mut b, mut c) = (base.clone(), base.clone(), base);
        a.set_position(&fp(1), (0, 2000), &fp(1)).unwrap();
        b.set_position(&fp(1), (-5000, 0), &fp(2)).unwrap();
        b.set_displays(&fp(2), screen(2560, 1440), &fp(2));
        c.upsert_member(fp(4), "pc-4".into(), pk(4), None, Vec::new(), &fp(3));

        let _ = a.merge_from(&b).unwrap();
        let _ = a.merge_from(&c).unwrap();
        let _ = c.merge_from(&b).unwrap();
        let _ = c.merge_from(&a).unwrap();
        let _ = b.merge_from(&c).unwrap();
        assert_eq!(a.members, b.members);
        assert_eq!(b.members, c.members);
        assert_eq!(a.plane(), b.plane());
        assert!(!a.merge_from(&b).unwrap().changed);

        // A stale copy cannot bring a removed member back.
        let stale = a.clone();
        assert_eq!(a.remove_member(&fp(3), &fp(1)), Some("pc-3".to_string()));
        assert!(!a.merge_from(&stale).unwrap().changed);
        assert!(!a.is_active_member(&fp(3)));
    }

    #[test]
    fn only_effective_layout_changes_are_reported() {
        let mut a = group(2);
        let mut b = a.clone();
        b.set_position(&fp(2), (1920, 300), &fp(2)).unwrap();
        assert!(a.merge_from(&b).unwrap().layout_changed);
        // Pinning a PC where it already is changes the state, not the layout.
        b.set_position(&fp(2), (1920, 300), &fp(2)).unwrap();
        let outcome = a.merge_from(&b).unwrap();
        assert!(outcome.changed && !outcome.layout_changed);
    }

    #[test]
    fn a_new_identity_inherits_the_place_of_the_old_one() {
        let mut state = group(2);
        state.set_position(&fp(2), (0, -1080), &fp(1)).unwrap();
        state.upsert_member(fp(5), "pc-2".into(), pk(5), None, Vec::new(), &fp(1));
        state.set_displays(&fp(5), screen(1920, 1080), &fp(5));
        state.remove_member(&fp(2), &fp(1));
        state.inherit_position(&fp(2), &fp(5));
        assert_eq!(position(&state, 5), (0, -1080));
    }
}
