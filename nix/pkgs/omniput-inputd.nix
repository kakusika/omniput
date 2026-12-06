# `omniput-inputd`: Linux local keyboard remap host (`evdev` -> `uinput`).
{
  craneLib,
  omniput-deps,
}:
craneLib.buildPackage (
  omniput-deps.commonArgs
  // {
    pname = "omniput-inputd";
    inherit (omniput-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-inputd --bin omniput-inputd";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-deps.meta // {
      description = "omniput Linux local keyboard remap host (evdev/uinput)";
      mainProgram = "omniput-inputd";
    };
  }
)
