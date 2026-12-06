#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod ipc;
mod keymap;
mod layout;
mod log;
mod notify;
mod qmk_info;
mod service_ctl;
mod single_instance;
mod state;
mod theme;
mod tray;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use omniput_proto::ipc_wire::ipc::{LayoutAxis, LayoutRelation};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::ipc::{IpcObserver, spawn_ipc_worker};
use crate::keymap::{
    BaseKeyOverrides, DEFAULT_PRESET_ID, KeyboardPreset, RemapScope, apply_base_key_overrides,
    apply_single_key_remap, clear_base_key_override, clear_scope_remaps, clear_single_key_remap,
    filter_target_keys, find_preset, has_base_key_override, load_base_key_overrides,
    load_raw_presets, resolve_keyboards_dir, save_base_key_overrides, scope_single_key_remaps,
    set_base_key_override, slint_key_to_keycode_name,
};
use crate::layout::{
    CANVAS_HEIGHT, CANVAS_WIDTH, PositionedNode, compute_layout_positions, infer_drop_relation,
};
use crate::state::{FocusTarget, GuiCommand, GuiNotification, GuiState};
use crate::tray::TrayHandle;

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_GUI: u8 = b'G';

const fn build_binary_marker(kind: u8, version: &[u8]) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut i = 0;
    while i < 16 {
        buf[i] = MARKER_MAGIC[i];
        i += 1;
    }
    buf[16] = kind;
    let ver_len = if version.len() > 42 {
        42
    } else {
        version.len()
    };
    buf[17] = ver_len as u8;
    let mut j = 0;
    while j < ver_len {
        buf[18 + j] = version[j];
        j += 1;
    }
    let mut hash: u32 = 0x811c_9dc5;
    let mut k = 0;
    while k < 60 {
        hash ^= buf[k] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        k += 1;
    }
    let hash_bytes = hash.to_be_bytes();
    buf[60] = hash_bytes[0];
    buf[61] = hash_bytes[1];
    buf[62] = hash_bytes[2];
    buf[63] = hash_bytes[3];
    buf
}

#[used]
static OMNIPUT_BINARY_MARKER: [u8; 64] =
    build_binary_marker(MARKER_KIND_GUI, env!("CARGO_PKG_VERSION").as_bytes());

slint::include_modules!();

#[derive(Clone)]
struct KeymapUiState {
    raw_presets: Vec<KeyboardPreset>,
    presets: Vec<KeyboardPreset>,
    base_key_overrides: BaseKeyOverrides,
    loaded_keyboards_dir: Option<PathBuf>,
    preset_id: String,
    scope_id: String,
    selected_slot: Option<usize>,
    target_filter: String,
    learning_base_key: bool,
    capturing: bool,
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
            self.learning_base_key = false;
            self.capturing = false;
        }
    }

    fn active_preset(&self) -> &KeyboardPreset {
        find_preset(&self.presets, &self.preset_id)
    }

    fn selected_key_code(&self) -> Option<&str> {
        let idx = self.selected_slot?;
        self.active_preset().keys.get(idx)?.code.as_deref()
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
            selected_slot: None,
            target_filter: String::new(),
            learning_base_key: false,
            capturing: false,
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
    keymap_ui: Arc<Mutex<KeymapUiState>>,
}

impl IpcObserver for GuiObserver {
    fn on_state_changed(&mut self, state: &GuiState) {
        self.tray.update(state);
        if let Ok(mut guard) = self.pending_pairing_id.lock() {
            *guard = state.pending_pairing.as_ref().map(|p| p.pairing_id);
        }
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
            rtt_text: SharedString::from(
                p.rtt_ms.map(|r| format!("{r} ms")).unwrap_or_default(),
            ),
            modules_text: SharedString::from(p.modules.join(", ")),
        })
        .collect();
    window.set_peers(ModelRc::new(VecModel::from(peers)));

    let discovered: Vec<DiscoveredRow> = state
        .discovered_peers
        .iter()
        .map(|d| DiscoveredRow {
            name: SharedString::from(&d.name),
            addr: SharedString::from(&d.addr),
            trusted: d.trusted,
        })
        .collect();
    window.set_discovered_peers(ModelRc::new(VecModel::from(discovered)));

    let modules: Vec<ModuleRow> = state
        .local_modules
        .iter()
        .map(|m| ModuleRow {
            name: SharedString::from(&m.name),
            protocol_version: m.protocol_version as i32,
            error_count: m.error_count as i32,
        })
        .collect();
    window.set_local_modules(ModelRc::new(VecModel::from(modules)));

    let notices: Vec<SharedString> = state.notices.iter().map(SharedString::from).collect();
    window.set_notices(ModelRc::new(VecModel::from(notices)));

    window.set_config_file_path(SharedString::from(&state.config.file_path));
    window.set_config_file_exists(state.config.file_exists);
    window.set_config_is_error(state.config.is_error);
    window.set_config_error_text(SharedString::from(&state.config.error_text));
    window.set_config_restart_required(SharedString::from(
        state.config.restart_required.join(", "),
    ));
    window.set_overlay_registered(state.overlay_config.registered);
    window.set_overlay_enabled_input(state.overlay_config.enabled);
    window.set_overlay_hotkey_input(SharedString::from(&state.overlay_config.hotkey));
    window.set_overlay_error_text(SharedString::from(&state.overlay_config.error_text));
    window.set_audio_registered(state.audio_config.registered);
    window.set_audio_enabled_input(state.audio_config.enabled);
    window.set_audio_listen_input(state.audio_config.listen);
    window.set_audio_send_input(state.audio_config.send);
    window.set_audio_error_text(SharedString::from(&state.audio_config.error_text));

    let base_layers: Vec<ConfigLayerRow> = state
        .config
        .base_layers
        .iter()
        .map(|l| ConfigLayerRow {
            file_path: SharedString::from(&l.file_path),
            file_exists: l.file_exists,
        })
        .collect();
    window.set_config_base_layers(ModelRc::new(VecModel::from(base_layers)));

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
    window.set_config_effective_values(ModelRc::new(VecModel::from(effective_values)));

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
    window.set_config_module_errors(ModelRc::new(VecModel::from(module_errors)));

    let layout_nodes: Vec<LayoutNodeRow> = positioned_nodes
        .iter()
        .map(|n| {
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
                outputs: ModelRc::new(VecModel::from(outputs)),
            }
        })
        .collect();
    window.set_layout_nodes(ModelRc::new(VecModel::from(layout_nodes)));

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
    window.set_layout_adjacencies(ModelRc::new(VecModel::from(adjacencies)));

    if let Some(pending) = &state.pending_pairing {
        window.set_has_pending_pairing(true);
        window.set_pending_peer_name(SharedString::from(&pending.peer_name));
        window.set_pending_addr(SharedString::from(&pending.addr));
        window.set_pending_code(SharedString::from(&pending.code));
        window.set_pending_replaces(SharedString::from(pending.replaces.join(", ")));
        let _ = window.show();
    } else {
        window.set_has_pending_pairing(false);
    }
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
    window.set_keymap_presets(ModelRc::new(VecModel::from(presets)));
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

    window.set_keymap_scopes(ModelRc::new(VecModel::from(scopes)));
    window.set_keymap_active_scope_id(SharedString::from(&effective_scope_id));
    window.set_keymap_active_scope_label(SharedString::from(&effective_scope_label));

    let remaps = scope_single_key_remaps(&state.remap.rules, &scope);
    window.set_keymap_remapped_count(remaps.len() as i32);
    window.set_keymap_total_rules_count(state.remap.rules.len() as i32);
    window.set_keymap_paused(state.remap.paused);

    let keys: Vec<KeyboardKey> = preset
        .keys
        .iter()
        .enumerate()
        .map(|(idx, k)| {
            let code_str = k.code.as_deref().unwrap_or("");
            let is_unbound = k.code.is_none();
            let mapped = if code_str.is_empty() {
                String::new()
            } else {
                remaps.get(code_str).cloned().unwrap_or_default()
            };
            let is_remapped = !mapped.is_empty();
            let label = if !k.label.is_empty() {
                k.label.as_str()
            } else if !code_str.is_empty() {
                code_str
            } else {
                "?"
            };
            let sub_label = if is_remapped {
                format!("→ {mapped}")
            } else {
                String::new()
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
                highlighted: is_remapped,
                muted: is_unbound,
            }
        })
        .collect();
    window.set_keymap_keys(ModelRc::new(VecModel::from(keys)));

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
    let selected_mapped_to = if selected_code.is_empty() {
        String::new()
    } else {
        remaps.get(selected_code).cloned().unwrap_or_default()
    };
    let selected_has_base_override = selected_entry
        .is_some_and(|(idx, _)| has_base_key_override(&ui.base_key_overrides, &preset.id, idx));

    window.set_keymap_has_selected_slot(has_selected_slot);
    window.set_keymap_selected_key_code(SharedString::from(selected_code));
    window.set_keymap_selected_key_label(SharedString::from(&selected_label));
    window.set_keymap_selected_key_mapped_to(SharedString::from(&selected_mapped_to));
    window.set_keymap_selected_has_base_override(selected_has_base_override);
    window.set_keymap_learning_base_key(ui.learning_base_key && has_selected_slot);
    window.set_keymap_capturing(ui.capturing && !selected_code.is_empty());

    let filtered_targets: Vec<TargetKeyRow> = filter_target_keys(&ui.target_filter)
        .into_iter()
        .map(|entry| TargetKeyRow {
            code: SharedString::from(entry.code),
            label: SharedString::from(entry.label),
            is_current: !selected_mapped_to.is_empty() && selected_mapped_to == entry.code,
        })
        .collect();
    window.set_keymap_target_keys(ModelRc::new(VecModel::from(filtered_targets)));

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

fn main() -> Result<(), slint::PlatformError> {
    log::init();

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    let window = MainWindow::new()?;
    theme::apply_system(&window);
    let window_weak = window.as_weak();

    let (ipc_tx, ipc_rx) = mpsc::channel::<GuiCommand>();
    let (router_tx, router_rx) = mpsc::channel::<GuiCommand>();
    let pending_pairing_id: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let layout_nodes_cache: Arc<Mutex<Vec<PositionedNode>>> = Arc::new(Mutex::new(Vec::new()));
    let keymap_ui: Arc<Mutex<KeymapUiState>> = Arc::new(Mutex::new(KeymapUiState::default()));

    if let Ok(guard) = keymap_ui.lock() {
        sync_keymap_to_window(&window, &guard);
    }

    let _instance_guard = match single_instance::acquire(router_tx.clone(), Box::new(|| {})) {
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
                                let _ = w.show();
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
    {
        let tx = router_tx.clone();
        window.on_save_overlay_config(move |enabled, hotkey| {
            let hk = hotkey.trim();
            let raw_cotomet = format!("(enabled: {enabled}, hotkey: {hk:?})");
            let _ = tx.send(GuiCommand::SetModuleConfig {
                module_name: "overlay".to_string(),
                raw_cotomet,
            });
        });
    }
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
        let ui = Arc::clone(&keymap_ui);
        let weak = window.as_weak();
        window.on_keymap_select_preset(move |preset_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                guard.preset_id = preset_id.to_string();
                guard.selected_slot = None;
                guard.learning_base_key = false;
                guard.capturing = false;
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
                guard.learning_base_key = false;
                guard.capturing = false;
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
                guard.learning_base_key = false;
                guard.capturing = false;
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
        window.on_keymap_select_key(move |slot_id| {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                let parsed = slot_id.parse::<usize>().ok();
                let key_count = guard.active_preset().keys.len();
                guard.selected_slot = parsed.filter(|&idx| idx < key_count);
                guard.learning_base_key = false;
                guard.capturing = false;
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
        window.on_keymap_toggle_learn_base_key(move || {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                if guard.selected_slot.is_some() {
                    guard.learning_base_key = !guard.learning_base_key;
                    if guard.learning_base_key {
                        guard.capturing = false;
                    }
                } else {
                    guard.learning_base_key = false;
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
                guard.learning_base_key = false;
                guard.capturing = false;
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
            }
        });
    }
    {
        let ui = Arc::clone(&keymap_ui);
        let tx = router_tx.clone();
        let weak = window.as_weak();
        window.on_keymap_assign_target_key(move |target_code| {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capturing = false;
                guard.learning_base_key = false;
                guard.local_status = None;
                guard.local_error = None;
                if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                    let scope = RemapScope::from_id(&guard.scope_id);
                    let next = apply_single_key_remap(
                        &guard.last_state.remap.rules,
                        &scope,
                        &from_key,
                        target_code.as_str(),
                    );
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
        window.on_keymap_reset_selected_key(move || {
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                guard.capturing = false;
                guard.learning_base_key = false;
                guard.local_status = None;
                guard.local_error = None;
                if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                    let scope = RemapScope::from_id(&guard.scope_id);
                    let next = clear_single_key_remap(
                        &guard.last_state.remap.rules,
                        &scope,
                        &from_key,
                    );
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
                guard.capturing = false;
                guard.learning_base_key = false;
                guard.local_status = None;
                guard.local_error = None;
                let scope = RemapScope::from_id(&guard.scope_id);
                let next = clear_scope_remaps(&guard.last_state.remap.rules, &scope);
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
        window.on_keymap_toggle_capture(move || {
            let snapshot = if let Ok(mut guard) = ui.lock() {
                if guard.selected_key_code().is_some() {
                    guard.capturing = !guard.capturing;
                    if guard.capturing {
                        guard.learning_base_key = false;
                    }
                } else {
                    guard.capturing = false;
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
            let (updated, snapshot) = if let Ok(mut guard) = ui.lock() {
                if guard.learning_base_key {
                    if let Some(slot_idx) = guard.selected_slot {
                        match mapped {
                            Some("Esc") => {
                                guard.learning_base_key = false;
                                (None, Some(guard.clone()))
                            }
                            Some(base_code) => {
                                guard.learning_base_key = false;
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
                                            save_base_key_overrides(dir, &guard.base_key_overrides)
                                        })
                                        .unwrap_or(Ok(()));
                                    guard.rebuild_effective_presets();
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
                                (None, Some(guard.clone()))
                            }
                            None => (None, None),
                        }
                    } else {
                        guard.learning_base_key = false;
                        (None, Some(guard.clone()))
                    }
                } else if guard.capturing {
                    if let Some(from_key) = guard.selected_key_code().map(str::to_string) {
                        match mapped {
                            Some("Esc") => {
                                guard.capturing = false;
                                (None, Some(guard.clone()))
                            }
                            Some(target_code) => {
                                guard.capturing = false;
                                guard.local_status = None;
                                guard.local_error = None;
                                let scope = RemapScope::from_id(&guard.scope_id);
                                let next = apply_single_key_remap(
                                    &guard.last_state.remap.rules,
                                    &scope,
                                    &from_key,
                                    target_code,
                                );
                                (Some(next), Some(guard.clone()))
                            }
                            None => (None, None),
                        }
                    } else {
                        guard.capturing = false;
                        (None, Some(guard.clone()))
                    }
                } else {
                    (None, None)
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

    let observer = GuiObserver {
        window_weak: window.as_weak(),
        tray: tray.clone(),
        pending_pairing_id,
        layout_nodes_cache,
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

    if !start_minimized {
        window.show()?;
    }

    let run_result = slint::run_event_loop_until_quit();

    let _ = ipc_tx.send(GuiCommand::Quit);
    tray.shutdown();
    let _ = ipc_handle.join();

    run_result
}
