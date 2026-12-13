# NixOS module for the edge server (docs/plan-edge-server.md):
#
#   imports = [ musiclib-rs.nixosModules.edge ];
#   services.musiclib-edge = {
#     enable = true;
#     syncKeys = [ "ssh-ed25519 AAAA... sync@pc" ];
#   };
#
# then expose it on the tailnet only (the player has no login):
#   tailscale serve --bg 4610
#
# The PC's sync (nrs-next's scripts/edge-sync.py) logs in over SSH as
# `user` to copy the library into `dataDir`/staging.db with sqlite3_rsync,
# then calls the server's /api/edge endpoints through the tailnet.
packages:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.musiclib-edge;
in
{
  options.services.musiclib-edge = {
    enable = lib.mkEnableOption "the musiclib edge server";
    package = lib.mkOption {
      type = lib.types.package;
      default = packages.${pkgs.stdenv.hostPlatform.system}.musiclib-edge;
      defaultText = lib.literalExpression "musiclib-rs.packages.\${system}.musiclib-edge";
    };
    listen = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1:4610";
      description = "Listen address. Keep it on loopback behind `tailscale serve`.";
    };
    dataDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/musiclib-edge";
    };
    user = lib.mkOption {
      type = lib.types.str;
      default = "musiclib-edge";
      description = "Runs the server, and is who the PC's sync logs in as.";
    };
    corsOrigins = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "https://musiclib.example.workers.dev" ];
      description = ''
        Exact origins of the hosted PWA (see docs/hosted-pwa.md) that may call
        this server from a browser. Empty: none.
      '';
    };
    syncKeys = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "SSH public keys the PC's sync logs in with.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.${cfg.user} = { };
    users.users.${cfg.user} = {
      isSystemUser = true;
      group = cfg.user;
      home = cfg.dataDir;
      createHome = true;
      # A login shell, for the sync's `sqlite3_rsync` over SSH.
      shell = pkgs.bashInteractive;
      openssh.authorizedKeys.keys = cfg.syncKeys;
    };
    # The remote half of the sync's sqlite3_rsync.
    environment.systemPackages = [ pkgs.sqlite-rsync ];

    systemd.services.musiclib-edge = {
      description = "musiclib edge server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} --listen ${cfg.listen} --data-dir ${cfg.dataDir}";
        User = cfg.user;
        Group = cfg.user;
        Restart = "always";
        RestartSec = 5;
        Environment = [
          "RUST_LOG=warn,edge=info"
        ]
        ++ lib.optional (
          cfg.corsOrigins != [ ]
        ) "MUSICLIB_CORS_ORIGINS=${lib.concatStringsSep "," cfg.corsOrigins}";
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = "read-only";
        ReadWritePaths = [ cfg.dataDir ];
      };
    };
  };
}
