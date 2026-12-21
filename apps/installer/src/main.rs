//! `omniput-installer`: Slint + `origiri-installer` Windows installer wizard
//! embedding the headless WiX MSI and driving Windows Installer through
//! `origiri-installer-msi`.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod spec;
mod theme;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

use origiri_installer::{
    Backend, Lang, MaintenanceChoice, Msg, NextAction, Plan, PreviewBackend, PreviewScenario,
    Session, builtin, slint_state,
};
use origiri_installer_msi::{MsiBackend, maybe_run_worker_from_env};
use slint::{CloseRequestResponse, ComponentHandle};

use crate::spec::{omniput_msi_config, omniput_spec};

slint::include_modules!();

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_msi.rs"));
}

fn push_ui(window: &InstallerWindow, session: &Session, backend: &dyn Backend) {
    let vm = session.view_model_builtin(backend.folders());
    window.set_state(slint_state!(vm));
}

#[cfg(target_os = "windows")]
fn daemon_verify_label(lang: &Lang) -> &'static str {
    if lang.primary() == "ja" {
        "omniput-daemon の起動を確認しています..."
    } else {
        "Verifying omniput-daemon startup..."
    }
}

#[cfg(target_os = "windows")]
fn daemon_post_install_note(lang: &Lang, daemon_name: Option<&str>, needs_reboot: bool) -> String {
    match (lang.primary() == "ja", daemon_name) {
        (false, Some(name)) => {
            format!("omniput-daemon (`{name}`) is running and registered for logon autostart.")
        }
        (true, Some(name)) => {
            format!("omniput-daemon（{name}）が起動し、ログオン時の自動起動タスクを登録しました。")
        }
        (false, None) if needs_reboot => String::new(),
        (true, None) if needs_reboot => String::new(),
        (false, None) => {
            "Files and autostart tasks were installed, but omniput-daemon did not answer IPC yet. Check Task Scheduler or %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log.".into()
        }
        (true, None) => {
            "ファイルと自動起動タスクの登録は完了しましたが、omniput-daemon からの IPC 応答を確認できませんでした。タスクスケジューラーまたは %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log を確認してください。".into()
        }
    }
}

#[cfg(target_os = "windows")]
fn wait_for_daemon_ipc(timeout: Duration) -> Option<String> {
    let endpoint = omniput_ipc::default_ipc_endpoint().ok()?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut client) = omniput_ipc::IpcClient::connect(&endpoint)
            && let Ok(status) = client.status()
        {
            return Some(status.local_name);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

fn spawn_execution(
    window: &InstallerWindow,
    session_cell: &Arc<Mutex<Session>>,
    backend: &Arc<dyn Backend + Send + Sync>,
    plan: Plan,
    is_preview: bool,
) {
    let weak = window.as_weak();
    let session_cell = Arc::clone(session_cell);
    let backend = Arc::clone(backend);

    let (spec, installed, lang) = {
        let Ok(guard) = session_cell.lock() else {
            return;
        };
        (
            guard.spec().clone(),
            guard.installed().cloned(),
            guard.lang().clone(),
        )
    };

    std::thread::spawn(move || {
        let result = backend.execute(&spec, &plan, installed.as_ref(), &mut |event| {
            let session_for_ev = Arc::clone(&session_cell);
            let backend_for_ev = Arc::clone(&backend);
            let _ = weak.upgrade_in_event_loop(move |w| {
                if let Ok(mut s) = session_for_ev.lock() {
                    let cat = builtin(s.lang());
                    s.apply_progress(event, cat);
                    push_ui(&w, &s, backend_for_ev.as_ref());
                }
            });
        });

        let data_outcomes = match (&plan, result.is_ok(), spec.user_data.as_ref()) {
            (Plan::Uninstall { data }, true, Some(user_data)) => {
                backend.remove_data(user_data, *data)
            }
            _ => Vec::new(),
        };

        let extra_detail = if result.is_ok() && !plan.is_uninstall() && !is_preview {
            #[cfg(target_os = "windows")]
            {
                let label = daemon_verify_label(&lang).to_string();
                let session_verify = Arc::clone(&session_cell);
                let backend_verify = Arc::clone(&backend);
                let _ = weak.upgrade_in_event_loop(move |w| {
                    if let Ok(mut s) = session_verify.lock() {
                        s.set_progress_status(label, Some(0.94));
                        push_ui(&w, &s, backend_verify.as_ref());
                    }
                });
                let daemon_name = wait_for_daemon_ipc(Duration::from_secs(6));
                let note =
                    daemon_post_install_note(&lang, daemon_name.as_deref(), result.needs_reboot());
                (!note.is_empty()).then_some(note)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = lang;
                None
            }
        } else {
            let _ = lang;
            None
        };

        let _ = weak.upgrade_in_event_loop(move |w| {
            if let Ok(mut s) = session_cell.lock() {
                s.complete(result, data_outcomes, extra_detail);
                push_ui(&w, &s, backend.as_ref());
            }
        });
    });
}

fn check_running(session: &Session, backend: &dyn Backend) -> Vec<String> {
    match &session.spec().running_guard {
        Some(guard) => backend.running_processes(guard, session.destination()),
        None => Vec::new(),
    }
}

fn main() -> Result<(), slint::PlatformError> {
    if let Some(code) = maybe_run_worker_from_env() {
        std::process::exit(code);
    }

    let spec = omniput_spec();
    spec.validate()
        .expect("omniput InstallerSpec must be valid");
    let msi_config = omniput_msi_config(embedded::EMBEDDED_MSI, embedded::EMBEDDED_PRODUCT_CODE);
    msi_config
        .validate(&spec)
        .expect("omniput MsiConfig must match InstallerSpec");

    let preview = PreviewScenario::from_env_or_non_windows();
    let is_preview = preview.is_some();
    let backend: Arc<dyn Backend + Send + Sync> = match preview {
        Some(scenario) => Arc::new(PreviewBackend::new(scenario)),
        None => Arc::new(MsiBackend::new(msi_config)),
    };

    let detected = backend.detect(&spec);
    let lang = backend.ui_language();
    let session = Session::new(spec, detected, lang).with_auto_close(backend.can_close_running());

    let window = InstallerWindow::new()?;
    theme::apply_system(&window);
    let _theme_watch = theme::follow_system(&window);

    push_ui(&window, &session, backend.as_ref());
    let session_cell = Arc::new(Mutex::new(session));

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_set_language(move |code| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.set_language(Lang::new(code.as_str()));
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_set_maintenance_choice(move |choice| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.set_maintenance(MaintenanceChoice::from_id(choice.as_str()));
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_component_toggled(move |id, enabled| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.toggle_component(id.as_str(), enabled);
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_group_toggled(move |id, expanded| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.set_group_expanded(id.as_str(), expanded);
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let state = Arc::clone(&session_cell);
        window.on_install_dir_edited(move |val| {
            if let Ok(mut s) = state.lock() {
                s.set_destination(PathBuf::from(val.as_str()));
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_browse_install_dir(move || {
            let title = state
                .lock()
                .ok()
                .map(|s| builtin(s.lang()).text(&Msg::InstallFolder))
                .unwrap_or_else(|| "Install folder".into());
            if let Some(picked) = omniput_surface::picker::pick_folder(&title)
                && let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.set_destination(picked);
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_remove_user_data_toggled(move |remove| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.set_remove_user_data(remove);
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    {
        let state = Arc::clone(&session_cell);
        window.on_launch_on_finish_toggled(move |launch| {
            if let Ok(mut s) = state.lock() {
                s.set_launch_on_finish(launch);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_go_back(move || {
            if let Some(w) = weak.upgrade()
                && let Ok(mut s) = state.lock()
            {
                s.go_back();
                push_ui(&w, &s, backend.as_ref());
            }
        });
    }

    let handle_advance = {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        move || {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let action = {
                let Ok(mut s) = state.lock() else {
                    return;
                };
                let running = check_running(&s, backend.as_ref());
                let action = s.advance(running);
                if !matches!(action, NextAction::CloseWindow { .. }) {
                    push_ui(&w, &s, backend.as_ref());
                }
                action
            };

            match action {
                NextAction::Advanced | NextAction::BlockedByRunning => {}
                NextAction::Execute(plan) => {
                    spawn_execution(&w, &state, &backend, plan, is_preview);
                }
                NextAction::CloseWindow { launch } => {
                    if let Some((dir, target)) = launch {
                        let _ = backend.launch(&dir, &target);
                    }
                    let _ = w.hide();
                }
            }
        }
    };

    window.on_go_next(handle_advance.clone());
    window.on_recheck_running(handle_advance);

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        let backend = Arc::clone(&backend);
        window.on_close_running(move || {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let plan = {
                let Ok(mut s) = state.lock() else {
                    return;
                };
                let remaining = match &s.spec().running_guard {
                    Some(guard) => backend.close_running(guard, s.destination()),
                    None => Vec::new(),
                };
                let plan = s.finish_close_attempt(remaining);
                push_ui(&w, &s, backend.as_ref());
                plan
            };
            if let Some(plan) = plan {
                spawn_execution(&w, &state, &backend, plan, is_preview);
            }
        });
    }

    {
        let weak = window.as_weak();
        window.on_confirm_exit(move || {
            if let Some(w) = weak.upgrade()
                && !w.get_state().is_busy
            {
                let _ = w.hide();
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&session_cell);
        window.window().on_close_requested(move || {
            let Some(w) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            if w.get_state().is_busy {
                return CloseRequestResponse::KeepWindowShown;
            }
            let finished = state.lock().ok().is_some_and(|s| s.is_finished());
            if finished {
                CloseRequestResponse::HideWindow
            } else {
                w.invoke_request_cancel();
                CloseRequestResponse::KeepWindowShown
            }
        });
    }

    window.run()
}
