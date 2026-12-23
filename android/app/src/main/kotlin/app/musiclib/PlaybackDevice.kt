package app.musiclib

import android.content.Context
import android.os.Handler
import android.util.Log
import android.net.wifi.WifiManager
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.cache.Cache
import androidx.media3.datasource.cache.CacheDataSource
import androidx.media3.datasource.cache.CacheWriter
import androidx.media3.exoplayer.ExoPlayer
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit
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
    /** Where the first bytes of the next track are warmed (the player reads through it). */
    private val prefetchCache: Cache? = null,
    /** Server queue navigation availability changed: `(hasPrev, hasNext)`. */
    private val onQueueNavChanged: (Boolean, Boolean) -> Unit = { _, _ -> },
) {
    val server = server.trimEnd('/')
    private val main = Handler(Looper.getMainLooper())
    private val io = Executors.newSingleThreadExecutor()
    // Resolving a track's sources and stream runs here, not on [io]: a slow or
    // abandoned resolve must not hold up the next mount or the play reports.
    private val mountIo = Executors.newCachedThreadPool()
    // Play-log requests get their own thread: a slow resolve must not hold
    // up a report, and the last (final) report outlives `stop()`.
    private val logIo = Executors.newSingleThreadExecutor()
    private val playLog = PlayLog(this.server, logIo, main)
    // Spotify plays in the Spotify app; we start it and watch it (SpotifyController).
    private val spotifyIo = Executors.newSingleThreadExecutor()
    private val sp = SpotifyController(
        this.server, context.applicationContext, spotifyIo,
        onLost = { spotifyLost("connection lost") },
        onStateChanged = { pollSpotifySoon() },
    )
    private var spotifyMode = false
    @Volatile private var spotifyTrack: String? = null
    /** Not loaded in the Spotify app: (track, position) to start on play. The session
     *  was paused when the track arrived, or the Spotify app died while it was paused. */
    private var spotifyPending: Pair<String, Long>? = null
    private var spPlaying = false
    private var spLastPos = 0L
    private var spLastDur = 0L
    private var spPolls = 0
    private var spSeenPlaying = false
    private var spNulls = 0
    private var spIdle = 0
    /** App Remote has named the current track by our id: another id is another track. */
    @Volatile private var spLocalOurs = false
    private var spAtEndSince = 0L
    private var spRestarts = 0
    private var spTitle = ""
    private var spArtist = ""
    // Edge server can stream Spotify audio directly from its Soloist daemon
    // as Ogg/Opus over HTTP, avoiding Spotify App Remote on this phone.
    @Volatile private var edgeSpotifyStream = false
    /** User toggle from Settings: disable to force App Remote even when the edge supports streaming. */
    @Volatile var preferEdgeSpotify = true
    /** Stream quality passed to `/api/spotify/stream?quality=...` (`96k`, `128k`, `160k`, `256k`, `flac`). */
    @Volatile var edgeSpotifyQuality = "160k"
    @Volatile private var capsFetched = false
    private fun useEdgeSpotify(): Boolean = edgeSpotifyStream && preferEdgeSpotify
    private var edgeSpotify = false
    private var edgeSpotifyTrackId: String? = null
    private var edgeSpotifySrc: JSONObject? = null
    private var edgeSpotifyStartMs = 0L
    private var edgeSpotifyDurationMs = 0L
    private var edgeSpotifyPaused = false
    private var edgeSpotifyPausedPos = 0L
    private var edgeSpotifyPlayedOnce = false
    private var edgeSpotifySid = 0L
    private var edgeSpotifyTitle = ""
    private var edgeSpotifyArtist = ""
    private var edgeSpotifyArt: ByteArray? = null
    private var edgeSpotifySuppressPause = false
    private var loggedSeq = -1L
    private var tick = 0
    // ---- prefetch: what the next tracks need, ready before they are asked for ----
    // A start used to cost a sources request, a stream lookup and the player
    // connecting and buffering, all after the track arrived. The queue is known
    // ahead, so those happen while the previous track plays.
    private val prefetchIo = Executors.newSingleThreadExecutor()
    private class SourcesEntry(val at: Long, val list: List<JSONObject>)
    private class StreamEntry(val at: Long, val future: CompletableFuture<Stream>)
    private val sourcesCache = ConcurrentHashMap<Long, SourcesEntry>()
    private val streamCache = ConcurrentHashMap<String, StreamEntry>()
    private val coverCache = ConcurrentHashMap<Long, ByteArray>()
    private val warmed = ConcurrentHashMap.newKeySet<String>()
    private var prefetchBusy = false // main thread
    private var prefetchKey = ""     // main thread: what the last pass was for
    private var prefetchTick = 0

    // Same across SSE reconnects, so a dropped connection resumes playing.
    private val pageId = java.util.UUID.randomUUID().toString().take(16)

    /** This device's provider order (Settings), for sources the session didn't pick. */
    @Volatile var providerOrder: List<String> = emptyList()

    @Volatile private var running = false
    private var sse: Thread? = null
    @Volatile private var sseConn: HttpURLConnection? = null
    /** When the server was last heard (it pings every 15 s). Counts time asleep. */
    @Volatile private var lastHeard = SystemClock.elapsedRealtime()
    private val sseRetryNow = Semaphore(0)
    // Makes YouTube requests for the server's helper (docs/plan-yt-relay.md).
    private val relay = RelayWorker(server, deviceId)

    // Main thread only.
    private var mountedKey: String? = null

    /** This device is the one playing and has a track: the service must stay foreground. */
    val holdsTrack: Boolean get() = mountedKey != null
    /** Current track is playing in the Spotify app rather than ExoPlayer. */
    val inSpotifyMode: Boolean get() = spotifyMode
    private var hasPrev = false
    private var hasNext = false
    private var trackSeq = 0L
    // Bumped by every mount and by leaving: mount tasks on other threads compare against it.
    @Volatile private var generation = 0
    private var lastSeekSeq = -1L
    private var lastSnapPlaying = false
    /** The newest snapshot's `play_seq`, echoed in reports so the server can drop a stale "playing". */
    @Volatile private var playSeq = 0L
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

    private fun exoPositionMs(): Long =
        if (edgeSpotify) {
            if (edgeSpotifyPaused) edgeSpotifyPausedPos
            else edgeSpotifyStartMs + player.currentPosition.coerceAtLeast(0L)
        } else {
            player.currentPosition
        }

    private fun exoDurationMs(): Long =
        if (edgeSpotify && edgeSpotifyDurationMs > 0) edgeSpotifyDurationMs else player.duration

    fun onEdgeSpotifyHeaders(trackId: String?, startMs: Long?, durationMs: Long?) {
        if (!edgeSpotify) return
        if (!trackId.isNullOrEmpty()) edgeSpotifyTrackId = trackId
        if (startMs != null && startMs >= 0) edgeSpotifyStartMs = startMs
        if (durationMs != null && durationMs > 0) {
            edgeSpotifyDurationMs = durationMs
            if (ready) {
                // Headers arrive while ExoPlayer is still buffering (`player.isPlaying`
                // is false); report the intended play state so the server never echoes
                // back a pause mid-start.
                report(
                    JSONObject().put("playing", lastSnapPlaying && !edgeSpotifyPaused)
                        .put("position_ms", exoPositionMs())
                        .put("duration_ms", durationMs),
                )
            }
        }
    }

    private val listener = object : Player.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (isPlaying) {
                firstSound()
                if (edgeSpotify) {
                    edgeSpotifyPlayedOnce = true
                    retries = 0
                }
                reconnectIfSilent(20_000)
            }
            if (!isPlaying) playLog.pause()
            // Buffering (after a seek, or a slow link) also reads as "not
            // playing". The server echoes that back as a pause, so only a
            // real stop is reported: the player wants to stop, or it ended.
            val stalled = !isPlaying && player.playWhenReady && player.playbackState != Player.STATE_ENDED
            if (ready && !stalled) {
                val fields = JSONObject().put("playing", isPlaying).put("position_ms", exoPositionMs())
                val dur = exoDurationMs()
                if (dur > 0) fields.put("duration_ms", dur)
                report(fields)
            }
        }

        override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
            if (!ready || !edgeSpotify || edgeSpotifySuppressPause) return
            if (!playWhenReady && !edgeSpotifyPaused) {
                edgeSpotifyPausedPos = exoPositionMs()
                edgeSpotifyPaused = true
                lastSnapPlaying = false
                post("/api/spotify/stream/pause", JSONObject())
            } else if (playWhenReady && edgeSpotifyPaused) {
                lastSnapPlaying = true
                reopenEdgeSpotify(edgeSpotifyPausedPos, play = true)
            }
        }

        override fun onPlaybackStateChanged(state: Int) {
            if (state == Player.STATE_READY) mark("player-ready")
            if (state == Player.STATE_ENDED && ready && !endedReported && !(edgeSpotify && edgeSpotifyPaused)) {
                endedReported = true
                report(JSONObject().put("ended", true))
            }
        }

        override fun onPositionDiscontinuity(
            oldPosition: Player.PositionInfo,
            newPosition: Player.PositionInfo,
            reason: Int,
        ) {
            if (ready && !edgeSpotify && reason == Player.DISCONTINUITY_REASON_SEEK) {
                report(JSONObject().put("playing", player.isPlaying).put("position_ms", newPosition.positionMs))
            }
        }

        override fun onPlayerError(error: PlaybackException) = recover(error)
    }

    private val progressTick = object : Runnable {
        override fun run() {
            reconnectIfSilent(SILENT_MS)
            val pos = exoPositionMs()
            val dur = exoDurationMs()
            if (ready && player.isPlaying) playLog.progress(pos / 1000.0)
            // The server hears position every other tick, like the page.
            if (ready && player.isPlaying && dur > 0 && tick++ % 2 == 0) {
                report(
                    JSONObject().put("playing", true)
                        .put("position_ms", pos)
                        .put("duration_ms", dur),
                )
            }
            // Streams expire and the queue changes under us: look again now and then.
            if (ready && ++prefetchTick % 10 == 0) lastSnapshot?.let { prefetchNext(it, force = true) }
            if (running) main.postDelayed(this, 1000)
        }
    }

    companion object {
        private const val TAG = "musiclib"
        private const val MAX_SKIPS = 3
        private const val SILENT_MS = 45_000L
        private const val SOURCES_TTL_MS = 5 * 60_000L
        private const val STREAM_FAIL_RETRY_MS = 30_000L
        /** Stream URLs are bound to a short lifetime; YouTube's last hours, the rest less. */
        private fun streamTtlMs(provider: String) = if (provider == "youtube") 30 * 60_000L else 8 * 60_000L
        private const val WARM_BYTES = 384L * 1024
        /** Tracks ahead whose sources and cover are fetched (the stream only for the first). */
        private const val LOOKAHEAD = 3
    }

    fun start() {
        if (running) return
        running = true
        main.post { player.addListener(listener) }
        main.postDelayed(progressTick, 1000)
        sse = Thread({ runSse() }, "musiclib-sse").also { it.isDaemon = true; it.start() }
        relay.start()
    }

    fun stop() {
        running = false
        generation++ // in-flight mounts must not start anything now
        sse?.interrupt()
        relay.stop()
        main.removeCallbacksAndMessages(null)
        player.removeListener(listener)
        // This device is the one playing; leaving a server must silence it
        // (the next device starts from its own server's state). Main thread.
        player.stop()
        player.clearMediaItems()
        playLog.finish()
        leaveEdgeSpotify(pauseServer = true)
        if (spotifyMode) spotifyIo.execute { runCatching { sp.pause() } }
        releaseForeground()
        holdAwake(false)
        io.shutdownNow()
        mountIo.shutdownNow()
        prefetchIo.shutdownNow()
        spotifyIo.execute { runCatching { sp.disconnect() } }
        spotifyIo.shutdown()
        logIo.shutdown() // lets the final play report go out
    }

    // ---- server link ----

    private fun enc(s: String) = URLEncoder.encode(s, "UTF-8").replace("+", "%20")

    /**
     * Opens the event feed again when nothing was heard for [silentMs]. After
     * the phone slept its socket is dead, but the read timeout doesn't count
     * the time asleep: for most of a minute the server wouldn't list this
     * device, and nothing could be played on it.
     */
    fun reconnectIfSilent(silentMs: Long) {
        val now = SystemClock.elapsedRealtime()
        if (!running || now - lastHeard < silentMs) return
        lastHeard = now // give the new connection its time
        Log.i(TAG, "event stream: silent, reconnecting")
        sseRetryNow.release()
        val stale = sseConn ?: return
        Thread({ runCatching { stale.disconnect() } }, "musiclib-sse-close").start() // no sockets on the main thread
    }

    private fun refreshCapabilities() {
        val res = runCatching { Http.request("$server/api/capabilities") }.getOrNull() ?: return
        if (res.status !in 200..299) return
        val caps = runCatching { JSONObject(res.text) }.getOrNull() ?: return
        val supported = caps.optBoolean("spotify_stream", false)
        capsFetched = true
        if (supported != edgeSpotifyStream) {
            edgeSpotifyStream = supported
            Log.i(TAG, "edge spotify_stream=$supported")
        }
    }

    private fun runSse() {
        var backoff = 1000L
        while (running) {
            try {
                if (!capsFetched) refreshCapabilities()
                val url = "$server/api/playback/events?device_id=${enc(deviceId)}&name=${enc("Android (native)")}&page=$pageId"
                val c = URL(url).openConnection() as HttpURLConnection
                c.setRequestProperty("Accept", "text/event-stream")
                c.connectTimeout = 10_000
                c.readTimeout = 40_000 // the server pings every 15 s
                sseConn = c
                val data = StringBuilder()
                c.inputStream.bufferedReader().useLines { lines ->
                    backoff = 1000L
                    sseRetryNow.drainPermits()
                    for (line in lines) {
                        if (!running) break
                        lastHeard = SystemClock.elapsedRealtime()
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
            val now = try { sseRetryNow.tryAcquire(backoff, TimeUnit.MILLISECONDS) } catch (_: InterruptedException) { return }
            backoff = if (now) 1000L else (backoff * 2).coerceAtMost(15_000)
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

    fun skipNext() = sendCommand("next")

    fun skipPrev() = sendCommand("prev")

    private fun sendCommand(type: String) {
        if (!running) return
        reconnectIfSilent(20_000)
        post("/api/playback/command", JSONObject().put("device_id", deviceId).put("type", type))
    }

    private fun updateQueueNav(prev: Boolean, next: Boolean) {
        if (hasPrev == prev && hasNext == next) return
        hasPrev = prev
        hasNext = next
        onQueueNavChanged(prev, next)
    }

    private fun report(fields: JSONObject) {
        fields.put("device_id", deviceId).put("track_seq", trackSeq).put("play_seq", playSeq)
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
        playSeq = s.optLong("play_seq")
        val active = s.optString("active_device") == deviceId
        val current = s.optJSONObject("current")
        if (!active || current == null) {
            updateQueueNav(false, false)
            if (mountedKey != null) {
                generation++
                mountedKey = null
                ready = false
                playLog.finish()
                loggedSeq = -1
                leaveSpotify(pause = true)
                leaveEdgeSpotify(pauseServer = true)
                sp.release()
                player.stop()
                player.clearMediaItems()
                releaseForeground()
            }
            holdAwake(false)
            return
        }
        updateQueueNav(s.optBoolean("has_prev"), s.optBoolean("has_next"))
        holdAwake(true)
        prefetchNext(s)
        val key = "${s.optLong("track_seq")}|${s.optString("source")}"
        if (key != mountedKey) {
            retries = 0
            spRestarts = 0
            mount(s, key, if (s.optLong("position_ms") > 1500) s.optLong("position_ms") else 0L)
            return
        }
        val seek = s.optLong("seek_seq")
        if (spotifyMode) {
            if (seek != lastSeekSeq) {
                lastSeekSeq = seek
                val target = s.optLong("position_ms")
                val pending = spotifyPending
                if (pending != null) {
                    spLastPos = target
                    spotifyPending = pending.first to target
                } else if (abs(spLastPos - target) > 1500) {
                    spLastPos = target
                    spotifyIo.execute { runCatching { sp.seek(target) } }
                }
            }
            val wantSp = s.optBoolean("playing")
            if (wantSp != lastSnapPlaying) {
                lastSnapPlaying = wantSp
                if (wantSp && spotifyPending != null) {
                    spRestarts = 0
                    restartSpotify("play")
                    return
                } else if (wantSp != spPlaying) {
                    if (wantSp) resumeSpotify() else spotifyIo.execute { runCatching { sp.pause() } }
                }
            }
            return
        }
        if (seek != lastSeekSeq) {
            lastSeekSeq = seek
            val target = s.optLong("position_ms")
            if (!ready) pendingSeek = target
            else if (edgeSpotify) {
                if (abs(exoPositionMs() - target) > 1500) {
                    reopenEdgeSpotify(target, lastSnapPlaying)
                }
            } else if (abs(player.currentPosition - target) > 1500) player.seekTo(target)
        }
        val want = s.optBoolean("playing")
        if (want != lastSnapPlaying) {
            lastSnapPlaying = want
            // While the next stream resolves, the player still holds the old item:
            // the wish is kept (play() applies it) but must not resume that.
            if (ready) {
                if (edgeSpotify) {
                    if (want && edgeSpotifyPaused) {
                        reopenEdgeSpotify(edgeSpotifyPausedPos, play = true)
                    } else if (!want && !edgeSpotifyPaused) {
                        edgeSpotifyPausedPos = exoPositionMs()
                        edgeSpotifyPaused = true
                        edgeSpotifySuppressPause = true
                        player.playWhenReady = false
                        edgeSpotifySuppressPause = false
                        post("/api/spotify/stream/pause", JSONObject())
                    } else if (want != player.playWhenReady) {
                        player.playWhenReady = want
                    }
                } else if (want != player.playWhenReady) {
                    player.playWhenReady = want
                }
            }
        }
        applyVolume(s)
    }

    private fun applyVolume(s: JSONObject) {
        if (spotifyMode) return
        // Hardware buttons own master loudness on Android; only the per-provider
        // balance scales ExoPlayer (default 100%, matching Spotify's output).
        val perProvider = s.optJSONObject("volume")?.optJSONObject("by_provider")?.optInt(provider, 100) ?: 100
        player.volume = perProvider.coerceIn(0, 100) / 100f
    }

    /** Candidate sources in order: the one the server picked, then the
     *  rest this device can play (like the page's `sourceFailed` walk). */
    private fun playableSources(entryId: Long): List<JSONObject> {
        sourcesCache[entryId]?.let { if (System.currentTimeMillis() - it.at < SOURCES_TTL_MS) return it.list }
        val res = Http.request("$server/api/entries/$entryId/playable-sources")
        val all = JSONObject(res.text).getJSONArray("sources")
        val list = (0 until all.length()).map { all.getJSONObject(it) }
            .filter {
                it.optString("provider") in Resolvers.supported ||
                    (it.optString("provider") == "spotify" && SpotifyController.trackId(it.optString("identifier")) != null)
            }
        if (sourcesCache.size > 40) sourcesCache.clear()
        sourcesCache[entryId] = SourcesEntry(System.currentTimeMillis(), list)
        return list
    }

    private fun candidates(entryId: Long, picked: String): List<JSONObject> {
        val list = playableSources(entryId)
        // The session's pick first, then this device's own provider order
        // (unknown providers last, ties keep the server's order).
        val order = providerOrder
        fun rank(p: String) = order.indexOf(p).let { if (it == -1) order.size else it }
        return list.sortedWith(
            compareBy<JSONObject>({ if (it.optString("identifier") == picked) 0 else 1 }, { rank(it.optString("provider")) }),
        )
    }

    // ---- prefetch ----

    /**
     * Main thread. Gets the next tracks ready while this one plays: their
     * sources and covers, and for the very next one the stream itself plus its
     * first bytes (so the player has audio the moment it opens it). Waits until
     * the current track is loaded, so it never competes with it for the network.
     * The same call refreshes what expired or what the queue changed.
     */
    private fun prefetchNext(s: JSONObject, force: Boolean = false) {
        if (!ready || s.optString("active_device") != deviceId) return
        val repeat = s.optString("repeat")
        val rows = s.optJSONArray("queue") ?: return
        if (repeat == "one" || rows.length() < 2) return
        val cur = (0 until rows.length()).firstOrNull { rows.getJSONObject(it).optBoolean("is_current") } ?: return
        val currentId = rows.getJSONObject(cur).optLong("entry_id")
        val ids = ArrayList<Long>()
        for (k in 1..LOOKAHEAD) {
            var i = cur + k
            if (i >= rows.length()) { if (repeat == "all") i %= rows.length() else break }
            val id = rows.getJSONObject(i).optLong("entry_id")
            if (id != currentId && id !in ids) ids.add(id)
        }
        if (ids.isEmpty()) return
        val key = ids.joinToString(",")
        if (!force && key == prefetchKey) return
        if (prefetchBusy || prefetchIo.isShutdown) return
        prefetchKey = key
        prefetchBusy = true
        prefetchIo.execute {
            try { prefetch(ids) } catch (e: Exception) { Log.w(TAG, "prefetch: ${e.message}") }
            main.post {
                prefetchBusy = false
                // The queue may have moved while this ran.
                if (running) lastSnapshot?.let { prefetchNext(it) }
            }
        }
    }

    private fun prefetch(ids: List<Long>) {
        ids.forEachIndexed { n, id ->
            if (!running) return
            val first = runCatching { candidates(id, "").firstOrNull() }.getOrNull()
            if (n == 0 && first != null) {
                val spotify = first.optString("provider") == "spotify"
                if (spotify && useEdgeSpotify()) {
                    // Edge streams Spotify directly over HTTP; no App Remote needed.
                    main.post { if (running && !spotifyMode) sp.release() }
                } else {
                    // Connected ahead of time too, but not for a queue that sits paused.
                    main.post { if (running && !spotifyMode) { if (spotify && lastSnapPlaying) sp.hold() else sp.release() } }
                    if (spotify) {
                        // Token and device ahead of time, so the start is just the play call.
                        spotifyIo.execute { runCatching { sp.warm() } }
                    } else {
                        prefetchStream(first)
                    }
                }
            }
            if (!coverCache.containsKey(id)) {
                runCatching { Http.bytes("$server/api/entries/$id/cover") }.getOrNull()?.let {
                    if (coverCache.size > 8) coverCache.clear()
                    coverCache[id] = it
                }
            }
        }
    }

    private fun prefetchStream(src: JSONObject) {
        val old = streamCache[streamKey(src)]
        if (old != null && old.future.isCompletedExceptionally && System.currentTimeMillis() - old.at < STREAM_FAIL_RETRY_MS) return
        val stream = try { streamFor(src) } catch (e: Exception) {
            Log.w(TAG, "prefetch ${src.optString("provider")}: ${e.message}")
            return
        }
        warm(stream)
    }

    /** Reads the first bytes of a stream into the cache the player reads through. */
    private fun warm(stream: Stream) {
        val cache = prefetchCache ?: return
        if (stream.hls || !warmed.add(stream.url)) return
        try {
            val upstream = DefaultHttpDataSource.Factory().setAllowCrossProtocolRedirects(true)
                .setDefaultRequestProperties(stream.headers)
            val ds = CacheDataSource.Factory().setCache(cache).setUpstreamDataSourceFactory(upstream).createDataSource()
            CacheWriter(ds, DataSpec.Builder().setUri(stream.url).setPosition(0).setLength(WARM_BYTES).build(), null, null).cache()
        } catch (e: Exception) {
            warmed.remove(stream.url)
            Log.w(TAG, "prefetch bytes: ${e.message}")
        }
    }

    private fun streamKey(src: JSONObject) = "${src.optString("provider")}|${src.optString("identifier")}"

    /** The stream for a source: the prefetched one while it is fresh (or the
     *  lookup already under way), else a new lookup. Blocking. */
    private fun streamFor(src: JSONObject, fresh: Boolean = false): Stream {
        val key = streamKey(src)
        val provider = src.optString("provider")
        var created = false
        val entry = synchronized(streamCache) {
            val old = streamCache[key]
            if (!fresh && old != null && !old.future.isCompletedExceptionally &&
                System.currentTimeMillis() - old.at < streamTtlMs(provider)
            ) old
            else StreamEntry(System.currentTimeMillis(), CompletableFuture()).also { streamCache[key] = it; created = true }
        }
        // Only the thread that made the entry looks the stream up; others wait on it.
        if (created) {
            try {
                entry.future.complete(Resolvers.resolve(provider, src.optString("identifier"), src.optString("embed_url")))
            } catch (e: Throwable) {
                entry.future.completeExceptionally(e)
            }
        }
        return try {
            entry.future.get(45, java.util.concurrent.TimeUnit.SECONDS)
        } catch (e: ExecutionException) {
            throw (e.cause as? Exception) ?: e
        }
    }

    /** [restart]: the same track again because the Spotify app died. When that
     *  can't be brought back and nothing else plays, pause instead of skipping.
     *  [skipEdgeSpotify]: bypass edge Spotify streaming for this mount so Spotify
     *  falls back to App Remote (and if that fails, the next provider). */
    private fun mount(s: JSONObject, key: String, startAt: Long, restart: Boolean = false, skipEdgeSpotify: Boolean = false) {
        if (!running || mountIo.isShutdown) return // a snapshot that was already queued when the device stopped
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
        val wasEdgeSpotify = edgeSpotify
        leaveSpotify(pause = true)
        leaveEdgeSpotify(pauseServer = false)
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
        val coverFetch = mountIo.submit<ByteArray?> { coverCache[entryId] ?: Http.bytes("$server/api/entries/$entryId/cover") }
        val autoplay = s.optBoolean("playing")
        mountIo.execute {
            if (!capsFetched) refreshCapabilities()
            var failure = "no playable source"
            val sources = runCatching { candidates(entryId, picked) }.getOrElse { failure = "sources: ${it.message}"; emptyList() }
            mark("sources")
            var unreachable: JSONObject? = null // the Spotify source whose app doesn't answer
            for (src in sources) {
                // Another track or source took over (or the device was left): this
                // mount is stale and must not start anything.
                if (gen != generation) return@execute
                try {
                    if (src.optString("provider") == "spotify") {
                        val id = SpotifyController.trackId(src.optString("identifier"))!!
                        if (!skipEdgeSpotify && useEdgeSpotify()) {
                            mark("edge-spotify")
                            Log.i(TAG, "entry $entryId: spotify via edge stream ($id)")
                            main.post { if (gen == generation) playEdgeSpotify(s, src, id, startAt, autoplay, title, artist, coverOf(coverFetch)) }
                            return@execute
                        }
                        if (wasEdgeSpotify) post("/api/spotify/stream/pause", JSONObject())
                        // Spotify has no "load paused": a paused session starts it on play.
                        // Same queue as the pause above, so a late pause can't hit the new track.
                        var playedId = id
                        var playedSrc = src
                        if (autoplay) {
                            if (gen != generation) return@execute
                            try { spotifyIo.submit { sp.play(id, startAt, restart) }.get() }
                            catch (e: java.util.concurrent.ExecutionException) { throw e.cause ?: e }
                            // Accepted is not started: an unavailable track just doesn't play.
                            // The next source is tried then. Spotify may play another id of
                            // the same recording (the entry's other Spotify sources): that
                            // is the one the poll and the source switcher must follow.
                            val siblings = sources.mapNotNull { SpotifyController.trackId(it.optString("identifier")) }.toSet()
                            val actual = try { spotifyIo.submit<String?> { sp.confirmPlaying(id, siblings) }.get() }
                                catch (e: java.util.concurrent.ExecutionException) { throw e.cause ?: e }
                                ?: throw SpotifyException("Spotify did not start $id (unavailable?)")
                            if (actual != id) {
                                Log.i(TAG, "entry $entryId: spotify plays $actual instead of $id")
                                playedId = actual
                                playedSrc = sources.firstOrNull { SpotifyController.trackId(it.optString("identifier")) == actual } ?: src
                            }
                        }
                        if (gen != generation) {
                            // Spotify started for a mount that was replaced meanwhile: nobody
                            // is watching it, so silence it (unless a newer Spotify track
                            // already runs: that one's own play replaced this).
                            main.post { if (!spotifyMode && gen != generation) spotifyIo.execute { runCatching { sp.pause() } } }
                            return@execute
                        }
                        mark("spotify-started")
                        Log.i(TAG, "entry $entryId: spotify started")
                        main.post { firstSound() }
                        main.post { if (gen == generation) playSpotify(s, playedSrc, playedId, startAt, autoplay, title, artist, coverOf(coverFetch)) }
                        return@execute
                    }
                    val stream = streamFor(src)
                    if (gen != generation) return@execute
                    if (wasEdgeSpotify) post("/api/spotify/stream/pause", JSONObject())
                    mark("resolved(${src.optString("provider")})")
                    Log.i(TAG, "entry $entryId: ${src.optString("provider")} resolved")
                    main.post { if (gen == generation) play(s, src, stream, startAt, autoplay, title, artist, coverOf(coverFetch)) }
                    return@execute
                } catch (e: Exception) {
                    failure = e.message ?: failure
                    if (restart && unreachable == null && src.optString("provider") == "spotify" && !sp.connected) unreachable = src
                    Log.w(TAG, "entry $entryId: ${src.optString("provider")} failed: $failure")
                }
            }
            unreachable?.let { src ->
                Log.w(TAG, "entry $entryId: pausing, the Spotify app can't be reached ($failure)")
                val id = SpotifyController.trackId(src.optString("identifier"))!!
                main.post {
                    if (gen != generation) return@post
                    lastSnapPlaying = false
                    playSpotify(s, src, id, startAt, false, title, artist, coverOf(coverFetch))
                }
                return@execute
            }
            Log.w(TAG, "entry $entryId: skipping ($failure)")
            if (wasEdgeSpotify) post("/api/spotify/stream/pause", JSONObject())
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
        sp.release() // unless the next track is a Spotify one: the prefetch keeps it
        lastSnapshot?.let { prefetchNext(it) }
        // What this device actually plays: the source switcher marks it.
        report(
            JSONObject().put("playing", lastSnapPlaying).put("position_ms", from).put(
                "mounted",
                JSONObject().put("provider", provider).put("identifier", src.optString("identifier"))
                    .put("controllable", true)
                    .put("global_volume", false)
                    .put("player_volume", true)
                    .put("artist", stream.author ?: JSONObject.NULL),
            ),
        )
    }

    // ---- Spotify via edge audio stream (ExoPlayer plays Ogg/Opus from Soloist) ----

    private fun edgeSpotifyItem(trackId: String, posMs: Long, title: String, artist: String, art: ByteArray?): MediaItem {
        val q = edgeSpotifyQuality
        val url = "$server/api/spotify/stream?track=${enc(trackId)}&pos_ms=$posMs&quality=${enc(q)}&sid=${++edgeSpotifySid}"
        val mime = if (q == "flac") MimeTypes.AUDIO_FLAC else MimeTypes.AUDIO_OGG
        return MediaItem.Builder()
            .setUri(url)
            .setMimeType(mime)
            .setMediaMetadata(
                MediaMetadata.Builder().setTitle(title).setArtist(artist.ifEmpty { null })
                    .apply { if (art != null) setArtworkData(art, MediaMetadata.PICTURE_TYPE_FRONT_COVER) }
                    .build(),
            )
            .build()
    }

    private fun playEdgeSpotify(
        s: JSONObject,
        src: JSONObject,
        id: String,
        startAt: Long,
        autoplay: Boolean,
        title: String,
        artist: String,
        art: ByteArray?,
    ) {
        cover = art
        provider = "spotify"
        playLog.sourceChanged()
        sp.release()
        val from = pendingSeek ?: startAt
        pendingSeek = null
        edgeSpotify = true
        edgeSpotifyTrackId = id
        edgeSpotifySrc = src
        edgeSpotifyStartMs = from
        edgeSpotifyDurationMs = 0L
        edgeSpotifyPlayedOnce = false
        edgeSpotifyTitle = title
        edgeSpotifyArtist = artist
        edgeSpotifyArt = art
        val wantPlay = lastSnapPlaying && autoplay
        edgeSpotifyPaused = !wantPlay
        edgeSpotifyPausedPos = from
        dataSource.setDefaultRequestProperties(emptyMap())
        if (wantPlay) {
            val item = edgeSpotifyItem(id, from, title, artist, art)
            edgeSpotifySuppressPause = true
            player.setMediaItem(item)
            player.prepare()
            applyVolume(lastSnapshot ?: s)
            player.playWhenReady = true
            edgeSpotifySuppressPause = false
        } else {
            // Mounted while paused: don't open a live stream until the user hits play.
            post("/api/spotify/stream/pause", JSONObject())
            edgeSpotifySuppressPause = true
            player.playWhenReady = false
            edgeSpotifySuppressPause = false
        }
        ready = true
        failStreak = 0
        lastSnapshot?.let { prefetchNext(it) }
        report(
            JSONObject().put("playing", wantPlay).put("position_ms", from).put(
                "mounted",
                JSONObject().put("provider", "spotify").put("identifier", src.optString("identifier"))
                    .put("controllable", true)
                    .put("global_volume", false)
                    .put("player_volume", true)
                    .put("artist", JSONObject.NULL),
            ),
        )
    }

    private fun reopenEdgeSpotify(posMs: Long, play: Boolean) {
        val id = edgeSpotifyTrackId ?: return
        val clamped = posMs.coerceAtLeast(0L)
        edgeSpotifyStartMs = clamped
        edgeSpotifyPausedPos = clamped
        edgeSpotifyPaused = !play
        if (!play) {
            edgeSpotifySuppressPause = true
            player.playWhenReady = false
            edgeSpotifySuppressPause = false
            post("/api/spotify/stream/pause", JSONObject())
            report(JSONObject().put("playing", false).put("position_ms", clamped))
            return
        }
        val item = edgeSpotifyItem(id, clamped, edgeSpotifyTitle, edgeSpotifyArtist, edgeSpotifyArt)
        dataSource.setDefaultRequestProperties(emptyMap())
        edgeSpotifySuppressPause = true
        player.setMediaItem(item)
        player.prepare()
        lastSnapshot?.let { applyVolume(it) }
        player.playWhenReady = true
        edgeSpotifySuppressPause = false
        report(JSONObject().put("playing", true).put("position_ms", clamped))
    }

    private fun leaveEdgeSpotify(pauseServer: Boolean) {
        if (!edgeSpotify) return
        edgeSpotify = false
        edgeSpotifyTrackId = null
        edgeSpotifySrc = null
        edgeSpotifyPaused = false
        edgeSpotifyPausedPos = 0L
        edgeSpotifyStartMs = 0L
        edgeSpotifyDurationMs = 0L
        edgeSpotifyPlayedOnce = false
        edgeSpotifyArt = null
        if (pauseServer) post("/api/spotify/stream/pause", JSONObject())
    }

    // ---- Spotify: played by the Spotify app, started and watched from here ----

    private fun playSpotify(s: JSONObject, src: JSONObject, id: String, startAt: Long, autoplay: Boolean, title: String, artist: String, art: ByteArray?) {
        cover = art
        provider = "spotify"
        sp.hold()
        playLog.sourceChanged()
        player.pause()
        spotifyMode = true
        spotifyTrack = id
        spotifyPending = if (autoplay) null else id to startAt
        spPlaying = autoplay && lastSnapPlaying
        spLocalOurs = false
        spLastPos = startAt
        spLastDur = 0
        spPolls = 0
        spSeenPlaying = false
        spNulls = 0
        spIdle = 0
        spAtEndSince = 0L
        spTitle = title
        spArtist = artist
        ready = true
        failStreak = 0
        lastSnapshot?.let { prefetchNext(it) }
        spotifyForeground(title to artist)
        player.stop()
        player.clearMediaItems()
        report(
            // What the session wants by now: a stale value would come back as a command.
            JSONObject().put("playing", lastSnapPlaying).put("position_ms", startAt).put(
                "mounted",
                JSONObject().put("provider", "spotify").put("identifier", src.optString("identifier"))
                    .put("controllable", true)
                    .put("global_volume", false)
                    .put("player_volume", false)
                    .put("artist", JSONObject.NULL),
            ),
        )
        main.removeCallbacks(spotifyPoll)
        main.postDelayed(spotifyPoll, 2000)
        // What the session asked for while this was starting (waking the Spotify
        // app takes seconds).
        pendingSeek?.let { at ->
            pendingSeek = null
            spLastPos = at
            if (autoplay) spotifyIo.execute { runCatching { sp.seek(at) } } else spotifyPending = id to at
        }
        if (autoplay && !lastSnapPlaying) spotifyIo.execute { runCatching { sp.pause() } }
        else if (!autoplay && lastSnapPlaying) restartSpotify("play")
    }

    private val spotifyPoll = object : Runnable {
        override fun run() {
            if (!spotifyMode || !running) return
            pollSpotify()
            // Paused and connected: Spotify tells us when that changes.
            main.postDelayed(this, if (!spPlaying && sp.connected) 10_000 else 2000)
        }
    }

    private val spotifyPollNow = Runnable { pollSpotify() }

    /** Spotify says something changed (several times per change, hence the wait). */
    private fun pollSpotifySoon() {
        if (!running || !spotifyMode) return
        main.removeCallbacks(spotifyPollNow)
        main.postDelayed(spotifyPollNow, 200)
    }

    private fun pollSpotify() {
        val want = spotifyTrack ?: return
        if (!running || !spotifyMode || spotifyPending != null) return
        spotifyIo.execute {
            // The app next door knows best. The Web API is asked when it isn't
            // connected, or has only ever named another track: only that one says
            // whether the track is a regional equivalent of ours.
            val local = sp.localState()
            if (local?.trackId == want && spotifyTrack == want) spLocalOurs = true
            var st = local?.takeIf { it.trackId == want || (spLocalOurs && it.trackId != null) }
            var idle = false
            if (st == null) runCatching { sp.state() }.onSuccess { st = it; idle = it == null }
            val state = st
            main.post { if (running && spotifyTrack == want) onSpotifyState(state, idle) }
        }
    }

    /** [idle]: Spotify answered that nothing plays (a null [st] alone may be a network error). */
    private fun onSpotifyState(st: SpotifyState?, idle: Boolean) {
        val id = spotifyTrack ?: return
        if (spPolls++ % 5 == 0) {
            Log.d("MLSP", "poll want=$id got=${st?.trackId} linked=${st?.linkedFromId} playing=${st?.playing} pos=${st?.positionMs} dur=${st?.durationMs} ours-pos=$spLastPos pending=${spotifyPending != null} seen=$spSeenPlaying remote=${sp.connected}")
        }
        if (!spotifyMode || spotifyPending != null) return
        spIdle = if (idle) spIdle + 1 else 0
        if (st == null) {
            // Nothing plays on the account any more: a track that was within
            // seconds of its end has finished (a few misses in a row, so a
            // network blip mid-track doesn't skip it).
            val nearEnd = spLastDur > 0 && spLastPos >= spLastDur - 10_000
            if (spPlaying && spSeenPlaying && nearEnd && ++spNulls >= 3) endSpotifyTrack()
            // Mid-track the Spotify app is gone, without App Remote to say so.
            else if (spPlaying && !nearEnd && spIdle >= 4) spotifyLost("nothing plays")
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
        if (!atEnd) spAtEndSince = 0L else if (spAtEndSince == 0L) spAtEndSince = SystemClock.elapsedRealtime()
        val stuckAtEnd = atEnd && SystemClock.elapsedRealtime() - spAtEndSince >= 1500
        val finished = spPlaying && played &&
            ((ours && !st.playing && st.positionMs < 1500) || (!ours && st.trackId != null) || stuckAtEnd)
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

    /** Resumes, and checks that it plays: a Spotify app that was restarted
     *  meanwhile accepts the command but has no track loaded any more. */
    private fun resumeSpotify() {
        val id = spotifyTrack ?: return
        val gen = generation
        spotifyIo.execute {
            val ok = runCatching { sp.resume(); sp.confirmPlaying(id, webTries = 3) != null }
                .onFailure { Log.w(TAG, "spotify resume: ${it.message}") }.getOrDefault(false)
            main.post {
                if (!running || gen != generation || !spotifyMode) return@post
                if (ok) pollSpotifySoon()
                else if (lastSnapPlaying && spotifyPending == null) { spRestarts = 0; restartSpotify("resume failed") }
            }
        }
    }

    /** The Spotify app died. Playing: start the track again where it was. Paused:
     *  remember the position, and start it there on play. */
    private fun spotifyLost(why: String) {
        if (!running || !spotifyMode || spotifyPending != null || endedReported) return
        val id = spotifyTrack ?: return
        playLog.pause()
        if (lastSnapPlaying && spRestarts++ < 2) {
            restartSpotify(why)
            return
        }
        Log.i(TAG, "spotify: $why, paused at $spLastPos")
        spotifyPending = id to spLastPos
        if (spPlaying) {
            spPlaying = false
            lastSnapPlaying = false
            report(JSONObject().put("playing", false).put("position_ms", spLastPos))
        }
    }

    /** Mounts the current track again at its position: that wakes the Spotify app,
     *  checks that it plays, and falls back to the entry's next source. */
    private fun restartSpotify(why: String) {
        val s = lastSnapshot ?: return
        val key = mountedKey ?: return
        val at = spLastPos
        Log.i(TAG, "spotify: starting again at $at ($why)")
        leaveSpotify(pause = false) // nothing there to pause
        mount(JSONObject(s.toString()).put("playing", true), key, at, restart = true)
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
        main.removeCallbacks(spotifyPollNow)
        if (pause) spotifyIo.execute { runCatching { sp.pause() } }
        spotifyForeground(null)
    }

    /** A stream failed mid-track: expired URL (403/410) or a network blip.
     *  Resolve afresh and resume where it stopped, twice; then skip. */
    private fun recover(error: PlaybackException) {
        val s = lastSnapshot ?: return
        val key = mountedKey ?: return
        if (edgeSpotify) {
            if (edgeSpotifyPaused) return
            val httpErr = findHttpStatus(error)
            // Server error before audio ever started (Soloist down/expired,
            // PulseAudio failed, unavailable track): fall back to App Remote
            // (which itself falls through to the entry's other providers).
            if (!edgeSpotifyPlayedOnce && httpErr != null && httpErr in 400..599) {
                Log.w(TAG, "edge spotify failed with HTTP $httpErr on start; falling back to App Remote")
                mount(JSONObject(s.toString()).put("playing", lastSnapPlaying), key, edgeSpotifyStartMs, skipEdgeSpotify = true)
                return
            }
            val resumeAt = exoPositionMs()
            val gen = generation
            val attempt = retries++
            if (attempt < 3) {
                val delayMs = 1000L shl attempt // 1s, 2s, 4s (covers 5G <-> work Wi-Fi handoff)
                Log.w(TAG, "edge spotify stream error (${error.message}); retrying in ${delayMs}ms at ${resumeAt}ms")
                main.postDelayed(
                    {
                        if (running && gen == generation && edgeSpotify && !edgeSpotifyPaused) {
                            reopenEdgeSpotify(resumeAt, play = true)
                        }
                    },
                    delayMs,
                )
            } else {
                Log.w(TAG, "edge spotify retries exhausted; falling back to App Remote")
                mount(JSONObject(s.toString()).put("playing", lastSnapPlaying), key, resumeAt, skipEdgeSpotify = true)
            }
            return
        }
        // The stream we had is what failed (an expired URL, say): look it up afresh.
        streamCache.clear()
        warmed.clear()
        if (retries++ < 2) {
            mount(JSONObject(s.toString()).put("playing", player.playWhenReady), key, player.currentPosition)
        } else if (!endedReported) {
            endedReported = true
            report(JSONObject().put("ended", true))
        }
    }

    private fun findHttpStatus(error: Throwable?): Int? {
        var cur = error
        while (cur != null) {
            if (cur is HttpDataSource.InvalidResponseCodeException) return cur.responseCode
            cur = cur.cause
        }
        return null
    }
}
