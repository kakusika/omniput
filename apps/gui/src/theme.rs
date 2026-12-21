//! System theme detection and token application via `origiri-theme`, and
//! the Windows 11 system backdrop (Mica) behind the main window via
//! `origiri-windows`.

use std::sync::OnceLock;

use omniput_surface::theme::{
    ResolvedTheme, ThemeSettings, system_theme_settings as surface_theme_settings, to_slint_color,
};
use origiri_theme::os::{OsTheme, Watch};
use origiri_windows::backdrop::{self, Backdrop};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::{MainWindow, Tokens};

fn apply_resolved(window: &MainWindow, theme: &ResolvedTheme) {
    let tokens = window.global::<Tokens>();

    origiri::push_color_tokens!(&tokens, theme.colors, to_slint_color);

    tokens.set_corner_radius(theme.shape.corner_radius_px);
    tokens.set_border_width(theme.shape.border_width_px);

    tokens.set_spacing_small(theme.spacing.small_px);
    tokens.set_spacing_medium(theme.spacing.medium_px);
    tokens.set_spacing_large(theme.spacing.large_px);

    tokens.set_anim_very_short(theme.animation.very_short_ms);
    tokens.set_anim_short(theme.animation.short_ms);
    tokens.set_anim_long(theme.animation.long_ms);
    tokens.set_anim_very_long(theme.animation.very_long_ms);
}

/// Whether the main window shows the system backdrop (Mica) behind its
/// window ground. Decided once per run: the transparent `window-background`
/// token and the native window's backdrop must always agree.
pub fn backdrop_active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(backdrop::is_supported)
}

/// The theme for the OS's current appearance `os`, and whether it is dark
/// (the backdrop's tint follows it).
pub fn system_theme_settings(os: &OsTheme) -> (ThemeSettings, bool) {
    surface_theme_settings(os, backdrop_active())
}

/// Applies the OS's current appearance.
pub fn apply_system(window: &MainWindow) {
    apply_os(window, &origiri_theme::os::detect());
}

/// Follows the OS's appearance while the returned guard lives: every change
/// re-resolves the tokens and re-tints the backdrop on the UI thread.
pub fn follow_system(window: &MainWindow) -> Option<Watch> {
    let weak = window.as_weak();
    match origiri_theme::os::watch(move |os| {
        let _ = weak.upgrade_in_event_loop(move |window| apply_os(&window, &os));
    }) {
        Ok(watch) => Some(watch),
        Err(err) => {
            crate::gui_warn!("following the system theme: {err}");
            None
        }
    }
}

fn apply_os(window: &MainWindow, os: &OsTheme) {
    let (settings, is_dark) = system_theme_settings(os);
    let resolved = origiri_theme::resolve(&settings);
    apply_resolved(window, &resolved);
    if backdrop_active() {
        apply_backdrop(window, is_dark);
    }
}

/// Puts Mica behind the main window, tinted for the current scheme. The
/// native window may not exist yet (before the first show), so this waits for
/// it; applying again is harmless, which covers a window that is recreated.
fn apply_backdrop(window: &MainWindow, is_dark: bool) {
    let weak = window.as_weak();
    let spawned = slint::spawn_local(async move {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match window.window().winit_window().await {
            Ok(native) => {
                if let Err(err) = backdrop::apply(&*native, Backdrop::Mica, is_dark) {
                    crate::gui_warn!("system backdrop: {err}");
                }
            }
            Err(err) => crate::gui_warn!("system backdrop: no native window: {err}"),
        }
    });
    if let Err(err) = spawned {
        crate::gui_warn!("system backdrop: {err}");
    }
}
