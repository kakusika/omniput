//! System theme resolution and `origiri` token application for `omniput-drop`.

pub use omniput_surface::theme::resolve_system;
use omniput_surface::theme::{ResolvedTheme, to_slint_color};
use slint::ComponentHandle;

use crate::Tokens;

pub fn apply_to_window<C: ComponentHandle>(window: &C, theme: &ResolvedTheme)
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
