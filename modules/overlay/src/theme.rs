//! System theme detection and token application via `origiri-theme`.

use origiri_theme::os::ColorScheme;
use origiri_theme::{
    BorderWidth, MaterialSettings, MaterialVariant, ResolvedTheme, Rgba, ThemeSettings,
};
use slint::{Color, ComponentHandle};

use crate::Tokens;

fn to_slint_color(rgba: Rgba) -> Color {
    Color::from_argb_u8(rgba.a, rgba.r, rgba.g, rgba.b)
}

fn apply_resolved<C: ComponentHandle>(window: &C, theme: &ResolvedTheme)
where
    for<'a> Tokens<'a>: slint::Global<'a, C>,
{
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

pub fn system_theme_settings() -> ThemeSettings {
    let os = origiri_theme::os::detect();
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
    settings
}

pub fn resolve_system() -> ResolvedTheme {
    let settings = system_theme_settings();
    origiri_theme::resolve(&settings)
}

pub fn apply_to_window<C: ComponentHandle>(window: &C, theme: &ResolvedTheme)
where
    for<'a> Tokens<'a>: slint::Global<'a, C>,
{
    apply_resolved(window, theme);
}
