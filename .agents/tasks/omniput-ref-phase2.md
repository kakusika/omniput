# Task: omniput-ref Phase 2 (Drawing-Focused Enhancements)

## Goal
Extend `modules/ref` (`omniput-ref`) with drawing/reference-specific capabilities on both Linux (Wayland) and Windows while keeping static CPU usage at zero and preserving non-focus-stealing behavior.

## Planned Features
- [ ] **In-frame Zoom & Pan**:
  - Zoom and pan the image inside its fixed frame bounds (e.g., Ctrl+Wheel or dedicated zoom mode, middle-drag / Space+drag to pan, double-click or reset button to fit 100%).
  - Persist `zoom` (`f32`, default `1.0`) and `pan_x` / `pan_y` (`f32`, normalized or image-space offsets) in `ref-state.ctmt`.
- [ ] **Click-Through (Ghost) Mode**:
  - Per-pin or board-wide ghost mode so semi-transparent references can sit over the drawing canvas while pen/mouse strokes pass straight through.
  - Linux Wayland: set pin `wl_surface` input region to empty `wl_region`.
  - Windows: toggle `WS_EX_TRANSPARENT` on the layered pin `HWND`.
  - Provide one-click exit from the system tray (`Ref Board -> Disable Click-Through`) and CLI (`omniput-ref --toggle-ghost`).
- [ ] **Drawing Utility Toggles (Optional / Follow-up)**:
  - Horizontal flip (`flip_h`, field already reserved in `PinnedImageEntry`)
  - Grayscale value-check mode (`grayscale`, field already reserved in `PinnedImageEntry`)
  - Expose in hover chrome or right-click context menu.
- [ ] **Tablet / Stylus Polish**:
  - Verify smooth drag/resize with pen input on Hyprland (`zwp_tablet_v2` / pointer emulation) and Windows (`WM_POINTER` / mouse emulation).
