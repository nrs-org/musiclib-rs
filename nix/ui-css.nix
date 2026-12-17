# The player's stylesheet (Tailwind + daisyUI, built from ../web). It is not
# committed: the Rust packages overlay this onto their source before
# `include_dir!` embeds the frontend. Outside Nix, `npm --prefix web run build`.
{
  lib,
  buildNpmPackage,
}:

buildNpmPackage {
  pname = "musiclib-ui-css";
  version = "0";

  # Tailwind scans the frontend (see the @source lines in web/src/app.css), so
  # the layout of the checkout is kept.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../web/package.json
      ../web/package-lock.json
      ../web/src
      ../src/bin/server/frontend/index.html
      ../src/bin/server/frontend/js
    ];
  };
  sourceRoot = "source/web";
  npmDepsHash = "sha256-oxCG1os1SN9SMP4scf6Aj4BgHCkkLhY2b4pmivQKcoI=";

  dontNpmInstall = true;
  # The script writes into the frontend, whose css/ directory is not in the source.
  preBuild = ''
    chmod -R u+w ..
    mkdir -p ../src/bin/server/frontend/css
  '';
  npmBuildScript = "build";
  installPhase = ''
    runHook preInstall
    install -Dm644 ../src/bin/server/frontend/css/ui.css $out/ui.css
    runHook postInstall
  '';
}
