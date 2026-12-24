package app.musiclib

import okhttp3.Credentials
import okhttp3.OkHttpClient
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.ProxySelector
import java.net.SocketAddress
import java.net.URI
import java.util.concurrent.TimeUnit

/**
 * The client for the edge's live Spotify stream. Every seek drops that stream
 * and opens another. HttpURLConnection only speaks HTTP/1.1, where dropping a
 * response midway closes its connection, so each seek paid for new TCP and TLS
 * handshakes (100 ms on a good link, 500 ms on a bad one). HTTP/2 cancels just
 * the stream, and the next one starts on the same connection.
 */
object EdgeHttp {
    val client: OkHttpClient by lazy {
        OkHttpClient.Builder()
            // The same timeouts as DefaultHttpDataSource.
            .connectTimeout(8, TimeUnit.SECONDS)
            .readTimeout(8, TimeUnit.SECONDS)
            // Notices a dead connection, so that a seek does not wait on it.
            .pingInterval(15, TimeUnit.SECONDS)
            .proxySelector(CurrentProxySelector)
            // OkHttp ignores the default java.net.Authenticator for proxies.
            .proxyAuthenticator { route, response ->
                val proxy = route?.proxy?.address() as? InetSocketAddress
                val login = proxy?.let { Tailnet.credentialsFor(it.hostString, it.port) }
                if (login == null || response.challenges().none { it.scheme.equals("Basic", true) || it.scheme == PREEMPTIVE }) null
                else {
                    val value = Credentials.basic(login.first, login.second)
                    // Already sent and refused: do not loop.
                    if (response.request.header(PROXY_AUTH) == value) null
                    else response.request.newBuilder().header(PROXY_AUTH, value).build()
                }
            }
            .build()
    }

    private const val PROXY_AUTH = "Proxy-Authorization"
    /** The scheme OkHttp asks with before it first contacts a proxy. */
    private const val PREEMPTIVE = "OkHttp-Preemptive"

    /** Asks the default selector on each use: [Tailnet] replaces it at startup. */
    private object CurrentProxySelector : ProxySelector() {
        override fun select(uri: URI?): List<Proxy> = getDefault()?.select(uri) ?: listOf(Proxy.NO_PROXY)

        override fun connectFailed(uri: URI?, sa: SocketAddress?, ioe: IOException?) {
            getDefault()?.connectFailed(uri, sa, ioe)
        }
    }
}
