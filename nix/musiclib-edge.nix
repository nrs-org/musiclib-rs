# The always-on player server for a VPS (docs/plan-edge-server.md): only the
# `edge` binary, without the desktop features (MPRIS, Discord IPC) or
# libffi that the full server builds with.
{
  lib,
  runCommand,
  craneLib,
  ui-css,
  pkg-config,
  openssl,
}:

let
  # The player stylesheet is generated (nix/ui-css.nix), not committed:
  # lay it into the source that `include_dir!` embeds.
  src =
    runCommand "musiclib-edge-src"
      {
        base = lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions [
            ../Cargo.toml
            ../Cargo.lock
            ../src
            # Starter configs that src/app_dirs.rs embeds.
            ../config/providers.example.yaml
            ../config/http.example.yaml
            ../config/fetch_options
          ];
        };
      }
      ''
        cp -r $base $out
        chmod -R u+w $out
        install -Dm644 ${ui-css}/ui.css $out/src/bin/server/frontend/css/ui.css
      '';
  commonArgs = {
    pname = "musiclib-edge";
    inherit src;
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
