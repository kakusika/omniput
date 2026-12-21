# `omniput-tablet`: Tablet button/ring remapper and overlay bridge.
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-tablet";
    cargoExtraArgs = "--locked -p omniput-tablet --bin omniput-tablet";
    meta = base.meta // {
      description = "omniput tablet button/ring remapper and overlay bridge";
      mainProgram = "omniput-tablet";
    };
  }
)
