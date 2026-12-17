# The NixOS workspace guest (see README.md). The image ships this file as
# /etc/nixos/msks-image.nix and a configuration.nix that imports it, so
# `nixos-rebuild switch` in a workspace rebuilds the same system plus whatever
# the user adds. Nothing here depends on the msks-rs checkout: the guest agent
# arrives as a package (msks.guest.package).
{ config, lib, pkgs, ... }:
let
  cfg = config.msks.guest;
in
{
  options.msks.guest.package = lib.mkOption {
    type = lib.types.package;
    description = "msks-guestd (bin/msks-guestd) and the seed consumer (libexec/msks/seed.sh).";
  };

  config = {
    # Direct kernel boot (the VMM loads the image's kernel and initrd): no bootloader.
    boot.loader.grub.enable = false;
    boot.kernelParams = [ "console=ttyS0" ];
    boot.initrd.availableKernelModules = [ "virtio_pci" "virtio_blk" "ext4" ];
    # The same set the Alpine images load (images/common/etc/msks/modules).
    boot.kernelModules = [
      "virtio_net" "virtio_balloon" "virtiofs" "isofs" "button" "evdev"
      "vsock" "vmw_vsock_virtio_transport"
    ];
    # Bun, Node and the JVM map more than a small guest has (images/README.md, Memory).
    boot.kernel.sysctl."vm.overcommit_memory" = 1;
    zramSwap = { enable = true; memoryPercent = 50; };

    # Root rw on the workspace's overlay, grown to the overlay's size at boot
    # (the daemon only grows the disk: POST /workspaces/{id}/resize).
    fileSystems."/" = { device = "/dev/vda"; fsType = "ext4"; autoResize = true; };
    fileSystems."/home" = {
      device = "/dev/disk/by-label/msks-home";
      fsType = "ext4";
      options = [ "noatime" "nofail" "x-systemd.device-timeout=30s" ];
    };

    # The seed names the host (writes /etc/hostname), so NixOS declares none.
    networking.hostName = "";
    networking.useDHCP = false;
    networking.useNetworkd = true;
    networking.firewall.enable = false; # egress is enforced on the host
    systemd.network.wait-online.enable = false;
    systemd.network.networks."80-msks" = {
      matchConfig.Name = "en* eth*";
      DHCP = "yes";
    };
    services.resolved.enable = true;

    # The seed writes the interceptor CA to /etc/msks/ and a profile.d export
    # NixOS never sources; fold it into the system bundle. Read at rebuild (an
    # impure path, the config is non-flake), so it applies from the workspace's
    # first `nixos-rebuild switch` on.
    security.pki.certificateFiles =
      lib.optional (builtins.pathExists /etc/msks/interceptor-ca.crt) /etc/msks/interceptor-ca.crt;

    # The guest agent: how msks opens shells, runs commands and copies files
    # (vsock port 1024). Not restarted by a rebuild: that would drop the session
    # running `nixos-rebuild switch`. KillMode=process keeps sessions alive if
    # the agent itself restarts.
    systemd.services.msks-guestd = {
      description = "msks guest agent";
      wantedBy = [ "multi-user.target" ];
      wants = [ "systemd-modules-load.service" ];
      after = [ "systemd-modules-load.service" ];
      restartIfChanged = false;
      environment.MSKS_GUESTD_PATH = "${cfg.package}/bin/msks-guestd";
      serviceConfig = {
        # Commands wait for msks-seed's marker (shares mounted, keys planted).
        ExecStart = "${cfg.package}/bin/msks-guestd --seed-gate /run/msks/seed-done";
        Restart = "always";
        RestartSec = 1;
        KillMode = "process";
      };
    };

    # The seed (script provisioner): `#!` user-data once per instance id, the
    # identity's per-boot scripts every boot. Its scripts expect the usual tools.
    systemd.services.msks-seed = {
      description = "msks seed (user-data and per-boot scripts)";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" "systemd-modules-load.service" ];
      wants = [ "systemd-modules-load.service" ];
      restartIfChanged = false;
      path = [ "/run/wrappers" "/run/current-system/sw" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${cfg.package}/libexec/msks/seed.sh";
      };
    };

    # Accounts: the seed adds the login user with useradd, so users stay mutable.
    users.mutableUsers = true;
    users.users.msks = {
      uid = 1000;
      isNormalUser = true;
      group = "msks";
      extraGroups = [ "wheel" ];
      home = "/home/msks";
      createHome = false; # on the /home volume, made by the seed
      hashedPassword = "!";
      shell = pkgs.bashInteractive;
    };
    users.groups.msks.gid = 1000;
    security.sudo.wheelNeedsPassword = false;
    services.getty.autologinUser = "root"; # the serial console

    services.openssh = {
      enable = true;
      settings = {
        PasswordAuthentication = false;
        KbdInteractiveAuthentication = false;
        PermitRootLogin = "prohibit-password";
      };
    };

    nix.enable = true;
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    documentation.enable = false;

    environment.systemPackages = [
      cfg.package pkgs.shadow pkgs.nettools pkgs.e2fsprogs pkgs.rsync pkgs.git
    ];

    system.stateVersion = lib.trivial.release;
  };
}
