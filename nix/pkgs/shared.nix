# What the packages share, per group (the binaries without a UI, the Slint
# ones): the metadata, the source, the build inputs and one dependency build
# that the group's packages reuse.
{
  lib,
  stdenv,
  autoPatchelfHook,
  craneLib,
  deps,
}:
let
  root = ../..;

  # Cargo sources plus the other files the build scripts compile.
  sourceWith =
    suffixes:
    lib.cleanSourceWith {
      src = root;
      filter =
        path: type:
        (craneLib.filterCargoSources path type)
        || lib.any (suffix: lib.hasSuffix suffix (baseNameOf path)) suffixes;
    };

  group =
    args:
    let
      groupArgs = {
        pname = "omniput";
        version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;
        strictDeps = true;
        meta = {
          homepage = "https://github.com/kakusika/omniput";
          license = lib.licenses.gpl3Plus;
          platforms = lib.platforms.linux;
        };
        nativeBuildInputs = deps.linux.nativeBuildInputs ++ deps.omniput.nativeBuildInputs;
        inherit (deps.linux) buildInputs;
        # The test suite runs in the dev shell; the packages only build binaries.
        doCheck = false;
      }
      // args;
    in
    groupArgs // { cargoArtifacts = craneLib.buildDepsOnly groupArgs; };
in
{
  plain = group {
    # `.proto`: the schemas prost-build compiles.
    src = sourceWith [ ".proto" ];
    cargoExtraArgs = "--locked -p omniput-cli -p omniput-daemon -p omniput-clipboard -p omniput-inputd -p omniput-tablet";
  };

  slint = group {
    # `.slint`: the UI slint-build compiles.
    src = sourceWith [
      ".proto"
      ".slint"
    ];
    nativeBuildInputs =
      deps.linux.nativeBuildInputs ++ deps.omniput.nativeBuildInputs ++ [ autoPatchelfHook ];
    buildInputs = deps.linux.buildInputs ++ [
      # libgcc_s, which autoPatchelfHook must resolve explicitly.
      (lib.getLib stdenv.cc.cc)
    ];
    # autoPatchelfHook adds these to the RPATH.
    inherit (deps.slint) runtimeDependencies;
    cargoExtraArgs = "--locked -p omniput-gui -p omniput-overlay -p omniput-ref -p omniput-drop";
  };
}
