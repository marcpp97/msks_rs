# The NixOS workspace image: nix-build images/nixos
#   -> result/workspace-nixos-base-<release>.tar.zst  (msks image import <it>)
# `--arg dev true`: nixos-dev, the same plus dev.nix (dev tools, Claude Code).
# Needs Nix with KVM (make-disk-image boots a VM to install the system); no Docker.
{ pkgs ? import <nixpkgs> { }, dev ? false }:
let
  inherit (pkgs) lib;
  guest = pkgs.callPackage ./guest-files.nix { };

  config = (import (pkgs.path + "/nixos/lib/eval-config.nix") {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ ./module.nix { msks.guest.package = guest; } ] ++ lib.optional dev ./dev.nix;
  }).config;

  # What the guest's `nixos-rebuild switch` evaluates: the module shipped next
  # to it and the agent already in the store (registered in the image's db).
  configFile = pkgs.writeText "configuration.nix" ''
    # msks NixOS workspace. Add settings or imports here, then
    # `sudo nixos-rebuild switch`. msks-image.nix is the image's own module.
    { ... }:
    {
      imports = [ ./msks-image.nix ${lib.optionalString dev "./msks-dev.nix "}];
      msks.guest.package = builtins.storePath "${guest}";
    }
  '';

  rootfs = import (pkgs.path + "/nixos/lib/make-disk-image.nix") {
    inherit lib pkgs config configFile;
    name = "msks-nixos-rootfs";
    format = "raw";
    partitionTableType = "none";
    label = "msks-root";
    diskSize = "auto";
    additionalSpace = "1024M";
    installBootLoader = false;
    copyChannel = true; # <nixpkgs> resolves in the guest without a network
    contents = [
      { source = ./module.nix; target = "/etc/nixos/msks-image.nix"; mode = "0644"; }
    ] ++ lib.optional dev
      { source = ./dev.nix; target = "/etc/nixos/msks-dev.nix"; mode = "0644"; };
  };

  kernel = config.boot.kernelPackages.kernel;
  name = if dev then "nixos-dev" else "nixos-base";
  version = config.system.nixos.release;
  # The system profile, not the store path: a rebuild in the workspace
  # moves the profile, so it survives stop/start (the kernel stays the image's).
  cmdline = lib.concatStringsSep " " ([ "rw" "init=/nix/var/nix/profiles/system/init" ]
    ++ config.boot.kernelParams);
  imageJson = builtins.toJSON {
    schema = 2;
    arch = "x86_64";
    inherit name version cmdline;
    description = "NixOS ${config.system.nixos.version}, systemd, msks-guestd, nix (rebuildable in the workspace)"
      + lib.optionalString dev ", dev tools and Claude Code";
    kernel_version = kernel.modDirVersion;
    kernel_format = "bzImage";
    capabilities.provisioner = "script";
  };
in
pkgs.runCommand "workspace-${name}-${version}"
  {
    nativeBuildInputs = [ pkgs.zstd pkgs.gnutar ];
    passthru = { inherit config guest rootfs; };
  }
  ''
    W=$TMPDIR/w
    mkdir -p $W/layer/boot $W/layer/disk $W/arc $out
    cp ${kernel}/${config.system.boot.loader.kernelFile} $W/layer/boot/vmlinuz
    cp ${config.system.build.initialRamdisk}/${config.system.boot.loader.initrdFile} $W/layer/boot/initrd.img
    cp ${rootfs}/nixos.img $W/layer/disk/rootfs.ext4
    printf '%s\n' ${lib.escapeShellArg imageJson} > $W/layer/disk/image.json
    chmod -R u+w $W/layer

    # The containerDisk layout of scripts/build-image.sh.
    id=$(sha256sum $W/layer/disk/image.json | cut -c1-64)
    mkdir -p $W/arc/$id
    T="--sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner"
    tar $T -C $W/layer -cf $W/arc/$id/layer.tar boot disk
    printf '[{"Layers":["%s/layer.tar"]}]' "$id" > $W/arc/manifest.json
    printf '{"%s":{"%s":"%s"}}' ${name} ${version} "$id" > $W/arc/repositories
    tar $T -C $W/arc -cf - manifest.json repositories "$id" \
      | zstd -q -19 -T$NIX_BUILD_CORES -o $out/workspace-${name}-${version}.tar.zst
    cp $W/layer/disk/image.json $out/image.json
  ''
