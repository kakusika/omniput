<!-- Generated from tmtroot/readme.tmt. Edit that, then `tomet export .`. -->

# omniput

Share keyboard, mouse and sound between Linux and Windows PCs, and remap any input device -- lightweight, fast, and easy to use.

## Status

Early workspace: shared protocol (`omniput.input.v1`, `omniput.net.v1`, `omniput.ipc.v1`), declarative configuration and core-managed state, Noise-encrypted UDP networking and pairing, remap engine, backend traits, Wayland/wlroots and Windows capture & emit backends, local IPC (`crates/ipc`), the core daemon (`crates/core`), and the `omniput` CLI. The architecture design lives in `tmtroot/architecture.tmt`.

## Repository layout

- **`crates/proto`**: Shared hot-path input events, Linux evdev key/button names, and protobuf wire encoding (`prost`) for `omniput.input.v1`, `omniput.net.v1`, and `omniput.ipc.v1`.
- **`crates/config`**: Declarative `.ctmt` user config (`config.ctmt`), core-managed group & layout state (`state.ctmt`), trust-store schema, and validation via `cotomet` (`serde_cotomet`).
- **`crates/net`**: Noise-encrypted UDP transport (`snow`), reliable key/button delivery, XX/KK pairing, cotomet trust store, and mDNS/DNS-SD peer discovery.
- **`crates/remap-engine`**: Pure `Stage` trait, panic-isolating `StageChain` runner, and `remap`/`swap`/`map`/`PointerSpeedStage` stages.
- **`crates/backend`**: Synchronous edge-monitor, capture, and emit traits with RAII grab release and pre-stage `RawGuard`.
- **`crates/backend-wayland`**: Wayland / wlroots (Hyprland) synchronous capture and virtual-input emit backend.
- **`crates/backend-windows`**: Windows low-level hook / Raw Input capture and `SendInput` emit backend.
- **`crates/ipc`**: Local IPC (`omniput.ipc.v1`) framing, server, and client over user-restricted Unix domain sockets and current-user-DACL Windows named pipes.
- **`crates/core`**: Core daemon library wiring capture/emit threads, pre-stage Guard (mouse left+right 2 s hold and configurable rapid key presses, default `Esc` x3 within 600 ms), focus/layout state machine, group trust and state sync, and hosting the local IPC server (`omniput-ipc`).
- **`apps/omniput`**: CLI binary (`daemon`, `status`, `peers`, `pair`, `go`, `home`, `layout`, `remove`, `pointer measure`, `pointer speed`, `config check`).
- **`tmtroot`**: Documentation sources exported to Markdown via `just docs`.

## CLI & Safety Options

- `omniput daemon` starts the core daemon (`config.ctmt` is user-authored and written by the core only when explicitly requested via `--save`; `state.ctmt` and `trust.ctmt` are managed by the core). Changes to `config.ctmt` (including atomic-rename saves and files created after start) are hot-reloaded off the input path: `pointer.speed`, `hotkeys`, and `emergency` apply atomically, restart-required settings (`device_name`, `listen_addr`, `rule_files`) are reported instead of half-applied, and invalid edits keep the previous configuration while reporting the error.
- `omniput status` shows online peers, layout, focus state, `config.ctmt` load/error/restart status, each peer's effective pointer speed multiplier and source (`default`, `config`, `runtime`), and each online PC's live read-only OS pointer settings and screen outputs (Hyprland `input:sensitivity`, `input:accel_profile`, per-device mouse settings; Windows pointer speed `1..=20` and "Enhance pointer precision").
- Commands that select a PC (`go`, `layout`, `remove`, `pointer measure`, `pointer speed`) accept either its unique device name or its fingerprint (full 32-char hex or a unique prefix of at least 8 hex characters).
- `omniput pointer measure <pc> [--seconds N]` measures cursor pixels-per-count across input speed buckets (`<0.5`, `0.5-2.0`, `2.0-5.0`, `>=5.0` counts/ms) while driving `<pc>` from this PC over a measuring window (default `10` seconds), excluding edge-clamped moves and reporting whether OS acceleration is applied along with `<pc>`'s screen outputs.
- `omniput pointer speed <pc> <factor|reset> [--save]` applies a runtime in-memory pointer speed multiplier (`0 < factor <= 20.0`) while driving `<pc>` from this PC (with sub-count remainders carried per axis and reset on focus target changes; wheel is unaffected) and prints a ready-to-paste `config.ctmt` snippet (`reset` drops the runtime override immediately). Passing `--save` validates and atomically writes `pointer.speed.<pc>` into `config.ctmt` (creating it if missing, or removing the entry and any empty `pointer`/`speed` sections on `reset --save`).

```ctmt
pointer: (
  speed: (
    windows: 1.4
    laptop: 0.75
  )
)
```

- **Bidirectional screen-edge crossing**: Moving the cursor across a configured screen edge enters the neighboring PC on its opposite edge at the same relative ratio `[0, 1]`; moving to an outer edge on the controlled PC returns home (placing the local cursor at the matching ratio) or hands off to a third configured PC.
- **Test-only safety option**: `omniput daemon --max-grab <seconds>` automatically releases any active input grab after `<seconds>` seconds. Use this during initial real-hardware testing.
- **Emergency escapes (Guard)**: While grabbed on any OS, two raw pre-stage escapes release the grab immediately and place the local cursor at the center of its current monitor/output:
  - **Mouse-only**: Hold the left and right buttons together for 2 seconds.
  - **Keyboard**: Press `Esc` 3 times quickly (within 600 ms total, presses only; configurable via `emergency: (key: ..., count: ..., window_ms: ...)` in `config.ctmt`).
- **Automatic & local-takeover return**: Control returns home automatically (centering the local cursor and emitting a typed IPC `FocusReturnedEvent`) when the controlled PC cannot inject (for example, an elevated foreground window on Windows or any emit failure), when a physical input device attached to the controlled PC is used locally, when the target shuts down, or after 2 seconds of peer silence.
- **Hyprland local switching**: Unprivileged Wayland layer-shell does not observe keystrokes while focus is local, so bind local switching shortcuts in `hyprland.conf` to call `omniput go` / `omniput home`:

```conf
bind = SUPER ALT, Right, exec, omniput go desktop
bind = SUPER ALT, Home,  exec, omniput home
```

On Windows, configured hotkeys (default `Super + Alt + Left/Right/Home`) are observed both while grabbed and while ungrabbed without suppressing local keys.

## Principles

- **Modular**: A small core daemon owns the input path and the trust between PCs. Everything else -- the GUI, the tray, sound, the clipboard, remapping -- is a separate module that can be left out.
- **Easy first**: Pair once, drag the screens into place, done. Settings are one declarative file that the GUI edits and every paired PC shares.
- **Fast**: The input path never crosses a process boundary and never waits on the network for anything but its own packets.

## First targets

Hyprland (Wayland) and Windows.

## License

GPL-3.0-or-later. See `LICENSE`.

