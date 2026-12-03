# `omniput-clipboard`: the clipboard module (shares the clipboard with peers).
{
  craneLib,
  omniput-deps,
}:
craneLib.buildPackage (
  omniput-deps.commonArgs
  // {
    pname = "omniput-clipboard";
    inherit (omniput-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-clipboard --bin omniput-clipboard";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-deps.meta // {
      description = "omniput clipboard module: shares the clipboard between Linux and Windows";
      mainProgram = "omniput-clipboard";
    };
  }
)
