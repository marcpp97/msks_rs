# Build of the owner-exec helper (crate `virtiofsd-as`) with virtiofsd's store
# path compiled in as the one exec target. UNTESTED: written without a Nix
# toolchain.
# Usage: pkgs.callPackage ./virtiofsd-as.nix { src = ../..; }
{ lib, rustPlatform, virtiofsd, src }:
rustPlatform.buildRustPackage {
  pname = "virtiofsd-as";
  version = "0.1.0";
  inherit src;
  cargoLock.lockFile = src + "/Cargo.lock";
  cargoBuildFlags = [ "-p" "virtiofsd-as" ];
  cargoTestFlags = [ "-p" "virtiofsd-as" ];
  # Compile-time, so no caller can point the exec at another binary.
  VIRTIOFSD_PATH = "${virtiofsd}/bin/virtiofsd";
  passthru.virtiofsdBin = "${virtiofsd}/bin/virtiofsd";
  meta = {
    description = "msks owner-exec helper: exec virtiofsd as a named uid";
    mainProgram = "virtiofsd-as";
    platforms = lib.platforms.linux;
  };
}
