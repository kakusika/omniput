# `omniput-inputd`: Linux local keyboard remap host (`evdev` -> `uinput`).
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-inputd";
    cargoExtraArgs = "--locked -p omniput-inputd --bin omniput-inputd";
    meta = base.meta // {
      description = "omniput Linux local keyboard remap host (evdev/uinput)";
      mainProgram = "omniput-inputd";
    };
  }
)
