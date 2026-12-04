# `omniput-gui`: tray, desktop notifications, and Slint status/config UI.
{
  lib,
  craneLib,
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
  pname = "omniput-gui";
  version = (lib.importTOML (root + "/Cargo.toml")).workspace.package.version;
  strictDeps = true;

  nativeBuildInputs = [
    pkg-config
    protobuf
  ];
  buildInputs = [
    wayland
    libxkbcommon
    fontconfig
    freetype
  ];

  cargoExtraArgs = "--locked -p omniput-gui --bin omniput-gui";
  # The test suite runs in the dev shell; the package only builds the binary.
  doCheck = false;

  meta = {
    homepage = "https://github.com/kakusika/omniput";
    license = lib.licenses.gpl3Plus;
    platforms = lib.platforms.linux;
    description = "omniput tray, notifications, and Slint GUI";
    mainProgram = "omniput-gui";
  };
}
