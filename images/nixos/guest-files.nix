# The guest side of the NixOS image: msks-guestd (bin/) and the seed consumer
# shared with the Alpine images (libexec/msks/seed.sh).
{ lib, rustPlatform }:
rustPlatform.buildRustPackage {
  pname = "msks-guest";
  version = "0.1.0";
  src = lib.cleanSourceWith {
    src = lib.cleanSource ../..;
    # only what cargo needs: an edit under images/ or docs/ does not rebuild guestd
    filter = path: _type:
      let b = baseNameOf path; in
      !(builtins.elem b [ "target" "reference" ".cache" ".git" "images" "docs" "scripts" "dist" "packaging" ]);
  };
  cargoLock.lockFile = ../../Cargo.lock;
  cargoBuildFlags = [ "-p" "msks-guestd" ];
  doCheck = false;
  postInstall = ''
    install -Dm755 ${../common/etc/msks/seed.sh} $out/libexec/msks/seed.sh
  '';
  meta = {
    description = "msks guest agent and seed consumer for the NixOS workspace image";
    license = lib.licenses.mit;
    mainProgram = "msks-guestd";
  };
}
