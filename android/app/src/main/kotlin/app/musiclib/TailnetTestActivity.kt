package app.musiclib

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import kotlin.concurrent.thread

/**
 * Spike screen for the embedded Tailscale node. Start it with
 * `adb shell am start -n app.musiclib/.TailnetTestActivity`.
 *
 * The test that proves anything: turn the Tailscale app's VPN OFF, then
 * "Fetch direct" must fail and "Fetch via node" must succeed (TLS validated).
 */
class TailnetTestActivity : Activity() {
    private val main = Handler(Looper.getMainLooper())
    private lateinit var out: TextView
    private lateinit var url: EditText
    private var authUrl = ""
    private val results = StringBuilder()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val col = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(24, 48, 24, 24) }
        fun button(label: String, onClick: () -> Unit) = Button(this).apply {
            text = label; setOnClickListener { onClick() }; col.addView(this)
        }
        url = EditText(this).apply {
            setText("https://ep44.tail83a800.ts.net/api/spotify/status")
            textSize = 13f; col.addView(this)
        }
        button("Start node") { startNode() }
        button("Open sign-in link") { if (authUrl.isNotEmpty()) startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(authUrl))) }
        button("Fetch direct (no node)") { fetch(false) }
        button("Fetch via node") { fetch(true) }
        button("Stop node") { TailnetBridge.stop() }
        out = TextView(this).apply { textSize = 12f; setTextIsSelectable(true) }
        col.addView(ScrollView(this).apply { addView(out) }, ViewGroup.LayoutParams.MATCH_PARENT, 0)
        (out.parent as ScrollView).layoutParams = LinearLayout.LayoutParams(-1, 0, 1f)
        setContentView(col)
        tick()
        if (intent.getBooleanExtra("auto", false)) autoRun()
    }

    /**
     * `adb shell am start -n app.musiclib/.TailnetTestActivity --ez auto true`:
     * starts the node, waits for it to be running (you sign in once, the link
     * is in logcat tag TAILNET), then tries the same URL directly and through
     * the node, and logs both.
     */
    private fun autoRun() {
        thread {
            val dir = File(noBackupFilesDir, "tailnet").apply { mkdirs() }.absolutePath
            Log.i("TAILNET", "start: ${TailnetBridge.start(dir, "musiclib-phone") ?: "ok"}")
            var lastState = ""
            var shownUrl = ""
            val deadline = System.currentTimeMillis() + 15 * 60_000
            while (System.currentTimeMillis() < deadline) {
                val st = runCatching { JSONObject(TailnetBridge.status()) }.getOrNull()
                val state = st?.optString("state").orEmpty()
                val u = st?.optString("auth_url").orEmpty()
                if (state != lastState) { Log.i("TAILNET", "state=$state error=${st?.optString("error")}"); lastState = state }
                if (u.isNotEmpty() && u != shownUrl) { Log.i("TAILNET", "SIGNIN $u"); shownUrl = u }
                if (state == "Running") break
                Thread.sleep(1500)
            }
            Log.i("TAILNET", "ips=${runCatching { JSONObject(TailnetBridge.status()).optJSONArray("ips") }.getOrNull()}")
            val target = url.text.toString()
            Log.i("TAILNET", "direct: ${tryFetch(target, false)}")
            Log.i("TAILNET", "via node: ${tryFetch(target, true)}")
            Log.i("TAILNET", "via node again: ${tryFetch(target, true)}")
            Log.i("TAILNET", "DONE")
        }
    }

    private fun tryFetch(target: String, viaNode: Boolean): String {
        val t0 = System.currentTimeMillis()
        return try {
            val c = if (viaNode) {
                val (h, port) = TailnetBridge.proxy().also { require(it.isNotEmpty()) { "node not started" } }.split(":")
                URL(target).openConnection(Proxy(Proxy.Type.HTTP, InetSocketAddress(h, port.toInt()))) as HttpURLConnection
            } else URL(target).openConnection(Proxy.NO_PROXY) as HttpURLConnection
            c.connectTimeout = 15000; c.readTimeout = 15000
            val code = c.responseCode
            val n = (if (code >= 400) c.errorStream else c.inputStream)?.readBytes()?.size ?: 0
            "HTTP $code, $n bytes, ${System.currentTimeMillis() - t0} ms"
        } catch (e: Exception) { "FAILED ${e.javaClass.simpleName}: ${e.message} (${System.currentTimeMillis() - t0} ms)" }
    }

    private fun startNode() {
        val dir = File(noBackupFilesDir, "tailnet").apply { mkdirs() }.absolutePath
        thread {
            val err = TailnetBridge.start(dir, "musiclib-phone")
            if (err != null) results.append("start failed: $err\n")
        }
    }

    private fun tick() {
        thread {
            val st = runCatching { JSONObject(TailnetBridge.status()) }.getOrNull()
            val logs = TailnetBridge.logs().lines().takeLast(25).joinToString("\n")
            main.post {
                authUrl = st?.optString("auth_url").orEmpty()
                out.text = "built=${TailnetBridge.built}  state=${st?.optString("state")}  proxy=${st?.optString("proxy")}\n" +
                    "ips=${st?.optJSONArray("ips")}  error=${st?.optString("error")}\nsign-in: $authUrl\n\n" +
                    results.toString() + "\n--- node log ---\n" + logs
                main.postDelayed({ tick() }, 2000)
            }
        }
    }

    private fun fetch(viaNode: Boolean) {
        val target = url.text.toString()
        thread {
            val t0 = System.currentTimeMillis()
            val line = try {
                val c = if (viaNode) {
                    val p = TailnetBridge.proxy()
                    require(p.isNotEmpty()) { "node not started" }
                    val (h, port) = p.split(":")
                    URL(target).openConnection(Proxy(Proxy.Type.HTTP, InetSocketAddress(h, port.toInt()))) as HttpURLConnection
                } else URL(target).openConnection(Proxy.NO_PROXY) as HttpURLConnection
                c.connectTimeout = 15000; c.readTimeout = 15000
                val code = c.responseCode
                val n = (if (code >= 400) c.errorStream else c.inputStream)?.readBytes()?.size ?: 0
                "HTTP $code, $n bytes"
            } catch (e: Exception) { "FAILED ${e.javaClass.simpleName}: ${e.message}" }
            results.append("${if (viaNode) "via node" else "direct"} ${System.currentTimeMillis() - t0} ms: $line\n")
        }
    }
}
