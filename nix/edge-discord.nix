# Private x86_64 Linux build. Keep Discord's SDK out of the source tree.
{
  stdenv,
  autoPatchelfHook,
  unzip,
  makeWrapper,
  nlohmann_json,
  alsa-lib,
  libpulseaudio,
  libx11,
  musiclib-edge,
}:
let
  version = "1.11.25595";
  zip = builtins.getEnv "DISCORD_SDK_ZIP";
  archive =
    if zip != "" then zip else builtins.getEnv "HOME" + "/Downloads/DiscordSocialSdk-${version}.zip";
  helper = stdenv.mkDerivation {
    pname = "musiclib-discord-helper";
    inherit version;
    preferLocalBuild = true;
    allowSubstitutes = false;
    dontUnpack = true;
    sdk =
      if builtins.pathExists archive then
        builtins.path {
          path = archive;
          name = "discord-sdk.zip";
        }
      else
        "";
    nativeBuildInputs = [
      autoPatchelfHook
      unzip
    ];
    buildInputs = [
      nlohmann_json
      alsa-lib
      libpulseaudio
      libx11
      stdenv.cc.cc.lib
    ];
    buildPhase = ''
      if [ -z "$sdk" ]; then
        echo 'Download the Discord Social SDK C++ ZIP and run DISCORD_SDK_ZIP=/absolute/path/to/sdk.zip nix build --impure .#musiclib-edge-discord' >&2
        exit 1
      fi
      unzip -q "$sdk" discord_social_sdk/{include/{cdiscord.h,discordpp.h},lib/release/libdiscord_partner_sdk.so,License-Notices.txt}
      $CXX -std=c++17 -O2 -pthread -Idiscord_social_sdk/include \
        ${./discord-helper.cpp} -Ldiscord_social_sdk/lib/release -ldiscord_partner_sdk -lasound -lpulse -lX11 -latomic -o discord-helper
    '';
    installPhase = ''
      install -Dm755 discord-helper $out/bin/musiclib-discord
      install -Dm755 discord_social_sdk/lib/release/libdiscord_partner_sdk.so -t $out/lib
      install -Dm644 discord_social_sdk/License-Notices.txt -t $out/share/doc/musiclib-discord
    '';
    doInstallCheck = true;
    installCheckPhase = ''
      unset DISPLAY WAYLAND_DISPLAY
      $out/bin/musiclib-discord --check
    '';
    meta.platforms = [ "x86_64-linux" ];
  };
in
stdenv.mkDerivation {
  pname = "musiclib-edge-discord";
  inherit version;
  dontUnpack = true;
  nativeBuildInputs = [ makeWrapper ];
  installPhase = ''
    makeWrapper ${musiclib-edge}/bin/musiclib-edge $out/bin/musiclib-edge \
      --set MUSICLIB_DISCORD_HELPER ${helper}/bin/musiclib-discord
  '';
  passthru = { inherit helper; };
  meta = {
    mainProgram = "musiclib-edge";
    platforms = [ "x86_64-linux" ];
  };
}
