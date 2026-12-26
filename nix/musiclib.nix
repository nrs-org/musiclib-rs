{
  lib,
  runCommand,
  craneLib,
  ui-css,
  cacert,
  pkg-config,
  libffi,
  openssl,
}:

let
  # The player stylesheet is generated (nix/ui-css.nix), not committed:
  # lay it into the source that `include_dir!` embeds.
  src =
    runCommand "musiclib-src"
      {
        base = lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions [
            ../Cargo.toml
            ../Cargo.lock
            ../src
            # Tests read the example match script.
            ../config
          ];
        };
      }
      ''
        cp -r $base $out
        chmod -R u+w $out
        install -Dm644 ${ui-css}/ui.css $out/src/bin/server/frontend/css/ui.css
      '';
  commonArgs = {
    inherit src;
    strictDeps = true;
    # match.rhai loads its matcher library through the ffi module; include NRS
    # store + player extension in the full package.
    cargoExtraArgs = "--locked --features ffi-system,store_protocol,nrs";
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [
      libffi
      openssl
    ];
  };

  # Dependencies only change with Cargo.lock, so source edits reuse this build.
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;

    # reqwest loads the system CA certificates when it builds a client, and
    # the sandbox has none. Tests only contact local mock servers.
    preCheck = ''
      export SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt
    '';

    # Binary names such as `server` and `import` are generic on a shared PATH.
    # update_fixtures records test fixtures and is only useful in a checkout.
    postInstall = ''
      install -Dm644 ${../LICENSE} $out/share/doc/musiclib/LICENSE
      rm $out/bin/update_fixtures
      for bin in $out/bin/*; do
        mv "$bin" "$out/bin/musiclib-$(basename "$bin")"
      done
    '';

    meta = {
      license = lib.licenses.agpl3Plus;
      description = "Music library and NRS music store";
      mainProgram = "musiclib-server";
    };
  }
)
