# `omniput-ref`: floating reference image pinboard module (Wayland layer-shell).
{
  craneLib,
  omniput-slint-deps,
}:
craneLib.buildPackage (
  omniput-slint-deps.commonArgs
  // {
    pname = "omniput-ref";
    inherit (omniput-slint-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-ref --bin omniput-ref";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-slint-deps.meta // {
      description = "omniput floating reference image pinboard module (Wayland layer-shell)";
      mainProgram = "omniput-ref";
    };
  }
)
