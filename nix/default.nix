{
  flake-parts,
  self,
  ...
}@inputs:
flake-parts.lib.mkFlake { inherit inputs; } {
  imports = [
    ./base.nix
  ];

  perSystem =
    {
      lib,
      pkgs,
      craneLib,
      ...
    }:
    let
      # Not a package: shared crane arguments and dependency artifacts.
      omniput-deps = pkgs.callPackage ./pkgs/omniput-deps.nix { inherit craneLib; };
    in
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux rec {
        omniput-cli = pkgs.callPackage ./pkgs/omniput-cli.nix { inherit craneLib omniput-deps; };
        omniput-daemon = pkgs.callPackage ./pkgs/omniput-daemon.nix { inherit craneLib omniput-deps; };
        omniput-clipboard = pkgs.callPackage ./pkgs/omniput-clipboard.nix {
          inherit craneLib omniput-deps;
        };
        omniput-inputd = pkgs.callPackage ./pkgs/omniput-inputd.nix { inherit craneLib omniput-deps; };
        omniput-gui = pkgs.callPackage ./pkgs/omniput-gui.nix { inherit craneLib; };
        omniput-overlay = pkgs.callPackage ./pkgs/omniput-overlay.nix { inherit craneLib; };
        omniput = pkgs.symlinkJoin {
          name = "omniput-${omniput-cli.version}";
          paths = [
            omniput-cli
            omniput-daemon
            omniput-clipboard
            omniput-inputd
            omniput-gui
            omniput-overlay
          ];
          meta = omniput-cli.meta // {
            description = "Share keyboard and mouse between Linux and Windows";
          };
        };
        default = omniput;
      };
    };

  flake = {
    nixosModules = rec {
      omniput = import ./modules/nixos.nix self;
      default = omniput;
    };
    homeManagerModules = rec {
      omniput = import ./modules/home-manager.nix self;
      default = omniput;
    };
  };
}
