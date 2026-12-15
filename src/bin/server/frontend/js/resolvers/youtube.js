// YouTube audio through Innertube's /player endpoint, no cipher and no PO
// token: the Android VR client returns plain stream URLs. Client constants
// are copied from yt-dlp's youtube/_base.py (INNERTUBE_CLIENTS), which marks
// every client as wanting a PO token for HTTPS streams, but only some are
// enforced, and not always. They go stale: when playback 403s, refresh them
// from yt-dlp and re-run resolvers/test.mjs.
import { json } from "./http.js";

const CLIENTS = [
  {
    name: "android_vr",
    id: 28,
    ua: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    context: {
      clientName: "ANDROID_VR",
      clientVersion: "1.65.10",
      deviceMake: "Oculus",
      deviceModel: "Quest 3",
      androidSdkVersion: 32,
      osName: "Android",
      osVersion: "12L",
    },
  },
  // Works where android_vr is asked to sign in (checked 2026-12-15); only
  // H.264 and AAC formats, which is fine for audio.
  {
    name: "ios_producer",
    id: 92,
    ua: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
    context: {
      clientName: "IOS_PRODUCER",
      clientVersion: "0.147.945",
      deviceMake: "Apple",
      deviceModel: "iPhone16,2",
      osName: "iPhone",
      osVersion: "18.3.2.22D82",
    },
  },
];

const PLAYER = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";

export function videoIdOf(source) {
  const fromUrl = (u) => {
    try {
      const url = new URL(u);
      return url.searchParams.get("v") || url.pathname.split("/").filter(Boolean).pop();
    } catch {
      return null;
    }
  };
  return (source.embed_url && source.embed_url.split("/").pop().split("?")[0]) || fromUrl(source.identifier);
}

/// {url, headers, mime, bitrate} for the best audio stream, or throws.
export async function resolveYoutube(fetchFn, videoId) {
  let lastError = "no client tried";
  for (const c of CLIENTS) {
    const { status, data } = await json(fetchFn, PLAYER, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "user-agent": c.ua,
        "x-youtube-client-name": String(c.id),
        "x-youtube-client-version": c.context.clientVersion,
      },
      body: JSON.stringify({
        videoId,
        context: { client: { hl: "en", gl: "US", ...c.context } },
        contentCheckOk: true,
        racyCheckOk: true,
      }),
    });
    const play = data?.playabilityStatus;
    if (status !== 200 || play?.status !== "OK") {
      lastError = `${c.name}: ${play?.status || status} ${play?.reason || ""}`.trim();
      continue;
    }
    const audio = (data.streamingData?.adaptiveFormats || [])
      .filter((f) => f.mimeType?.startsWith("audio/") && f.url)
      .sort((a, b) => b.bitrate - a.bitrate);
    if (!audio.length) {
      lastError = `${c.name}: no direct audio URL`;
      continue;
    }
    const best = audio[0];
    return {
      url: best.url,
      // The stream must be fetched as the client that asked for it.
      headers: { "user-agent": c.ua },
      mime: best.mimeType.split(";")[0],
      bitrate: best.bitrate,
      duration: Number(data.videoDetails?.lengthSeconds) || null,
    };
  }
  throw new Error(`YouTube: ${lastError}`);
}
