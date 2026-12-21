<!-- Generated from tmtroot/readme.tmt. Edit that, then `tomet export .`. -->

# omniput

Extend your OS input and UI (key remapping, radial/HUD overlays, reference image pinboard) with optional seamless LAN sharing (keyboard, mouse, clipboard, files, sound) between Linux and Windows PCs -- lightweight, fast, secure by default, and easy to use.

## Status

Early workspace: shared protocol (`omniput.input.v1`, `omniput.net.v1`, `omniput.ipc.v1`), declarative configuration and core-managed state, Noise-encrypted UDP networking and pairing, remap engine, backend traits, Wayland/wlroots and Windows capture & emit backends, local IPC (`crates/omniput-ipc`), the core daemon (`crates/omniput-core`), the `omniput-daemon` daemon binary (`apps/daemon`), and the `omniput` CLI (`apps/cli`). The architecture design lives in `tmtroot/architecture.tmt`.

## Repository layout

- **`crates/omniput-proto`**: Shared hot-path input events, Linux evdev key/button names, and protobuf wire encoding (`prost`) for `omniput.input.v1`, `omniput.net.v1`, and `omniput.ipc.v1`.
- **`crates/omniput-config`**: Declarative `.ctmt` user config (`config.ctmt`), core-managed group & layout state (`state.ctmt`), trust-store schema, and validation via `cotomet` (`serde_cotomet`).
- **`crates/omniput-net`**: Noise-encrypted UDP transport (`snow`), reliable key/button delivery, XX/KK pairing, cotomet trust store, and mDNS/DNS-SD peer discovery.
- **`crates/omniput-remap-engine`**: Pure `Stage` trait, panic-isolating `StageChain` runner, and `remap`/`swap`/`map`/`PointerSpeedStage` stages.
- **`crates/omniput-backend`**: Synchronous edge-monitor, capture, and emit traits with RAII grab release and pre-stage `RawGuard`.
- **`crates/omniput-backend-wayland`**: Wayland / wlroots (Hyprland) synchronous capture and virtual-input emit backend.
- **`crates/omniput-backend-windows`**: Windows low-level hook / Raw Input capture and `SendInput` emit backend.
- **`crates/omniput-ipc`**: Local IPC (`omniput.ipc.v1`) framing, server, and client over user-restricted Unix domain sockets and current-user-DACL Windows named pipes, plus lightweight per-user module control channels (`control`) and state-file path helpers.
- **`crates/omniput-module-sdk`**: Client SDK for external OS-managed modules: capped-backoff startup wait and auto-reconnect across core restarts, unique per-name registration, declarative config section delivery and validation error reporting, peer/module presence tracking, focus-change events (`from`, `to`, `reason`), small ordered messages, and chunked SACK-windowed blobs with strict input priority.
- **`crates/omniput-surface`**: Shared desktop surface and Slint helpers for external modules and apps: system theme resolution (`origiri-theme`), native file/folder pickers, `text/uri-list` D&D decoding, Slint software-renderer window platforms and ARGB8888/BGRA pixel conversion, and safe Linux `memfd` + `wl_shm` buffers.
- **`crates/omniput-core`**: Core daemon library wiring capture/emit threads, pre-stage Guard (mouse left+right 2 s hold and configurable rapid key presses, default `Esc` x3 within 600 ms), local IPC (`omniput-ipc`), layered config watching, and optional LAN sharing behind the `network` Cargo feature (`--no-default-features` links zero network crates and binds zero sockets).
- **`modules/clipboard-core`**: OS-independent clipboard module core: versioned protobuf wire protocol (`omniput.clipboard.v1`), sync state machine, PNG normalization (`image` with decoded limit), secret propagation, `clipboard` config validation, `ClipboardBackend` trait, and `FakeClipboardBackend`.
- **`modules/clipboard`**: Clipboard module binary `omniput-clipboard` (Linux Wayland `ext-data-control-v1` / `zwlr-data-control-unstable-v1` and Windows message-only delayed-rendering backends).
- **`modules/overlay`**: Radial menu overlay module binary `omniput-overlay` (Linux Wayland `zwlr_layer_surface_v1` + Slint `MinimalSoftwareWindow` over `wl_shm` with `--toggle` control socket, and Windows global-hotkey transparent Slint overlay).
- **`modules/ref`**: Floating reference image pinboard module binary `omniput-ref` (Linux Wayland `zwlr_layer_surface_v1` and Windows borderless topmost windows with clipboard/file/D&D image pinning, aspect-ratio resize, and `--toggle` / `--pin` / `--add-file` / `--clear` control socket).
- **`modules/drop`**: Overlay-based LocalSend file-drop module binary `omniput-drop` (Linux Wayland `zwlr_layer_surface_v1` and Windows topmost drop zone + receive toast, transferring files over core's Noise blob channel with optional `Pin Ref` handoff to `omniput-ref`).
- **`modules/tablet`**: Tablet button/ring remapper and overlay bridge binary `omniput-tablet` (Linux `evdev` -> `uinput` / `omniput-overlay` / `InjectKeyChord` with `tablet` and `mouse` pointer modes).
- **`apps/cli`**: CLI binary `omniput` (`service`, `update`, `status`, `peers`, `pair`, `go`, `home`, `layout`, `remove`, `pointer measure`, `pointer speed`, `config check`).
- **`apps/daemon`**: Core daemon binary `omniput-daemon` (supports both the default `network` build for LAN sharing and a local-only `--no-default-features` build linking zero network crates; launched directly or via `omniput service`).
- **`apps/gui`**: Tray, desktop notification, and Slint UI binary `omniput-gui` (software renderer; connects to `omniput-daemon` over local IPC).
- **`apps/inputd`**: Linux local keyboard remap host binary `omniput-inputd` (`evdev` -> pre-stage Guard -> `omniput-remap-engine` -> `uinput`, synced with `omniput-daemon` over local IPC; requires `input` group access).
- **`tmtroot`**: Documentation sources exported to Markdown via `just docs`.

## Autostart, Service & Updating

- **Windows (`omniput-installer.exe` & `omniput service`)**:
  - The Windows installer defaults to a **local-only** install (`Core` + `Gui`): it installs the local-only `omniput-daemon.exe` with zero network crates and creates **no** Windows Firewall rules. Enabling the optional **LAN Sharing** component (off by default; automatically enabled if you select Clipboard Sharing or File Drop) installs `omniput-daemon-lan.exe` along with Private/Domain UDP firewall rules (`24950, 5353`), which can also be added or removed later via Maintenance -> Change.
  - When connected to a local-only daemon (`StatusResponse.network_capable = false`), `omniput-gui`, the system tray, `omniput-overlay`, and `omniput status` hide all LAN/peer/pairing UI and entries.
  - `omniput service install [--name <NAME> ...] [--no-clipboard] [--gui] [--overlay] [--ref] [--drop] [--user <ACCOUNT>]` registers Task Scheduler task `Omniput` (pointing to `omniput-daemon-lan.exe` when LAN Sharing is installed, or `omniput-daemon.exe` otherwise; logon trigger for the user, highest privileges `HighestAvailable`, interactive session only, no execution time limit, runs on battery, restarts on failure every 1 minute up to 3 times, single instance), — unless `--no-clipboard` is passed — `Omniput Clipboard` (`LeastPrivilege`), and — when requested — `Omniput GUI` (`LeastPrivilege`, launched with `--minimized`), `Omniput Overlay`, `Omniput Ref`, and `Omniput Drop`, removes the tasks of modules not requested, and starts them. It registers only the binaries the installer placed in `C:\Program Files\omniput\` and refuses to run from anywhere else. The installer calls it, passing the installing user with `--user` (its elevated steps run as SYSTEM); you rarely need to run it yourself (it prompts UAC). Daemon options passed to it are recorded in the task, and running the installer again (update, repair, change) records the defaults; keep lasting settings such as the device name and listen address in `config.ctmt`.
  - `omniput service uninstall` stops and removes all omniput Task Scheduler tasks (prompts UAC); removing the files is the installer's job.
  - `omniput service start|stop|restart|status` manage the installed Task Scheduler tasks without UAC (`status` also checks whether `omniput-daemon` answers on IPC and whether the `clipboard` module is registered with core).
  - **Windows logging**: `omniput-daemon.exe`, `omniput-clipboard.exe`, and `omniput-gui.exe` are built with the Windows subsystem (no console window) and write size-rotated logs to `%LOCALAPPDATA%\omniput\logs\omniput-daemon.log`, `omniput-clipboard.log`, and `omniput-gui.log` (keeping rotated `.1`–`.3` files), while also writing to `stderr` when one is attached during developer runs. Clipboard contents are never logged.
- **Linux (`omniput service` & `omniput update`)**:
  - `omniput service install [--name <NAME> ...] [--no-clipboard] [--gui] [--overlay] [--ref] [--drop] [--tablet]` writes `$XDG_CONFIG_HOME/systemd/user/omniput.service` (fallback `~/.config/systemd/user/omniput.service`) with `ExecStart` pointing to the `omniput-daemon` binary next to `omniput`, `PartOf=graphical-session.target`, `After=graphical-session.target`, `WantedBy=graphical-session.target`, and `Restart=on-failure`, unless `--no-clipboard` is passed writes and enables `omniput-clipboard.service` (`ExecStart` pointing to `omniput-clipboard` next to `omniput`, `PartOf=omniput.service`, `After=omniput.service`, `WantedBy=omniput.service`, `Restart=on-failure`), and when requested writes and enables `omniput-gui.service` (`omniput-gui --minimized`), `omniput-overlay.service`, `omniput-ref.service`, `omniput-drop.service`, and `omniput-tablet.service`, then runs `systemctl --user daemon-reload` and `systemctl --user enable --now`. To change recorded options, rerun `omniput service install [options...]`.
  - **Wayland / Hyprland environment import**: `systemd --user` does not automatically inherit `WAYLAND_DISPLAY` unless your compositor exports it. Add the following to `hyprland.conf` (before or alongside starting `graphical-session.target`):

```conf
exec-once = dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE
```

- If the Wayland environment is missing, `omniput-daemon` exits immediately with a clear error rather than hanging.
- `omniput service uninstall|start|stop|restart|status` map to `systemctl --user` (covering `omniput-clipboard.service` when installed; `status` also checks IPC), and `omniput-daemon` / `omniput-clipboard` log to `stderr` (view with `journalctl --user -u omniput.service -u omniput-clipboard.service`).
- `omniput update` prints package-manager / local-build upgrade guidance and how to restart the user service; it does not replace files on Linux.

## NixOS / home-manager

Add `omniput` to your flake inputs and import the NixOS and home-manager modules:

```nix
# flake.nix
inputs.omniput = {
  url = "github:kakusika/omniput";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

Import `inputs.omniput.nixosModules.default` in your NixOS configuration (installs `omniput` system-wide and opens UDP ports `24950` and `5353` when `openFirewall = true`), and `inputs.omniput.homeManagerModules.default` in your home-manager configuration (runs `omniput-daemon` as a systemd user service and generates a read-only `--base-config` layer in the Nix store):

```nix
# NixOS
programs.omniput = {
  enable = true;
  openFirewall = true;
  # Optional: enable uinput + udev rule for `omniput-inputd` (for users in the `input` group):
  # inputd.enable = true;
};
# home-manager
services.omniput = {
  enable = true;
  name = "hyprland";
  settings.pointer.speed.windows = 1.4;
  # Optional generic configuration sections forwarded to external modules:
  settings.modules.clipboard = {
    enabled = true;
    max_bytes = 33554432;
    inline_max_bytes = 65536;
    send_secrets = true;
  };
  # `omniput-clipboard` service is enabled by default when `services.omniput.enable = true`:
  # clipboard.enable = false;
  # Optional tray & status GUI service (minimized to tray):
  # gui.enable = true;
  # Optional Wayland layer-shell radial menu overlay (`omniput-overlay --toggle`):
  # overlay.enable = true;
  # Optional floating reference image pinboard (`omniput-ref --toggle`):
  # ref.enable = true;
  # Optional overlay-based file drop (`omniput-drop --toggle`):
  # drop.enable = true;
  # Optional Linux local keyboard remap host (`omniput-inputd`; pair with `programs.omniput.inputd.enable = true`):
  # inputd.enable = true;
  # Optional tablet button/ring remapper and overlay bridge (`omniput-tablet`; pair with `programs.omniput.inputd.enable = true` for `uinput` access):
  # tablet.enable = true;
};
```

## Clipboard Sharing (`omniput-clipboard`)

`omniput-clipboard` is an external module (name `clipboard`, protocol v1) that shares the regular clipboard bidirectionally across paired PCs without touching `omniput-core`'s input hot path:

- **Focus-driven offers & lazy large fetches**: When keyboard/mouse focus moves from this PC to a peer running `clipboard` and the local clipboard changed since the last offer to that peer, `omniput-clipboard` sends an `Offer`. Payloads at or below `inline_max_bytes` (default `64 KiB`) travel with the `Offer`; larger payloads are fetched lazily via core's rate-capped blob channel only when an application on the receiving PC actually pastes. On failure or timeout, the paste closes empty and an IPC-visible notice explains why.
- **Supported formats**: Plain UTF-8 text (standard text MIME aliases on Linux; `CF_UNICODETEXT` on Windows), HTML (`text/html` fragment, converted to/from Windows `HTML Format` / `CF_HTML`), and images normalized to PNG (on Windows, reading `PNG` or `CF_DIBV5`/`CF_DIB` and offering both `PNG` and `CF_DIB` with decoded memory bounded to `max_bytes`).
- **Secrets & confidentiality**: Items marked secret on Linux (`x-kde-passwordManagerHint = secret`) or Windows (`ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory` = 0, `CanUploadToCloudClipboard` = 0) are offered with the secret flag (unless `send_secrets: false`), re-marked on the receiver with the platform's secret markers, and cleared on the receiver only if it still holds that offer when cleared or replaced on the source. Clipboard contents are never logged or written to disk, and self-placed selections never echo back.
- **Backends**:
  - Linux: Uses Wayland `ext-data-control-v1` when available, falling back to `zwlr-data-control-unstable-v1`, on a dedicated non-blocking Wayland thread.
  - Windows: Uses a hidden message-only window (`HWND_MESSAGE`) with `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`), `GetClipboardOwner()` + private marker echo detection, and delayed rendering (`WM_RENDERFORMAT` bounded to `5 s` / `4.5 s` fetch deadline, `WM_RENDERALLFORMATS` on shutdown).
- **Configuration (`config.ctmt`)**:

```ctmt
clipboard: (
  enabled: true           # set false to pause offering/serving while keeping registered
  max_bytes: 33554432     # 32 MiB default (must not exceed core's 64 MiB blob limit)
  inline_max_bytes: 65536 # 64 KiB default (must be <= max_bytes)
  send_secrets: true      # set false to never offer secret items
)
```

- **Install**: On Windows, the clipboard module is an optional installer feature (off by default, requiring LAN Sharing); when selected, it registers the normal-privilege `Omniput Clipboard` logon task alongside `Omniput`. On Linux, `omniput service install` installs and enables `omniput-clipboard.service` alongside `omniput.service` (pass `--no-clipboard` to omit it); in home-manager, `services.omniput.clipboard.enable` defaults to `true` when `services.omniput.enable = true` (package configurable via `services.omniput.clipboard.package`).
- **What is not shared**: Linux `PRIMARY` selection (select-to-copy / middle-click paste), file copies (`text/uri-list` / `CF_HDROP`), and application-private clipboard formats are not shared.

## External Modules & Config Sections

External modules (audio, clipboard, custom automations) run as separate OS processes that connect to `omniput-daemon` over local IPC and register by module name (1-32 chars matching `[a-z0-9-]`) and protocol version:

- **One registration per name**: Only one live instance of a module name may register with a core daemon at a time. Core advertises currently connected modules to peers over Noise control channels without persisting presence.
- **Module config sections**: Top-level sections in `--base-config` layers or `config.ctmt` whose key matches a valid module name (e.g. `clipboard: (...)`) are preserved by core as opaque cotomet values and delivered (with per-layer sources) to the matching registered module, including across hot reload and `--save` writes. Sections claimed by no connected module surface as warnings (`no module named "X" is connected`) rather than fatal errors.
- **Named module channels**: Small messages (`<= 4 KiB`, reliable and ordered per peer and module) and large blobs (chunked to `1024 B`, SACK-windowed, rate-capped at `8 MiB/s` default, `<= 64 MiB` core maximum, cancelable from either side) share the existing Noise/UDP session under strict input priority — input packets are never delayed by module traffic, and payloads are never logged.

## Layered Configuration & Merge Rules

User configuration is layered from lowest to highest priority:

1. **Built-in defaults**
2. **Read-only base layers (`--base-config <path>`, repeatable)**: later `--base-config` flags override earlier ones. A missing base file at startup is an error. On NixOS, home-manager passes the generated Nix store file as `--base-config`.
3. **Writable top layer (`config.ctmt`, default per-user path or `--config <path>`)**: optional (may be absent). Users can edit it by hand, and `omniput pointer speed ... --save` / `reset --save` writes only to this file without touching any base layer.

Each layer is parsed into a partial representation (distinguishing "unset" from "explicitly set to the default"), merged, and then validated once:

- **Scalar fields** (`device_name`, `listen_addr`, each chord in `hotkeys.*`, and each field in `emergency.*`): the highest layer that sets the field wins. For example, setting `emergency.key` in `config.ctmt` overrides only `emergency.key` while keeping `emergency.count` and `emergency.window_ms` from base layers or defaults.
- **Keyed maps & module sections** (`pointer.speed` and module top-level records like `clipboard: (...)`): records merge recursively per key (higher layer wins per key; other keys from base layers stay intact), while scalars, lists, and calls take the highest layer's value.
- **`rule_files`**: concatenated in layer order (base layers first in flag order, then the top layer), resolving relative paths against each layer's own directory and deduplicating while keeping the first occurrence.
- **`--save` / `reset --save`**: updates only the top `config.ctmt` (after validating the resulting merged config against all base layers), preserving any module sections intact. Removing an entry with `reset --save` drops it from `config.ctmt`, causing the effective value to fall back to the highest base layer that sets it or the built-in default.

## CLI & Safety Options

- `omniput-daemon` starts the core daemon (`--base-config <path>` repeatable for read-only base layers, `config.ctmt` as the writable top layer written by the core only when explicitly requested via `--save`, and core-managed `state.ctmt` and `trust.ctmt`). Changes to any base layer or `config.ctmt` (including atomic-rename saves and files created after start) are hot-reloaded off the input path: `pointer.speed`, `hotkeys`, `emergency`, and module sections apply atomically, restart-required settings (`device_name`, `listen_addr`, `rule_files`) are reported instead of half-applied, and an invalid layer keeps the previous effective configuration while reporting which file (and line/column if available) failed.
- `omniput status` shows online peers (and each peer's currently running modules), locally registered modules (including any config validation errors they reported), unclaimed config-section warnings, layout, focus state, layered config status (base layers, top file, error/restart status), where every effective setting and peer pointer speed multiplier comes from (`default`, `base: <file>`, `config`, `runtime`), and each online PC's live read-only OS pointer settings and screen outputs (Hyprland `input:sensitivity`, `input:accel_profile`, per-device mouse settings; Windows pointer speed `1..=20` and "Enhance pointer precision").
- Commands that select a PC (`go`, `layout`, `remove`, `pointer measure`, `pointer speed`) accept either its unique device name or its fingerprint (full 32-char hex or a unique prefix of at least 8 hex characters).
- `omniput pointer measure <pc> [--seconds N]` measures cursor pixels-per-count across input speed buckets (`<0.5`, `0.5-2.0`, `2.0-5.0`, `>=5.0` counts/ms) while driving `<pc>` from this PC over a measuring window (default `10` seconds), excluding edge-clamped moves and reporting whether OS acceleration is applied along with `<pc>`'s screen outputs.
- `omniput pointer speed <pc> <factor|reset> [--save]` applies a runtime in-memory pointer speed multiplier (`0 < factor <= 20.0`) while driving `<pc>` from this PC (with sub-count remainders carried per axis and reset on focus target changes; wheel is unaffected) and prints a ready-to-paste `config.ctmt` snippet (`reset` drops the runtime override immediately). Passing `--save` validates the merged configuration and atomically writes `pointer.speed.<pc>` into the top `config.ctmt` only (creating it if missing, or removing the entry and any empty `pointer`/`speed` sections on `reset --save`, falling back to any base layer or the default).
- `omniput config check [--base-config <path> ...] [--config <path>] [FILE...]` validates `.ctmt` configuration and rule files offline, and when the daemon is running asks registered modules to validate their configuration sections (reporting module validation errors as failures and unclaimed sections as warnings).

```ctmt
pointer: (
  speed: (
    windows: 1.4
    laptop: 0.75
  )
)
```

- **Bidirectional screen-edge crossing**: Moving the cursor across a configured screen edge enters the neighboring PC on its opposite edge at the same relative ratio `[0, 1]`; moving to an outer edge on the controlled PC returns home (placing the local cursor at the matching ratio) or hands off to a third configured PC.
- **Test-only safety option**: `omniput-daemon --max-grab <seconds>` automatically releases any active input grab after `<seconds>` seconds. Use this during initial real-hardware testing.
- **Emergency escapes (Guard)**: While grabbed on any OS, two raw pre-stage escapes release the grab immediately and place the local cursor at the center of its current monitor/output:
  - **Mouse-only**: Hold the left and right buttons together for 2 seconds.
  - **Keyboard**: Press `Esc` 3 times quickly (within 600 ms total, presses only; configurable via `emergency: (key: ..., count: ..., window_ms: ...)` in `config.ctmt`).
- **Automatic return**: Control returns home automatically (centering the local cursor and emitting a typed IPC `FocusReturnedEvent`) when the controlled PC cannot inject (for example, an elevated foreground window on Windows, a locked screen, or any emit failure), when the target shuts down, or after 2 seconds of peer silence.
- **Hyprland local switching & radial overlay**: Unprivileged Wayland layer-shell does not observe keystrokes while focus is local, so bind local switching and radial overlay shortcuts in `hyprland.conf` to call `omniput go` / `omniput home` and `omniput-overlay --toggle`:

```conf
bind = SUPER ALT, Right, exec, omniput go desktop
bind = SUPER ALT, Home,  exec, omniput home
bind = CTRL ALT, Space,  exec, omniput-overlay --toggle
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

