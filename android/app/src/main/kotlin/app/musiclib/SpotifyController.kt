package app.musiclib

import android.content.Context
import android.util.Log
import com.spotify.android.appremote.api.ConnectionParams
import com.spotify.android.appremote.api.Connector
import com.spotify.android.appremote.api.SpotifyAppRemote
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/** What Spotify reports about playback on its device. */
data class SpotifyState(
    val trackId: String?,
    /** Set when Spotify played a regional equivalent of the track we asked for. */
    val linkedFromId: String?,
    val playing: Boolean,
    val positionMs: Long,
    val durationMs: Long,
    val deviceId: String?,
)

class SpotifyException(message: String) : Exception(message)

/**
 * Drives the Spotify app on this phone through the Web API, as a Spotify
 * Connect device. Spotify's audio never passes through this app (it plays in
 * the Spotify app, which Android keeps alive as a media app), so this only
 * starts, pauses and watches it. Access tokens come from the server, which
 * holds the login (`GET /api/spotify/token`). Blocking: call from a worker
 * thread. The App Remote SDK can replace the device lookup and the wake-up
 * later; the commands stay the same.
 */
class SpotifyController(private val server: String, private val context: Context) {
    private var remote: SpotifyAppRemote? = null
    private var token: String? = null
    private var tokenExpiresAt = 0L
    @Volatile var deviceId: String? = null
        private set

    private fun accessToken(): String {
        val cached = token
        if (cached != null && tokenExpiresAt - System.currentTimeMillis() > 60_000) return cached
        val res = Http.request("$server/api/spotify/token", headers = mapOf("X-Musiclib-Spotify" to "1"))
        if (res.status == 409) throw SpotifyException("Spotify is not connected on the server")
        val json = runCatching { JSONObject(res.text) }.getOrNull()
        val t = json?.optString("access_token").orEmpty()
        if (res.status != 200 || t.isEmpty()) throw SpotifyException("Spotify token: HTTP ${res.status}")
        token = t
        tokenExpiresAt = json!!.optLong("expires_at", System.currentTimeMillis() + 300_000)
        return t
    }

    private fun api(method: String, path: String, body: String? = null): HttpResult {
        val headers = mutableMapOf("Authorization" to "Bearer ${accessToken()}")
        if (body != null) headers["Content-Type"] = "application/json"
        val res = Http.request("https://api.spotify.com/v1$path", method, headers, body ?: if (method == "PUT") "" else null)
        // A stale token: fetch a fresh one once.
        if (res.status == 401) {
            token = null
            headers["Authorization"] = "Bearer ${accessToken()}"
            return Http.request("https://api.spotify.com/v1$path", method, headers, body ?: if (method == "PUT") "" else null)
        }
        return res
    }

    /**
     * Wakes the Spotify app: App Remote's `connect` starts it in the background
     * and attaches to it, so it shows up as a Connect device without being
     * opened by hand. The first connect asks you to allow this app inside
     * Spotify (an auth screen, which needs the screen on). Blocking.
     */
    fun wake(): Boolean {
        if (remote?.isConnected == true) return true
        val clientId = runCatching {
            JSONObject(Http.request("$server/api/spotify/status").text).optString("client_id")
        }.getOrDefault("")
        if (clientId.isEmpty()) return false
        val done = CountDownLatch(1)
        var ok = false
        val params = ConnectionParams.Builder(clientId)
            .setRedirectUri(REDIRECT)
            .showAuthView(true)
            .build()
        // The SDK needs a thread with a message loop: connect from the main one;
        // this worker only waits for the result.
        android.os.Handler(android.os.Looper.getMainLooper()).post {
            try {
                SpotifyAppRemote.connect(context, params, object : Connector.ConnectionListener {
                    override fun onConnected(r: SpotifyAppRemote) { remote = r; ok = true; done.countDown() }
                    override fun onFailure(t: Throwable) { Log.w("musiclib", "spotify app remote: ${t.message}"); done.countDown() }
                })
            } catch (e: Exception) {
                Log.w("musiclib", "spotify app remote: ${e.message}")
                done.countDown()
            }
        }
        done.await(20, TimeUnit.SECONDS)
        return ok
    }

    fun disconnect() {
        val r = remote ?: return
        remote = null
        android.os.Handler(android.os.Looper.getMainLooper()).post { SpotifyAppRemote.disconnect(r) }
    }

    /** The phone's Spotify app: the active smartphone device, else any smartphone. */
    fun findPhone(): String? {
        val res = api("GET", "/me/player/devices")
        val list = runCatching { JSONObject(res.text).getJSONArray("devices") }.getOrNull() ?: return null
        val phones = (0 until list.length()).map { list.getJSONObject(it) }
            .filter { it.optString("type") == "Smartphone" && !it.optBoolean("is_restricted") }
        val pick = phones.firstOrNull { it.optBoolean("is_active") } ?: phones.firstOrNull()
        deviceId = pick?.optString("id")
        return deviceId
    }

    /** Token and device looked up ahead of time (no app wake-up), so the start itself skips them. */
    fun warm() {
        accessToken()
        if (deviceId == null && remote?.isConnected != true) findPhone()
    }

    /** Starts one track on the phone. Throws if the Spotify app isn't reachable. */
    fun play(trackId: String, positionMs: Long) {
        // Connected App Remote: a local call, no round trip to Spotify's servers.
        val r = remote?.takeIf { it.isConnected }
        if (r != null) {
            val ok = try {
                r.playerApi.play("spotify:track:$trackId").await(5, TimeUnit.SECONDS).isSuccessful.also {
                    if (it && positionMs > 1500) r.playerApi.seekTo(positionMs).await(3, TimeUnit.SECONDS)
                }
            } catch (e: Exception) { false }
            if (ok) return
        }
        val device = deviceId ?: findPhone() ?: wakeAndFind() ?: throw SpotifyException("Spotify app not found")
        val body = JSONObject()
            .put("uris", org.json.JSONArray().put("spotify:track:$trackId"))
            .put("position_ms", positionMs)
            .toString()
        var res = api("PUT", "/me/player/play?device_id=$device", body)
        if (res.status == 404) {
            // The device went stale: look again once.
            deviceId = null
            val again = findPhone() ?: wakeAndFind() ?: throw SpotifyException("Spotify app not found")
            res = api("PUT", "/me/player/play?device_id=$again", body)
        }
        if (res.status !in 200..204) throw SpotifyException("Spotify play: HTTP ${res.status} ${res.text.take(120)}")
    }

    /** Waits until Spotify really plays [trackId] (or its regional equivalent).
     *  A play request can be accepted and still not start: an unavailable track. */
    fun confirmPlaying(trackId: String): Boolean {
        // The Spotify app next door answers in milliseconds: ask it first. A
        // regional equivalent has another uri, so after a short wait the Web
        // API (which names the id it replaced) decides.
        val r = remote?.takeIf { it.isConnected }
        if (r != null) {
            val until = System.currentTimeMillis() + 1500
            while (System.currentTimeMillis() < until) {
                val ps = try { r.playerApi.playerState.await(1, TimeUnit.SECONDS).data } catch (e: Exception) { null }
                if (ps != null && !ps.isPaused && ps.track?.uri == "spotify:track:$trackId") return true
                Thread.sleep(100)
            }
        }
        // With App Remote the answer above is already reliable: the Web API
        // only has to catch a regional equivalent, so a couple of looks do.
        repeat(if (r != null) 2 else 6) {
            val st = state()
            if (st != null && st.playing && (st.trackId == trackId || st.linkedFromId == trackId)) return true
            Thread.sleep(400)
        }
        // A definite "no" (App Remote was watching): don't try this id again soon.
        if (r != null) unavailable[trackId] = System.currentTimeMillis()
        return false
    }

    private fun wakeAndFind(): String? {
        if (!wake()) return null
        // The device list lags the connection by a moment.
        repeat(6) {
            findPhone()?.let { return it }
            Thread.sleep(500)
        }
        return null
    }

    // Pause, resume and seek go to the Spotify app next door through App
    // Remote when it is connected (a local call: tens of ms), and only
    // otherwise through the Web API (a new connection to Spotify's servers,
    // which on a slow link is most of a second). Both paths are checked: when
    // neither works (the Spotify app went to sleep, the device id is stale) the
    // app is woken and the command is sent once more. [wake] is false for a
    // pause: a Spotify that isn't running has nothing to pause.
    private fun control(what: String, wake: Boolean, app: (SpotifyAppRemote) -> Boolean, web: () -> HttpResult) {
        fun attempt(): Boolean {
            val r = remote?.takeIf { it.isConnected }
            if (r != null && try { app(r) } catch (e: Exception) { false }) return true
            val res = web()
            if (res.status in 200..204) return true
            Log.w("musiclib", "spotify $what: HTTP ${res.status} ${res.text.take(120)}")
            return false
        }
        if (attempt()) return
        // The device may be gone; look it up again (and wake the app) before the retry.
        deviceId = null
        if (wake) {
            if (remote?.isConnected != true && wakeAndFind() == null) throw SpotifyException("Spotify app not found")
        } else if (findPhone() == null) return
        if (!attempt()) throw SpotifyException("Spotify $what failed")
    }

    fun pause() = control("pause", false, { it.playerApi.pause().await(3, TimeUnit.SECONDS).isSuccessful }) {
        api("PUT", "/me/player/pause${deviceQuery()}")
    }
    fun resume() = control("resume", true, { it.playerApi.resume().await(3, TimeUnit.SECONDS).isSuccessful }) {
        api("PUT", "/me/player/play${deviceQuery()}", "{}")
    }
    fun seek(positionMs: Long) = control("seek", false, { it.playerApi.seekTo(positionMs).await(3, TimeUnit.SECONDS).isSuccessful }) {
        api("PUT", "/me/player/seek?position_ms=$positionMs${deviceQuery("&")}")
    }
    fun setVolume(percent: Int) { api("PUT", "/me/player/volume?volume_percent=${percent.coerceIn(0, 100)}${deviceQuery("&")}") }

    private fun deviceQuery(prefix: String = "?") = deviceId?.let { "${prefix}device_id=$it" } ?: ""

    /** Null when nothing is playing anywhere. */
    fun state(): SpotifyState? {
        // from_token: a regional equivalent then names the id it replaced (linked_from).
        val res = api("GET", "/me/player?market=from_token")
        if (res.status == 204 || res.status != 200) return null
        val j = runCatching { JSONObject(res.text) }.getOrNull() ?: return null
        val item = j.optJSONObject("item")
        return SpotifyState(
            trackId = item?.optString("id")?.takeIf { it.isNotEmpty() },
            linkedFromId = item?.optJSONObject("linked_from")?.optString("id")?.takeIf { it.isNotEmpty() },
            playing = j.optBoolean("is_playing"),
            positionMs = j.optLong("progress_ms"),
            durationMs = item?.optLong("duration_ms") ?: 0L,
            deviceId = j.optJSONObject("device")?.optString("id"),
        )
    }

    companion object {
        /** Track ids Spotify would not start, with when: skipped for [UNAVAILABLE_FOR_MS]. */
        private val unavailable = java.util.concurrent.ConcurrentHashMap<String, Long>()
        private const val UNAVAILABLE_FOR_MS = 3_600_000L
        fun knownUnavailable(trackId: String): Boolean {
            val at = unavailable[trackId] ?: return false
            if (System.currentTimeMillis() - at < UNAVAILABLE_FOR_MS) return true
            unavailable.remove(trackId)
            return false
        }

        const val REDIRECT = "musiclib://spotify-callback"
        private val TRACK = Regex("open\\.spotify\\.com/(?:intl-[a-z]+/)?track/([A-Za-z0-9]{22})")
        fun trackId(identifier: String): String? = TRACK.find(identifier)?.groupValues?.get(1)
    }
}
