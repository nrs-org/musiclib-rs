package app.musiclib

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.content.pm.ServiceInfo
import androidx.core.app.ServiceCompat
import android.app.PendingIntent
import android.content.Intent
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.database.StandaloneDatabaseProvider
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.cache.CacheDataSource
import androidx.media3.datasource.cache.LeastRecentlyUsedCacheEvictor
import androidx.media3.datasource.cache.SimpleCache
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService

/**
 * Owns the ExoPlayer and this phone's [PlaybackDevice]. As a
 * MediaSessionService it is the foreground service while playing: the
 * notification, lock-screen and Bluetooth controls all come from the session.
 * The UI (WebView) only tells it which server to use ([ACTION_CONFIGURE]).
 */
class PlaybackService : MediaSessionService() {
    private var session: MediaSession? = null
    private var device: PlaybackDevice? = null
    private lateinit var player: ExoPlayer
    private val dataSource = DefaultHttpDataSource.Factory().setAllowCrossProtocolRedirects(true)
    // The first bytes of the next track, fetched ahead (see PlaybackDevice.prefetchNext).
    // The player reads through it, so a prefetched track starts without a network wait.
    private var cache: SimpleCache? = null

    override fun onCreate() {
        super.onCreate()
        cache = runCatching {
            val dir = java.io.File(cacheDir, "prefetch").apply { deleteRecursively(); mkdirs() }
            SimpleCache(dir, LeastRecentlyUsedCacheEvictor(48L * 1024 * 1024), StandaloneDatabaseProvider(this))
        }.getOrNull()
        val source: androidx.media3.datasource.DataSource.Factory = cache
            ?.let { CacheDataSource.Factory().setCache(it).setUpstreamDataSourceFactory(dataSource).setFlags(CacheDataSource.FLAG_IGNORE_CACHE_ON_ERROR) }
            ?: dataSource
        player = ExoPlayer.Builder(this)
            .setMediaSourceFactory(DefaultMediaSourceFactory(source))
            // The default waits for 2.5 s of audio before the first sound. A
            // track is one stream with nothing else to wait for: start on 0.4 s.
            .setLoadControl(
                DefaultLoadControl.Builder()
                    .setBufferDurationsMs(30_000, 60_000, 400, 2_000)
                    .build(),
            )
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setContentType(C.AUDIO_CONTENT_TYPE_MUSIC)
                    .setUsage(C.USAGE_MEDIA)
                    .build(),
                /* handleAudioFocus = */ true,
            )
            .setHandleAudioBecomingNoisy(true)
            .setWakeMode(C.WAKE_MODE_NETWORK)
            .build()
        session = MediaSession.Builder(this, player).build().also {
            // Nothing binds a controller to this service any more (the UI is a
            // remote), so add the session ourselves: Media3 only posts the
            // notification and promotes the service to a foreground one for
            // sessions it knows. Without this Android stopped it as "app idle".
            addSession(it)
        }
        // After a process restart, rejoin the server the app last used.
        prefs().let { p ->
            val server = p.getString(KEY_SERVER, null)
            val id = p.getString(KEY_DEVICE, null)
            if (server != null && id != null) startDevice(server, id)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            shutDown()
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_WAKE) {
            // The app came to the screen. onCreate has already started the device
            // if Android had killed this service.
            val d = device
            if (d == null) {
                stopSelf(startId) // no server known yet: the page configures one
                return START_NOT_STICKY
            }
            d.reconnectIfSilent(20_000)
            holdForeground()
        }
        if (intent?.action == ACTION_CONFIGURE) {
            val server = intent.getStringExtra(EXTRA_SERVER)
            val id = intent.getStringExtra(EXTRA_DEVICE)
            val providers = intent.getStringExtra(EXTRA_PROVIDERS)
            if (!server.isNullOrBlank() && !id.isNullOrBlank()) {
                prefs().edit().putString(KEY_SERVER, server).putString(KEY_DEVICE, id)
                    .apply { if (providers != null) putString(KEY_PROVIDERS, providers) }.apply()
                startDevice(server, id)
                // The app is on screen right now, the only moment Android 12+
                // lets this service become a foreground one. Keep it so for as
                // long as the device runs: from the background it is refused.
                holdForeground()
            }
        }
        return super.onStartCommand(intent, flags, startId)
    }

    /** Silences everything (ExoPlayer and Spotify) and ends the service. */
    private fun shutDown() {
        prefs().edit().remove(KEY_DEVICE).apply()
        player.pause()
        device?.stop()
        device = null
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    /** The app was swiped away from the recents list: stop playing, as the app is closed. */
    override fun onTaskRemoved(rootIntent: Intent?) {
        shutDown()
    }

    private fun startDevice(server: String, id: String) {
        val current = device
        if (current != null && current.server == server.trimEnd('/') && current.deviceId == id) {
            current.providerOrder = savedProviders()
            return
        }
        current?.stop()
        device = PlaybackDevice(player, dataSource, server, id, this, ::spotifyForeground, ::releaseForeground, cache).also {
            it.providerOrder = savedProviders()
            it.start()
        }
    }

    /**
     * While Spotify plays in its own app our ExoPlayer is idle, so Media3 would
     * let this service fall back to a background one, which Android stops as
     * "app idle" (and the queue would stop advancing). A plain foreground
     * notification keeps it alive instead. `null` ends it.
     */
    private fun spotifyForeground(now: Pair<String, String>?) {
        if (now == null) {
            // Spotify is done with this track. Do NOT leave the foreground here:
            // the next track may be Spotify again, and Android 12+ refuses to
            // promote a background service. Only drop our notification once
            // Media3 holds the foreground with its own; otherwise it stays until
            // `releaseForeground` (playback over).
            if (player.isPlaying) getSystemService(NotificationManager::class.java).cancel(SPOTIFY_NOTIFICATION)
            return
        }
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL, "Spotify playback", NotificationManager.IMPORTANCE_LOW))
        val n = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(now.first.ifEmpty { "Playing in Spotify" })
            .setContentText(now.second.ifEmpty { "Spotify" })
            .setSubText("Playing in the Spotify app")
            .apply {
                device?.cover?.let { b -> android.graphics.BitmapFactory.decodeByteArray(b, 0, b.size)?.let { setLargeIcon(it) } }
            }
            .setOngoing(true)
            .build()
        try {
            ServiceCompat.startForeground(this, SPOTIFY_NOTIFICATION, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } catch (e: Exception) {
            // Refused (the service is a background one): not fatal, playback goes on.
            android.util.Log.w("musiclib", "foreground refused: ${e.message}")
        }
    }

    /**
     * Media3 leaves the foreground whenever the player is not playing, which it
     * is for a moment at every track change (the old stream stops, the next is
     * still being resolved). Android 12+ will not let a background service come
     * back, so it ended up stopped as "app idle". While this device holds a
     * track the notification stays the foreground one.
     */
    override fun onUpdateNotification(session: MediaSession, startInForegroundRequired: Boolean) {
        super.onUpdateNotification(session, startInForegroundRequired || device != null)
    }

    /**
     * The notification that keeps this service a foreground one while the
     * device is connected, playing or not. Media3 takes the same id over (and
     * shows the player) whenever it has something to show.
     */
    private fun holdForeground() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(HOLD_CHANNEL, "Playback service", NotificationManager.IMPORTANCE_LOW))
        val stop = PendingIntent.getService(
            this, 0, Intent(this, PlaybackService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        val n = Notification.Builder(this, HOLD_CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle("Musiclib")
            .setContentText("Connected, ready to play")
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .build()
        try {
            ServiceCompat.startForeground(this, MEDIA3_NOTIFICATION, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } catch (e: Exception) {
            android.util.Log.w("musiclib", "foreground refused: ${e.message}")
        }
    }

    /** Playback is over on this device: back to the idle notification (never out of the foreground). */
    private fun releaseForeground() {
        holdForeground()
        getSystemService(NotificationManager::class.java).cancel(SPOTIFY_NOTIFICATION)
    }

    /** This device's provider order from Settings (sent by the page). */
    private fun savedProviders(): List<String> = runCatching {
        val a = org.json.JSONArray(prefs().getString(KEY_PROVIDERS, "[]"))
        (0 until a.length()).map { a.getString(it) }
    }.getOrDefault(emptyList())

    private fun prefs() = getSharedPreferences("musiclib", Context.MODE_PRIVATE)

    override fun onGetSession(info: MediaSession.ControllerInfo) = session

    override fun onDestroy() {
        device?.stop()
        session?.run { player.release(); release() }
        session = null
        runCatching { cache?.release() }
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL = "spotify"
        private const val HOLD_CHANNEL = "hold"
        private const val MEDIA3_NOTIFICATION = 1001
        const val ACTION_STOP = "app.musiclib.STOP"
        /** The app is on screen: have the device connected now, not when its timeouts run out. */
        const val ACTION_WAKE = "app.musiclib.WAKE"
        private const val SPOTIFY_NOTIFICATION = 7301
        const val ACTION_CONFIGURE = "app.musiclib.CONFIGURE"
        const val EXTRA_SERVER = "server"
        const val EXTRA_DEVICE = "device"
        const val EXTRA_PROVIDERS = "providers"
        private const val KEY_SERVER = "server"
        private const val KEY_DEVICE = "device"
        private const val KEY_PROVIDERS = "providers"
    }
}
