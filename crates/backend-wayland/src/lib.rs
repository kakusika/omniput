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
//!   - *Event-driven ordering barrier and bidirectional cursor placement:*
//!     [`WaylandCaptureSession`] implements [`omniput_backend::GrabRelease`] and
//!     [`omniput_backend::CaptureSession::set_release_cursor_hint`]. On every
//!     release path (normal edge return, emergency/automatic center return,
//!     surface close, or fallback when surface dimensions are unknown), it sends
//!     `zwp_locked_pointer_v1::set_cursor_position_hint` (either `8 px` inward
//!     along the return edge via [`omniput_backend::ReleaseCursorHint::Edge`]
//!     clamped off perpendicular strips, or at the output center via
//!     [`omniput_backend::ReleaseCursorHint::Center`]) before destroying all
//!     grab objects, restores strip input regions, and arms
//!     [`wayland_util::PostReleaseBarrier`] gated strictly by the post-release
//!     `wl_display::sync` callback (no time cooldown and no latch-until-leave).
//!     Because requests on one Wayland connection execute in FIFO order and
//!     Hyprland applies the position hint immediately while locked, the cursor
//!     is already off every 1px strip when the strips are restored; strip enters
//!     are ignored only until `wl_callback::done` arrives, after which the first
//!     enter on any strip triggers immediately. Nothing persists in compositor
//!     state if the process is force-killed: closing the Wayland socket destroys
//!     all layer surfaces, pointer locks, and shortcut inhibitors.
//!   - *Controlled mode edge watching:* When
//!     [`omniput_backend::EdgeMonitor::set_controlled_mode`] enters
//!     `Controlled { entry_edge }`, all outer-edge 1px strips stay active (not
//!     suppressed) so `wl_pointer::enter` detects when the virtual-pointer-driven
//!     cursor reaches an outer return/hand-off edge, with no cooldown or
//!     latch-until-leave.
//!
//! - **Emit (`WaylandEmitBackend`):**
//!   - Keeps one long-lived `zwlr_virtual_pointer_v1` (created via
//!     `create_virtual_pointer(Some(&seat), ...)` without binding a single
//!     output) and one long-lived `zwp_virtual_keyboard_v1` across the entire
//!     session (never recreated per event).
//!   - *Entry cursor placement (`place_cursor`):* Binds `wl_output` and
//!     `zxdg_output_v1` to track every output's logical position and size.
//!     Because an unbound `zwlr_virtual_pointer_v1` on Hyprland normalizes
//!     `motion_absolute(time, x, y, x_extent, y_extent)` as `(x / x_extent, y / y_extent)`
//!     across the **combined global bounding box** `[min_x, max_x) × [min_y, max_y)`
//!     of all active outputs, [`math::virtual_pointer_edge_coords`] resolves the
//!     target pixel inward (`8 px`) off the outer edge segment of the
//!     multi-output desktop (clamped away from perpendicular 1px strips) and maps
//!     it into global bounding-box coordinates scaled by `256` so placement stays
//!     inside the target output and never lands on a strip or dead bounding-box
//!     gap.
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
//!   - *No blocking IPC on the emit thread:* `WaylandEmitBackend` never reads
//!     Hyprland settings or cursor positions on the emit thread. During an active
//!     pointer measurement, `set_pointer_measuring(true)` spawns
//!     [`hyprland::HyprlandMeasureThread`], which obtains the initial baseline
//!     `cursorpos` and subsequent samples on its own thread.
//!   - *Local takeover detection (Hyprland without `input` group):* While
//!     remotely controlled (`set_controlled_mode(true)`), `WaylandEmitBackend`
//!     spawns [`hyprland::HyprlandDivergenceThread`], which compares Hyprland
//!     `cursorpos` against omniput's injected relative motion (via lock-free
//!     atomics in [`hyprland::EmitMotionTap`]) and emits
//!     [`omniput_backend::EmitAlert::LocalTakeover`] on unexplained cursor
//!     movement. **Detection scope:** local physical mouse motion is detected;
//!     without `input` group / evdev access, unprivileged Wayland clients
//!     cannot observe global keystrokes or mouse clicks/scrolls that do not
//!     move the cursor, so local keyboard use (and motionless clicks) on
//!     Hyprland are not detected as local takeover.
//!
//! - **Pointer environment reader (`WaylandPointerEnvironmentReader`):**
//!   Implements [`omniput_backend::PointerEnvironmentReader`] on its own
//!   dedicated thread, completely separate from capture and emit. On Hyprland it
//!   listens on `.socket2.sock` for `configreloaded` and
//!   `monitoradded`/`monitorremoved` notifications (with a 15 s reader-local
//!   fallback poll for runtime `hyprctl keyword` or hotplugged mice), and on
//!   non-Hyprland wlroots compositors (or as output fallback) it watches
//!   `wl_registry`, `wl_output`, and `zxdg_output_v1` events on its own
//!   `EventQueue` without polling.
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
pub mod env;
#[cfg(target_os = "linux")]
pub mod error;
#[cfg(target_os = "linux")]
pub mod hyprland;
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
pub use env::{WaylandEnvWaker, WaylandPointerEnvironmentReader};
#[cfg(target_os = "linux")]
pub use error::WaylandError;
