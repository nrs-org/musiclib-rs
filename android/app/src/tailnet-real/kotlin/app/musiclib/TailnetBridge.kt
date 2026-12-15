package app.musiclib

import tailnet.Tailnet

/** The embedded Tailscale node (android/tsnet-bridge, via gomobile). */
object TailnetBridge {
    const val built = true

    /** Starts the node; null on success, else the error. Returns at once, see [status]. */
    fun start(stateDir: String, hostname: String): String? =
        try { Tailnet.start(stateDir, hostname); null } catch (e: Exception) { e.message ?: e.toString() }

    /** JSON: state, auth_url, proxy, ips, error. */
    fun status(): String = Tailnet.status()
    fun logs(): String = Tailnet.logs()

    /** "127.0.0.1:port" of the loopback CONNECT proxy, or "". */
    fun proxy(): String = Tailnet.proxy()
    /** The proxy password (user "musiclib"). */
    fun proxyToken(): String = Tailnet.proxyToken()
    fun stop() = Tailnet.stop()
}
