# Shared build inputs for the Slint-based omniput Linux packages: the source,
# the common crane arguments, and the dependency artifacts built once and
# reused by `omniput-gui`, `omniput-overlay`, `omniput-ref`, and `omniput-drop`.
{
  lib,
  stdenv,
  craneLib,
  autoPatchelfHook,
  pkg-config,
  protobuf,
  wayland,
  libxkbcommon,
  fontconfig,
  freetype,
}:
let
  root = ../..;

  # Cargo sources plus protobuf schemas (`prost-build`) and Slint UI files (`slint-build`).
  src = lib.cleanSourceWith {
    src = root;
    filter =
      path: type:
      (craneLib.filterCargoSources path type)
      || (lib.hasSuffix ".proto" (baseNameOf path))
      || (lib.hasSuffix ".slint" (baseNameOf path));
  };

  commonArgs = {
    inherit src;
    pname = "omniput-slint";
    version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;
    strictDeps = true;
    # The test suite runs in the dev shell; packages and deps only build release binaries.
    doCheck = false;

    nativeBuildInputs = [
      pkg-config
      protobuf
      autoPatchelfHook
    ];
    buildInputs = [
      wayland
      libxkbcommon
      fontconfig
      freetype
      # libgcc_s, which autoPatchelfHook must resolve explicitly.
      (lib.getLib stdenv.cc.cc)
    ];
    # winit dlopens these at runtime; autoPatchelfHook adds them to the RPATH.
    runtimeDependencies = [
      wayland
      libxkbcommon
    ];

    # Slint binaries share one dependency build.
    cargoExtraArgs = "--locked -p omniput-gui -p omniput-overlay -p omniput-ref -p omniput-drop";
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
