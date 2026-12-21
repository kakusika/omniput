# `omniput-daemon`: the core daemon (input pipeline, peers, config).
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-daemon";
    cargoExtraArgs = "--locked -p omniput-daemon --bin omniput-daemon";
    meta = base.meta // {
      description = "omniput daemon: shares keyboard and mouse between Linux and Windows";
      mainProgram = "omniput-daemon";
    };
  }
)
