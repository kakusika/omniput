# `omniput-gui`: tray, desktop notifications, and Slint status/config UI.
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-gui";
    cargoExtraArgs = "--locked -p omniput-gui --bin omniput-gui";
    meta = base.meta // {
      description = "omniput tray, notifications, and Slint GUI";
      mainProgram = "omniput-gui";
    };
  }
)
