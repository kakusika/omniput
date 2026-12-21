# `omniput-overlay`: Wayland layer-shell radial menu overlay module.
{
  craneLib,
  omniput-slint-deps,
}:
craneLib.buildPackage (
  omniput-slint-deps.commonArgs
  // {
    pname = "omniput-overlay";
    inherit (omniput-slint-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-overlay --bin omniput-overlay";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-slint-deps.meta // {
      description = "omniput radial menu overlay module (Wayland layer-shell)";
      mainProgram = "omniput-overlay";
    };
  }
)
