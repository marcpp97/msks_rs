# NixOS image

A NixOS workspace image that meets the guest contract, built with Nix instead
of the Docker/Alpine pipeline of `scripts/build-image.sh`:

```
nix-build images/nixos            # needs Nix with KVM (make-disk-image boots a VM)
msks image import result/workspace-nixos-base-<release>.tar.zst
msks create box --image nixos-base
```

`<nixpkgs>` is the one evaluated (`nix-build images/nixos --arg pkgs 'import <other> {}'`
for another).

`nix-build images/nixos --arg dev true` builds `nixos-dev`: the same image plus
`dev.nix` (shipped as `/etc/nixos/msks-dev.nix` and imported, so rebuilds keep
it): Claude Code from nixpkgs (unfree, allowed by name only) as the image's
agent (`/etc/msks/agent` = `claude` and its definition in
`/etc/msks/agents.d/claude`, for `msks agent`), gh, ripgrep, curl, jq,
less, nano, strace, gcc, make, pkg-config. Unlike the Alpine `dev`, no Docker.
Claude Code comes from the nixpkgs the image is built from and does not update
itself; a newer one comes with a rebuild.

What it has, compared with the Alpine images:

- systemd; `msks-guestd` as the unit `msks-guestd` (vsock 1024), not restarted
  by a rebuild; `images/common/etc/msks/seed.sh` as the unit `msks-seed`
  (provisioner `script`, as the Alpine images).
- The user `msks` (uid 1000, wheel, sudo without password), `/home` by the label
  `msks-home`, DHCP on networkd, resolved, sshd (keys only), zram swap, the same
  kernel modules, `vm.overcommit_memory=1`. The root filesystem grows to the
  overlay's size at boot.
- **A live nix.** The store is registered, the nixpkgs it was built from is
  root's channel, and `/etc/nixos/configuration.nix` imports the image's module
  (`/etc/nixos/msks-image.nix`, this directory's `module.nix`), so
  `sudo nixos-rebuild switch` in a workspace rebuilds it with whatever is added
  there. The cmdline boots the system profile, so a rebuild survives
  stop/start; the kernel stays the image's.
- The interceptor CA joins the system trust bundle at the first rebuild in the
  workspace (the seed's `/etc/profile.d` export is not read on NixOS); until
  then HTTPS through a placeholder swap fails verification.
- No `idle-reclaim` yet; no host-tool shims.

Files: `default.nix` (the image and its archive), `module.nix` (the guest
system), `dev.nix` (the `nixos-dev` layer), `guest-files.nix` (`msks-guestd`
and `seed.sh` as one package).
