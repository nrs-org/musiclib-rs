package app.musiclib

import android.content.Context
import android.os.Handler
import android.util.Log
import android.net.wifi.WifiManager
import android.os.Looper
import android.os.PowerManager
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.Executors
import kotlin.math.abs

/**
 * This phone as one device of the server's playback session
 * (docs/native-architecture.md). Same protocol as js/remote.js: subscribe to
 * the SSE feed, and when this device is the active one, play the current
 * track and report back (`playing`, position, `ended`). The server advances
 * the queue on `ended`, so playback continues with no page alive.
 *
 * Runs inside [PlaybackService], which owns [player] (main thread only).
 */
class PlaybackDevice(
    private val player: ExoPlayer,
    private val dataSource: DefaultHttpDataSource.Factory,
    server: String,
    val deviceId: String,
    context: Context,
    /** Keeps the service in the foreground while Spotify plays in its own app:
     *  `(title, artist)` to start, `null` to end (see [PlaybackService]). */
    private val spotifyForeground: (Pair<String, String>?) -> Unit = {},
    /** Playback is over here (device deactivated or stopped): leave the foreground. */
    private val releaseForeground: () -> Unit = {},
) {
    val server = server.trimEnd('/')
    private val main = Handler(Looper.getMainLooper())
    private val io = Executors.newSingleThreadExecutor()
    // Play-log requests get their own thread: a slow resolve must not hold
    // up a report, and the last (final) report outlives `stop()`.
    private val logIo = Executors.newSingleThreadExecutor()
    private val playLog = PlayLog(this.server, logIo, main)
    // Spotify plays in the Spotify app; we start it and watch it (SpotifyController).
    private val spotifyIo = Executors.newSingleThreadExecutor()
    private val sp = SpotifyController(this.server, context.applicationContext)
    private var spotifyMode = false
    private var spotifyTrack: String? = null
    private var spotifyPending: Pair<String, Long>? = null // loaded but session paused: (track, position)
    private var spPlaying = false
    private var spLastPos = 0L
    private var spLastDur = 0L
    private var spPolls = 0
    private var spSeenPlaying = false
    private var spNulls = 0
    private var spAtEnd = 0
    private var spVolume = -1
    private var spTitle = ""
    private var spArtist = ""
    private var loggedSeq = -1L
    private var tick = 0
    // Same across SSE reconnects, so a dropped connection resumes playing.
    private val pageId = java.util.UUID.randomUUID().toString().take(16)

    /** This device's provider order (Settings), for sources the session didn't pick. */
    @Volatile var providerOrder: List<String> = emptyList()

    @Volatile private var running = false
    private var sse: Thread? = null

    // Main thread only.
    private var mountedKey: String? = null

    /** This device is the one playing and has a track: the service must stay foreground. */
    val holdsTrack: Boolean get() = mountedKey != null
    private var trackSeq = 0L
    private var generation = 0
    private var lastSeekSeq = -1L
    private var lastSnapPlaying = false
    /** A seek that arrived while the stream was still resolving (nothing to seek yet). */
    private var pendingSeek: Long? = null
    private var ready = false          // the current track is loaded and may be reported on
    private var endedReported = false
    private var provider = ""
    private var retries = 0
    private var lastSnapshot: JSONObject? = null
    // Tracks skipped in a row because nothing was playable here. A queue of
    // Spotify-only or sign-in-gated tracks would otherwise be chewed through
    // in seconds, so after a few the device pauses and says why.
    private var failStreak = 0

    // Where the time goes between a track arriving and sound (logged once per
    // mount, tag musiclib: "start ..."), to find what makes starts slow.
    private var startT0 = 0L
    private var startMarks = StringBuilder()
    private fun mark(what: String) {
        if (startT0 != 0L) startMarks.append(" $what=${System.currentTimeMillis() - startT0}ms")
    }
    private fun firstSound() {
        if (startT0 == 0L) return
        Log.i(TAG, "start: sound after ${System.currentTimeMillis() - startT0}ms |${startMarks}")
        startT0 = 0L
    }

    private val listener = object : Player.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (isPlaying) firstSound()
            if (!isPlaying) playLog.pause()
            // Buffering (after a seek, or a slow link) also reads as "not
            // playing". The server echoes that back as a pause, so only a
            // real stop is reported: the player wants to stop, or it ended.
            val stalled = !isPlaying && player.playWhenReady && player.playbackState == Player.STATE_BUFFERING
            if (ready && !stalled) report(JSONObject().put("playing", isPlaying).put("position_ms", player.currentPosition))
        }

        override fun onPlaybackStateChanged(state: Int) {
            if (state == Player.STATE_READY) mark("player-ready")
            if (state == Player.STATE_ENDED && ready && !endedReported) {
                endedReported = true
                report(JSONObject().put("ended", true))
            }
        }

        override fun onPlayerError(error: PlaybackException) = recover(error)
    }

    private val progressTick = object : Runnable {
        override fun run() {
            if (ready && player.isPlaying) playLog.progress(player.currentPosition / 1000.0)
            // The server hears position every other tick, like the page.
            if (ready && player.isPlaying && player.duration > 0 && tick++ % 2 == 0) {
                report(
                    JSONObject().put("playing", true)
                        .put("position_ms", player.currentPosition)
                        .put("duration_ms", player.duration),
                )
            }
            if (running) main.postDelayed(this, 1000)
        }
    }

    companion object {
        private const val TAG = "musiclib"
        private const val MAX_SKIPS = 3
    }

    fun start() {
        if (running) return
        running = true
        main.post { player.addListener(listener) }
        main.postDelayed(progressTick, 1000)
        sse = Thread({ runSse() }, "musiclib-sse").also { it.isDaemon = true; it.start() }
    }

    fun stop() {
        running = false
        sse?.interrupt()
        main.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        playLog.finish()
        if (spotifyMode) spotifyIo.execute { runCatching { sp.pause() } }
        releaseForeground()
        holdAwake(false)
        io.shutdownNow()
        spotifyIo.execute { runCatching { sp.disconnect() } }
        spotifyIo.shutdown()
        logIo.shutdown() // lets the final play report go out
    }

    // ---- server link ----

    private fun enc(s: String) = URLEncoder.encode(s, "UTF-8").replace("+", "%20")

    private fun runSse() {
        var backoff = 1000L
        while (running) {
            try {
                val url = "$server/api/playback/events?device_id=${enc(deviceId)}&name=${enc("Android (native)")}&page=$pageId"
                val c = URL(url).openConnection() as HttpURLConnection
                c.setRequestProperty("Accept", "text/event-stream")
                c.connectTimeout = 10_000
                c.readTimeout = 40_000 // the server pings every 15 s
                val data = StringBuilder()
                c.inputStream.bufferedReader().useLines { lines ->
                    backoff = 1000L
                    for (line in lines) {
                        if (!running) break
                        if (line.startsWith("data:")) data.append(line.removePrefix("data:").trimStart())
                        else if (line.isEmpty() && data.isNotEmpty()) {
                            val text = data.toString()
                            data.setLength(0)
                            runCatching { JSONObject(text) }.getOrNull()?.let { s -> main.post { onSnapshot(s) } }
                        }
                    }
                }
            } catch (e: IOException) {
                // fall through to the retry
                Log.w(TAG, "event stream: ${e.javaClass.simpleName}: ${e.message}")
            }
            if (!running) return
            try { Thread.sleep(backoff) } catch (_: InterruptedException) { return }
            backoff = (backoff * 2).coerceAtMost(15_000)
        }
    }

    private fun post(path: String, body: JSONObject) {
        if (io.isShutdown) return
        io.execute {
            runCatching {
                Http.request("$server$path", "POST", mapOf("Content-Type" to "application/json"), body.toString())
            }
        }
    }

    private fun report(fields: JSONObject) {
        fields.put("device_id", deviceId).put("track_seq", trackSeq)
        if (fields.optBoolean("ended")) postReliably("/api/playback/report", fields) else post("/api/playback/report", fields)
    }

    /**
     * `ended` is what advances the queue, and it is sent once, often with the
     * phone's network just waking up. A lost one leaves the session stuck at
     * the end of a track, so it retries (the server drops a stale `track_seq`).
     */
    private fun postReliably(path: String, body: JSONObject) {
        if (io.isShutdown) return
        io.execute {
            var wait = 500L
            repeat(8) {
                val ok = runCatching {
                    Http.request("$server$path", "POST", mapOf("Content-Type" to "application/json"), body.toString()).status in 200..299
                }.getOrDefault(false)
                if (ok || !running) return@execute
                try { Thread.sleep(wait) } catch (_: InterruptedException) { return@execute }
                wait = (wait * 2).coerceAtMost(8_000)
            }
        }
    }

    // ---- keeping the phone awake between tracks ----

    private val wake = (context.getSystemService(Context.POWER_SERVICE) as PowerManager)
        .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "musiclib:playback").apply { setReferenceCounted(false) }
    @Suppress("DEPRECATION")
    private val wifi = (context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
        .createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "musiclib:playback").apply { setReferenceCounted(false) }

    /** ExoPlayer holds these only while playing; the gap while the next track resolves needs them too. */
    private fun holdAwake(on: Boolean) {
        runCatching {
            if (on) {
                wake.acquire(30 * 60_000L) // renewed on every snapshot, so a dead service can't hold it
                if (!wifi.isHeld) wifi.acquire()
            } else {
                if (wake.isHeld) wake.release()
                if (wifi.isHeld) wifi.release()
            }
        }
    }

    // ---- following the session (main thread) ----

    private fun onSnapshot(s: JSONObject) {
        lastSnapshot = s
        val active = s.optString("active_device") == deviceId
        val current = s.optJSONObject("current")
        if (!active || current == null) {
            if (mountedKey != null) {
                generation++
                mountedKey = null
                ready = false
                playLog.finish()
                loggedSeq = -1
                leaveSpotify(pause = true)
                player.pause()
                releaseForeground()
            }
            holdAwake(false)
            return
        }
        holdAwake(true)
        val key = "${s.optLong("track_seq")}|${s.optString("source")}"
        if (key != mountedKey) {
            retries = 0
            mount(s, key, if (s.optLong("position_ms") > 1500) s.optLong("position_ms") else 0L)
            return
        }
        val seek = s.optLong("seek_seq")
        if (spotifyMode) {
            if (seek != lastSeekSeq) {
                lastSeekSeq = seek
                val target = s.optLong("position_ms")
                if (abs(spLastPos - target) > 1500) { spLastPos = target; spotifyIo.execute { runCatching { sp.seek(target) } } }
            }
            val wantSp = s.optBoolean("playing")
            if (wantSp != lastSnapPlaying) {
                lastSnapPlaying = wantSp
                val pending = spotifyPending
                if (wantSp && pending != null) {
                    spotifyPending = null
                    spotifyIo.execute { runCatching { sp.play(pending.first, pending.second) } }
                } else if (wantSp != spPlaying) {
                    spotifyIo.execute { runCatching { if (wantSp) sp.resume() else sp.pause() } }
                }
            }
            applyVolume(s)
            return
        }
        if (seek != lastSeekSeq) {
            lastSeekSeq = seek
            val target = s.optLong("position_ms")
            if (!ready) pendingSeek = target
            else if (abs(player.currentPosition - target) > 1500) player.seekTo(target)
        }
        val want = s.optBoolean("playing")
        if (want != lastSnapPlaying) {
            lastSnapPlaying = want
            if (want != player.playWhenReady) player.playWhenReady = want
        }
        applyVolume(s)
    }

    private fun applyVolume(s: JSONObject) {
        val v = s.optJSONObject("volume") ?: return
        val perProvider = v.optJSONObject("by_provider")?.optInt(provider, 100) ?: 100
        val muted = v.optBoolean("muted")
        if (spotifyMode) {
            val pct = if (muted) 0 else Math.round(v.optInt("global", 80) * perProvider / 100f)
            if (pct != spVolume) { spVolume = pct; spotifyIo.execute { runCatching { sp.setVolume(pct) } } }
            return
        }
        player.volume = if (muted) 0f else (v.optInt("global", 80) / 100f) * (perProvider / 100f)
    }

    /** Candidate sources in order: the one the server picked, then the
     *  rest this device can play (like the page's `sourceFailed` walk). */
    private fun candidates(entryId: Long, picked: String): List<JSONObject> {
        val res = Http.request("$server/api/entries/$entryId/playable-sources")
        val all = JSONObject(res.text).getJSONArray("sources")
        val list = (0 until all.length()).map { all.getJSONObject(it) }
            .filter {
                it.optString("provider") in Resolvers.supported ||
                    (it.optString("provider") == "spotify" && SpotifyController.trackId(it.optString("identifier")) != null)
            }
        // The session's pick first, then this device's own provider order
        // (unknown providers last, ties keep the server's order).
        val order = providerOrder
        fun rank(p: String) = order.indexOf(p).let { if (it == -1) order.size else it }
        return list.sortedWith(
            compareBy<JSONObject>({ if (it.optString("identifier") == picked) 0 else 1 }, { rank(it.optString("provider")) }),
        )
    }

    private fun mount(s: JSONObject, key: String, startAt: Long) {
        mountedKey = key
        startT0 = System.currentTimeMillis()
        startMarks = StringBuilder()
        trackSeq = s.optLong("track_seq")
        lastSeekSeq = s.optLong("seek_seq")
        lastSnapPlaying = s.optBoolean("playing")
        pendingSeek = null
        ready = false
        endedReported = false
        val gen = ++generation
        // A new track (or source): whatever played before stops, so two
        // players never overlap. Spotify is paused again below if it is next.
        leaveSpotify(pause = true)
        // Silence the old track now: resolving the next stream takes a second or
        // two of network, and the old one must not play on through it. `ready` is
        // false, so this reports nothing (the old play is closed first).
        // Not `stop()`: IDLE makes Media3 drop its notification and the service
        // out of the foreground, which Android 12+ won't let a background
        // service re-enter. Pausing and clearing leaves the player ENDED.
        player.pause() // keep the old item: an empty playlist or IDLE makes Media3 drop the foreground
        val current = s.getJSONObject("current")
        val entryId = current.optLong("entry_id")
        // One play per track the device starts; a re-resolve of the same
        // track (expiry, a source switch) carries on the same play.
        if (trackSeq != loggedSeq) {
            loggedSeq = trackSeq
            playLog.start(entryId, s.optString("play_key").ifEmpty { null }, current.optJSONObject("origin")?.optJSONObject("youtube_list"))
        }
        val picked = s.optString("source")
        val title = current.optString("title")
        // JSON null must not become the text "null".
        val artist = if (s.isNull("artist")) "" else s.optString("artist")
        // Fetched alongside the stream resolve; the lock screen shows it with the title.
        val coverFetch = io.submit<ByteArray?> { Http.bytes("$server/api/entries/$entryId/cover") }
        val autoplay = s.optBoolean("playing")
        io.execute {
            var failure = "no playable source"
            val sources = runCatching { candidates(entryId, picked) }.getOrElse { failure = "sources: ${it.message}"; emptyList() }
            mark("sources")
            for (src in sources) {
                try {
                    if (src.optString("provider") == "spotify") {
                        val id = SpotifyController.trackId(src.optString("identifier"))!!
                        // Spotify has no "load paused": a paused session starts it on play.
                        // Same queue as the pause above, so a late pause can't hit the new track.
                        if (autoplay) {
                            try { spotifyIo.submit { sp.play(id, startAt) }.get() }
                            catch (e: java.util.concurrent.ExecutionException) { throw e.cause ?: e }
                            // Accepted is not started: an unavailable track just doesn't play.
                            // The next source is tried then.
                            val started = try { spotifyIo.submit<Boolean> { sp.confirmPlaying(id) }.get() }
                                catch (e: java.util.concurrent.ExecutionException) { throw e.cause ?: e }
                            if (!started) throw SpotifyException("Spotify did not start $id (unavailable?)")
                        }
                        mark("spotify-started")
                        Log.i(TAG, "entry $entryId: spotify started")
                        main.post { firstSound() }
                        main.post { if (gen == generation) playSpotify(s, src, id, startAt, autoplay, title, artist, coverOf(coverFetch)) }
                        return@execute
                    }
                    val stream = Resolvers.resolve(src.optString("provider"), src.optString("identifier"), src.optString("embed_url"))
                    mark("resolved(${src.optString("provider")})")
                    Log.i(TAG, "entry $entryId: ${src.optString("provider")} resolved")
                    main.post { if (gen == generation) play(s, src, stream, startAt, autoplay, title, artist, coverOf(coverFetch)) }
                    return@execute
                } catch (e: Exception) {
                    failure = e.message ?: failure
                    Log.w(TAG, "entry $entryId: ${src.optString("provider")} failed: $failure")
                }
            }
            Log.w(TAG, "entry $entryId: skipping ($failure)")
            // Nothing playable here (a Spotify-only track, say): skip it, as
            // the page does when every source fails.
            main.post {
                if (gen != generation || endedReported) return@post
                ready = true
                if (++failStreak > MAX_SKIPS) {
                    // Stop skipping: pause the session so the queue is intact.
                    Log.w(TAG, "$failStreak tracks in a row unplayable here: pausing")
                    report(JSONObject().put("playing", false))
                    failStreak = 0
                    return@post
                }
                endedReported = true
                report(JSONObject().put("ended", true))
            }
        }
    }

    /** The cover if it arrived by now (it is small, so it nearly always has). */
    private fun coverOf(f: java.util.concurrent.Future<ByteArray?>): ByteArray? =
        runCatching { f.get(if (f.isDone) 0 else 2, java.util.concurrent.TimeUnit.SECONDS) }.getOrNull()

    @Volatile var cover: ByteArray? = null
        private set

    private fun play(s: JSONObject, src: JSONObject, stream: Stream, startAt: Long, autoplay: Boolean, title: String, artist: String, art: ByteArray?) {
        cover = art
        val who = artist.ifEmpty { stream.author.orEmpty() }
        provider = src.optString("provider")
        playLog.sourceChanged()
        // The factory reads these when the player opens the stream.
        dataSource.setDefaultRequestProperties(stream.headers)
        val item = MediaItem.Builder()
            .setUri(stream.url)
            .apply { if (stream.hls) setMimeType(MimeTypes.APPLICATION_M3U8) }
            .setMediaMetadata(
                MediaMetadata.Builder().setTitle(title).setArtist(who.ifEmpty { null })
                    .apply { if (art != null) setArtworkData(art, MediaMetadata.PICTURE_TYPE_FRONT_COVER) }
                    .build(),
            )
            .build()
        // Play, pause and seek that arrived while the stream resolved (a few
        // seconds on a slow link) are newer than what the mount captured.
        val from = pendingSeek ?: startAt
        pendingSeek = null
        player.setMediaItem(item, from)
        player.prepare()
        applyVolume(lastSnapshot ?: s)
        player.playWhenReady = lastSnapPlaying
        ready = true
        failStreak = 0
        // What this device actually plays: the source switcher marks it.
        report(
            JSONObject().put("playing", lastSnapPlaying).put("position_ms", from).put(
                "mounted",
                JSONObject().put("provider", provider).put("identifier", src.optString("identifier"))
                    .put("controllable", true).put("artist", stream.author ?: JSONObject.NULL),
            ),
        )
    }

    // ---- Spotify: played by the Spotify app, started and watched from here ----

    private fun playSpotify(s: JSONObject, src: JSONObject, id: String, startAt: Long, autoplay: Boolean, title: String, artist: String, art: ByteArray?) {
        cover = art
        provider = "spotify"
        playLog.sourceChanged()
        player.pause()
        spotifyMode = true
        spotifyTrack = id
        spotifyPending = if (autoplay) null else id to startAt
        spPlaying = autoplay
        spLastPos = startAt
        spLastDur = 0
        spPolls = 0
        spSeenPlaying = false
        spNulls = 0
        spAtEnd = 0
        spVolume = -1
        spTitle = title
        spArtist = artist
        ready = true
        failStreak = 0
        spotifyForeground(title to artist)
        applyVolume(s)
        report(
            JSONObject().put("playing", autoplay).put("position_ms", startAt).put(
                "mounted",
                JSONObject().put("provider", "spotify").put("identifier", src.optString("identifier"))
                    .put("controllable", true).put("artist", JSONObject.NULL),
            ),
        )
        main.postDelayed(spotifyPoll, 2000)
    }

    private val spotifyPoll = object : Runnable {
        override fun run() {
            if (!spotifyMode || !running) return
            spotifyIo.execute {
                val st = runCatching { sp.state() }.getOrNull()
                main.post { onSpotifyState(st) }
            }
            main.postDelayed(this, 2000)
        }
    }

    private fun onSpotifyState(st: SpotifyState?) {
        val id = spotifyTrack ?: return
        if (spPolls++ % 5 == 0) {
            Log.d("MLSP", "poll want=$id got=${st?.trackId} linked=${st?.linkedFromId} playing=${st?.playing} pos=${st?.positionMs} dur=${st?.durationMs} ours-pos=$spLastPos pending=${spotifyPending != null} seen=$spSeenPlaying")
        }
        if (!spotifyMode || spotifyPending != null) return
        if (st == null) {
            // Nothing plays on the account any more: a track that was within
            // seconds of its end has finished (a few misses in a row, so a
            // network blip mid-track doesn't skip it).
            val nearEnd = spLastDur > 0 && spLastPos >= spLastDur - 10_000
            if (spPlaying && spSeenPlaying && nearEnd && ++spNulls >= 3) endSpotifyTrack()
            return
        }
        spNulls = 0
        // Android may keep the service foreground only while it is told so.
        if (spPolls % 5 == 0) spotifyForeground(spTitle to spArtist)
        // Spotify may play a regional equivalent of the id we asked for; it
        // says which one it replaced.
        val ours = st.trackId == id || st.linkedFromId == id
        // Finished: it played through and stopped back at 0, or went on by
        // itself to something else (its autoplay). Not needing the duration.
        val played = spSeenPlaying && spLastPos >= 3000
        // Spotify can also just sit at the very end of the track, still "playing".
        val atEnd = ours && st.durationMs > 0 && st.positionMs >= st.durationMs - 1500
        spAtEnd = if (atEnd) spAtEnd + 1 else 0
        val finished = spPlaying && played &&
            ((ours && !st.playing && st.positionMs < 1500) || (!ours && st.trackId != null) || spAtEnd >= 2)
        if (finished) {
            if (!ours) spotifyIo.execute { runCatching { sp.pause() } }
            endSpotifyTrack()
            return
        }
        if (!ours) return
        if (st.playing) spSeenPlaying = true
        if (st.playing) playLog.progress(st.positionMs / 1000.0) else playLog.pause()
        spLastPos = st.positionMs
        spLastDur = st.durationMs
        if (st.playing != spPlaying) {
            // Paused or resumed in the Spotify app itself.
            spPlaying = st.playing
            lastSnapPlaying = st.playing
            report(JSONObject().put("playing", st.playing).put("position_ms", st.positionMs).put("duration_ms", st.durationMs))
        } else if (spPolls % 2 == 0) {
            report(JSONObject().put("playing", st.playing).put("position_ms", st.positionMs).put("duration_ms", st.durationMs))
        }
    }

    private fun endSpotifyTrack() {
        if (endedReported) return
        endedReported = true
        if (spLastDur > 0) playLog.progress(spLastDur / 1000.0)
        report(JSONObject().put("ended", true))
    }

    private fun leaveSpotify(pause: Boolean) {
        if (!spotifyMode) return
        spotifyMode = false
        spotifyTrack = null
        spotifyPending = null
        main.removeCallbacks(spotifyPoll)
        if (pause) spotifyIo.execute { runCatching { sp.pause() } }
        spotifyForeground(null)
    }

    /** A stream failed mid-track: expired URL (403/410) or a network blip.
     *  Resolve afresh and resume where it stopped, twice; then skip. */
    private fun recover(error: PlaybackException) {
        val s = lastSnapshot ?: return
        val key = mountedKey ?: return
        if (retries++ < 2) {
            mount(JSONObject(s.toString()).put("playing", player.playWhenReady), key, player.currentPosition)
        } else if (!endedReported) {
            endedReported = true
            report(JSONObject().put("ended", true))
        }
    }
}
