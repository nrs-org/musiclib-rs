package app.musiclib

import java.net.HttpURLConnection
import java.net.URL

/** `headers` has lower-case names; a name can repeat (Set-Cookie). */
data class HttpResult(val status: Int, val headers: Map<String, List<String>>, val text: String)

/** Blocking HTTP for background threads: the resolvers and the server calls. */
object Http {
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
            c.disconnect()
        }
    }
}
