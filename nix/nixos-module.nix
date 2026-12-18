self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.akort;
in
{
  options.services.akort = {
    enable = lib.mkEnableOption "the Akort daemon (akortd) as a systemd user service, plus the desktop client";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "akort.packages.\${system}.default";
      description = "The Akort package providing akortd, akort-mcp-bridge and akort-desktop.";
    };

    workspaces = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        dotfiles = "/home/alice/.dotfiles";
      };
      description = "Workspaces the daemon may operate on, as id = directory.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "--listen"
        "127.0.0.1:50051"
      ];
      description = "Extra command-line arguments for akortd.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    systemd.user.services.akortd = {
      description = "Akort daemon";
      wantedBy = [ "default.target" ];
      environment.PATH = lib.mkForce (
        lib.concatStringsSep ":" [
          "${pkgs.git}/bin"
          "/run/wrappers/bin"
          "%h/.nix-profile/bin"
          "/etc/profiles/per-user/%u/bin"
          "/run/current-system/sw/bin"
        ]
      );
      serviceConfig = {
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe' cfg.package "akortd")
            "--state-dir"
            "%S/akort"
          ]
          ++ lib.concatMap (id: [
            "--workspace"
            "${id}=${cfg.workspaces.${id}}"
          ]) (lib.attrNames cfg.workspaces)
          ++ cfg.extraArgs
        );
        StateDirectory = "akort";
        StateDirectoryMode = "0700";
        Restart = "on-failure";
        RestartSec = 5;
        # Keep akort-shim workers alive across daemon upgrades; akortd sweeps shims on operator stop.
        KillMode = "process";
      };
    };
  };
}
