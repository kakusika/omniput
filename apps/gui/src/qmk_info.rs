//! Pure QMK `info.json` physical geometry and `keymap.json` parser.
//!
//! This module is intentionally decoupled from any application-specific key
//! mapping or protocol types so it can be reused directly by generic keyboard
//! visualization components.
//!
//! Supported formats:
//! - Standard QMK `info.json` (`keyboard_name`, `layouts.<NAME>.layout[]`)
//!   with optional key dimensions (`w`, `h`), matrix coordinates (`matrix`),
//!   labels (`label`), and rotation parameters (`r`, `rx`, `ry`).
//! - Standard QMK Configurator `keymap.json` (`keyboard`, `layout`, `layers`).

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;

/// Errors produced when parsing or normalizing a QMK `info.json` or `keymap.json` file.
#[derive(Debug)]
pub enum QmkInfoError {
    /// Underlying JSON syntax or schema error.
    Json(serde_json::Error),
    /// The `info.json` file declared no entries in `layouts`.
    NoLayouts,
    /// A layout entry contained zero keys.
    EmptyLayout(String),
    /// A key declared non-positive or non-finite coordinates or dimensions.
    InvalidKeyGeometry {
        layout: String,
        index: usize,
        reason: &'static str,
    },
}

impl fmt::Display for QmkInfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(err) => write!(f, "invalid QMK JSON: {err}"),
            Self::NoLayouts => f.write_str("QMK info.json contains no layouts"),
            Self::EmptyLayout(name) => write!(f, "QMK layout `{name}` contains no keys"),
            Self::InvalidKeyGeometry {
                layout,
                index,
                reason,
            } => write!(f, "QMK layout `{layout}` key #{index}: {reason}"),
        }
    }
}

impl std::error::Error for QmkInfoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for QmkInfoError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

/// Raw deserialized QMK `info.json` document.
#[derive(Debug, Clone, Deserialize)]
pub struct QmkInfoFile {
    pub keyboard_name: Option<String>,
    #[serde(default)]
    pub layouts: BTreeMap<String, QmkLayoutDef>,
}

/// Single layout entry under `layouts` in a QMK `info.json` file.
#[derive(Debug, Clone, Deserialize)]
pub struct QmkLayoutDef {
    pub layout: Vec<QmkKeyDef>,
}

/// Single physical key entry in a QMK `info.json` layout array.
#[derive(Debug, Clone, Deserialize)]
pub struct QmkKeyDef {
    pub label: Option<String>,
    pub matrix: Option<[u8; 2]>,
    pub x: f32,
    pub y: f32,
    pub w: Option<f32>,
    pub h: Option<f32>,
    pub r: Option<f32>,
    pub rx: Option<f32>,
    pub ry: Option<f32>,
}

/// Normalized physical geometry of a single keycap in key-unit (`u`) coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyGeometry {
    /// Optional legend or identifier from `info.json`.
    pub label: Option<String>,
    /// Optional `[row, col]` switch matrix coordinate.
    pub matrix: Option<[u8; 2]>,
    /// Normalized left edge in key units (`u`), shifted so layout `min_x == 0.0`.
    pub x: f32,
    /// Normalized top edge in key units (`u`), shifted so layout `min_y == 0.0`.
    pub y: f32,
    /// Width in key units (`u`), defaulting to `1.0`.
    pub w: f32,
    /// Height in key units (`u`), defaulting to `1.0`.
    pub h: f32,
    /// Clockwise rotation angle in degrees (`0.0` when unrotated).
    pub r: f32,
}

/// Normalized physical keyboard layout parsed from a QMK `info.json` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardLayout {
    pub keyboard_name: Option<String>,
    pub layout_name: String,
    pub width_u: f32,
    pub height_u: f32,
    pub keys: Vec<KeyGeometry>,
}

/// Standard QMK Configurator `keymap.json` document.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QmkKeymapJson {
    pub keyboard: Option<String>,
    pub layout: Option<String>,
    #[serde(default)]
    pub layers: Vec<Vec<String>>,
}

impl QmkKeymapJson {
    /// Returns the base layer (layer 0), if present.
    #[must_use]
    pub fn base_layer(&self) -> Option<&[String]> {
        self.layers.first().map(Vec::as_slice)
    }
}

/// Parses a raw QMK `info.json` document without normalizing coordinates.
pub fn parse_info_file(src: &str) -> Result<QmkInfoFile, QmkInfoError> {
    let file: QmkInfoFile = serde_json::from_str(src)?;
    if file.layouts.is_empty() {
        return Err(QmkInfoError::NoLayouts);
    }
    Ok(file)
}

/// Parses a standard QMK `info.json` document and returns normalized layouts in
/// deterministic layout-name order.
pub fn parse_info_json(src: &str) -> Result<Vec<KeyboardLayout>, QmkInfoError> {
    let file = parse_info_file(src)?;
    let mut layouts = Vec::with_capacity(file.layouts.len());
    for (layout_name, def) in file.layouts {
        let normalized = normalize_layout(file.keyboard_name.clone(), layout_name, &def)?;
        layouts.push(normalized);
    }
    Ok(layouts)
}

/// Parses a standard QMK Configurator `keymap.json` document.
pub fn parse_keymap_json(src: &str) -> Result<QmkKeymapJson, QmkInfoError> {
    Ok(serde_json::from_str(src)?)
}

fn rotate_point(px: f32, py: f32, ox: f32, oy: f32, angle_deg: f32) -> (f32, f32) {
    let rad = angle_deg.to_radians();
    let cos_r = rad.cos();
    let sin_r = rad.sin();
    let dx = px - ox;
    let dy = py - oy;
    (ox + dx * cos_r - dy * sin_r, oy + dx * sin_r + dy * cos_r)
}

fn clamp_zero(value: f32) -> f32 {
    if value.abs() < 1e-6 { 0.0 } else { value }
}

fn normalize_layout(
    keyboard_name: Option<String>,
    layout_name: String,
    def: &QmkLayoutDef,
) -> Result<KeyboardLayout, QmkInfoError> {
    if def.layout.is_empty() {
        return Err(QmkInfoError::EmptyLayout(layout_name));
    }

    let mut positioned = Vec::with_capacity(def.layout.len());
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for (index, key) in def.layout.iter().enumerate() {
        let w = key.w.unwrap_or(1.0);
        let h = key.h.unwrap_or(1.0);
        let r = key.r.unwrap_or(0.0);

        if !key.x.is_finite() || !key.y.is_finite() {
            return Err(QmkInfoError::InvalidKeyGeometry {
                layout: layout_name,
                index,
                reason: "x and y must be finite numbers",
            });
        }
        if !w.is_finite() || w <= 0.0 || !h.is_finite() || h <= 0.0 {
            return Err(QmkInfoError::InvalidKeyGeometry {
                layout: layout_name,
                index,
                reason: "w and h must be positive finite numbers",
            });
        }
        if !r.is_finite()
            || key.rx.is_some_and(|v| !v.is_finite())
            || key.ry.is_some_and(|v| !v.is_finite())
        {
            return Err(QmkInfoError::InvalidKeyGeometry {
                layout: layout_name,
                index,
                reason: "rotation parameters must be finite numbers",
            });
        }

        let (x, y) = if r != 0.0 {
            // Per QMK info.json conventions: when either rx or ry is specified,
            // omitted origin axes default to 0.0; if both are omitted, rotate
            // around the key's own center.
            let (ox, oy) = match (key.rx, key.ry) {
                (None, None) => (key.x + w * 0.5, key.y + h * 0.5),
                (rx, ry) => (rx.unwrap_or(0.0), ry.unwrap_or(0.0)),
            };

            let (cx, cy) = rotate_point(key.x + w * 0.5, key.y + h * 0.5, ox, oy, r);
            let placed_x = cx - w * 0.5;
            let placed_y = cy - h * 0.5;

            // Expand layout bounds to enclose both the rotated corners and the
            // axis-aligned rect centered at the rotated key center.
            let corners = [
                (key.x, key.y),
                (key.x + w, key.y),
                (key.x, key.y + h),
                (key.x + w, key.y + h),
            ];
            for (px, py) in corners {
                let (rx_p, ry_p) = rotate_point(px, py, ox, oy, r);
                min_x = min_x.min(rx_p);
                min_y = min_y.min(ry_p);
                max_x = max_x.max(rx_p);
                max_y = max_y.max(ry_p);
            }
            min_x = min_x.min(placed_x);
            min_y = min_y.min(placed_y);
            max_x = max_x.max(placed_x + w);
            max_y = max_y.max(placed_y + h);

            (placed_x, placed_y)
        } else {
            min_x = min_x.min(key.x);
            min_y = min_y.min(key.y);
            max_x = max_x.max(key.x + w);
            max_y = max_y.max(key.y + h);
            (key.x, key.y)
        };

        positioned.push(KeyGeometry {
            label: key.label.clone(),
            matrix: key.matrix,
            x,
            y,
            w,
            h,
            r,
        });
    }

    for key in &mut positioned {
        key.x = clamp_zero(key.x - min_x);
        key.y = clamp_zero(key.y - min_y);
    }

    let width_u = clamp_zero(max_x - min_x);
    let height_u = clamp_zero(max_y - min_y);

    Ok(KeyboardLayout {
        keyboard_name,
        layout_name,
        width_u,
        height_u,
        keys: positioned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_layouts_with_optional_dimensions_and_normalization() {
        let json = r#"{
            "keyboard_name": "Sample Split",
            "layouts": {
                "LAYOUT_b": {
                    "layout": [
                        { "label": "Tab", "matrix": [0, 0], "x": 1.0, "y": 2.0, "w": 1.5 },
                        { "label": "Q", "matrix": [0, 1], "x": 2.5, "y": 2.0 }
                    ]
                },
                "LAYOUT_a": {
                    "layout": [
                        { "x": -0.5, "y": 0.5, "h": 2.0 }
                    ]
                }
            }
        }"#;

        let layouts = parse_info_json(json).expect("valid info.json");
        assert_eq!(layouts.len(), 2);

        // BTreeMap yields deterministic alphabetical order.
        let a = &layouts[0];
        assert_eq!(a.keyboard_name.as_deref(), Some("Sample Split"));
        assert_eq!(a.layout_name, "LAYOUT_a");
        assert_eq!(a.keys.len(), 1);
        assert_eq!(a.keys[0].x, 0.0);
        assert_eq!(a.keys[0].y, 0.0);
        assert_eq!(a.keys[0].w, 1.0);
        assert_eq!(a.keys[0].h, 2.0);
        assert_eq!(a.width_u, 1.0);
        assert_eq!(a.height_u, 2.0);

        let b = &layouts[1];
        assert_eq!(b.layout_name, "LAYOUT_b");
        assert_eq!(b.keys.len(), 2);
        assert_eq!(b.keys[0].label.as_deref(), Some("Tab"));
        assert_eq!(b.keys[0].matrix, Some([0, 0]));
        assert_eq!(b.keys[0].x, 0.0);
        assert_eq!(b.keys[0].y, 0.0);
        assert_eq!(b.keys[0].w, 1.5);
        assert_eq!(b.keys[0].h, 1.0);
        assert_eq!(b.keys[1].x, 1.5);
        assert_eq!(b.keys[1].y, 0.0);
        assert_eq!(b.width_u, 2.5);
        assert_eq!(b.height_u, 1.0);
    }

    #[test]
    fn rotates_keys_around_origin_and_normalizes_bounds() {
        // Rotate a 1x1 key centered at (2.0, 0.0) by 90 degrees clockwise around (0.0, 0.0).
        // Center (2.0, 0.0) -> (0.0, 2.0), so unshifted top-left is (-0.5, 1.5).
        // After normalizing with the unrotated anchor at (0.0, 0.0), min_x = -0.5 shifts +0.5.
        let json = r#"{
            "keyboard_name": "Rotated Thumb",
            "layouts": {
                "LAYOUT": {
                    "layout": [
                        { "label": "Anchor", "x": 0.0, "y": 0.0 },
                        { "label": "Thumb", "x": 1.5, "y": -0.5, "w": 1.0, "h": 1.0, "r": 90.0, "rx": 0.0, "ry": 0.0 }
                    ]
                }
            }
        }"#;

        let layouts = parse_info_json(json).expect("valid rotated info.json");
        let layout = &layouts[0];
        assert_eq!(layout.keys.len(), 2);

        let anchor = &layout.keys[0];
        let thumb = &layout.keys[1];

        assert!((anchor.x - 0.5).abs() < 1e-4, "anchor.x = {}", anchor.x);
        assert!((anchor.y - 0.0).abs() < 1e-4, "anchor.y = {}", anchor.y);
        assert!((thumb.x - 0.0).abs() < 1e-4, "thumb.x = {}", thumb.x);
        assert!((thumb.y - 1.5).abs() < 1e-4, "thumb.y = {}", thumb.y);
        assert_eq!(thumb.r, 90.0);
        assert!((layout.width_u - 1.5).abs() < 1e-4);
        assert!((layout.height_u - 2.5).abs() < 1e-4);
    }

    #[test]
    fn rotates_in_place_when_rx_and_ry_are_omitted() {
        let json = r#"{
            "layouts": {
                "LAYOUT": {
                    "layout": [
                        { "label": "InPlace", "x": 2.0, "y": 3.0, "w": 1.0, "h": 1.0, "r": 15.0 }
                    ]
                }
            }
        }"#;

        let layouts = parse_info_json(json).expect("valid in-place rotation");
        let layout = &layouts[0];
        assert_eq!(layout.keys.len(), 1);
        let k = &layout.keys[0];
        assert!(k.x >= 0.0 && k.y >= 0.0);
        assert!(k.x + k.w <= layout.width_u + 1e-4);
        assert!(k.y + k.h <= layout.height_u + 1e-4);
        assert_eq!(k.r, 15.0);
    }

    #[test]
    fn parses_standard_qmk_keymap_json() {
        let json = r#"{
            "keyboard": "crkbd/rev1",
            "layout": "LAYOUT_split_3x6_3",
            "layers": [
                ["KC_TAB", "KC_Q", "KC_W"],
                ["KC_TRNS", "KC_1", "KC_2"]
            ]
        }"#;

        let keymap = parse_keymap_json(json).expect("valid keymap.json");
        assert_eq!(keymap.keyboard.as_deref(), Some("crkbd/rev1"));
        assert_eq!(keymap.layout.as_deref(), Some("LAYOUT_split_3x6_3"));
        assert_eq!(keymap.base_layer(), Some(&["KC_TAB".into(), "KC_Q".into(), "KC_W".into()][..]));
    }

    #[test]
    fn rejects_malformed_or_empty_info_json() {
        assert!(matches!(parse_info_json("not json"), Err(QmkInfoError::Json(_))));
        assert!(matches!(
            parse_info_json(r#"{"keyboard_name": "Empty", "layouts": {}}"#),
            Err(QmkInfoError::NoLayouts)
        ));
        assert!(matches!(
            parse_info_json(r#"{"layouts": {"LAYOUT": {"layout": []}}}"#),
            Err(QmkInfoError::EmptyLayout(_))
        ));
        assert!(matches!(
            parse_info_json(r#"{"layouts": {"LAYOUT": {"layout": [{"x": 0.0, "y": 0.0, "w": 0.0}]}}}"#),
            Err(QmkInfoError::InvalidKeyGeometry { .. })
        ));
    }
}
