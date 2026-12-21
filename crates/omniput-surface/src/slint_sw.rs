//! Multi-window Slint software renderer platform adapters and pixel conversion
//! helpers for Wayland `wl_shm` surface modules.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter};

/// Converts Slint premultiplied RGBA pixels into Wayland `wl_shm::Format::Argb8888`
/// bytes (native-endian `0xAARRGGBB`, i.e. `[B, G, R, A]` on little-endian hosts).
pub fn premultiplied_rgba_to_bgra(pixels: &[PremultipliedRgbaColor], out: &mut [u8]) {
    let (chunks, _) = out.as_chunks_mut::<4>();
    for (px, dst) in pixels.iter().zip(chunks) {
        let word = (u32::from(px.alpha) << 24)
            | (u32::from(px.red) << 16)
            | (u32::from(px.green) << 8)
            | u32::from(px.blue);
        *dst = word.to_ne_bytes();
    }
}

/// Slint [`Platform`] implementation backed by freshly created
/// [`MinimalSoftwareWindow`] instances.
///
/// Each created Slint window pushes its underlying [`MinimalSoftwareWindow`]
/// into `windows` in creation order so the caller can pop and drive them from
/// a custom Wayland event loop.
pub struct MultiWindowPlatform {
    windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    start: Instant,
}

impl MultiWindowPlatform {
    pub fn new(windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>) -> Self {
        Self {
            windows,
            start: Instant::now(),
        }
    }
}

impl Platform for MultiWindowPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.windows.borrow_mut().push_back(Rc::clone(&win));
        Ok(win)
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

/// Slint [`Platform`] implementation that serves pre-created
/// [`MinimalSoftwareWindow`] adapters from `windows` in FIFO order, falling
/// back to a new `ReusedBuffer` window when the queue is empty.
pub struct PreseededWindowPlatform {
    windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    start: Instant,
}

impl PreseededWindowPlatform {
    pub fn new(windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>) -> Self {
        Self {
            windows,
            start: Instant::now(),
        }
    }
}

impl Platform for PreseededWindowPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let sw = self
            .windows
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer));
        Ok(sw as Rc<dyn WindowAdapter>)
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplied_rgba_to_bgra_packs_native_argb8888() {
        let pixels = [PremultipliedRgbaColor {
            red: 0x11,
            green: 0x22,
            blue: 0x33,
            alpha: 0x44,
        }];
        let mut out = [0u8; 4];
        premultiplied_rgba_to_bgra(&pixels, &mut out);
        assert_eq!(out, 0x4411_2233u32.to_ne_bytes());
    }
}
