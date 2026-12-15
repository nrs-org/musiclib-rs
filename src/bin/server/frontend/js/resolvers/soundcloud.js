// SoundCloud audio through its public web API: the site's own client_id
// (found in its script bundles, rotates now and then), /resolve for the track,
// then a transcoding URL that yields the stream. Progressive MP3 is
// preferred (plain HTTP, seekable); HLS is the fallback.
import { json } from "./http.js";

const UA = "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0";
let cachedId = null;

async function discoverClientId(fetchFn) {
  const home = await fetchFn("https://soundcloud.com/", { headers: { "user-agent": UA } });
  const html = await home.text();
  const scripts = [...html.matchAll(/<script[^>]+src="(https:\/\/a-v2\.sndcdn\.com\/assets\/[^"]+\.js)"/g)].map((m) => m[1]);
  // The id lives in one of the last bundles.
  for (const url of scripts.reverse()) {
    const res = await fetchFn(url, { headers: { "user-agent": UA } });
    const m = /client_id[:=]\s*"([A-Za-z0-9]{32})"/.exec(await res.text());
    if (m) return m[1];
  }
  throw new Error("SoundCloud: no client_id found");
}

async function clientId(fetchFn, refresh = false) {
  if (!cachedId || refresh) cachedId = await discoverClientId(fetchFn);
  return cachedId;
}

export async function resolveSoundcloud(fetchFn, permalink) {
  for (let attempt = 0; attempt < 2; attempt++) {
    const id = await clientId(fetchFn, attempt > 0);
    const track = await json(
      fetchFn,
      `https://api-v2.soundcloud.com/resolve?url=${encodeURIComponent(permalink)}&client_id=${id}`,
      { headers: { "user-agent": UA } },
    );
    // A stale client_id: discover a fresh one and retry once.
    if (track.status === 401 || track.status === 403) continue;
    const data = track.data;
    if (!data || data.kind !== "track") throw new Error(`SoundCloud: resolve ${track.status} (${data?.kind || "no track"})`);
    const codings = (data.media?.transcodings || []).filter((t) => !t.snipped && !t.preset?.startsWith("abr_"));
    const pick =
      codings.find((t) => t.format?.protocol === "progressive") ||
      codings.find((t) => t.format?.protocol === "hls" && t.format?.mime_type?.includes("mpeg")) ||
      codings.find((t) => t.format?.protocol === "hls");
    if (!pick) {
      // BLOCK: unavailable here; SNIP: only a 30 s preview here. Both are the
      // uploader's regional restriction, which is respected, not worked around.
      const why = data.policy === "BLOCK" || data.policy === "SNIP" ? `region-locked (policy ${data.policy})` : "no full stream";
      throw new Error(`SoundCloud: ${why}`);
    }
    const sep = pick.url.includes("?") ? "&" : "?";
    const auth = data.track_authorization ? `&track_authorization=${data.track_authorization}` : "";
    const stream = await json(fetchFn, `${pick.url}${sep}client_id=${id}${auth}`, { headers: { "user-agent": UA } });
    if (!stream.data?.url) throw new Error(`SoundCloud: stream ${stream.status}`);
    return {
      url: stream.data.url,
      headers: { "user-agent": UA },
      mime: pick.format.protocol === "hls" ? "application/x-mpegURL" : pick.format.mime_type,
      duration: data.duration ? data.duration / 1000 : null,
    };
  }
  throw new Error("SoundCloud: client_id rejected");
}
