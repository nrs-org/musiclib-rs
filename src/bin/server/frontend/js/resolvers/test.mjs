// Live check: node resolvers/test.mjs [youtubeId] [niconicoId]. Resolves a
// real video and requests the first bytes of what comes back.
import { resolveSource } from "./index.js";

const nodeFetch = async (url, { method = "GET", headers = {}, body } = {}) => {
  const res = await fetch(url, { method, headers, body });
  const out = {};
  res.headers.forEach((v, k) => (out[k] = v));
  out["set-cookie"] = res.headers.getSetCookie();
  return { status: res.status, headers: out, text: () => res.text() };
};

const cases = [
  { provider: "youtube", identifier: `https://www.youtube.com/watch?v=${process.argv[2] || "dQw4w9WgXcQ"}` },
  { provider: "soundcloud", identifier: process.argv[4] || "https://soundcloud.com/aituki-nakuru/02girl" },
  { provider: "nicovideo", identifier: process.argv[3] || "sm9" },
];
let failed = 0;
for (const source of cases) {
  try {
    const r = await resolveSource(nodeFetch, source);
    const res = await fetch(r.url, { headers: { ...r.headers, range: "bytes=0-1023" } });
    const ok = res.status === 200 || res.status === 206;
    console.log(ok ? "ok  " : "FAIL", source.provider, r.mime, "->", res.status, (await res.arrayBuffer()).byteLength, "bytes");
    if (!ok) failed++;
  } catch (e) {
    console.log("FAIL", source.provider, e.message);
    failed++;
  }
}
process.exit(failed ? 1 : 0);
