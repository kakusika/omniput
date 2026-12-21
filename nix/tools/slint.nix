# Editing Slint UI: the language server, the previewer and the string extractor.
{ pkgs }:
{
  packages = with pkgs; [
    slint-lsp
    slint-viewer
    slint-tr-extractor
  ];
}
