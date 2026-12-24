//! Pure GUI state model, commands, and IPC event-to-notification mapping.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use omniput_proto::ipc_wire::ipc::{
    ConfigLoadState, ConfigValueSource, FocusChangeReason, FocusKind, FocusReturnReason,
    FocusState, GetRemapRulesResponse, IpcEvent, LayoutAdjacency, LayoutAxis, LayoutRelation,
    ListPeersResponse, ModuleNoticeSeverity, RemapRule, ScreenOutputInfo, SetRemapPausedResponse,
    SetRemapRulesResponse, StatusResponse, ipc_event,
};

use crate::layout::{LayoutEdge, NodeInput, OutputRect};

const MAX_NOTICES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FocusTarget {
    #[default]
    Local,
    Remote {
        peer_name: String,
        peer_fingerprint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSummary {
    pub name: String,
    pub fingerprint: String,
    pub connected: bool,
    pub trusted: bool,
    pub rtt_ms: Option<u32>,
    pub modules: Vec<String>,
    pub outputs: Vec<OutputRect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeerSummary {
    pub name: String,
    pub fingerprint: String,
    pub addr: String,
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModuleSummary {
    pub name: String,
    pub protocol_version: u32,
    pub error_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLayerSummary {
    pub file_path: String,
    pub file_exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveConfigSummary {
    pub key: String,
    pub value: String,
    pub source_label: String,
    pub source_detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleConfigErrorSummary {
    pub module_name: String,
    pub file_path: String,
    pub key_path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigSummary {
    pub file_path: String,
    pub file_exists: bool,
    pub is_error: bool,
    pub error_text: String,
    pub restart_required: Vec<String>,
    pub base_layers: Vec<ConfigLayerSummary>,
    pub effective_values: Vec<EffectiveConfigSummary>,
    pub module_errors: Vec<ModuleConfigErrorSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedHudSummary {
    pub id: String,
    pub label: String,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RefBoardSummary {
    pub pin_count: usize,
    pub all_hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefBoardAction {
    PinClipboard,
    PickFiles,
    PickFolder,
    ToggleAll,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropAction {
    OpenZone,
    PickAndSend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayConfigSummary {
    pub registered: bool,
    pub enabled: bool,
    pub hotkey: String,
    pub style: String,
    pub pinned_enabled: bool,
    pub pinned_style: String,
    pub pinned_anchor: String,
    pub raw_cotomet: String,
    pub error_text: String,
}

impl Default for OverlayConfigSummary {
    fn default() -> Self {
        Self {
            registered: false,
            enabled: default_overlay_enabled(),
            hotkey: default_overlay_hotkey(),
            style: default_overlay_style(),
            pinned_enabled: false,
            pinned_style: default_overlay_pinned_style(),
            pinned_anchor: default_overlay_pinned_anchor(),
            raw_cotomet: String::new(),
            error_text: String::new(),
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayConfigUpdate {
    pub enabled: bool,
    pub hotkey: String,
    pub style: String,
    pub pinned_enabled: bool,
    pub pinned_style: String,
    pub pinned_anchor: String,
}

#[derive(serde::Deserialize)]
struct OverlayPinnedRaw {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_overlay_pinned_style")]
    style: String,
    #[serde(default = "default_overlay_pinned_anchor")]
    anchor: String,
}

impl Default for OverlayPinnedRaw {
    fn default() -> Self {
        Self {
            enabled: false,
            style: default_overlay_pinned_style(),
            anchor: default_overlay_pinned_anchor(),
        }
    }
}

#[derive(serde::Deserialize)]
struct OverlaySectionRaw {
    #[serde(default = "default_overlay_enabled")]
    enabled: bool,
    #[serde(default = "default_overlay_hotkey")]
    hotkey: String,
    #[serde(default = "default_overlay_style")]
    style: String,
    #[serde(default)]
    pinned: OverlayPinnedRaw,
}

const fn default_overlay_enabled() -> bool {
    true
}

fn default_overlay_hotkey() -> String {
    "ctrl+alt+space".to_string()
}

fn default_overlay_style() -> String {
    "radial".to_string()
}

fn default_overlay_pinned_style() -> String {
    "sectioned_grid".to_string()
}

fn default_overlay_pinned_anchor() -> String {
    "bottom-right".to_string()
}

impl OverlayConfigSummary {
    /// Parses a merged `overlay: (...)` cotomet snippet from the daemon and
    /// populates the UI fields while keeping the raw cotomet text for
    /// lossless updates.
    pub fn apply_merged_ctmt(&mut self, merged_ctmt: &str) {
        self.raw_cotomet = merged_ctmt.to_string();
        let Ok(value) = omniput_config::parse_module_section_value("overlay", merged_ctmt) else {
            return;
        };
        let Ok(ov) = cotomet::from_value::<OverlaySectionRaw>(value) else {
            return;
        };
        self.enabled = ov.enabled;
        self.hotkey = ov.hotkey;
        self.style = ov.style;
        self.pinned_enabled = ov.pinned.enabled;
        self.pinned_style = ov.pinned.style;
        self.pinned_anchor = ov.pinned.anchor;
    }
}

/// Builds the `raw_cotomet` value (`(...)` body of `overlay: (...)`) for
/// `SetModuleConfig`, preserving any existing untouched fields (such as
/// `columns`, `pinned.margin`, `pinned.columns`, and custom `sections`) from
/// `existing_raw_cotomet`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn render_overlay_config_update(
    existing_raw_cotomet: &str,
    update: &OverlayConfigUpdate,
) -> String {
    #[derive(serde::Serialize)]
    struct OverlayPinnedPatch<'a> {
        enabled: bool,
        style: &'a str,
        anchor: &'a str,
    }

    #[derive(serde::Serialize)]
    struct OverlaySectionPatch<'a> {
        enabled: bool,
        hotkey: &'a str,
        style: &'a str,
        pinned: OverlayPinnedPatch<'a>,
    }

    let trimmed_existing = existing_raw_cotomet.trim();
    let existing_val = if trimmed_existing.is_empty() {
        None
    } else {
        omniput_config::parse_module_section_value("overlay", trimmed_existing)
            .ok()
            .or_else(|| {
                let wrapped = format!("overlay: {trimmed_existing}\n");
                omniput_config::parse_module_section_value("overlay", &wrapped).ok()
            })
    };

    let patch = OverlaySectionPatch {
        enabled: update.enabled,
        hotkey: update.hotkey.trim(),
        style: update.style.trim(),
        pinned: OverlayPinnedPatch {
            enabled: update.pinned_enabled,
            style: update.pinned_style.trim(),
            anchor: update.pinned_anchor.trim(),
        },
    };
    let patch_val = cotomet::to_value(&patch)
        .expect("serializing OverlaySectionPatch into cotomet::Value is infallible");

    let merged = match existing_val {
        Some(existing) => omniput_config::merge_cotomet_values(existing, patch_val),
        None => patch_val,
    };

    let rendered = omniput_config::render_module_section_value("overlay", &merged);
    rendered
        .trim()
        .strip_prefix("overlay:")
        .map(str::trim)
        .unwrap_or_else(|| rendered.trim())
        .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfigSummary {
    pub registered: bool,
    pub enabled: bool,
    pub listen: bool,
    pub send: bool,
    pub error_text: String,
}

impl Default for AudioConfigSummary {
    fn default() -> Self {
        Self {
            registered: false,
            enabled: true,
            listen: true,
            send: false,
            error_text: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
struct TabletDeviceRaw {
    #[serde(rename = "match")]
    match_pattern: String,
    pointer_mode: String,
}

impl Default for TabletDeviceRaw {
    fn default() -> Self {
        Self {
            match_pattern: "*".to_string(),
            pointer_mode: "tablet".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
struct TabletSectionRaw {
    enabled: bool,
    devices: Vec<TabletDeviceRaw>,
}

impl Default for TabletSectionRaw {
    fn default() -> Self {
        Self {
            enabled: true,
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabletConfigSummary {
    pub registered: bool,
    pub enabled: bool,
    pub pointer_mode: String,
    pub device_count: usize,
    pub raw_cotomet: String,
    pub error_text: String,
}

impl Default for TabletConfigSummary {
    fn default() -> Self {
        Self {
            registered: false,
            enabled: true,
            pointer_mode: "tablet".to_string(),
            device_count: 0,
            raw_cotomet: String::new(),
            error_text: String::new(),
        }
    }
}

impl TabletConfigSummary {
    /// Renders the `(...)` body of `tablet: (...)` for `SetModuleConfig`,
    /// updating `enabled` and `pointer_mode` while preserving existing
    /// button/ring rules when present.
    pub fn render_body(&self, enabled: bool, pointer_mode: &str) -> String {
        let mode = match pointer_mode.trim() {
            "mouse" => "mouse",
            _ => "tablet",
        };
        if self.raw_cotomet.trim().is_empty() || self.device_count == 0 {
            return format!(
                "enabled: {enabled}, devices: ((match: \"Wacom*\", pointer_mode: {mode}))"
            );
        }
        // Preserve existing device button/ring definitions by updating top-level
        // `enabled` and per-device `pointer_mode` fields inside `raw_cotomet`.
        let inner = self
            .raw_cotomet
            .trim()
            .strip_prefix("tablet:")
            .map(str::trim)
            .unwrap_or(self.raw_cotomet.trim());
        let inner = inner
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(inner)
            .trim();
        let mut updated = if inner.contains("enabled:") {
            inner
                .replace("enabled: true", &format!("enabled: {enabled}"))
                .replace("enabled: false", &format!("enabled: {enabled}"))
        } else {
            format!("enabled: {enabled}, {inner}")
        };
        if updated.contains("pointer_mode:") {
            updated = updated
                .replace("pointer_mode: tablet", &format!("pointer_mode: {mode}"))
                .replace("pointer_mode: mouse", &format!("pointer_mode: {mode}"));
        } else if let Some(pos) = updated.find("match:") {
            let line_end = updated[pos..]
                .find([',', '\n'])
                .map_or(updated.len(), |i| pos + i + 1);
            updated.insert_str(line_end, &format!(" pointer_mode: {mode},"));
        }
        updated
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropConfigSummary {
    pub registered: bool,
    pub enabled: bool,
    pub auto_send_single_peer: bool,
    pub edge_trigger: String,
    pub save_dir: String,
    pub max_bytes: Option<u64>,
    pub error_text: String,
}

impl Default for DropConfigSummary {
    fn default() -> Self {
        Self {
            registered: false,
            enabled: true,
            auto_send_single_peer: true,
            edge_trigger: "top".to_string(),
            save_dir: String::new(),
            max_bytes: None,
            error_text: String::new(),
        }
    }
}

impl DropConfigSummary {
    /// Renders the `(...)` body of `drop: (...)` for `SetModuleConfig`, keeping
    /// fields the GUI does not edit (`save_dir`, `max_bytes`).
    pub fn render_body(
        &self,
        enabled: bool,
        auto_send_single_peer: bool,
        edge_trigger: &str,
    ) -> String {
        let edge = match edge_trigger.trim() {
            "off" | "top" | "bottom" | "left" | "right" => edge_trigger.trim(),
            _ => "top",
        };
        let mut parts = vec![
            format!("enabled: {enabled}"),
            format!("auto_send_single_peer: {auto_send_single_peer}"),
            format!("edge_trigger: \"{edge}\""),
        ];
        if !self.save_dir.trim().is_empty() {
            let escaped = self.save_dir.replace('\\', "\\\\").replace('"', "\\\"");
            parts.push(format!("save_dir: \"{escaped}\""));
        }
        if let Some(max) = self.max_bytes {
            parts.push(format!("max_bytes: {max}"));
        }
        format!("({})", parts.join(", "))
    }
}

fn default_drop_edge() -> String {
    "top".to_string()
}

#[derive(serde::Deserialize)]
struct DropSectionRaw {
    #[serde(default = "default_overlay_enabled")]
    enabled: bool,
    #[serde(default = "default_overlay_enabled")]
    auto_send_single_peer: bool,
    #[serde(default = "default_drop_edge")]
    edge_trigger: String,
    #[serde(default)]
    save_dir: Option<String>,
    #[serde(default)]
    max_bytes: Option<u64>,
}

#[derive(serde::Deserialize)]
struct AudioSectionRaw {
    #[serde(default = "default_overlay_enabled")]
    enabled: bool,
    #[serde(default = "default_overlay_enabled")]
    listen: bool,
    #[serde(default)]
    send: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPairing {
    pub pairing_id: u64,
    pub peer_name: String,
    pub peer_fingerprint: String,
    pub addr: String,
    pub code: String,
    pub replaces: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuiNotification {
    pub title: String,
    pub body: String,
    pub urgent: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RemapState {
    pub rules_path: String,
    pub paused: bool,
    pub rules: Vec<RemapRule>,
    pub status_text: String,
    pub error_text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GuiCommand {
    ReturnHome,
    GoPeer(String),
    AcceptPairing,
    StartPairing(String),
    RespondPairing {
        pairing_id: u64,
        accept: bool,
    },
    RemovePeer(String),
    SetLayout {
        subject: String,
        relation: LayoutRelation,
        anchor: String,
    },
    SetModuleConfig {
        module_name: String,
        raw_cotomet: String,
    },
    SetRemapRules(Vec<RemapRule>),
    SetRemapPaused(bool),
    Refresh,
    StartDaemon,
    StopDaemon,
    ShowWindow,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    OpenOverlaySettings(String),
    TogglePinnedHud(String),
    SetAllPinnedHudsVisible(bool),
    RefBoard(RefBoardAction),
    Drop(DropAction),
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDisconnect {
    pub peer_name: String,
    pub disconnected_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GuiState {
    pub connected: bool,
    pub network_capable: bool,
    pub local_name: String,
    pub local_fingerprint: String,
    pub listen_addr: String,
    pub local_outputs: Vec<OutputRect>,
    pub focus: FocusTarget,
    pub pairing_window_open: bool,
    pub pairing_window_remaining_secs: u32,
    pub peers: Vec<PeerSummary>,
    pub adjacencies: Vec<LayoutEdge>,
    pub discovered_peers: Vec<DiscoveredPeerSummary>,
    pub local_modules: Vec<LocalModuleSummary>,
    pub unclaimed_modules: Vec<String>,
    pub config: ConfigSummary,
    pub overlay_config: OverlayConfigSummary,
    pub pinned_huds: Vec<PinnedHudSummary>,
    pub ref_board: RefBoardSummary,
    pub audio_config: AudioConfigSummary,
    pub drop_config: DropConfigSummary,
    pub tablet_config: TabletConfigSummary,
    pub ref_registered: bool,
    pub remap: RemapState,
    pub pending_pairing: Option<PendingPairing>,
    pub pending_disconnects: HashMap<String, PendingDisconnect>,
    pub notices: Vec<String>,
    pub last_notice: Option<String>,
}

impl GuiState {
    pub fn mark_disconnected(&mut self) {
        self.connected = false;
        self.network_capable = false;
        self.local_outputs.clear();
        self.focus = FocusTarget::Local;
        self.pairing_window_open = false;
        self.pairing_window_remaining_secs = 0;
        self.peers.clear();
        self.adjacencies.clear();
        self.discovered_peers.clear();
        self.local_modules.clear();
        self.unclaimed_modules.clear();
        self.config = ConfigSummary::default();
        self.overlay_config = OverlayConfigSummary::default();
        self.pinned_huds.clear();
        self.audio_config = AudioConfigSummary::default();
        self.drop_config = DropConfigSummary::default();
        self.tablet_config = TabletConfigSummary::default();
        self.ref_registered = false;
        self.remap = RemapState::default();
        self.pending_pairing = None;
        self.pending_disconnects.clear();
    }

    /// Recomputes `pinned_huds` from the latest `overlay_config` and local
    /// `overlay-state.ctmt`. Returns `true` if the list or any visibility flag changed.
    pub fn refresh_pinned_huds_from_state(&mut self) -> bool {
        let next = if self.overlay_config.registered {
            let hidden = crate::hud_control::load_default_hidden_pinned_ids();
            crate::hud_control::collect_pinned_huds(&self.overlay_config.raw_cotomet, &hidden)
        } else {
            Vec::new()
        };
        if self.pinned_huds != next {
            self.pinned_huds = next;
            true
        } else {
            false
        }
    }

    /// Optimistically flips a single pinned HUD's `visible` flag right after
    /// dispatching a toggle command so the tray checkmark updates immediately.
    pub fn optimistic_toggle_pinned_hud(&mut self, id: &str) -> bool {
        if let Some(hud) = self.pinned_huds.iter_mut().find(|h| h.id == id) {
            hud.visible = !hud.visible;
            true
        } else {
            false
        }
    }

    /// Optimistically sets every pinned HUD's `visible` flag right after
    /// dispatching a bulk show/hide command.
    pub fn optimistic_set_all_pinned_huds_visible(&mut self, visible: bool) -> bool {
        let mut changed = false;
        for hud in &mut self.pinned_huds {
            if hud.visible != visible {
                hud.visible = visible;
                changed = true;
            }
        }
        changed
    }

    /// Re-reads `ref-state.ctmt` into `self.ref_board`. Returns `true` if changed.
    pub fn refresh_ref_board_from_state(&mut self) -> bool {
        let next = crate::ref_control::load_default_ref_board_summary();
        if self.ref_board != next {
            self.ref_board = next;
            true
        } else {
            false
        }
    }

    pub fn push_notice(&mut self, msg: String) {
        self.last_notice = Some(msg.clone());
        if self.notices.first().is_some_and(|first| first == &msg) {
            return;
        }
        self.notices.insert(0, msg);
        self.notices.truncate(MAX_NOTICES);
    }

    pub fn apply_status(&mut self, status: StatusResponse) {
        self.connected = true;
        self.network_capable = status.network_capable;
        self.local_name = status.local_name;
        self.local_fingerprint = status.local_fingerprint;
        self.listen_addr = status.listen_addr;
        self.local_outputs = status
            .local_pointer_settings
            .map(|ps| outputs_from_proto(ps.outputs))
            .unwrap_or_default();
        self.pairing_window_open = status.pairing_window_open;
        self.pairing_window_remaining_secs = status.pairing_window_remaining_secs;
        self.remap.paused = status.remap_paused;
        self.focus = focus_from_proto(status.focus);
        self.peers = status
            .peers
            .into_iter()
            .map(|p| PeerSummary {
                name: p.name,
                fingerprint: p.fingerprint,
                connected: p.connected,
                trusted: p.trusted,
                rtt_ms: p.has_rtt.then_some(p.rtt_ms),
                modules: p.modules.into_iter().map(|m| m.name).collect(),
                outputs: p
                    .pointer_settings
                    .map(|ps| outputs_from_proto(ps.outputs))
                    .unwrap_or_default(),
            })
            .collect();
        for peer in &self.peers {
            if peer.connected {
                self.pending_disconnects.remove(&peer.fingerprint);
            }
        }
        self.adjacencies = edges_from_proto(status.adjacencies);
        let mut module_errors = Vec::new();
        let mut overlay_summary = OverlayConfigSummary::default();
        let mut audio_summary = AudioConfigSummary::default();
        let mut drop_summary = DropConfigSummary::default();
        let mut tablet_summary = TabletConfigSummary::default();
        let mut ref_registered = false;
        self.local_modules = status
            .local_modules
            .into_iter()
            .map(|m| {
                if m.name == "overlay" {
                    overlay_summary.registered = true;
                    if let Some(sec) = &m.config
                        && sec.present
                    {
                        overlay_summary.apply_merged_ctmt(&sec.merged_ctmt);
                    }
                    if !m.config_errors.is_empty() {
                        overlay_summary.error_text = m
                            .config_errors
                            .iter()
                            .map(|e| e.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ");
                    }
                } else if m.name == "audio" {
                    audio_summary.registered = true;
                    if let Some(sec) = &m.config
                        && sec.present
                        && let Ok(mut map) = cotomet::from_str::<
                            std::collections::BTreeMap<String, AudioSectionRaw>,
                        >(&sec.merged_ctmt)
                        && let Some(au) = map.remove("audio")
                    {
                        audio_summary.enabled = au.enabled;
                        audio_summary.listen = au.listen;
                        audio_summary.send = au.send;
                    }
                    if !m.config_errors.is_empty() {
                        audio_summary.error_text = m
                            .config_errors
                            .iter()
                            .map(|e| e.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ");
                    }
                } else if m.name == "ref" {
                    ref_registered = true;
                } else if m.name == "drop" {
                    drop_summary.registered = true;
                    if let Some(sec) = &m.config
                        && sec.present
                        && let Ok(mut map) = cotomet::from_str::<
                            std::collections::BTreeMap<String, DropSectionRaw>,
                        >(&sec.merged_ctmt)
                        && let Some(dr) = map.remove("drop")
                    {
                        drop_summary.enabled = dr.enabled;
                        drop_summary.auto_send_single_peer = dr.auto_send_single_peer;
                        drop_summary.edge_trigger = dr.edge_trigger;
                        drop_summary.save_dir = dr.save_dir.unwrap_or_default();
                        drop_summary.max_bytes = dr.max_bytes;
                    }
                    if !m.config_errors.is_empty() {
                        drop_summary.error_text = m
                            .config_errors
                            .iter()
                            .map(|e| e.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ");
                    }
                } else if m.name == "tablet" {
                    tablet_summary.registered = true;
                    if let Some(sec) = &m.config
                        && sec.present
                    {
                        tablet_summary.raw_cotomet = sec.merged_ctmt.clone();
                        if let Ok(mut map) = cotomet::from_str::<
                            std::collections::BTreeMap<String, TabletSectionRaw>,
                        >(&sec.merged_ctmt)
                            && let Some(tb) = map.remove("tablet")
                        {
                            tablet_summary.enabled = tb.enabled;
                            tablet_summary.device_count = tb.devices.len();
                            if let Some(first) = tb.devices.first() {
                                tablet_summary.pointer_mode = match first.pointer_mode.trim() {
                                    "mouse" => "mouse".to_string(),
                                    _ => "tablet".to_string(),
                                };
                            }
                        }
                    }
                    if !m.config_errors.is_empty() {
                        tablet_summary.error_text = m
                            .config_errors
                            .iter()
                            .map(|e| e.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ");
                    }
                }
                for err in &m.config_errors {
                    module_errors.push(ModuleConfigErrorSummary {
                        module_name: m.name.clone(),
                        file_path: err.file_path.clone(),
                        key_path: err.key_path.clone(),
                        message: err.message.clone(),
                    });
                }
                LocalModuleSummary {
                    name: m.name,
                    protocol_version: m.protocol_version,
                    error_count: m.config_errors.len(),
                }
            })
            .collect();
        self.overlay_config = overlay_summary;
        self.refresh_pinned_huds_from_state();
        self.refresh_ref_board_from_state();
        self.audio_config = audio_summary;
        self.drop_config = drop_summary;
        self.tablet_config = tablet_summary;
        self.ref_registered = ref_registered;
        if let Some(cfg) = status.config {
            self.unclaimed_modules = cfg.unclaimed_modules;
            let is_error = ConfigLoadState::try_from(cfg.state) == Ok(ConfigLoadState::Error);
            let error_text = cfg
                .error
                .map(|e| {
                    if e.has_location {
                        format!("{}:{}:{}: {}", e.file_path, e.line, e.column, e.message)
                    } else if e.file_path.is_empty() {
                        e.message
                    } else {
                        format!("{}: {}", e.file_path, e.message)
                    }
                })
                .unwrap_or_default();
            self.config = ConfigSummary {
                file_path: cfg.file_path,
                file_exists: cfg.file_exists,
                is_error,
                error_text,
                restart_required: cfg.restart_required,
                base_layers: cfg
                    .base_layers
                    .into_iter()
                    .map(|l| ConfigLayerSummary {
                        file_path: l.file_path,
                        file_exists: l.file_exists,
                    })
                    .collect(),
                effective_values: cfg
                    .effective_values
                    .into_iter()
                    .map(|ev| {
                        let source_label = config_source_label(ev.source).to_string();
                        let source_detail = if !ev.source_file.is_empty() {
                            ev.source_file
                        } else {
                            ev.source_files.join(", ")
                        };
                        EffectiveConfigSummary {
                            key: ev.key,
                            value: ev.value,
                            source_label,
                            source_detail,
                        }
                    })
                    .collect(),
                module_errors,
            };
        } else {
            self.unclaimed_modules.clear();
            self.config = ConfigSummary {
                module_errors,
                ..Default::default()
            };
        }
        for n in status.notices {
            if !n.message.is_empty() && !self.notices.contains(&n.message) {
                self.push_notice(n.message);
            }
        }
    }

    pub fn apply_peers(&mut self, resp: ListPeersResponse) {
        self.discovered_peers = resp
            .discovered
            .into_iter()
            .map(|d| DiscoveredPeerSummary {
                name: d.name,
                fingerprint: d.fingerprint,
                addr: d.addr,
                trusted: d.trusted,
            })
            .collect();
    }

    pub fn apply_remap_rules(&mut self, resp: GetRemapRulesResponse) {
        self.remap.rules_path = resp.rules_path;
        self.remap.paused = resp.paused;
        self.remap.rules = resp.rules;
        self.remap.error_text.clear();
    }

    pub fn apply_set_remap_rules(&mut self, resp: SetRemapRulesResponse) {
        self.remap.rules_path = resp.saved_path;
        self.remap.paused = resp.paused;
        self.remap.rules = resp.rules;
        self.remap.error_text.clear();
        self.remap.status_text = if self.remap.rules_path.is_empty() {
            "Saved remap rules.".to_string()
        } else {
            format!("Saved to {}", self.remap.rules_path)
        };
    }

    pub fn apply_set_remap_paused(&mut self, resp: SetRemapPausedResponse) {
        self.remap.paused = resp.paused;
        self.remap.error_text.clear();
        self.remap.status_text = if resp.paused {
            "Remapping paused.".to_string()
        } else {
            "Remapping active.".to_string()
        };
    }

    pub fn apply_event(&mut self, event: &IpcEvent) -> Option<GuiNotification> {
        self.apply_event_at(event, Instant::now())
    }

    pub fn apply_event_at(&mut self, event: &IpcEvent, now: Instant) -> Option<GuiNotification> {
        let kind = event.kind.as_ref()?;
        match kind {
            ipc_event::Kind::FocusChanged(ev) => {
                self.focus = focus_from_proto(ev.focus.clone());
                None
            }
            ipc_event::Kind::FocusReturned(ev) => {
                self.focus = FocusTarget::Local;
                let reason = FocusReturnReason::try_from(ev.reason)
                    .unwrap_or(FocusReturnReason::Unspecified);
                if matches!(
                    reason,
                    FocusReturnReason::EdgeCrossing
                        | FocusReturnReason::Hotkey
                        | FocusReturnReason::CliOrIpc
                ) {
                    return None;
                }
                let body = if ev.detail.is_empty() {
                    format!(
                        "Returned from {} ({})",
                        ev.from_peer_name,
                        focus_return_label(reason)
                    )
                } else {
                    format!("Returned from {}: {}", ev.from_peer_name, ev.detail)
                };
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Returned Home".to_string(),
                    body,
                    urgent: matches!(
                        reason,
                        FocusReturnReason::EmergencyMouse
                            | FocusReturnReason::EmergencyKeyboard
                            | FocusReturnReason::TargetHigherIntegrity
                            | FocusReturnReason::TargetEmitFailed
                    ),
                })
            }
            ipc_event::Kind::PeerChanged(ev) => {
                let mut was_connected = None;
                if let Some(peer) = self
                    .peers
                    .iter_mut()
                    .find(|p| p.fingerprint == ev.peer_fingerprint)
                {
                    was_connected = Some(peer.connected);
                    peer.name = ev.peer_name.clone();
                    peer.connected = ev.connected;
                }
                match (was_connected, ev.connected) {
                    (Some(true), false) => {
                        self.pending_disconnects.insert(
                            ev.peer_fingerprint.clone(),
                            PendingDisconnect {
                                peer_name: ev.peer_name.clone(),
                                disconnected_at: now,
                            },
                        );
                        None
                    }
                    (Some(false), true) => {
                        let reconnected = self
                            .pending_disconnects
                            .remove(&ev.peer_fingerprint)
                            .is_some();
                        let (title, body) = if reconnected {
                            (
                                "omniput: Peer Reconnected".to_string(),
                                format!("{} reconnected", ev.peer_name),
                            )
                        } else {
                            (
                                "omniput: Peer Connected".to_string(),
                                format!("{} connected", ev.peer_name),
                            )
                        };
                        self.push_notice(body.clone());
                        Some(GuiNotification {
                            title,
                            body,
                            urgent: false,
                        })
                    }
                    _ => None,
                }
            }
            ipc_event::Kind::LayoutChanged(ev) => {
                self.adjacencies = edges_from_proto(ev.adjacencies.clone());
                None
            }
            ipc_event::Kind::OutputsChanged(ev) => {
                if let Some(pc) = ev.pc.clone() {
                    let outputs = outputs_from_proto(pc.outputs);
                    if pc.is_local {
                        self.local_outputs = outputs;
                    } else if let Some(peer) = self
                        .peers
                        .iter_mut()
                        .find(|p| p.fingerprint == pc.pc_fingerprint)
                    {
                        peer.outputs = outputs;
                    }
                }
                None
            }
            ipc_event::Kind::PairingRequested(ev) => {
                let replaces = ev
                    .replaces
                    .iter()
                    .map(|r| {
                        format!(
                            "{} ({})",
                            r.name,
                            &r.fingerprint[..r.fingerprint.len().min(8)]
                        )
                    })
                    .collect();
                self.pending_pairing = Some(PendingPairing {
                    pairing_id: ev.pairing_id,
                    peer_name: ev.peer_name.clone(),
                    peer_fingerprint: ev.peer_fingerprint.clone(),
                    addr: ev.addr.clone(),
                    code: ev.code.clone(),
                    replaces,
                });
                let body = format!(
                    "{} ({}) wants to pair. Code: {}",
                    ev.peer_name, ev.addr, ev.code
                );
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Pairing Request".to_string(),
                    body,
                    urgent: true,
                })
            }
            ipc_event::Kind::PairingSucceeded(ev) => {
                self.pairing_window_open = false;
                self.pairing_window_remaining_secs = 0;
                if self
                    .pending_pairing
                    .as_ref()
                    .is_some_and(|p| p.pairing_id == ev.pairing_id)
                {
                    self.pending_pairing = None;
                }
                let body = format!("Paired with {} ({})", ev.peer_name, ev.addr);
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Pairing Succeeded".to_string(),
                    body,
                    urgent: false,
                })
            }
            ipc_event::Kind::PairingFailed(ev) => {
                if ev.has_pairing_id
                    && self
                        .pending_pairing
                        .as_ref()
                        .is_some_and(|p| p.pairing_id == ev.pairing_id)
                {
                    self.pending_pairing = None;
                }
                let body = format!("Pairing failed ({}): {}", ev.addr, ev.reason);
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Pairing Failed".to_string(),
                    body,
                    urgent: false,
                })
            }
            ipc_event::Kind::GroupMemberJoined(ev) => {
                let body = if ev.message.is_empty() {
                    format!(
                        "{} joined the group (via {})",
                        ev.peer_name, ev.introduced_by_name
                    )
                } else {
                    ev.message.clone()
                };
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Peer Joined Group".to_string(),
                    body,
                    urgent: false,
                })
            }
            ipc_event::Kind::GroupMemberRemoved(ev) => {
                let body = if ev.message.is_empty() {
                    format!("{} was removed from the group", ev.peer_name)
                } else {
                    ev.message.clone()
                };
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Peer Removed".to_string(),
                    body,
                    urgent: ev.is_self,
                })
            }
            ipc_event::Kind::ConfigReloadFailed(ev) => {
                let body = format!("{}: {}", ev.file_path, ev.message);
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: "omniput: Config Reload Failed".to_string(),
                    body,
                    urgent: true,
                })
            }
            ipc_event::Kind::ModuleNotice(ev) => {
                let sev = ModuleNoticeSeverity::try_from(ev.severity)
                    .unwrap_or(ModuleNoticeSeverity::Info);
                let body = if ev.peer_name.is_empty() {
                    format!("[{}] {}", ev.module_name, ev.reason)
                } else {
                    format!("[{} / {}] {}", ev.module_name, ev.peer_name, ev.reason)
                };
                self.push_notice(body.clone());
                Some(GuiNotification {
                    title: format!("omniput: {}", ev.module_name),
                    body,
                    urgent: matches!(sev, ModuleNoticeSeverity::Error),
                })
            }
            ipc_event::Kind::RemapRulesChanged(ev) => {
                self.remap.rules_path = ev.rules_path.clone();
                self.remap.paused = ev.paused;
                self.remap.rules = ev.rules.clone();
                self.remap.error_text.clear();
                None
            }
            ipc_event::Kind::DaemonStopping(_) => {
                self.mark_disconnected();
                None
            }
            _ => None,
        }
    }

    pub fn flush_pending_disconnects(
        &mut self,
        now: Instant,
        debounce: Duration,
    ) -> Vec<GuiNotification> {
        let expired: Vec<String> = self
            .pending_disconnects
            .iter()
            .filter(|(_, p)| now.duration_since(p.disconnected_at) >= debounce)
            .map(|(fp, _)| fp.clone())
            .collect();

        let mut notes = Vec::new();
        for fp in expired {
            let Some(pending) = self.pending_disconnects.remove(&fp) else {
                continue;
            };
            let still_disconnected = self
                .peers
                .iter()
                .find(|p| p.fingerprint == fp)
                .is_some_and(|p| !p.connected);
            if still_disconnected {
                let body = format!("{} disconnected", pending.peer_name);
                self.push_notice(body.clone());
                notes.push(GuiNotification {
                    title: "omniput: Peer Disconnected".to_string(),
                    body,
                    urgent: false,
                });
            }
        }
        notes
    }

    pub fn layout_node_inputs(&self) -> Vec<NodeInput> {
        if !self.connected {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(1 + self.peers.len());
        out.push(NodeInput {
            name: self.local_name.clone(),
            fingerprint: self.local_fingerprint.clone(),
            is_local: true,
            connected: true,
            outputs: self.local_outputs.clone(),
        });
        for p in &self.peers {
            if p.trusted {
                out.push(NodeInput {
                    name: p.name.clone(),
                    fingerprint: p.fingerprint.clone(),
                    is_local: false,
                    connected: p.connected,
                    outputs: p.outputs.clone(),
                });
            }
        }
        out
    }

    pub fn summary_text(&self) -> String {
        if !self.connected {
            return "Daemon: Disconnected (reconnecting...)".to_string();
        }
        if !self.network_capable {
            return format!("Local ({})", self.local_name);
        }
        let focus = match &self.focus {
            FocusTarget::Local => format!("Local ({})", self.local_name),
            FocusTarget::Remote { peer_name, .. } => format!("Remote -> {peer_name}"),
        };
        let online_count = self.peers.iter().filter(|p| p.connected).count();
        format!(
            "Focus: {focus} | Peers online: {online_count}/{}",
            self.peers.len()
        )
    }

    pub fn tray_tooltip(&self) -> String {
        if !self.connected {
            return "omniput (disconnected)".to_string();
        }
        if !self.network_capable {
            return format!("omniput — {}", self.local_name);
        }
        match &self.focus {
            FocusTarget::Local => format!("omniput — Local ({})", self.local_name),
            FocusTarget::Remote { peer_name, .. } => format!("omniput — Controlling {peer_name}"),
        }
    }
}

fn focus_from_proto(focus: Option<FocusState>) -> FocusTarget {
    let Some(focus) = focus else {
        return FocusTarget::Local;
    };
    match FocusKind::try_from(focus.kind) {
        Ok(FocusKind::Remote) => FocusTarget::Remote {
            peer_name: focus.peer_name,
            peer_fingerprint: focus.peer_fingerprint,
        },
        _ => FocusTarget::Local,
    }
}

fn outputs_from_proto(outputs: Vec<ScreenOutputInfo>) -> Vec<OutputRect> {
    outputs
        .into_iter()
        .map(|o| OutputRect {
            name: o.name,
            x: o.x,
            y: o.y,
            width: o.width,
            height: o.height,
            primary: o.primary,
        })
        .collect()
}

fn edges_from_proto(adjacencies: Vec<LayoutAdjacency>) -> Vec<LayoutEdge> {
    adjacencies
        .into_iter()
        .map(|a| LayoutEdge {
            first: a.first,
            axis: LayoutAxis::try_from(a.axis).unwrap_or(LayoutAxis::Unspecified),
            second: a.second,
        })
        .collect()
}

fn config_source_label(source: i32) -> &'static str {
    match ConfigValueSource::try_from(source) {
        Ok(ConfigValueSource::Default) => "default",
        Ok(ConfigValueSource::Base) => "base",
        Ok(ConfigValueSource::Config) => "config",
        Ok(ConfigValueSource::Runtime) => "runtime",
        _ => "unknown",
    }
}

#[allow(dead_code)]
fn _keep_focus_change_reason_used(_: FocusChangeReason) {}

fn focus_return_label(reason: FocusReturnReason) -> &'static str {
    match reason {
        FocusReturnReason::EmergencyMouse => "mouse emergency",
        FocusReturnReason::EmergencyKeyboard => "keyboard emergency",
        FocusReturnReason::PeerTimeout => "peer timeout",
        FocusReturnReason::TargetHigherIntegrity => "elevated window on target",
        FocusReturnReason::TargetEmitFailed => "target emit failed",
        FocusReturnReason::TargetShutdown => "target shutdown",
        FocusReturnReason::TargetDisconnected => "target disconnected",
        FocusReturnReason::CaptureFailed => "capture failed",
        FocusReturnReason::MaxGrab => "max grab timeout",
        FocusReturnReason::DaemonShutdown => "daemon shutdown",
        FocusReturnReason::TargetLocked => "target screen locked",
        _ => "returned",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_proto::ipc_wire::ipc::{
        ConfigReloadFailedEvent, FocusReturnedEvent, FocusState, GroupMemberJoinedEvent,
        ModuleNoticeEvent, OutputsChangedEvent, PairingRequestedEvent, PairingSucceededEvent,
        PcOutputs, PeerStatus,
    };

    #[test]
    fn outputs_changed_updates_only_the_reporting_pc() {
        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_fingerprint: "aaaa".into(),
            peers: vec![PeerStatus {
                fingerprint: "bbbb".into(),
                trusted: true,
                connected: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let event = |fingerprint: &str, is_local, width| IpcEvent {
            kind: Some(ipc_event::Kind::OutputsChanged(OutputsChangedEvent {
                pc: Some(PcOutputs {
                    pc_fingerprint: fingerprint.into(),
                    is_local,
                    outputs: vec![ScreenOutputInfo {
                        width,
                        height: 1080,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            })),
        };

        state.apply_event(&event("bbbb", false, 2560));
        assert!(state.local_outputs.is_empty());
        assert_eq!(state.peers[0].outputs[0].width, 2560);

        state.apply_event(&event("aaaa", true, 1920));
        assert_eq!(state.local_outputs[0].width, 1920);
        assert_eq!(state.peers[0].outputs[0].width, 2560);
    }

    #[test]
    fn apply_status_populates_local_focus_and_peers() {
        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_name: "hypr".into(),
            local_fingerprint: "aaaa".into(),
            focus: Some(FocusState {
                kind: FocusKind::Remote as i32,
                peer_name: "win".into(),
                peer_fingerprint: "bbbb".into(),
            }),
            peers: vec![PeerStatus {
                name: "win".into(),
                fingerprint: "bbbb".into(),
                trusted: true,
                connected: true,
                has_rtt: true,
                rtt_ms: 4,
                ..Default::default()
            }],
            network_capable: true,
            ..Default::default()
        });

        assert!(state.connected);
        assert!(state.network_capable);
        assert_eq!(
            state.focus,
            FocusTarget::Remote {
                peer_name: "win".into(),
                peer_fingerprint: "bbbb".into()
            }
        );
        assert_eq!(state.peers.len(), 1);
        assert_eq!(state.peers[0].rtt_ms, Some(4));
        assert!(state.summary_text().contains("Remote -> win"));
    }

    #[test]
    fn apply_status_local_only_hides_peer_summary_and_focus_jargon() {
        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_name: "desktop".into(),
            network_capable: false,
            ..Default::default()
        });
        assert!(state.connected);
        assert!(!state.network_capable);
        assert_eq!(state.summary_text(), "Local (desktop)");
        assert_eq!(state.tray_tooltip(), "omniput — desktop");
    }

    #[test]
    fn focus_returned_normal_edge_does_not_notify_but_emergency_does() {
        let mut state = GuiState {
            connected: true,
            focus: FocusTarget::Remote {
                peer_name: "win".into(),
                peer_fingerprint: "bbbb".into(),
            },
            ..Default::default()
        };

        let normal = IpcEvent {
            kind: Some(ipc_event::Kind::FocusReturned(FocusReturnedEvent {
                from_peer_name: "win".into(),
                from_peer_fingerprint: "bbbb".into(),
                reason: FocusReturnReason::EdgeCrossing as i32,
                detail: String::new(),
                centered_cursor: false,
            })),
        };
        assert!(state.apply_event(&normal).is_none());
        assert_eq!(state.focus, FocusTarget::Local);

        let emergency = IpcEvent {
            kind: Some(ipc_event::Kind::FocusReturned(FocusReturnedEvent {
                from_peer_name: "win".into(),
                from_peer_fingerprint: "bbbb".into(),
                reason: FocusReturnReason::TargetHigherIntegrity as i32,
                detail: "elevated foreground window".into(),
                centered_cursor: true,
            })),
        };
        let note = state.apply_event(&emergency).expect("should notify");
        assert!(note.urgent);
        assert!(note.body.contains("elevated foreground window"));
    }

    #[test]
    fn group_join_config_error_and_module_notice_produce_notifications() {
        let mut state = GuiState::default();

        let join = IpcEvent {
            kind: Some(ipc_event::Kind::GroupMemberJoined(GroupMemberJoinedEvent {
                peer_name: "laptop".into(),
                introduced_by_name: "win".into(),
                ..Default::default()
            })),
        };
        let note = state.apply_event(&join).unwrap();
        assert!(!note.urgent);
        assert!(note.body.contains("laptop"));

        let cfg = IpcEvent {
            kind: Some(ipc_event::Kind::ConfigReloadFailed(
                ConfigReloadFailedEvent {
                    file_path: "config.ctmt".into(),
                    message: "unexpected token".into(),
                    ..Default::default()
                },
            )),
        };
        let note = state.apply_event(&cfg).unwrap();
        assert!(note.urgent);
        assert!(note.body.contains("config.ctmt"));

        let mod_note = IpcEvent {
            kind: Some(ipc_event::Kind::ModuleNotice(ModuleNoticeEvent {
                module_name: "clipboard".into(),
                severity: ModuleNoticeSeverity::Error as i32,
                peer_name: "win".into(),
                reason: "blob fetch timed out".into(),
                ..Default::default()
            })),
        };
        let note = state.apply_event(&mod_note).unwrap();
        assert!(note.urgent);
        assert!(note.body.contains("blob fetch timed out"));
    }

    #[test]
    fn pairing_requested_and_succeeded_updates_pending_pairing() {
        let mut state = GuiState::default();
        let req = IpcEvent {
            kind: Some(ipc_event::Kind::PairingRequested(PairingRequestedEvent {
                pairing_id: 42,
                peer_name: "win".into(),
                peer_fingerprint: "1234567890abcdef".into(),
                addr: "192.168.1.20:24950".into(),
                code: "123456".into(),
                replaces: vec![],
            })),
        };
        let note = state.apply_event(&req).unwrap();
        assert!(note.urgent);
        assert_eq!(state.pending_pairing.as_ref().unwrap().code, "123456");

        let ok = IpcEvent {
            kind: Some(ipc_event::Kind::PairingSucceeded(PairingSucceededEvent {
                pairing_id: 42,
                peer_name: "win".into(),
                peer_fingerprint: "1234567890abcdef".into(),
                addr: "192.168.1.20:24950".into(),
            })),
        };
        state.apply_event(&ok);
        assert!(state.pending_pairing.is_none());
    }

    #[test]
    fn apply_status_populates_config_layers_effective_values_and_module_errors() {
        use omniput_proto::ipc_wire::ipc::{
            ConfigErrorInfo, ConfigLayerInfo, ConfigStatusInfo, EffectiveConfigEntry,
            ModuleConfigError, ModuleStatusInfo,
        };

        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_name: "hypr".into(),
            config: Some(ConfigStatusInfo {
                file_path: "/home/user/.config/omniput/config.ctmt".into(),
                file_exists: true,
                state: ConfigLoadState::Error as i32,
                error: Some(ConfigErrorInfo {
                    file_path: "/home/user/.config/omniput/config.ctmt".into(),
                    line: 12,
                    column: 4,
                    has_location: true,
                    message: "expected `:`".into(),
                }),
                restart_required: vec!["device_name".into()],
                base_layers: vec![ConfigLayerInfo {
                    file_path: "/nix/store/...-base.ctmt".into(),
                    file_exists: true,
                }],
                effective_values: vec![EffectiveConfigEntry {
                    key: "pointer.speed.win".into(),
                    value: "1.4".into(),
                    source: ConfigValueSource::Config as i32,
                    source_file: "/home/user/.config/omniput/config.ctmt".into(),
                    source_files: vec![],
                }],
                unclaimed_modules: vec!["audio".into()],
            }),
            local_modules: vec![ModuleStatusInfo {
                name: "clipboard".into(),
                protocol_version: 1,
                config_errors: vec![ModuleConfigError {
                    file_path: "config.ctmt".into(),
                    key_path: "clipboard.max_bytes".into(),
                    message: "must be > 0".into(),
                }],
                config: None,
            }],
            ..Default::default()
        });

        assert!(state.config.is_error);
        assert!(state.config.error_text.contains(":12:4: expected `:`"));
        assert_eq!(state.config.restart_required, vec!["device_name"]);
        assert_eq!(state.config.base_layers.len(), 1);
        assert_eq!(state.config.effective_values[0].source_label, "config");
        assert_eq!(state.config.module_errors.len(), 1);
        assert_eq!(state.config.module_errors[0].module_name, "clipboard");
    }

    #[test]
    fn peer_changed_debounces_disconnect_and_collapses_reconnect() {
        use omniput_proto::ipc_wire::ipc::PeerChangedEvent;

        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_name: "hypr".into(),
            peers: vec![PeerStatus {
                name: "win".into(),
                fingerprint: "bbbb".into(),
                trusted: true,
                connected: true,
                ..Default::default()
            }],
            ..Default::default()
        });

        let t0 = Instant::now();
        let down = IpcEvent {
            kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                peer_name: "win".into(),
                peer_fingerprint: "bbbb".into(),
                connected: false,
                reason: "replaced".into(),
            })),
        };
        assert!(state.apply_event_at(&down, t0).is_none());
        assert!(
            state
                .flush_pending_disconnects(t0 + Duration::from_millis(500), Duration::from_secs(2))
                .is_empty()
        );

        let up = IpcEvent {
            kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                peer_name: "win".into(),
                peer_fingerprint: "bbbb".into(),
                connected: true,
                reason: "connected".into(),
            })),
        };
        let note = state
            .apply_event_at(&up, t0 + Duration::from_millis(800))
            .expect("should notify reconnect");
        assert_eq!(note.title, "omniput: Peer Reconnected");
        assert!(note.body.contains("win reconnected"));
        assert!(
            state
                .flush_pending_disconnects(t0 + Duration::from_secs(5), Duration::from_secs(2))
                .is_empty()
        );

        // Real disconnect (no reconnect within 2s)
        assert!(
            state
                .apply_event_at(&down, t0 + Duration::from_secs(10))
                .is_none()
        );
        let notes =
            state.flush_pending_disconnects(t0 + Duration::from_secs(12), Duration::from_secs(2));
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "omniput: Peer Disconnected");
        assert!(notes[0].body.contains("win disconnected"));

        // Subsequent connect after full disconnect notifies Peer Connected
        let note2 = state
            .apply_event_at(&up, t0 + Duration::from_secs(20))
            .expect("should notify connect");
        assert_eq!(note2.title, "omniput: Peer Connected");
    }

    #[test]
    fn apply_status_parses_overlay_style_pinned_and_sections() {
        use omniput_proto::ipc_wire::ipc::{ModuleConfigSection, ModuleStatusInfo};

        let merged = r#"overlay: (
  enabled: true,
  hotkey: "alt+shift+space",
  style: "sectioned_grid",
  columns: 4,
  pinned: (
    enabled: true,
    style: "grid",
    anchor: "top-left",
    margin: 24,
    columns: 3,
  ),
  sections: (
    (
      title: "Shortcuts",
      items: (
        (label: "Copy", subtitle: "Ctrl+C", action: "keys:LeftCtrl+C"),
        (label: "Paste", action: "keys:LeftCtrl+V"),
      ),
    ),
  ),
)
"#;

        let mut state = GuiState::default();
        state.apply_status(StatusResponse {
            local_name: "hypr".into(),
            local_modules: vec![ModuleStatusInfo {
                name: "overlay".into(),
                protocol_version: 1,
                config_errors: vec![],
                config: Some(ModuleConfigSection {
                    module_name: "overlay".into(),
                    present: true,
                    merged_ctmt: merged.to_string(),
                    layers: vec![],
                }),
            }],
            ..Default::default()
        });

        assert!(state.overlay_config.registered);
        assert!(state.overlay_config.enabled);
        assert_eq!(state.overlay_config.hotkey, "alt+shift+space");
        assert_eq!(state.overlay_config.style, "sectioned_grid");
        assert!(state.overlay_config.pinned_enabled);
        assert_eq!(state.overlay_config.pinned_style, "grid");
        assert_eq!(state.overlay_config.pinned_anchor, "top-left");
        assert_eq!(state.overlay_config.raw_cotomet, merged);
    }

    #[test]
    fn render_overlay_config_update_preserves_custom_sections_columns_and_pinned_extras() {
        let existing = r#"overlay: (
  enabled: true,
  hotkey: "ctrl+alt+space",
  style: "radial",
  columns: 4,
  pinned: (
    enabled: false,
    style: "sectioned_grid",
    anchor: "bottom-right",
    margin: 28,
    columns: 3,
  ),
  sections: (
    (
      title: "Editing",
      items: (
        (label: "Undo", subtitle: "Ctrl+Z", action: "keys:LeftCtrl+Z"),
        (label: "Save", action: "keys:LeftCtrl+S"),
      ),
    ),
  ),
)
"#;

        let rendered = render_overlay_config_update(
            existing,
            &OverlayConfigUpdate {
                enabled: false,
                hotkey: "alt+f1".to_string(),
                style: "grid".to_string(),
                pinned_enabled: true,
                pinned_style: "grid".to_string(),
                pinned_anchor: "top-right".to_string(),
            },
        );

        // Verify the rendered snippet is accepted by PartialUserConfig::set_module_section.
        let mut user_cfg = omniput_config::PartialUserConfig::default();
        user_cfg
            .set_module_section("overlay", &rendered)
            .expect("rendered overlay cotomet must be valid");
        let overlay_val = user_cfg
            .modules
            .get("overlay")
            .expect("overlay section present");

        #[derive(serde::Deserialize, Debug, PartialEq, Eq)]
        struct Item {
            label: String,
            #[serde(default)]
            subtitle: Option<String>,
            action: String,
        }
        #[derive(serde::Deserialize, Debug, PartialEq, Eq)]
        struct Section {
            title: String,
            items: Vec<Item>,
        }
        #[derive(serde::Deserialize, Debug, PartialEq, Eq)]
        struct Pinned {
            enabled: bool,
            style: String,
            anchor: String,
            margin: u32,
            columns: u32,
        }
        #[derive(serde::Deserialize, Debug, PartialEq, Eq)]
        struct FullOverlay {
            enabled: bool,
            hotkey: String,
            style: String,
            columns: u32,
            pinned: Pinned,
            sections: Vec<Section>,
        }

        let parsed: FullOverlay =
            cotomet::from_value(overlay_val.clone()).expect("must deserialize full overlay config");
        assert!(!parsed.enabled);
        assert_eq!(parsed.hotkey, "alt+f1");
        assert_eq!(parsed.style, "grid");
        assert_eq!(parsed.columns, 4);
        assert_eq!(
            parsed.pinned,
            Pinned {
                enabled: true,
                style: "grid".to_string(),
                anchor: "top-right".to_string(),
                margin: 28,
                columns: 3,
            }
        );
        assert_eq!(
            parsed.sections,
            vec![Section {
                title: "Editing".to_string(),
                items: vec![
                    Item {
                        label: "Undo".to_string(),
                        subtitle: Some("Ctrl+Z".to_string()),
                        action: "keys:LeftCtrl+Z".to_string(),
                    },
                    Item {
                        label: "Save".to_string(),
                        subtitle: None,
                        action: "keys:LeftCtrl+S".to_string(),
                    },
                ],
            }]
        );
    }
}
