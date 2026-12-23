package app.musiclib

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import com.spotify.android.appremote.api.ConnectionParams
import com.spotify.android.appremote.api.Connector
import com.spotify.android.appremote.api.SpotifyAppRemote
import com.spotify.android.appremote.api.error.AuthenticationFailedException
import com.spotify.android.appremote.api.error.CouldNotFindSpotifyApp
import com.spotify.android.appremote.api.error.NotLoggedInException
import com.spotify.android.appremote.api.error.UserNotAuthorizedException
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.RejectedExecutionException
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
 * Drives the Spotify app on this phone. Spotify's audio never passes through
 * this app (it plays in the Spotify app), so this only starts, pauses and
 * watches it, in two ways:
 *
 * - App Remote, a binding to the Spotify app next door. Local calls, and while
 *   it is held ([hold]) Android has a reason to keep the Spotify app alive, we
 *   hear at once when it dies ([onLost]) and when its playback changes
 *   ([onStateChanged]).
 * - The Web API, as a Spotify Connect device: the fallback. Access tokens come
 *   from the server, which holds the login (`GET /api/spotify/token`).
 *
 * Blocking calls run on [io], one at a time; [hold], [release] and the two
 * callbacks are main thread.
 */
class SpotifyController(
    private val server: String,
    private val context: Context,
    private val io: ExecutorService,
    /** A live connection died: the Spotify app was killed, or closed. */
    private val onLost: () -> Unit,
    /** Spotify's playback changed (track, pause, seek): time to look at it. */
    private val onStateChanged: () -> Unit,
) {
    private val main = Handler(Looper.getMainLooper())
    private var token: String? = null
    private var tokenExpiresAt = 0L
    @Volatile private var clientId: String? = null
    @Volatile var deviceId: String? = null
        private set

    // ---- the App Remote connection ----

    /** One `connect` call. The newest is the connection; answers to older ones are dropped. */
    private class Attempt(val showAuth: Boolean) {
        val done = CountDownLatch(1)
        val startedAt = SystemClock.elapsedRealtime()
        @Volatile var remote: SpotifyAppRemote? = null
        @Volatile var connectedAt = 0L
        /** Spotify still has to be told to play here and not on another Connect device. */
        @Volatile var switchHere = true
    }

    @Volatile private var attempt: Attempt? = null
    @Volatile private var lastFailureAt = 0L
    @Volatile private var authAsked = false
    @Volatile private var held = false
    private var releasing = false // main thread
    private var retries = 0       // main thread

    private fun remote(): SpotifyAppRemote? = attempt?.remote?.takeIf { it.isConnected }
    val connected: Boolean get() = remote() != null

    /**
     * Keeps the connection up from now on, reconnecting when it drops: the
     * Spotify app is playing for us, paused by us, or next in the queue.
     * Without it Android kills a Spotify that has been paused for a while.
     */
    fun hold() {
        releasing = false
        main.removeCallbacks(letGo)
        // Already held, and connected or still trying (not given up on).
        if (held && (connected || retries <= RECONNECT_MS.size)) return
        held = true
        retries = 0
        reconnect.run()
    }

    /** Spotify isn't needed any more. Not at once: the next track may want it again. */
    fun release() {
        if (!held || releasing) return
        releasing = true
        main.postDelayed(letGo, RELEASE_AFTER_MS)
    }

    private val letGo = Runnable { disconnect() }

    private val reconnect = Runnable {
        try {
            // Never with the auth screen: this may run with the phone in a pocket.
            io.execute { if (held) runCatching { begin(showAuth = false) } }
        } catch (_: RejectedExecutionException) {
        }
    }

    /** Main thread. Gives up after the last delay; the next play connects by itself. */
    private fun reconnectLater() {
        if (!held) return
        val delay = RECONNECT_MS.getOrNull(retries++) ?: return
        main.removeCallbacks(reconnect)
        main.postDelayed(reconnect, delay)
    }

    fun disconnect() {
        held = false
        main.removeCallbacks(letGo)
        main.removeCallbacks(reconnect)
        val a = synchronized(this) { attempt.also { attempt = null } } ?: return
        a.done.countDown()
        main.post { a.remote?.let { SpotifyAppRemote.disconnect(it) } }
    }

    /**
     * Starts connecting, or joins the connection (or the attempt) there is: a
     * second one would only leak. Null when the server knows no client id.
     */
    private fun begin(showAuth: Boolean): Attempt? {
        val id = clientId ?: runCatching {
            JSONObject(Http.request("$server/api/spotify/status").text).optString("client_id")
        }.getOrDefault("").takeIf { it.isNotEmpty() }?.also { clientId = it } ?: return null
        val a = synchronized(this) {
            attempt?.let {
                if (it.remote?.isConnected == true) return it
                if (it.done.count > 0 && SystemClock.elapsedRealtime() - it.startedAt < ATTEMPT_MS) return it
            }
            Attempt(showAuth).also { attempt = it }
        }
        if (showAuth) authAsked = true
        val params = ConnectionParams.Builder(id).setRedirectUri(REDIRECT).showAuthView(showAuth).build()
        // The SDK needs a thread with a message loop, and answers on it.
        main.post {
            if (attempt !== a) return@post
            try {
                SpotifyAppRemote.connect(context, params, object : Connector.ConnectionListener {
                    override fun onConnected(r: SpotifyAppRemote) = connectedTo(a, r)
                    override fun onFailure(t: Throwable) = failed(a, t)
                })
            } catch (e: Exception) {
                failed(a, e)
            }
        }
        return a
    }

    /** Main thread. Called again for every login event of the same connection. */
    private fun connectedTo(a: Attempt, r: SpotifyAppRemote) {
        if (attempt !== a) { SpotifyAppRemote.disconnect(r); return }
        if (a.remote === r) return
        a.remote = r
        a.connectedAt = SystemClock.elapsedRealtime()
        lastFailureAt = 0L
        Log.i(TAG, "spotify app remote: connected")
        r.playerApi.subscribeToPlayerState()
            .setEventCallback { if (attempt === a) onStateChanged() }
            .setErrorCallback { Log.w(TAG, "spotify player events: ${it.message}") }
        a.done.countDown()
    }

    /** Main thread. A connect that failed, or a live connection that ended: the SDK says both here. */
    private fun failed(a: Attempt, t: Throwable) {
        if (attempt !== a) return
        val r = a.remote
        // A Spotify that is just starting says this first and connects a moment later.
        if (r == null && t is NotLoggedInException) return
        Log.w(TAG, "spotify app remote: ${if (r != null) "lost" else "failed"}: ${t.javaClass.simpleName}: ${t.message}")
        synchronized(this) { if (attempt === a) attempt = null }
        // Losing a connection says nothing against connecting again right away.
        if (r == null) lastFailureAt = SystemClock.elapsedRealtime()
        a.done.countDown()
        if (r != null) {
            SpotifyAppRemote.disconnect(r) // no-op when the SDK already let go of it
            deviceId = null
            if (SystemClock.elapsedRealtime() - a.connectedAt > STABLE_MS) retries = 0
        }
        // Trying again doesn't help when Spotify refuses this app or isn't there.
        val refused = t is UserNotAuthorizedException || t is AuthenticationFailedException ||
            t is CouldNotFindSpotifyApp || t is NotLoggedInException
        if (!refused) reconnectLater()
        if (r != null) onLost()
    }

    private fun connect(showAuth: Boolean, waitMs: Long): Boolean {
        val a = begin(showAuth) ?: return false
        // No answer counts as a failure: the next play shouldn't wait for it again.
        if (!a.done.await(waitMs, TimeUnit.MILLISECONDS)) lastFailureAt = SystemClock.elapsedRealtime()
        if (a.remote?.isConnected == true) return true
        // It was a quiet attempt already under way, and refused: ask with the auth screen.
        return showAuth && !a.showAuth && a.done.count == 0L && connect(true, waitMs)
    }

    /**
     * Wakes the Spotify app: App Remote's `connect` starts it in the background
     * and attaches to it, without it being opened by hand. The first connect
     * asks you to allow this app inside Spotify (an auth screen, which needs
     * the screen on). Blocking.
     */
    fun wake(): Boolean = connected || connect(showAuth = true, waitMs = 20_000)

    // ---- the Web API ----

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
        if (deviceId == null) findPhone()
    }

    // ---- playing ----

    /** A local call, no round trip to Spotify's servers. False when App Remote can't. */
    private fun playLocal(trackId: String, positionMs: Long): Boolean {
        val a = attempt ?: return false
        val r = remote() ?: return false
        return try {
            // Spotify may be a remote control for another device (a computer,
            // say), and would start the track over there.
            if (a.switchHere) {
                runCatching { r.connectApi.connectSwitchToLocalDevice().await(2, TimeUnit.SECONDS) }
                a.switchHere = false
            }
            r.playerApi.play("spotify:track:$trackId").await(5, TimeUnit.SECONDS).isSuccessful.also {
                if (it && positionMs > 1500) r.playerApi.seekTo(positionMs).await(3, TimeUnit.SECONDS)
            }
        } catch (e: Exception) { false }
    }

    /** Starts one track on the phone. Throws if the Spotify app isn't reachable.
     *  [restart]: the app is known to have died, so connecting is always tried. */
    fun play(trackId: String, positionMs: Long, restart: Boolean = false) {
        if (playLocal(trackId, positionMs)) return
        // Connecting also starts a Spotify app that Android has killed. The Web
        // API can't: it still lists the dead device for a while, and may even
        // accept the play. Skipped right after a failure, so a phone where App
        // Remote never works doesn't wait for it on every track.
        val justFailed = lastFailureAt != 0L && SystemClock.elapsedRealtime() - lastFailureAt < STABLE_MS
        if ((restart || !justFailed) && connect(showAuth = !authAsked, waitMs = 8_000) && playLocal(trackId, positionMs)) return
        val body = JSONObject()
            .put("uris", org.json.JSONArray().put("spotify:track:$trackId"))
            .put("position_ms", positionMs)
            .toString()
        fun web(device: String) = api("PUT", "/me/player/play?device_id=$device", body)
        var res = (deviceId ?: findPhone())?.let { web(it) }
        if (res == null || res.status == 404) {
            // No device, or a stale one: wake the app, then look again.
            deviceId = null
            val woken = wake()
            if (woken && playLocal(trackId, positionMs)) return
            val device = (if (woken) findWoken() else findPhone()) ?: throw SpotifyException("Spotify app not found")
            res = web(device)
        }
        if (res.status !in 200..204) throw SpotifyException("Spotify play: HTTP ${res.status} ${res.text.take(120)}")
    }

    /** Waits until Spotify really plays [trackId], or another id of the same recording
     *  ([siblings], the entry's other Spotify ids: Spotify often plays one of those
     *  instead, without saying so). Returns the id that plays, null if none does.
     *  A play request can be accepted and still not start: an unavailable track. */
    fun confirmPlaying(trackId: String, siblings: Set<String> = emptySet(), webTries: Int = 8): String? {
        val wanted = siblings + trackId
        fun local() = localState()?.takeIf { it.playing }?.trackId?.takeIf { it in wanted }
        // The Spotify app next door answers in milliseconds: ask it first. A
        // regional equivalent has another uri, so after a short wait the Web
        // API (which names the id it replaced) decides.
        if (connected) {
            val until = System.currentTimeMillis() + 1500
            while (System.currentTimeMillis() < until) {
                local()?.let { return it }
                Thread.sleep(100)
            }
        }
        val t0 = System.currentTimeMillis()
        repeat(webTries) {
            // A Spotify that was just woken can take longer than the wait above.
            local()?.let { return it }
            val st = runCatching { state() }.getOrNull()
            Log.i("MLSP", "confirm want=$trackId +${System.currentTimeMillis() - t0}ms remote=$connected got=${st?.trackId} linked=${st?.linkedFromId} playing=${st?.playing} pos=${st?.positionMs}")
            if (st != null && st.playing) {
                if (st.linkedFromId == trackId) return st.trackId ?: trackId
                st.trackId?.takeIf { it in wanted }?.let { return it }
            }
            Thread.sleep(600)
        }
        return null
    }

    /** The device list lags a wake-up by a moment. */
    private fun findWoken(): String? {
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
            val r = remote()
            if (r != null && try { app(r) } catch (e: Exception) { false }) return true
            val res = web()
            if (res.status in 200..204) return true
            // Pausing what is paused (or resuming what plays) is refused this way: the goal is met.
            if (res.status == 403 && res.text.contains("Restriction violated")) return true
            Log.w("musiclib", "spotify $what: HTTP ${res.status} ${res.text.take(120)}")
            return false
        }
        if (attempt()) return
        // The device may be gone; look it up again (and wake the app) before the retry.
        deviceId = null
        if (wake) {
            if (!wake() && findPhone() == null) throw SpotifyException("Spotify app not found")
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

    /** What the Spotify app itself says, over App Remote; null when that isn't connected. */
    fun localState(): SpotifyState? {
        val r = remote() ?: return null
        val ps = try { r.playerApi.playerState.await(1, TimeUnit.SECONDS).data } catch (e: Exception) { null } ?: return null
        return SpotifyState(
            trackId = ps.track?.uri?.takeIf { it.startsWith("spotify:track:") }?.removePrefix("spotify:track:"),
            linkedFromId = null, // App Remote doesn't say; the Web API does
            playing = !ps.isPaused,
            positionMs = ps.playbackPosition,
            durationMs = ps.track?.duration ?: 0L,
            deviceId = null,
        )
    }

    /** What the Web API says. Null when nothing is playing anywhere; throws when it can't be asked. */
    fun state(): SpotifyState? {
        // from_token: a regional equivalent then names the id it replaced (linked_from).
        val res = api("GET", "/me/player?market=from_token")
        if (res.status == 204) return null
        if (res.status != 200) throw SpotifyException("Spotify state: HTTP ${res.status}")
        val j = runCatching { JSONObject(res.text) }.getOrNull() ?: throw SpotifyException("Spotify state: not JSON")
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
        private const val TAG = "musiclib"
        /** An unanswered connect older than this is given up on. */
        private const val ATTEMPT_MS = 30_000L
        /** How long the connection outlives the last Spotify track. */
        private const val RELEASE_AFTER_MS = 60_000L
        /** A connection that lasted this long starts the reconnect delays over. */
        private const val STABLE_MS = 60_000L
        private val RECONNECT_MS = listOf(2_000L, 5_000L, 15_000L, 60_000L, 300_000L)
        const val REDIRECT = "musiclib://spotify-callback"
        private val TRACK = Regex("open\\.spotify\\.com/(?:intl-[a-z]+/)?track/([A-Za-z0-9]{22})")
        fun trackId(identifier: String): String? = TRACK.find(identifier)?.groupValues?.get(1)
    }
}
