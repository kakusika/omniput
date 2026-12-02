# `omniput`: the CLI. A client of the daemon's local IPC.
{
  craneLib,
  omniput-deps,
}:
craneLib.buildPackage (
  omniput-deps.commonArgs
  // {
    pname = "omniput-cli";
    inherit (omniput-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-cli --bin omniput";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-deps.meta // {
      description = "Command-line client for the omniput daemon";
      mainProgram = "omniput";
    };
  }
)
