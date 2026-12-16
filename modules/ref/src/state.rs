//! Persistent per-PC session state (`ref-state.ctmt`) and geometry helpers for `omniput-ref`.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const STATE_FILE_NAME: &str = "ref-state.ctmt";
const CACHE_DIR_NAME: &str = "ref-cache";
const STATE_HEADER: &str = "// Managed by omniput-ref. Local pinned reference image session.\n";

pub const MIN_PIN_SIZE: u32 = 64;
pub const DEFAULT_INITIAL_MAX_SIDE: u32 = 420;
pub const MIN_OPACITY: f32 = 0.15;
pub const MAX_OPACITY: f32 = 1.0;
pub const OPACITY_STEP: f32 = 0.1;

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a unique local pin ID.
pub fn generate_pin_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ref-{ms}-{seq}")
}

/// Clamps an opacity value to `[MIN_OPACITY, MAX_OPACITY]`.
pub fn clamp_opacity(v: f32) -> f32 {
    if !v.is_finite() {
        return MAX_OPACITY;
    }
    v.clamp(MIN_OPACITY, MAX_OPACITY)
}

/// Persistent metadata for a single pinned reference image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedImageEntry {
    pub id: String,
    pub image_path: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_cached: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub natural_width: u32,
    pub natural_height: u32,
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_h: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub grayscale: bool,
}

const fn is_false(v: &bool) -> bool {
    !*v
}

const fn default_opacity() -> f32 {
    MAX_OPACITY
}

impl PinnedImageEntry {
    /// Computes an aspect-ratio-preserving initial size fitted within `max_side`.
    pub fn initial_size(nat_w: u32, nat_h: u32, max_side: u32) -> (u32, u32) {
        let nw = nat_w.max(1) as f64;
        let nh = nat_h.max(1) as f64;
        let max_f = max_side.max(MIN_PIN_SIZE) as f64;
        let scale = (max_f / nw.max(nh)).min(1.0);
        let mut w = (nw * scale).round() as u32;
        let mut h = (nh * scale).round() as u32;
        if w < MIN_PIN_SIZE || h < MIN_PIN_SIZE {
            let up = (MIN_PIN_SIZE as f64 / nw.min(nh)).max(1.0);
            w = (nw * up).round() as u32;
            h = (nh * up).round() as u32;
        }
        (w.max(MIN_PIN_SIZE), h.max(MIN_PIN_SIZE))
    }

    /// Computes the new `(x, y, width, height)` for an aspect-ratio-preserving
    /// resize from `(start_x, start_y, start_w, start_h)` given pointer delta `(dx, dy)`.
    ///
    /// Diagonal drags project `(raw_w, raw_h)` onto the starting diagonal `(sw, sh)`
    /// for smooth, monotonic scaling without axis-switching jumps.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_aspect_resize(
        start_x: i32,
        start_y: i32,
        start_w: u32,
        start_h: u32,
        nat_w: u32,
        nat_h: u32,
        edge: crate::render::ResizeEdge,
        dx: i32,
        dy: i32,
        max_w: u32,
        max_h: u32,
    ) -> (i32, i32, u32, u32) {
        use crate::render::ResizeEdge;

        let sw = start_w.max(1) as f64;
        let sh = start_h.max(1) as f64;
        let denom = sw * sw + sh * sh;

        let (raw_scale, anchor_right, anchor_bottom) = match edge {
            ResizeEdge::Right => ((sw + dx as f64) / sw, false, false),
            ResizeEdge::Left => ((sw - dx as f64) / sw, true, false),
            ResizeEdge::Bottom => ((sh + dy as f64) / sh, false, false),
            ResizeEdge::Top => ((sh - dy as f64) / sh, false, true),
            ResizeEdge::BottomRight => {
                let rw = sw + dx as f64;
                let rh = sh + dy as f64;
                ((rw * sw + rh * sh) / denom, false, false)
            }
            ResizeEdge::BottomLeft => {
                let rw = sw - dx as f64;
                let rh = sh + dy as f64;
                ((rw * sw + rh * sh) / denom, true, false)
            }
            ResizeEdge::TopRight => {
                let rw = sw + dx as f64;
                let rh = sh - dy as f64;
                ((rw * sw + rh * sh) / denom, false, true)
            }
            ResizeEdge::TopLeft => {
                let rw = sw - dx as f64;
                let rh = sh - dy as f64;
                ((rw * sw + rh * sh) / denom, true, true)
            }
        };

        let aspect = (nat_w.max(1) as f64) / (nat_h.max(1) as f64);
        let max_wf = max_w.max(MIN_PIN_SIZE) as f64;
        let max_hf = max_h.max(MIN_PIN_SIZE) as f64;
        let min_scale = (MIN_PIN_SIZE as f64 / sw).max(MIN_PIN_SIZE as f64 / sh);
        let max_scale = (max_wf / sw).min(max_hf / sh).max(min_scale);
        let s = raw_scale.clamp(min_scale, max_scale);

        let new_w = (sw * s)
            .round()
            .clamp(MIN_PIN_SIZE as f64, max_wf) as u32;
        let new_h = ((new_w as f64) / aspect)
            .round()
            .clamp(MIN_PIN_SIZE as f64, max_hf) as u32;

        let new_x = if anchor_right {
            start_x + (start_w as i32 - new_w as i32)
        } else {
            start_x
        };
        let new_y = if anchor_bottom {
            start_y + (start_h as i32 - new_h as i32)
        } else {
            start_y
        };
        (new_x, new_y, new_w, new_h)
    }

    /// Computes a new `(width, height)` preserving the natural aspect ratio from
    /// a requested `(target_w, target_h)`, clamped to `[MIN_PIN_SIZE, max_w/max_h]`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn aspect_fit_size(
        &self,
        target_w: u32,
        target_h: u32,
        prefer_width: bool,
        max_w: u32,
        max_h: u32,
    ) -> (u32, u32) {
        let aspect = (self.natural_width.max(1) as f64) / (self.natural_height.max(1) as f64);
        let max_wf = max_w.max(MIN_PIN_SIZE) as f64;
        let max_hf = max_h.max(MIN_PIN_SIZE) as f64;

        let (mut w, mut h) = if prefer_width {
            let wf = (target_w.max(MIN_PIN_SIZE) as f64).min(max_wf);
            (wf, wf / aspect)
        } else {
            let hf = (target_h.max(MIN_PIN_SIZE) as f64).min(max_hf);
            (hf * aspect, hf)
        };

        if w > max_wf {
            let s = max_wf / w;
            w *= s;
            h *= s;
        }
        if h > max_hf {
            let s = max_hf / h;
            w *= s;
            h *= s;
        }
        if w < MIN_PIN_SIZE as f64 {
            let s = MIN_PIN_SIZE as f64 / w.max(1.0);
            w *= s;
            h *= s;
        }
        if h < MIN_PIN_SIZE as f64 {
            let s = MIN_PIN_SIZE as f64 / h.max(1.0);
            w *= s;
            h *= s;
        }
        (
            (w.round() as u32).clamp(MIN_PIN_SIZE, max_w.max(MIN_PIN_SIZE)),
            (h.round() as u32).clamp(MIN_PIN_SIZE, max_h.max(MIN_PIN_SIZE)),
        )
    }
}

/// Full local session state for `omniput-ref`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefState {
    #[serde(default, skip_serializing_if = "is_false")]
    pub all_hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<PinnedImageEntry>,
}

impl RefState {
    pub fn is_empty(&self) -> bool {
        !self.all_hidden && self.pins.is_empty()
    }

    /// Moves the pin with `id` to the end of `pins` (topmost Z-order).
    pub fn bring_to_front(&mut self, id: &str) -> bool {
        let Some(idx) = self.pins.iter().position(|p| p.id == id) else {
            return false;
        };
        if idx + 1 == self.pins.len() {
            return false;
        }
        let item = self.pins.remove(idx);
        self.pins.push(item);
        true
    }

    /// Removes the pin with `id`, returning the removed entry (so callers can
    /// delete cached PNG files if `is_cached` is true).
    pub fn remove_pin(&mut self, id: &str) -> Option<PinnedImageEntry> {
        let idx = self.pins.iter().position(|p| p.id == id)?;
        Some(self.pins.remove(idx))
    }

    /// Computes a non-overlapping cascaded position inside `(work_x, work_y, work_w, work_h)`.
    pub fn next_cascade_position(
        &self,
        pin_w: u32,
        pin_h: u32,
        work_area: (i32, i32, u32, u32),
    ) -> (i32, i32) {
        let (wx, wy, ww, wh) = work_area;
        let margin = 36i32;
        let step = 28i32;
        let count = self.pins.len() as i32;
        let span_x = (ww as i32 - pin_w as i32 - margin * 2).max(step);
        let span_y = (wh as i32 - pin_h as i32 - margin * 2).max(step);
        let offset_x = (count * step) % span_x;
        let offset_y = (count * step) % span_y;
        let x = wx + margin + offset_x;
        let y = wy + margin + offset_y;
        (x, y)
    }
}

/// Returns the default per-user state directory:
/// - Linux / Unix: `$XDG_STATE_HOME/omniput` (fallback `$HOME/.local/state/omniput`)
/// - Windows: `%LOCALAPPDATA%\omniput`
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let local = env::var_os("LOCALAPPDATA")?;
        if local.is_empty() {
            return None;
        }
        Some(PathBuf::from(local).join("omniput"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(state_home) = env::var_os("XDG_STATE_HOME")
            && !state_home.is_empty()
        {
            return Some(PathBuf::from(state_home).join("omniput"));
        }
        let home = env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        Some(PathBuf::from(home).join(".local").join("state").join("omniput"))
    }
}

pub fn default_state_path() -> Option<PathBuf> {
    default_state_dir().map(|d| d.join(STATE_FILE_NAME))
}

pub fn default_cache_dir() -> Option<PathBuf> {
    default_state_dir().map(|d| d.join(CACHE_DIR_NAME))
}

/// Loads [`RefState`] from `path`, returning default state if absent or malformed.
pub fn load_state(path: &Path) -> RefState {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return RefState::default(),
        Err(err) => {
            eprintln!("omniput-ref: failed to read state {}: {err}", path.display());
            return RefState::default();
        }
    };

    match cotomet::parse_file(&raw) {
        Ok(parsed) => match cotomet::from_value::<RefState>(parsed.body) {
            Ok(mut st) => {
                for pin in &mut st.pins {
                    pin.opacity = clamp_opacity(pin.opacity);
                    pin.width = pin.width.max(MIN_PIN_SIZE);
                    pin.height = pin.height.max(MIN_PIN_SIZE);
                }
                st
            }
            Err(err) => {
                eprintln!(
                    "omniput-ref: ignoring invalid state in {}: {err}",
                    path.display()
                );
                RefState::default()
            }
        },
        Err(err) => {
            eprintln!(
                "omniput-ref: ignoring malformed state in {}: {err}",
                path.display()
            );
            RefState::default()
        }
    }
}

pub fn load_ref_state() -> RefState {
    default_state_path()
        .map(|p| load_state(&p))
        .unwrap_or_default()
}

/// Persists `state` atomically to `path` (or removes `path` when empty).
pub fn save_state(path: &Path, state: &RefState) -> io::Result<()> {
    if state.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    let body = cotomet::to_string(state).map_err(io::Error::other)?;
    let mut rendered = String::with_capacity(STATE_HEADER.len() + body.len() + 1);
    rendered.push_str(STATE_HEADER);
    rendered.push_str(&body);
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(STATE_FILE_NAME);
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, rendered.as_bytes())?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn save_ref_state(state: &RefState) {
    let Some(path) = default_state_path() else {
        return;
    };
    if let Err(err) = save_state(&path, state) {
        eprintln!("omniput-ref: failed to save state {}: {err}", path.display());
    }
}

/// Deletes the cached image file for a removed entry if it was created inside the cache directory.
pub fn cleanup_cached_entry(entry: &PinnedImageEntry) {
    if entry.is_cached {
        let _ = fs::remove_file(&entry.image_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir()
            .join(format!("omniput-ref-state-{tag}-{}-{stamp}", std::process::id()))
            .join(STATE_FILE_NAME)
    }

    #[test]
    fn state_save_load_round_trip() {
        let path = temp_path("roundtrip");
        assert_eq!(load_state(&path), RefState::default());

        let mut st = RefState {
            all_hidden: false,
            pins: vec![PinnedImageEntry {
                id: "ref-1".to_string(),
                image_path: "/tmp/a.png".to_string(),
                is_cached: true,
                x: 120,
                y: 80,
                width: 300,
                height: 200,
                natural_width: 600,
                natural_height: 400,
                opacity: 0.75,
                locked: true,
                flip_h: false,
                grayscale: false,
            }],
        };
        save_state(&path, &st).expect("save");
        let loaded = load_state(&path);
        assert_eq!(loaded, st);

        st.pins.clear();
        save_state(&path, &st).expect("clear");
        assert!(!path.exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn initial_size_and_aspect_fit_preserve_ratio() {
        assert_eq!(PinnedImageEntry::initial_size(1200, 600, 400), (400, 200));
        assert_eq!(PinnedImageEntry::initial_size(200, 100, 400), (200, 100));

        let entry = PinnedImageEntry {
            id: "ref-1".to_string(),
            image_path: String::new(),
            is_cached: false,
            x: 0,
            y: 0,
            width: 400,
            height: 200,
            natural_width: 1200,
            natural_height: 600,
            opacity: 1.0,
            locked: false,
            flip_h: false,
            grayscale: false,
        };
        assert_eq!(entry.aspect_fit_size(300, 999, true, 1920, 1080), (300, 150));
        assert_eq!(entry.aspect_fit_size(999, 250, false, 1920, 1080), (500, 250));

        // Diagonal resize projects smoothly onto the diagonal without axis-switching jumps.
        let (x1, y1, w1, h1) = PinnedImageEntry::compute_aspect_resize(
            100,
            100,
            400,
            200,
            1200,
            600,
            crate::render::ResizeEdge::BottomRight,
            100,
            50,
            1920,
            1080,
        );
        assert_eq!((x1, y1, w1, h1), (100, 100, 500, 250));

        // TopLeft diagonal resize keeps bottom-right corner anchored at (500, 300).
        let (x2, y2, w2, h2) = PinnedImageEntry::compute_aspect_resize(
            100,
            100,
            400,
            200,
            1200,
            600,
            crate::render::ResizeEdge::TopLeft,
            -100,
            -50,
            1920,
            1080,
        );
        assert_eq!((x2, y2, w2, h2), (0, 50, 500, 250));
        assert_eq!((x2 + w2 as i32, y2 + h2 as i32), (500, 300));
    }
}
