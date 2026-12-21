# `omniput-clipboard`: the clipboard module (shares the clipboard with peers).
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-clipboard";
    cargoExtraArgs = "--locked -p omniput-clipboard --bin omniput-clipboard";
    meta = base.meta // {
      description = "omniput clipboard module: shares the clipboard between Linux and Windows";
      mainProgram = "omniput-clipboard";
    };
  }
)
