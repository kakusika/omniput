# What a Linux build takes from the system: Wayland and input, audio, fonts, the GPU, TLS.
{ pkgs }:
{
  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = with pkgs; [
    wayland
    libxkbcommon
    libinput
    pipewire
    alsa-lib
    openssl
    glib
    fontconfig
    freetype
    fcitx5
    libGL
    mesa
    vulkan-loader
  ];
  runtimeDependencies = with pkgs; [
    openssl
    wayland
    libxkbcommon
    pipewire
    alsa-lib
    fontconfig
    freetype
    mesa
    libGL
    vulkan-loader
    fcitx5
  ];
  # NixOS puts the GPU drivers here.
  libraryPath = [ "/run/opengl-driver/lib" ];
}
