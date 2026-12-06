# NixOS module: installs omniput system-wide and opens the firewall. The
# daemon itself runs per user in the graphical session; use the
# home-manager module (`services.omniput`) for that.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.omniput;
  inherit (lib)
    literalExpression
    mkEnableOption
    mkIf
    mkMerge
    mkOption
    optional
    types
    ;
in
{
  options.programs.omniput = {
    enable = mkEnableOption "omniput (keyboard and mouse sharing)";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.omniput;
      defaultText = literalExpression "omniput.packages.\${system}.omniput";
      description = ''
        The omniput package installed system-wide (`omniput` and
        `omniput-daemon` side by side, as `omniput service install` expects).
        With home-manager's `services.omniput`, the user service uses its own
        `daemonPackage` instead.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Open the UDP port omniput listens on, and UDP 5353 for finding PCs
        on the local network (mDNS).
      '';
    };

    port = mkOption {
      type = types.port;
      default = 24950;
      description = "UDP port omniput listens on (must match the daemon's listen address).";
    };

    inputd = {
      enable = mkEnableOption "uinput access for `omniput-inputd` (users in the `input` group)";
    };
  };

  config = mkMerge [
    (mkIf cfg.enable {
      environment.systemPackages = [ cfg.package ];

      networking.firewall.allowedUDPPorts =
        optional cfg.openFirewall cfg.port ++ optional cfg.openFirewall 5353;
    })
    (mkIf cfg.inputd.enable {
      hardware.uinput.enable = true;
      services.udev.extraRules = ''
        KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"
      '';
    })
  ];
}
