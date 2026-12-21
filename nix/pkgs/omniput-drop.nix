# `omniput-drop`: overlay-based peer file drop module (Wayland layer-shell).
{
  craneLib,
  omniput-slint-deps,
}:
craneLib.buildPackage (
  omniput-slint-deps.commonArgs
  // {
    pname = "omniput-drop";
    inherit (omniput-slint-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-drop --bin omniput-drop";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-slint-deps.meta // {
      description = "omniput overlay-based peer file drop module (Wayland layer-shell)";
      mainProgram = "omniput-drop";
    };
  }
)
