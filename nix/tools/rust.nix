# Cargo subcommands for day-to-day Rust work. The toolchain's own components
# (clippy, rustfmt, rust-analyzer) are in toolchains/rust.nix.
{ pkgs }:
{
  packages = with pkgs; [
    cargo-edit
    cargo-outdated
    cargo-nextest
  ];
}
