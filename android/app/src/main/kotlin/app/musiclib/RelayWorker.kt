package app.musiclib

import android.util.Base64
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.Executors

/**
 * Makes YouTube requests for the server's ytmusicapi helper (see
 * docs/plan-yt-relay.md): the helper builds a request, the server's broker
 * sends it here over a stream, this makes it from the phone's own address and
 * posts the answer back. Nothing is kept: no cookies, no cache.
 *
 * The allowlist in [allowed] is what keeps this from being an open proxy for
 * whoever controls the server: only `https` URLs on `youtube.com` and its
 * subdomains are fetched.
 */
class RelayWorker(server: String, private val deviceId: String) {
    private val server = server.trimEnd('/')

    @Volatile private var running = false
    private var stream: Thread? = null
    // The broker sends a phone one job at a time; the stream thread only reads.
    private val jobs = Executors.newSingleThreadExecutor()

    fun start() {
        if (running) return
        running = true
        stream = Thread({ runStream() }, "musiclib-relay").also { it.isDaemon = true; it.start() }
    }

    fun stop() {
        running = false
        stream?.interrupt()
        jobs.shutdownNow()
    }

    private fun runStream() {
        var backoff = 1000L
        while (running) {
            try {
                val id = URLEncoder.encode(deviceId, "UTF-8")
                val c = URL("$server/api/relay/events?device_id=$id").openConnection() as HttpURLConnection
                c.setRequestProperty("Accept", "text/event-stream")
                c.connectTimeout = 10_000
                c.readTimeout = 40_000 // the broker pings every 15 s
                val data = StringBuilder()
                c.inputStream.bufferedReader().useLines { lines ->
                    backoff = 1000L
                    for (line in lines) {
                        if (!running) break
                        if (line.startsWith("data:")) data.append(line.removePrefix("data:").trimStart())
                        else if (line.isEmpty() && data.isNotEmpty()) {
                            val text = data.toString()
                            data.setLength(0)
                            runCatching { JSONObject(text) }.getOrNull()?.let { job ->
                                if (!jobs.isShutdown) jobs.execute { handle(job) }
                            }
                        }
                    }
                }
            } catch (e: IOException) {
                // A server without a relay answers 404 or 409: back off further then.
                Log.w(TAG, "relay stream: ${e.javaClass.simpleName}: ${e.message}")
            }
            if (!running) return
            try { Thread.sleep(backoff) } catch (_: InterruptedException) { return }
            backoff = (backoff * 2).coerceAtMost(60_000)
        }
    }

    private fun handle(job: JSONObject) {
        val id = job.optString("id")
        val report = try {
            JSONObject().put("id", id).also { fill(it, job) }
        } catch (e: Exception) {
            Log.w(TAG, "relay job $id: ${e.javaClass.simpleName}: ${e.message}")
            JSONObject().put("id", id).put("error", "${e.javaClass.simpleName}: ${e.message}")
        }
        // A job that timed out meanwhile gets a 404 here: nothing to do about it.
        runCatching {
            Http.request("$server/api/relay/result", "POST", mapOf("Content-Type" to "application/json"), report.toString())
        }.onFailure { Log.w(TAG, "relay result $id: ${it.message}") }
    }

    /** Makes the job's request into [report]: `status`, `headers`, `body_b64`. */
    private fun fill(report: JSONObject, job: JSONObject) {
        val method = job.optString("method").uppercase()
        val url = job.optString("url")
        if (method !in METHODS || !allowed(url)) {
            // The helper sees a plain refusal.
            Log.w(TAG, "relay refused $method $url")
            report.put("status", 403).put("headers", JSONArray()).put("body_b64", "")
            return
        }
        val body = Base64.decode(job.optString("body_b64"), Base64.DEFAULT)
        val c = URL(url).openConnection() as HttpURLConnection
        try {
            c.requestMethod = method
            c.instanceFollowRedirects = false
            c.useCaches = false
            c.connectTimeout = TIMEOUT_MS
            c.readTimeout = TIMEOUT_MS
            val headers = job.optJSONArray("headers") ?: JSONArray()
            for (i in 0 until headers.length()) {
                val pair = headers.getJSONArray(i)
                val name = pair.getString(0)
                // Our own: asking for gzip ourselves is what makes the
                // connection unzip the answer for us.
                if (name.lowercase() in OWN_HEADERS) continue
                c.addRequestProperty(name, pair.getString(1))
            }
            if (body.isNotEmpty()) {
                c.doOutput = true
                c.outputStream.use { it.write(body) }
            }
            val status = c.responseCode
            val stream = if (status >= 400) c.errorStream else c.inputStream
            val bytes = stream?.use { it.readNBytes(MAX_BODY + 1) } ?: ByteArray(0)
            if (bytes.size > MAX_BODY) {
                report.put("error", "the response is over ${MAX_BODY / (1 shl 20)} MiB")
                return
            }
            val out = JSONArray()
            for ((name, values) in c.headerFields) {
                if (name == null || name.lowercase() in DROPPED_HEADERS) continue
                values.forEach { out.put(JSONArray().put(name).put(it)) }
            }
            report.put("status", status).put("headers", out)
                .put("body_b64", Base64.encodeToString(bytes, Base64.NO_WRAP))
        } finally {
            c.disconnect()
        }
    }

    companion object {
        private const val TAG = "musiclib-relay"
        private const val TIMEOUT_MS = 20_000
        private const val MAX_BODY = 4 shl 20
        private val METHODS = setOf("GET", "POST")
        private val OWN_HEADERS = setOf("accept-encoding", "host", "content-length", "connection")
        // The body arrives decoded, so these would misdescribe it.
        private val DROPPED_HEADERS = setOf("content-encoding", "content-length", "transfer-encoding")

        /** Whether [url] is `https` on `youtube.com` or one of its subdomains. */
        fun allowed(url: String): Boolean {
            val uri = try { URI(url) } catch (_: Exception) { return false }
            if (uri.scheme != "https" || uri.rawUserInfo != null) return false
            if (uri.port != -1 && uri.port != 443) return false
            val host = uri.host?.lowercase()?.trimEnd('.') ?: return false
            return host == "youtube.com" || host.endsWith(".youtube.com")
        }
    }
}
