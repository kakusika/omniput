//! Safe `memfd` + `wl_shm` ARGB8888 buffer wrapper for Wayland surface modules.

use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::AsFd;

use memfd::{FileSeal, Memfd, MemfdOptions};
use slint::platform::software_renderer::PremultipliedRgbaColor;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Dispatch, QueueHandle};

use crate::slint_sw::premultiplied_rgba_to_bgra;

/// Owns a sealed `memfd` backing file, its `wl_shm_pool`, and its `wl_buffer`.
///
/// Destroys the Wayland buffer and pool automatically on drop.
pub struct ShmBuffer {
    _memfd: Memfd,
    pool: WlShmPool,
    buffer: WlBuffer,
}

impl ShmBuffer {
    /// Creates an ARGB8888 Wayland SHM buffer from raw little-endian BGRA bytes.
    pub fn from_bgra<D>(
        shm: &WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        bgra: &[u8],
        label: &str,
    ) -> io::Result<Self>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let mfd = MemfdOptions::default()
            .allow_sealing(true)
            .create(label)
            .map_err(io::Error::other)?;
        let mut file = mfd.as_file();
        file.set_len(bgra.len() as u64)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(bgra)?;
        file.flush()?;
        let _ = mfd.add_seal(FileSeal::SealShrink);
        let pool = shm.create_pool(mfd.as_file().as_fd(), bgra.len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            Format::Argb8888,
            qh,
            (),
        );
        Ok(Self {
            _memfd: mfd,
            pool,
            buffer,
        })
    }

    /// Creates an ARGB8888 Wayland SHM buffer from Slint premultiplied RGBA pixels.
    pub fn from_premultiplied_rgba<D>(
        shm: &WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        pixels: &[PremultipliedRgbaColor],
        label: &str,
    ) -> io::Result<Self>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let mut bgra = vec![0u8; pixels.len() * 4];
        premultiplied_rgba_to_bgra(pixels, &mut bgra);
        Self::from_bgra(shm, qh, width, height, &bgra, label)
    }

    pub fn wl_buffer(&self) -> &WlBuffer {
        &self.buffer
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}
