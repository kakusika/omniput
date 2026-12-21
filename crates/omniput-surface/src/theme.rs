//! System theme resolution helpers shared by surface modules and Slint apps.

pub use origiri_theme::{ResolvedTheme, Rgba, ThemeSettings};
use origiri_theme::os::{ColorScheme, OsTheme};
use origiri_theme::{BorderWidth, MaterialSettings, MaterialVariant};
use slint::Color;

/// Converts an `origiri-theme` [`Rgba`] value to a [`slint::Color`].
pub fn to_slint_color(rgba: Rgba) -> Color {
    Color::from_argb_u8(rgba.a, rgba.r, rgba.g, rgba.b)
}

/// Builds the [`ThemeSettings`] and dark-mode flag for an OS theme snapshot `os`.
///
/// Pass `backdrop = true` for native windows showing a system backdrop (such as
/// Windows 11 Mica) so `window-background` resolves transparently.
pub fn system_theme_settings(os: &OsTheme, backdrop: bool) -> (ThemeSettings, bool) {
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
    settings.backdrop = backdrop;
    (settings, is_dark)
}

/// Resolves the OS accent color, full palette (when available), and light/dark
/// preference into a [`ResolvedTheme`] without system backdrop transparency.
pub fn resolve_system() -> ResolvedTheme {
    let os = origiri_theme::os::detect();
    let (settings, _) = system_theme_settings(&os, false);
    origiri_theme::resolve(&settings)
}
