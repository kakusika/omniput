# Shared build inputs for the omniput Linux packages: the source, the common
# crane arguments, and the dependency artifacts built once and reused by
# `omniput-cli` and `omniput-daemon`. Windows binaries are built in the dev
# shell with cargo, not through Nix.
{
  lib,
  craneLib,
  pkg-config,
  protobuf,
  wayland,
  libxkbcommon,
}:
let
  root = ../..;

  # Cargo sources plus the protobuf schemas that `prost-build` compiles.
  src = lib.cleanSourceWith {
    src = root;
    filter =
      path: type: (craneLib.filterCargoSources path type) || (lib.hasSuffix ".proto" (baseNameOf path));
  };

  commonArgs = {
    inherit src;
    pname = "omniput";
    version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;
    strictDeps = true;

    nativeBuildInputs = [
      pkg-config
      protobuf
    ];
    buildInputs = [
      wayland
      libxkbcommon
    ];

    # Both binaries share one dependency build.
    cargoExtraArgs = "--locked -p omniput-cli -p omniput-daemon -p omniput-clipboard";
  };

  meta = {
    homepage = "https://github.com/kakusika/omniput";
    license = lib.licenses.gpl3Plus;
    platforms = lib.platforms.linux;
  };
in
{
  inherit commonArgs meta;
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
}
