# Not built in CI: a Nix evaluation of this file has not been run.
# nix-build -E 'with import <nixpkgs> {}; callPackage ./packaging/nix/package.nix {}'
{ lib, rustPlatform, pkg-config }:
rustPlatform.buildRustPackage {
  pname = "msks";
  version = "0.1.0";
  src = lib.cleanSource ../..;
  cargoLock.lockFile = ../../Cargo.lock;
  cargoBuildFlags = [ "-p" "msks" "-p" "msksd" "-p" "virtiofsd-as" ];
  doCheck = false; # the e2e tests start daemons and need real files
  nativeBuildInputs = [ pkg-config ];
  meta = {
    description = "AI workspaces as cloud-hypervisor microVMs";
    license = lib.licenses.mit;
    mainProgram = "msks";
  };
}
