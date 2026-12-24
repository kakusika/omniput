//! Configuration parsing, hotkey syntax parsing, action parsing, and validation
//! for the `overlay` module.

use std::collections::HashSet;

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use omniput_proto::KeyCode;
use serde::Deserialize;

/// Registered module name for `omniput-overlay`.
pub const OVERLAY_MODULE_NAME: &str = "overlay";

/// Wire protocol version advertised via `omniput-module-sdk`.
pub const OVERLAY_PROTOCOL_VERSION: u32 = 1;

/// Default global hotkey used to summon the overlay menu.
pub const DEFAULT_HOTKEY: &str = "ctrl+alt+space";

/// Default synthesized popup overlay ID for legacy flat configurations.
pub const DEFAULT_POPUP_ID: &str = "default-popup";

/// Default synthesized pinned overlay ID for legacy flat configurations.
pub const DEFAULT_PINNED_ID: &str = "default-pinned";

/// Maximum allowed length for an overlay entry `id`.
pub const MAX_OVERLAY_ID_LEN: usize = 64;

/// Minimum and maximum allowed grid columns.
pub const MIN_GRID_COLUMNS: u32 = 1;
pub const MAX_GRID_COLUMNS: u32 = 6;

/// Minimum, maximum, and default grid tile dimensions in logical pixels.
pub const MIN_GRID_TILE_WIDTH: u32 = 44;
pub const MAX_GRID_TILE_WIDTH: u32 = 320;
pub const DEFAULT_GRID_TILE_WIDTH: u32 = 136;

pub const MIN_GRID_TILE_HEIGHT: u32 = 28;
pub const MAX_GRID_TILE_HEIGHT: u32 = 120;
pub const DEFAULT_GRID_TILE_HEIGHT: u32 = 38;

/// Special icon value that explicitly suppresses the default action icon.
pub const ICON_NONE: &str = "none";

/// Curated catalog of built-in Tabler icon slugs verified to exist in
/// `@origiri-icons/icons.slint` (`TablerIcons`).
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

/// Returns `true` if `name` is `"none"` or a curated built-in Tabler icon slug.
pub fn is_valid_icon_name(name: &str) -> bool {
    name == ICON_NONE || BUILTIN_ICONS.contains(&name)
}

/// Returns the default built-in Tabler icon slug for an [`OverlayAction`].
pub fn default_icon_for_action(action: &OverlayAction) -> Option<&'static str> {
    match action {
        OverlayAction::ReturnHome => Some("home"),
        OverlayAction::OnlinePeers => Some("users"),
        OverlayAction::GoToPeer(_) => Some("device-desktop"),
        OverlayAction::ToggleRemapPaused => Some("toggle-left"),
        OverlayAction::Tablet(command) if command == "toggle_pointer_mode" => Some("toggle-left"),
        OverlayAction::Tablet(_) => Some("device-desktop"),
        OverlayAction::ToggleOverlay(_) => Some("layout-grid"),
        OverlayAction::SendKeys(_) => Some("keyboard"),
        OverlayAction::Demo(_) => Some("star"),
    }
}

/// Resolves the effective Tabler icon slug for an item, applying action defaults
/// when `configured` is `None` and suppressing the icon when `configured` is `"none"`.
pub fn resolve_item_icon(configured: Option<&str>, action: &OverlayAction) -> Option<String> {
    match configured.map(str::trim) {
        Some(ICON_NONE) => None,
        Some(name) if !name.is_empty() => Some(name.to_string()),
        _ => default_icon_for_action(action).map(str::to_string),
    }
}

/// How a resized grid overlay adapts its columns when its width changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GridResizeMode {
    /// Responsive reflow: adjusts effective column count to fit width, then
    /// distributes tile widths evenly across the panel.
    #[default]
    Reflow,
    /// Fixed column count: keeps configured columns and scales tile widths evenly.
    Scale,
}

/// How each grid tile presents its icon and label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileDisplayMode {
    /// Shows icon + label normally, automatically switching to icon-only on narrow tiles.
    #[default]
    Auto,
    /// Always shows both icon (if present) and label.
    IconLabel,
    /// Shows only the icon (falls back to label when the item has no icon).
    IconOnly,
    /// Shows only the label (suppresses icon).
    LabelOnly,
}

/// Configurable layout and interaction options for `grid` and `sectioned_grid` overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridOverlayConfig {
    /// How the grid adapts when resized (`"reflow"` by default).
    #[serde(default)]
    pub resize_mode: GridResizeMode,
    /// Tile icon/label presentation mode (`"auto"` by default).
    #[serde(default)]
    pub tile_display: TileDisplayMode,
    /// Preferred tile width in logical pixels (`136` by default, `44..=320`).
    #[serde(default = "default_grid_tile_width")]
    pub tile_width: u32,
    /// Preferred tile height in logical pixels (`38` by default, `28..=120`).
    #[serde(default = "default_grid_tile_height")]
    pub tile_height: u32,
    /// Initial lock state for pinned HUDs (`false` by default).
    #[serde(default)]
    pub locked: bool,
}

impl Default for GridOverlayConfig {
    fn default() -> Self {
        Self {
            resize_mode: GridResizeMode::default(),
            tile_display: TileDisplayMode::default(),
            tile_width: DEFAULT_GRID_TILE_WIDTH,
            tile_height: DEFAULT_GRID_TILE_HEIGHT,
            locked: false,
        }
    }
}

const fn default_grid_tile_width() -> u32 {
    DEFAULT_GRID_TILE_WIDTH
}

const fn default_grid_tile_height() -> u32 {
    DEFAULT_GRID_TILE_HEIGHT
}

/// Maximum allowed pinned margin in logical pixels.
pub const MAX_PINNED_MARGIN: u32 = 200;

/// Minimum, maximum, and default radial menu geometry in logical pixels.
pub const MIN_RADIAL_CENTER_RADIUS: u32 = 16;
pub const MAX_RADIAL_CENTER_RADIUS: u32 = 120;
pub const DEFAULT_RADIAL_CENTER_RADIUS: u32 = 44;

pub const MIN_RADIAL_INNER_RADIUS: u32 = 20;
pub const MAX_RADIAL_INNER_RADIUS: u32 = 160;
pub const DEFAULT_RADIAL_INNER_RADIUS: u32 = 48;

pub const MIN_RADIAL_OUTER_RADIUS: u32 = 80;
pub const MAX_RADIAL_OUTER_RADIUS: u32 = 300;
pub const DEFAULT_RADIAL_OUTER_RADIUS: u32 = 170;

/// Minimum radial ring thickness (`outer_radius >= inner_radius + 32`).
pub const MIN_RADIAL_RING_THICKNESS: u32 = 32;

/// Maximum and default gap between adjacent radial sector wedges in logical pixels.
pub const MAX_RADIAL_SECTOR_GAP: u32 = 24;
pub const DEFAULT_RADIAL_SECTOR_GAP: u32 = 4;

/// Configurable polar geometry for a radial wheel overlay in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadialOverlayConfig {
    /// Radius of the center dead-zone circle (`44` by default, `16..=120`).
    #[serde(default = "default_radial_center_radius")]
    pub center_radius: u32,
    /// Inner radius of sector wedges (`48` by default, `20..=160`, `>= center_radius`).
    #[serde(default = "default_radial_inner_radius")]
    pub inner_radius: u32,
    /// Outer radius of sector wedges (`170` by default, `80..=300`, `>= inner_radius + 32`).
    #[serde(default = "default_radial_outer_radius")]
    pub outer_radius: u32,
    /// Physical pixel gap between adjacent sector wedges (`4` by default, `0..=24`).
    #[serde(default = "default_radial_sector_gap")]
    pub sector_gap: u32,
}

impl Default for RadialOverlayConfig {
    fn default() -> Self {
        Self {
            center_radius: DEFAULT_RADIAL_CENTER_RADIUS,
            inner_radius: DEFAULT_RADIAL_INNER_RADIUS,
            outer_radius: DEFAULT_RADIAL_OUTER_RADIUS,
            sector_gap: DEFAULT_RADIAL_SECTOR_GAP,
        }
    }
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

/// Maximum and default minimum gap between adjacent pie cards in logical pixels.
pub const MAX_PIE_ITEM_GAP: u32 = 20;
pub const DEFAULT_PIE_ITEM_GAP: u32 = 8;

/// Configurable polar geometry for a pie menu overlay in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PieOverlayConfig {
    /// Radius of the center dead-zone hub (`28` by default, `14..=60`).
    #[serde(default = "default_pie_center_radius")]
    pub center_radius: u32,
    /// Inner-edge orbit radius for pie cards (`84` by default, `36..=160`).
    #[serde(default = "default_pie_orbit_radius")]
    pub orbit_radius: u32,
    /// Width of each pie pill card (`128` by default, `84..=180`).
    #[serde(default = "default_pie_item_width")]
    pub item_width: u32,
    /// Minimum pixel gap enforced between adjacent pie cards (`8` by default, `0..=20`).
    #[serde(default = "default_pie_item_gap")]
    pub item_gap: u32,
}

impl Default for PieOverlayConfig {
    fn default() -> Self {
        Self {
            center_radius: DEFAULT_PIE_CENTER_RADIUS,
            orbit_radius: DEFAULT_PIE_ORBIT_RADIUS,
            item_width: DEFAULT_PIE_ITEM_WIDTH,
            item_gap: DEFAULT_PIE_ITEM_GAP,
        }
    }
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

/// Display mode for an overlay entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayMode {
    /// On-demand popup summoned by a global hotkey.
    #[default]
    Popup,
    /// Persistent non-focus-stealing HUD anchored on screen.
    Pinned,
}

/// Visual layout style for an overlay surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayStyle {
    /// Circular radial wheel (popup only).
    #[default]
    Radial,
    /// Orbiting pill-card pie menu (popup only).
    Pie,
    /// Flat rectangular tile grid.
    Grid,
    /// Rectangular tile grid grouped by section headers and horizontal separators.
    SectionedGrid,
}

/// Screen edge or corner anchor for the persistent pinned overlay HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PinnedAnchor {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
    Top,
    Bottom,
    Left,
    Right,
}

/// Configuration for the persistent non-focus-stealing pinned overlay HUD.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedOverlayConfig {
    /// Whether the persistent pinned HUD is shown (`false` by default).
    #[serde(default)]
    pub enabled: bool,
    /// Layout style for the pinned HUD (`"sectioned_grid"` by default; `"radial"` is invalid).
    #[serde(default = "default_pinned_style")]
    pub style: OverlayStyle,
    /// Screen edge or corner anchor (`"bottom-right"` by default).
    #[serde(default)]
    pub anchor: PinnedAnchor,
    /// Margin from anchored screen edge(s) in logical pixels (`16` by default, max `200`).
    #[serde(default = "default_pinned_margin")]
    pub margin: u32,
    /// Number of tile columns (`2` by default, `1..=6`).
    #[serde(default = "default_pinned_columns")]
    pub columns: u32,
}

impl Default for PinnedOverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            style: default_pinned_style(),
            anchor: PinnedAnchor::default(),
            margin: default_pinned_margin(),
            columns: default_pinned_columns(),
        }
    }
}

const fn default_pinned_style() -> OverlayStyle {
    OverlayStyle::SectionedGrid
}

const fn default_pinned_margin() -> u32 {
    16
}

const fn default_pinned_columns() -> u32 {
    2
}

/// Single custom item configured under `overlay.sections` or an overlay entry's `sections`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayItemConfig {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Optional Tabler icon slug (or `"none"` to suppress the default action icon).
    #[serde(default)]
    pub icon: Option<String>,
    pub action: String,
}

/// Custom user-defined section under `overlay.sections` or an overlay entry's `sections`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlaySectionConfig {
    pub title: String,
    #[serde(default)]
    pub items: Vec<OverlayItemConfig>,
}

/// Individual overlay entry in `overlay.overlays`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayEntryConfig {
    /// Unique identifier for this overlay (1..=64 ASCII alphanumeric, `-`, `_`).
    pub id: String,
    /// Optional human-readable display name.
    #[serde(default)]
    pub name: String,
    /// Whether this overlay entry is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Display mode (`"popup"` or `"pinned"`).
    #[serde(default)]
    pub mode: OverlayMode,
    /// Visual layout style (`"radial"`, `"grid"`, or `"sectioned_grid"`).
    #[serde(default)]
    pub style: OverlayStyle,
    /// Global hotkey chord (used when `mode == Popup`).
    #[serde(default)]
    pub hotkey: String,
    /// Number of tile columns (`3` by default, `1..=6`).
    #[serde(default = "default_columns")]
    pub columns: u32,
    /// Screen edge or corner anchor (used when `mode == Pinned`).
    #[serde(default)]
    pub anchor: PinnedAnchor,
    /// Margin from anchored screen edge(s) in logical pixels (used when `mode == Pinned`).
    #[serde(default = "default_pinned_margin")]
    pub margin: u32,
    /// Polar geometry for radial wheel popups (`style == Radial`).
    #[serde(default)]
    pub radial: RadialOverlayConfig,
    /// Polar geometry for pie menu popups (`style == Pie`).
    #[serde(default)]
    pub pie: PieOverlayConfig,
    /// Layout and interaction options for `grid` and `sectioned_grid` overlays.
    #[serde(default)]
    pub grid: GridOverlayConfig,
    /// Ordered sections and items displayed by this overlay.
    #[serde(default)]
    pub sections: Vec<OverlaySectionConfig>,
}

/// Configuration for the `overlay` section in `config.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayConfig {
    /// Whether the overlay module is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Global hotkey chord (e.g. `"ctrl+alt+space"`, `"alt+shift+f1"`).
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// Popup layout style (`"radial"` by default).
    #[serde(default)]
    pub style: OverlayStyle,
    /// Number of tile columns for grid / sectioned_grid popups (`3` by default, `1..=6`).
    #[serde(default = "default_columns")]
    pub columns: u32,
    /// Polar geometry for legacy flat radial popup overlays.
    #[serde(default)]
    pub radial: RadialOverlayConfig,
    /// Polar geometry for legacy flat pie popup overlays.
    #[serde(default)]
    pub pie: PieOverlayConfig,
    /// Layout and interaction options for legacy flat grid / sectioned_grid overlays.
    #[serde(default)]
    pub grid: GridOverlayConfig,
    /// Persistent pinned HUD configuration.
    #[serde(default)]
    pub pinned: PinnedOverlayConfig,
    /// Additional user-defined action sections (e.g. shortcuts).
    #[serde(default)]
    pub sections: Vec<OverlaySectionConfig>,
    /// Multi-overlay entries. When non-empty, supersedes the legacy flat fields above.
    #[serde(default)]
    pub overlays: Vec<OverlayEntryConfig>,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            hotkey: default_hotkey(),
            style: OverlayStyle::default(),
            columns: default_columns(),
            radial: RadialOverlayConfig::default(),
            pie: PieOverlayConfig::default(),
            grid: GridOverlayConfig::default(),
            pinned: PinnedOverlayConfig::default(),
            sections: Vec::new(),
            overlays: Vec::new(),
        }
    }
}

impl OverlayConfig {
    /// Builds the default built-in `PCs` + `Controls` sections followed by any
    /// `extra` user-defined sections.
    pub fn default_sections(extra: &[OverlaySectionConfig]) -> Vec<OverlaySectionConfig> {
        let mut sections = vec![
            OverlaySectionConfig {
                title: "PCs".to_string(),
                items: vec![
                    OverlayItemConfig {
                        label: "Home".to_string(),
                        subtitle: None,
                        icon: None,
                        action: "home".to_string(),
                    },
                    OverlayItemConfig {
                        label: "Online Peers".to_string(),
                        subtitle: None,
                        icon: None,
                        action: "peers".to_string(),
                    },
                ],
            },
            OverlaySectionConfig {
                title: "Controls".to_string(),
                items: vec![OverlayItemConfig {
                    label: "Remap".to_string(),
                    subtitle: None,
                    icon: None,
                    action: "toggle_remap".to_string(),
                }],
            },
        ];
        sections.extend(extra.iter().cloned());
        sections
    }

    /// Resolves the effective list of [`OverlayEntryConfig`]s.
    ///
    /// - When `!self.enabled`, returns an empty `Vec`.
    /// - When `!self.overlays.is_empty()`, returns `self.overlays.clone()` verbatim.
    /// - Otherwise synthesizes legacy default popup (and optional pinned HUD) entries.
    pub fn resolved_overlays(&self) -> Vec<OverlayEntryConfig> {
        if !self.enabled {
            return Vec::new();
        }
        if !self.overlays.is_empty() {
            return self.overlays.clone();
        }

        let sections = Self::default_sections(&self.sections);
        let mut out = vec![OverlayEntryConfig {
            id: DEFAULT_POPUP_ID.to_string(),
            name: "Quick Switch".to_string(),
            enabled: true,
            mode: OverlayMode::Popup,
            style: self.style,
            hotkey: self.hotkey.clone(),
            columns: self.columns,
            anchor: PinnedAnchor::default(),
            margin: default_pinned_margin(),
            radial: self.radial,
            pie: self.pie,
            grid: self.grid,
            sections: sections.clone(),
        }];

        if self.pinned.enabled {
            out.push(OverlayEntryConfig {
                id: DEFAULT_PINNED_ID.to_string(),
                name: "Pinned HUD".to_string(),
                enabled: true,
                mode: OverlayMode::Pinned,
                style: self.pinned.style,
                hotkey: String::new(),
                columns: self.pinned.columns,
                anchor: self.pinned.anchor,
                margin: self.pinned.margin,
                radial: RadialOverlayConfig::default(),
                pie: PieOverlayConfig::default(),
                grid: self.grid,
                sections,
            });
        }

        out
    }

    /// Synthesizes a fallback pinned entry (used by `--pin-now` when no pinned
    /// overlay is configured in `resolved_overlays()`).
    pub fn fallback_pinned_entry(&self) -> OverlayEntryConfig {
        let style = match self.pinned.style {
            OverlayStyle::Radial | OverlayStyle::Pie => OverlayStyle::SectionedGrid,
            other => other,
        };
        OverlayEntryConfig {
            id: DEFAULT_PINNED_ID.to_string(),
            name: "Pinned HUD".to_string(),
            enabled: true,
            mode: OverlayMode::Pinned,
            style,
            hotkey: String::new(),
            columns: self.pinned.columns,
            anchor: self.pinned.anchor,
            margin: self.pinned.margin,
            radial: RadialOverlayConfig::default(),
            pie: PieOverlayConfig::default(),
            grid: self.grid,
            sections: Self::default_sections(&self.sections),
        }
    }
}

const fn default_enabled() -> bool {
    true
}

fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_string()
}

const fn default_columns() -> u32 {
    3
}

/// Action attached to an overlay sector or tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    /// Return input focus to the local PC.
    ReturnHome,
    /// Dynamic slot expanding into all known online/configured peers from daemon status.
    OnlinePeers,
    /// Move input focus to the named remote peer.
    GoToPeer(String),
    /// Toggle remap paused/active state on `omniput-daemon`.
    ToggleRemapPaused,
    /// Send this command to `omniput-tablet`: change its pointer mode or the
    /// display it covers.
    Tablet(String),
    /// Toggle visibility of another overlay (typically a pinned HUD) by overlay `id`.
    ToggleOverlay(String),
    /// Inject a key chord on the currently focused PC.
    ///
    /// Safety: key names must never be logged or persisted.
    SendKeys(Vec<String>),
    /// Placeholder/demo action when no daemon is connected.
    Demo(String),
}

/// Parses an overlay action specifier string.
///
/// Supported forms:
/// - `"home"` -> [`OverlayAction::ReturnHome`]
/// - `"peers"` -> [`OverlayAction::OnlinePeers`]
/// - `"go:<pc>"` -> [`OverlayAction::GoToPeer`] (non-empty peer name)
/// - `"toggle_remap"` -> [`OverlayAction::ToggleRemapPaused`]
/// - `"toggle_pointer_mode"`, `"next_display"`, `"prev_display"`, `"toggle_all_displays"`,
///   `"display:<target>"` -> [`OverlayAction::Tablet`]
/// - `"toggle_overlay:<id>"` -> [`OverlayAction::ToggleOverlay`] (valid overlay ID)
/// - `"keys:<Key1>+<Key2>+..."` -> [`OverlayAction::SendKeys`] (1..=8 valid canonical key names)
pub fn parse_overlay_action(spec: &str) -> Result<OverlayAction, String> {
    let trimmed = spec.trim();
    if trimmed == "home" {
        return Ok(OverlayAction::ReturnHome);
    }
    if trimmed == "peers" {
        return Ok(OverlayAction::OnlinePeers);
    }
    if trimmed == "toggle_remap" {
        return Ok(OverlayAction::ToggleRemapPaused);
    }
    if matches!(
        trimmed,
        "toggle_pointer_mode" | "next_display" | "prev_display" | "toggle_all_displays"
    ) {
        return Ok(OverlayAction::Tablet(trimmed.to_string()));
    }
    if let Some(target) = trimmed.strip_prefix("display:") {
        let target = target.trim();
        if target.is_empty() {
            return Err("overlay action 'display:' requires a display name".to_string());
        }
        return Ok(OverlayAction::Tablet(format!("display:{target}")));
    }
    if let Some(peer) = trimmed.strip_prefix("go:") {
        let peer = peer.trim();
        if peer.is_empty() {
            return Err("overlay action 'go:' requires a non-empty peer name".to_string());
        }
        return Ok(OverlayAction::GoToPeer(peer.to_string()));
    }
    if let Some(target_id) = trimmed.strip_prefix("toggle_overlay:") {
        let target_id = target_id.trim();
        if !is_valid_overlay_id(target_id) {
            return Err(format!(
                "overlay action 'toggle_overlay:' requires a valid overlay id (1..={MAX_OVERLAY_ID_LEN} ASCII alphanumeric, '-', or '_' characters)"
            ));
        }
        return Ok(OverlayAction::ToggleOverlay(target_id.to_string()));
    }
    if let Some(chord) = trimmed.strip_prefix("keys:") {
        let mut keys = Vec::new();
        for raw in chord.split('+') {
            let key = raw.trim();
            if key.is_empty() {
                return Err(
                    "overlay action 'keys:' must contain 1 to 8 non-empty key names".to_string(),
                );
            }
            keys.push(key.to_string());
        }
        if !(1..=8).contains(&keys.len()) {
            return Err(format!(
                "overlay action 'keys:' requires 1 to 8 keys (got {})",
                keys.len()
            ));
        }
        for (idx, key) in keys.iter().enumerate() {
            if KeyCode::from_name(key).is_none() {
                // Safety: do not echo key names into error messages or logs.
                return Err(format!(
                    "overlay action 'keys:' contains an unknown key name at position {}",
                    idx + 1
                ));
            }
        }
        return Ok(OverlayAction::SendKeys(keys));
    }
    Err(
        "unknown overlay action (expected 'home', 'peers', 'go:<pc>', 'toggle_remap', 'toggle_pointer_mode', 'next_display', 'prev_display', 'toggle_all_displays', 'display:<target>', 'toggle_overlay:<id>', or 'keys:<Key1>+...')"
            .to_string(),
    )
}

/// Primary key supported by the overlay hotkey parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    Space,
    Tab,
    Escape,
    Enter,
    Letter(u8),
    Digit(u8),
    Function(u8),
}

/// Parsed global hotkey chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: HotkeyKey,
}

impl Default for HotkeySpec {
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: HotkeyKey::Space,
        }
    }
}

/// Parses a hotkey chord string such as `"ctrl+alt+space"` or `"alt+f1"`.
pub fn parse_hotkey(spec: &str) -> Result<HotkeySpec, String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win = false;
    let mut key: Option<HotkeyKey> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            return Err(format!("empty token in hotkey '{spec}'"));
        }
        match tok.as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "win" | "super" | "meta" => win = true,
            _ => {
                let parsed = parse_primary_key(&tok)
                    .ok_or_else(|| format!("unknown key '{tok}' in hotkey '{spec}'"))?;
                if key.replace(parsed).is_some() {
                    return Err(format!("multiple primary keys in hotkey '{spec}'"));
                }
            }
        }
    }

    let key = key.ok_or_else(|| format!("missing primary key in hotkey '{spec}'"))?;
    let has_mod = ctrl || alt || shift || win;
    if !has_mod && !matches!(key, HotkeyKey::Function(_)) {
        return Err(format!(
            "hotkey '{spec}' must include a modifier (ctrl, alt, shift, win) or be F1-F12"
        ));
    }

    Ok(HotkeySpec {
        ctrl,
        alt,
        shift,
        win,
        key,
    })
}

fn parse_primary_key(tok: &str) -> Option<HotkeyKey> {
    match tok {
        "space" => Some(HotkeyKey::Space),
        "tab" => Some(HotkeyKey::Tab),
        "esc" | "escape" => Some(HotkeyKey::Escape),
        "enter" | "return" => Some(HotkeyKey::Enter),
        _ if tok.len() == 1 => {
            let b = tok.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some(HotkeyKey::Letter(b.to_ascii_uppercase()))
            } else if b.is_ascii_digit() {
                Some(HotkeyKey::Digit(b))
            } else {
                None
            }
        }
        _ if tok.starts_with('f') => {
            let num: u8 = tok[1..].parse().ok()?;
            if (1..=12).contains(&num) {
                Some(HotkeyKey::Function(num))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_valid_overlay_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_OVERLAY_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_radial_config(
    radial: &RadialOverlayConfig,
    file: &str,
    prefix: &str,
    errors: &mut Vec<ModuleValidationError>,
) {
    if !(MIN_RADIAL_CENTER_RADIUS..=MAX_RADIAL_CENTER_RADIUS).contains(&radial.center_radius) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.center_radius"),
            format!(
                "radial center_radius must be between {MIN_RADIAL_CENTER_RADIUS} and {MAX_RADIAL_CENTER_RADIUS} (got {})",
                radial.center_radius
            ),
        ));
    }
    if !(MIN_RADIAL_INNER_RADIUS..=MAX_RADIAL_INNER_RADIUS).contains(&radial.inner_radius) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.inner_radius"),
            format!(
                "radial inner_radius must be between {MIN_RADIAL_INNER_RADIUS} and {MAX_RADIAL_INNER_RADIUS} (got {})",
                radial.inner_radius
            ),
        ));
    }
    if !(MIN_RADIAL_OUTER_RADIUS..=MAX_RADIAL_OUTER_RADIUS).contains(&radial.outer_radius) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.outer_radius"),
            format!(
                "radial outer_radius must be between {MIN_RADIAL_OUTER_RADIUS} and {MAX_RADIAL_OUTER_RADIUS} (got {})",
                radial.outer_radius
            ),
        ));
    }
    if radial.sector_gap > MAX_RADIAL_SECTOR_GAP {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.sector_gap"),
            format!(
                "radial sector_gap must be at most {MAX_RADIAL_SECTOR_GAP} (got {})",
                radial.sector_gap
            ),
        ));
    }
    if radial.inner_radius < radial.center_radius {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.inner_radius"),
            format!(
                "radial inner_radius ({}) must be at least center_radius ({})",
                radial.inner_radius, radial.center_radius
            ),
        ));
    }
    let min_outer = radial
        .inner_radius
        .saturating_add(MIN_RADIAL_RING_THICKNESS);
    if radial.outer_radius < min_outer {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.outer_radius"),
            format!(
                "radial outer_radius ({}) must be at least inner_radius + {MIN_RADIAL_RING_THICKNESS} ({min_outer})",
                radial.outer_radius
            ),
        ));
    }
}

fn validate_pie_config(
    pie: &PieOverlayConfig,
    file: &str,
    prefix: &str,
    errors: &mut Vec<ModuleValidationError>,
) {
    if !(MIN_PIE_CENTER_RADIUS..=MAX_PIE_CENTER_RADIUS).contains(&pie.center_radius) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.center_radius"),
            format!(
                "pie center_radius must be between {MIN_PIE_CENTER_RADIUS} and {MAX_PIE_CENTER_RADIUS} (got {})",
                pie.center_radius
            ),
        ));
    }
    if !(MIN_PIE_ORBIT_RADIUS..=MAX_PIE_ORBIT_RADIUS).contains(&pie.orbit_radius) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.orbit_radius"),
            format!(
                "pie orbit_radius must be between {MIN_PIE_ORBIT_RADIUS} and {MAX_PIE_ORBIT_RADIUS} (got {})",
                pie.orbit_radius
            ),
        ));
    }
    if !(MIN_PIE_ITEM_WIDTH..=MAX_PIE_ITEM_WIDTH).contains(&pie.item_width) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.item_width"),
            format!(
                "pie item_width must be between {MIN_PIE_ITEM_WIDTH} and {MAX_PIE_ITEM_WIDTH} (got {})",
                pie.item_width
            ),
        ));
    }
    if pie.item_gap > MAX_PIE_ITEM_GAP {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.item_gap"),
            format!(
                "pie item_gap must be at most {MAX_PIE_ITEM_GAP} (got {})",
                pie.item_gap
            ),
        ));
    }
}

fn validate_grid_config(
    grid: &GridOverlayConfig,
    file: &str,
    prefix: &str,
    errors: &mut Vec<ModuleValidationError>,
) {
    if !(MIN_GRID_TILE_WIDTH..=MAX_GRID_TILE_WIDTH).contains(&grid.tile_width) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.tile_width"),
            format!(
                "grid tile_width must be between {MIN_GRID_TILE_WIDTH} and {MAX_GRID_TILE_WIDTH} (got {})",
                grid.tile_width
            ),
        ));
    }
    if !(MIN_GRID_TILE_HEIGHT..=MAX_GRID_TILE_HEIGHT).contains(&grid.tile_height) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            format!("{prefix}.tile_height"),
            format!(
                "grid tile_height must be between {MIN_GRID_TILE_HEIGHT} and {MAX_GRID_TILE_HEIGHT} (got {})",
                grid.tile_height
            ),
        ));
    }
}

fn validate_sections(
    sections: &[OverlaySectionConfig],
    file: &str,
    prefix: &str,
    errors: &mut Vec<ModuleValidationError>,
) {
    for (sec_idx, section) in sections.iter().enumerate() {
        for (item_idx, item) in section.items.iter().enumerate() {
            let parsed_action = parse_overlay_action(&item.action);
            let is_peers_slot = matches!(parsed_action, Ok(OverlayAction::OnlinePeers));
            if item.label.trim().is_empty() && !is_peers_slot {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("{prefix}[{sec_idx}].items[{item_idx}].label"),
                    "overlay item label must not be empty",
                ));
            }
            if let Some(icon) = &item.icon {
                let icon_trimmed = icon.trim();
                if !is_valid_icon_name(icon_trimmed) {
                    errors.push(ModuleValidationError::new(
                        file.to_string(),
                        format!("{prefix}[{sec_idx}].items[{item_idx}].icon"),
                        format!(
                            "unknown overlay icon '{icon_trimmed}' (expected 'none' or a built-in Tabler icon slug)"
                        ),
                    ));
                }
            }
            if let Err(err) = parsed_action {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("{prefix}[{sec_idx}].items[{item_idx}].action"),
                    err,
                ));
            }
        }
    }
}

/// Validates an already-deserialized [`OverlayConfig`], returning the list of
/// `(overlay_id, HotkeySpec)` for all enabled popup overlays on success (empty
/// when `parsed.enabled == false`), or all validation errors on failure.
pub fn validate_overlay_config(
    parsed: &OverlayConfig,
    file: &str,
) -> Result<Vec<(String, HotkeySpec)>, Vec<ModuleValidationError>> {
    let mut errors = Vec::new();
    let mut popup_hotkeys: Vec<(String, HotkeySpec)> = Vec::new();

    if !parsed.overlays.is_empty() {
        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut seen_hotkeys: HashSet<HotkeySpec> = HashSet::new();

        for (idx, entry) in parsed.overlays.iter().enumerate() {
            let base = format!("overlay.overlays[{idx}]");

            if !is_valid_overlay_id(&entry.id) {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("{base}.id"),
                    format!(
                        "overlay id must be 1..={MAX_OVERLAY_ID_LEN} ASCII alphanumeric, '-', or '_' characters"
                    ),
                ));
            } else if !seen_ids.insert(entry.id.as_str()) {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("{base}.id"),
                    format!("duplicate overlay id '{}'", entry.id),
                ));
            }

            if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&entry.columns) {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("{base}.columns"),
                    format!(
                        "columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS} (got {})",
                        entry.columns
                    ),
                ));
            }

            match entry.mode {
                OverlayMode::Popup => match parse_hotkey(&entry.hotkey) {
                    Ok(spec) => {
                        if entry.enabled {
                            if !seen_hotkeys.insert(spec) {
                                errors.push(ModuleValidationError::new(
                                    file.to_string(),
                                    format!("{base}.hotkey"),
                                    format!(
                                        "duplicate hotkey '{}' across enabled popup overlays",
                                        entry.hotkey
                                    ),
                                ));
                            } else if parsed.enabled {
                                popup_hotkeys.push((entry.id.clone(), spec));
                            }
                        }
                    }
                    Err(err) => {
                        errors.push(ModuleValidationError::new(
                            file.to_string(),
                            format!("{base}.hotkey"),
                            err,
                        ));
                    }
                },
                OverlayMode::Pinned => {
                    if matches!(entry.style, OverlayStyle::Radial | OverlayStyle::Pie) {
                        errors.push(ModuleValidationError::new(
                            file.to_string(),
                            format!("{base}.style"),
                            "pinned overlay style cannot be 'radial' or 'pie' (use 'grid' or 'sectioned_grid')",
                        ));
                    }
                    if entry.margin > MAX_PINNED_MARGIN {
                        errors.push(ModuleValidationError::new(
                            file.to_string(),
                            format!("{base}.margin"),
                            format!(
                                "pinned margin must be at most {MAX_PINNED_MARGIN} (got {})",
                                entry.margin
                            ),
                        ));
                    }
                }
            }

            validate_radial_config(&entry.radial, file, &format!("{base}.radial"), &mut errors);

            validate_pie_config(&entry.pie, file, &format!("{base}.pie"), &mut errors);

            validate_grid_config(&entry.grid, file, &format!("{base}.grid"), &mut errors);

            validate_sections(
                &entry.sections,
                file,
                &format!("{base}.sections"),
                &mut errors,
            );
        }
    } else {
        let hotkey_spec = match parse_hotkey(&parsed.hotkey) {
            Ok(spec) => Some(spec),
            Err(err) => {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    "overlay.hotkey",
                    err,
                ));
                None
            }
        };

        if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&parsed.columns) {
            errors.push(ModuleValidationError::new(
                file.to_string(),
                "overlay.columns",
                format!(
                    "columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS} (got {})",
                    parsed.columns
                ),
            ));
        }

        if matches!(
            parsed.pinned.style,
            OverlayStyle::Radial | OverlayStyle::Pie
        ) {
            errors.push(ModuleValidationError::new(
                file.to_string(),
                "overlay.pinned.style",
                "pinned overlay style cannot be 'radial' or 'pie' (use 'grid' or 'sectioned_grid')",
            ));
        }

        if parsed.pinned.margin > MAX_PINNED_MARGIN {
            errors.push(ModuleValidationError::new(
                file.to_string(),
                "overlay.pinned.margin",
                format!(
                    "pinned margin must be at most {MAX_PINNED_MARGIN} (got {})",
                    parsed.pinned.margin
                ),
            ));
        }

        if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&parsed.pinned.columns) {
            errors.push(ModuleValidationError::new(
                file.to_string(),
                "overlay.pinned.columns",
                format!(
                    "pinned columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS} (got {})",
                    parsed.pinned.columns
                ),
            ));
        }

        validate_radial_config(&parsed.radial, file, "overlay.radial", &mut errors);
        validate_pie_config(&parsed.pie, file, "overlay.pie", &mut errors);
        validate_grid_config(&parsed.grid, file, "overlay.grid", &mut errors);
        validate_sections(&parsed.sections, file, "overlay.sections", &mut errors);

        if parsed.enabled
            && let Some(spec) = hotkey_spec
        {
            popup_hotkeys.push((DEFAULT_POPUP_ID.to_string(), spec));
        }
    }

    if errors.is_empty() {
        Ok(popup_hotkeys)
    } else {
        Err(errors)
    }
}

/// Resolved `(overlay_id, HotkeySpec)` pairs for all enabled popup overlays.
pub type PopupHotkeyList = Vec<(String, HotkeySpec)>;

/// Parses and validates a [`ModuleConfigSection`] for `overlay`.
///
/// An absent section (`!sec.present`) resolves to [`OverlayConfig::default()`]
/// with zero validation errors.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<(OverlayConfig, PopupHotkeyList), Vec<ModuleValidationError>> {
    if !sec.present {
        let cfg = OverlayConfig::default();
        return Ok((
            cfg,
            vec![(DEFAULT_POPUP_ID.to_string(), HotkeySpec::default())],
        ));
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: OverlayConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => {
            return Ok((
                OverlayConfig::default(),
                vec![(DEFAULT_POPUP_ID.to_string(), HotkeySpec::default())],
            ));
        }
        Err(err) => {
            return Err(vec![ModuleValidationError::new(file, "", err.to_string())]);
        }
    };
    let hotkeys = validate_overlay_config(&parsed, &file)?;
    Ok((parsed, hotkeys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hotkey_accepts_modifiers_and_keys() {
        assert_eq!(
            parse_hotkey("ctrl+alt+space").unwrap(),
            HotkeySpec::default()
        );
        assert_eq!(
            parse_hotkey(" Shift + Super + K ").unwrap(),
            HotkeySpec {
                ctrl: false,
                alt: false,
                shift: true,
                win: true,
                key: HotkeyKey::Letter(b'K'),
            }
        );
        assert_eq!(
            parse_hotkey("F8").unwrap(),
            HotkeySpec {
                ctrl: false,
                alt: false,
                shift: false,
                win: false,
                key: HotkeyKey::Function(8),
            }
        );
    }

    #[test]
    fn parse_hotkey_rejects_invalid_specs() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("ctrl+alt").is_err());
        assert!(parse_hotkey("space").is_err());
        assert!(parse_hotkey("ctrl+a+b").is_err());
        assert!(parse_hotkey("ctrl+unknownkey").is_err());
    }

    #[test]
    fn parse_overlay_action_accepts_all_valid_forms() {
        assert_eq!(
            parse_overlay_action("home").unwrap(),
            OverlayAction::ReturnHome
        );
        assert_eq!(
            parse_overlay_action("go:windows").unwrap(),
            OverlayAction::GoToPeer("windows".to_string())
        );
        assert_eq!(
            parse_overlay_action("toggle_remap").unwrap(),
            OverlayAction::ToggleRemapPaused
        );
        assert_eq!(
            parse_overlay_action("keys:LeftCtrl+C").unwrap(),
            OverlayAction::SendKeys(vec!["LeftCtrl".to_string(), "C".to_string()])
        );
        assert_eq!(
            parse_overlay_action("keys:LeftCtrl+LeftShift+V").unwrap(),
            OverlayAction::SendKeys(vec![
                "LeftCtrl".to_string(),
                "LeftShift".to_string(),
                "V".to_string(),
            ])
        );
    }

    #[test]
    fn parse_overlay_action_rejects_invalid_forms() {
        assert!(parse_overlay_action("").is_err());
        assert!(parse_overlay_action("go:").is_err());
        assert!(parse_overlay_action("go:   ").is_err());
        assert!(parse_overlay_action("keys:").is_err());
        assert!(parse_overlay_action("keys:LeftCtrl+").is_err());
        assert!(parse_overlay_action("keys:NotARealKey").is_err());
        assert!(
            parse_overlay_action("keys:A+B+C+D+E+F+G+H+I").is_err(),
            "more than 8 keys should be rejected"
        );
        assert!(parse_overlay_action("unknown_action").is_err());
    }

    #[test]
    fn deserialize_minimal_and_full_overlay_config() {
        // Existing minimal config continues to deserialize with defaults.
        let minimal_json = r#"{"enabled": true, "hotkey": "ctrl+alt+space"}"#;
        let minimal: OverlayConfig = serde_json::from_str(minimal_json).unwrap();
        assert_eq!(minimal.style, OverlayStyle::Radial);
        assert_eq!(minimal.columns, 3);
        assert!(!minimal.pinned.enabled);
        assert_eq!(minimal.pinned.style, OverlayStyle::SectionedGrid);
        assert_eq!(minimal.pinned.anchor, PinnedAnchor::BottomRight);
        assert_eq!(minimal.pinned.margin, 16);
        assert_eq!(minimal.pinned.columns, 2);
        assert!(minimal.sections.is_empty());
        assert!(validate_overlay_config(&minimal, "config.ctmt").is_ok());

        // Full config with grid/sectioned_grid, pinned, and custom sections.
        let full_json = r#"{
            "enabled": true,
            "hotkey": "ctrl+alt+space",
            "style": "sectioned_grid",
            "columns": 4,
            "pinned": {
                "enabled": true,
                "style": "grid",
                "anchor": "top-right",
                "margin": 24,
                "columns": 2
            },
            "sections": [
                {
                    "title": "Shortcuts",
                    "items": [
                        {"label": "Copy", "subtitle": "Ctrl+C", "action": "keys:LeftCtrl+C"},
                        {"label": "Home", "action": "home"},
                        {"label": "Win", "action": "go:windows"},
                        {"label": "Pause", "action": "toggle_remap"}
                    ]
                }
            ]
        }"#;
        let full: OverlayConfig = serde_json::from_str(full_json).unwrap();
        assert_eq!(full.style, OverlayStyle::SectionedGrid);
        assert_eq!(full.columns, 4);
        assert!(full.pinned.enabled);
        assert_eq!(full.pinned.style, OverlayStyle::Grid);
        assert_eq!(full.pinned.anchor, PinnedAnchor::TopRight);
        assert_eq!(full.pinned.margin, 24);
        assert_eq!(full.pinned.columns, 2);
        assert_eq!(full.sections.len(), 1);
        assert_eq!(full.sections[0].items.len(), 4);
        assert!(validate_overlay_config(&full, "config.ctmt").is_ok());
    }

    #[test]
    fn reject_invalid_anchor_and_validation_constraints() {
        // Invalid anchor fails serde deserialization.
        let bad_anchor = r#"{"pinned": {"anchor": "center-middle"}}"#;
        assert!(serde_json::from_str::<OverlayConfig>(bad_anchor).is_err());

        // pinned.style == radial fails validation.
        let mut cfg = OverlayConfig::default();
        cfg.pinned.style = OverlayStyle::Radial;
        let errs = validate_overlay_config(&cfg, "config.ctmt").unwrap_err();
        assert!(errs.iter().any(|e| e.key_path == "overlay.pinned.style"));

        // Out-of-range columns and margin fail validation.
        let cfg2 = OverlayConfig {
            columns: 0,
            pinned: PinnedOverlayConfig {
                columns: 7,
                margin: 201,
                ..PinnedOverlayConfig::default()
            },
            ..OverlayConfig::default()
        };
        let errs2 = validate_overlay_config(&cfg2, "config.ctmt").unwrap_err();
        assert!(errs2.iter().any(|e| e.key_path == "overlay.columns"));
        assert!(errs2.iter().any(|e| e.key_path == "overlay.pinned.columns"));
        assert!(errs2.iter().any(|e| e.key_path == "overlay.pinned.margin"));

        // Invalid custom section item action fails validation.
        let mut cfg3 = OverlayConfig::default();
        cfg3.sections.push(OverlaySectionConfig {
            title: "Bad".to_string(),
            items: vec![OverlayItemConfig {
                label: "Broken".to_string(),
                subtitle: None,
                icon: None,
                action: "keys:NotAKey".to_string(),
            }],
        });
        let errs3 = validate_overlay_config(&cfg3, "config.ctmt").unwrap_err();
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.sections[0].items[0].action")
        );
    }

    #[test]
    fn parse_overlay_action_accepts_peers() {
        assert_eq!(
            parse_overlay_action("peers").unwrap(),
            OverlayAction::OnlinePeers
        );
        assert_eq!(
            parse_overlay_action("  peers  ").unwrap(),
            OverlayAction::OnlinePeers
        );
    }

    #[test]
    fn multi_overlay_config_parses_and_validates() {
        let json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "quick-switch",
                    "name": "Quick Switch",
                    "mode": "popup",
                    "style": "radial",
                    "hotkey": "ctrl+alt+space",
                    "sections": [
                        {
                            "title": "PCs",
                            "items": [
                                {"label": "Home", "action": "home"},
                                {"action": "peers"}
                            ]
                        }
                    ]
                },
                {
                    "id": "macro-pad",
                    "name": "Macros",
                    "mode": "popup",
                    "style": "grid",
                    "hotkey": "ctrl+alt+m",
                    "columns": 2,
                    "sections": [
                        {
                            "title": "Edit",
                            "items": [
                                {"label": "Copy", "subtitle": "Ctrl+C", "action": "keys:LeftCtrl+C"}
                            ]
                        }
                    ]
                },
                {
                    "id": "status-hud",
                    "name": "Status HUD",
                    "mode": "pinned",
                    "style": "sectioned_grid",
                    "anchor": "top-right",
                    "margin": 12,
                    "columns": 2,
                    "sections": [
                        {
                            "title": "Controls",
                            "items": [
                                {"label": "Remap", "action": "toggle_remap"}
                            ]
                        }
                    ]
                }
            ]
        }"#;
        let cfg: OverlayConfig = serde_json::from_str(json).unwrap();
        let hotkeys = validate_overlay_config(&cfg, "config.ctmt").unwrap();
        assert_eq!(hotkeys.len(), 2);
        assert_eq!(hotkeys[0].0, "quick-switch");
        assert_eq!(hotkeys[0].1, parse_hotkey("ctrl+alt+space").unwrap());
        assert_eq!(hotkeys[1].0, "macro-pad");
        assert_eq!(hotkeys[1].1, parse_hotkey("ctrl+alt+m").unwrap());

        let resolved = cfg.resolved_overlays();
        assert_eq!(resolved.len(), 3);
        // Multi-overlay entries keep their own sections verbatim without forced defaults.
        assert_eq!(resolved[1].sections.len(), 1);
        assert_eq!(resolved[1].sections[0].title, "Edit");
    }

    #[test]
    fn multi_overlay_validation_rejects_duplicate_ids_hotkeys_and_pinned_radial() {
        let json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "dup_id",
                    "mode": "popup",
                    "hotkey": "ctrl+alt+space"
                },
                {
                    "id": "dup_id",
                    "mode": "popup",
                    "hotkey": "ctrl+alt+space"
                },
                {
                    "id": "bad id!",
                    "mode": "pinned",
                    "style": "radial",
                    "margin": 250,
                    "columns": 9
                }
            ]
        }"#;
        let cfg: OverlayConfig = serde_json::from_str(json).unwrap();
        let errs = validate_overlay_config(&cfg, "config.ctmt").unwrap_err();
        assert!(errs.iter().any(|e| e.key_path == "overlay.overlays[1].id"));
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[1].hotkey")
        );
        assert!(errs.iter().any(|e| e.key_path == "overlay.overlays[2].id"));
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[2].style")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[2].margin")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[2].columns")
        );
    }

    #[test]
    fn legacy_resolved_overlays_synthesizes_default_popup_and_pinned() {
        let mut cfg = OverlayConfig::default();
        cfg.sections.push(OverlaySectionConfig {
            title: "Extra".to_string(),
            items: vec![OverlayItemConfig {
                label: "Copy".to_string(),
                subtitle: None,
                icon: None,
                action: "keys:LeftCtrl+C".to_string(),
            }],
        });

        let resolved = cfg.resolved_overlays();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, DEFAULT_POPUP_ID);
        assert_eq!(resolved[0].mode, OverlayMode::Popup);
        assert_eq!(resolved[0].sections.len(), 3);
        assert_eq!(resolved[0].sections[0].title, "PCs");
        assert_eq!(resolved[0].sections[1].title, "Controls");
        assert_eq!(resolved[0].sections[2].title, "Extra");

        cfg.pinned.enabled = true;
        let resolved_with_pinned = cfg.resolved_overlays();
        assert_eq!(resolved_with_pinned.len(), 2);
        assert_eq!(resolved_with_pinned[1].id, DEFAULT_PINNED_ID);
        assert_eq!(resolved_with_pinned[1].mode, OverlayMode::Pinned);

        cfg.enabled = false;
        assert!(cfg.resolved_overlays().is_empty());
        assert!(
            validate_overlay_config(&cfg, "config.ctmt")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn radial_overlay_config_defaults_and_custom_parsing() {
        let def = RadialOverlayConfig::default();
        assert_eq!(def.center_radius, DEFAULT_RADIAL_CENTER_RADIUS);
        assert_eq!(def.inner_radius, DEFAULT_RADIAL_INNER_RADIUS);
        assert_eq!(def.outer_radius, DEFAULT_RADIAL_OUTER_RADIUS);
        assert_eq!(def.sector_gap, DEFAULT_RADIAL_SECTOR_GAP);

        // Legacy flat config forwards custom radial geometry to default-popup.
        let legacy_json = r#"{
            "enabled": true,
            "hotkey": "ctrl+alt+space",
            "radial": {
                "center_radius": 32,
                "inner_radius": 40,
                "outer_radius": 150,
                "sector_gap": 8
            }
        }"#;
        let legacy: OverlayConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(validate_overlay_config(&legacy, "config.ctmt").is_ok());
        let resolved = legacy.resolved_overlays();
        assert_eq!(resolved[0].radial.center_radius, 32);
        assert_eq!(resolved[0].radial.inner_radius, 40);
        assert_eq!(resolved[0].radial.outer_radius, 150);
        assert_eq!(resolved[0].radial.sector_gap, 8);

        // Multi-overlay entry parses custom radial geometry and zero gap.
        let multi_json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "compact-wheel",
                    "mode": "popup",
                    "style": "radial",
                    "hotkey": "ctrl+alt+r",
                    "radial": {
                        "center_radius": 24,
                        "inner_radius": 28,
                        "outer_radius": 120,
                        "sector_gap": 0
                    }
                }
            ]
        }"#;
        let multi: OverlayConfig = serde_json::from_str(multi_json).unwrap();
        assert!(validate_overlay_config(&multi, "config.ctmt").is_ok());
        assert_eq!(multi.overlays[0].radial.center_radius, 24);
        assert_eq!(multi.overlays[0].radial.inner_radius, 28);
        assert_eq!(multi.overlays[0].radial.outer_radius, 120);
        assert_eq!(multi.overlays[0].radial.sector_gap, 0);
    }

    #[test]
    fn radial_overlay_config_rejects_invalid_combinations() {
        // inner < center
        let cfg1 = OverlayConfig {
            radial: RadialOverlayConfig {
                center_radius: 60,
                inner_radius: 50,
                outer_radius: 170,
                sector_gap: 4,
            },
            ..OverlayConfig::default()
        };
        let errs1 = validate_overlay_config(&cfg1, "config.ctmt").unwrap_err();
        assert!(
            errs1
                .iter()
                .any(|e| e.key_path == "overlay.radial.inner_radius")
        );

        // outer < inner + 32
        let cfg2 = OverlayConfig {
            radial: RadialOverlayConfig {
                center_radius: 40,
                inner_radius: 100,
                outer_radius: 131,
                sector_gap: 4,
            },
            ..OverlayConfig::default()
        };
        let errs2 = validate_overlay_config(&cfg2, "config.ctmt").unwrap_err();
        assert!(
            errs2
                .iter()
                .any(|e| e.key_path == "overlay.radial.outer_radius")
        );

        // Out-of-range bounds and gap in multi-overlay entry
        let bad_multi = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "bad-radial",
                    "mode": "popup",
                    "style": "radial",
                    "hotkey": "ctrl+alt+r",
                    "radial": {
                        "center_radius": 10,
                        "inner_radius": 180,
                        "outer_radius": 320,
                        "sector_gap": 25
                    }
                }
            ]
        }"#;
        let parsed: OverlayConfig = serde_json::from_str(bad_multi).unwrap();
        let errs3 = validate_overlay_config(&parsed, "config.ctmt").unwrap_err();
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.overlays[0].radial.center_radius")
        );
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.overlays[0].radial.inner_radius")
        );
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.overlays[0].radial.outer_radius")
        );
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.overlays[0].radial.sector_gap")
        );
    }

    #[test]
    fn pie_overlay_config_defaults_and_custom_parsing() {
        let def = PieOverlayConfig::default();
        assert_eq!(def.center_radius, DEFAULT_PIE_CENTER_RADIUS);
        assert_eq!(def.orbit_radius, DEFAULT_PIE_ORBIT_RADIUS);
        assert_eq!(def.item_width, DEFAULT_PIE_ITEM_WIDTH);
        assert_eq!(def.item_gap, DEFAULT_PIE_ITEM_GAP);

        // Legacy flat config forwards custom pie geometry to default-popup.
        let legacy_json = r#"{
            "enabled": true,
            "hotkey": "ctrl+alt+space",
            "style": "pie",
            "pie": {
                "center_radius": 20,
                "orbit_radius": 72,
                "item_width": 140,
                "item_gap": 12
            }
        }"#;
        let legacy: OverlayConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.style, OverlayStyle::Pie);
        assert!(validate_overlay_config(&legacy, "config.ctmt").is_ok());
        let resolved = legacy.resolved_overlays();
        assert_eq!(resolved[0].style, OverlayStyle::Pie);
        assert_eq!(resolved[0].pie.center_radius, 20);
        assert_eq!(resolved[0].pie.orbit_radius, 72);
        assert_eq!(resolved[0].pie.item_width, 140);
        assert_eq!(resolved[0].pie.item_gap, 12);

        // Multi-overlay entry parses custom pie geometry and zero gap.
        let multi_json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "quick-pie",
                    "mode": "popup",
                    "style": "pie",
                    "hotkey": "ctrl+alt+p",
                    "pie": {
                        "center_radius": 32,
                        "orbit_radius": 96,
                        "item_width": 150,
                        "item_gap": 0
                    }
                }
            ]
        }"#;
        let multi: OverlayConfig = serde_json::from_str(multi_json).unwrap();
        assert!(validate_overlay_config(&multi, "config.ctmt").is_ok());
        assert_eq!(multi.overlays[0].style, OverlayStyle::Pie);
        assert_eq!(multi.overlays[0].pie.center_radius, 32);
        assert_eq!(multi.overlays[0].pie.orbit_radius, 96);
        assert_eq!(multi.overlays[0].pie.item_width, 150);
        assert_eq!(multi.overlays[0].pie.item_gap, 0);
    }

    #[test]
    fn pie_overlay_config_rejects_out_of_range_and_pinned_pie() {
        // Legacy pinned.style == pie fails validation.
        let mut legacy = OverlayConfig::default();
        legacy.pinned.style = OverlayStyle::Pie;
        let errs_legacy = validate_overlay_config(&legacy, "config.ctmt").unwrap_err();
        assert!(
            errs_legacy
                .iter()
                .any(|e| e.key_path == "overlay.pinned.style")
        );

        // Multi-overlay pinned with style == pie and out-of-range pie bounds.
        let bad_multi = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "bad-pinned-pie",
                    "mode": "pinned",
                    "style": "pie",
                    "pie": {
                        "center_radius": 10,
                        "orbit_radius": 200,
                        "item_width": 60,
                        "item_gap": 25
                    }
                }
            ]
        }"#;
        let parsed: OverlayConfig = serde_json::from_str(bad_multi).unwrap();
        let errs = validate_overlay_config(&parsed, "config.ctmt").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].style")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].pie.center_radius")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].pie.orbit_radius")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].pie.item_width")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].pie.item_gap")
        );
    }

    #[test]
    fn parse_overlay_action_toggle_overlay_valid_and_invalid() {
        assert_eq!(
            parse_overlay_action("toggle_overlay:status-hud").unwrap(),
            OverlayAction::ToggleOverlay("status-hud".to_string())
        );
        assert_eq!(
            parse_overlay_action("  toggle_overlay:hud_1  ").unwrap(),
            OverlayAction::ToggleOverlay("hud_1".to_string())
        );
        assert!(parse_overlay_action("toggle_overlay:").is_err());
        assert!(parse_overlay_action("toggle_overlay:   ").is_err());
        assert!(parse_overlay_action("toggle_overlay:bad id!").is_err());
    }

    #[test]
    fn item_icon_validation_and_resolution() {
        assert!(is_valid_icon_name(ICON_NONE));
        assert!(is_valid_icon_name("copy"));
        assert!(is_valid_icon_name("device-desktop"));
        assert!(is_valid_icon_name("layout-grid"));
        assert!(!is_valid_icon_name(""));
        assert!(!is_valid_icon_name("not-a-real-icon"));

        assert_eq!(
            resolve_item_icon(None, &OverlayAction::ReturnHome).as_deref(),
            Some("home")
        );
        assert_eq!(
            resolve_item_icon(Some("none"), &OverlayAction::ReturnHome),
            None
        );
        assert_eq!(
            resolve_item_icon(
                Some("copy"),
                &OverlayAction::SendKeys(vec!["C".to_string()])
            )
            .as_deref(),
            Some("copy")
        );
        assert_eq!(
            resolve_item_icon(None, &OverlayAction::ToggleOverlay("hud".to_string())).as_deref(),
            Some("layout-grid")
        );

        let valid_json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "macros",
                    "mode": "pinned",
                    "style": "grid",
                    "sections": [
                        {
                            "title": "Edit",
                            "items": [
                                {"label": "Copy", "icon": "copy", "action": "keys:LeftCtrl+C"},
                                {"label": "Plain", "icon": "none", "action": "home"},
                                {"label": "HUD", "action": "toggle_overlay:macros"}
                            ]
                        }
                    ]
                }
            ]
        }"#;
        let valid: OverlayConfig = serde_json::from_str(valid_json).unwrap();
        assert!(validate_overlay_config(&valid, "config.ctmt").is_ok());

        let invalid_json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "macros",
                    "mode": "pinned",
                    "style": "grid",
                    "sections": [
                        {
                            "title": "Edit",
                            "items": [
                                {"label": "BadIcon", "icon": "nonexistent-slug", "action": "home"}
                            ]
                        }
                    ]
                }
            ]
        }"#;
        let invalid: OverlayConfig = serde_json::from_str(invalid_json).unwrap();
        let errs = validate_overlay_config(&invalid, "config.ctmt").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].sections[0].items[0].icon")
        );
    }

    #[test]
    fn grid_overlay_config_defaults_parsing_and_validation() {
        let def = GridOverlayConfig::default();
        assert_eq!(def.resize_mode, GridResizeMode::Reflow);
        assert_eq!(def.tile_display, TileDisplayMode::Auto);
        assert_eq!(def.tile_width, DEFAULT_GRID_TILE_WIDTH);
        assert_eq!(def.tile_height, DEFAULT_GRID_TILE_HEIGHT);
        assert!(!def.locked);

        let json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "dock",
                    "mode": "pinned",
                    "style": "grid",
                    "grid": {
                        "resize_mode": "scale",
                        "tile_display": "icon_only",
                        "tile_width": 52,
                        "tile_height": 44,
                        "locked": true
                    }
                }
            ]
        }"#;
        let parsed: OverlayConfig = serde_json::from_str(json).unwrap();
        assert!(validate_overlay_config(&parsed, "config.ctmt").is_ok());
        assert_eq!(parsed.overlays[0].grid.resize_mode, GridResizeMode::Scale);
        assert_eq!(
            parsed.overlays[0].grid.tile_display,
            TileDisplayMode::IconOnly
        );
        assert_eq!(parsed.overlays[0].grid.tile_width, 52);
        assert_eq!(parsed.overlays[0].grid.tile_height, 44);
        assert!(parsed.overlays[0].grid.locked);

        let bad_json = r#"{
            "enabled": true,
            "overlays": [
                {
                    "id": "bad-grid",
                    "mode": "pinned",
                    "style": "grid",
                    "grid": {
                        "tile_width": 20,
                        "tile_height": 200
                    }
                }
            ]
        }"#;
        let bad: OverlayConfig = serde_json::from_str(bad_json).unwrap();
        let errs = validate_overlay_config(&bad, "config.ctmt").unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].grid.tile_width")
        );
        assert!(
            errs.iter()
                .any(|e| e.key_path == "overlay.overlays[0].grid.tile_height")
        );
    }
}
