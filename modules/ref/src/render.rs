//! Direct premultiplied BGRA8 software renderer and hit-testing for pinned reference images.
//!
//! Produces `[B, G, R, A]` premultiplied pixel buffers compatible with both
//! Wayland `wl_shm::Format::Argb8888` (on little-endian) and Win32
//! `UpdateLayeredWindow` (`AC_SRC_ALPHA`).

use image::RgbaImage;
use image::imageops::FilterType;

use crate::chrome::{CHROME_BTN_SIZE, chrome_assets};

const RESIZE_EDGE_PX: i32 = 8;
const CORNER_DOT_RADIUS: f32 = 5.0;
/// Transparent outer padding around each rendered pin surface so the 4 corner
/// resize dots can be centered exactly on the 4 image corners without clipping.
pub const HANDLE_PAD: i32 = 6;
const BTN_SIZE: i32 = CHROME_BTN_SIZE as i32;
const BTN_GAP: i32 = 4;
const BTN_MARGIN: i32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeButton {
    OpacityDown,
    OpacityUp,
    Lock,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    Button(ChromeButton),
    Resize(ResizeEdge),
    Body,
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

fn chrome_buttons(width: u32, height: u32, locked: bool) -> Vec<(ChromeButton, Rect)> {
    let w = width as i32;
    let h = height as i32;
    if w < BTN_SIZE + BTN_MARGIN * 2 || h < BTN_SIZE + BTN_MARGIN * 2 {
        return Vec::new();
    }
    let y = BTN_MARGIN;
    if locked {
        let x = w - BTN_MARGIN - BTN_SIZE;
        return vec![(
            ChromeButton::Lock,
            Rect {
                x,
                y,
                w: BTN_SIZE,
                h: BTN_SIZE,
            },
        )];
    }

    // Unlocked & hovered: [Opacity-] [Opacity+] [Lock] [Close] from right to left.
    let order = [
        ChromeButton::Close,
        ChromeButton::Lock,
        ChromeButton::OpacityUp,
        ChromeButton::OpacityDown,
    ];
    let mut out = Vec::with_capacity(order.len());
    let mut right = w - BTN_MARGIN;
    for btn in order {
        let x = right - BTN_SIZE;
        if x < BTN_MARGIN {
            break;
        }
        out.push((
            btn,
            Rect {
                x,
                y,
                w: BTN_SIZE,
                h: BTN_SIZE,
            },
        ));
        right = x - BTN_GAP;
    }
    out
}

/// Hit-tests image-relative coordinates `(lx, ly)` inside a pin of size `(width, height)`.
///
/// Coordinates may extend into `[-HANDLE_PAD, width + HANDLE_PAD)` so clicking
/// directly on the centered corner resize dots triggers diagonal resize.
pub fn hit_test_pin(
    lx: i32,
    ly: i32,
    width: u32,
    height: u32,
    hovered: bool,
    locked: bool,
) -> HitZone {
    if hovered {
        for (btn, rect) in chrome_buttons(width, height, locked) {
            if rect.contains(lx, ly) {
                return HitZone::Button(btn);
            }
        }
    }
    if locked {
        return HitZone::Body;
    }

    let w = width as i32;
    let h = height as i32;
    let left = lx < RESIZE_EDGE_PX;
    let right = lx >= w - RESIZE_EDGE_PX;
    let top = ly < RESIZE_EDGE_PX;
    let bottom = ly >= h - RESIZE_EDGE_PX;

    match (left, right, top, bottom) {
        (true, _, true, _) => HitZone::Resize(ResizeEdge::TopLeft),
        (_, true, true, _) => HitZone::Resize(ResizeEdge::TopRight),
        (true, _, _, true) => HitZone::Resize(ResizeEdge::BottomLeft),
        (_, true, _, true) => HitZone::Resize(ResizeEdge::BottomRight),
        (true, _, _, _) => HitZone::Resize(ResizeEdge::Left),
        (_, true, _, _) => HitZone::Resize(ResizeEdge::Right),
        (_, _, true, _) => HitZone::Resize(ResizeEdge::Top),
        (_, _, _, true) => HitZone::Resize(ResizeEdge::Bottom),
        _ => HitZone::Body,
    }
}

/// Returns the total rendered surface dimensions `(surface_w, surface_h)`
/// including the transparent [`HANDLE_PAD`] margin on all four sides.
pub const fn padded_surface_size(pin_w: u32, pin_h: u32) -> (u32, u32) {
    let pad = (HANDLE_PAD as u32) * 2;
    (pin_w + pad, pin_h + pad)
}

/// Renders a pinned image into a sharp-cornered premultiplied BGRA8 buffer of
/// size `(dst_w + HANDLE_PAD * 2) * (dst_h + HANDLE_PAD * 2) * 4`.
///
/// The image sits at `(HANDLE_PAD, HANDLE_PAD)` and the 4 PureRef-style corner
/// resize dots are centered directly on the 4 image corners.
pub fn render_pin_bgra(
    src: &RgbaImage,
    dst_w: u32,
    dst_h: u32,
    opacity: f32,
    hovered: bool,
    locked: bool,
    interacting: bool,
) -> Vec<u8> {
    let w = dst_w.max(1);
    let h = dst_h.max(1);
    let pad = HANDLE_PAD as u32;
    let (surf_w, surf_h) = padded_surface_size(w, h);

    let filter = if interacting {
        FilterType::Triangle
    } else {
        FilterType::CatmullRom
    };
    let resized = if src.width() == w && src.height() == h {
        std::borrow::Cow::Borrowed(src)
    } else {
        std::borrow::Cow::Owned(image::imageops::resize(src, w, h, filter))
    };

    let mut buf = vec![0u8; (surf_w as usize) * (surf_h as usize) * 4];
    let alpha_scale = opacity.clamp(0.05, 1.0);

    for y in 0..h {
        let sy = (y + pad) as usize;
        for x in 0..w {
            let px = resized.get_pixel(x, y);
            let a = (px[3] as f32 / 255.0) * alpha_scale;
            let r = (px[0] as f32 * a).round().clamp(0.0, 255.0) as u8;
            let g = (px[1] as f32 * a).round().clamp(0.0, 255.0) as u8;
            let b = (px[2] as f32 * a).round().clamp(0.0, 255.0) as u8;
            let a_u8 = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            let idx = (sy * (surf_w as usize) + (x + pad) as usize) * 4;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = a_u8;
        }
    }

    if hovered || interacting {
        let assets = chrome_assets();
        if !locked {
            // Sharp rectangular frame along the image perimeter + 4 corner dots centered on the corners.
            draw_sharp_border(&mut buf, surf_w, surf_h, HANDLE_PAD, HANDLE_PAD, w, h, 2, assets.accent_bgra);
            draw_corner_dots(
                &mut buf,
                surf_w,
                surf_h,
                HANDLE_PAD as f32,
                HANDLE_PAD as f32,
                w as f32,
                h as f32,
                CORNER_DOT_RADIUS,
                assets.accent_bgra,
            );
        }
        for (btn, rect) in chrome_buttons(w, h, locked) {
            let sprite = assets.sprite(btn, locked);
            let shifted = Rect {
                x: rect.x + HANDLE_PAD,
                y: rect.y + HANDLE_PAD,
                w: rect.w,
                h: rect.h,
            };
            blit_premultiplied_bgra(&mut buf, surf_w, surf_h, shifted, sprite);
        }
    }

    buf
}

fn blend_straight_pixel_bgra(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, src_bgra: [u8; 4]) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let sa = src_bgra[3] as f32 / 255.0;
    let inv = 1.0 - sa;
    let sb = src_bgra[0] as f32 * sa;
    let sg = src_bgra[1] as f32 * sa;
    let sr = src_bgra[2] as f32 * sa;

    let db = buf[idx] as f32;
    let dg = buf[idx + 1] as f32;
    let dr = buf[idx + 2] as f32;
    let da = buf[idx + 3] as f32;

    buf[idx] = (sb + db * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (sg + dg * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (sr + dr * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 3] = (sa * 255.0 + da * inv).round().clamp(0.0, 255.0) as u8;
}

fn blit_premultiplied_bgra(dst: &mut [u8], dst_w: u32, dst_h: u32, rect: Rect, src: &[u8]) {
    let src_w = rect.w.max(0) as u32;
    let src_h = rect.h.max(0) as u32;
    for sy in 0..src_h {
        let dy = rect.y + sy as i32;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        for sx in 0..src_w {
            let dx = rect.x + sx as i32;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let s_idx = ((sy as usize) * (src_w as usize) + (sx as usize)) * 4;
            let sa_u8 = src[s_idx + 3];
            if sa_u8 == 0 {
                continue;
            }
            let d_idx = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
            let inv = 1.0 - (sa_u8 as f32 / 255.0);
            dst[d_idx] = (src[s_idx] as f32 + dst[d_idx] as f32 * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            dst[d_idx + 1] = (src[s_idx + 1] as f32 + dst[d_idx + 1] as f32 * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            dst[d_idx + 2] = (src[s_idx + 2] as f32 + dst[d_idx + 2] as f32 * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            dst[d_idx + 3] = (sa_u8 as f32 + dst[d_idx + 3] as f32 * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sharp_border(
    buf: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    ox: i32,
    oy: i32,
    w: u32,
    h: u32,
    thickness: i32,
    bgra: [u8; 4],
) {
    // Center the stroke on the image perimeter: half outside, half inside.
    let outer = thickness / 2;
    let inner = thickness - outer;
    let left = ox - outer;
    let right = ox + w as i32 + outer;
    let top = oy - outer;
    let bottom = oy + h as i32 + outer;

    for y in top..bottom {
        for x in left..right {
            let on_edge = x < ox + inner
                || x >= ox + w as i32 - inner
                || y < oy + inner
                || y >= oy + h as i32 - inner;
            if on_edge {
                blend_straight_pixel_bgra(buf, surf_w, surf_h, x, y, bgra);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_corner_dots(
    buf: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    ox: f32,
    oy: f32,
    w: f32,
    h: f32,
    radius: f32,
    bgra: [u8; 4],
) {
    let r = radius.min(w * 0.25).min(h * 0.25);
    // Centered directly on the 4 image corners.
    let centers = [
        (ox, oy),
        (ox + w, oy),
        (ox, oy + h),
        (ox + w, oy + h),
    ];
    let span = r.ceil() as i32 + 1;

    for (cx, cy) in centers {
        let min_x = (cx.floor() as i32 - span).max(0);
        let max_x = (cx.ceil() as i32 + span).min(surf_w as i32 - 1);
        let min_y = (cy.floor() as i32 - span).max(0);
        let max_y = (cy.ceil() as i32 + span).min(surf_h as i32 - 1);
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let dx = (x as f32 + 0.5) - cx;
                let dy = (y as f32 + 0.5) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let mut c = bgra;
                    c[3] = (c[3] as f32 * cov).round() as u8;
                    blend_straight_pixel_bgra(buf, surf_w, surf_h, x, y, c);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_prioritizes_buttons_and_respects_lock() {
        // Unlocked hovered: top-right button zone hits Close button.
        assert_eq!(
            hit_test_pin(278, 18, 300, 200, true, false),
            HitZone::Button(ChromeButton::Close)
        );
        // Unlocked hovered: centered bottom-right dot (even slightly outside image) hits resize.
        assert_eq!(
            hit_test_pin(302, 202, 300, 200, true, false),
            HitZone::Resize(ResizeEdge::BottomRight)
        );
        // Locked hovered: top-right button zone hits Lock button; edges do NOT resize.
        assert_eq!(
            hit_test_pin(278, 18, 300, 200, true, true),
            HitZone::Button(ChromeButton::Lock)
        );
        assert_eq!(
            hit_test_pin(296, 196, 300, 200, true, true),
            HitZone::Body
        );
    }

    #[test]
    fn render_pin_bgra_outputs_sharp_corners_and_expected_alpha() {
        let img = RgbaImage::from_pixel(32, 32, image::Rgba([200, 100, 50, 255]));
        let buf = render_pin_bgra(&img, 100, 80, 0.5, false, false, false);
        let (sw, sh) = padded_surface_size(100, 80);
        assert_eq!(buf.len(), (sw * sh * 4) as usize);
        // Outer padding pixel (0, 0) is fully transparent when not hovered.
        assert_eq!(buf[3], 0);
        // Image top-left corner pixel (HANDLE_PAD, HANDLE_PAD) is sharp & opaque (scaled by 0.5).
        let corner = ((HANDLE_PAD as usize) * (sw as usize) + (HANDLE_PAD as usize)) * 4;
        assert!((120..=135).contains(&buf[corner + 3]));
        // Image center pixel should also have ~50% premultiplied alpha.
        let center = ((40 + HANDLE_PAD as usize) * (sw as usize) + (50 + HANDLE_PAD as usize)) * 4;
        assert!((120..=135).contains(&buf[center + 3]));
    }
}
