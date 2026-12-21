# `omniput-gui`: tray, desktop notifications, and Slint status/config UI.
{
  craneLib,
  omniput-slint-deps,
}:
craneLib.buildPackage (
  omniput-slint-deps.commonArgs
  // {
    pname = "omniput-gui";
    inherit (omniput-slint-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-gui --bin omniput-gui";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-slint-deps.meta // {
      description = "omniput tray, notifications, and Slint GUI";
      mainProgram = "omniput-gui";
    };
  }
)
