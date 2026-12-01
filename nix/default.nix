{
  flake-parts,
  ...
}@inputs:
flake-parts.lib.mkFlake { inherit inputs; } {
  imports = [
    ./base.nix
  ];

  # No packages yet: the workspace has no crates until the design in
  # tmtroot/architecture.tmt settles. The dev shell comes from base.nix.
}
