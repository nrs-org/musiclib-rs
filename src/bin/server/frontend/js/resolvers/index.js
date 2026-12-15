import { resolveNiconico, videoIdOf as niconicoId } from "./niconico.js";
import { resolveSoundcloud } from "./soundcloud.js";
import { resolveYoutube, videoIdOf as youtubeId } from "./youtube.js";

/// A direct stream for `source` ({provider, identifier, embed_url}):
/// {url, headers, mime}. Throws when the provider has no native resolver
/// (Spotify is the shell's App Remote, not a URL) or the resolve fails.
export async function resolveSource(fetchFn, source) {
  if (source.provider === "youtube") return resolveYoutube(fetchFn, youtubeId(source));
  if (source.provider === "nicovideo") return resolveNiconico(fetchFn, niconicoId(source));
  if (source.provider === "soundcloud") return resolveSoundcloud(fetchFn, source.identifier);
  throw new Error(`no native resolver for ${source.provider}`);
}
