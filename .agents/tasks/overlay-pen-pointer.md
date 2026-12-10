# overlay-pen-pointer (Bug 1)

Status: root cause found; fix plan proposed, WAITING FOR USER APPROVAL to start.
No files edited, no jj workspace created yet.

## Symptom (as reported)

Hyprland is the host, focus has crossed to Windows (another VM on the same
hypervisor), and the user drives the omniput radial menu on Windows with a pen
tablet plugged directly into Windows. The radial display only updates while the
pen is OUTSIDE the radial window, and only when the selected item changes.

## Root cause (verified from source)

1. winit 0.30.13 swallows pen pointer messages.
   `~/.cargo/registry/src/*/winit-0.30.13/src/platform_impl/windows/event_loop.rs:1985-2129`
   handles `WM_POINTERDOWN/UPDATE/UP` (pen + touch). It converts them to
   `WindowEvent::Touch` and returns `ProcResult::Value(0)`. `DefWindowProc` is
   never called, so Windows does NOT promote the pen to mouse input
   (see Raymond Chen, "prevent the mouse from moving in response to touch input").
   Result: while the pen is over the overlay HWND, the system cursor does not
   move and `GetCursorPos` stays frozen. Pen hover arrives as `TouchPhase::Moved`.
2. The overlay's Pending/Hold polling reads the position from `GetCursorPos`.
   `modules/overlay/src/main.rs` ~line 1672: a 16ms `slint::Timer` reads
   `win32::cursor_pos()`, computes dx/dy from `session.center_screen` / scale,
   and calls `session.on_pointer_move`. It calls `sync_ui` if the selection
   changed, otherwise `sync_radial_arc`. So it only sees movement outside the
   window, where the pen IS promoted to mouse.
3. Slint (i-slint-backend-winit 1.19.1) turns Touch into `InternalEvent::Touch`.
   The origiri `RadialMenu` (`views/overlay/ui/radial_menu.slint`, checkout
   `~/.cargo/git/checkouts/origiri-frameworks-3fc975690ef22fee/9ddad4a`) uses
   `TouchArea { moved => root.pointer-moved(...) }`. `moved` fires ONLY while
   pressed, so pen hover never reaches it.
4. A secondary bug found on the way: in Toggle mode (trigger released inside
   the center, so the menu stays open), the poll timer only checks foreground.
   Hover relies on `TouchArea.moved`, so even a MOUSE hover does not move the
   selection in Toggle mode.

No Hyprland-specific factor is involved. It reproduces on Windows alone.

## Relevant code

- `modules/overlay/src/win32.rs`: `cursor_pos()`, `configure_overlay_window`
  (`WS_EX_TOOLWINDOW`, `HWND_TOPMOST`, `SetForegroundWindow`), `is_hotkey_held`,
  `is_left_mouse_button_down`, `is_overlay_foreground`, and `hwnd_from_slint`
  (HWND taken from `raw_window_handle`).
- `modules/overlay/src/main.rs`: the poll timer (~1672), the
  `radial_window.on_pointer_moved` callback (~1420) feeding
  `OverlayController::on_pointer_moved`, and `OverlayController` (~254-330).
- `modules/overlay/src/radial.rs`: `RadialSession { mode, items, selected,
  pointer_pos, center_screen }`, plus `on_pointer_move`, `on_trigger_release`,
  `should_close_on_hotkey_trigger` and `on_click`.
- `modules/overlay/ui/radial.slint`: wraps origiri `RadialMenu`; its callbacks
  are `pointer-moved` and `pointer-clicked`.

## Decided fix (proposed to the user)

- Subclass the overlay HWND with `SetWindowSubclass` (comctl32), installed in
  `win32.rs` alongside `configure_overlay_window`.
  - In the subclass proc, for `WM_POINTER*` whose `GetPointerType(GET_POINTERID_WPARAM(wparam))`
    is `PT_PEN`, call `DefSubclassProc` / `DefWindowProcW` directly and do NOT
    forward the message to winit. This restores the default pen-to-mouse
    promotion, so the cursor and `GetCursorPos` follow the pen.
  - Pass EVERY pen pointer message this way, never a subset. Microsoft says
    mixing handled and unhandled pointer messages for one pointer is undefined.
  - Leave touch (`PT_TOUCH`) and everything else to winit, unchanged.
  - Remove the subclass on window destroy (`WM_NCDESTROY` → `RemoveWindowSubclass`).
- Unify how the position is read: the poll reads `GetCursorPos` in EVERY
  RadialSession mode, Toggle included, so hover works in Toggle for mouse and
  pen. Decide whether `radial_window.on_pointer_moved` (the Slint `moved`
  path) is still needed. It should not remain a second source of position. If
  it becomes redundant, remove it; the no-compat rule applies.
- Scope: `modules/overlay` only (`win32.rs`, `main.rs`, possibly `radial.rs`).
  Do not touch core.
- Check the `windows` / `windows-sys` crate features needed
  (`Win32_UI_Shell` for SetWindowSubclass, `Win32_UI_Input_Pointer` for
  GetPointerType) in `modules/overlay/Cargo.toml`.

## Steps

- [ ] 0. Get user approval (asked: "この方針で着手してよいですか？" — "May I start with this plan?").
- [ ] 1. `mkdir -p .agents/workspaces && jj workspace add .agents/workspaces/overlay-pen-pointer`
      (the default workspace has someone's uncommitted GUI changes from
      overlays-reorder-collapse; do not touch them).
- [ ] 2. Add the pen `WM_POINTER*` subclass in `win32.rs` and install it where
      the overlay window is configured.
- [ ] 3. Make the poll read the position in all modes, including Toggle; remove
      the redundant Slint `moved` position path if it is no longer needed.
- [ ] 4. Verify: `cargo check -p <overlay crate> --target x86_64-pc-windows-gnu`
      (or whatever Windows target the flake provides), `cargo clippy`, and the
      existing radial tests (`cargo test -p <overlay crate>`).
- [ ] 5. Ask the user to test with the pen on the Windows VM, in Pending/Hold/Toggle.
- [ ] 6. Propose the commit message (`fix(overlay): ...`, no attribution trailer)
      and commit only after approval. Commit explicit paths only (never `.agents/`).
- [ ] 7. Clean up: `jj workspace forget overlay-pen-pointer`, `rm -rf .agents/workspaces/overlay-pen-pointer`, delete this file.
