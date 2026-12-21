# Rust from fenix. Everything fenix ships as a toolchain component lives here,
# because components only work combined into one sysroot: the dev shell gets
# the compiler with clippy, rustfmt, rust-src and rust-analyzer; crane builds
# the packages with cargo and rustc alone. Both carry the std of every target
# in `targets`. Separate cargo tools belong in tools/rust.nix.
{
  pkgs,
  fenix,
  crane,
  targets ? [ ],
}:
let
  targetStds = map (target: fenix.targets.${target}.stable.rust-std) targets;
  full = fenix.combine (
    [
      (fenix.stable.withComponents [
        "cargo"
        "clippy"
        "rustc"
        "rust-src"
        "rustfmt"
        "rust-analyzer"
      ])
    ]
    ++ targetStds
  );
  minimal = fenix.combine (
    [
      fenix.stable.cargo
      fenix.stable.rustc
    ]
    ++ targetStds
  );
in
{
  packages = [ full ];
  craneLib = (crane.mkLib pkgs).overrideToolchain (_: minimal);
}
