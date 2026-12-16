# `omniput-drop`: overlay-based peer file drop module (Wayland layer-shell).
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

  src = lib.cleanSourceWith {
    src = root;
    filter =
      path: type:
      (craneLib.filterCargoSources path type)
      || (lib.hasSuffix ".proto" (baseNameOf path))
      || (lib.hasSuffix ".slint" (baseNameOf path));
  };
in
craneLib.buildPackage {
  inherit src;
  pname = "omniput-drop";
  version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;
  strictDeps = true;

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
  runtimeDependencies = [
    wayland
    libxkbcommon
  ];

  cargoExtraArgs = "--locked -p omniput-drop --bin omniput-drop";
  # The test suite runs in the dev shell; the package only builds the binary.
  doCheck = false;

  meta = {
    homepage = "https://github.com/kakusika/omniput";
    license = lib.licenses.gpl3Plus;
    platforms = lib.platforms.linux;
    description = "omniput overlay-based peer file drop module (Wayland layer-shell)";
    mainProgram = "omniput-drop";
  };
}
