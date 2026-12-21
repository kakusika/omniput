{
  flake-parts,
  self,
  ...
}@inputs:
flake-parts.lib.mkFlake { inherit inputs; } {
  systems = [
    "x86_64-linux"
    "aarch64-linux"
    "aarch64-darwin"
  ];

  imports = [ inputs.treefmt-nix.flakeModule ];

  perSystem =
    {
      lib,
      pkgs,
      system,
      ...
    }:
    let
      sisho = inputs.sisho.packages.${system};

      mingw = import ./toolchains/mingw.nix { inherit pkgs; };
      rust = import ./toolchains/rust.nix {
        inherit pkgs;
        inherit (inputs) crane;
        fenix = inputs.fenix.packages.${system};
        targets = mingw.rustTargets;
      };

      deps = {
        linux = import ./deps/linux.nix { inherit pkgs; };
        slint = import ./deps/slint.nix { inherit pkgs; };
        skia = import ./deps/skia.nix { inherit pkgs; };
        omniput = import ./deps/omniput.nix { inherit pkgs; };
      };

      tools = {
        tomet = import ./tools/tomet.nix { inherit sisho; };
        rust = import ./tools/rust.nix { inherit pkgs; };
        slint = import ./tools/slint.nix { inherit pkgs; };
        gpu = import ./tools/gpu.nix { inherit pkgs; };
      };

      inherit (rust) craneLib;
      pkgsShared = pkgs.callPackage ./pkgs/shared.nix { inherit craneLib deps; };
    in
    {
      devShells.default = pkgs.callPackage ./shells/dev.nix {
        inherit
          rust
          mingw
          deps
          tools
          ;
      };

      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux rec {
        omniput-cli = pkgs.callPackage ./pkgs/omniput-cli.nix {
          inherit craneLib;
          base = pkgsShared.plain;
        };
        omniput-daemon = pkgs.callPackage ./pkgs/omniput-daemon.nix {
          inherit craneLib;
          base = pkgsShared.plain;
        };
        omniput-clipboard = pkgs.callPackage ./pkgs/omniput-clipboard.nix {
          inherit craneLib;
          base = pkgsShared.plain;
        };
        omniput-inputd = pkgs.callPackage ./pkgs/omniput-inputd.nix {
          inherit craneLib;
          base = pkgsShared.plain;
        };
        omniput-tablet = pkgs.callPackage ./pkgs/omniput-tablet.nix {
          inherit craneLib;
          base = pkgsShared.plain;
        };
        omniput-gui = pkgs.callPackage ./pkgs/omniput-gui.nix {
          inherit craneLib;
          base = pkgsShared.slint;
        };
        omniput-overlay = pkgs.callPackage ./pkgs/omniput-overlay.nix {
          inherit craneLib;
          base = pkgsShared.slint;
        };
        omniput-ref = pkgs.callPackage ./pkgs/omniput-ref.nix {
          inherit craneLib;
          base = pkgsShared.slint;
        };
        omniput-drop = pkgs.callPackage ./pkgs/omniput-drop.nix {
          inherit craneLib;
          base = pkgsShared.slint;
        };
        omniput = pkgs.symlinkJoin {
          name = "omniput-${omniput-cli.version}";
          paths = [
            omniput-cli
            omniput-daemon
            omniput-clipboard
            omniput-inputd
            omniput-tablet
            omniput-gui
            omniput-overlay
            omniput-ref
            omniput-drop
          ];
          meta = omniput-cli.meta // {
            description = "Share keyboard and mouse between Linux and Windows";
          };
        };
        default = omniput;
      };

      treefmt = import ./formatter.nix {
        inherit pkgs;
        inherit (sisho) tomet;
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
