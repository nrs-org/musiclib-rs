package app.musiclib

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.net.Authenticator
import java.net.InetSocketAddress
import java.net.PasswordAuthentication
import java.net.Proxy
import java.net.ProxySelector
import java.net.SocketAddress
import java.net.URI
import kotlin.concurrent.thread

/**
 * The embedded Tailscale node ([TailnetBridge]) as the app's route to the
 * tailnet, so Tailscale's own app need not be running. Everything on the
 * process that asks the default [ProxySelector] (HttpURLConnection, so the
 * server calls, the SSE feed and ExoPlayer) sends `*.ts.net` hosts through
 * the node's loopback proxy; the WebView is pointed at it by [MainActivity].
 * Until the node is `Running` (not signed in yet, or this build has no node),
 * nothing changes: traffic goes the system way, e.g. through the Tailscale app.
 */
object Tailnet {
    private const val TAG = "tailnet"
    private const val CHANNEL = "tailnet"
    private const val SIGNIN_NOTIFICATION = 7302

    @Volatile private var proxy: Proxy? = null
    @Volatile private var token = ""
    @Volatile var running = false
        private set
    private var started = false
    private val main = Handler(Looper.getMainLooper())
    private val onRunning = mutableListOf<(String) -> Unit>()

    /** "127.0.0.1:port" of the loopback proxy while the node is running. */
    val proxyAddress: String? get() = (proxy?.address() as? InetSocketAddress)?.let { "${it.hostString}:${it.port}" }

    /** Proxy password for [addr]: only for our own loopback proxy, never for another proxy or server. */
    fun credentialsFor(host: String?, port: Int): Pair<String, String>? =
        if (running && token.isNotEmpty() && (host == "127.0.0.1" || host == "localhost") && port == proxy?.let { (it.address() as InetSocketAddress).port })
            "musiclib" to token else null

    fun start(context: Context) {
        if (!TailnetBridge.built || started) return
        started = true
        val app = context.applicationContext
        installSelector()
        installAuthenticator()
        thread(name = "tailnet") {
            val dir = File(app.noBackupFilesDir, "tailnet").apply { mkdirs() }.absolutePath
            val err = TailnetBridge.start(dir, hostname())
            if (err != null) Log.w(TAG, "start failed: $err")
            watch(app)
        }
    }

    /** Runs [block] on the main thread once the node is running (now, if it is). */
    fun whenRunning(block: (String) -> Unit) {
        val addr = proxyAddress
        if (running && addr != null) main.post { block(addr) } else synchronized(onRunning) { onRunning += block }
    }

    // One node per device, named after it.
    private fun hostname() = "musiclib-" + Build.MODEL.lowercase().replace(Regex("[^a-z0-9]+"), "-").trim('-').ifEmpty { "phone" }

    private fun watch(app: Context) {
        var notified = ""
        while (true) {
            val st = runCatching { JSONObject(TailnetBridge.status()) }.getOrNull()
            val state = st?.optString("state").orEmpty()
            val addr = st?.optString("proxy").orEmpty()
            val nowRunning = state == "Running" && addr.isNotEmpty()
            if (nowRunning && proxy == null) {
                val (h, p) = addr.split(":")
                token = TailnetBridge.proxyToken()
                proxy = Proxy(Proxy.Type.HTTP, InetSocketAddress(h, p.toInt()))
                running = true
                Log.i(TAG, "running at $addr")
                app.getSystemService(NotificationManager::class.java).cancel(SIGNIN_NOTIFICATION)
                val callbacks = synchronized(onRunning) { onRunning.toList().also { onRunning.clear() } }
                callbacks.forEach { cb -> main.post { cb(addr) } }
            } else if (!nowRunning && running) {
                running = false
                proxy = null
                Log.w(TAG, "left Running: state=$state")
            }
            // Signed out or never signed in: ask once per link, with a tap to the sign-in page.
            val url = st?.optString("auth_url").orEmpty()
            if (state == "NeedsLogin" && url.isNotEmpty() && url != notified) {
                notified = url
                signInNotification(app, url)
            }
            try { Thread.sleep(2000) } catch (_: InterruptedException) { return }
        }
    }

    private fun signInNotification(app: Context, url: String) {
        val nm = app.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL, "Tailscale", NotificationManager.IMPORTANCE_DEFAULT))
        val open = PendingIntent.getActivity(
            app, 0, Intent(Intent.ACTION_VIEW, Uri.parse(url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE,
        )
        val n = Notification.Builder(app, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle("Sign in to Tailscale")
            .setContentText("musiclib needs to join your tailnet. Tap to sign in.")
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        nm.notify(SIGNIN_NOTIFICATION, n)
    }

    private fun installAuthenticator() {
        Authenticator.setDefault(object : Authenticator() {
            override fun getPasswordAuthentication(): PasswordAuthentication? {
                val host = requestingHost ?: requestingSite?.hostAddress
                Log.i(TAG, "auth asked: type=$requestorType host=$host port=$requestingPort scheme=$requestingScheme")
                if (requestorType != RequestorType.PROXY) return null
                val c = credentialsFor(host, requestingPort) ?: return null
                return PasswordAuthentication(c.first, c.second.toCharArray())
            }
        })
    }

    /** `*.ts.net` goes through the node while it runs; everything else is left to the previous selector. */
    private fun installSelector() {
        val previous = ProxySelector.getDefault()
        ProxySelector.setDefault(object : ProxySelector() {
            override fun select(uri: URI?): List<Proxy> {
                val p = proxy
                val host = uri?.host
                if (p != null && host != null && host.endsWith(".ts.net", ignoreCase = true)) return listOf(p)
                return previous?.select(uri) ?: listOf(Proxy.NO_PROXY)
            }

            override fun connectFailed(uri: URI?, sa: SocketAddress?, ioe: IOException?) {
                Log.w(TAG, "proxy connect failed for ${uri?.host}: ${ioe?.message}")
                previous?.connectFailed(uri, sa, ioe)
            }
        })
    }
}
