# The `nixos-dev` image's extra layer (nix-build images/nixos --arg dev true):
# the tools of the Alpine `dev` image and Claude Code as the image's agent.
# Shipped as /etc/nixos/msks-dev.nix and imported by the workspace's
# configuration.nix, so a rebuild in the workspace keeps it.
{ lib, pkgs, ... }:
{
  # Claude Code is unfree; allow only it (the guest's rebuilds read this too).
  nixpkgs.config.allowUnfreePredicate = pkg: builtins.elem (lib.getName pkg) [ "claude-code" ];

  environment.systemPackages = with pkgs; [
    claude-code
    gh ripgrep curl jq less nano strace
    gcc gnumake pkg-config
  ];

  # The agent `msks agent` opens in this image (images/README.md) and its
  # definition (docs/images.md): the same as the Alpine `dev` image's, without
  # `install` (Claude Code comes from nixpkgs above).
  environment.etc."msks/agent".text = "claude\n";
  environment.etc."msks/agents.d/claude".text = ''
    command=claude
    auto=--dangerously-skip-permissions
    resume=--continue
    skills=.claude/skills
    mcp=claude
    seed=claude
  '';
}
