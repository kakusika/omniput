# `omniput-overlay`: Wayland layer-shell radial menu overlay module.
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-overlay";
    cargoExtraArgs = "--locked -p omniput-overlay --bin omniput-overlay";
    meta = base.meta // {
      description = "omniput radial menu overlay module (Wayland layer-shell)";
      mainProgram = "omniput-overlay";
    };
  }
)
