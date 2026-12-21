# `omniput-ref`: floating reference image pinboard module (Wayland layer-shell).
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-ref";
    cargoExtraArgs = "--locked -p omniput-ref --bin omniput-ref";
    meta = base.meta // {
      description = "omniput floating reference image pinboard module (Wayland layer-shell)";
      mainProgram = "omniput-ref";
    };
  }
)
