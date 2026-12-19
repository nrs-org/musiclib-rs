package app.musiclib

import android.os.Handler
import android.os.SystemClock
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.RejectedExecutionException

/**
 * The play log of this device: a port of js/playlog.js, which the page ran
 * only on the device that plays. Each track start is a `POST /api/plays`, then
 * how much was really heard goes to `POST /api/plays/{id}` (history, scrobbles,
 * YouTube watch time and the shuffle cooldown all come from the server's copy).
 * Listening is measured against the wall clock: a position advance that keeps
 * pace counts, a seek or a pause doesn't.
 *
 * Main thread only; the network runs on [io] and results hop back via [main].
 */
class PlayLog(
    private val server: String,
    private val io: ExecutorService,
    private val main: Handler,
) {
    private class Play(val entryId: Long) {
        val reporter = "${System.currentTimeMillis().toString(36)}-${UUID.randomUUID().toString().take(8)}"
        var playId: String? = null
        var listened = 0.0
        var base = 0.0
        var reported = 0.0
        var lastPos: Double? = null
        var lastAt = 0.0
        var segments = mutableListOf<Pair<Double, Double>>()
        var segStart: Double? = null
        var finished = false
        var sentFinal = false
    }

    private var cur: Play? = null

    private fun now() = SystemClock.elapsedRealtime() / 1000.0
    private fun round(s: Double) = Math.round(s * 10) / 10.0

    /** `youtubeList`: the YouTube playlist the track was queued from, or null. */
    fun start(entryId: Long, sessionKey: String?, youtubeList: JSONObject?) {
        finish()
        val play = Play(entryId)
        cur = play
        val body = JSONObject().put("entry_id", entryId)
        if (!sessionKey.isNullOrEmpty()) body.put("session_key", sessionKey)
        if (youtubeList != null) body.put("youtube_list", youtubeList)
        submit {
            val res = runCatching {
                Http.request("$server/api/plays", "POST", mapOf("Content-Type" to "application/json"), body.toString())
            }.getOrNull()
            val json = res?.takeIf { it.status in 200..299 }?.let { runCatching { JSONObject(it.text) }.getOrNull() }
            if (json != null) main.post {
                play.playId = json.get("play_id").toString()
                play.base = json.optDouble("listened_seconds", 0.0)
                // Heard before the id arrived, or already replaced: report now.
                if (play.finished) report(play, true)
                else if (play.listened - play.reported >= REPORT_EVERY_S) report(play, false)
            }
        }
    }

    /** Ends the stretch being heard, if any. */
    private fun cut(play: Play) {
        val from = play.segStart
        val to = play.lastPos
        if (from != null && to != null && to > from) play.segments.add(from to to)
        play.segStart = null
    }

    /** A pause: the heard stretch ends. */
    fun pause() {
        cur?.let { cut(it) }
    }

    /** Fed with the position (seconds) while playing. */
    fun progress(position: Double) {
        val play = cur ?: return
        if (!position.isFinite()) return
        val t = now()
        val last = play.lastPos
        if (last != null) {
            val step = position - last
            val wall = t - play.lastAt
            if (step > 0 && step <= wall * 1.5 + 1) {
                play.listened += step
                if (play.segStart == null) play.segStart = last
            } else if (step != 0.0 || play.segStart != null) {
                cut(play)
            }
        }
        play.lastPos = position
        play.lastAt = t
        if (play.listened - play.reported >= REPORT_EVERY_S) report(play, false)
    }

    /** A different source of the same track was loaded: its position starts over. */
    fun sourceChanged() {
        val play = cur ?: return
        cut(play)
        play.lastPos = null
    }

    fun finish() {
        val play = cur ?: return
        cut(play)
        play.finished = true
        report(play, true)
        cur = null
    }

    /** The device may be stopped (executor shut down) while a reply is still on its way to the main thread. */
    private fun submit(task: () -> Unit) {
        try {
            io.execute(task)
        } catch (_: RejectedExecutionException) {
        }
    }

    private fun report(play: Play, final: Boolean) {
        val id = play.playId ?: return
        if ((play.listened <= play.reported && !final) || play.sentFinal) return
        val segs = play.segments
        play.segments = mutableListOf()
        // An open stretch is reported up to here and carries on from here.
        val open = play.segStart
        val pos = play.lastPos
        val all = segs.toMutableList()
        if (open != null && pos != null && pos > open) {
            all.add(open to pos)
            play.segStart = pos
        }
        val body = JSONObject()
            .put("listened_seconds", round(play.listened))
            .put("reporter", play.reporter)
            .put("segments", JSONArray(all.map { JSONArray().put(round(it.first)).put(round(it.second)) }))
        if (pos != null) body.put("position", round(pos))
        if (final) body.put("final", true)
        val previous = play.reported
        play.reported = play.listened
        if (final) play.sentFinal = true
        submit {
            val ok = runCatching {
                Http.request("$server/api/plays/$id", "POST", mapOf("Content-Type" to "application/json"), body.toString())
                    .status in 200..299
            }.getOrDefault(false)
            if (!ok) main.post {
                play.reported = previous
                play.segments.addAll(0, all)
                play.sentFinal = false
            }
        }
    }

    private companion object {
        const val REPORT_EVERY_S = 30.0
    }
}
