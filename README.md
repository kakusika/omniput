<!-- Generated from tmtroot/readme.tmt. Edit that, then `tomet export .`. -->

# omniput

Share keyboard, mouse and sound between Linux and Windows PCs, and remap any input device -- lightweight, fast, and easy to use.

## Status

Design phase. There is no code yet; the design lives in `tmtroot/architecture.tmt`.

## Principles

- **Modular**: A small core daemon owns the input path and the trust between PCs. Everything else -- the GUI, the tray, sound, the clipboard, remapping -- is a separate module that can be left out.
- **Easy first**: Pair once, drag the screens into place, done. Settings are one declarative file that the GUI edits and every paired PC shares.
- **Fast**: The input path never crosses a process boundary and never waits on the network for anything but its own packets.

## First targets

Hyprland (Wayland) and Windows.

## License

GPL-3.0-or-later. See `LICENSE`.

