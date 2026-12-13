# Discord Rich Presence on the edge

The optional x86_64 Linux build uses an authenticated Discord Social SDK
client on the VPS. The desktop player keeps using local Discord IPC.
The edge starts the SDK helper only during eligible playback.

## Build on the PC

Download the C++ Social SDK from your app in the
[Discord Developer Portal](https://discord.com/developers/applications).
Leave `DiscordSocialSdk-1.11.25595.zip` in `~/Downloads` and run
`nix build --impure .#musiclib-edge-discord` in musiclib-rs. For a different
archive location set `DISCORD_SDK_ZIP` to its absolute path.

Nix imports the ZIP into the local store. Keep the SDK and resulting build
private. Only the release library, license notices, helper, player and their
runtime dependencies go to the VPS. Deploy `./result` the same way as the
regular edge package. The executable is still `bin/musiclib-edge`.
The normal `nix build .#musiclib-edge` works without the SDK.

## Connect

1. Open **Settings → Discord Rich Presence** on the HTTPS edge site. Copy
   the redirect URL shown there. Keep the player behind your private proxy.
   Anyone with access to this player can control what the account shares.
2. In your Discord application's **OAuth2** settings, register that URL
   exactly, enable **Public Client** and save. This is an app-wide setting.
   Use a separate app if you need to keep an existing client confidential.
3. In the player enter the application ID, click **Connect Discord** and
   authorize it in your browser. The edge uses
   [PKCE and public client refresh](https://docs.discord.com/developers/topics/oauth2)
   with the [default presence scopes](https://docs.discord.com/developers/discord-social-sdk/core-concepts/oauth2-scopes).
   Keep the app secret and credentials out of the form.
4. Start a public track. Click **Refresh status** to check the SDK response.
   Profile visibility also depends on your Discord activity settings.

The edge shares title, artist, playback times, provider, artwork, album
and source link when available. It checks playback every four seconds.
Pausing or losing the active device clears the activity. YouTube playback
requires known public visibility. The helper runs in a separate process
and receives the access token over a private pipe. A connection failure
leaves playback running and triggers a retry after 30 seconds.

The service stores OAuth credentials in `discord.json` with mode 0600 in
its data directory, separate from library sync. **Disconnect** stops the
helper and deletes this file. To revoke the grant at Discord too, remove
the app under **User Settings → Authorized Apps**.
