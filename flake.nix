{
  inputs = {
    # Same revision as ../nrs-next's flake, so the NRS dev stack and this
    # checkout use one Rust toolchain. Update both pins together.
    nixpkgs.url = "github:NixOS/nixpkgs/d407951447dcd00442e97087bf374aad70c04cea";
    systems.url = "github:nix-systems/default";
    git-hooks.url = "github:cachix/git-hooks.nix";
    # Its rustfmt hook puts cargo on the shell's PATH; keep that cargo on the
    # same nixpkgs as rustc.
    git-hooks.inputs.nixpkgs.follows = "nixpkgs";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      systems,
      git-hooks,
      crane,
      ...
    }:
    let
      forEachSystem = nixpkgs.lib.genAttrs (import systems);
    in
    {
      packages = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        rec {
          ui-css = pkgs.callPackage ./nix/ui-css.nix { };
          musiclib = pkgs.callPackage ./nix/musiclib.nix {
            craneLib = crane.mkLib pkgs;
            inherit ui-css;
          };
          ytdlp-server = pkgs.callPackage ./nix/ytdlp-server.nix { inherit musiclib; };
          ytmusicapi-server = pkgs.callPackage ./nix/ytmusicapi-server.nix { };
          musiclib-edge = pkgs.callPackage ./nix/musiclib-edge.nix {
            craneLib = crane.mkLib pkgs;
            inherit ui-css;
          };
          musiclib-edge-discord = pkgs.callPackage ./nix/edge-discord.nix { inherit musiclib-edge; };
          default = musiclib;
        }
        # The edge for an ARM box (`./deploy-edge`), cross-compiled on the PC.
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          musiclib-edge-aarch64 =
            let
              cross = pkgs.pkgsCross.aarch64-multiplatform;
            in
            cross.callPackage ./nix/musiclib-edge.nix {
              craneLib = crane.mkLib cross;
              ui-css = pkgs.callPackage ./nix/ui-css.nix { };
            };
        }
      );

      # The edge server on a NixOS VPS (docs/plan-edge-server.md).
      nixosModules.edge = import ./nix/edge-module.nix self.packages;

      checks = forEachSystem (system: {
        pre-commit-check = git-hooks.lib.${system}.run {
          src = ./.;
          hooks = {
            nixfmt.enable = true;
            statix.enable = true;
            end-of-file-fixer.enable = true;
            trim-trailing-whitespace.enable = true;
            rustfmt.enable = true;
          };
        };
      });

      devShells = forEachSystem (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
          };
          inherit (self.checks.${system}.pre-commit-check) shellHook enabledPackages;
          # The development environment without the git-hooks shell hook. The
          # NRS dev stack builds with it, so restarts do not reinstall hooks.
          build = pkgs.mkShell (
            {
              nativeBuildInputs = with pkgs; [
                pkg-config
                openssl
                # autotools: only needed to build `--features ffi` (the generic FFI
                # module), whose `libffi` crate vendors libffi and builds it from
                # source via autoreconf. Harmless for default builds.
                autoconf
                automake
                libtool
                # `--features ffi-system` (used by the NRS dev stack) links this
                # prebuilt libffi instead.
                libffi
              ];
              packages =
                enabledPackages
                ++ (with pkgs; [
                  sqlite
                  rustc
                  cargo
                  clippy
                  nixfmt
                  uv
                ])
                ++ pkgs.lib.optional pkgs.stdenv.isLinux pkgs.mold;
            }
            # Link with mold; GNU ld spent most of an incremental rebuild
            # linking debug info. ../nrs-next's dev shell sets the same flags.
            // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
              "CARGO_TARGET_${pkgs.stdenv.hostPlatform.rust.cargoEnvVarTarget}_RUSTFLAGS" =
                "-C link-arg=-fuse-ld=mold";
            }
          );
        in
        {
          inherit build;
          default = build.overrideAttrs { inherit shellHook; };
        }
        # `nix develop .#android`: toolchain for ./android (docs/native-app.md).
        # Separate from `build`, so the NRS stack and the Rust cache never
        # evaluate or download the (multi-GB, unfree) Android SDK.
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          android =
            let
              apkgs = import nixpkgs {
                inherit system;
                config = {
                  allowUnfree = true;
                  android_sdk.accept_license = true;
                };
              };
              sdk = apkgs.androidenv.composeAndroidPackages {
                platformVersions = [ "35" ];
                buildToolsVersions = [ "35.0.0" ];
                includeEmulator = false;
                includeSystemImages = false;
              };
            in
            apkgs.mkShell {
              packages = [
                apkgs.jdk17
                apkgs.gradle
                sdk.platform-tools
              ];
              ANDROID_HOME = "${sdk.androidsdk}/libexec/android-sdk";
              ANDROID_SDK_ROOT = "${sdk.androidsdk}/libexec/android-sdk";
              JAVA_HOME = "${apkgs.jdk17}";
            };
        }
      );
    };
}
