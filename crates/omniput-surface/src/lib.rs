//! `omniput-surface`: shared desktop surface scaffolding for surface-based
//! external modules (`omniput-overlay`, `omniput-ref`, `omniput-drop`) and
//! Slint UI binaries (`omniput-gui`, `omniput-installer`).
//!
//! Centralizes platform plumbing that would otherwise be duplicated:
//! - [`uri_list`]: RFC 2483 `text/uri-list` drag-and-drop file path parser.
//! - [`picker`]: OS-native multi-file and folder picker dialogs.
//! - [`theme`]: system accent/scheme resolution via `origiri-theme`.
//! - [`slint_sw`]: multi-window Slint `MinimalSoftwareWindow` platform adapters
//!   and premultiplied RGBA -> Wayland ARGB8888 pixel conversion.
//! - [`wayland_shm`] (Linux): safe `memfd` + `wl_shm` ARGB8888 buffer wrapper.

pub mod picker;
pub mod slint_sw;
pub mod theme;
pub mod uri_list;
#[cfg(target_os = "linux")]
pub mod wayland_shm;
