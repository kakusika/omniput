# `omniput-daemon`: the core daemon (input pipeline, peers, config).
{
  craneLib,
  omniput-deps,
}:
craneLib.buildPackage (
  omniput-deps.commonArgs
  // {
    pname = "omniput-daemon";
    inherit (omniput-deps) cargoArtifacts;
    cargoExtraArgs = "--locked -p omniput-daemon --bin omniput-daemon";
    # The test suite runs in the dev shell; the package only builds the binary.
    doCheck = false;

    meta = omniput-deps.meta // {
      description = "omniput daemon: shares keyboard and mouse between Linux and Windows";
      mainProgram = "omniput-daemon";
    };
  }
)
