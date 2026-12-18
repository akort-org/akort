self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.akort;
  workspaceArgs = lib.concatMap (id: [
    "--workspace"
    "${id}=${cfg.workspaces.${id}}"
  ]) (lib.attrNames cfg.workspaces);
  launcher = pkgs.writeShellScript "akortd-launch" ''
    export PATH="${lib.makeBinPath [ pkgs.git ]}:/etc/profiles/per-user/$USER/bin:$HOME/.nix-profile/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    state="''${AKORT_STATE_DIR:-''${XDG_STATE_HOME:-$HOME/.local/state}/akort}"
    mkdir -p "$state"
    chmod 700 "$state"
    exec >>"$state/akortd.log" 2>&1
    exec ${lib.getExe' cfg.package "akortd"} --state-dir "$state" ${
      lib.escapeShellArgs (workspaceArgs ++ cfg.extraArgs)
    }
  '';
in
{
  options.services.akort = {
    enable = lib.mkEnableOption "the Akort daemon (akortd) as a launchd user agent, plus the desktop client";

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
        dotfiles = "/Users/alice/.dotfiles";
      };
      description = "Workspaces the daemon may operate on, as id = directory.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Extra command-line arguments for akortd.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    launchd.user.agents.akortd.serviceConfig = {
      ProgramArguments = [ "${launcher}" ];
      RunAtLoad = true;
      KeepAlive = true;
      ProcessType = "Background";
      # Keep akort-shim workers alive across daemon upgrades; akortd sweeps shims on operator stop.
      AbandonProcessGroup = true;
    };
  };
}
