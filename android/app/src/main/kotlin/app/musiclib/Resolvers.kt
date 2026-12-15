package app.musiclib

import org.json.JSONArray
import org.json.JSONObject

/** A playable stream. `headers` must go on every request for it (the stream
 *  is bound to the client that asked: user agent, cookies). */
data class Stream(
    val url: String,
    val headers: Map<String, String>,
    val hls: Boolean,
    val durationSec: Double?,
    /** What the source says about the artist (a YouTube channel, say). */
    val author: String? = null,
)

class ResolveException(message: String) : Exception(message)

private fun JSONArray.objects(): List<JSONObject> = (0 until length()).mapNotNull { optJSONObject(it) }

/** Port of js/resolvers/ (verified live there with resolvers/test.mjs). Keep
 *  the two in step; when YouTube breaks, fix and test the JS first. */
object Resolvers {
    /** Providers this device can play natively. */
    val supported = setOf("youtube", "nicovideo", "soundcloud")

    fun resolve(provider: String, identifier: String, embedUrl: String?): Stream = when (provider) {
        "youtube" -> youtube(youtubeId(identifier, embedUrl))
        "nicovideo" -> niconico(niconicoId(identifier, embedUrl))
        "soundcloud" -> soundcloud(identifier)
        else -> throw ResolveException("no native resolver for $provider")
    }

    private fun youtubeId(identifier: String, embedUrl: String?): String {
        embedUrl?.substringAfterLast('/')?.substringBefore('?')?.takeIf { it.isNotEmpty() }?.let { return it }
        Regex("[?&]v=([^&]+)").find(identifier)?.let { return it.groupValues[1] }
        return identifier.substringAfterLast('/')
    }

    private fun niconicoId(identifier: String, embedUrl: String?): String =
        Regex("(?:sm|nm|so)\\d+|\\d{6,}").find(identifier)?.value
            ?: Regex("(?:sm|nm|so)\\d+|\\d{6,}").find(embedUrl ?: "")?.value
            ?: throw ResolveException("no Niconico id in $identifier")

    // ---- YouTube: Innertube /player, no PO token or cipher ----
    // Constants from yt-dlp's youtube/_base.py. They go stale; js/resolvers/
    // youtube.js is the tested copy. Tried in order: android_vr, then
    // ios_producer, which works where android_vr is asked to sign in.
    private class YtClient(val name: String, val id: Int, val ua: String, val context: JSONObject)

    private val YT_CLIENTS = listOf(
        YtClient(
            "android_vr", 28,
            "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
            JSONObject().put("clientName", "ANDROID_VR").put("clientVersion", "1.65.10")
                .put("deviceMake", "Oculus").put("deviceModel", "Quest 3")
                .put("androidSdkVersion", 32).put("osName", "Android").put("osVersion", "12L"),
        ),
        YtClient(
            "ios_producer", 92,
            "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
            JSONObject().put("clientName", "IOS_PRODUCER").put("clientVersion", "0.147.945")
                .put("deviceMake", "Apple").put("deviceModel", "iPhone16,2")
                .put("osName", "iPhone").put("osVersion", "18.3.2.22D82"),
        ),
    )

    private fun youtube(videoId: String): Stream {
        var lastError = "no client tried"
        for (c in YT_CLIENTS) {
            val client = JSONObject(c.context.toString()).put("hl", "en").put("gl", "US")
            val body = JSONObject()
                .put("videoId", videoId)
                .put("context", JSONObject().put("client", client))
                .put("contentCheckOk", true).put("racyCheckOk", true)
            val res = Http.request(
                "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
                "POST",
                mapOf(
                    "content-type" to "application/json",
                    "user-agent" to c.ua,
                    "x-youtube-client-name" to c.id.toString(),
                    "x-youtube-client-version" to c.context.getString("clientVersion"),
                ),
                body.toString(),
            )
            val data = runCatching { JSONObject(res.text) }.getOrNull()
            val play = data?.optJSONObject("playabilityStatus")
            if (data == null || res.status != 200 || play?.optString("status") != "OK") {
                lastError = "${c.name}: ${play?.optString("status") ?: res.status} ${play?.optString("reason") ?: ""}".trim()
                continue
            }
            val best = (data.optJSONObject("streamingData")?.optJSONArray("adaptiveFormats") ?: JSONArray())
                .objects()
                .filter { it.optString("mimeType").startsWith("audio/") && it.has("url") }
                .maxByOrNull { it.optLong("bitrate") }
            if (best == null) {
                lastError = "${c.name}: no direct audio URL"
                continue
            }
            return Stream(
                best.getString("url"),
                // The stream must be fetched as the client that asked for it.
                mapOf("user-agent" to c.ua),
                hls = false,
                durationSec = data.optJSONObject("videoDetails")?.optString("lengthSeconds")?.toDoubleOrNull(),
                author = data.optJSONObject("videoDetails")?.optString("author")?.takeIf { it.isNotEmpty() },
            )
        }
        throw ResolveException("YouTube: $lastError")
    }

    // ---- Niconico: guest watch API -> access-rights HLS (yt-dlp niconico.py) ----
    private val NICO = mapOf("X-Frontend-ID" to "6", "X-Frontend-Version" to "0")

    private fun niconico(videoId: String): Stream {
        val watch = Http.request(
            "https://www.nicovideo.jp/api/watch/v3_guest/$videoId?actionTrackId=AAAAAAAAAA_${System.currentTimeMillis()}",
            headers = NICO,
        )
        val d = runCatching { JSONObject(watch.text).optJSONObject("data") }.getOrNull()
            ?: throw ResolveException("Niconico: watch API ${watch.status}")
        val domand = d.optJSONObject("media")?.optJSONObject("domand")
        fun avail(key: String) = (domand?.optJSONArray(key) ?: JSONArray()).objects()
            .filter { it.optBoolean("isAvailable") && it.optString("id").isNotEmpty() }
        val videos = avail("videos")
        val audios = avail("audios")
        val key = domand?.optString("accessRightKey").orEmpty()
        val track = d.optJSONObject("client")?.optString("watchTrackId").orEmpty()
        if (videos.isEmpty() || audios.isEmpty() || key.isEmpty() || track.isEmpty()) {
            throw ResolveException("Niconico: no playable media (${d.optString("reasonCode", "unavailable")})")
        }
        // The smallest video with the best audio: least video to decode.
        val video = videos.minByOrNull { it.optLong("bitRate") }!!
        val audio = audios.maxByOrNull { it.optLong("bitRate") }!!
        val outputs = JSONArray().put(JSONArray().put(video.getString("id")).put(audio.getString("id")))
        val rights = Http.request(
            "https://nvapi.nicovideo.jp/v1/watch/$videoId/access-rights/hls?actionTrackId=${java.net.URLEncoder.encode(track, "UTF-8")}",
            "POST",
            NICO + mapOf(
                "Accept" to "application/json;charset=utf-8",
                "Content-Type" to "application/json",
                "X-Access-Right-Key" to key,
                "X-Request-With" to "https://www.nicovideo.jp",
            ),
            JSONObject().put("outputs", outputs).toString(),
        )
        val url = runCatching { JSONObject(rights.text).getJSONObject("data").getString("contentUrl") }.getOrNull()
            ?: throw ResolveException("Niconico: access-rights ${rights.status}")
        val cookie = (rights.headers["set-cookie"] ?: emptyList()).joinToString("; ") { it.substringBefore(';') }
        return Stream(
            url,
            if (cookie.isEmpty()) emptyMap() else mapOf("cookie" to cookie),
            hls = true,
            durationSec = d.optJSONObject("video")?.optDouble("duration")?.takeIf { !it.isNaN() },
        )
    }

    // ---- SoundCloud: web API with the site's own client_id (port of js/resolvers/soundcloud.js) ----
    private const val SC_UA = "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0"
    @Volatile private var scClientId: String? = null

    private fun scDiscoverClientId(): String {
        val html = Http.request("https://soundcloud.com/", headers = mapOf("user-agent" to SC_UA)).text
        val scripts = Regex("<script[^>]+src=\"(https://a-v2\\.sndcdn\\.com/assets/[^\"]+\\.js)\"").findAll(html)
            .map { it.groupValues[1] }.toList().reversed()
        for (url in scripts) {
            val m = Regex("client_id[:=]\\s*\"([A-Za-z0-9]{32})\"").find(Http.request(url, headers = mapOf("user-agent" to SC_UA)).text)
            if (m != null) return m.groupValues[1]
        }
        throw ResolveException("SoundCloud: no client_id found")
    }

    private fun soundcloud(permalink: String): Stream {
        for (attempt in 0..1) {
            val id = scClientId.takeIf { attempt == 0 } ?: scDiscoverClientId().also { scClientId = it }
            val res = Http.request(
                "https://api-v2.soundcloud.com/resolve?url=${java.net.URLEncoder.encode(permalink, "UTF-8")}&client_id=$id",
                headers = mapOf("user-agent" to SC_UA),
            )
            // A stale client_id: discover a fresh one and retry once.
            if (res.status == 401 || res.status == 403) { scClientId = null; continue }
            val track = runCatching { JSONObject(res.text) }.getOrNull()
            if (track?.optString("kind") != "track") throw ResolveException("SoundCloud: resolve ${res.status}")
            val codings = (track.optJSONObject("media")?.optJSONArray("transcodings") ?: JSONArray()).objects()
                .filter { !it.optBoolean("snipped") && !it.optString("preset").startsWith("abr_") }
            fun proto(t: JSONObject) = t.optJSONObject("format")?.optString("protocol")
            val pick = codings.firstOrNull { proto(it) == "progressive" }
                ?: codings.firstOrNull { proto(it) == "hls" && it.optJSONObject("format")?.optString("mime_type")?.contains("mpeg") == true }
                ?: codings.firstOrNull { proto(it) == "hls" }
                ?: throw ResolveException(
                    // BLOCK: unavailable here; SNIP: only a 30 s preview here. The
                    // uploader's regional restriction is respected, not worked around.
                    track.optString("policy").let { p -> if (p == "BLOCK" || p == "SNIP") "SoundCloud: region-locked (policy $p)" else "SoundCloud: no full stream" },
                )
            val base = pick.getString("url")
            val auth = track.optString("track_authorization").takeIf { it.isNotEmpty() }?.let { "&track_authorization=$it" } ?: ""
            val stream = Http.request("$base${if ('?' in base) "&" else "?"}client_id=$id$auth", headers = mapOf("user-agent" to SC_UA))
            val url = runCatching { JSONObject(stream.text).getString("url") }.getOrNull()
                ?: throw ResolveException("SoundCloud: stream ${stream.status}")
            return Stream(
                url, mapOf("user-agent" to SC_UA), hls = proto(pick) == "hls",
                durationSec = track.optDouble("duration").takeIf { !it.isNaN() }?.div(1000),
                author = track.optJSONObject("user")?.optString("username")?.takeIf { it.isNotEmpty() },
            )
        }
        throw ResolveException("SoundCloud: client_id rejected")
    }
}
