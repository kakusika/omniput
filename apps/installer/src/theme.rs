//! System theme detection and token application via `origiri-theme`, and
//! Windows 11 Mica backdrop via `origiri-windows`.

use std::sync::OnceLock;

use omniput_surface::theme::{ResolvedTheme, system_theme_settings, to_slint_color};
use origiri_theme::os::{OsTheme, Watch};
use origiri_windows::backdrop::{self, Backdrop};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::{InstallerWindow, Tokens};

fn apply_resolved(window: &InstallerWindow, theme: &ResolvedTheme) {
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

fn backdrop_active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(backdrop::is_supported)
}

pub fn apply_system(window: &InstallerWindow) {
    apply_os(window, &origiri_theme::os::detect());
}

pub fn follow_system(window: &InstallerWindow) -> Option<Watch> {
    let weak = window.as_weak();
    origiri_theme::os::watch(move |os| {
        let _ = weak.upgrade_in_event_loop(move |window| apply_os(&window, &os));
    })
    .ok()
}

fn apply_os(window: &InstallerWindow, os: &OsTheme) {
    let (settings, is_dark) = system_theme_settings(os, backdrop_active());
    let resolved = origiri_theme::resolve(&settings);
    apply_resolved(window, &resolved);
    if backdrop_active() {
        apply_backdrop(window, is_dark);
    }
}

fn apply_backdrop(window: &InstallerWindow, is_dark: bool) {
    let weak = window.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if let Ok(native) = window.window().winit_window().await {
            let _ = backdrop::apply(&*native, Backdrop::Mica, is_dark);
        }
    });
}
