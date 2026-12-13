// @ts-check

export const PLATFORM_COLOR = {
  youtube: "#b5342f",
  spotify: "#3c8c5b",
  soundcloud: "#b5651d",
  nicovideo: "#5b5b52",
};

export const PROVIDER_LABEL = {
  youtube: "YouTube",
  spotify: "Spotify",
  soundcloud: "SoundCloud",
  nicovideo: "Niconico",
};

export function providerLabel(provider) {
  return PROVIDER_LABEL[provider] || provider;
}

export const TYPE_ORDER = ["track", "release", "release_group", "artist"];

export const TYPE_LABEL = {
  track: "Tracks",
  release: "Releases",
  release_group: "Release groups",
  artist: "Artists",
};
