//! Multi-overlay editor draft model, legacy config migration, validation, and
//! `.ctmt` rendering for the `Overlays` page in `omniput-gui`.

use std::collections::{BTreeSet, HashSet};

use omniput_proto::KeyCode;
use serde::{Deserialize, Serialize};

/// Default global hotkey for the primary popup overlay.
pub const DEFAULT_HOTKEY: &str = "ctrl+alt+space";

/// Default synthesized popup overlay ID when migrating a legacy flat config.
pub const DEFAULT_POPUP_ID: &str = "default-popup";

/// Default synthesized pinned overlay ID when migrating a legacy flat config.
pub const DEFAULT_PINNED_ID: &str = "default-pinned";

/// Maximum length of an overlay entry `id`.
pub const MAX_OVERLAY_ID_LEN: usize = 64;

/// Allowed column count range for grid/sectioned-grid layouts.
pub const MIN_GRID_COLUMNS: u32 = 1;
pub const MAX_GRID_COLUMNS: u32 = 6;

/// Minimum, maximum, and default grid tile dimensions in logical pixels.
pub const MIN_GRID_TILE_WIDTH: u32 = 44;
pub const MAX_GRID_TILE_WIDTH: u32 = 320;
pub const DEFAULT_GRID_TILE_WIDTH: u32 = 136;

pub const MIN_GRID_TILE_HEIGHT: u32 = 28;
pub const MAX_GRID_TILE_HEIGHT: u32 = 120;
pub const DEFAULT_GRID_TILE_HEIGHT: u32 = 38;

/// All supported grid resize mode wire values in UI display order.
pub const GRID_RESIZE_MODE_VALUES: &[&str] = &["reflow", "scale"];

/// Display labels corresponding 1:1 to [`GRID_RESIZE_MODE_VALUES`].
pub const GRID_RESIZE_MODE_LABELS: &[&str] = &["Reflow", "Scale"];

/// All supported grid tile display mode wire values in UI display order.
pub const GRID_TILE_DISPLAY_VALUES: &[&str] = &["auto", "icon_label", "icon_only", "label_only"];

/// Display labels corresponding 1:1 to [`GRID_TILE_DISPLAY_VALUES`].
pub const GRID_TILE_DISPLAY_LABELS: &[&str] = &["Auto", "Icon + Label", "Icon Only", "Label Only"];

/// Special icon value that explicitly suppresses the default action icon.
pub const ICON_NONE: &str = "none";

/// Curated catalog of built-in Tabler icon slugs matching `modules/overlay/src/config.rs`.
pub const BUILTIN_ICONS: &[&str] = &[
    "adjustments",
    "arrow-back",
    "arrow-forward",
    "arrows-maximize",
    "bolt",
    "browser",
    "camera",
    "check",
    "clipboard",
    "code",
    "copy",
    "device-desktop",
    "eye",
    "eye-off",
    "file",
    "flame",
    "folder",
    "home",
    "keyboard",
    "layout-grid",
    "lock",
    "lock-open",
    "microphone",
    "microphone-off",
    "minus",
    "moon",
    "music",
    "pin",
    "player-pause",
    "player-play",
    "player-track-next",
    "player-track-prev",
    "plus",
    "power",
    "refresh",
    "restore",
    "scissors",
    "search",
    "settings",
    "star",
    "sun",
    "terminal",
    "toggle-left",
    "users",
    "volume",
    "volume-off",
    "x",
];

/// Maximum pinned HUD edge margin in logical pixels.
pub const MAX_PINNED_MARGIN: u32 = 200;

/// Minimum, maximum, and default radial wheel geometry in logical pixels.
pub const MIN_RADIAL_CENTER_RADIUS: u32 = 16;
pub const MAX_RADIAL_CENTER_RADIUS: u32 = 120;
pub const DEFAULT_RADIAL_CENTER_RADIUS: u32 = 44;

pub const MIN_RADIAL_INNER_RADIUS: u32 = 20;
pub const MAX_RADIAL_INNER_RADIUS: u32 = 160;
pub const DEFAULT_RADIAL_INNER_RADIUS: u32 = 48;

pub const MIN_RADIAL_OUTER_RADIUS: u32 = 80;
pub const MAX_RADIAL_OUTER_RADIUS: u32 = 300;
pub const DEFAULT_RADIAL_OUTER_RADIUS: u32 = 170;

pub const MIN_RADIAL_RING_THICKNESS: u32 = 32;

pub const MAX_RADIAL_SECTOR_GAP: u32 = 24;
pub const DEFAULT_RADIAL_SECTOR_GAP: u32 = 4;

/// Minimum, maximum, and default pie menu geometry in logical pixels.
pub const MIN_PIE_CENTER_RADIUS: u32 = 14;
pub const MAX_PIE_CENTER_RADIUS: u32 = 60;
pub const DEFAULT_PIE_CENTER_RADIUS: u32 = 28;

pub const MIN_PIE_ORBIT_RADIUS: u32 = 36;
pub const MAX_PIE_ORBIT_RADIUS: u32 = 160;
pub const DEFAULT_PIE_ORBIT_RADIUS: u32 = 84;

pub const MIN_PIE_ITEM_WIDTH: u32 = 84;
pub const MAX_PIE_ITEM_WIDTH: u32 = 180;
pub const DEFAULT_PIE_ITEM_WIDTH: u32 = 128;

pub const MAX_PIE_ITEM_GAP: u32 = 20;
pub const DEFAULT_PIE_ITEM_GAP: u32 = 8;

/// Maximum number of keys in a `keys:...` action chord.
pub const MAX_CHORD_KEYS: usize = 8;

/// All supported pinned anchor wire values in UI display order.
pub const ANCHOR_VALUES: &[&str] = &[
    "top-left",
    "top-right",
    "bottom-left",
    "bottom-right",
    "top",
    "bottom",
    "left",
    "right",
];

/// Display labels corresponding 1:1 to [`ANCHOR_VALUES`].
pub const ANCHOR_LABELS: &[&str] = &[
    "Top-Left",
    "Top-Right",
    "Bottom-Left",
    "Bottom-Right",
    "Top",
    "Bottom",
    "Left",
    "Right",
];

/// Structured kind of an overlay item action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    ReturnHome,
    OnlinePeers,
    GoToPeer,
    ToggleRemap,
    ToggleOverlay,
    SendKeys,
    TogglePointerMode,
    NextDisplay,
    PreviousDisplay,
    ToggleAllDisplays,
    TabletDisplay,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReturnHome => "home",
            Self::OnlinePeers => "peers",
            Self::GoToPeer => "go",
            Self::ToggleRemap => "toggle_remap",
            Self::ToggleOverlay => "toggle_overlay",
            Self::SendKeys => "keys",
            Self::TogglePointerMode => "toggle_pointer_mode",
            Self::NextDisplay => "next_display",
            Self::PreviousDisplay => "prev_display",
            Self::ToggleAllDisplays => "toggle_all_displays",
            Self::TabletDisplay => "display",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::ReturnHome => "Return Home",
            Self::OnlinePeers => "Online Peers (Dynamic)",
            Self::GoToPeer => "Go to Peer",
            Self::ToggleRemap => "Toggle Remap",
            Self::ToggleOverlay => "Toggle Overlay",
            Self::SendKeys => "Send Key Chord",
            Self::TogglePointerMode => "Toggle Tablet Mode",
            Self::NextDisplay => "Tablet: Next Display",
            Self::PreviousDisplay => "Tablet: Previous Display",
            Self::ToggleAllDisplays => "Tablet: Toggle All Displays",
            Self::TabletDisplay => "Tablet: Go to Display",
        }
    }
}

/// Parsed representation of an [`OverlayItemDraft::action`] string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedItemAction {
    pub kind: ActionKind,
    pub peer: String,
    pub overlay_id: String,
    pub display: String,
    pub keys: Vec<String>,
}

impl ParsedItemAction {
    fn of(kind: ActionKind) -> Self {
        Self {
            kind,
            peer: String::new(),
            overlay_id: String::new(),
            display: String::new(),
            keys: Vec::new(),
        }
    }
}

/// Parses an item action string into structured fields for the inspector UI.
pub fn parse_item_action(action: &str) -> ParsedItemAction {
    let trimmed = action.trim();
    if let Some(id) = trimmed.strip_prefix("toggle_overlay:") {
        return ParsedItemAction {
            overlay_id: id.trim().to_string(),
            ..ParsedItemAction::of(ActionKind::ToggleOverlay)
        };
    }
    if let Some(peer) = trimmed.strip_prefix("go:") {
        return ParsedItemAction {
            peer: peer.trim().to_string(),
            ..ParsedItemAction::of(ActionKind::GoToPeer)
        };
    }
    if let Some(display) = trimmed.strip_prefix("display:") {
        return ParsedItemAction {
            display: display.trim().to_string(),
            ..ParsedItemAction::of(ActionKind::TabletDisplay)
        };
    }
    if let Some(chord) = trimmed.strip_prefix("keys:") {
        return ParsedItemAction {
            keys: chord
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            ..ParsedItemAction::of(ActionKind::SendKeys)
        };
    }
    ParsedItemAction::of(match trimmed {
        "peers" => ActionKind::OnlinePeers,
        "toggle_remap" => ActionKind::ToggleRemap,
        "toggle_pointer_mode" => ActionKind::TogglePointerMode,
        "next_display" => ActionKind::NextDisplay,
        "prev_display" => ActionKind::PreviousDisplay,
        "toggle_all_displays" => ActionKind::ToggleAllDisplays,
        _ => ActionKind::ReturnHome,
    })
}

/// Formats structured action fields back into the canonical wire string.
pub fn format_item_action(action: &ParsedItemAction) -> String {
    match action.kind {
        ActionKind::ToggleOverlay => format!("toggle_overlay:{}", action.overlay_id.trim()),
        ActionKind::GoToPeer => format!("go:{}", action.peer.trim()),
        ActionKind::TabletDisplay => format!("display:{}", action.display.trim()),
        ActionKind::SendKeys => format!("keys:{}", action.keys.join("+")),
        kind => kind.as_str().to_string(),
    }
}

/// Short human-readable badge text describing an item action.
pub fn format_action_badge(action: &str) -> String {
    let parsed = parse_item_action(action);
    match parsed.kind {
        ActionKind::ReturnHome => "Home".to_string(),
        ActionKind::OnlinePeers => "Dynamic Peers".to_string(),
        ActionKind::ToggleRemap => "Toggle Remap".to_string(),
        kind @ (ActionKind::TogglePointerMode
        | ActionKind::NextDisplay
        | ActionKind::PreviousDisplay
        | ActionKind::ToggleAllDisplays) => kind.display_label().to_string(),
        ActionKind::TabletDisplay => {
            if parsed.display.is_empty() {
                "Display: (unset)".to_string()
            } else {
                format!("Display: {}", parsed.display)
            }
        }
        ActionKind::ToggleOverlay => {
            if parsed.overlay_id.is_empty() {
                "Toggle: (unset)".to_string()
            } else {
                format!("Toggle: {}", parsed.overlay_id)
            }
        }
        ActionKind::GoToPeer => {
            if parsed.peer.is_empty() {
                "Go: (unset)".to_string()
            } else {
                format!("Go: {}", parsed.peer)
            }
        }
        ActionKind::SendKeys => {
            if parsed.keys.is_empty() {
                "Keys: (none)".to_string()
            } else {
                parsed.keys.join(" + ")
            }
        }
    }
}

/// Returns `true` if `name` is `"none"` or a curated built-in Tabler icon slug.
pub fn is_valid_icon_name(name: &str) -> bool {
    name == ICON_NONE || BUILTIN_ICONS.contains(&name)
}

/// Returns the default built-in Tabler icon slug for an [`ActionKind`].
pub fn default_icon_for_action_kind(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::ReturnHome => "home",
        ActionKind::OnlinePeers => "users",
        ActionKind::GoToPeer
        | ActionKind::NextDisplay
        | ActionKind::PreviousDisplay
        | ActionKind::ToggleAllDisplays
        | ActionKind::TabletDisplay => "device-desktop",
        ActionKind::ToggleRemap => "toggle-left",
        ActionKind::TogglePointerMode => "toggle-left",
        ActionKind::ToggleOverlay => "layout-grid",
        ActionKind::SendKeys => "keyboard",
    }
}

/// Resolves the effective Tabler icon slug for an item, applying action defaults
/// when `configured` is empty and returning `None` when `configured` is `"none"`.
pub fn resolve_item_icon_slug(configured: &str, action: &str) -> Option<String> {
    let trimmed = configured.trim();
    if trimmed == ICON_NONE {
        return None;
    }
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    let parsed = parse_item_action(action);
    Some(default_icon_for_action_kind(parsed.kind).to_string())
}

/// Human-readable label for the Item Icon selector dropdown.
pub fn icon_display_label(icon: &str) -> String {
    match icon.trim() {
        "" => "Auto".to_string(),
        ICON_NONE => "None".to_string(),
        other => other.to_string(),
    }
}

/// Maps an icon selector dropdown index (`0` = Auto, `1` = None, `2..` = `BUILTIN_ICONS`)
/// back to the stored icon string.
pub fn icon_value_from_index(idx: usize) -> Option<String> {
    match idx {
        0 => Some(String::new()),
        1 => Some(ICON_NONE.to_string()),
        n => BUILTIN_ICONS.get(n - 2).map(|slug| (*slug).to_string()),
    }
}

/// Returns `true` if the action expands dynamically at runtime (`"peers"`).
pub fn is_dynamic_action(action: &str) -> bool {
    action.trim() == "peers"
}

/// Editable draft for a single overlay tile/item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayItemDraft {
    pub label: String,
    pub subtitle: String,
    /// `""` = Auto (action default), `"none"` = hidden, or a curated Tabler slug.
    pub icon: String,
    pub action: String,
}

/// Editable draft for a section containing ordered items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySectionDraft {
    pub title: String,
    pub items: Vec<OverlayItemDraft>,
}

/// Editable draft for one overlay entry in `overlay.overlays`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayEntryDraft {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub mode: String,
    pub style: String,
    pub hotkey: String,
    pub columns: u32,
    pub anchor: String,
    pub margin: u32,
    pub grid_resize_mode: String,
    pub grid_tile_display: String,
    pub grid_tile_width: u32,
    pub grid_tile_height: u32,
    pub grid_locked: bool,
    pub radial_center_radius: u32,
    pub radial_inner_radius: u32,
    pub radial_outer_radius: u32,
    pub radial_sector_gap: u32,
    pub pie_center_radius: u32,
    pub pie_orbit_radius: u32,
    pub pie_item_width: u32,
    pub pie_item_gap: u32,
    pub sections: Vec<OverlaySectionDraft>,
}

impl OverlayEntryDraft {
    /// Display name falling back to `id` when `name` is blank.
    pub fn display_name(&self) -> &str {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            &self.id
        } else {
            trimmed
        }
    }

    /// Label in the overlay selector: name and mode, plus "Off" when
    /// disabled, e.g. "Main Menu · Popup".
    pub fn selector_label(&self) -> String {
        let mode = if self.mode == "pinned" {
            "Pinned"
        } else {
            "Popup"
        };
        if self.enabled {
            format!("{} · {mode}", self.display_name())
        } else {
            format!("{} · {mode} · Off", self.display_name())
        }
    }
}

/// What the inspector edits below the selected overlay's settings: one of
/// its sections, or one item of a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlaySelection {
    Section(usize),
    Item(usize, usize),
}

impl OverlaySelection {
    /// The section selected, or holding the selected item.
    pub fn section(self) -> usize {
        match self {
            Self::Section(sec) | Self::Item(sec, _) => sec,
        }
    }
}

/// Where the element at index `i` ends up when the one at `from` moves to
/// `to` (its index once removed from `from`).
fn index_after_move(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && i <= to {
        i - 1
    } else if to <= i && i < from {
        i + 1
    } else {
        i
    }
}

/// Full state for the `Overlays` editor page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayEditorState {
    pub module_enabled: bool,
    pub overlays: Vec<OverlayEntryDraft>,
    pub selected_overlay: usize,
    pub selection: Option<OverlaySelection>,
    /// Sections the editor shows folded, by overlay id and section index.
    /// View state, not part of any draft: never saved, kept when the drafts
    /// are reloaded from the daemon, and following sections as they move.
    pub collapsed_sections: BTreeSet<(String, usize)>,
    pub dirty: bool,
    pub status_message: String,
    pub error_message: String,
}

impl Default for OverlayEditorState {
    fn default() -> Self {
        Self {
            module_enabled: true,
            overlays: vec![default_popup_entry(
                DEFAULT_POPUP_ID,
                "Quick Switch",
                DEFAULT_HOTKEY,
                "radial",
                3,
                default_builtin_sections(&[]),
            )],
            selected_overlay: 0,
            selection: None,
            collapsed_sections: BTreeSet::new(),
            dirty: false,
            status_message: String::new(),
            error_message: String::new(),
        }
    }
}

impl OverlayEditorState {
    /// Loads editor state from the daemon's merged `overlay` cotomet snippet.
    ///
    /// - If `overlay.overlays` is non-empty, loads those entries verbatim.
    /// - Otherwise synthesizes editable `default-popup` (and `default-pinned`
    ///   when `pinned.enabled` is true) from legacy flat fields.
    pub fn load_from_merged_ctmt(merged_ctmt: &str) -> Self {
        let trimmed = merged_ctmt.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let parsed_val = omniput_config::parse_module_section_value("overlay", trimmed)
            .ok()
            .or_else(|| {
                let wrapped = format!("overlay: {trimmed}\n");
                omniput_config::parse_module_section_value("overlay", &wrapped).ok()
            });
        let Some(val) = parsed_val else {
            return Self::default();
        };
        let Ok(raw) = cotomet::from_value::<OverlaySectionRaw>(val) else {
            return Self::default();
        };

        let overlays = if !raw.overlays.is_empty() {
            raw.overlays
                .into_iter()
                .map(|entry| {
                    let mode = normalize_mode(&entry.mode).to_string();
                    let style = normalize_style_for_mode(&entry.style, &mode).to_string();
                    let anchor = normalize_anchor(&entry.anchor).to_string();
                    let (g_resize, g_display, g_width, g_height, g_locked) =
                        normalize_grid(&entry.grid);
                    let (r_center, r_inner, r_outer, r_gap) = normalize_radial(&entry.radial);
                    let (p_center, p_orbit, p_width, p_gap) = normalize_pie(&entry.pie);
                    OverlayEntryDraft {
                        id: entry.id,
                        name: entry.name,
                        enabled: entry.enabled,
                        mode,
                        style,
                        hotkey: entry.hotkey,
                        columns: entry.columns.clamp(MIN_GRID_COLUMNS, MAX_GRID_COLUMNS),
                        anchor,
                        margin: entry.margin.min(MAX_PINNED_MARGIN),
                        grid_resize_mode: g_resize,
                        grid_tile_display: g_display,
                        grid_tile_width: g_width,
                        grid_tile_height: g_height,
                        grid_locked: g_locked,
                        radial_center_radius: r_center,
                        radial_inner_radius: r_inner,
                        radial_outer_radius: r_outer,
                        radial_sector_gap: r_gap,
                        pie_center_radius: p_center,
                        pie_orbit_radius: p_orbit,
                        pie_item_width: p_width,
                        pie_item_gap: p_gap,
                        sections: entry
                            .sections
                            .into_iter()
                            .map(OverlaySectionDraft::from_raw)
                            .collect(),
                    }
                })
                .collect()
        } else {
            let extra: Vec<OverlaySectionDraft> = raw
                .sections
                .into_iter()
                .map(OverlaySectionDraft::from_raw)
                .collect();
            let sections = default_builtin_sections(&extra);
            let (g_resize, g_display, g_width, g_height, g_locked) = normalize_grid(&raw.grid);
            let (r_center, r_inner, r_outer, r_gap) = normalize_radial(&raw.radial);
            let (p_center, p_orbit, p_width, p_gap) = normalize_pie(&raw.pie);
            let mut popup = default_popup_entry(
                DEFAULT_POPUP_ID,
                "Quick Switch",
                if raw.hotkey.trim().is_empty() {
                    DEFAULT_HOTKEY
                } else {
                    raw.hotkey.trim()
                },
                normalize_style_for_mode(&raw.style, "popup"),
                raw.columns.clamp(MIN_GRID_COLUMNS, MAX_GRID_COLUMNS),
                sections.clone(),
            );
            popup.grid_resize_mode = g_resize.clone();
            popup.grid_tile_display = g_display.clone();
            popup.grid_tile_width = g_width;
            popup.grid_tile_height = g_height;
            popup.grid_locked = g_locked;
            popup.radial_center_radius = r_center;
            popup.radial_inner_radius = r_inner;
            popup.radial_outer_radius = r_outer;
            popup.radial_sector_gap = r_gap;
            popup.pie_center_radius = p_center;
            popup.pie_orbit_radius = p_orbit;
            popup.pie_item_width = p_width;
            popup.pie_item_gap = p_gap;
            let mut list = vec![popup];
            if raw.pinned.enabled {
                list.push(OverlayEntryDraft {
                    id: DEFAULT_PINNED_ID.to_string(),
                    name: "Pinned HUD".to_string(),
                    enabled: true,
                    mode: "pinned".to_string(),
                    style: normalize_style_for_mode(&raw.pinned.style, "pinned").to_string(),
                    hotkey: String::new(),
                    columns: raw.pinned.columns.clamp(MIN_GRID_COLUMNS, MAX_GRID_COLUMNS),
                    anchor: normalize_anchor(&raw.pinned.anchor).to_string(),
                    margin: raw.pinned.margin.min(MAX_PINNED_MARGIN),
                    grid_resize_mode: g_resize,
                    grid_tile_display: g_display,
                    grid_tile_width: g_width,
                    grid_tile_height: g_height,
                    grid_locked: g_locked,
                    radial_center_radius: DEFAULT_RADIAL_CENTER_RADIUS,
                    radial_inner_radius: DEFAULT_RADIAL_INNER_RADIUS,
                    radial_outer_radius: DEFAULT_RADIAL_OUTER_RADIUS,
                    radial_sector_gap: DEFAULT_RADIAL_SECTOR_GAP,
                    pie_center_radius: DEFAULT_PIE_CENTER_RADIUS,
                    pie_orbit_radius: DEFAULT_PIE_ORBIT_RADIUS,
                    pie_item_width: DEFAULT_PIE_ITEM_WIDTH,
                    pie_item_gap: DEFAULT_PIE_ITEM_GAP,
                    sections,
                });
            }
            list
        };

        let mut state = Self {
            module_enabled: raw.enabled,
            overlays,
            selected_overlay: 0,
            selection: None,
            collapsed_sections: BTreeSet::new(),
            dirty: false,
            status_message: String::new(),
            error_message: String::new(),
        };
        state.clamp_selection();
        state
    }

    /// Syncs from daemon status only when the user has no unsaved edits.
    ///
    /// Returns `true` if the state was updated from `merged_ctmt`.
    pub fn sync_from_daemon_if_clean(&mut self, merged_ctmt: &str) -> bool {
        if self.dirty {
            return false;
        }
        let prev_overlay_id = self.current_overlay().map(|o| o.id.clone());
        let prev_selection = self.selection;
        let collapsed_sections = std::mem::take(&mut self.collapsed_sections);
        let prev_status = self.status_message.clone();

        let mut next = Self::load_from_merged_ctmt(merged_ctmt);
        if let Some(id) = prev_overlay_id
            && let Some(idx) = next.overlays.iter().position(|o| o.id == id)
        {
            next.selected_overlay = idx;
            next.selection = prev_selection;
        }
        next.status_message = prev_status;
        next.collapsed_sections = collapsed_sections;
        next.clamp_selection();
        *self = next;
        true
    }

    /// Returns the currently selected overlay entry, if any.
    pub fn current_overlay(&self) -> Option<&OverlayEntryDraft> {
        self.overlays.get(self.selected_overlay)
    }

    /// Returns a mutable reference to the currently selected overlay entry.
    pub fn current_overlay_mut(&mut self) -> Option<&mut OverlayEntryDraft> {
        self.overlays.get_mut(self.selected_overlay)
    }

    /// Returns the currently selected item, if any.
    pub fn current_item(&self) -> Option<&OverlayItemDraft> {
        let Some(OverlaySelection::Item(sec_idx, item_idx)) = self.selection else {
            return None;
        };
        self.current_overlay()?
            .sections
            .get(sec_idx)?
            .items
            .get(item_idx)
    }

    fn current_item_mut(&mut self) -> Option<&mut OverlayItemDraft> {
        let Some(OverlaySelection::Item(sec_idx, item_idx)) = self.selection else {
            return None;
        };
        self.current_overlay_mut()?
            .sections
            .get_mut(sec_idx)?
            .items
            .get_mut(item_idx)
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.status_message.clear();
        self.error_message.clear();
    }

    fn clamp_selection(&mut self) {
        if self.overlays.is_empty() {
            self.selected_overlay = 0;
            self.selection = None;
            self.collapsed_sections.clear();
            return;
        }
        if self.selected_overlay >= self.overlays.len() {
            self.selected_overlay = self.overlays.len() - 1;
        }
        // Folds of overlays or sections that no longer exist go.
        let overlays = &self.overlays;
        self.collapsed_sections.retain(|(id, sec)| {
            overlays
                .iter()
                .any(|ov| ov.id == *id && *sec < ov.sections.len())
        });
        let sections = &self.overlays[self.selected_overlay].sections;
        let Some(last_section) = sections.len().checked_sub(1) else {
            self.selection = None;
            return;
        };
        self.selection = self.selection.map(|selection| match selection {
            OverlaySelection::Section(sec) => OverlaySelection::Section(sec.min(last_section)),
            OverlaySelection::Item(sec, item) => {
                let sec = sec.min(last_section);
                match sections[sec].items.len().checked_sub(1) {
                    Some(last_item) => OverlaySelection::Item(sec, item.min(last_item)),
                    None => OverlaySelection::Section(sec),
                }
            }
        });
    }

    fn unique_id(&self, base: &str) -> String {
        let sanitized = sanitize_overlay_id(base);
        let prefix = if sanitized.is_empty() {
            "overlay".to_string()
        } else {
            sanitized
        };
        if !self.overlays.iter().any(|o| o.id == prefix) {
            return prefix;
        }
        for n in 2..=999 {
            let candidate = format!("{prefix}-{n}");
            if !self.overlays.iter().any(|o| o.id == candidate) {
                return candidate;
            }
        }
        format!("{prefix}-new")
    }

    fn next_unused_hotkey(&self) -> String {
        let used: HashSet<String> = self
            .overlays
            .iter()
            .filter(|o| o.mode == "popup")
            .map(|o| o.hotkey.trim().to_ascii_lowercase())
            .collect();
        if !used.contains(DEFAULT_HOTKEY) {
            return DEFAULT_HOTKEY.to_string();
        }
        for n in 1..=9 {
            let candidate = format!("ctrl+alt+{n}");
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        for n in 1..=12 {
            let candidate = format!("ctrl+alt+f{n}");
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        "ctrl+alt+0".to_string()
    }

    // -- Selection --

    pub fn select_overlay(&mut self, idx: usize) {
        if idx < self.overlays.len() {
            self.selected_overlay = idx;
            self.selection = None;
        }
    }

    pub fn select_overlay_by_id(&mut self, id: &str) -> bool {
        let trimmed = id.trim();
        if let Some(idx) = self.overlays.iter().position(|o| o.id == trimmed) {
            self.select_overlay(idx);
            true
        } else {
            false
        }
    }

    pub fn select_section(&mut self, sec_idx: usize) {
        if let Some(ov) = self.current_overlay()
            && sec_idx < ov.sections.len()
        {
            self.selection = Some(OverlaySelection::Section(sec_idx));
        }
    }

    pub fn select_item(&mut self, sec_idx: usize, item_idx: usize) {
        if let Some(ov) = self.current_overlay()
            && let Some(sec) = ov.sections.get(sec_idx)
            && item_idx < sec.items.len()
        {
            self.selection = Some(OverlaySelection::Item(sec_idx, item_idx));
        }
    }

    // -- Module & Overlay CRUD --

    /// Keeps the draft's `module_enabled` in step with the applied config.
    /// Switching the module on or off is not an edit of the overlays (it
    /// happens on the Modules page and is saved on its own), so it does not
    /// mark the draft dirty.
    pub fn mirror_applied_module_enabled(&mut self, enabled: bool) {
        self.module_enabled = enabled;
    }

    /// Renders the applied overlay config (`applied_ctmt`, as the daemon
    /// reports it) with only `enabled` changed, so switching the module on
    /// or off never saves unsaved editor edits along with it.
    pub fn render_applied_with_module_enabled(
        applied_ctmt: &str,
        enabled: bool,
    ) -> Result<String, String> {
        let mut applied = Self::load_from_merged_ctmt(applied_ctmt);
        applied.module_enabled = enabled;
        applied.render_overlay_module_cotomet(None)
    }

    pub fn add_popup_overlay(&mut self) {
        let id = self.unique_id("popup");
        let hotkey = self.next_unused_hotkey();
        let display_num = self.overlays.len() + 1;
        let entry = default_popup_entry(
            &id,
            &format!("Popup {display_num}"),
            &hotkey,
            "radial",
            3,
            vec![OverlaySectionDraft {
                title: "Shortcuts".to_string(),
                items: vec![OverlayItemDraft {
                    label: "Home".to_string(),
                    subtitle: String::new(),
                    icon: String::new(),
                    action: "home".to_string(),
                }],
            }],
        );
        self.overlays.push(entry);
        self.selected_overlay = self.overlays.len() - 1;
        self.selection = Some(OverlaySelection::Item(0, 0));
        self.mark_dirty();
    }

    pub fn add_pinned_overlay(&mut self) {
        let id = self.unique_id("pinned");
        let display_num = self.overlays.len() + 1;
        let entry = OverlayEntryDraft {
            id,
            name: format!("Pinned HUD {display_num}"),
            enabled: true,
            mode: "pinned".to_string(),
            style: "sectioned_grid".to_string(),
            hotkey: String::new(),
            columns: 2,
            anchor: "bottom-right".to_string(),
            margin: 16,
            grid_resize_mode: "reflow".to_string(),
            grid_tile_display: "auto".to_string(),
            grid_tile_width: DEFAULT_GRID_TILE_WIDTH,
            grid_tile_height: DEFAULT_GRID_TILE_HEIGHT,
            grid_locked: false,
            radial_center_radius: DEFAULT_RADIAL_CENTER_RADIUS,
            radial_inner_radius: DEFAULT_RADIAL_INNER_RADIUS,
            radial_outer_radius: DEFAULT_RADIAL_OUTER_RADIUS,
            radial_sector_gap: DEFAULT_RADIAL_SECTOR_GAP,
            pie_center_radius: DEFAULT_PIE_CENTER_RADIUS,
            pie_orbit_radius: DEFAULT_PIE_ORBIT_RADIUS,
            pie_item_width: DEFAULT_PIE_ITEM_WIDTH,
            pie_item_gap: DEFAULT_PIE_ITEM_GAP,
            sections: vec![OverlaySectionDraft {
                title: "Quick Actions".to_string(),
                items: vec![OverlayItemDraft {
                    label: "Home".to_string(),
                    subtitle: String::new(),
                    icon: String::new(),
                    action: "home".to_string(),
                }],
            }],
        };
        self.overlays.push(entry);
        self.selected_overlay = self.overlays.len() - 1;
        self.selection = Some(OverlaySelection::Item(0, 0));
        self.mark_dirty();
    }

    pub fn duplicate_selected_overlay(&mut self) {
        let Some(orig) = self.current_overlay().cloned() else {
            return;
        };
        let new_id = self.unique_id(&format!("{}-copy", orig.id));
        let new_hotkey = if orig.mode == "popup" {
            self.next_unused_hotkey()
        } else {
            String::new()
        };
        let mut copy = orig;
        copy.id = new_id;
        copy.name = format!("{} (Copy)", copy.display_name());
        copy.hotkey = new_hotkey;
        let insert_at = self.selected_overlay + 1;
        self.overlays.insert(insert_at, copy);
        self.selected_overlay = insert_at;
        self.selection = None;
        self.mark_dirty();
    }

    pub fn delete_selected_overlay(&mut self) {
        if self.selected_overlay < self.overlays.len() {
            let removed = self.overlays.remove(self.selected_overlay);
            self.remap_collapsed(&removed.id, |_| None);
            self.selection = None;
            self.clamp_selection();
            self.mark_dirty();
        }
    }

    #[allow(dead_code)]
    pub fn move_overlay(&mut self, idx: usize, delta: isize) {
        let Some(target) = checked_shift(idx, delta, self.overlays.len()) else {
            return;
        };
        self.overlays.swap(idx, target);
        if self.selected_overlay == idx {
            self.selected_overlay = target;
        } else if self.selected_overlay == target {
            self.selected_overlay = idx;
        }
        self.mark_dirty();
    }

    // -- Section & Item CRUD --

    pub fn add_section(&mut self) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        let num = ov.sections.len() + 1;
        ov.sections.push(OverlaySectionDraft {
            title: format!("Section {num}"),
            items: Vec::new(),
        });
        let sec_idx = ov.sections.len() - 1;
        self.selection = Some(OverlaySelection::Section(sec_idx));
        self.mark_dirty();
    }

    pub fn rename_section(&mut self, sec_idx: usize, title: String) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        if let Some(sec) = ov.sections.get_mut(sec_idx)
            && sec.title != title
        {
            sec.title = title;
            self.mark_dirty();
        }
    }

    /// Folds or unfolds section `sec_idx` in the editor. Not an edit: the
    /// draft stays clean.
    pub fn set_section_expanded(&mut self, sec_idx: usize, expanded: bool) {
        let Some(ov) = self.current_overlay() else {
            return;
        };
        if sec_idx >= ov.sections.len() {
            return;
        }
        let key = (ov.id.clone(), sec_idx);
        if expanded {
            self.collapsed_sections.remove(&key);
        } else {
            self.collapsed_sections.insert(key);
        }
    }

    /// Whether section `sec_idx` of the selected overlay is shown folded.
    pub fn is_section_collapsed(&self, sec_idx: usize) -> bool {
        self.current_overlay()
            .is_some_and(|ov| self.collapsed_sections.contains(&(ov.id.clone(), sec_idx)))
    }

    /// Re-indexes the folded sections of overlay `id` with `remap` (`None`
    /// drops one).
    fn remap_collapsed(&mut self, id: &str, remap: impl Fn(usize) -> Option<usize>) {
        let (ours, others): (BTreeSet<_>, BTreeSet<_>) =
            std::mem::take(&mut self.collapsed_sections)
                .into_iter()
                .partition(|(ov, _)| ov == id);
        self.collapsed_sections = others;
        self.collapsed_sections.extend(
            ours.into_iter()
                .filter_map(|(ov, sec)| remap(sec).map(|sec| (ov, sec))),
        );
    }

    /// Moves section `from` to index `to` (its index once removed from
    /// `from`); the selection follows the sections.
    pub fn move_section(&mut self, from: usize, to: usize) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        if from == to || from >= ov.sections.len() || to >= ov.sections.len() {
            return;
        }
        let section = ov.sections.remove(from);
        ov.sections.insert(to, section);
        let id = ov.id.clone();
        self.remap_collapsed(&id, |sec| Some(index_after_move(sec, from, to)));
        self.selection = self.selection.map(|selection| match selection {
            OverlaySelection::Section(sec) => {
                OverlaySelection::Section(index_after_move(sec, from, to))
            }
            OverlaySelection::Item(sec, item) => {
                OverlaySelection::Item(index_after_move(sec, from, to), item)
            }
        });
        self.mark_dirty();
    }

    pub fn delete_section(&mut self, sec_idx: usize) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        if sec_idx >= ov.sections.len() {
            return;
        }
        ov.sections.remove(sec_idx);
        let id = ov.id.clone();
        self.remap_collapsed(&id, |sec| match sec.cmp(&sec_idx) {
            std::cmp::Ordering::Less => Some(sec),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(sec - 1),
        });
        self.selection = self.selection.and_then(|selection| {
            let sec = selection.section();
            if sec == sec_idx {
                return None;
            }
            let sec = if sec > sec_idx { sec - 1 } else { sec };
            Some(match selection {
                OverlaySelection::Section(_) => OverlaySelection::Section(sec),
                OverlaySelection::Item(_, item) => OverlaySelection::Item(sec, item),
            })
        });
        self.clamp_selection();
        self.mark_dirty();
    }

    #[cfg(test)]
    pub fn add_item(&mut self, sec_idx: usize) {
        self.add_item_with_default_action(sec_idx, "home");
    }

    pub fn add_item_with_default_action(&mut self, sec_idx: usize, default_action: &str) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        let Some(sec) = ov.sections.get_mut(sec_idx) else {
            return;
        };
        let num = sec.items.len() + 1;
        sec.items.push(OverlayItemDraft {
            label: format!("Action {num}"),
            subtitle: String::new(),
            icon: String::new(),
            action: default_action.to_string(),
        });
        let item_idx = sec.items.len() - 1;
        self.selection = Some(OverlaySelection::Item(sec_idx, item_idx));
        self.mark_dirty();
    }

    /// Moves item `from_item` of section `from_sec` to index `to_item` of
    /// section `to_sec` (in the same section: its index once removed from
    /// `from_item`; in another: clamped to that section's end). The
    /// selection follows the items.
    pub fn move_item(&mut self, from_sec: usize, from_item: usize, to_sec: usize, to_item: usize) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        if to_sec >= ov.sections.len()
            || ov
                .sections
                .get(from_sec)
                .is_none_or(|sec| from_item >= sec.items.len())
        {
            return;
        }
        let same_section = from_sec == to_sec;
        if same_section && (to_item == from_item || to_item >= ov.sections[to_sec].items.len()) {
            return;
        }
        let item = ov.sections[from_sec].items.remove(from_item);
        let to_item = to_item.min(ov.sections[to_sec].items.len());
        ov.sections[to_sec].items.insert(to_item, item);
        self.selection = self.selection.map(|selection| match selection {
            OverlaySelection::Item(sec, item) if sec == from_sec && item == from_item => {
                OverlaySelection::Item(to_sec, to_item)
            }
            OverlaySelection::Item(sec, item) if same_section && sec == from_sec => {
                OverlaySelection::Item(sec, index_after_move(item, from_item, to_item))
            }
            OverlaySelection::Item(sec, item) if sec == from_sec && item > from_item => {
                OverlaySelection::Item(sec, item - 1)
            }
            OverlaySelection::Item(sec, item) if sec == to_sec && item >= to_item => {
                OverlaySelection::Item(sec, item + 1)
            }
            other => other,
        });
        self.mark_dirty();
    }

    pub fn delete_item(&mut self, sec_idx: usize, item_idx: usize) {
        let Some(ov) = self.current_overlay_mut() else {
            return;
        };
        let Some(sec) = ov.sections.get_mut(sec_idx) else {
            return;
        };
        if item_idx >= sec.items.len() {
            return;
        }
        sec.items.remove(item_idx);
        self.selection = self.selection.and_then(|selection| match selection {
            OverlaySelection::Item(sec, item) if sec == sec_idx && item == item_idx => None,
            OverlaySelection::Item(sec, item) if sec == sec_idx && item > item_idx => {
                Some(OverlaySelection::Item(sec, item - 1))
            }
            other => Some(other),
        });
        self.clamp_selection();
        self.mark_dirty();
    }

    // -- Overlay Inspector Updates --

    pub fn set_overlay_name(&mut self, name: String) {
        if let Some(ov) = self.current_overlay_mut()
            && ov.name != name
        {
            ov.name = name;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_id(&mut self, raw_id: String) {
        let sanitized = sanitize_overlay_id(&raw_id);
        if let Some(ov) = self.current_overlay_mut()
            && ov.id != sanitized
        {
            let old = std::mem::replace(&mut ov.id, sanitized.clone());
            let folded: Vec<usize> = self
                .collapsed_sections
                .iter()
                .filter(|(id, _)| *id == old)
                .map(|&(_, sec)| sec)
                .collect();
            self.remap_collapsed(&old, |_| None);
            self.collapsed_sections
                .extend(folded.into_iter().map(|sec| (sanitized.clone(), sec)));
            self.mark_dirty();
        }
    }

    pub fn set_overlay_enabled(&mut self, enabled: bool) {
        if let Some(ov) = self.current_overlay_mut()
            && ov.enabled != enabled
        {
            ov.enabled = enabled;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_mode(&mut self, mode: &str) {
        let normalized = normalize_mode(mode);
        let fallback_hotkey = if normalized == "popup" {
            Some(self.next_unused_hotkey())
        } else {
            None
        };
        if let Some(ov) = self.current_overlay_mut()
            && ov.mode != normalized
        {
            ov.mode = normalized.to_string();
            if normalized == "pinned" && matches!(ov.style.as_str(), "radial" | "pie") {
                ov.style = "sectioned_grid".to_string();
            }
            if normalized == "popup"
                && ov.hotkey.trim().is_empty()
                && let Some(hk) = fallback_hotkey
            {
                ov.hotkey = hk;
            }
            self.mark_dirty();
        }
    }

    pub fn set_overlay_style(&mut self, style: &str) {
        if let Some(ov) = self.current_overlay_mut() {
            let normalized = normalize_style_for_mode(style, &ov.mode);
            if ov.style != normalized {
                ov.style = normalized.to_string();
                self.mark_dirty();
            }
        }
    }

    pub fn set_overlay_hotkey(&mut self, hotkey: String) {
        if let Some(ov) = self.current_overlay_mut()
            && ov.hotkey != hotkey
        {
            ov.hotkey = hotkey;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_columns(&mut self, columns: u32) {
        let clamped = columns.clamp(MIN_GRID_COLUMNS, MAX_GRID_COLUMNS);
        if let Some(ov) = self.current_overlay_mut()
            && ov.columns != clamped
        {
            ov.columns = clamped;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_anchor(&mut self, anchor: &str) {
        let normalized = normalize_anchor(anchor);
        if let Some(ov) = self.current_overlay_mut()
            && ov.anchor != normalized
        {
            ov.anchor = normalized.to_string();
            self.mark_dirty();
        }
    }

    pub fn set_overlay_margin(&mut self, margin: u32) {
        let clamped = margin.min(MAX_PINNED_MARGIN);
        if let Some(ov) = self.current_overlay_mut()
            && ov.margin != clamped
        {
            ov.margin = clamped;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_grid_resize_mode(&mut self, mode: &str) {
        let normalized = normalize_grid_resize_mode(mode);
        if let Some(ov) = self.current_overlay_mut()
            && ov.grid_resize_mode != normalized
        {
            ov.grid_resize_mode = normalized.to_string();
            self.mark_dirty();
        }
    }

    pub fn set_overlay_grid_tile_display(&mut self, display: &str) {
        let normalized = normalize_grid_tile_display(display);
        if let Some(ov) = self.current_overlay_mut()
            && ov.grid_tile_display != normalized
        {
            ov.grid_tile_display = normalized.to_string();
            self.mark_dirty();
        }
    }

    pub fn set_overlay_grid_tile_width(&mut self, val: u32) {
        let clamped = val.clamp(MIN_GRID_TILE_WIDTH, MAX_GRID_TILE_WIDTH);
        if let Some(ov) = self.current_overlay_mut()
            && ov.grid_tile_width != clamped
        {
            ov.grid_tile_width = clamped;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_grid_tile_height(&mut self, val: u32) {
        let clamped = val.clamp(MIN_GRID_TILE_HEIGHT, MAX_GRID_TILE_HEIGHT);
        if let Some(ov) = self.current_overlay_mut()
            && ov.grid_tile_height != clamped
        {
            ov.grid_tile_height = clamped;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_grid_locked(&mut self, locked: bool) {
        if let Some(ov) = self.current_overlay_mut()
            && ov.grid_locked != locked
        {
            ov.grid_locked = locked;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_radial_center_radius(&mut self, val: u32) {
        let center = val.clamp(MIN_RADIAL_CENTER_RADIUS, MAX_RADIAL_CENTER_RADIUS);
        if let Some(ov) = self.current_overlay_mut() {
            let mut inner = ov.radial_inner_radius;
            if inner < center {
                inner = center.clamp(MIN_RADIAL_INNER_RADIUS, MAX_RADIAL_INNER_RADIUS);
            }
            let mut outer = ov.radial_outer_radius;
            let min_outer = inner.saturating_add(MIN_RADIAL_RING_THICKNESS);
            if outer < min_outer {
                outer = min_outer.clamp(MIN_RADIAL_OUTER_RADIUS, MAX_RADIAL_OUTER_RADIUS);
            }
            if ov.radial_center_radius != center
                || ov.radial_inner_radius != inner
                || ov.radial_outer_radius != outer
            {
                ov.radial_center_radius = center;
                ov.radial_inner_radius = inner;
                ov.radial_outer_radius = outer;
                self.mark_dirty();
            }
        }
    }

    pub fn set_overlay_radial_inner_radius(&mut self, val: u32) {
        let inner = val.clamp(MIN_RADIAL_INNER_RADIUS, MAX_RADIAL_INNER_RADIUS);
        if let Some(ov) = self.current_overlay_mut() {
            let center = ov.radial_center_radius.min(inner);
            let mut outer = ov.radial_outer_radius;
            let min_outer = inner.saturating_add(MIN_RADIAL_RING_THICKNESS);
            if outer < min_outer {
                outer = min_outer.clamp(MIN_RADIAL_OUTER_RADIUS, MAX_RADIAL_OUTER_RADIUS);
            }
            if ov.radial_center_radius != center
                || ov.radial_inner_radius != inner
                || ov.radial_outer_radius != outer
            {
                ov.radial_center_radius = center;
                ov.radial_inner_radius = inner;
                ov.radial_outer_radius = outer;
                self.mark_dirty();
            }
        }
    }

    pub fn set_overlay_radial_outer_radius(&mut self, val: u32) {
        let outer = val.clamp(MIN_RADIAL_OUTER_RADIUS, MAX_RADIAL_OUTER_RADIUS);
        if let Some(ov) = self.current_overlay_mut() {
            let mut inner = ov.radial_inner_radius;
            if outer < inner.saturating_add(MIN_RADIAL_RING_THICKNESS) {
                inner = outer
                    .saturating_sub(MIN_RADIAL_RING_THICKNESS)
                    .clamp(MIN_RADIAL_INNER_RADIUS, MAX_RADIAL_INNER_RADIUS);
            }
            let center = ov.radial_center_radius.min(inner);
            if ov.radial_center_radius != center
                || ov.radial_inner_radius != inner
                || ov.radial_outer_radius != outer
            {
                ov.radial_center_radius = center;
                ov.radial_inner_radius = inner;
                ov.radial_outer_radius = outer;
                self.mark_dirty();
            }
        }
    }

    pub fn set_overlay_radial_sector_gap(&mut self, val: u32) {
        let gap = val.min(MAX_RADIAL_SECTOR_GAP);
        if let Some(ov) = self.current_overlay_mut()
            && ov.radial_sector_gap != gap
        {
            ov.radial_sector_gap = gap;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_pie_center_radius(&mut self, val: u32) {
        let center = val.clamp(MIN_PIE_CENTER_RADIUS, MAX_PIE_CENTER_RADIUS);
        if let Some(ov) = self.current_overlay_mut()
            && ov.pie_center_radius != center
        {
            ov.pie_center_radius = center;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_pie_orbit_radius(&mut self, val: u32) {
        let orbit = val.clamp(MIN_PIE_ORBIT_RADIUS, MAX_PIE_ORBIT_RADIUS);
        if let Some(ov) = self.current_overlay_mut()
            && ov.pie_orbit_radius != orbit
        {
            ov.pie_orbit_radius = orbit;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_pie_item_width(&mut self, val: u32) {
        let width = val.clamp(MIN_PIE_ITEM_WIDTH, MAX_PIE_ITEM_WIDTH);
        if let Some(ov) = self.current_overlay_mut()
            && ov.pie_item_width != width
        {
            ov.pie_item_width = width;
            self.mark_dirty();
        }
    }

    pub fn set_overlay_pie_item_gap(&mut self, val: u32) {
        let gap = val.min(MAX_PIE_ITEM_GAP);
        if let Some(ov) = self.current_overlay_mut()
            && ov.pie_item_gap != gap
        {
            ov.pie_item_gap = gap;
            self.mark_dirty();
        }
    }

    // -- Item Inspector Updates --

    pub fn set_item_label(&mut self, label: String) {
        if let Some(item) = self.current_item_mut()
            && item.label != label
        {
            item.label = label;
            self.mark_dirty();
        }
    }

    pub fn set_item_subtitle(&mut self, subtitle: String) {
        if let Some(item) = self.current_item_mut()
            && item.subtitle != subtitle
        {
            item.subtitle = subtitle;
            self.mark_dirty();
        }
    }

    pub fn set_item_icon(&mut self, icon: String) {
        let normalized = icon.trim().to_string();
        if let Some(item) = self.current_item_mut()
            && item.icon != normalized
        {
            item.icon = normalized;
            self.mark_dirty();
        }
    }

    pub fn set_item_action_kind(
        &mut self,
        kind: ActionKind,
        default_peer: Option<&str>,
        default_overlay_id: Option<&str>,
    ) {
        if let Some(item) = self.current_item_mut() {
            // Fields the new kind does not use are dropped when formatting.
            let mut next = parse_item_action(&item.action);
            next.kind = kind;
            if next.overlay_id.is_empty() {
                next.overlay_id = default_overlay_id.unwrap_or_default().to_string();
            }
            if next.peer.is_empty() {
                next.peer = default_peer.unwrap_or_default().to_string();
            }
            if next.display.is_empty() {
                next.display = "focused".to_string();
            }
            if next.keys.is_empty() {
                next.keys = vec!["LeftCtrl".to_string(), "C".to_string()];
            }
            let next_action = format_item_action(&next);
            if item.action != next_action {
                item.action = next_action;
                self.mark_dirty();
            }
        }
    }

    pub fn set_item_peer(&mut self, peer: String) {
        if let Some(item) = self.current_item_mut() {
            let next = format_item_action(&ParsedItemAction {
                peer,
                ..ParsedItemAction::of(ActionKind::GoToPeer)
            });
            if item.action != next {
                item.action = next;
                self.mark_dirty();
            }
        }
    }

    pub fn set_item_overlay_id(&mut self, overlay_id: String) {
        if let Some(item) = self.current_item_mut() {
            let next = format_item_action(&ParsedItemAction {
                overlay_id,
                ..ParsedItemAction::of(ActionKind::ToggleOverlay)
            });
            if item.action != next {
                item.action = next;
                self.mark_dirty();
            }
        }
    }

    pub fn set_item_display(&mut self, display: String) {
        if let Some(item) = self.current_item_mut() {
            let next = format_item_action(&ParsedItemAction {
                display,
                ..ParsedItemAction::of(ActionKind::TabletDisplay)
            });
            if item.action != next {
                item.action = next;
                self.mark_dirty();
            }
        }
    }

    pub fn append_item_chord_key(&mut self, key: &str) {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(item) = self.current_item_mut() {
            let mut parsed = parse_item_action(&item.action);
            if parsed.keys.len() >= MAX_CHORD_KEYS {
                return;
            }
            parsed.kind = ActionKind::SendKeys;
            parsed.keys.push(trimmed.to_string());
            item.action = format_item_action(&parsed);
            self.mark_dirty();
        }
    }

    pub fn remove_last_item_chord_key(&mut self) {
        if let Some(item) = self.current_item_mut() {
            let mut parsed = parse_item_action(&item.action);
            if parsed.keys.pop().is_some() {
                item.action = format_item_action(&parsed);
                self.mark_dirty();
            }
        }
    }

    pub fn clear_item_chord_keys(&mut self) {
        if let Some(item) = self.current_item_mut() {
            let next = format_item_action(&ParsedItemAction::of(ActionKind::SendKeys));
            if item.action != next {
                item.action = next;
                self.mark_dirty();
            }
        }
    }

    // -- Validation & Serialization --

    /// Validates all overlay entries before rendering `.ctmt`.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut seen_hotkeys: HashSet<String> = HashSet::new();

        for (idx, ov) in self.overlays.iter().enumerate() {
            let ov_label = if ov.name.trim().is_empty() {
                format!("Overlay #{}", idx + 1)
            } else {
                format!("'{}'", ov.name.trim())
            };

            if !is_valid_overlay_id(&ov.id) {
                return Err(format!(
                    "{ov_label}: ID must be 1..={MAX_OVERLAY_ID_LEN} ASCII alphanumeric, '-', or '_' characters."
                ));
            }
            if !seen_ids.insert(ov.id.as_str()) {
                return Err(format!("Duplicate overlay ID '{}'.", ov.id));
            }
            if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&ov.columns) {
                return Err(format!(
                    "{ov_label}: columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS}."
                ));
            }

            match ov.mode.as_str() {
                "popup" => {
                    let hk = ov.hotkey.trim();
                    if hk.is_empty() {
                        return Err(format!("{ov_label}: popup hotkey must not be empty."));
                    }
                    let canonical =
                        validate_hotkey_syntax(hk).map_err(|err| format!("{ov_label}: {err}"))?;
                    if ov.enabled && !seen_hotkeys.insert(canonical) {
                        return Err(format!(
                            "{ov_label}: duplicate hotkey '{hk}' across enabled popup overlays."
                        ));
                    }
                }
                "pinned" => {
                    if matches!(ov.style.as_str(), "radial" | "pie") {
                        return Err(format!(
                            "{ov_label}: pinned overlays cannot use the '{}' style.",
                            ov.style
                        ));
                    }
                    if !ANCHOR_VALUES.contains(&ov.anchor.as_str()) {
                        return Err(format!("{ov_label}: invalid anchor '{}'.", ov.anchor));
                    }
                    if ov.margin > MAX_PINNED_MARGIN {
                        return Err(format!(
                            "{ov_label}: margin must be at most {MAX_PINNED_MARGIN}px."
                        ));
                    }
                }
                other => {
                    return Err(format!("{ov_label}: unknown mode '{other}'."));
                }
            }

            if !(MIN_RADIAL_CENTER_RADIUS..=MAX_RADIAL_CENTER_RADIUS)
                .contains(&ov.radial_center_radius)
            {
                return Err(format!(
                    "{ov_label}: radial center radius must be between {MIN_RADIAL_CENTER_RADIUS} and {MAX_RADIAL_CENTER_RADIUS}px."
                ));
            }
            if !(MIN_RADIAL_INNER_RADIUS..=MAX_RADIAL_INNER_RADIUS)
                .contains(&ov.radial_inner_radius)
            {
                return Err(format!(
                    "{ov_label}: radial inner radius must be between {MIN_RADIAL_INNER_RADIUS} and {MAX_RADIAL_INNER_RADIUS}px."
                ));
            }
            if !(MIN_RADIAL_OUTER_RADIUS..=MAX_RADIAL_OUTER_RADIUS)
                .contains(&ov.radial_outer_radius)
            {
                return Err(format!(
                    "{ov_label}: radial outer radius must be between {MIN_RADIAL_OUTER_RADIUS} and {MAX_RADIAL_OUTER_RADIUS}px."
                ));
            }
            if ov.radial_sector_gap > MAX_RADIAL_SECTOR_GAP {
                return Err(format!(
                    "{ov_label}: radial sector gap must be at most {MAX_RADIAL_SECTOR_GAP}px."
                ));
            }
            if ov.radial_inner_radius < ov.radial_center_radius {
                return Err(format!(
                    "{ov_label}: radial inner radius ({}) must be at least center radius ({}).",
                    ov.radial_inner_radius, ov.radial_center_radius
                ));
            }
            let min_outer = ov
                .radial_inner_radius
                .saturating_add(MIN_RADIAL_RING_THICKNESS);
            if ov.radial_outer_radius < min_outer {
                return Err(format!(
                    "{ov_label}: radial outer radius ({}) must be at least inner radius + {MIN_RADIAL_RING_THICKNESS} ({min_outer}).",
                    ov.radial_outer_radius
                ));
            }
            if !(MIN_PIE_CENTER_RADIUS..=MAX_PIE_CENTER_RADIUS).contains(&ov.pie_center_radius) {
                return Err(format!(
                    "{ov_label}: pie center radius must be between {MIN_PIE_CENTER_RADIUS} and {MAX_PIE_CENTER_RADIUS}px."
                ));
            }
            if !(MIN_PIE_ORBIT_RADIUS..=MAX_PIE_ORBIT_RADIUS).contains(&ov.pie_orbit_radius) {
                return Err(format!(
                    "{ov_label}: pie orbit radius must be between {MIN_PIE_ORBIT_RADIUS} and {MAX_PIE_ORBIT_RADIUS}px."
                ));
            }
            if !(MIN_PIE_ITEM_WIDTH..=MAX_PIE_ITEM_WIDTH).contains(&ov.pie_item_width) {
                return Err(format!(
                    "{ov_label}: pie item width must be between {MIN_PIE_ITEM_WIDTH} and {MAX_PIE_ITEM_WIDTH}px."
                ));
            }
            if ov.pie_item_gap > MAX_PIE_ITEM_GAP {
                return Err(format!(
                    "{ov_label}: pie item gap must be at most {MAX_PIE_ITEM_GAP}px."
                ));
            }
            if !GRID_RESIZE_MODE_VALUES.contains(&ov.grid_resize_mode.as_str()) {
                return Err(format!(
                    "{ov_label}: invalid grid resize mode '{}'.",
                    ov.grid_resize_mode
                ));
            }
            if !GRID_TILE_DISPLAY_VALUES.contains(&ov.grid_tile_display.as_str()) {
                return Err(format!(
                    "{ov_label}: invalid grid tile display '{}'.",
                    ov.grid_tile_display
                ));
            }
            if !(MIN_GRID_TILE_WIDTH..=MAX_GRID_TILE_WIDTH).contains(&ov.grid_tile_width) {
                return Err(format!(
                    "{ov_label}: grid tile width must be between {MIN_GRID_TILE_WIDTH} and {MAX_GRID_TILE_WIDTH}px."
                ));
            }
            if !(MIN_GRID_TILE_HEIGHT..=MAX_GRID_TILE_HEIGHT).contains(&ov.grid_tile_height) {
                return Err(format!(
                    "{ov_label}: grid tile height must be between {MIN_GRID_TILE_HEIGHT} and {MAX_GRID_TILE_HEIGHT}px."
                ));
            }

            for (sec_idx, sec) in ov.sections.iter().enumerate() {
                for (item_idx, item) in sec.items.iter().enumerate() {
                    let loc = format!(
                        "{ov_label} > {} > item #{}",
                        if sec.title.trim().is_empty() {
                            format!("Section #{}", sec_idx + 1)
                        } else {
                            sec.title.trim().to_string()
                        },
                        item_idx + 1
                    );
                    validate_item_action(&item.action).map_err(|err| format!("{loc}: {err}"))?;
                    let icon = item.icon.trim();
                    if !icon.is_empty() && !is_valid_icon_name(icon) {
                        return Err(format!("{loc}: unknown icon '{icon}'."));
                    }
                    if item.label.trim().is_empty() && !is_dynamic_action(&item.action) {
                        return Err(format!("{loc}: label must not be empty."));
                    }
                }
            }
        }

        Ok(())
    }

    /// Validates and renders a clean `(...)` cotomet body for `SetModuleConfig("overlay")`.
    pub fn render_overlay_module_cotomet(
        &self,
        _existing_raw: Option<&str>,
    ) -> Result<String, String> {
        self.validate()?;

        let overlays_ser: Vec<OverlayEntrySer<'_>> = self
            .overlays
            .iter()
            .map(|ov| {
                let is_popup = ov.mode == "popup";
                let sections: Vec<OverlaySectionSer<'_>> = ov
                    .sections
                    .iter()
                    .map(|sec| OverlaySectionSer {
                        title: sec.title.as_str(),
                        items: sec
                            .items
                            .iter()
                            .map(|it| {
                                let sub = it.subtitle.trim();
                                let icon = it.icon.trim();
                                OverlayItemSer {
                                    label: it.label.as_str(),
                                    subtitle: if sub.is_empty() { None } else { Some(sub) },
                                    icon: if icon.is_empty() { None } else { Some(icon) },
                                    action: it.action.trim(),
                                }
                            })
                            .collect(),
                    })
                    .collect();

                let is_grid = matches!(ov.style.as_str(), "grid" | "sectioned_grid");
                let effective_locked = !is_popup && ov.grid_locked;
                let has_custom_grid = ov.grid_resize_mode != "reflow"
                    || ov.grid_tile_display != "auto"
                    || ov.grid_tile_width != DEFAULT_GRID_TILE_WIDTH
                    || ov.grid_tile_height != DEFAULT_GRID_TILE_HEIGHT
                    || effective_locked;

                OverlayEntrySer {
                    id: ov.id.as_str(),
                    name: ov.name.as_str(),
                    enabled: ov.enabled,
                    mode: ov.mode.as_str(),
                    style: ov.style.as_str(),
                    hotkey: if is_popup {
                        Some(ov.hotkey.trim())
                    } else {
                        None
                    },
                    columns: ov.columns,
                    anchor: if is_popup {
                        None
                    } else {
                        Some(ov.anchor.as_str())
                    },
                    margin: if is_popup { None } else { Some(ov.margin) },
                    grid: if is_grid && has_custom_grid {
                        Some(OverlayGridSer {
                            resize_mode: ov.grid_resize_mode.as_str(),
                            tile_display: ov.grid_tile_display.as_str(),
                            tile_width: ov.grid_tile_width,
                            tile_height: ov.grid_tile_height,
                            locked: effective_locked,
                        })
                    } else {
                        None
                    },
                    radial: if is_popup && ov.style == "radial" {
                        Some(OverlayRadialSer {
                            center_radius: ov.radial_center_radius,
                            inner_radius: ov.radial_inner_radius,
                            outer_radius: ov.radial_outer_radius,
                            sector_gap: ov.radial_sector_gap,
                        })
                    } else {
                        None
                    },
                    pie: if is_popup && ov.style == "pie" {
                        Some(OverlayPieSer {
                            center_radius: ov.pie_center_radius,
                            orbit_radius: ov.pie_orbit_radius,
                            item_width: ov.pie_item_width,
                            item_gap: ov.pie_item_gap,
                        })
                    } else {
                        None
                    },
                    sections,
                }
            })
            .collect();

        let body = OverlaySectionSerRoot {
            enabled: self.module_enabled,
            overlays: overlays_ser,
        };
        let value = cotomet::to_value(&body)
            .map_err(|err| format!("failed to serialize overlay config: {err}"))?;
        let rendered = omniput_config::render_module_section_value("overlay", &value);
        Ok(rendered
            .trim()
            .strip_prefix("overlay:")
            .map(str::trim)
            .unwrap_or_else(|| rendered.trim())
            .to_string())
    }
}

// -- Helpers --

pub fn anchor_display_label(anchor: &str) -> &'static str {
    ANCHOR_VALUES
        .iter()
        .position(|a| *a == anchor)
        .and_then(|idx| ANCHOR_LABELS.get(idx).copied())
        .unwrap_or("Bottom-Right")
}

pub fn grid_resize_mode_display_label(mode: &str) -> &'static str {
    GRID_RESIZE_MODE_VALUES
        .iter()
        .position(|v| *v == mode)
        .and_then(|idx| GRID_RESIZE_MODE_LABELS.get(idx).copied())
        .unwrap_or("Reflow")
}

pub fn grid_tile_display_label(display: &str) -> &'static str {
    GRID_TILE_DISPLAY_VALUES
        .iter()
        .position(|v| *v == display)
        .and_then(|idx| GRID_TILE_DISPLAY_LABELS.get(idx).copied())
        .unwrap_or("Auto")
}

fn normalize_grid_resize_mode(mode: &str) -> &'static str {
    GRID_RESIZE_MODE_VALUES
        .iter()
        .copied()
        .find(|v| *v == mode.trim())
        .unwrap_or("reflow")
}

fn normalize_grid_tile_display(display: &str) -> &'static str {
    GRID_TILE_DISPLAY_VALUES
        .iter()
        .copied()
        .find(|v| *v == display.trim())
        .unwrap_or("auto")
}

pub fn sanitize_overlay_id(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_OVERLAY_ID_LEN)
        .collect()
}

fn is_valid_overlay_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_OVERLAY_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn normalize_mode(mode: &str) -> &'static str {
    match mode.trim() {
        "pinned" => "pinned",
        _ => "popup",
    }
}

fn normalize_style_for_mode(style: &str, mode: &str) -> &'static str {
    match style.trim() {
        "grid" => "grid",
        "sectioned_grid" => "sectioned_grid",
        "radial" if mode != "pinned" => "radial",
        "pie" if mode != "pinned" => "pie",
        _ if mode == "pinned" => "sectioned_grid",
        _ => "radial",
    }
}

fn normalize_anchor(anchor: &str) -> &'static str {
    ANCHOR_VALUES
        .iter()
        .copied()
        .find(|a| *a == anchor.trim())
        .unwrap_or("bottom-right")
}

fn checked_shift(idx: usize, delta: isize, len: usize) -> Option<usize> {
    if idx >= len || delta == 0 {
        return None;
    }
    let next = idx as isize + delta;
    if next < 0 || next >= len as isize {
        return None;
    }
    Some(next as usize)
}

fn default_builtin_sections(extra: &[OverlaySectionDraft]) -> Vec<OverlaySectionDraft> {
    let mut sections = vec![
        OverlaySectionDraft {
            title: "PCs".to_string(),
            items: vec![
                OverlayItemDraft {
                    label: "Home".to_string(),
                    subtitle: String::new(),
                    icon: String::new(),
                    action: "home".to_string(),
                },
                OverlayItemDraft {
                    label: "Online Peers".to_string(),
                    subtitle: String::new(),
                    icon: String::new(),
                    action: "peers".to_string(),
                },
            ],
        },
        OverlaySectionDraft {
            title: "Controls".to_string(),
            items: vec![OverlayItemDraft {
                label: "Remap".to_string(),
                subtitle: String::new(),
                icon: String::new(),
                action: "toggle_remap".to_string(),
            }],
        },
    ];
    sections.extend(extra.iter().cloned());
    sections
}

fn default_popup_entry(
    id: &str,
    name: &str,
    hotkey: &str,
    style: &str,
    columns: u32,
    sections: Vec<OverlaySectionDraft>,
) -> OverlayEntryDraft {
    OverlayEntryDraft {
        id: id.to_string(),
        name: name.to_string(),
        enabled: true,
        mode: "popup".to_string(),
        style: style.to_string(),
        hotkey: hotkey.to_string(),
        columns,
        anchor: "bottom-right".to_string(),
        margin: 16,
        grid_resize_mode: "reflow".to_string(),
        grid_tile_display: "auto".to_string(),
        grid_tile_width: DEFAULT_GRID_TILE_WIDTH,
        grid_tile_height: DEFAULT_GRID_TILE_HEIGHT,
        grid_locked: false,
        radial_center_radius: DEFAULT_RADIAL_CENTER_RADIUS,
        radial_inner_radius: DEFAULT_RADIAL_INNER_RADIUS,
        radial_outer_radius: DEFAULT_RADIAL_OUTER_RADIUS,
        radial_sector_gap: DEFAULT_RADIAL_SECTOR_GAP,
        pie_center_radius: DEFAULT_PIE_CENTER_RADIUS,
        pie_orbit_radius: DEFAULT_PIE_ORBIT_RADIUS,
        pie_item_width: DEFAULT_PIE_ITEM_WIDTH,
        pie_item_gap: DEFAULT_PIE_ITEM_GAP,
        sections,
    }
}

fn normalize_grid(raw: &OverlayGridRaw) -> (String, String, u32, u32, bool) {
    let resize_mode = normalize_grid_resize_mode(&raw.resize_mode).to_string();
    let tile_display = normalize_grid_tile_display(&raw.tile_display).to_string();
    let tile_width = raw
        .tile_width
        .clamp(MIN_GRID_TILE_WIDTH, MAX_GRID_TILE_WIDTH);
    let tile_height = raw
        .tile_height
        .clamp(MIN_GRID_TILE_HEIGHT, MAX_GRID_TILE_HEIGHT);
    (
        resize_mode,
        tile_display,
        tile_width,
        tile_height,
        raw.locked,
    )
}

fn normalize_radial(raw: &OverlayRadialRaw) -> (u32, u32, u32, u32) {
    let center = raw
        .center_radius
        .clamp(MIN_RADIAL_CENTER_RADIUS, MAX_RADIAL_CENTER_RADIUS);
    let inner = raw
        .inner_radius
        .clamp(MIN_RADIAL_INNER_RADIUS, MAX_RADIAL_INNER_RADIUS)
        .max(center);
    let min_outer = inner.saturating_add(MIN_RADIAL_RING_THICKNESS);
    let outer = raw
        .outer_radius
        .clamp(MIN_RADIAL_OUTER_RADIUS, MAX_RADIAL_OUTER_RADIUS)
        .max(min_outer)
        .min(MAX_RADIAL_OUTER_RADIUS);
    let gap = raw.sector_gap.min(MAX_RADIAL_SECTOR_GAP);
    (center, inner, outer, gap)
}

fn normalize_pie(raw: &OverlayPieRaw) -> (u32, u32, u32, u32) {
    let center = raw
        .center_radius
        .clamp(MIN_PIE_CENTER_RADIUS, MAX_PIE_CENTER_RADIUS);
    let orbit = raw
        .orbit_radius
        .clamp(MIN_PIE_ORBIT_RADIUS, MAX_PIE_ORBIT_RADIUS);
    let width = raw.item_width.clamp(MIN_PIE_ITEM_WIDTH, MAX_PIE_ITEM_WIDTH);
    let gap = raw.item_gap.min(MAX_PIE_ITEM_GAP);
    (center, orbit, width, gap)
}

fn validate_hotkey_syntax(spec: &str) -> Result<String, String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win = false;
    let mut primary: Option<String> = None;
    let mut is_fn_key = false;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            return Err(format!("empty token in hotkey '{spec}'."));
        }
        match tok.as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "win" | "super" | "meta" => win = true,
            _ => {
                let valid = matches!(
                    tok.as_str(),
                    "space" | "tab" | "esc" | "escape" | "enter" | "return"
                ) || (tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphanumeric())
                    || (tok.starts_with('f')
                        && tok[1..]
                            .parse::<u8>()
                            .ok()
                            .is_some_and(|n| (1..=12).contains(&n)));
                if !valid {
                    return Err(format!("unknown key '{tok}' in hotkey '{spec}'."));
                }
                if tok.starts_with('f') && tok.len() >= 2 {
                    is_fn_key = true;
                }
                let canonical_primary = match tok.as_str() {
                    "escape" => "esc".to_string(),
                    "return" => "enter".to_string(),
                    other => other.to_string(),
                };
                if primary.replace(canonical_primary).is_some() {
                    return Err(format!("multiple primary keys in hotkey '{spec}'."));
                }
            }
        }
    }

    let primary = primary.ok_or_else(|| format!("missing primary key in hotkey '{spec}'."))?;
    if !(ctrl || alt || shift || win) && !is_fn_key {
        return Err(format!(
            "hotkey '{spec}' must include a modifier (ctrl, alt, shift, win) or be F1-F12."
        ));
    }

    let mut parts = Vec::new();
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if win {
        parts.push("win");
    }
    parts.push(&primary);
    Ok(parts.join("+"))
}

fn validate_item_action(action: &str) -> Result<(), String> {
    let trimmed = action.trim();
    if matches!(
        trimmed,
        "home"
            | "peers"
            | "toggle_remap"
            | "toggle_pointer_mode"
            | "next_display"
            | "prev_display"
            | "toggle_all_displays"
    ) {
        return Ok(());
    }
    if let Some(id) = trimmed.strip_prefix("toggle_overlay:") {
        if !is_valid_overlay_id(id.trim()) {
            return Err(format!(
                "target overlay ID must be 1..={MAX_OVERLAY_ID_LEN} ASCII alphanumeric, '-', or '_' characters."
            ));
        }
        return Ok(());
    }
    if let Some(display) = trimmed.strip_prefix("display:") {
        if display.trim().is_empty() {
            return Err("tablet display must not be empty.".to_string());
        }
        return Ok(());
    }
    if let Some(peer) = trimmed.strip_prefix("go:") {
        if peer.trim().is_empty() {
            return Err("target peer name must not be empty.".to_string());
        }
        return Ok(());
    }
    if let Some(chord) = trimmed.strip_prefix("keys:") {
        let keys: Vec<&str> = chord
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if keys.is_empty() || keys.len() > MAX_CHORD_KEYS {
            return Err(format!(
                "key chord must contain 1 to {MAX_CHORD_KEYS} keys."
            ));
        }
        for (idx, k) in keys.iter().enumerate() {
            if KeyCode::from_name(k).is_none() {
                // Safety: do not echo key names into error messages or logs.
                return Err(format!("unknown key at position {} in key chord.", idx + 1));
            }
        }
        return Ok(());
    }
    Err("invalid action specifier.".to_string())
}

// -- Raw deserialization & serialization structs --

#[derive(Deserialize)]
struct OverlayItemRaw {
    #[serde(default)]
    label: String,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    action: String,
}

#[derive(Deserialize)]
struct OverlaySectionRawItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    items: Vec<OverlayItemRaw>,
}

impl OverlaySectionDraft {
    fn from_raw(raw: OverlaySectionRawItem) -> Self {
        Self {
            title: raw.title,
            items: raw
                .items
                .into_iter()
                .map(|it| OverlayItemDraft {
                    label: it.label,
                    subtitle: it.subtitle.unwrap_or_default(),
                    icon: it.icon.unwrap_or_default().trim().to_string(),
                    action: it.action,
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
struct OverlayPinnedRaw {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_pinned_style")]
    style: String,
    #[serde(default = "default_pinned_anchor")]
    anchor: String,
    #[serde(default = "default_pinned_margin")]
    margin: u32,
    #[serde(default = "default_pinned_columns")]
    columns: u32,
}

impl Default for OverlayPinnedRaw {
    fn default() -> Self {
        Self {
            enabled: false,
            style: default_pinned_style(),
            anchor: default_pinned_anchor(),
            margin: default_pinned_margin(),
            columns: default_pinned_columns(),
        }
    }
}

#[derive(Deserialize)]
struct OverlayRadialRaw {
    #[serde(default = "default_radial_center_radius")]
    center_radius: u32,
    #[serde(default = "default_radial_inner_radius")]
    inner_radius: u32,
    #[serde(default = "default_radial_outer_radius")]
    outer_radius: u32,
    #[serde(default = "default_radial_sector_gap")]
    sector_gap: u32,
}

impl Default for OverlayRadialRaw {
    fn default() -> Self {
        Self {
            center_radius: DEFAULT_RADIAL_CENTER_RADIUS,
            inner_radius: DEFAULT_RADIAL_INNER_RADIUS,
            outer_radius: DEFAULT_RADIAL_OUTER_RADIUS,
            sector_gap: DEFAULT_RADIAL_SECTOR_GAP,
        }
    }
}

#[derive(Deserialize)]
struct OverlayPieRaw {
    #[serde(default = "default_pie_center_radius")]
    center_radius: u32,
    #[serde(default = "default_pie_orbit_radius")]
    orbit_radius: u32,
    #[serde(default = "default_pie_item_width")]
    item_width: u32,
    #[serde(default = "default_pie_item_gap")]
    item_gap: u32,
}

impl Default for OverlayPieRaw {
    fn default() -> Self {
        Self {
            center_radius: DEFAULT_PIE_CENTER_RADIUS,
            orbit_radius: DEFAULT_PIE_ORBIT_RADIUS,
            item_width: DEFAULT_PIE_ITEM_WIDTH,
            item_gap: DEFAULT_PIE_ITEM_GAP,
        }
    }
}

#[derive(Deserialize)]
struct OverlayGridRaw {
    #[serde(default = "default_grid_resize_mode")]
    resize_mode: String,
    #[serde(default = "default_grid_tile_display")]
    tile_display: String,
    #[serde(default = "default_grid_tile_width")]
    tile_width: u32,
    #[serde(default = "default_grid_tile_height")]
    tile_height: u32,
    #[serde(default)]
    locked: bool,
}

impl Default for OverlayGridRaw {
    fn default() -> Self {
        Self {
            resize_mode: default_grid_resize_mode(),
            tile_display: default_grid_tile_display(),
            tile_width: DEFAULT_GRID_TILE_WIDTH,
            tile_height: DEFAULT_GRID_TILE_HEIGHT,
            locked: false,
        }
    }
}

#[derive(Deserialize)]
struct OverlayEntryRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default = "default_style")]
    style: String,
    #[serde(default)]
    hotkey: String,
    #[serde(default = "default_columns")]
    columns: u32,
    #[serde(default = "default_pinned_anchor")]
    anchor: String,
    #[serde(default = "default_pinned_margin")]
    margin: u32,
    #[serde(default)]
    grid: OverlayGridRaw,
    #[serde(default)]
    radial: OverlayRadialRaw,
    #[serde(default)]
    pie: OverlayPieRaw,
    #[serde(default)]
    sections: Vec<OverlaySectionRawItem>,
}

#[derive(Deserialize)]
struct OverlaySectionRaw {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_hotkey")]
    hotkey: String,
    #[serde(default = "default_style")]
    style: String,
    #[serde(default = "default_columns")]
    columns: u32,
    #[serde(default)]
    grid: OverlayGridRaw,
    #[serde(default)]
    radial: OverlayRadialRaw,
    #[serde(default)]
    pie: OverlayPieRaw,
    #[serde(default)]
    pinned: OverlayPinnedRaw,
    #[serde(default)]
    sections: Vec<OverlaySectionRawItem>,
    #[serde(default)]
    overlays: Vec<OverlayEntryRaw>,
}

const fn default_true() -> bool {
    true
}
fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_string()
}
fn default_mode() -> String {
    "popup".to_string()
}
fn default_style() -> String {
    "radial".to_string()
}
const fn default_columns() -> u32 {
    3
}
fn default_pinned_style() -> String {
    "sectioned_grid".to_string()
}
fn default_pinned_anchor() -> String {
    "bottom-right".to_string()
}
const fn default_pinned_margin() -> u32 {
    16
}
const fn default_pinned_columns() -> u32 {
    2
}
const fn default_radial_center_radius() -> u32 {
    DEFAULT_RADIAL_CENTER_RADIUS
}
const fn default_radial_inner_radius() -> u32 {
    DEFAULT_RADIAL_INNER_RADIUS
}
const fn default_radial_outer_radius() -> u32 {
    DEFAULT_RADIAL_OUTER_RADIUS
}
const fn default_radial_sector_gap() -> u32 {
    DEFAULT_RADIAL_SECTOR_GAP
}
const fn default_pie_center_radius() -> u32 {
    DEFAULT_PIE_CENTER_RADIUS
}
const fn default_pie_orbit_radius() -> u32 {
    DEFAULT_PIE_ORBIT_RADIUS
}
const fn default_pie_item_width() -> u32 {
    DEFAULT_PIE_ITEM_WIDTH
}
const fn default_pie_item_gap() -> u32 {
    DEFAULT_PIE_ITEM_GAP
}
fn default_grid_resize_mode() -> String {
    "reflow".to_string()
}
fn default_grid_tile_display() -> String {
    "auto".to_string()
}
const fn default_grid_tile_width() -> u32 {
    DEFAULT_GRID_TILE_WIDTH
}
const fn default_grid_tile_height() -> u32 {
    DEFAULT_GRID_TILE_HEIGHT
}

#[derive(Serialize)]
struct OverlayGridSer<'a> {
    resize_mode: &'a str,
    tile_display: &'a str,
    tile_width: u32,
    tile_height: u32,
    locked: bool,
}

#[derive(Serialize)]
struct OverlayRadialSer {
    center_radius: u32,
    inner_radius: u32,
    outer_radius: u32,
    sector_gap: u32,
}

#[derive(Serialize)]
struct OverlayPieSer {
    center_radius: u32,
    orbit_radius: u32,
    item_width: u32,
    item_gap: u32,
}

#[derive(Serialize)]
struct OverlayItemSer<'a> {
    label: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<&'a str>,
    action: &'a str,
}

#[derive(Serialize)]
struct OverlaySectionSer<'a> {
    title: &'a str,
    items: Vec<OverlayItemSer<'a>>,
}

#[derive(Serialize)]
struct OverlayEntrySer<'a> {
    id: &'a str,
    name: &'a str,
    enabled: bool,
    mode: &'a str,
    style: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    hotkey: Option<&'a str>,
    columns: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    margin: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid: Option<OverlayGridSer<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    radial: Option<OverlayRadialSer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pie: Option<OverlayPieSer>,
    sections: Vec<OverlaySectionSer<'a>>,
}

#[derive(Serialize)]
struct OverlaySectionSerRoot<'a> {
    enabled: bool,
    overlays: Vec<OverlayEntrySer<'a>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_flat_config_loads_default_popup_and_pinned() {
        let ctmt = r#"
overlay: (
    enabled: true,
    hotkey: "alt+space",
    style: "grid",
    columns: 4,
    pinned: (
        enabled: true,
        style: "sectioned_grid",
        anchor: "top-left",
        margin: 24,
        columns: 2,
    ),
    sections: (
        (
            title: "Shortcuts",
            items: (
                (label: "Copy", action: "keys:LeftCtrl+C"),
            ),
        ),
    ),
)
"#;
        let state = OverlayEditorState::load_from_merged_ctmt(ctmt);
        assert!(state.module_enabled);
        assert!(!state.dirty);
        assert_eq!(state.overlays.len(), 2);

        let popup = &state.overlays[0];
        assert_eq!(popup.id, DEFAULT_POPUP_ID);
        assert_eq!(popup.mode, "popup");
        assert_eq!(popup.style, "grid");
        assert_eq!(popup.hotkey, "alt+space");
        assert_eq!(popup.columns, 4);
        assert_eq!(popup.sections.len(), 3);
        assert_eq!(popup.sections[0].title, "PCs");
        assert_eq!(popup.sections[1].title, "Controls");
        assert_eq!(popup.sections[2].title, "Shortcuts");

        let pinned = &state.overlays[1];
        assert_eq!(pinned.id, DEFAULT_PINNED_ID);
        assert_eq!(pinned.mode, "pinned");
        assert_eq!(pinned.style, "sectioned_grid");
        assert_eq!(pinned.anchor, "top-left");
        assert_eq!(pinned.margin, 24);
        assert_eq!(pinned.columns, 2);
    }

    #[test]
    fn multi_overlay_round_trip_render_and_load() {
        let mut state = OverlayEditorState::default();
        state.add_pinned_overlay();
        state.set_overlay_name("Media HUD".to_string());
        state.set_overlay_anchor("top-right");
        state.set_overlay_margin(20);
        state.set_overlay_columns(3);
        state.select_item(0, 0);
        state.set_item_label("Copy".to_string());
        state.set_item_subtitle("Ctrl+C".to_string());
        state.set_item_action_kind(ActionKind::SendKeys, None, None);

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("valid overlay config should render");
        let reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);

        assert_eq!(reloaded.module_enabled, state.module_enabled);
        assert_eq!(reloaded.overlays.len(), 2);
        assert_eq!(reloaded.overlays[0].id, DEFAULT_POPUP_ID);
        assert_eq!(reloaded.overlays[1].name, "Media HUD");
        assert_eq!(reloaded.overlays[1].mode, "pinned");
        assert_eq!(reloaded.overlays[1].anchor, "top-right");
        assert_eq!(reloaded.overlays[1].margin, 20);
        assert_eq!(reloaded.overlays[1].columns, 3);
        assert_eq!(reloaded.overlays[1].sections[0].items[0].label, "Copy");
        assert_eq!(reloaded.overlays[1].sections[0].items[0].subtitle, "Ctrl+C");
        assert_eq!(
            reloaded.overlays[1].sections[0].items[0].action,
            "keys:LeftCtrl+C"
        );
    }

    #[test]
    fn add_duplicate_delete_overlays_and_sections_items() {
        let mut state = OverlayEditorState::default();
        assert_eq!(state.overlays.len(), 1);

        state.add_popup_overlay();
        assert_eq!(state.overlays.len(), 2);
        assert_eq!(state.selected_overlay, 1);
        assert!(state.dirty);

        state.duplicate_selected_overlay();
        assert_eq!(state.overlays.len(), 3);
        assert_eq!(state.selected_overlay, 2);
        assert_ne!(state.overlays[1].id, state.overlays[2].id);
        assert_ne!(state.overlays[1].hotkey, state.overlays[2].hotkey);

        state.add_section();
        let sec_count = state.current_overlay().unwrap().sections.len();
        assert_eq!(sec_count, 2);
        state.rename_section(1, "Macros".to_string());
        state.add_item(1);
        state.add_item(1);
        assert_eq!(state.current_overlay().unwrap().sections[1].items.len(), 2);

        state.move_item(1, 1, 1, 0);
        assert_eq!(state.selection, Some(OverlaySelection::Item(1, 0)));

        state.move_section(1, 0);
        assert_eq!(state.current_overlay().unwrap().sections[0].title, "Macros");
        assert_eq!(state.selection, Some(OverlaySelection::Item(0, 0)));

        state.delete_item(0, 0);
        assert_eq!(state.current_overlay().unwrap().sections[0].items.len(), 1);

        state.delete_section(0);
        assert_eq!(state.current_overlay().unwrap().sections.len(), 1);

        state.delete_selected_overlay();
        assert_eq!(state.overlays.len(), 2);
    }

    #[test]
    fn moving_items_across_sections_keeps_the_selection_on_its_item() {
        let mut state = OverlayEditorState::default();
        let a = state.current_overlay().unwrap().sections.len();
        let b = a + 1;
        state.add_section();
        state.add_section();
        for sec in [a, b] {
            state.add_item(sec);
            state.add_item(sec);
            state.add_item(sec);
        }
        let label = |state: &OverlayEditorState, sec: usize, item: usize| {
            state.current_overlay().unwrap().sections[sec].items[item]
                .label
                .clone()
        };
        let moved = label(&state, a, 0);
        let after = label(&state, b, 1);

        // The selected item moves; a selection elsewhere shifts with it.
        state.select_item(b, 1);
        state.move_item(a, 0, b, 1);
        assert_eq!(label(&state, b, 1), moved);
        assert_eq!(state.current_overlay().unwrap().sections[a].items.len(), 2);
        assert_eq!(state.selection, Some(OverlaySelection::Item(b, 2)));
        assert_eq!(state.current_item().unwrap().label, after);

        state.select_item(b, 1);
        state.move_item(b, 1, a, 99);
        assert_eq!(state.selection, Some(OverlaySelection::Item(a, 2)));
        assert_eq!(state.current_item().unwrap().label, moved);

        // Within a section, `to` is the index once removed.
        state.move_item(a, 0, a, 2);
        assert_eq!(state.selection, Some(OverlaySelection::Item(a, 1)));
        assert_eq!(state.current_item().unwrap().label, moved);
    }

    #[test]
    fn folded_sections_survive_reloads_and_follow_moves() {
        let mut state = OverlayEditorState::default();
        let ctmt = state.render_overlay_module_cotomet(None).unwrap();
        state.add_section();
        state.add_section();
        state.dirty = false;
        let last = state.current_overlay().unwrap().sections.len() - 1;
        state.set_section_expanded(0, false);
        state.set_section_expanded(last, false);
        assert!(!state.dirty, "folding is not an edit");

        // A clean draft is reloaded from the daemon; the folds stay.
        state.add_section();
        state.dirty = false;
        let ctmt_with_sections = state.render_overlay_module_cotomet(None).unwrap();
        state.sync_from_daemon_if_clean(&ctmt_with_sections);
        assert!(state.is_section_collapsed(0));
        assert!(state.is_section_collapsed(last));
        assert!(!state.is_section_collapsed(1));

        // Folds follow moves and deletes.
        state.move_section(0, 1);
        assert!(!state.is_section_collapsed(0));
        assert!(state.is_section_collapsed(1));
        state.delete_section(0);
        assert!(state.is_section_collapsed(0));
        assert!(state.is_section_collapsed(last - 1));

        // ... and the overlay's id; a reload without the sections drops them.
        state.set_overlay_id("renamed".to_string());
        assert!(state.is_section_collapsed(0));
        state.dirty = false;
        state.sync_from_daemon_if_clean(&ctmt);
        assert!(state.collapsed_sections.is_empty());
    }

    #[test]
    fn moving_and_deleting_sections_keeps_the_selection_on_its_section() {
        let mut state = OverlayEditorState::default();
        state.add_section();
        state.add_section();
        state.select_section(0);
        state.move_section(0, 2);
        assert_eq!(state.selection, Some(OverlaySelection::Section(2)));
        state.move_section(1, 0);
        assert_eq!(state.selection, Some(OverlaySelection::Section(2)));
        state.delete_section(0);
        assert_eq!(state.selection, Some(OverlaySelection::Section(1)));
        state.delete_section(1);
        assert_eq!(state.selection, None);
    }

    #[test]
    fn action_kind_switching_and_chord_editing() {
        let mut state = OverlayEditorState::default();
        state.select_item(0, 0);

        state.set_item_action_kind(ActionKind::OnlinePeers, None, None);
        assert_eq!(state.current_item().unwrap().action, "peers");

        state.set_item_action_kind(ActionKind::GoToPeer, Some("windows"), None);
        assert_eq!(state.current_item().unwrap().action, "go:windows");
        state.set_item_peer("linux-box".to_string());
        assert_eq!(state.current_item().unwrap().action, "go:linux-box");

        state.set_item_action_kind(ActionKind::ToggleRemap, None, None);
        assert_eq!(state.current_item().unwrap().action, "toggle_remap");

        state.set_item_action_kind(ActionKind::ToggleOverlay, None, Some("default-pinned"));
        assert_eq!(
            state.current_item().unwrap().action,
            "toggle_overlay:default-pinned"
        );
        state.set_item_overlay_id("media-hud".to_string());
        assert_eq!(
            state.current_item().unwrap().action,
            "toggle_overlay:media-hud"
        );

        state.set_item_action_kind(ActionKind::SendKeys, None, None);
        assert_eq!(state.current_item().unwrap().action, "keys:LeftCtrl+C");
        state.clear_item_chord_keys();
        state.append_item_chord_key("LeftCtrl");
        state.append_item_chord_key("LeftShift");
        state.append_item_chord_key("V");
        assert_eq!(
            state.current_item().unwrap().action,
            "keys:LeftCtrl+LeftShift+V"
        );
        state.remove_last_item_chord_key();
        assert_eq!(
            state.current_item().unwrap().action,
            "keys:LeftCtrl+LeftShift"
        );
    }

    #[test]
    fn mode_switch_popup_to_pinned_converts_radial_to_sectioned_grid() {
        let mut state = OverlayEditorState::default();
        assert_eq!(state.overlays[0].mode, "popup");
        assert_eq!(state.overlays[0].style, "radial");

        state.set_overlay_mode("pinned");
        assert_eq!(state.overlays[0].mode, "pinned");
        assert_eq!(state.overlays[0].style, "sectioned_grid");
    }

    #[test]
    fn dirty_editor_is_not_overwritten_by_daemon_sync() {
        let mut state = OverlayEditorState::default();
        state.set_overlay_name("Unsaved Draft".to_string());
        assert!(state.dirty);

        let updated = state.sync_from_daemon_if_clean("overlay: (enabled: false)");
        assert!(!updated);
        assert_eq!(state.overlays[0].name, "Unsaved Draft");
        assert!(state.module_enabled);
    }

    #[test]
    fn radial_geometry_round_trip_and_auto_clamping_setters() {
        let mut state = OverlayEditorState::default();

        // Increasing center_radius above inner_radius bumps inner_radius and outer_radius if needed.
        state.set_overlay_radial_outer_radius(100);
        assert_eq!(state.overlays[0].radial_outer_radius, 100);
        assert_eq!(state.overlays[0].radial_inner_radius, 48);

        state.set_overlay_radial_center_radius(80);
        assert_eq!(state.overlays[0].radial_center_radius, 80);
        assert_eq!(state.overlays[0].radial_inner_radius, 80);
        assert_eq!(
            state.overlays[0].radial_outer_radius,
            80 + MIN_RADIAL_RING_THICKNESS
        );

        // Decreasing inner_radius below center_radius pulls center_radius down.
        state.set_overlay_radial_inner_radius(50);
        assert_eq!(state.overlays[0].radial_inner_radius, 50);
        assert_eq!(state.overlays[0].radial_center_radius, 50);

        // Decreasing outer_radius below inner + 32 pulls inner and center down.
        state.set_overlay_radial_outer_radius(80);
        assert_eq!(state.overlays[0].radial_outer_radius, 80);
        assert_eq!(state.overlays[0].radial_inner_radius, 48);
        assert_eq!(state.overlays[0].radial_center_radius, 48);

        // Custom valid values round-trip cleanly through cotomet.
        state.set_overlay_radial_center_radius(36);
        state.set_overlay_radial_inner_radius(42);
        state.set_overlay_radial_outer_radius(200);
        state.set_overlay_radial_sector_gap(8);

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("valid radial geometry should render");
        assert!(rendered.contains("center_radius: 36"));
        assert!(rendered.contains("inner_radius: 42"));
        assert!(rendered.contains("outer_radius: 200"));
        assert!(rendered.contains("sector_gap: 8"));

        let reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);
        assert_eq!(reloaded.overlays[0].radial_center_radius, 36);
        assert_eq!(reloaded.overlays[0].radial_inner_radius, 42);
        assert_eq!(reloaded.overlays[0].radial_outer_radius, 200);
        assert_eq!(reloaded.overlays[0].radial_sector_gap, 8);

        // Direct invalid mutations are caught by validate().
        let mut invalid = reloaded;
        invalid.overlays[0].radial_inner_radius = 30; // < center_radius (36)
        assert!(invalid.render_overlay_module_cotomet(None).is_err());

        invalid.overlays[0].radial_inner_radius = 180; // > MAX_RADIAL_INNER_RADIUS
        assert!(invalid.render_overlay_module_cotomet(None).is_err());
    }

    #[test]
    fn pie_style_round_trip_clamping_and_mode_conversion() {
        let mut state = OverlayEditorState::default();
        state.set_overlay_style("pie");
        assert_eq!(state.overlays[0].style, "pie");

        // Out-of-bounds setter values clamp to valid ranges.
        state.set_overlay_pie_center_radius(1);
        assert_eq!(state.overlays[0].pie_center_radius, MIN_PIE_CENTER_RADIUS);
        state.set_overlay_pie_orbit_radius(999);
        assert_eq!(state.overlays[0].pie_orbit_radius, MAX_PIE_ORBIT_RADIUS);
        state.set_overlay_pie_item_width(10);
        assert_eq!(state.overlays[0].pie_item_width, MIN_PIE_ITEM_WIDTH);
        state.set_overlay_pie_item_gap(99);
        assert_eq!(state.overlays[0].pie_item_gap, MAX_PIE_ITEM_GAP);

        // Custom valid values round-trip cleanly through cotomet.
        state.set_overlay_pie_center_radius(24);
        state.set_overlay_pie_orbit_radius(92);
        state.set_overlay_pie_item_width(144);
        state.set_overlay_pie_item_gap(10);

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("valid pie geometry should render");
        assert!(rendered.contains("style: pie"));
        assert!(rendered.contains("center_radius: 24"));
        assert!(rendered.contains("orbit_radius: 92"));
        assert!(rendered.contains("item_width: 144"));
        assert!(rendered.contains("item_gap: 10"));

        let mut reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);
        assert_eq!(reloaded.overlays[0].style, "pie");
        assert_eq!(reloaded.overlays[0].pie_center_radius, 24);
        assert_eq!(reloaded.overlays[0].pie_orbit_radius, 92);
        assert_eq!(reloaded.overlays[0].pie_item_width, 144);
        assert_eq!(reloaded.overlays[0].pie_item_gap, 10);

        // Switching mode from popup to pinned converts "pie" to "sectioned_grid".
        reloaded.set_overlay_mode("pinned");
        assert_eq!(reloaded.overlays[0].mode, "pinned");
        assert_eq!(reloaded.overlays[0].style, "sectioned_grid");
    }

    #[test]
    fn item_icon_round_trip_and_validation() {
        let mut state = OverlayEditorState::default();
        // Default Auto icon is omitted in rendered .ctmt.
        let rendered_default = state
            .render_overlay_module_cotomet(None)
            .expect("default icons should render");
        assert!(!rendered_default.contains("icon:"));

        // Set explicit Tabler icon and "none" on two items.
        state.select_item(0, 0);
        state.set_item_icon("terminal".to_string());
        state.select_item(0, 1);
        state.set_item_icon("none".to_string());

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("valid icons should render");
        assert!(rendered.contains("icon: terminal"));
        assert!(rendered.contains("icon: \"none\"") || rendered.contains("icon: none"));

        let mut reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);
        assert_eq!(reloaded.overlays[0].sections[0].items[0].icon, "terminal");
        assert_eq!(reloaded.overlays[0].sections[0].items[1].icon, "none");
        assert_eq!(
            resolve_item_icon_slug(&reloaded.overlays[0].sections[0].items[0].icon, "home")
                .as_deref(),
            Some("terminal")
        );
        assert_eq!(
            resolve_item_icon_slug(&reloaded.overlays[0].sections[0].items[1].icon, "peers"),
            None
        );
        assert_eq!(
            resolve_item_icon_slug("", "toggle_overlay:hud-1").as_deref(),
            Some("layout-grid")
        );

        // Invalid icon slug is rejected by validate().
        reloaded.overlays[0].sections[0].items[0].icon = "not-a-real-icon".to_string();
        assert!(reloaded.render_overlay_module_cotomet(None).is_err());
    }

    #[test]
    fn grid_config_omitted_when_default_and_round_trips_when_customized() {
        let mut state = OverlayEditorState::default();
        state.add_pinned_overlay();
        // All grid fields are default -> `grid:` should be omitted.
        let rendered_default = state
            .render_overlay_module_cotomet(None)
            .expect("default grid should render");
        assert!(!rendered_default.contains("grid:"));

        // Out-of-bounds setter values clamp cleanly.
        state.set_overlay_grid_tile_width(10);
        assert_eq!(state.overlays[1].grid_tile_width, MIN_GRID_TILE_WIDTH);
        state.set_overlay_grid_tile_width(999);
        assert_eq!(state.overlays[1].grid_tile_width, MAX_GRID_TILE_WIDTH);
        state.set_overlay_grid_tile_height(5);
        assert_eq!(state.overlays[1].grid_tile_height, MIN_GRID_TILE_HEIGHT);
        state.set_overlay_grid_tile_height(999);
        assert_eq!(state.overlays[1].grid_tile_height, MAX_GRID_TILE_HEIGHT);

        // Customize grid fields and verify round-trip.
        state.set_overlay_grid_resize_mode("scale");
        state.set_overlay_grid_tile_display("icon_only");
        state.set_overlay_grid_tile_width(96);
        state.set_overlay_grid_tile_height(48);
        state.set_overlay_grid_locked(true);

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("custom grid should render");
        assert!(rendered.contains("grid:"));
        assert!(rendered.contains("resize_mode: scale"));
        assert!(rendered.contains("tile_display: icon_only"));
        assert!(rendered.contains("tile_width: 96"));
        assert!(rendered.contains("tile_height: 48"));
        assert!(rendered.contains("locked: true"));

        let mut reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);
        assert_eq!(reloaded.overlays[1].grid_resize_mode, "scale");
        assert_eq!(reloaded.overlays[1].grid_tile_display, "icon_only");
        assert_eq!(reloaded.overlays[1].grid_tile_width, 96);
        assert_eq!(reloaded.overlays[1].grid_tile_height, 48);
        assert!(reloaded.overlays[1].grid_locked);

        // Direct invalid mutations are caught by validate().
        reloaded.overlays[1].grid_tile_width = 10;
        assert!(reloaded.render_overlay_module_cotomet(None).is_err());
        reloaded.overlays[1].grid_tile_width = DEFAULT_GRID_TILE_WIDTH;
        reloaded.overlays[1].grid_resize_mode = "bogus".to_string();
        assert!(reloaded.render_overlay_module_cotomet(None).is_err());
    }

    #[test]
    fn tablet_display_actions_round_trip() {
        for action in [
            "toggle_pointer_mode",
            "next_display",
            "prev_display",
            "toggle_all_displays",
            "display:DP-3",
        ] {
            assert!(validate_item_action(action).is_ok());
            assert_eq!(format_item_action(&parse_item_action(action)), action);
        }
        assert!(validate_item_action("display:").is_err());
    }

    #[test]
    fn toggle_overlay_action_round_trip_and_validation() {
        let mut state = OverlayEditorState::default();
        state.select_item(0, 0);
        state.set_item_label("Media HUD".to_string());
        state.set_item_action_kind(ActionKind::ToggleOverlay, None, Some("media_hud-1"));

        assert_eq!(
            format_action_badge(&state.current_item().unwrap().action),
            "Toggle: media_hud-1"
        );
        assert_eq!(format_action_badge("toggle_overlay:"), "Toggle: (unset)");

        let rendered = state
            .render_overlay_module_cotomet(None)
            .expect("valid toggle_overlay should render");
        assert!(rendered.contains("toggle_overlay:media_hud-1"));

        let mut reloaded = OverlayEditorState::load_from_merged_ctmt(&rendered);
        let parsed = parse_item_action(&reloaded.overlays[0].sections[0].items[0].action);
        assert_eq!(parsed.kind, ActionKind::ToggleOverlay);
        assert_eq!(parsed.overlay_id, "media_hud-1");

        // Empty overlay ID fails validation.
        reloaded.overlays[0].sections[0].items[0].action = "toggle_overlay:".to_string();
        assert!(reloaded.render_overlay_module_cotomet(None).is_err());

        // Invalid characters in overlay ID fail validation.
        reloaded.overlays[0].sections[0].items[0].action = "toggle_overlay:bad id!".to_string();
        assert!(reloaded.render_overlay_module_cotomet(None).is_err());
    }

    #[test]
    fn selector_label_names_mode_and_disabled_state() {
        let mut state = OverlayEditorState::default();
        state.set_overlay_name("Main Menu".to_string());
        assert_eq!(state.overlays[0].selector_label(), "Main Menu · Popup");

        state.set_overlay_enabled(false);
        assert_eq!(
            state.overlays[0].selector_label(),
            "Main Menu · Popup · Off"
        );

        state.add_pinned_overlay();
        let pinned = state
            .current_overlay()
            .expect("the new overlay is selected");
        assert!(pinned.selector_label().ends_with(" · Pinned"));
    }

    #[test]
    fn module_switch_saves_the_applied_config_without_draft_edits() {
        let applied = OverlayEditorState::default()
            .render_overlay_module_cotomet(None)
            .expect("default config renders");

        let mut draft = OverlayEditorState::load_from_merged_ctmt(&applied);
        draft.set_overlay_name("Unsaved Draft".to_string());

        let saved = OverlayEditorState::render_applied_with_module_enabled(&applied, false)
            .expect("applied config renders");
        draft.mirror_applied_module_enabled(false);

        let reloaded = OverlayEditorState::load_from_merged_ctmt(&saved);
        assert!(!reloaded.module_enabled);
        assert_ne!(reloaded.overlays[0].name, "Unsaved Draft");

        assert!(!draft.module_enabled);
        assert!(draft.dirty, "the draft keeps its unsaved edits");
        assert_eq!(draft.overlays[0].name, "Unsaved Draft");
    }
}
