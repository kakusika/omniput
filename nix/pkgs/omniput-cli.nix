# `omniput`: the CLI. A client of the daemon's local IPC.
{
  craneLib,
  base,
}:
craneLib.buildPackage (
  base
  // {
    pname = "omniput-cli";
    cargoExtraArgs = "--locked -p omniput-cli --bin omniput";
    meta = base.meta // {
      description = "Command-line client for the omniput daemon";
      mainProgram = "omniput";
    };
  }
)
