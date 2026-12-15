# The always-on player server for a VPS (docs/plan-edge-server.md): only the
# `edge` binary, without the desktop features (MPRIS, Discord IPC) or
# libffi that the full server builds with.
{
  lib,
  craneLib,
  pkg-config,
  openssl,
}:

let
  commonArgs = {
    pname = "musiclib-edge";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../src
      ];
    };
    strictDeps = true;
    cargoExtraArgs = "--locked --no-default-features --bin edge";
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ openssl ];
    # The full package (`musiclib`) runs the tests.
    doCheck = false;
  };
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;
    postInstall = ''
      install -Dm644 ${../LICENSE} $out/share/doc/musiclib-edge/LICENSE
      mv $out/bin/edge $out/bin/musiclib-edge
    '';
    meta = {
      license = lib.licenses.agpl3Plus;
      description = "Always-on musiclib player, serving a copy of the PC's library";
      mainProgram = "musiclib-edge";
    };
  }
)
