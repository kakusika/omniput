# Slint on Linux: its winit backend dlopens Wayland and xkbcommon at run time.
{ pkgs }:
{
  runtimeDependencies = with pkgs; [
    wayland
    libxkbcommon
  ];
}
