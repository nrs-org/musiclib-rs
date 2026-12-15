package app.musiclib

import java.net.HttpURLConnection
import java.net.URL

/** `headers` has lower-case names; a name can repeat (Set-Cookie). */
data class HttpResult(val status: Int, val headers: Map<String, List<String>>, val text: String)

/** Blocking HTTP for background threads: the resolvers and the server calls. */
object Http {
    /** A small binary body (cover art); null on any failure or past [maxBytes]. */
    fun bytes(url: String, timeoutMs: Int = 8_000, maxBytes: Int = 4_000_000): ByteArray? {
        val c = URL(url).openConnection() as HttpURLConnection
        return try {
            c.connectTimeout = timeoutMs
            c.readTimeout = timeoutMs
            if (c.responseCode != 200) null
            else c.inputStream.use { it.readNBytes(maxBytes + 1) }.takeIf { it.size <= maxBytes }
        } catch (_: Exception) {
            null
        } finally {
            c.disconnect()
        }
    }

    fun request(
        url: String,
        method: String = "GET",
        headers: Map<String, String> = emptyMap(),
        body: String? = null,
        timeoutMs: Int = 15_000,
    ): HttpResult {
        val c = URL(url).openConnection() as HttpURLConnection
        try {
            c.requestMethod = method
            c.connectTimeout = timeoutMs
            c.readTimeout = timeoutMs
            headers.forEach { (k, v) -> c.setRequestProperty(k, v) }
            if (body != null) {
                c.doOutput = true
                c.outputStream.use { it.write(body.toByteArray()) }
            }
            val status = c.responseCode
            val stream = if (status >= 400) c.errorStream else c.inputStream
            val text = stream?.bufferedReader()?.use { it.readText() } ?: ""
            val hdrs = c.headerFields.filterKeys { it != null }.mapKeys { it.key.lowercase() }
            return HttpResult(status, hdrs, text)
        } finally {
            // No disconnect(): the body is read and closed above, so the
            // connection goes back to the pool and the next request to the
            // same host (the server, Spotify's API) skips the TCP and TLS
            // handshakes, a few round trips on a slow link.
        }
    }
}
