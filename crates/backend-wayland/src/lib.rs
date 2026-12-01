//! `omniput-backend-wayland`: synchronous Wayland / wlroots backend for
//! `omniput-backend`, targeting Hyprland first.
//!
//! # Architecture & Design Decisions
//!
//! - **Dedicated synchronous `EventQueue` (no async runtime):**
//!   Per `tmtroot/architecture.tmt`, [`WaylandCaptureBackend`] and
//!   [`WaylandEmitBackend`] own their [`wayland_client::EventQueue`] directly on
//!   a dedicated OS thread (`!Send`/`!Sync`). Timed waiting uses
//!   `rustix::event::poll` on `ReadEventsGuard::connection_fd()`, and per-event
//!   dispatch drains pre-allocated `Vec` buffers (`pending_events`,
//!   `pending_hits`) and stack bitsets (`EvdevBitset`) without per-event heap
//!   allocation.
//!
//! - **`EdgeMonitor` trait extension on `omniput-backend`:**
//!   `CaptureBackend::grab` represents an active exclusive grab (`GrabGuard`).
//!   Idle screen-edge monitoring is modeled as a separate synchronous trait
//!   [`omniput_backend::EdgeMonitor`] because:
//!   1. Wayland layer-shell capture (`WaylandCaptureBackend`) and Windows hooks
//!      implement both `EdgeMonitor` and `CaptureBackend` on one connection,
//!      where `&mut self` held inside `GrabGuard` statically prevents idle edge
//!      monitoring during an active grab.
//!   2. Linux `inputd` pairs an evdev `CaptureBackend` with a Wayland
//!      layer-shell `EdgeMonitor` (`tmtroot/architecture.tmt`), so keeping them
//!      separate traits supports composition without forcing evdev backends to
//!      depend on Wayland.
//!   3. `EdgeMonitor` emits only [`omniput_backend::EdgeHit`] notifications,
//!      leaving [`omniput_backend::run_guarded`] and the `RawGuard`-before-stages
//!      guarantee intact on the grabbed input path.
//!
//! - **Capture (`WaylandCaptureBackend`):**
//!   - *Edge strips:* 1-pixel `zwlr_layer_surface_v1` strips on `Layer::Overlay`
//!     with `exclusive_zone(-1)` and `KeyboardInteractivity::None`. Multi-monitor
//!     geometry from `zxdg_output_v1` (with `wl_output` fallback) filters out
//!     interior edges shared between abutting outputs so triggers appear only on
//!     the outer desktop perimeter, and `wl_registry` hotplug events rebuild
//!     strips dynamically.
//!   - *Exclusive grab:* creates a fullscreen `Layer::Overlay` surface with
//!     `KeyboardInteractivity::Exclusive`, attaches
//!     `zwp_keyboard_shortcuts_inhibit_manager_v1::inhibit_shortcuts`, locks the
//!     pointer via `zwp_pointer_constraints_v1::lock_pointer`, hides the local
//!     cursor via `wl_pointer::set_cursor(serial, None, 0, 0)`, and reads
//!     unaccelerated deltas from `zwp_relative_pointer_v1::relative_motion`
//!     (carrying sub-pixel remainders in [`MotionAccumulator`]). Scroll prefers
//!     `wl_pointer::axis_value120` over `axis_discrete` over continuous `axis`
//!     within each `wl_pointer::frame`, inverting the vertical axis sign to
//!     match [`omniput_proto::Event::Scroll`] (`+vertical` = up/away).
//!   - *Re-trigger avoidance on release:* [`WaylandCaptureSession`] implements
//!     [`omniput_backend::GrabRelease`]. On drop it nudges the unlock position
//!     8px inward via `zwp_locked_pointer_v1::set_cursor_position_hint` before
//!     destroying all grab objects, restores strip input regions, and arms
//!     [`RetriggerGuard`] gated by a post-release `wl_display::sync` callback
//!     plus a cooldown (`250 ms` default). If the compositor still leaves the
//!     cursor on the 1px strip during that window, re-entry is latched until
//!     `wl_pointer::leave` fires on that strip; if the cursor moved away, the
//!     guard expires automatically after the cooldown.
//!
//! - **Emit (`WaylandEmitBackend`):**
//!   - Keeps one long-lived `zwlr_virtual_pointer_v1` and one long-lived
//!     `zwp_virtual_keyboard_v1` across the entire session (never recreated per
//!     event).
//!   - Mirrors the seat's `wl_keyboard::keymap` (with an `"us"` fallback if the
//!     seat has no physical keyboard yet) and ignores identical keymap updates to
//!     prevent compositor broadcast loops. Uses `xkbcommon` (`XkbTracker`) with
//!     1:1 balanced `EvdevBitset` key tracking to emit accurate `modifiers` on
//!     every transition and on `release_all`.
//!   - Scroll emission sends proportional continuous `axis` deltas (`delta_120 /
//!     120.0 * 15.0`, vertical sign inverted) on every sub-detent step, and
//!     switches to `axis_discrete` (carrying both `value` and integer `discrete`
//!     detents) whenever the signed 1/120-unit accumulator reaches `±120`, so
//!     smooth-scrolling clients receive every increment without double-counting
//!     while discrete clients receive detent ticks.
//!
//! - **Zero `unsafe`:**
//!   Keymap descriptors from `wl_keyboard::keymap` are read via safe
//!   `std::os::unix::fs::FileExt::read_exact_at` (`pread`) and compiled with
//!   `xkb::Keymap::new_from_string`; virtual keyboard keymaps and `wl_shm`
//!   buffers use `memfd::MemfdOptions`. Thus `unsafe_code = "forbid"` applies
//!   across the entire crate.

#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
pub mod emit;
#[cfg(target_os = "linux")]
pub mod error;
#[cfg(target_os = "linux")]
pub mod keymap;
pub mod math;
#[cfg(target_os = "linux")]
pub mod wayland_util;

#[cfg(target_os = "linux")]
pub use capture::{
    OutputInfo, StripAppearance, WaylandCaptureBackend, WaylandCaptureConfig, WaylandCaptureSession,
};
#[cfg(target_os = "linux")]
pub use emit::WaylandEmitBackend;
#[cfg(target_os = "linux")]
pub use error::WaylandError;
