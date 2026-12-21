# `omniput-drop`: overlay-based peer file drop module (Wayland layer-shell).
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-drop";
    cargoExtraArgs = "--locked -p omniput-drop --bin omniput-drop";
    meta = base.meta // {
      description = "omniput overlay-based peer file drop module (Wayland layer-shell)";
      mainProgram = "omniput-drop";
    };
  }
)
