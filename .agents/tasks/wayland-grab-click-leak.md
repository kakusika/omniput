# wayland-grab-click-leak (Bug 2)

Status: root cause NOT yet found. Next step is instrumentation, proposed and
WAITING FOR USER APPROVAL. No files edited, no jj workspace created yet.

## Symptom (as reported)

Very rarely, after crossing from Hyprland (host) to Windows, pointer MOTION is
forwarded to Windows (the position is shared), but CLICKS land on the Hyprland
side.

User-confirmed setup:
- Windows is another VM on the same hypervisor. The Hyprland host is itself a QEMU VM
  (`systemd-detect-virt` = qemu).
- The mouse reaches the Hyprland VM through USB passthrough. That makes the
  `qemu-qemu-usb-tablet` absolute-pointer hypothesis unlikely.
- While the bug happens, the Hyprland-side cursor stays at the screen edge.
- Single monitor DP-3, 1920x1080 at (1920,0). The edge strip is at x=3839.

## How the Wayland grab works (crates/omniput-backend-wayland/src/capture.rs)

- Edge detection uses 1px `zwlr_layer_surface_v1` strips (namespace `omniput-edge`).
- `grab()` (~737-917):
  1. Set the strips' input region to empty (`set_strips_suppressed` ~387).
  2. Create a fullscreen Overlay layer `omniput-grab` with
     `KeyboardInteractivity::Exclusive`.
  3. After configure, attach a buffer and map it.
  4. Request `inhibit_shortcuts`, `lock_pointer` (Persistent) and `get_relative_pointer`.
- `release_grab_internal` is at ~574-629.
- The `wl_pointer` dispatch is at ~1223:
  - `Enter` on the grab surface calls `set_cursor(serial, None, 0, 0)`.
  - `Button` is pushed whenever `grab.is_some()`, regardless of which surface has focus.
- Motion comes from `zwp_relative_pointer_v1` (~1354, unaccelerated).
- `delegate_noop!(CaptureState: ignore zwp_locked_pointer_v1::ZwpLockedPointerV1)`
  means the locked and unlocked events are currently invisible.
- Core: `run_guarded_with_release_hint` (`crates/omniput-backend/src/lib.rs` ~590)
  and the daemon grab loop (`crates/omniput-core/src/daemon.rs` ~6200-6460).
  `track_sent_held` / `release_held_to_target` (~6729) do not drop buttons.

## Hyprland 0.57.2 facts (source cloned at scratchpad .../scratchpad/src/hypr; may be gone)

- Relative motion (`RelativePointer.cpp:64`) and buttons (`SeatManager.cpp:439`)
  are sent ONLY to the client that has pointer focus. So in steady state,
  motion and buttons go to the same client.
- A constraint is active only when pointer focus is the constraint surface AND
  the keyboard-focus owner matches (`PointerConstraintController.cpp`).
- Layer `onMap` → `takeKeyboardFocus`:
  1. `releaseAllMouseButtons`.
  2. Set keyboard focus.
  3. Clear pointer focus if it is not ours.
  4. `refocusPointer()`: a pointer-only hit-test that should find the overlay layer.
- `mouseMoveUnified` returns early if the floored cursor position is unchanged
  and this is not a refocus.
- `processMouseDownNormal` calls `refocus()` when not constrained and the window
  under the cursor differs from the focused one. This is a candidate path for
  clicks leaking to a Hyprland window.
- `setPointerFocus` / `destroyPointer` call `pointerConstraints().release()`,
  which sets `m_released`. Once released, a Persistent lock does not
  re-activate by itself in every path.
- An active DnD drops buttons.

So "motion forwarded but clicks to Hyprland, cursor stuck at edge" needs a
momentary pointer-focus or hit-test discrepancy. One hypothesis: our
relative-pointer object still delivers motion while button delivery goes to the
window under the cursor via `processMouseDownNormal` → `refocus()`. This is NOT
proven.

The Hyprland debug log (`/run/user/1000/hypr/<instance>/hyprland.log`, no
timestamps) does not record pointer focus or lock state. In all 393 grabs,
keyboard focus was on the grab surface.

## Decided next step: instrumentation (proposed)

Scope: `crates/omniput-backend-wayland` only. During a grab, log the following
(`tracing`, debug/info level). Never log which button or key; counts only.
- `wl_pointer` Enter/Leave, and what surface it is (grab / strip / other / none).
- `zwp_locked_pointer_v1` Locked / Unlocked. Replace the `delegate_noop` with a
  real Dispatch that logs them.
- Per grab: the number of button events received, and whether pointer focus was
  on the grab surface when each arrived (as a count of "buttons while focus
  != grab").
- Grab start/end markers, so one reproduction can be read off the log.
Hot path rule: no per-event allocation and no blocking. Use counters plus a summary
log at grab release; log enter/leave/lock transitions only, since they are rare.

## Steps

- [ ] 0. Get user approval.
- [ ] 1. `mkdir -p .agents/workspaces && jj workspace add .agents/workspaces/wayland-grab-click-leak`
- [ ] 2. Implement the instrumentation in `capture.rs` (Dispatch for
      `ZwpLockedPointerV1`, enter/leave classification, counters, summary on release).
- [ ] 3. Verify: `cargo check`/`clippy`/`test -p omniput-backend-wayland`.
- [ ] 4. Propose the commit to the user. Note it may stay local only until
      diagnosis; ask the user.
- [ ] 5. User runs it until the bug reproduces, then shares the omniput log
      around that grab (plus the Hyprland log if useful).
- [ ] 6. Diagnose from the log and design the real fix (likely in the Wayland
      capture, e.g. reacting to Unlocked or a lost pointer focus by re-locking
      or releasing the grab). Decide it from principles; no stopgap.
- [ ] 7. Clean up the workspace and delete this file.
