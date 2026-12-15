package app.musiclib

/** Stand-in when the Go library was not built (local builds): see tsnet-bridge/README.md. */
object TailnetBridge {
    const val built = false
    fun start(stateDir: String, hostname: String): String? = "tailnet library not built into this APK"
    fun status(): String = """{"state":"not built","auth_url":"","proxy":"","ips":[],"error":""}"""
    fun logs(): String = ""
    fun proxy(): String = ""
    fun proxyToken(): String = ""
    fun stop() {}
}
