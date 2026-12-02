//! Core-managed `.ctmt` persistent state (`state.ctmt`).
//!
//! Written exclusively by `omniput-core` (atomically, using map-only cotomet
//! syntax so it round-trips cleanly through `serde_cotomet`), with a header
//! comment noting that the file is managed by omniput.
//!
//! # Sync & Convergence Model
//!
//! [`ManagedState`] syncs only the two things that must agree across a group:
//! group membership ([`GroupMemberState`]) and screen layout
//! ([`LayoutEntry`]). Both use a versioned Last-Writer-Wins Element Set
//! (LWW-Element-Set) with explicit tombstones (`removed` on members,
//! `active = false` on layout entries) and a per-node persisted Lamport clock
//! ([`SyncStamp`] = `(seq, actor_fingerprint)`).
//!
//! - Merging two states takes the maximum `SyncStamp` per key (commutative,
//!   associative, idempotent), guaranteeing strong eventual consistency across
//!   online, offline/reconnecting, and concurrently editing nodes.
//! - [`ManagedState::adjacencies`] is deterministically materialized from
//!   `layout_entries` (sorted descending by `stamp`) while enforcing 1-to-1
//!   directional slots, acyclicity per axis, and exclusion of removed members.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::{ConfigError, GroupInfo, from_cotomet_str};

/// Current schema version for `state.ctmt`.
pub const STATE_VERSION: u32 = 2;

const STATE_FILE_NAME: &str = "state.ctmt";
const LOCAL_FALLBACK_ACTOR: &str = "00000000000000000000000000000000";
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
}

/// Synced directed layout entry (or tombstone when `active == false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutEntry {
    pub first: String,
    pub axis: LayoutAxis,
    pub second: String,
    pub active: bool,
    pub stamp: SyncStamp,
}

/// Summary of changes observed while merging a remote [`ManagedState`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOutcome {
    /// `true` if any field of local state changed.
    pub changed: bool,
    /// `true` if `adjacencies` (effective layout) changed.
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
    #[serde(default)]
    pub layout_entries: Vec<LayoutEntry>,
    #[serde(default)]
    pub adjacencies: Vec<LayoutAdjacency>,
}

impl Default for ManagedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            group: None,
            lamport: 0,
            members: Vec::new(),
            layout_entries: Vec::new(),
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
            });
            self.members
                .sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        }
        self.recompute_adjacencies();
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

    /// Marks `fingerprint` as removed (tombstone) and tombstones any active
    /// layout entries referencing that PC's name unless another active member
    /// still uses that name. Returns the removed member's name if it was active.
    pub fn remove_member(&mut self, fingerprint: &str, actor_fp: &str) -> Option<String> {
        self.remove_member_internal(fingerprint, actor_fp, false)
    }

    /// Marks `fingerprint` as removed (tombstone) while keeping existing layout
    /// entries intact (used when replacing an offline member with a newly paired
    /// identity that takes over the same name).
    pub fn remove_member_preserving_layout(
        &mut self,
        fingerprint: &str,
        actor_fp: &str,
    ) -> Option<String> {
        self.remove_member_internal(fingerprint, actor_fp, true)
    }

    fn remove_member_internal(
        &mut self,
        fingerprint: &str,
        actor_fp: &str,
        preserve_layout: bool,
    ) -> Option<String> {
        let idx = self
            .members
            .iter()
            .position(|m| m.fingerprint == fingerprint && !m.removed)?;
        let stamp = self.next_stamp(actor_fp);
        let name = self.members[idx].name.clone();
        self.members[idx].removed = true;
        self.members[idx].stamp = stamp.clone();
        let name_still_active = self.members.iter().any(|m| !m.removed && m.name == name);
        if !preserve_layout && !name_still_active {
            for entry in &mut self.layout_entries {
                if entry.active && (entry.first == name || entry.second == name) {
                    entry.active = false;
                    entry.stamp = stamp.clone();
                }
            }
        }
        self.recompute_adjacencies();
        Some(name)
    }

    /// Places `subject` relative to `anchor` (`subject <relation> anchor`),
    /// enforcing 1-to-1 edge adjacency and acyclicity per axis.
    pub fn set_layout(
        &mut self,
        subject: &str,
        relation: LayoutRelation,
        anchor: &str,
    ) -> Result<(), ConfigError> {
        self.set_layout_as(subject, relation, anchor, LOCAL_FALLBACK_ACTOR)
    }

    /// Places `subject` relative to `anchor` attributed to `actor_fp`.
    pub fn set_layout_as(
        &mut self,
        subject: &str,
        relation: LayoutRelation,
        anchor: &str,
        actor_fp: &str,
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

        let mut candidate_adj = self.adjacencies.clone();
        candidate_adj.retain(|adj| !edge_conflicts(adj, &first, axis, &second));

        if would_create_axis_cycle(&candidate_adj, axis, &first, &second) {
            return Err(ConfigError::Validation {
                file: None,
                rule: "layout".to_string(),
                message: format!(
                    "placing `{first}` before `{second}` on {axis:?} axis creates a cycle"
                ),
            });
        }

        let stamp = self.next_stamp(actor_fp);
        let mut found = false;
        for entry in &mut self.layout_entries {
            if entry.first == first && entry.axis == axis && entry.second == second {
                entry.active = true;
                entry.stamp = stamp.clone();
                found = true;
            } else if entry.active && entry_conflicts(entry, &first, axis, &second) {
                entry.active = false;
                entry.stamp = stamp.clone();
            }
        }
        if !found {
            self.layout_entries.push(LayoutEntry {
                first,
                axis,
                second,
                active: true,
                stamp,
            });
            sort_layout_entries(&mut self.layout_entries);
        }
        self.recompute_adjacencies();
        Ok(())
    }

    /// Removes all layout adjacencies referencing `pc`. Returns `true` if any changed.
    pub fn remove_pc(&mut self, pc: &str) -> bool {
        self.remove_pc_as(pc, LOCAL_FALLBACK_ACTOR)
    }

    /// Removes all layout adjacencies referencing `pc`, attributed to `actor_fp`.
    pub fn remove_pc_as(&mut self, pc: &str, actor_fp: &str) -> bool {
        let has_active = self
            .layout_entries
            .iter()
            .any(|e| e.active && (e.first == pc || e.second == pc));
        if !has_active {
            return false;
        }
        let stamp = self.next_stamp(actor_fp);
        for entry in &mut self.layout_entries {
            if entry.active && (entry.first == pc || entry.second == pc) {
                entry.active = false;
                entry.stamp = stamp.clone();
            }
        }
        self.recompute_adjacencies();
        true
    }

    /// Recomputes [`Self::adjacencies`] deterministically from [`Self::layout_entries`]
    /// and [`Self::members`].
    pub fn recompute_adjacencies(&mut self) {
        self.adjacencies = materialize_adjacencies(&self.layout_entries, &self.members);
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

        let prev_adj = self.adjacencies.clone();
        let mut max_seq = self.lamport.max(remote.lamport);
        for m in &remote.members {
            max_seq = max_seq.max(m.stamp.seq).max(m.addrs_stamp.seq);
        }
        for e in &remote.layout_entries {
            max_seq = max_seq.max(e.stamp.seq);
        }
        if max_seq > self.lamport {
            self.lamport = max_seq;
        }

        // 1. Merge members by fingerprint.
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

        // 2. Merge layout entries by (first, axis, second).
        let mut layout_map: BTreeMap<(String, LayoutAxis, String), LayoutEntry> = self
            .layout_entries
            .drain(..)
            .map(|e| ((e.first.clone(), e.axis, e.second.clone()), e))
            .collect();

        for r in &remote.layout_entries {
            let key = (r.first.clone(), r.axis, r.second.clone());
            if let Some(l) = layout_map.get_mut(&key) {
                // At identical stamp, prefer tombstone so deletions cannot flicker.
                let r_wins = r.stamp > l.stamp || (r.stamp == l.stamp && !r.active && l.active);
                if r_wins {
                    if l.active != r.active || l.stamp != r.stamp {
                        outcome.changed = true;
                    }
                    *l = r.clone();
                }
            } else {
                outcome.changed = true;
                layout_map.insert(key, r.clone());
            }
        }
        self.layout_entries = layout_map.into_values().collect();
        sort_layout_entries(&mut self.layout_entries);

        self.recompute_adjacencies();
        if self.adjacencies != prev_adj {
            outcome.layout_changed = true;
            outcome.changed = true;
        }
        Ok(outcome)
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

fn sort_layout_entries(entries: &mut [LayoutEntry]) {
    entries.sort_by(|a, b| (&a.first, a.axis, &a.second).cmp(&(&b.first, b.axis, &b.second)));
}

fn edge_conflicts(adj: &LayoutAdjacency, first: &str, axis: LayoutAxis, second: &str) -> bool {
    let same_pair = (adj.first == first && adj.second == second)
        || (adj.first == second && adj.second == first);
    let conflicts_slot = adj.axis == axis && (adj.first == first || adj.second == second);
    same_pair || conflicts_slot
}

fn entry_conflicts(entry: &LayoutEntry, first: &str, axis: LayoutAxis, second: &str) -> bool {
    let same_pair = (entry.first == first && entry.second == second)
        || (entry.first == second && entry.second == first);
    let conflicts_slot = entry.axis == axis && (entry.first == first || entry.second == second);
    same_pair || conflicts_slot
}

/// Deterministically materializes a conflict-free, acyclic set of
/// [`LayoutAdjacency`] links from synced `layout_entries` and `members`.
#[must_use]
pub fn materialize_adjacencies(
    layout_entries: &[LayoutEntry],
    members: &[GroupMemberState],
) -> Vec<LayoutAdjacency> {
    let active_names: HashSet<&str> = members
        .iter()
        .filter(|m| !m.removed)
        .map(|m| m.name.as_str())
        .collect();
    let removed_only_names: HashSet<&str> = members
        .iter()
        .filter(|m| m.removed && !active_names.contains(m.name.as_str()))
        .map(|m| m.name.as_str())
        .collect();

    let mut candidates: Vec<&LayoutEntry> = layout_entries
        .iter()
        .filter(|e| {
            e.active
                && !e.first.trim().is_empty()
                && !e.second.trim().is_empty()
                && e.first != e.second
                && !removed_only_names.contains(e.first.as_str())
                && !removed_only_names.contains(e.second.as_str())
        })
        .collect();

    // Highest stamp wins; canonical edge tuple breaks any synthetic tie.
    candidates.sort_by(|a, b| {
        b.stamp
            .cmp(&a.stamp)
            .then_with(|| (&a.first, a.axis, &a.second).cmp(&(&b.first, b.axis, &b.second)))
    });

    let mut out = Vec::new();
    for entry in candidates {
        if out
            .iter()
            .any(|adj| edge_conflicts(adj, &entry.first, entry.axis, &entry.second))
        {
            continue;
        }
        if would_create_axis_cycle(&out, entry.axis, &entry.first, &entry.second) {
            continue;
        }
        out.push(LayoutAdjacency {
            first: entry.first.clone(),
            axis: entry.axis,
            second: entry.second.clone(),
        });
    }
    out.sort();
    out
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
    let mut state: ManagedState = from_cotomet_str(file, src)?;
    validate_managed_state(file, &state)?;
    state.recompute_adjacencies();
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
        if !is_valid_hex(&member.stamp.actor, 32) || !is_valid_hex(&member.addrs_stamp.actor, 32) {
            return Err(err(
                "members.stamp",
                format!("invalid stamp actor for `{}`", member.name),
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

    let mut seen_entries = HashSet::new();
    for entry in &state.layout_entries {
        if entry.first.trim().is_empty() || entry.second.trim().is_empty() {
            return Err(err(
                "layout_entries",
                "PC names in layout entry must not be empty".to_string(),
            ));
        }
        if entry.first == entry.second {
            return Err(err(
                "layout_entries",
                format!("self-referential layout entry on `{}`", entry.first),
            ));
        }
        if !is_valid_hex(&entry.stamp.actor, 32) {
            return Err(err(
                "layout_entries.stamp",
                "layout entry stamp actor must be 32 hex chars".to_string(),
            ));
        }
        if !seen_entries.insert((entry.first.as_str(), entry.axis, entry.second.as_str())) {
            return Err(err(
                "layout_entries",
                format!(
                    "duplicate layout entry ({}, {:?}, {})",
                    entry.first, entry.axis, entry.second
                ),
            ));
        }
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

fn is_valid_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit())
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

    fn fp(tag: u8) -> String {
        format!("{tag:02x}").repeat(16)
    }

    fn pk(tag: u8) -> String {
        format!("{tag:02x}").repeat(32)
    }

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

        // Removing a peer removes all its edges cleanly with tombstones
        assert!(state.remove_pc("desktop"));
        assert!(state.adjacencies.is_empty());
        assert!(state.layout_entries.iter().all(|e| !e.active));
    }

    #[test]
    fn crdt_merge_is_commutative_associative_idempotent_and_preserves_tombstones() {
        let grp = GroupInfo {
            id: "grp-1".to_string(),
            name: "desk".to_string(),
        };
        let fp_a = fp(0x0A);
        let fp_b = fp(0x0B);
        let fp_c = fp(0x0C);

        let mut s_base = ManagedState::default();
        s_base.set_group(Some(grp));
        s_base.upsert_member(
            fp_a.clone(),
            "pc-a".into(),
            pk(1),
            None,
            vec!["127.0.0.1:1001".into()],
            &fp_a,
        );
        s_base.upsert_member(
            fp_b.clone(),
            "pc-b".into(),
            pk(2),
            None,
            vec!["127.0.0.1:1002".into()],
            &fp_a,
        );
        s_base
            .set_layout_as("pc-a", LayoutRelation::LeftOf, "pc-b", &fp_a)
            .unwrap();

        // Concurrent edits on A and B, plus C joining via B.
        let mut s_a = s_base.clone();
        let mut s_b = s_base.clone();
        let mut s_c = s_base.clone();

        // A places pc-a above pc-b (conflicts with pc-a left-of pc-b).
        s_a.set_layout_as("pc-a", LayoutRelation::Above, "pc-b", &fp_a)
            .unwrap();
        // B introduces pc-c and places pc-b left-of pc-a (higher actor fp_b > fp_a at same seq).
        s_b.upsert_member(
            fp_c.clone(),
            "pc-c".into(),
            pk(3),
            Some(fp_b.clone()),
            vec!["127.0.0.1:1003".into()],
            &fp_b,
        );
        s_b.set_layout_as("pc-b", LayoutRelation::LeftOf, "pc-a", &fp_b)
            .unwrap();

        // Merge in different orders on A, B, C.
        let _ = s_a.merge_from(&s_b).unwrap();
        let _ = s_b.merge_from(&s_a).unwrap();
        let _ = s_c.merge_from(&s_b).unwrap();
        let _ = s_c.merge_from(&s_a).unwrap();

        assert_eq!(s_a.members, s_b.members);
        assert_eq!(s_b.members, s_c.members);
        assert_eq!(s_a.layout_entries, s_b.layout_entries);
        assert_eq!(s_b.layout_entries, s_c.layout_entries);
        assert_eq!(s_a.adjacencies, s_b.adjacencies);
        assert_eq!(s_b.adjacencies, s_c.adjacencies);

        // Idempotence: merging again produces no change.
        let again = s_a.merge_from(&s_b).unwrap();
        assert!(!again.changed);

        // Tombstone prevents stale state from resurrecting a removed member or layout.
        let s_stale = s_c.clone();
        assert_eq!(s_a.remove_member(&fp_c, &fp_a), Some("pc-c".to_string()));
        let after_stale = s_a.merge_from(&s_stale).unwrap();
        assert!(!after_stale.changed);
        assert!(!s_a.is_active_member(&fp_c));

        // Even an address hint update at a lower stamp or concurrent addrs_stamp cannot resurrect C.
        let _ = s_c.update_member_addr_hints(&fp_c, vec!["127.0.0.1:9999".into()], &fp_b);
        let _ = s_a.merge_from(&s_c).unwrap();
        assert!(!s_a.is_active_member(&fp_c));
    }

    #[test]
    fn removing_duplicate_member_preserves_layout_for_remaining_active_member() {
        let fp_live = fp(0x5E);
        let fp_stale = fp(0xBA);
        let fp_other = fp(0x11);

        let mut state = ManagedState::default();
        state.set_group(Some(GroupInfo {
            id: "grp-dup".to_string(),
            name: "default".to_string(),
        }));
        state.upsert_member(
            fp_other.clone(),
            "hyprland".into(),
            pk(1),
            None,
            Vec::new(),
            &fp_other,
        );
        state.upsert_member(
            fp_live.clone(),
            "windows".into(),
            pk(2),
            None,
            Vec::new(),
            &fp_other,
        );
        state.upsert_member(
            fp_stale.clone(),
            "windows".into(),
            pk(3),
            None,
            Vec::new(),
            &fp_other,
        );
        state
            .set_layout_as("hyprland", LayoutRelation::LeftOf, "windows", &fp_other)
            .unwrap();
        assert_eq!(state.adjacencies.len(), 1);

        // Removing the stale duplicate keeps the layout entry for the live member.
        assert_eq!(
            state.remove_member(&fp_stale, &fp_other),
            Some("windows".to_string())
        );
        assert_eq!(state.adjacencies.len(), 1);
        assert!(state.is_active_member(&fp_live));
        assert!(!state.is_active_member(&fp_stale));

        // Removing the last active member with that name tombstones the layout entry.
        assert_eq!(
            state.remove_member(&fp_live, &fp_other),
            Some("windows".to_string())
        );
        assert!(state.adjacencies.is_empty());
    }
}
