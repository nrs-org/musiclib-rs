// Niconico audio: the guest watch API lists the available HLS renditions;
// the access-rights call turns one (video, audio) pair into a playlist URL.
// Flow from yt-dlp's extractor/niconico.py. The HLS segments want the
// cookies the access-rights response sets, so they are returned as headers.
import { cookieHeader, json } from "./http.js";

const FRONTEND = { "X-Frontend-ID": "6", "X-Frontend-Version": "0" };

export function videoIdOf(source) {
  const m = /(?:sm|nm|so)\d+|\d{6,}/.exec(source.identifier || source.embed_url || "");
  return m ? m[0] : null;
}

export async function resolveNiconico(fetchFn, videoId) {
  const watch = await json(
    fetchFn,
    `https://www.nicovideo.jp/api/watch/v3_guest/${videoId}?actionTrackId=AAAAAAAAAA_${Date.now()}`,
    { headers: FRONTEND },
  );
  const d = watch.data?.data;
  if (!d) throw new Error(`Niconico: watch API ${watch.status} ${watch.data?.meta?.errorCode || ""}`.trim());
  const domand = d.media?.domand;
  const videos = (domand?.videos || []).filter((v) => v.isAvailable && v.id);
  const audios = (domand?.audios || []).filter((a) => a.isAvailable && a.id);
  const key = domand?.accessRightKey;
  const track = d.client?.watchTrackId;
  if (!videos.length || !audios.length || !key || !track) {
    throw new Error(`Niconico: no playable media (${d.reasonCode || "unavailable"})`);
  }
  // Audio plays alone from no stream here: take the smallest video with the
  // best audio, so the player decodes as little video as possible.
  const video = [...videos].sort((a, b) => a.bitRate - b.bitRate)[0];
  const audio = [...audios].sort((a, b) => b.bitRate - a.bitRate)[0];
  const rights = await json(
    fetchFn,
    `https://nvapi.nicovideo.jp/v1/watch/${videoId}/access-rights/hls?actionTrackId=${encodeURIComponent(track)}`,
    {
      method: "POST",
      headers: {
        Accept: "application/json;charset=utf-8",
        "Content-Type": "application/json",
        "X-Access-Right-Key": key,
        "X-Request-With": "https://www.nicovideo.jp",
        ...FRONTEND,
      },
      body: JSON.stringify({ outputs: [[video.id, audio.id]] }),
    },
  );
  const url = rights.data?.data?.contentUrl;
  if (!url) throw new Error(`Niconico: access-rights ${rights.status} ${rights.data?.meta?.errorCode || ""}`.trim());
  const cookie = cookieHeader(rights.headers);
  return {
    url,
    headers: cookie ? { cookie } : {},
    mime: "application/x-mpegURL",
    duration: d.video?.duration || null,
  };
}
