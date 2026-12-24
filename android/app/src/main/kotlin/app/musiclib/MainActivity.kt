package app.musiclib

import android.Manifest
import android.annotation.SuppressLint
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.webkit.JavascriptInterface
import android.webkit.WebView
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebViewClient
import android.net.Uri
import android.os.Message
import android.os.PowerManager
import android.provider.Settings
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.widget.FrameLayout
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebViewFeature
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.activity.result.contract.ActivityResultContracts
import org.json.JSONObject

/** Hosts the player UI. The UI is a remote: playback is [PlaybackService]'s
 *  [PlaybackDevice]. The page's only message is `configure` (which server,
 *  which device id); see js/native-bridge.js and docs/native-architecture.md. */
class MainActivity : ComponentActivity() {
    private lateinit var web: WebView

    private val notifications = registerForActivityResult(ActivityResultContracts.RequestPermission()) { askBatteryExemption() }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Without this (Android 13+) the playback notification is hidden.
        if (Build.VERSION.SDK_INT >= 33) notifications.launch(Manifest.permission.POST_NOTIFICATIONS) else askBatteryExemption()
        web = WebView(this).apply {
            settings.javaScriptEnabled = true
            settings.domStorageEnabled = true
            // target="_blank" links ask for a new window; without this (and
            // onCreateWindow) the click does nothing at all.
            settings.setSupportMultipleWindows(true)
            settings.javaScriptCanOpenWindowsAutomatically = true
            webChromeClient = object : WebChromeClient() {
                override fun onCreateWindow(view: WebView, isDialog: Boolean, isUserGesture: Boolean, resultMsg: Message): Boolean {
                    // A throwaway WebView only learns the target URL; the link opens outside.
                    val temp = WebView(this@MainActivity)
                    temp.webViewClient = object : WebViewClient() {
                        override fun shouldOverrideUrlLoading(v: WebView, request: WebResourceRequest): Boolean {
                            openExternal(request.url)
                            v.post { v.destroy() }
                            return true
                        }
                    }
                    (resultMsg.obj as WebView.WebViewTransport).webView = temp
                    resultMsg.sendToTarget()
                    return true
                }
            }
            webViewClient = object : WebViewClient() {
                // Pages of the player stay in the WebView; any other site opens in the browser.
                override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                    val uri = request.url
                    val appHost = Uri.parse(APP_URL).host
                    if (uri.host == appHost || uri.scheme == "about" || uri.scheme == "blob") return false
                    if (uri.host?.endsWith(".ts.net") == true) return false // the tailnet server's own pages
                    openExternal(uri)
                    return true
                }
                // The proxy's own 407: answer it, and only it (host is the proxy, not a page).
                override fun onReceivedHttpAuthRequest(view: WebView, handler: android.webkit.HttpAuthHandler, host: String?, realm: String?) {
                    val proxyPort = Tailnet.proxyAddress?.substringAfter(":")?.toIntOrNull()
                    val c = if (proxyPort == null) null else Tailnet.credentialsFor(host, proxyPort)
                    if (c != null) handler.proceed(c.first, c.second) else handler.cancel()
                }
            }
            addJavascriptInterface(Bridge(), "MusiclibNative")
        }
        // The insets go on this parent, not on the WebView: a WebView ignores
        // its own padding, so the page would still draw under the bars. Its
        // background shows in the bar areas (the night theme's page color).
        val frame = FrameLayout(this).apply {
            setBackgroundColor(0xFF13111F.toInt())
            addView(web, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        }
        setContentView(frame)
        // Android 15 draws apps edge-to-edge: without this the page runs under
        // the system bars (3-button/gesture bar over the player bar and the
        // volume slider) and the keyboard covers inputs.
        ViewCompat.setOnApplyWindowInsetsListener(frame) { v, insets ->
            val bars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.ime(),
            )
            v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            WindowInsetsCompat.CONSUMED
        }
        // Back walks the page's own history (entry pages, search, settings...)
        // and only leaves the app from the first page.
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (web.canGoBack()) {
                    web.goBack()
                } else {
                    isEnabled = false
                    onBackPressedDispatcher.onBackPressed()
                }
            }
        })
        // The page calls the tailnet server itself: once the embedded node runs,
        // route only *.ts.net through it (the Workers origin and everything else
        // stay direct). Until then the page loads and its requests go the system way.
        // The node needs a few seconds to join the tailnet; loading the page
        // before that only shows "no connection". So with a node built in, hold
        // the page back behind a spinner until it runs (or give up waiting, e.g.
        // when it needs a sign-in, and load it the system way).
        if (!TailnetBridge.built) {
            web.loadUrl(APP_URL)
            return
        }
        val splash = FrameLayout(this).apply {
            setBackgroundColor(0xFF13111F.toInt())
            addView(
                android.widget.LinearLayout(this@MainActivity).apply {
                    orientation = android.widget.LinearLayout.VERTICAL
                    gravity = android.view.Gravity.CENTER
                    addView(android.widget.ProgressBar(this@MainActivity))
                    addView(
                        android.widget.TextView(this@MainActivity).apply {
                            text = "Connecting to your tailnet…"
                            setTextColor(0xFFCCCCCC.toInt())
                            gravity = android.view.Gravity.CENTER
                            setPadding(0, 32, 0, 0)
                        },
                    )
                },
                FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT),
            )
        }
        frame.addView(splash, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        var loaded = false
        val loadPage = {
            if (!loaded) {
                loaded = true
                web.loadUrl(APP_URL)
                // Let the first paint land before the spinner goes away.
                web.postDelayed({ frame.removeView(splash) }, 600)
            }
        }
        // The proxy override applies asynchronously: load only once it is in
        // force, or the page's first requests (the server probes) go direct
        // and hang until they time out.
        Tailnet.whenRunning { addr -> routeWebViewThrough(addr, loadPage) }
        web.postDelayed({ loadPage() }, NODE_WAIT_MS)
    }

    /**
     * Asks once to be left out of battery optimization. Only then may Android
     * bring [PlaybackService] back to the foreground after killing the idle
     * process; otherwise it stops the restarted service within a minute.
     */
    @SuppressLint("BatteryLife")
    private fun askBatteryExemption() {
        val prefs = getSharedPreferences("musiclib", MODE_PRIVATE)
        if (prefs.getBoolean(KEY_ASKED_BATTERY, false)) return
        if (getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(packageName)) return
        prefs.edit().putBoolean(KEY_ASKED_BATTERY, true).apply()
        runCatching {
            startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName")))
        }
    }

    private fun openExternal(uri: Uri) {
        runCatching { startActivity(Intent(Intent.ACTION_VIEW, uri).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }
    }

    private fun routeWebViewThrough(addr: String, then: () -> Unit = {}) {
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE) ||
            !WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE_REVERSE_BYPASS)
        ) {
            android.util.Log.w("tailnet", "this WebView cannot route by host; the page keeps using the system network")
            then()
            return
        }
        val config = ProxyConfig.Builder()
            .addProxyRule("http://$addr")
            .addBypassRule("*.ts.net")
            .setReverseBypassEnabled(true) // the bypass list names the hosts that USE the proxy
            .build()
        ProxyController.getInstance().setProxyOverride(config, { it.run() }) {
            android.util.Log.i("tailnet", "WebView routes *.ts.net through $addr")
            then()
        }
    }

    inner class Bridge {
        @JavascriptInterface
        fun send(json: String) {
            val msg = runCatching { JSONObject(json) }.getOrNull() ?: return
            if (msg.optString("cmd") != "configure") return
            // The page re-sends this every 30 s, also while the app is in the
            // background, where starting a service can be refused: the running
            // service already has the settings then.
            runCatching {
                startService(
                    Intent(this@MainActivity, PlaybackService::class.java)
                        .setAction(PlaybackService.ACTION_CONFIGURE)
                        .putExtra(PlaybackService.EXTRA_SERVER, msg.optString("serverUrl"))
                        .putExtra(PlaybackService.EXTRA_DEVICE, msg.optString("deviceId"))
                        .putExtra(PlaybackService.EXTRA_PROVIDERS, msg.optJSONArray("providerOrder")?.toString())
                        .putExtra(PlaybackService.EXTRA_SPOTIFY_EDGE_STREAM, msg.optBoolean("spotifyEdgeStream", true))
                        .putExtra(PlaybackService.EXTRA_SPOTIFY_EDGE_QUALITY, msg.optString("spotifyEdgeQuality", "160k")),
                )
            }
        }
    }

    override fun onStart() {
        super.onStart()
        runCatching { startService(Intent(this, PlaybackService::class.java).setAction(PlaybackService.ACTION_WAKE)) }
    }

    override fun onDestroy() {
        web.destroy()
        super.onDestroy()
    }

    private companion object {
        // Milestone default; a settings screen comes later.
        const val NODE_WAIT_MS = 20_000L
        const val KEY_ASKED_BATTERY = "asked_battery_exemption"
        const val APP_URL = "https://musiclib-rs.btmxh.workers.dev/"
    }
}
