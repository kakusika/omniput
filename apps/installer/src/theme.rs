//! System theme detection and token application via `origiri-theme`, and
//! Windows 11 Mica backdrop via `origiri-windows`.

use std::sync::OnceLock;

use origiri_theme::os::{ColorScheme, OsTheme, Watch};
use origiri_theme::{
    BorderWidth, MaterialSettings, MaterialVariant, ResolvedTheme, Rgba, ThemeSettings,
};
use origiri_windows::backdrop::{self, Backdrop};
use slint::winit_030::WinitWindowAccessor;
use slint::{Color, ComponentHandle};

use crate::{InstallerWindow, Tokens};

fn to_slint_color(rgba: Rgba) -> Color {
    Color::from_argb_u8(rgba.a, rgba.r, rgba.g, rgba.b)
}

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

fn system_theme_settings(os: &OsTheme) -> (ThemeSettings, bool) {
    let is_dark = os.color_scheme == ColorScheme::Dark;

    let mut settings = if let Some(full_palette) = os.full_palette {
        let variant = if is_dark { "dark" } else { "light" };
        let mut s = ThemeSettings::preset(variant, os.accent);
        s.preset_override = Some(full_palette);
        s
    } else if let Some(seed) = os.accent {
        ThemeSettings::material(MaterialSettings {
            seed,
            variant: MaterialVariant::TonalSpot,
            is_dark,
            ..Default::default()
        })
    } else {
        let variant = if is_dark { "dark" } else { "light" };
        ThemeSettings::preset(variant, None)
    };

    settings.border_width = BorderWidth::Disabled;
    settings.backdrop = backdrop_active();
    (settings, is_dark)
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
    let (settings, is_dark) = system_theme_settings(os);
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
