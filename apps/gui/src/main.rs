#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod drop_control;
mod hud_control;
mod ipc;
mod keymap;
mod layout;
mod log;
mod model_sync;
mod notify;
mod overlay_editor;
mod ref_control;
mod service_ctl;
mod single_instance;
mod state;
mod theme;
mod tray;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use omniput_config::MAX_TAP_HOLD_MS;
use omniput_proto::KeyCode;
use omniput_proto::ipc_wire::ipc::{LayoutAxis, LayoutRelation};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString};

use crate::ipc::{IpcObserver, spawn_ipc_worker};
use crate::keymap::{
    BaseKeyOverrides, DEFAULT_PRESET_ID, DEFAULT_TAP_HOLD_MS, GuiKeyAction, KeyboardPreset,
    RemapScope, TARGET_KEYS, apply_base_key_overrides, apply_key_action, clear_base_key_override,
    clear_key_action, clear_layer_rules, clear_scope_actions, collect_scope_layers,
    filter_target_keys, find_preset, format_action_badge, format_action_sub_label,
    has_base_key_override, load_base_key_overrides, load_raw_presets, resolve_keyboards_dir,
    save_base_key_overrides, scope_layer_actions, set_base_key_override, slint_key_to_keycode_name,
    validate_layer_name,
};
use crate::layout::{
    CANVAS_HEIGHT, CANVAS_WIDTH, PositionedNode, compute_layout_positions, infer_drop_relation,
};
use crate::model_sync::sync_rows;
use crate::overlay_editor::{
    ANCHOR_VALUES, ActionKind, BUILTIN_ICONS, GRID_RESIZE_MODE_VALUES, GRID_TILE_DISPLAY_VALUES,
    OverlayEditorState, OverlaySelection, anchor_display_label,
    format_action_badge as format_overlay_action_badge, grid_resize_mode_display_label,
    grid_tile_display_label, icon_display_label, icon_value_from_index, is_dynamic_action,
    parse_item_action, resolve_item_icon_slug,
};
use crate::state::{FocusTarget, GuiCommand, GuiNotification, GuiState};
use crate::tray::TrayHandle;

fn overlays_tab_index(network_capable: bool) -> i32 {
    if network_capable { 4 } else { 2 }
}

fn remap_tab_index_on_capability_change(current_tab: i32, from_net: bool, to_net: bool) -> i32 {
    if from_net == to_net {
        return current_tab;
    }
    if to_net {
        match current_tab {
            0 => 0,
            1 => 3,
            2 => 4,
            3 => 5,
            4 => 6,
            _ => 0,
        }
    } else {
        match current_tab {
            0 => 0,
            3 => 1,
            4 => 2,
            5 => 3,
            6 => 4,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct GuiCliArgs {
    start_minimized: bool,
    open_overlay: Option<String>,
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> GuiCliArgs {
    let mut parsed = GuiCliArgs::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--minimized" {
            parsed.start_minimized = true;
        } else if arg == "--overlay" {
            if let Some(id) = iter.next() {
                let trimmed = id.trim();
                if !trimmed.is_empty() {
                    parsed.open_overlay = Some(trimmed.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--overlay=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                parsed.open_overlay = Some(trimmed.to_string());
            }
        }
    }
    parsed
}

slint::include_modules!();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTarget {
    None,
    LearnBaseKey,
    RemapTarget,
    TapHoldTapKey,
    TapHoldHoldKey,
}

#[derive(Clone)]
struct KeymapUiState {
    raw_presets: Vec<KeyboardPreset>,
    presets: Vec<KeyboardPreset>,
    base_key_overrides: BaseKeyOverrides,
    loaded_keyboards_dir: Option<PathBuf>,
    preset_id: String,
    scope_id: String,
    active_layer: Option<String>,
    draft_layers: BTreeMap<String, BTreeSet<String>>,
    selected_slot: Option<usize>,
    target_filter: String,
    capture_target: CaptureTarget,
    action_mode: String,
    th_tap_key: String,
    th_hold_kind: String,
    th_hold_key: String,
    th_hold_layer: String,
    th_ms: String,
    th_picker_field: String,
    layer_target: String,
    local_status: Option<String>,
    local_error: Option<String>,
    last_state: GuiState,
}

impl KeymapUiState {
    fn reload_presets(&mut self, rules_path: &str) {
        let dir = resolve_keyboards_dir(rules_path);
        self.raw_presets = load_raw_presets(rules_path);
        self.base_key_overrides = dir
            .as_deref()
            .map(load_base_key_overrides)
            .unwrap_or_default();
        self.loaded_keyboards_dir = dir;
        self.rebuild_effective_presets();
    }

    fn rebuild_effective_presets(&mut self) {
        let mut effective = self.raw_presets.clone();
        apply_base_key_overrides(&mut effective, &self.base_key_overrides);
        self.presets = effective;

        let active_len = find_preset(&self.presets, &self.preset_id).keys.len();
        if self.selected_slot.is_some_and(|idx| idx >= active_len) {
            self.selected_slot = None;
            self.capture_target = CaptureTarget::None;
        }
    }

    fn active_preset(&self) -> &KeyboardPreset {
        find_preset(&self.presets, &self.preset_id)
    }

    fn selected_key_code(&self) -> Option<&str> {
        let idx = self.selected_slot?;
        self.active_preset().keys.get(idx)?.code.as_deref()
    }

    fn merged_scope_layers(&self, scope_id: &str) -> Vec<String> {
        let scope = RemapScope::from_id(scope_id);
        let mut set: BTreeSet<String> = collect_scope_layers(&self.last_state.remap.rules, &scope)
            .into_iter()
            .collect();
        if let Some(drafts) = self.draft_layers.get(scope_id) {
            for layer in drafts {
                set.insert(layer.clone());
            }
        }
        set.into_iter().collect()
    }

    fn populate_draft_from_selected(&mut self) {
        let Some(code) = self.selected_key_code().map(str::to_string) else {
            return;
        };
        let scope = RemapScope::from_id(&self.scope_id);
        let actions = scope_layer_actions(
            &self.last_state.remap.rules,
            &scope,
            self.active_layer.as_deref(),
        );
        let named_layers = self.merged_scope_layers(&self.scope_id);
        let default_layer = named_layers.first().cloned().unwrap_or_default();

        match actions.get(&code) {
            Some(GuiKeyAction::Remap { .. }) | None => {
                self.action_mode = "remap".to_string();
                self.th_tap_key = code;
                self.th_hold_kind = "key".to_string();
                self.th_hold_key.clear();
                self.th_hold_layer = default_layer.clone();
                self.th_ms = DEFAULT_TAP_HOLD_MS.to_string();
                self.th_picker_field = "hold".to_string();
                self.layer_target = default_layer;
            }
            Some(GuiKeyAction::TapHoldKey {
                tap_key,
                hold_key,
                ms,
            }) => {
                self.action_mode = "tap-hold".to_string();
                self.th_tap_key = tap_key.clone();
                self.th_hold_kind = "key".to_string();
                self.th_hold_key = hold_key.clone();
                self.th_hold_layer = default_layer.clone();
                self.th_ms = ms.to_string();
                self.th_picker_field = "hold".to_string();
                self.layer_target = default_layer;
            }
            Some(GuiKeyAction::TapHoldLayer { tap_key, layer, ms }) => {
                self.action_mode = "tap-hold".to_string();
                self.th_tap_key = tap_key.clone();
                self.th_hold_kind = "layer".to_string();
                self.th_hold_key.clear();
                self.th_hold_layer = layer.clone();
                self.th_ms = ms.to_string();
                self.th_picker_field = "tap".to_string();
                self.layer_target = layer.clone();
            }
            Some(GuiKeyAction::LayerHold { layer }) => {
                self.action_mode = "layer-hold".to_string();
                self.th_tap_key = code;
                self.th_hold_kind = "layer".to_string();
                self.th_hold_key.clear();
                self.th_hold_layer = layer.clone();
                self.th_ms = DEFAULT_TAP_HOLD_MS.to_string();
                self.layer_target = layer.clone();
            }
            Some(GuiKeyAction::LayerToggle { layer }) => {
                self.action_mode = "layer-toggle".to_string();
                self.th_tap_key = code;
                self.th_hold_kind = "layer".to_string();
                self.th_hold_key.clear();
                self.th_hold_layer = layer.clone();
                self.th_ms = DEFAULT_TAP_HOLD_MS.to_string();
                self.layer_target = layer.clone();
            }
        }
    }
}

impl Default for KeymapUiState {
    fn default() -> Self {
        let mut state = Self {
            raw_presets: Vec::new(),
            presets: Vec::new(),
            base_key_overrides: BaseKeyOverrides::new(),
            loaded_keyboards_dir: None,
            preset_id: DEFAULT_PRESET_ID.to_string(),
            scope_id: "local".to_string(),
            active_layer: None,
            draft_layers: BTreeMap::new(),
            selected_slot: None,
            target_filter: String::new(),
            capture_target: CaptureTarget::None,
            action_mode: "remap".to_string(),
            th_tap_key: String::new(),
            th_hold_kind: "key".to_string(),
            th_hold_key: String::new(),
            th_hold_layer: String::new(),
            th_ms: DEFAULT_TAP_HOLD_MS.to_string(),
            th_picker_field: "hold".to_string(),
            layer_target: String::new(),
            local_status: None,
            local_error: None,
            last_state: GuiState::default(),
        };
        state.reload_presets("");
        state
    }
}

struct GuiObserver {
    window_weak: slint::Weak<MainWindow>,
    tray: TrayHandle,
    pending_pairing_id: Arc<Mutex<Option<u64>>>,
    layout_nodes_cache: Arc<Mutex<Vec<PositionedNode>>>,
    overlay_editor: Arc<Mutex<OverlayEditorState>>,
    pending_open_overlay: Arc<Mutex<Option<String>>>,
    known_peers_cache: Arc<Mutex<Vec<String>>>,
    applied_overlay_ctmt: Arc<Mutex<String>>,
    keymap_ui: Arc<Mutex<KeymapUiState>>,
}

impl IpcObserver for GuiObserver {
    fn on_state_changed(&mut self, state: &GuiState) {
        self.tray.update(state);
        if let Ok(mut guard) = self.pending_pairing_id.lock() {
            *guard = state.pending_pairing.as_ref().map(|p| p.pairing_id);
        }
        let known_peers: Vec<String> = state.peers.iter().map(|p| p.name.clone()).collect();
        if let Ok(mut guard) = self.known_peers_cache.lock() {
            *guard = known_peers.clone();
        }
        if let Ok(mut guard) = self.applied_overlay_ctmt.lock() {
            guard.clone_from(&state.overlay_config.raw_cotomet);
        }
        let (overlay_snapshot, overlay_synced) = if let Ok(mut guard) = self.overlay_editor.lock() {
            let mut synced = guard.sync_from_daemon_if_clean(&state.overlay_config.raw_cotomet);
            guard.mirror_applied_module_enabled(state.overlay_config.enabled);
            if let Ok(mut pending) = self.pending_open_overlay.lock()
                && let Some(target_id) = pending.clone()
                && guard.select_overlay_by_id(&target_id)
            {
                *pending = None;
                synced = true;
            }
            (guard.clone(), synced)
        } else {
            (OverlayEditorState::default(), false)
        };
        let positioned = compute_layout_positions(
            &state.layout_node_inputs(),
            &state.adjacencies,
            CANVAS_WIDTH,
            CANVAS_HEIGHT,
        );
        if let Ok(mut guard) = self.layout_nodes_cache.lock() {
            *guard = positioned.clone();
        }
        let keymap_snapshot = if let Ok(mut guard) = self.keymap_ui.lock() {
            let next_dir = resolve_keyboards_dir(&state.remap.rules_path);
            if next_dir != guard.loaded_keyboards_dir {
                guard.reload_presets(&state.remap.rules_path);
            }
            guard.last_state = state.clone();
            guard.clone()
        } else {
            KeymapUiState {
                last_state: state.clone(),
                ..Default::default()
            }
        };
        let snapshot = state.clone();
        let weak = self.window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                apply_state_to_window(&window, &snapshot, &positioned);
                sync_keymap_to_window(&window, &keymap_snapshot);
                sync_overlay_editor_to_window(
                    &window,
                    &overlay_snapshot,
                    &known_peers,
                    overlay_synced,
                );
            }
        });
    }

    fn on_notification(&mut self, notification: GuiNotification) {
        notify::dispatch(&notification, &self.tray);
    }
}

fn short_fp(fp: &str) -> String {
    fp.chars().take(8).collect()
}

fn apply_state_to_window(
    window: &MainWindow,
    state: &GuiState,
    positioned_nodes: &[PositionedNode],
) {
    let prev_net = window.get_network_capable();
    if prev_net != state.network_capable {
        let next_tab =
            remap_tab_index_on_capability_change(window.get_active_tab(), prev_net, state.network_capable);
        window.set_network_capable(state.network_capable);
        window.set_active_tab(next_tab);
    }
    window.set_daemon_connected(state.connected);
    window.set_local_name(SharedString::from(&state.local_name));
    window.set_local_fingerprint_short(SharedString::from(short_fp(&state.local_fingerprint)));
    window.set_listen_addr(SharedString::from(&state.listen_addr));

    let (focus_label, is_remote) = match &state.focus {
        FocusTarget::Local => (format!("Local ({})", state.local_name), false),
        FocusTarget::Remote { peer_name, .. } => (format!("Remote -> {peer_name}"), true),
    };
    window.set_focus_label(SharedString::from(focus_label));
    window.set_is_remote(is_remote);
    window.set_pairing_window_open(state.pairing_window_open);
    window.set_pairing_window_remaining_secs(state.pairing_window_remaining_secs as i32);
    window.set_unclaimed_text(SharedString::from(state.unclaimed_modules.join(", ")));

    let peers: Vec<PeerRow> = state
        .peers
        .iter()
        .map(|p| PeerRow {
            name: SharedString::from(&p.name),
            fingerprint: SharedString::from(&p.fingerprint),
            fingerprint_short: SharedString::from(short_fp(&p.fingerprint)),
            connected: p.connected,
            rtt_text: SharedString::from(p.rtt_ms.map(|r| format!("{r} ms")).unwrap_or_default()),
            modules_text: SharedString::from(p.modules.join(", ")),
        })
        .collect();
    window.set_peers(sync_rows(window.get_peers(), peers));

    let discovered: Vec<DiscoveredRow> = state
        .discovered_peers
        .iter()
        .map(|d| DiscoveredRow {
            name: SharedString::from(&d.name),
            addr: SharedString::from(&d.addr),
            trusted: d.trusted,
        })
        .collect();
    window.set_discovered_peers(sync_rows(window.get_discovered_peers(), discovered));

    let modules: Vec<ModuleRow> = state
        .local_modules
        .iter()
        .map(|m| ModuleRow {
            name: SharedString::from(&m.name),
            protocol_version: m.protocol_version as i32,
            error_count: m.error_count as i32,
        })
        .collect();
    window.set_local_modules(sync_rows(window.get_local_modules(), modules));

    let notices: Vec<SharedString> = state.notices.iter().map(SharedString::from).collect();
    window.set_notices(sync_rows(window.get_notices(), notices));

    window.set_config_file_path(SharedString::from(&state.config.file_path));
    window.set_config_file_exists(state.config.file_exists);
    window.set_config_is_error(state.config.is_error);
    window.set_config_error_text(SharedString::from(&state.config.error_text));
    window
        .set_config_restart_required(SharedString::from(state.config.restart_required.join(", ")));
    window.set_overlay_registered(state.overlay_config.registered);
    window.set_overlay_enabled_input(state.overlay_config.enabled);
    window.set_overlay_error_text(SharedString::from(&state.overlay_config.error_text));
    window.set_audio_registered(state.audio_config.registered);
    window.set_audio_enabled_input(state.audio_config.enabled);
    window.set_audio_listen_input(state.audio_config.listen);
    window.set_audio_send_input(state.audio_config.send);
    window.set_audio_error_text(SharedString::from(&state.audio_config.error_text));
    window.set_ref_registered(state.ref_registered);
    window.set_ref_summary_text(SharedString::from(match state.ref_board.pin_count {
        0 => "No pinned images".to_string(),
        n if state.ref_board.all_hidden => format!("{n} pinned (hidden)"),
        n => format!("{n} pinned"),
    }));
    window.set_drop_registered(state.drop_config.registered);
    window.set_drop_enabled_input(state.drop_config.enabled);
    window.set_drop_auto_send_input(state.drop_config.auto_send_single_peer);
    window.set_drop_edge_trigger_input(SharedString::from(&state.drop_config.edge_trigger));
    window.set_drop_error_text(SharedString::from(&state.drop_config.error_text));
    window.set_tablet_registered(state.tablet_config.registered);
    window.set_tablet_enabled_input(state.tablet_config.enabled);
    window.set_tablet_pointer_mode_input(SharedString::from(&state.tablet_config.pointer_mode));
    window.set_tablet_summary_text(SharedString::from(match state.tablet_config.device_count {
        0 => "No device rules".to_string(),
        1 => "1 device rule".to_string(),
        n => format!("{n} device rules"),
    }));
    window.set_tablet_error_text(SharedString::from(&state.tablet_config.error_text));

    let base_layers: Vec<ConfigLayerRow> = state
        .config
        .base_layers
        .iter()
        .map(|l| ConfigLayerRow {
            file_path: SharedString::from(&l.file_path),
            file_exists: l.file_exists,
        })
        .collect();
    window.set_config_base_layers(sync_rows(window.get_config_base_layers(), base_layers));

    let effective_values: Vec<EffectiveConfigRow> = state
        .config
        .effective_values
        .iter()
        .map(|e| EffectiveConfigRow {
            key: SharedString::from(&e.key),
            value: SharedString::from(&e.value),
            source_label: SharedString::from(&e.source_label),
            source_detail: SharedString::from(&e.source_detail),
        })
        .collect();
    window.set_config_effective_values(sync_rows(
        window.get_config_effective_values(),
        effective_values,
    ));

    let module_errors: Vec<ModuleErrorRow> = state
        .config
        .module_errors
        .iter()
        .map(|e| ModuleErrorRow {
            module_name: SharedString::from(&e.module_name),
            file_path: SharedString::from(&e.file_path),
            key_path: SharedString::from(&e.key_path),
            message: SharedString::from(&e.message),
        })
        .collect();
    window.set_config_module_errors(sync_rows(window.get_config_module_errors(), module_errors));

    let current_nodes = window.get_layout_nodes();
    let layout_nodes: Vec<LayoutNodeRow> = positioned_nodes
        .iter()
        .enumerate()
        .map(|(node_idx, n)| {
            let outputs: Vec<LayoutOutputRect> = n
                .outputs
                .iter()
                .map(|o| LayoutOutputRect {
                    x: o.x,
                    y: o.y,
                    width: o.width,
                    height: o.height,
                    primary: o.primary,
                })
                .collect();
            LayoutNodeRow {
                name: SharedString::from(&n.name),
                fingerprint: SharedString::from(&n.fingerprint),
                is_local: n.is_local,
                connected: n.connected,
                x: n.x,
                y: n.y,
                resolution_text: SharedString::from(&n.resolution_label),
                outputs: sync_rows(
                    current_nodes
                        .row_data(node_idx)
                        .map(|row| row.outputs)
                        .unwrap_or_default(),
                    outputs,
                ),
            }
        })
        .collect();
    window.set_layout_nodes(sync_rows(window.get_layout_nodes(), layout_nodes));

    let adjacencies: Vec<LayoutAdjacencyRow> = state
        .adjacencies
        .iter()
        .map(|a| LayoutAdjacencyRow {
            first: SharedString::from(&a.first),
            axis_label: SharedString::from(match a.axis {
                LayoutAxis::Horizontal => "left of",
                LayoutAxis::Vertical => "above",
                LayoutAxis::Unspecified => "linked",
            }),
            second: SharedString::from(&a.second),
        })
        .collect();
    window.set_layout_adjacencies(sync_rows(window.get_layout_adjacencies(), adjacencies));

    if let Some(pending) = &state.pending_pairing {
        window.set_has_pending_pairing(true);
        window.set_pending_peer_name(SharedString::from(&pending.peer_name));
        window.set_pending_addr(SharedString::from(&pending.addr));
        window.set_pending_code(SharedString::from(&pending.code));
        window.set_pending_replaces(SharedString::from(pending.replaces.join(", ")));
        show_and_focus_window(window);
    } else {
        window.set_has_pending_pairing(false);
    }
}

fn show_and_focus_window(window: &MainWindow) {
    let _ = window.show();
    window.window().set_minimized(false);
    let _ = window.window().with_winit_window(|winit_window| {
        winit_window.focus_window();
    });
}

fn sync_keymap_draft_fields(window: &MainWindow, ui: &KeymapUiState) {
    window.set_keymap_th_tap_key(SharedString::from(&ui.th_tap_key));
    window.set_keymap_th_hold_key(SharedString::from(&ui.th_hold_key));
    window.set_keymap_th_hold_layer(SharedString::from(&ui.th_hold_layer));
    window.set_keymap_th_ms(SharedString::from(&ui.th_ms));
    window.set_keymap_layer_target(SharedString::from(&ui.layer_target));
}

fn sync_keymap_to_window(window: &MainWindow, ui: &KeymapUiState) {
    let state = &ui.last_state;
    let preset = find_preset(&ui.presets, &ui.preset_id);

    let presets: Vec<KeymapPresetRow> = ui
        .presets
        .iter()
        .map(|p| KeymapPresetRow {
            id: SharedString::from(p.id.as_str()),
            name: SharedString::from(p.name.as_str()),
        })
        .collect();
    window.set_keymap_presets(sync_rows(window.get_keymap_presets(), presets));
    window.set_keymap_active_preset_id(SharedString::from(preset.id.as_str()));
    window.set_keymap_active_preset_name(SharedString::from(preset.name.as_str()));
    window.set_keymap_preset_width_u(preset.width_u);
    window.set_keymap_preset_height_u(preset.height_u);

    let local_label = if state.local_name.is_empty() {
        "Local (this PC)".to_string()
    } else {
        format!("Local ({})", state.local_name)
    };
    let mut scopes = Vec::with_capacity(1 + state.peers.len());
    scopes.push(KeymapScopeRow {
        id: SharedString::from("local"),
        label: SharedString::from(&local_label),
    });
    for peer in &state.peers {
        if peer.trusted {
            scopes.push(KeymapScopeRow {
                id: SharedString::from(RemapScope::Peer(peer.name.clone()).to_id()),
                label: SharedString::from(format!("To {}", peer.name)),
            });
        }
    }

    let effective_scope_row = scopes
        .iter()
        .find(|s| s.id.as_str() == ui.scope_id)
        .unwrap_or(&scopes[0]);
    let effective_scope_id = effective_scope_row.id.to_string();
    let effective_scope_label = effective_scope_row.label.to_string();
    let scope = RemapScope::from_id(&effective_scope_id);

    window.set_keymap_scopes(sync_rows(window.get_keymap_scopes(), scopes));
    window.set_keymap_active_scope_id(SharedString::from(&effective_scope_id));
    window.set_keymap_active_scope_label(SharedString::from(&effective_scope_label));

    // Layer bar model
    let named_layers = ui.merged_scope_layers(&effective_scope_id);
    let effective_layer: Option<&str> = ui
        .active_layer
        .as_deref()
        .filter(|name| named_layers.iter().any(|l| l == name));
    let mut layer_rows = Vec::with_capacity(1 + named_layers.len());
    layer_rows.push(KeymapLayerRow {
        id: SharedString::from(""),
        label: SharedString::from("Base"),
    });
    for layer_name in &named_layers {
        layer_rows.push(KeymapLayerRow {
            id: SharedString::from(layer_name.as_str()),
            label: SharedString::from(layer_name.as_str()),
        });
    }
    let named_layer_strings: Vec<SharedString> = named_layers
        .iter()
        .map(|l| SharedString::from(l.as_str()))
        .collect();
    window.set_keymap_layers(sync_rows(window.get_keymap_layers(), layer_rows));
    window.set_keymap_named_layers(sync_rows(
        window.get_keymap_named_layers(),
        named_layer_strings,
    ));
    window.set_keymap_active_layer_id(SharedString::from(effective_layer.unwrap_or("")));
    window.set_keymap_active_layer_label(SharedString::from(effective_layer.unwrap_or("Base")));

    let layer_actions = scope_layer_actions(&state.remap.rules, &scope, effective_layer);
    let mut scope_actions_count = scope_layer_actions(&state.remap.rules, &scope, None).len();
    for layer_name in &named_layers {
        scope_actions_count +=
            scope_layer_actions(&state.remap.rules, &scope, Some(layer_name.as_str())).len();
    }
    window.set_keymap_remapped_count(layer_actions.len() as i32);
    window.set_keymap_scope_actions_count(scope_actions_count as i32);
    window.set_keymap_total_rules_count(state.remap.rules.len() as i32);
    window.set_keymap_paused(state.remap.paused);

    let is_named_layer = effective_layer.is_some();
    let keys: Vec<KeyboardKey> = preset
        .keys
        .iter()
        .enumerate()
        .map(|(idx, k)| {
            let code_str = k.code.as_deref().unwrap_or("");
            let is_unbound = k.code.is_none();
            let action = if code_str.is_empty() {
                None
            } else {
                layer_actions.get(code_str)
            };
            let label = if !k.label.is_empty() {
                k.label.as_str()
            } else if !code_str.is_empty() {
                code_str
            } else {
                "?"
            };
            let (sub_label, highlighted, muted) = if is_unbound {
                (String::new(), false, true)
            } else if let Some(act) = action {
                (format_action_sub_label(act), true, false)
            } else if is_named_layer {
                ("▽".to_string(), false, true)
            } else {
                (String::new(), false, false)
            };
            KeyboardKey {
                id: SharedString::from(idx.to_string()),
                label: SharedString::from(label),
                sub_label: SharedString::from(sub_label),
                x: k.x,
                y: k.y,
                w: k.w,
                h: k.h,
                selected: ui.selected_slot == Some(idx),
                highlighted,
                muted,
            }
        })
        .collect();
    window.set_keymap_keys(sync_rows(window.get_keymap_keys(), keys));

    let selected_entry = ui
        .selected_slot
        .and_then(|idx| preset.keys.get(idx).map(|k| (idx, k)));
    let has_selected_slot = selected_entry.is_some();
    let selected_code = selected_entry
        .and_then(|(_, k)| k.code.as_deref())
        .unwrap_or("");
    let selected_label = match selected_entry {
        Some((idx, k)) => {
            if !k.label.is_empty() {
                k.label.clone()
            } else if let Some(code) = &k.code {
                code.clone()
            } else {
                format!("Key #{}", idx + 1)
            }
        }
        None => String::new(),
    };
    let selected_action = if selected_code.is_empty() {
        None
    } else {
        layer_actions.get(selected_code)
    };
    let selected_action_summary = selected_action.map(format_action_badge).unwrap_or_default();
    let selected_has_base_override = selected_entry
        .is_some_and(|(idx, _)| has_base_key_override(&ui.base_key_overrides, &preset.id, idx));

    let learning_base_key = has_selected_slot && ui.capture_target == CaptureTarget::LearnBaseKey;
    let capturing = !selected_code.is_empty()
        && matches!(
            ui.capture_target,
            CaptureTarget::RemapTarget
                | CaptureTarget::TapHoldTapKey
                | CaptureTarget::TapHoldHoldKey
        );
    let capture_prompt = match ui.capture_target {
        CaptureTarget::RemapTarget => {
            format!("Press any key to assign as target for {selected_code} (Esc cancels)...")
        }
        CaptureTarget::TapHoldTapKey => "Press any key to set Tap Key (Esc cancels)...".to_string(),
        CaptureTarget::TapHoldHoldKey => {
            "Press any key to set Hold Key (Esc cancels)...".to_string()
        }
        _ => String::new(),
    };

    window.set_keymap_has_selected_slot(has_selected_slot);
    window.set_keymap_selected_key_code(SharedString::from(selected_code));
    window.set_keymap_selected_key_label(SharedString::from(&selected_label));
    window.set_keymap_selected_action_summary(SharedString::from(&selected_action_summary));
    window.set_keymap_selected_has_action(selected_action.is_some());
    window.set_keymap_selected_has_base_override(selected_has_base_override);
    window.set_keymap_learning_base_key(learning_base_key);
    window.set_keymap_capturing(capturing);
    window.set_keymap_capture_prompt(SharedString::from(&capture_prompt));
    window.set_keymap_action_mode(SharedString::from(&ui.action_mode));
    window.set_keymap_th_hold_kind(SharedString::from(&ui.th_hold_kind));
    window.set_keymap_th_picker_field(SharedString::from(&ui.th_picker_field));

    let current_picker_code = match ui.action_mode.as_str() {
        "remap" => match selected_action {
            Some(GuiKeyAction::Remap { to_key }) => to_key.as_str(),
            _ => "",
        },
        "tap-hold" => {
            if ui.th_picker_field == "tap" {
                ui.th_tap_key.as_str()
            } else {
                ui.th_hold_key.as_str()
            }
        }
        _ => "",
    };
    let filtered_targets: Vec<TargetKeyRow> = filter_target_keys(&ui.target_filter)
        .into_iter()
        .map(|entry| TargetKeyRow {
            code: SharedString::from(entry.code),
            label: SharedString::from(entry.label),
            is_current: !current_picker_code.is_empty() && current_picker_code == entry.code,
        })
        .collect();
    window.set_keymap_target_keys(sync_rows(window.get_keymap_target_keys(), filtered_targets));

    let status_text = ui
        .local_status
        .as_deref()
        .unwrap_or(state.remap.status_text.as_str());
    let error_text = ui
        .local_error
        .as_deref()
        .unwrap_or(state.remap.error_text.as_str());
    window.set_keymap_rules_path(SharedString::from(&state.remap.rules_path));
    window.set_keymap_status_text(SharedString::from(status_text));
    window.set_keymap_error_text(SharedString::from(error_text));
}

/// Resolves a curated built-in Tabler icon slug against [`OverlayIcons`].
fn resolve_slint_icon(icons: &OverlayIcons<'_>, slug: Option<&str>) -> Option<slint::Image> {
    let img = match slug? {
        "adjustments" => icons.get_adjustments(),
        "arrow-back" => icons.get_arrow_back(),
        "arrow-forward" => icons.get_arrow_forward(),
        "arrows-maximize" => icons.get_arrows_maximize(),
        "bolt" => icons.get_bolt(),
        "browser" => icons.get_browser(),
        "camera" => icons.get_camera(),
        "check" => icons.get_check(),
        "clipboard" => icons.get_clipboard(),
        "code" => icons.get_code(),
        "copy" => icons.get_copy(),
        "device-desktop" => icons.get_device_desktop(),
        "eye" => icons.get_eye(),
        "eye-off" => icons.get_eye_off(),
        "file" => icons.get_file(),
        "flame" => icons.get_flame(),
        "folder" => icons.get_folder(),
        "home" => icons.get_home(),
        "keyboard" => icons.get_keyboard(),
        "layout-grid" => icons.get_layout_grid(),
        "lock" => icons.get_lock(),
        "lock-open" => icons.get_lock_open(),
        "microphone" => icons.get_microphone(),
        "microphone-off" => icons.get_microphone_off(),
        "minus" => icons.get_minus(),
        "moon" => icons.get_moon(),
        "music" => icons.get_music(),
        "pin" => icons.get_pin(),
        "player-pause" => icons.get_player_pause(),
        "player-play" => icons.get_player_play(),
        "player-track-next" => icons.get_player_track_next(),
        "player-track-prev" => icons.get_player_track_prev(),
        "plus" => icons.get_plus(),
        "power" => icons.get_power(),
        "refresh" => icons.get_refresh(),
        "restore" => icons.get_restore(),
        "scissors" => icons.get_scissors(),
        "search" => icons.get_search(),
        "settings" => icons.get_settings(),
        "star" => icons.get_star(),
        "sun" => icons.get_sun(),
        "terminal" => icons.get_terminal(),
        "toggle-left" => icons.get_toggle_left(),
        "users" => icons.get_users(),
        "volume" => icons.get_volume(),
        "volume-off" => icons.get_volume_off(),
        "x" => icons.get_x(),
        _ => return None,
    };
    Some(img)
}

fn sync_overlay_editor_to_window(
    window: &MainWindow,
    editor: &OverlayEditorState,
    known_peers: &[String],
    sync_text_inputs: bool,
) {
    let icons = window.global::<OverlayIcons>();
    let count = editor.overlays.len();
    let summary = if count == 1 {
        "1 overlay configured".to_string()
    } else {
        format!("{count} overlays configured")
    };
    window.set_overlay_summary_text(SharedString::from(summary));
    window.set_ov_ed_dirty(editor.dirty);
    window.set_ov_ed_status_message(SharedString::from(&editor.status_message));
    window.set_ov_ed_error_message(SharedString::from(&editor.error_message));

    let options: Vec<SharedString> = editor
        .overlays
        .iter()
        .map(|ov| SharedString::from(ov.selector_label()))
        .collect();
    window.set_ov_ed_overlay_options(sync_rows(window.get_ov_ed_overlay_options(), options));
    window.set_ov_ed_selected_overlay_index(editor.selected_overlay as i32);

    let overlay_ids: Vec<SharedString> = editor
        .overlays
        .iter()
        .filter(|o| !o.id.trim().is_empty())
        .map(|o| SharedString::from(&o.id))
        .collect();
    window.set_ov_ed_overlay_id_options(sync_rows(
        window.get_ov_ed_overlay_id_options(),
        overlay_ids,
    ));

    let peer_strings: Vec<SharedString> = known_peers.iter().map(SharedString::from).collect();
    window.set_ov_ed_known_peers(sync_rows(window.get_ov_ed_known_peers(), peer_strings));

    if let Some(ov) = editor.current_overlay() {
        window.set_ov_ed_has_selected_overlay(true);

        let current_sections = window.get_ov_ed_selected_sections();
        let sections: Vec<OverlayCanvasSectionRow> = ov
            .sections
            .iter()
            .enumerate()
            .map(|(sec_idx, sec)| {
                let items: Vec<OverlayCanvasItemRow> = sec
                    .items
                    .iter()
                    .map(|item| {
                        let parsed = parse_item_action(&item.action);
                        let icon_slug = resolve_item_icon_slug(&item.icon, &item.action);
                        let resolved_img = resolve_slint_icon(&icons, icon_slug.as_deref());
                        OverlayCanvasItemRow {
                            label: SharedString::from(&item.label),
                            subtitle: SharedString::from(&item.subtitle),
                            action_badge: SharedString::from(format_overlay_action_badge(
                                &item.action,
                            )),
                            action_kind: SharedString::from(parsed.kind.as_str()),
                            is_dynamic: is_dynamic_action(&item.action),
                            has_icon: resolved_img.is_some(),
                            icon: resolved_img.unwrap_or_default(),
                        }
                    })
                    .collect();
                OverlayCanvasSectionRow {
                    title: SharedString::from(&sec.title),
                    items: sync_rows(
                        current_sections
                            .row_data(sec_idx)
                            .map(|row| row.items)
                            .unwrap_or_default(),
                        items,
                    ),
                    expanded: !editor.is_section_collapsed(sec_idx),
                }
            })
            .collect();
        window
            .set_ov_ed_selected_sections(sync_rows(window.get_ov_ed_selected_sections(), sections));

        window.set_ov_ed_selected_overlay_enabled(ov.enabled);
        window.set_ov_ed_selected_overlay_mode(SharedString::from(&ov.mode));
        window.set_ov_ed_selected_overlay_style(SharedString::from(&ov.style));
        window.set_ov_ed_selected_overlay_columns(SharedString::from(ov.columns.to_string()));
        window.set_ov_ed_selected_overlay_anchor_label(SharedString::from(anchor_display_label(
            &ov.anchor,
        )));
        window.set_ov_ed_selected_overlay_grid_resize_mode_label(SharedString::from(
            grid_resize_mode_display_label(&ov.grid_resize_mode),
        ));
        window.set_ov_ed_selected_overlay_grid_tile_display_label(SharedString::from(
            grid_tile_display_label(&ov.grid_tile_display),
        ));
        window.set_ov_ed_selected_overlay_grid_tile_width(ov.grid_tile_width as f32);
        window.set_ov_ed_selected_overlay_grid_tile_height(ov.grid_tile_height as f32);
        window.set_ov_ed_selected_overlay_grid_locked(ov.grid_locked);
        window.set_ov_ed_selected_overlay_radial_center_radius(ov.radial_center_radius as f32);
        window.set_ov_ed_selected_overlay_radial_inner_radius(ov.radial_inner_radius as f32);
        window.set_ov_ed_selected_overlay_radial_outer_radius(ov.radial_outer_radius as f32);
        window.set_ov_ed_selected_overlay_radial_sector_gap(ov.radial_sector_gap as f32);
        window.set_ov_ed_selected_overlay_pie_center_radius(ov.pie_center_radius as f32);
        window.set_ov_ed_selected_overlay_pie_orbit_radius(ov.pie_orbit_radius as f32);
        window.set_ov_ed_selected_overlay_pie_item_width(ov.pie_item_width as f32);
        window.set_ov_ed_selected_overlay_pie_item_gap(ov.pie_item_gap as f32);

        if sync_text_inputs {
            window.set_ov_ed_selected_overlay_name(SharedString::from(&ov.name));
            window.set_ov_ed_selected_overlay_id(SharedString::from(&ov.id));
            window.set_ov_ed_selected_overlay_hotkey(SharedString::from(&ov.hotkey));
            window.set_ov_ed_selected_overlay_margin(SharedString::from(ov.margin.to_string()));
        }
    } else {
        window.set_ov_ed_has_selected_overlay(false);
        window.set_ov_ed_selected_sections(sync_rows(
            window.get_ov_ed_selected_sections(),
            Vec::new(),
        ));
    }

    let selected_section = match editor.selection {
        Some(OverlaySelection::Section(sec_idx)) => editor
            .current_overlay()
            .and_then(|ov| ov.sections.get(sec_idx))
            .map(|sec| (sec_idx, sec)),
        _ => None,
    };
    if let Some((sec_idx, sec)) = selected_section {
        window.set_ov_ed_selected_section(sec_idx as i32);
        if sync_text_inputs {
            window.set_ov_ed_selected_section_title(SharedString::from(&sec.title));
        }
    } else {
        window.set_ov_ed_selected_section(-1);
    }

    if let (Some(OverlaySelection::Item(sec_idx, item_idx)), Some(item)) =
        (editor.selection, editor.current_item())
    {
        let parsed = parse_item_action(&item.action);
        window.set_ov_ed_has_selected_item(true);
        window.set_ov_ed_selected_item_section(sec_idx as i32);
        window.set_ov_ed_selected_item_index(item_idx as i32);
        window.set_ov_ed_selected_item_action_kind(SharedString::from(parsed.kind.as_str()));
        window
            .set_ov_ed_selected_item_action_label(SharedString::from(parsed.kind.display_label()));
        window
            .set_ov_ed_selected_item_icon_label(SharedString::from(icon_display_label(&item.icon)));
        let chord_display = if parsed.keys.is_empty() {
            "(No keys)".to_string()
        } else {
            parsed.keys.join(" + ")
        };
        window.set_ov_ed_selected_item_chord_display(SharedString::from(chord_display));

        if sync_text_inputs {
            window.set_ov_ed_selected_item_label(SharedString::from(&item.label));
            window.set_ov_ed_selected_item_subtitle(SharedString::from(&item.subtitle));
            window.set_ov_ed_selected_item_peer(SharedString::from(&parsed.peer));
            window.set_ov_ed_selected_item_overlay_id(SharedString::from(&parsed.overlay_id));
            window.set_ov_ed_selected_item_display(SharedString::from(&parsed.display));
        }
    } else {
        window.set_ov_ed_has_selected_item(false);
        window.set_ov_ed_selected_item_section(-1);
        window.set_ov_ed_selected_item_index(-1);
    }
}

fn wire_overlay_editor_callbacks(
    window: &MainWindow,
    router_tx: &mpsc::Sender<GuiCommand>,
    overlay_editor: &Arc<Mutex<OverlayEditorState>>,
    known_peers_cache: &Arc<Mutex<Vec<String>>>,
    applied_overlay_ctmt: &Arc<Mutex<String>>,
) {
    let chord_options: Vec<SharedString> = TARGET_KEYS
        .iter()
        .map(|k| SharedString::from(format!("{} ({})", k.code, k.label)))
        .collect();
    window.set_ov_ed_chord_key_options(sync_rows(
        window.get_ov_ed_chord_key_options(),
        chord_options,
    ));

    let mut icon_options: Vec<SharedString> = Vec::with_capacity(BUILTIN_ICONS.len() + 2);
    icon_options.push(SharedString::from("Auto"));
    icon_options.push(SharedString::from("None"));
    for slug in BUILTIN_ICONS {
        icon_options.push(SharedString::from(*slug));
    }
    window.set_ov_ed_icon_options(sync_rows(window.get_ov_ed_icon_options(), icon_options));

    let sync_now = |weak: &slint::Weak<MainWindow>,
                    ed: &Arc<Mutex<OverlayEditorState>>,
                    peers: &Arc<Mutex<Vec<String>>>,
                    sync_text: bool| {
        let snap = ed.lock().ok().map(|g| g.clone());
        let peer_list = peers.lock().ok().map(|g| g.clone()).unwrap_or_default();
        if let (Some(w), Some(s)) = (weak.upgrade(), snap) {
            sync_overlay_editor_to_window(&w, &s, &peer_list, sync_text);
        }
    };

    // The Modules page switch: saves the applied config with only `enabled`
    // changed, leaving any unsaved editor edits where they are.
    {
        let tx = router_tx.clone();
        let ed = Arc::clone(overlay_editor);
        let applied = Arc::clone(applied_overlay_ctmt);
        let weak = window.as_weak();
        window.on_toggle_overlay_module_enabled(move |enabled| {
            let applied_ctmt = applied.lock().map(|g| g.clone()).unwrap_or_default();
            match OverlayEditorState::render_applied_with_module_enabled(&applied_ctmt, enabled) {
                Ok(raw_cotomet) => {
                    if let Ok(mut guard) = ed.lock() {
                        guard.mirror_applied_module_enabled(enabled);
                    }
                    let _ = tx.send(GuiCommand::SetModuleConfig {
                        module_name: "overlay".to_string(),
                        raw_cotomet,
                    });
                }
                Err(err) => {
                    if let Some(window) = weak.upgrade() {
                        window.set_overlay_enabled_input(!enabled);
                        window.set_overlay_error_text(SharedString::from(err));
                    }
                }
            }
        });
    }

    {
        let tx = router_tx.clone();
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_save_overlays(move || {
            let to_send = if let Ok(mut guard) = ed.lock() {
                match guard.render_overlay_module_cotomet(None) {
                    Ok(raw_cotomet) => {
                        guard.dirty = false;
                        guard.error_message.clear();
                        guard.status_message = "Saved overlay configuration.".to_string();
                        Some(raw_cotomet)
                    }
                    Err(err) => {
                        guard.error_message = err;
                        None
                    }
                }
            } else {
                None
            };
            sync_now(&weak, &ed, &peers, false);
            if let Some(raw_cotomet) = to_send {
                let _ = tx.send(GuiCommand::SetModuleConfig {
                    module_name: "overlay".to_string(),
                    raw_cotomet,
                });
            }
        });
    }

    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_select_overlay(move |idx| {
            if let Ok(mut guard) = ed.lock() {
                guard.select_overlay(idx.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_add_popup_overlay(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.add_popup_overlay();
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_add_pinned_overlay(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.add_pinned_overlay();
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_duplicate_selected_overlay(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.duplicate_selected_overlay();
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_delete_selected_overlay(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.delete_selected_overlay();
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_add_section(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.add_section();
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let weak = window.as_weak();
        window.on_ov_ed_rename_section(move |sec_idx, title| {
            let dirty_and_msgs = if let Ok(mut guard) = ed.lock() {
                guard.rename_section(sec_idx.max(0) as usize, title.to_string());
                Some((
                    guard.dirty,
                    guard.status_message.clone(),
                    guard.error_message.clone(),
                ))
            } else {
                None
            };
            if let (Some(w), Some((dirty, status, err))) = (weak.upgrade(), dirty_and_msgs) {
                w.set_ov_ed_dirty(dirty);
                w.set_ov_ed_status_message(SharedString::from(status));
                w.set_ov_ed_error_message(SharedString::from(err));
            }
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_move_section(move |from, to| {
            if let Ok(mut guard) = ed.lock() {
                guard.move_section(from.max(0) as usize, to.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_select_section(move |sec_idx| {
            if let Ok(mut guard) = ed.lock() {
                guard.select_section(sec_idx.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        // The section's own DisclosureButton already shows the new state;
        // only the editor needs to remember it for the next rebuild.
        let ed = Arc::clone(overlay_editor);
        window.on_ov_ed_set_section_expanded(move |sec_idx, expanded| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_section_expanded(sec_idx.max(0) as usize, expanded);
            }
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_delete_section(move |sec_idx| {
            if let Ok(mut guard) = ed.lock() {
                guard.delete_section(sec_idx.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_add_item(move |sec_idx| {
            let network_capable = weak
                .upgrade()
                .map(|w| w.get_network_capable())
                .unwrap_or(false);
            let default_action = if network_capable {
                "home"
            } else {
                "toggle_remap"
            };
            if let Ok(mut guard) = ed.lock() {
                guard.add_item_with_default_action(sec_idx.max(0) as usize, default_action);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_select_item(move |sec_idx, item_idx| {
            if let Ok(mut guard) = ed.lock() {
                guard.select_item(sec_idx.max(0) as usize, item_idx.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_move_item(move |from_sec, from_item, to_sec, to_item| {
            if let Ok(mut guard) = ed.lock() {
                guard.move_item(
                    from_sec.max(0) as usize,
                    from_item.max(0) as usize,
                    to_sec.max(0) as usize,
                    to_item.max(0) as usize,
                );
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_delete_item(move |sec_idx, item_idx| {
            if let Ok(mut guard) = ed.lock() {
                guard.delete_item(sec_idx.max(0) as usize, item_idx.max(0) as usize);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }

    // Overlay inspector callbacks
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_name(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_name(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_id(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_id(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_enabled(move |enabled| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_enabled(enabled);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_mode(move |mode| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_mode(mode.as_str());
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_style(move |style| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_style(style.as_str());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_hotkey(move |hotkey| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_hotkey(hotkey.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_columns(move |cols| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_columns(cols.max(1) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_anchor_index(move |idx| {
            if let Some(&anchor) = ANCHOR_VALUES.get(idx.max(0) as usize)
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_overlay_anchor(anchor);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_margin(move |raw| {
            if let Ok(val) = raw.trim().parse::<u32>()
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_overlay_margin(val);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_grid_resize_mode_index(move |idx| {
            if let Some(&mode) = GRID_RESIZE_MODE_VALUES.get(idx.max(0) as usize)
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_overlay_grid_resize_mode(mode);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_grid_tile_display_index(move |idx| {
            if let Some(&display) = GRID_TILE_DISPLAY_VALUES.get(idx.max(0) as usize)
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_overlay_grid_tile_display(display);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_grid_tile_width(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_grid_tile_width(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_grid_tile_height(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_grid_tile_height(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_grid_locked(move |locked| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_grid_locked(locked);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_radial_center_radius(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_radial_center_radius(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_radial_inner_radius(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_radial_inner_radius(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_radial_outer_radius(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_radial_outer_radius(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_radial_sector_gap(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_radial_sector_gap(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_pie_center_radius(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_pie_center_radius(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_pie_orbit_radius(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_pie_orbit_radius(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_pie_item_width(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_pie_item_width(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_overlay_pie_item_gap(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_overlay_pie_item_gap(val.round().max(0.0) as u32);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }

    // Item inspector callbacks
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_action_kind_index(move |idx| {
            let network_capable = weak
                .upgrade()
                .map(|w| w.get_network_capable())
                .unwrap_or(false);
            let kind = if network_capable {
                match idx {
                    0 => ActionKind::ReturnHome,
                    1 => ActionKind::OnlinePeers,
                    2 => ActionKind::GoToPeer,
                    3 => ActionKind::ToggleRemap,
                    4 => ActionKind::ToggleOverlay,
                    5 => ActionKind::SendKeys,
                    6 => ActionKind::TogglePointerMode,
                    7 => ActionKind::NextDisplay,
                    8 => ActionKind::PreviousDisplay,
                    9 => ActionKind::ToggleAllDisplays,
                    _ => ActionKind::TabletDisplay,
                }
            } else {
                match idx {
                    0 => ActionKind::ToggleRemap,
                    1 => ActionKind::ToggleOverlay,
                    2 => ActionKind::SendKeys,
                    3 => ActionKind::TogglePointerMode,
                    4 => ActionKind::NextDisplay,
                    5 => ActionKind::PreviousDisplay,
                    6 => ActionKind::ToggleAllDisplays,
                    _ => ActionKind::TabletDisplay,
                }
            };
            let first_peer = peers.lock().ok().and_then(|p| p.first().cloned());
            if let Ok(mut guard) = ed.lock() {
                let default_overlay_id = guard
                    .overlays
                    .iter()
                    .find(|o| o.mode == "pinned" && !o.id.trim().is_empty())
                    .or_else(|| guard.overlays.iter().find(|o| !o.id.trim().is_empty()))
                    .map(|o| o.id.clone());
                guard.set_item_action_kind(
                    kind,
                    first_peer.as_deref(),
                    default_overlay_id.as_deref(),
                );
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_icon_index(move |idx| {
            if let Some(icon) = icon_value_from_index(idx.max(0) as usize)
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_item_icon(icon);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_label(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_item_label(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_subtitle(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_item_subtitle(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_select_item_peer_index(move |idx| {
            let chosen = peers
                .lock()
                .ok()
                .and_then(|p| p.get(idx.max(0) as usize).cloned());
            if let Some(peer) = chosen
                && let Ok(mut guard) = ed.lock()
            {
                guard.set_item_peer(peer);
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_peer(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_item_peer(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_select_item_overlay_id_index(move |idx| {
            if let Ok(mut guard) = ed.lock() {
                let chosen = guard
                    .overlays
                    .iter()
                    .filter(|o| !o.id.trim().is_empty())
                    .nth(idx.max(0) as usize)
                    .map(|o| o.id.clone());
                if let Some(overlay_id) = chosen {
                    guard.set_item_overlay_id(overlay_id);
                }
            }
            sync_now(&weak, &ed, &peers, true);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_overlay_id(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_item_overlay_id(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_set_item_display(move |val| {
            if let Ok(mut guard) = ed.lock() {
                guard.set_item_display(val.to_string());
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_append_item_chord_key_index(move |idx| {
            if let Some(entry) = TARGET_KEYS.get(idx.max(0) as usize)
                && let Ok(mut guard) = ed.lock()
            {
                guard.append_item_chord_key(entry.code);
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_remove_last_item_chord_key(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.remove_last_item_chord_key();
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
    {
        let ed = Arc::clone(overlay_editor);
        let peers = Arc::clone(known_peers_cache);
        let weak = window.as_weak();
        window.on_ov_ed_clear_item_chord_keys(move || {
            if let Ok(mut guard) = ed.lock() {
                guard.clear_item_chord_keys();
            }
            sync_now(&weak, &ed, &peers, false);
        });
    }
}

fn main() -> Result<(), slint::PlatformError> {
    log::init();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        gui_warn!("panic: {info}");
        prev_hook(info);
    }));

    let res = run_gui();
    if let Err(ref err) = res {
        gui_warn!("fatal error: {err}");
    }
    res
}

fn run_gui() -> Result<(), slint::PlatformError> {
    let cli = parse_cli_args(std::env::args());

    let window = MainWindow::new()?;
    theme::apply_system(&window);
    let _theme_watch = theme::follow_system(&window);
    let window_weak = window.as_weak();

    let (ipc_tx, ipc_rx) = mpsc::channel::<GuiCommand>();
    let (router_tx, router_rx) = mpsc::channel::<GuiCommand>();
    let pending_pairing_id: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let layout_nodes_cache: Arc<Mutex<Vec<PositionedNode>>> = Arc::new(Mutex::new(Vec::new()));
    let overlay_editor: Arc<Mutex<OverlayEditorState>> =
        Arc::new(Mutex::new(OverlayEditorState::default()));
    let pending_open_overlay: Arc<Mutex<Option<String>>> =
        Arc::new(Mutex::new(cli.open_overlay.clone()));
    let known_peers_cache: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let applied_overlay_ctmt: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let keymap_ui: Arc<Mutex<KeymapUiState>> = Arc::new(Mutex::new(KeymapUiState::default()));

    if let Ok(guard) = keymap_ui.lock() {
        sync_keymap_to_window(&window, &guard);
        sync_keymap_draft_fields(&window, &guard);
    }
    if let Ok(mut guard) = overlay_editor.lock() {
        if let Some(target_id) = cli.open_overlay.as_deref() {
            guard.select_overlay_by_id(target_id);
        }
        sync_overlay_editor_to_window(&window, &guard, &[], true);
    }
    if cli.open_overlay.is_some() {
        window.set_active_tab(overlays_tab_index(window.get_network_capable()));
    }

    let _instance_guard = match single_instance::acquire(
        router_tx.clone(),
        cli.open_overlay.as_deref(),
        Box::new(|| {}),
    ) {
        Some(guard) => guard,
        None => {
            gui_info!("another omniput-gui instance is already running; exiting");
            return Ok(());
        }
    };

    let tray = tray::spawn_tray(router_tx.clone(), Box::new(|| {}));
    let router_ipc = ipc_tx.clone();
    let router_weak = window_weak.clone();
    let router_tray = tray.clone();
    let router_overlay_editor = Arc::clone(&overlay_editor);
    let router_pending_open_overlay = Arc::clone(&pending_open_overlay);
    let router_known_peers = Arc::clone(&known_peers_cache);
    std::thread::Builder::new()
        .name("omniput-gui-cmd-router".into())
        .spawn(move || {
            while let Ok(cmd) = router_rx.recv() {
                match cmd {
                    GuiCommand::ShowWindow => {
                        let weak = router_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                theme::apply_system(&w);
                                show_and_focus_window(&w);
                            }
                        });
                    }
                    GuiCommand::OpenOverlaySettings(overlay_id) => {
                        let snapshot = if let Ok(mut guard) = router_overlay_editor.lock() {
                            if guard.select_overlay_by_id(&overlay_id) {
                                if let Ok(mut pending) = router_pending_open_overlay.lock() {
                                    *pending = None;
                                }
                            } else if let Ok(mut pending) = router_pending_open_overlay.lock() {
                                *pending = Some(overlay_id);
                            }
                            Some(guard.clone())
                        } else {
                            None
                        };
                        let peers = router_known_peers
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        let weak = router_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_active_tab(overlays_tab_index(w.get_network_capable()));
                                if let Some(snap) = snapshot.as_ref() {
                                    sync_overlay_editor_to_window(&w, snap, &peers, true);
                                }
                                theme::apply_system(&w);
                                show_and_focus_window(&w);
                            }
                        });
                    }
                    GuiCommand::StartDaemon | GuiCommand::StopDaemon => {
                        let action = if matches!(cmd, GuiCommand::StartDaemon) {
                            service_ctl::DaemonAction::Start
                        } else {
                            service_ctl::DaemonAction::Stop
                        };
                        let tray_for_err = router_tray.clone();
                        let _ = std::thread::Builder::new()
                            .name("omniput-gui-svc-ctl".into())
                            .spawn(move || {
                                if let Err(err) = service_ctl::run_daemon_action(action) {
                                    gui_warn!("service action failed: {err}");
                                    notify::dispatch(
                                        &GuiNotification {
                                            title: "omniput: Service Action Failed".to_string(),
                                            body: err,
                                            urgent: false,
                                        },
                                        &tray_for_err,
                                    );
                                }
                            });
                    }
                    GuiCommand::Quit => {
                        let _ = router_ipc.send(GuiCommand::Quit);
                        let _ = slint::invoke_from_event_loop(|| {
                            let _ = slint::quit_event_loop();
                        });
                        break;
                    }
                    other => {
                        let _ = router_ipc.send(other);
                    }
                }
            }
        })
        .expect("failed to spawn command router thread");

    // Wire UI callbacks
    {
        let tx = router_tx.clone();
        window.on_return_home(move || {
            let _ = tx.send(GuiCommand::ReturnHome);
        });
    }
    {
        let tx = router_tx.clone();
        window.on_go_peer(move |fp| {
            let _ = tx.send(GuiCommand::GoPeer(fp.to_string()));
        });
    }
    {
        let tx = router_tx.clone();
        window.on_accept_pairing(move || {
            let _ = tx.send(GuiCommand::AcceptPairing);
        });
    }
    {
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_start_pairing(move |target| {
            let trimmed = target.trim().to_string();
            if !trimmed.is_empty() {
                let _ = tx.send(GuiCommand::StartPairing(trimmed));
                if let Some(w) = weak.upgrade() {
                    w.set_pair_target_input(SharedString::new());
                }
            }
        });
    }
    {
        let tx = router_tx.clone();
        let pending = Arc::clone(&pending_pairing_id);
        window.on_respond_pairing(move |accept| {
            if let Ok(guard) = pending.lock()
                && let Some(pairing_id) = *guard
            {
                let _ = tx.send(GuiCommand::RespondPairing { pairing_id, accept });
            }
        });
    }
    {
        let tx = router_tx.clone();
        window.on_remove_peer(move |fp| {
            let _ = tx.send(GuiCommand::RemovePeer(fp.to_string()));
        });
    }
    {
        let tx = router_tx.clone();
        window.on_refresh(move || {
            let _ = tx.send(GuiCommand::Refresh);
        });
    }
    {
        let cache = Arc::clone(&layout_nodes_cache);
        let weak = window.as_weak();
        window.on_layout_drag_moved(move |idx, x, y| {
            let hint = if let Ok(nodes) = cache.lock()
                && let Some(inferred) = infer_drop_relation(&nodes, idx as usize, x, y)
            {
                inferred.description()
            } else {
                "Drop closer to another PC to snap its edge.".to_string()
            };
            if let Some(w) = weak.upgrade() {
                w.set_layout_drag_hint(SharedString::from(hint));
            }
        });
    }
    {
        let cache = Arc::clone(&layout_nodes_cache);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_layout_drag_dropped(move |idx, x, y| {
            let maybe_inferred = cache
                .lock()
                .ok()
                .and_then(|nodes| infer_drop_relation(&nodes, idx as usize, x, y));
            if let Some(inferred) = maybe_inferred {
                if let Some(w) = weak.upgrade() {
                    w.set_layout_drag_hint(SharedString::from(format!(
                        "Applying: {}",
                        inferred.description()
                    )));
                }
                let _ = tx.send(GuiCommand::SetLayout {
                    subject: inferred.subject,
                    relation: inferred.relation,
                    anchor: inferred.anchor,
                });
            } else if let Some(w) = weak.upgrade() {
                w.set_layout_drag_hint(SharedString::from(
                    "Drag any PC near another PC to place it, or enter names below.",
                ));
            }
        });
    }
    {
        let tx = router_tx.clone();
        window.on_set_layout_relation(move |subject, rel, anchor| {
            let relation = match rel.as_str() {
                "left-of" => LayoutRelation::LeftOf,
                "right-of" => LayoutRelation::RightOf,
                "above" => LayoutRelation::Above,
                "below" => LayoutRelation::Below,
                _ => return,
            };
            let s = subject.trim().to_string();
            let a = anchor.trim().to_string();
            if !s.is_empty() && !a.is_empty() {
                let _ = tx.send(GuiCommand::SetLayout {
                    subject: s,
                    relation,
                    anchor: a,
                });
            }
        });
    }
    wire_overlay_editor_callbacks(
        &window,
        &router_tx,
        &overlay_editor,
        &known_peers_cache,
        &applied_overlay_ctmt,
    );
    {
        let tx = router_tx.clone();
        window.on_save_audio_config(move |enabled, listen, send| {
            let raw_cotomet = format!("(enabled: {enabled}, listen: {listen}, send: {send})");
            let _ = tx.send(GuiCommand::SetModuleConfig {
                module_name: "audio".to_string(),
                raw_cotomet,
            });
        });
    }
    {
        let tx = router_tx.clone();
        window.on_ref_action(move |action| {
            let act = match action.as_str() {
                "pin-clipboard" => state::RefBoardAction::PinClipboard,
                "pick-files" => state::RefBoardAction::PickFiles,
                "pick-folder" => state::RefBoardAction::PickFolder,
                "toggle-all" => state::RefBoardAction::ToggleAll,
                _ => return,
            };
            let _ = tx.send(GuiCommand::RefBoard(act));
        });
    }
    {
        let tx = router_tx.clone();
        window.on_drop_action(move |action| {
            let act = match action.as_str() {
                "open" => state::DropAction::OpenZone,
                "pick-send" => state::DropAction::PickAndSend,
                _ => return,
            };
            let _ = tx.send(GuiCommand::Drop(act));
        });
    }
    {
        let tx = router_tx.clone();
        let latest = Arc::clone(&keymap_ui);
        window.on_save_drop_config(move |enabled, auto_send, edge_trigger| {
            let summary = latest
                .lock()
                .map(|s| s.last_state.drop_config.clone())
                .unwrap_or_default();
            let _ = tx.send(GuiCommand::SetModuleConfig {
                module_name: "drop".to_string(),
                raw_cotomet: summary.render_body(enabled, auto_send, edge_trigger.as_str()),
            });
        });
    }
    {
        window.on_toggle_tablet_pointer_mode(move || {
            #[cfg(target_os = "linux")]
            {
                let sock = omniput_ipc::control::runtime_socket_path("omniput-tablet.sock");
                let _ = omniput_ipc::control::send_unix_command(
                    &sock,
                    "toggle_pointer_mode",
                    std::time::Duration::from_millis(50),
                );
            }
        });
    }
    {
        let tx = router_tx.clone();
        let latest = Arc::clone(&keymap_ui);
        window.on_save_tablet_config(move |enabled, pointer_mode| {
            let summary = latest
                .lock()
                .map(|s| s.last_state.tablet_config.clone())
                .unwrap_or_default();
            let _ = tx.send(GuiCommand::SetModuleConfig {
                module_name: "tablet".to_string(),
                raw_cotomet: summary.render_body(enabled, pointer_mode.as_str()),
            });
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_preset(move |preset_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.preset_id = preset_id.to_string();
                guard.selected_slot = None;
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_reload_keyboards(move || {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                let rules_path = guard.last_state.remap.rules_path.clone();
                guard.reload_presets(&rules_path);
                guard.capture_target = CaptureTarget::None;
                guard.local_error = None;
                guard.local_status = Some(format!(
                    "Reloaded {} keyboard layout(s).",
                    guard.presets.len()
                ));
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_scope(move |scope_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.scope_id = scope_id.to_string();
                guard.active_layer = None;
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                guard.populate_draft_from_selected();
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        window.on_keymap_toggle_paused(move || {
            let next_paused = ui
                .lock()
                .map(|g| !g.last_state.remap.paused)
                .unwrap_or(false);
            let _ = tx.send(GuiCommand::SetRemapPaused(next_paused));
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_layer(move |layer_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.active_layer = if layer_id.is_empty() {
                    None
                } else {
                    Some(layer_id.to_string())
                };
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                guard.populate_draft_from_selected();
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_add_layer(move |raw_name| {
            let (added, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                match validate_layer_name(raw_name.as_str()) {
                    Ok(name) => {
                        let scope_id = guard.scope_id.clone();
                        guard
                            .draft_layers
                            .entry(scope_id)
                            .or_default()
                            .insert(name.clone());
                        guard.active_layer = Some(name.clone());
                        guard.local_error = None;
                        guard.local_status = Some(format!("Switched to layer `{name}`."));
                        guard.populate_draft_from_selected();
                        (true, Some(guard.clone()))
                    }
                    Err(msg) => {
                        guard.local_error = Some(msg.to_string());
                        (false, Some(guard.clone()))
                    }
                }
            } else {
                (false, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                if added {
                    w.set_keymap_new_layer_name(SharedString::new());
                    sync_keymap_draft_fields(&w, &snap);
                }
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_delete_active_layer(move || {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                if let Some(layer_name) = guard.active_layer.take() {
                    let scope_id = guard.scope_id.clone();
                    if let Some(drafts) = guard.draft_layers.get_mut(&scope_id) {
                        drafts.remove(&layer_name);
                    }
                    let scope = RemapScope::from_id(&guard.scope_id);
                    let next = clear_layer_rules(
                        &guard.last_state.remap.rules,
                        &scope,
                        Some(layer_name.as_str()),
                    );
                    let rules_changed = next != guard.last_state.remap.rules;
                    if !rules_changed {
                        guard.local_status = Some(format!("Removed draft layer `{layer_name}`."));
                    }
                    guard.populate_draft_from_selected();
                    (rules_changed.then_some(next), Some(guard.clone()))
                } else {
                    (None, Some(guard.clone()))
                }
            } else {
                (None, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_key(move |slot_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                let parsed = slot_id.parse::<usize>().ok();
                let key_count = guard.active_preset().keys.len();
                guard.selected_slot = parsed.filter(|&idx| idx < key_count);
                guard.capture_target = CaptureTarget::None;
                guard.local_error = None;
                guard.populate_draft_from_selected();
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_toggle_learn_base_key(move || {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                if guard.selected_slot.is_some() {
                    guard.capture_target = if guard.capture_target == CaptureTarget::LearnBaseKey {
                        CaptureTarget::None
                    } else {
                        CaptureTarget::LearnBaseKey
                    };
                } else {
                    guard.capture_target = CaptureTarget::None;
                }
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_reset_base_key(move || {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                if let Some(slot_idx) = guard.selected_slot {
                    let preset_id = guard.active_preset().id.clone();
                    if clear_base_key_override(&mut guard.base_key_overrides, &preset_id, slot_idx)
                    {
                        let save_result = guard
                            .loaded_keyboards_dir
                            .as_deref()
                            .map(|dir| save_base_key_overrides(dir, &guard.base_key_overrides))
                            .unwrap_or(Ok(()));
                        guard.rebuild_effective_presets();
                        guard.populate_draft_from_selected();
                        match save_result {
                            Ok(()) => {
                                guard.local_error = None;
                                guard.local_status =
                                    Some("Reset base key to layout default.".to_string());
                            }
                            Err(err) => {
                                guard.local_error =
                                    Some(format!("Failed to save base-keys.json: {err}"));
                            }
                        }
                    }
                }
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_action_mode(move |mode| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_error = None;
                guard.action_mode = mode.to_string();
                if guard.action_mode == "tap-hold" {
                    if guard.th_tap_key.is_empty()
                        && let Some(code) = guard.selected_key_code()
                    {
                        guard.th_tap_key = code.to_string();
                    }
                    if guard.th_ms.is_empty() {
                        guard.th_ms = DEFAULT_TAP_HOLD_MS.to_string();
                    }
                }
                if (guard.action_mode == "layer-hold" || guard.action_mode == "layer-toggle")
                    && guard.layer_target.is_empty()
                {
                    let layers = guard.merged_scope_layers(&guard.scope_id);
                    if let Some(first) = layers.first() {
                        guard.layer_target = first.clone();
                    }
                }
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_assign_target_key(move |target_code| {
            let (updated, sync_drafts, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                if guard.action_mode == "tap-hold" {
                    if guard.th_picker_field == "tap" {
                        guard.th_tap_key = target_code.to_string();
                    } else {
                        guard.th_hold_key = target_code.to_string();
                    }
                    (None, true, Some(guard.clone()))
                } else if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                    let scope = RemapScope::from_id(&guard.scope_id);
                    let layer = guard.active_layer.as_deref();
                    let next = apply_key_action(
                        &guard.last_state.remap.rules,
                        &scope,
                        layer,
                        &from_key,
                        GuiKeyAction::Remap {
                            to_key: target_code.to_string(),
                        },
                    );
                    (Some(next), false, Some(guard.clone()))
                } else {
                    (None, false, Some(guard.clone()))
                }
            } else {
                (None, false, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                if sync_drafts {
                    sync_keymap_draft_fields(&w, &snap);
                }
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_th_hold_kind(move |kind| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.th_hold_kind = kind.to_string();
                if guard.th_hold_kind == "layer" {
                    guard.th_picker_field = "tap".to_string();
                    if guard.th_hold_layer.is_empty() {
                        let layers = guard.merged_scope_layers(&guard.scope_id);
                        if let Some(first) = layers.first() {
                            guard.th_hold_layer = first.clone();
                        }
                    }
                } else {
                    guard.th_picker_field = "hold".to_string();
                }
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
                sync_keymap_draft_fields(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_th_picker_field(move |field| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.th_picker_field = field.to_string();
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_apply_tap_hold(move |tap_key, hold_kind, hold_key, hold_layer, ms_str| {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                guard.th_tap_key = tap_key.trim().to_string();
                guard.th_hold_kind = hold_kind.to_string();
                guard.th_hold_key = hold_key.trim().to_string();
                guard.th_hold_layer = hold_layer.trim().to_string();
                guard.th_ms = ms_str.trim().to_string();

                let result: Result<GuiKeyAction, String> = (|| {
                    let tap_canonical = KeyCode::from_name(tap_key.trim())
                        .and_then(KeyCode::name)
                        .ok_or_else(|| format!("Unknown tap key `{}`.", tap_key.trim()))?;
                    let ms = ms_str
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|v| (1..=MAX_TAP_HOLD_MS).contains(v))
                        .ok_or_else(|| {
                            format!("Timeout must be between 1 and {MAX_TAP_HOLD_MS} ms.")
                        })?;

                    if hold_kind == "layer" {
                        let layer =
                            validate_layer_name(hold_layer.as_str()).map_err(str::to_string)?;
                        Ok(GuiKeyAction::TapHoldLayer {
                            tap_key: tap_canonical.to_string(),
                            layer,
                            ms,
                        })
                    } else {
                        let hold_canonical = KeyCode::from_name(hold_key.trim())
                            .and_then(KeyCode::name)
                            .ok_or_else(|| format!("Unknown hold key `{}`.", hold_key.trim()))?;
                        Ok(GuiKeyAction::TapHoldKey {
                            tap_key: tap_canonical.to_string(),
                            hold_key: hold_canonical.to_string(),
                            ms,
                        })
                    }
                })();

                match result {
                    Ok(action) => {
                        if let GuiKeyAction::TapHoldLayer { ref layer, .. } = action {
                            let scope_id = guard.scope_id.clone();
                            guard
                                .draft_layers
                                .entry(scope_id)
                                .or_default()
                                .insert(layer.clone());
                        }
                        if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                            let scope = RemapScope::from_id(&guard.scope_id);
                            let layer = guard.active_layer.as_deref();
                            let next = apply_key_action(
                                &guard.last_state.remap.rules,
                                &scope,
                                layer,
                                &from_key,
                                action,
                            );
                            (Some(next), Some(guard.clone()))
                        } else {
                            (None, Some(guard.clone()))
                        }
                    }
                    Err(err) => {
                        guard.local_error = Some(err);
                        (None, Some(guard.clone()))
                    }
                }
            } else {
                (None, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_apply_layer_key(move |raw_layer| {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                guard.layer_target = raw_layer.trim().to_string();

                match validate_layer_name(raw_layer.as_str()) {
                    Ok(layer_name) => {
                        let scope_id = guard.scope_id.clone();
                        guard
                            .draft_layers
                            .entry(scope_id)
                            .or_default()
                            .insert(layer_name.clone());
                        let action = if guard.action_mode == "layer-toggle" {
                            GuiKeyAction::LayerToggle { layer: layer_name }
                        } else {
                            GuiKeyAction::LayerHold { layer: layer_name }
                        };
                        if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                            let scope = RemapScope::from_id(&guard.scope_id);
                            let layer = guard.active_layer.as_deref();
                            let next = apply_key_action(
                                &guard.last_state.remap.rules,
                                &scope,
                                layer,
                                &from_key,
                                action,
                            );
                            (Some(next), Some(guard.clone()))
                        } else {
                            (None, Some(guard.clone()))
                        }
                    }
                    Err(err) => {
                        guard.local_error = Some(err.to_string());
                        (None, Some(guard.clone()))
                    }
                }
            } else {
                (None, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_reset_selected_key(move || {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                    let scope = RemapScope::from_id(&guard.scope_id);
                    let layer = guard.active_layer.as_deref();
                    let next =
                        clear_key_action(&guard.last_state.remap.rules, &scope, layer, &from_key);
                    (Some(next), Some(guard.clone()))
                } else {
                    (None, Some(guard.clone()))
                }
            } else {
                (None, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_reset_scope(move || {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capture_target = CaptureTarget::None;
                guard.local_status = None;
                guard.local_error = None;
                let scope = RemapScope::from_id(&guard.scope_id);
                let next = clear_scope_actions(&guard.last_state.remap.rules, &scope);
                (Some(next), Some(guard.clone()))
            } else {
                (None, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_target_filter_changed(move |query| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.target_filter = query.to_string();
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_toggle_capture(move |kind| {
            let target = match kind.as_str() {
                "th-tap" => CaptureTarget::TapHoldTapKey,
                "th-hold" => CaptureTarget::TapHoldHoldKey,
                _ => CaptureTarget::RemapTarget,
            };
            let snapshot = if let Ok(mut guard) = ui.lock() {
                if guard.selected_key_code().is_some() {
                    guard.capture_target = if guard.capture_target == target {
                        CaptureTarget::None
                    } else {
                        target
                    };
                } else {
                    guard.capture_target = CaptureTarget::None;
                }
                Some(guard.clone())
            } else {
                None
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                sync_keymap_to_window(&w, &snap);
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_capture_key_pressed(move |text| {
            // Safety: never log captured key input.
            let mapped = slint_key_to_keycode_name(text.as_str());
            let (updated, sync_drafts, snapshot) = if let Ok(mut guard) = ui.lock() {
                match guard.capture_target {
                    CaptureTarget::LearnBaseKey => {
                        if let Some(slot_idx) = guard.selected_slot {
                            match mapped {
                                Some("Esc") => {
                                    guard.capture_target = CaptureTarget::None;
                                    (None, false, Some(guard.clone()))
                                }
                                Some(base_code) => {
                                    guard.capture_target = CaptureTarget::None;
                                    let preset_id = guard.active_preset().id.clone();
                                    if set_base_key_override(
                                        &mut guard.base_key_overrides,
                                        &preset_id,
                                        slot_idx,
                                        base_code,
                                    ) {
                                        let save_result = guard
                                            .loaded_keyboards_dir
                                            .as_deref()
                                            .map(|dir| {
                                                save_base_key_overrides(
                                                    dir,
                                                    &guard.base_key_overrides,
                                                )
                                            })
                                            .unwrap_or(Ok(()));
                                        guard.rebuild_effective_presets();
                                        guard.populate_draft_from_selected();
                                        match save_result {
                                            Ok(()) => {
                                                guard.local_error = None;
                                                guard.local_status =
                                                    Some("Saved learned base key.".to_string());
                                            }
                                            Err(err) => {
                                                guard.local_error = Some(format!(
                                                    "Failed to save base-keys.json: {err}"
                                                ));
                                            }
                                        }
                                    }
                                    (None, true, Some(guard.clone()))
                                }
                                None => (None, false, None),
                            }
                        } else {
                            guard.capture_target = CaptureTarget::None;
                            (None, false, Some(guard.clone()))
                        }
                    }
                    CaptureTarget::RemapTarget => {
                        if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                            match mapped {
                                Some("Esc") => {
                                    guard.capture_target = CaptureTarget::None;
                                    (None, false, Some(guard.clone()))
                                }
                                Some(target_code) => {
                                    guard.capture_target = CaptureTarget::None;
                                    guard.local_status = None;
                                    guard.local_error = None;
                                    let scope = RemapScope::from_id(&guard.scope_id);
                                    let layer = guard.active_layer.as_deref();
                                    let next = apply_key_action(
                                        &guard.last_state.remap.rules,
                                        &scope,
                                        layer,
                                        &from_key,
                                        GuiKeyAction::Remap {
                                            to_key: target_code.to_string(),
                                        },
                                    );
                                    (Some(next), false, Some(guard.clone()))
                                }
                                None => (None, false, None),
                            }
                        } else {
                            guard.capture_target = CaptureTarget::None;
                            (None, false, Some(guard.clone()))
                        }
                    }
                    CaptureTarget::TapHoldTapKey => match mapped {
                        Some("Esc") => {
                            guard.capture_target = CaptureTarget::None;
                            (None, false, Some(guard.clone()))
                        }
                        Some(code) => {
                            guard.capture_target = CaptureTarget::None;
                            guard.th_tap_key = code.to_string();
                            (None, true, Some(guard.clone()))
                        }
                        None => (None, false, None),
                    },
                    CaptureTarget::TapHoldHoldKey => match mapped {
                        Some("Esc") => {
                            guard.capture_target = CaptureTarget::None;
                            (None, false, Some(guard.clone()))
                        }
                        Some(code) => {
                            guard.capture_target = CaptureTarget::None;
                            guard.th_hold_key = code.to_string();
                            (None, true, Some(guard.clone()))
                        }
                        None => (None, false, None),
                    },
                    CaptureTarget::None => (None, false, None),
                }
            } else {
                (None, false, None)
            };
            if let (Some(w), Some(snap)) = (weak.upgrade(), snapshot) {
                if sync_drafts {
                    sync_keymap_draft_fields(&w, &snap);
                }
                sync_keymap_to_window(&w, &snap);
            }
            if let Some(rules) = updated {
                let _ = tx.send(GuiCommand::SetRemapRules(rules));
            }
        });
    }

    let observer = GuiObserver {
        window_weak: window.as_weak(),
        tray: tray.clone(),
        pending_pairing_id,
        layout_nodes_cache,
        overlay_editor,
        pending_open_overlay,
        known_peers_cache,
        applied_overlay_ctmt,
        keymap_ui,
    };
    let ipc_handle = spawn_ipc_worker(ipc_rx, observer);

    let hide_weak = window.as_weak();
    window.window().on_close_requested(move || {
        if let Some(w) = hide_weak.upgrade() {
            let _ = w.hide();
        }
        CloseRequestResponse::HideWindow
    });

    if !cli.start_minimized || cli.open_overlay.is_some() {
        window.show()?;
    }

    let run_result = slint::run_event_loop_until_quit();

    let _ = ipc_tx.send(GuiCommand::Quit);
    tray.shutdown();
    let _ = ipc_handle.join();

    run_result
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn parse_cli_args_handles_minimized_and_overlay_forms() {
        let parsed = parse_cli_args(vec![
            "omniput-gui".to_string(),
            "--minimized".to_string(),
            "--overlay".to_string(),
            "default-pinned".to_string(),
        ]);
        assert!(parsed.start_minimized);
        assert_eq!(parsed.open_overlay.as_deref(), Some("default-pinned"));

        let eq_form = parse_cli_args(vec![
            "omniput-gui".to_string(),
            "--overlay=macro-pad".to_string(),
        ]);
        assert!(!eq_form.start_minimized);
        assert_eq!(eq_form.open_overlay.as_deref(), Some("macro-pad"));

        let empty = parse_cli_args(vec!["omniput-gui".to_string()]);
        assert!(!empty.start_minimized);
        assert_eq!(empty.open_overlay, None);
    }
}
