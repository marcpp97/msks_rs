# NixOS module for msksd. Evaluates and builds virtiofsd-as in a container (nixos/nix); never booted on a real NixOS machine.
# Usage: imports = [ ./module.nix ]; services.msksd = { enable = true; package = ...; uplink = "eno1"; };
{ config, lib, pkgs, ... }:
let
  cfg = config.services.msksd;
  yaml = pkgs.formats.yaml { };
in
{
  options.services.msksd = {
    enable = lib.mkEnableOption "the msks daemon";
    package = lib.mkOption {
      type = lib.types.package;
      description = "Package providing the msksd binary.";
    };
    uplink = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Host uplink interface for workspace egress NAT.";
    };
    settings = lib.mkOption {
      type = yaml.type;
      default = { };
      description = "Contents of /etc/msks/msksd.yaml (MSKSD_* keys, lower case, no prefix).";
    };
    virtiofsdAs = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = null;
      description = ''
        The owner-exec helper (see ./virtiofsd-as.nix, built against
        pkgs.virtiofsd). When set it is installed as the setuid wrapper
        msks-virtiofsd-as (root:msksd 4750) so shares of workspaces owned by
        another user can run; msksd.yaml points at it and at the same virtiofsd.
      '';
    };
    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Users added to the msks group (socket access).";
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.msks = { };
    users.groups.msksd = { };
    users.users = {
      msksd = {
        isSystemUser = true;
        group = "msksd";
        extraGroups = [ "kvm" "msks" ];
        home = "/var/lib/msksd";
      };
    } // lib.genAttrs cfg.users (_: { extraGroups = [ "msks" ]; });

    boot.kernelModules = [ "tun" "nf_tables" "nfnetlink_queue" "nft_queue" "vhost_net" ];
    boot.kernel.sysctl = {
      "net.ipv4.ip_forward" = 1;
      "net.ipv4.conf.all.route_localnet" = 1;
    };
    security.wrappers.msks-virtiofsd-as = lib.mkIf (cfg.virtiofsdAs != null) {
      source = "${cfg.virtiofsdAs}/bin/virtiofsd-as";
      owner = "root";
      group = "msksd";
      setuid = true;
      permissions = "u+rx,g+x";
    };
    environment.etc."msks/msksd.yaml".source = yaml.generate "msksd.yaml" (
      lib.optionalAttrs (cfg.virtiofsdAs != null) {
        virtiofsd = cfg.virtiofsdAs.passthru.virtiofsdBin;
        virtiofsd_as = "${config.security.wrapperDir}/msks-virtiofsd-as";
      } // cfg.settings
    );
    environment.systemPackages = [ cfg.package pkgs.cloud-hypervisor pkgs.virtiofsd pkgs.qemu-utils pkgs.e2fsprogs pkgs.cdrkit ];

    systemd.services.msksd = {
      description = "msks daemon (workspaces as cloud-hypervisor microvms)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [ pkgs.cloud-hypervisor pkgs.virtiofsd pkgs.qemu-utils pkgs.e2fsprogs pkgs.cdrkit pkgs.iproute2 pkgs.nftables ];
      environment = {
        MSKSD_EGRESS_ENABLED = "true";
        MSKSD_SOCKET = "/run/msks/msksd.sock";
        MSKSD_SOCKET_GROUP = "msks";
        MSKSD_STATE_DIR = "/var/lib/msksd";
      } // lib.optionalAttrs (cfg.uplink != null) { MSKSD_EGRESS_UPLINK = cfg.uplink; };
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/msksd";
        ExecReload = "${pkgs.coreutils}/bin/kill -HUP $MAINPID";
        User = "msksd";
        Group = "msksd";
        SupplementaryGroups = [ "msks" "kvm" ];
        AmbientCapabilities = [ "CAP_NET_ADMIN" "CAP_NET_BIND_SERVICE" ];
        CapabilityBoundingSet = [ "CAP_NET_ADMIN" "CAP_NET_BIND_SERVICE" "CAP_SETGID" "CAP_SETPCAP" "CAP_SETUID" ];
        StateDirectory = "msksd";
        RuntimeDirectory = "msks";
        KillMode = "mixed";
        Restart = "always";
        RestartSec = 1;
        TimeoutStopSec = "180s";
      };
    };
  };
}
