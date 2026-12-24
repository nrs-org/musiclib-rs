package app.musiclib

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import androidx.annotation.OptIn
import androidx.core.app.ServiceCompat
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.DeviceInfo
import androidx.media3.common.FlagSet
import androidx.media3.common.ForwardingPlayer
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.Metadata
import androidx.media3.common.PlaybackException
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.Timeline
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.VideoSize
import androidx.media3.common.text.CueGroup
import androidx.media3.common.util.UnstableApi
import androidx.media3.database.StandaloneDatabaseProvider
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.TransferListener
import androidx.media3.datasource.cache.CacheDataSource
import androidx.media3.datasource.cache.LeastRecentlyUsedCacheEvictor
import androidx.media3.datasource.cache.SimpleCache
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.session.CommandButton
import androidx.media3.session.DefaultMediaNotificationProvider
import androidx.media3.session.MediaNotification
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import android.net.Uri
import com.google.common.collect.ImmutableList

/**
 * Owns the ExoPlayer and this phone's [PlaybackDevice]. As a
 * MediaSessionService it is the foreground service while playing: the
 * notification, lock-screen and Bluetooth controls all come from the session.
 * The UI (WebView) only tells it which server to use ([ACTION_CONFIGURE]).
 */
class PlaybackService : MediaSessionService() {
    private val main = Handler(Looper.getMainLooper())
    private var session: MediaSession? = null
    private var device: PlaybackDevice? = null
    private lateinit var player: ExoPlayer
    private lateinit var sessionPlayer: SessionPlayer
    private val dataSource = DefaultHttpDataSource.Factory().setAllowCrossProtocolRedirects(true)
    // The first bytes of the next track, fetched ahead (see PlaybackDevice.prefetchNext).
    // The player reads through it, so a prefetched track starts without a network wait.
    private var cache: SimpleCache? = null
    /** What Media3 last built for the shade; [onUpdateNotification] posts it again with our service types. */
    private var mediaNotification: MediaNotification? = null

    @OptIn(UnstableApi::class)
    override fun onCreate() {
        super.onCreate()
        setMediaNotificationProvider(NotificationProvider())
        cache = runCatching {
            val dir = java.io.File(cacheDir, "prefetch").apply { deleteRecursively(); mkdirs() }
            SimpleCache(dir, LeastRecentlyUsedCacheEvictor(48L * 1024 * 1024), StandaloneDatabaseProvider(this))
        }.getOrNull()
        val cachedSource: DataSource.Factory = cache
            ?.let { CacheDataSource.Factory().setCache(it).setUpstreamDataSourceFactory(dataSource).setFlags(CacheDataSource.FLAG_IGNORE_CACHE_ON_ERROR) }
            ?: dataSource
        // Bypass the prefetch cache for live edge Spotify streams and forward
        // their X-Spotify-* metadata headers to PlaybackDevice.
        val source = EdgeSpotifyRoutingFactory(
            directFactory = OkHttpDataSource.Factory(EdgeHttp.client),
            cachedFactory = cachedSource,
            onHeaders = { trackId, startMs, durationMs ->
                main.post { device?.onEdgeSpotifyHeaders(trackId, startMs, durationMs) }
            },
        )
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
        sessionPlayer = SessionPlayer(
            player,
            onPrev = { device?.skipPrev() },
            onNext = { device?.skipNext() },
        )
        val built = MediaSession.Builder(this, sessionPlayer)
            .setSessionActivity(openAppIntent())
            .build()
        session = built
        // Nothing binds a controller to this service any more (the UI is a
        // remote), so add the session ourselves: Media3 only posts the
        // notification and promotes the service to a foreground one for
        // sessions it knows. Without this Android stopped it as "app idle".
        addSession(built)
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
        // Android restarted the service after killing the process (START_STICKY).
        // Allowed from the background only with the battery exemption
        // (MainActivity asks for it).
        if (intent == null && device != null) ensureForeground()
        if (intent?.action == ACTION_WAKE) {
            // The app came to the screen. onCreate has already started the device
            // if Android had killed this service.
            val d = device
            if (d == null) {
                stopSelf(startId) // no server known yet: the page configures one
                return START_NOT_STICKY
            }
            d.reconnectIfSilent(20_000)
            ensureForeground()
        }
        if (intent?.action == ACTION_CONFIGURE) {
            val server = intent.getStringExtra(EXTRA_SERVER)
            val id = intent.getStringExtra(EXTRA_DEVICE)
            val providers = intent.getStringExtra(EXTRA_PROVIDERS)
            val hasEdgePref = intent.hasExtra(EXTRA_SPOTIFY_EDGE_STREAM)
            val edgePref = intent.getBooleanExtra(EXTRA_SPOTIFY_EDGE_STREAM, true)
            val edgeQuality = intent.getStringExtra(EXTRA_SPOTIFY_EDGE_QUALITY)
            if (!server.isNullOrBlank() && !id.isNullOrBlank()) {
                prefs().edit().putString(KEY_SERVER, server).putString(KEY_DEVICE, id)
                    .apply {
                        if (providers != null) putString(KEY_PROVIDERS, providers)
                        if (hasEdgePref) putBoolean(KEY_SPOTIFY_EDGE_STREAM, edgePref)
                        if (!edgeQuality.isNullOrBlank()) putString(KEY_SPOTIFY_EDGE_QUALITY, edgeQuality)
                    }.apply()
                startDevice(server, id)
                // The app is on screen right now, the only moment Android 12+
                // lets this service become a foreground one. Keep it so for as
                // long as the device runs: from the background it is refused.
                ensureForeground()
            }
        }
        return super.onStartCommand(intent, flags, startId)
    }

    /** Silences everything (ExoPlayer and Spotify) and ends the service. */
    private fun shutDown() {
        prefs().edit().remove(KEY_DEVICE).apply()
        val d = device
        device = null
        player.pause()
        d?.stop()
        sessionPlayer.updateQueueNav(false, false)
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        getSystemService(NotificationManager::class.java).apply {
            cancel(HOLD_NOTIFICATION)
            cancel(MEDIA3_NOTIFICATION)
            cancel(SPOTIFY_NOTIFICATION)
        }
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
            current.preferEdgeSpotify = savedEdgeSpotifyPref()
            current.edgeSpotifyQuality = savedEdgeSpotifyQuality()
            return
        }
        current?.stop()
        sessionPlayer.updateQueueNav(false, false)
        device = PlaybackDevice(
            player,
            dataSource,
            server,
            id,
            this,
            ::spotifyForeground,
            ::releaseForeground,
            cache,
            ::onQueueNavChanged,
        ).also {
            it.providerOrder = savedProviders()
            it.preferEdgeSpotify = savedEdgeSpotifyPref()
            it.edgeSpotifyQuality = savedEdgeSpotifyQuality()
            it.start()
        }
    }

    private fun onQueueNavChanged(hasPrev: Boolean, hasNext: Boolean) {
        sessionPlayer.updateQueueNav(hasPrev, hasNext)
        // Media3's MediaControllerListener doesn't refresh the notification on
        // EVENT_AVAILABLE_COMMANDS_CHANGED alone, so poke it once the session
        // controller has synced any player changes from this tick.
        main.post {
            if (hasExoTrack() && isPlaybackOngoing) session?.let { onUpdateNotification(it, true) }
        }
    }

    private fun hasExoTrack(): Boolean {
        val d = device ?: return false
        return d.holdsTrack && !d.inSpotifyMode &&
            player.mediaItemCount > 0 && player.playbackState != Player.STATE_IDLE
    }

    /**
     * Ensures the service is in the foreground without overwriting an active
     * Media3 or Spotify playback notification with the idle "Connected" one
     * (ACTION_CONFIGURE fires every 30 s and on every app resume).
     */
    private fun ensureForeground() {
        val d = device
        if (d?.inSpotifyMode == true) return
        if (hasExoTrack()) {
            if (!isForeground()) {
                main.post {
                    if (hasExoTrack() && !isForeground()) session?.let { onUpdateNotification(it, true) }
                }
            }
            return
        }
        holdForeground()
    }

    /** Whether Android has this service in the foreground. [isPlaybackOngoing] only
     *  knows what Media3 asked for, not that the system took it back. */
    private fun isForeground(): Boolean =
        if (Build.VERSION.SDK_INT >= 29) foregroundServiceType != 0 else isPlaybackOngoing

    private fun openAppIntent(): PendingIntent {
        val intent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        return PendingIntent.getActivity(
            this, 0, intent, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    /**
     * While Spotify plays in its own app our ExoPlayer is idle, so Media3 would
     * let this service fall back to a background one, which Android stops as
     * "app idle" (and the queue would stop advancing). A plain foreground
     * notification keeps it alive instead. `null` ends it.
     */
    private fun spotifyForeground(now: Pair<String, String>?) {
        val nm = getSystemService(NotificationManager::class.java)
        if (now == null) {
            // Spotify is done with this track. Do NOT leave the foreground here:
            // the next track may be Spotify again, and Android 12+ refuses to
            // promote a background service. Only drop our notification once
            // Media3 holds the foreground with its own; otherwise it stays until
            // `onUpdateNotification` (ExoPlayer starts) or `releaseForeground`.
            if (hasExoTrack() && isPlaybackOngoing) nm.cancel(SPOTIFY_NOTIFICATION)
            return
        }
        nm.createNotificationChannel(NotificationChannel(CHANNEL, "Spotify playback", NotificationManager.IMPORTANCE_LOW))
        val n = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(now.first.ifEmpty { "Playing in Spotify" })
            .setContentText(now.second.ifEmpty { "Spotify" })
            .setSubText("Playing in the Spotify app")
            .setContentIntent(openAppIntent())
            .apply {
                device?.cover?.let { b -> android.graphics.BitmapFactory.decodeByteArray(b, 0, b.size)?.let { setLargeIcon(it) } }
            }
            .setOngoing(true)
            .build()
        try {
            ServiceCompat.startForeground(this, SPOTIFY_NOTIFICATION, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
            nm.cancel(HOLD_NOTIFICATION)
            nm.cancel(MEDIA3_NOTIFICATION)
        } catch (e: Exception) {
            // Refused (the service is a background one): not fatal, playback goes on.
            android.util.Log.w("musiclib", "foreground refused: ${e.message}")
        }
    }

    /**
     * Media3 leaves the foreground whenever the player is not playing, which it
     * is for a moment at every track change (the old stream stops, the next is
     * still being resolved). Android 12+ will not let a background service come
     * back, so it ended up stopped as "app idle". While this device holds an
     * ExoPlayer track the Media3 notification stays the foreground one; while
     * idle or in Spotify mode we keep our own foreground notification instead of
     * letting Media3 either re-post a stale track or call stopForeground(true).
     *
     * Android 16 also takes a service out of the foreground once its media
     * session has been paused for 10 minutes, and stops it as "app idle" a
     * minute later. It does so only to a service whose type is `mediaPlayback`
     * and nothing else (ActiveServices.notifyInactiveMediaForegroundServiceLocked),
     * so the notification Media3 posted is posted again with `specialUse` added.
     *
     * Media3 catches a refused foreground start only for its own calls, not for
     * ours: uncaught, it would crash the app.
     */
    override fun onUpdateNotification(session: MediaSession, startInForegroundRequired: Boolean) {
        if (device != null && !hasExoTrack()) {
            if (device?.inSpotifyMode != true) holdForeground()
            return
        }
        mediaNotification = null
        try {
            super.onUpdateNotification(session, startInForegroundRequired || device != null)
            val n = mediaNotification
            if (n != null && device != null) ServiceCompat.startForeground(this, n.notificationId, n.notification, MEDIA_TYPES)
        } catch (e: IllegalStateException) { // ForegroundServiceStartNotAllowedException is one
            android.util.Log.w("musiclib", "media foreground refused: ${e.message}")
        }
        // Media3 posts its notification asynchronously on the main looper; once
        // it holds foreground on id 1001, drop any leftover idle/Spotify card.
        main.post {
            if (hasExoTrack() && isPlaybackOngoing) {
                val nm = getSystemService(NotificationManager::class.java)
                nm.cancel(HOLD_NOTIFICATION)
                nm.cancel(SPOTIFY_NOTIFICATION)
            }
        }
    }

    /**
     * Media3's own notification, except when its cover finishes decoding late:
     * Media3 would then post it itself and, if paused by that time, leave the
     * foreground. Building it again (the cover is cached by then) goes through
     * [onUpdateNotification] instead.
     */
    private inner class NotificationProvider : MediaNotification.Provider {
        private val media3 = DefaultMediaNotificationProvider(this@PlaybackService)

        override fun createNotification(
            mediaSession: MediaSession,
            customLayout: ImmutableList<CommandButton>,
            actionFactory: MediaNotification.ActionFactory,
            onNotificationChangedCallback: MediaNotification.Provider.Callback,
        ): MediaNotification = media3.createNotification(mediaSession, customLayout, actionFactory) {
            main.post { if (hasExoTrack()) session?.let { onUpdateNotification(it, true) } }
        }.also { mediaNotification = it }

        override fun handleCustomCommand(session: MediaSession, action: String, extras: Bundle): Boolean =
            media3.handleCustomCommand(session, action, extras)
    }

    /**
     * The notification that keeps this service a foreground one while the
     * device is connected and idle. Uses its own id ([HOLD_NOTIFICATION]) so
     * Media3's [MEDIA3_NOTIFICATION] is never polluted with a non-MediaStyle
     * notification.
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
            .setContentIntent(openAppIntent())
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .build()
        try {
            ServiceCompat.startForeground(this, HOLD_NOTIFICATION, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } catch (e: Exception) {
            android.util.Log.w("musiclib", "foreground refused: ${e.message}")
        }
    }

    /** Playback is over on this device: back to the idle notification (never out of the foreground). */
    private fun releaseForeground() {
        if (device != null) holdForeground()
        val nm = getSystemService(NotificationManager::class.java)
        nm.cancel(MEDIA3_NOTIFICATION)
        nm.cancel(SPOTIFY_NOTIFICATION)
    }

    /** This device's provider order from Settings (sent by the page). */
    private fun savedProviders(): List<String> = runCatching {
        val a = org.json.JSONArray(prefs().getString(KEY_PROVIDERS, "[]"))
        (0 until a.length()).map { a.getString(it) }
    }.getOrDefault(emptyList())

    private fun savedEdgeSpotifyPref(): Boolean = prefs().getBoolean(KEY_SPOTIFY_EDGE_STREAM, true)

    private fun savedEdgeSpotifyQuality(): String = prefs().getString(KEY_SPOTIFY_EDGE_QUALITY, "160k") ?: "160k"

    private fun prefs() = getSharedPreferences("musiclib", Context.MODE_PRIVATE)

    override fun onGetSession(info: MediaSession.ControllerInfo) = session

    override fun onDestroy() {
        main.removeCallbacksAndMessages(null)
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
        private const val HOLD_NOTIFICATION = 7300
        private const val SPOTIFY_NOTIFICATION = 7301
        private const val MEDIA_TYPES =
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK or ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
        const val ACTION_STOP = "app.musiclib.STOP"
        /** The app is on screen: have the device connected now, not when its timeouts run out. */
        const val ACTION_WAKE = "app.musiclib.WAKE"
        const val ACTION_CONFIGURE = "app.musiclib.CONFIGURE"
        const val EXTRA_SERVER = "server"
        const val EXTRA_DEVICE = "device"
        const val EXTRA_PROVIDERS = "providers"
        const val EXTRA_SPOTIFY_EDGE_STREAM = "spotify_edge_stream"
        const val EXTRA_SPOTIFY_EDGE_QUALITY = "spotify_edge_quality"
        private const val KEY_SERVER = "server"
        private const val KEY_DEVICE = "device"
        private const val KEY_PROVIDERS = "providers"
        private const val KEY_SPOTIFY_EDGE_STREAM = "spotify_edge_stream"
        private const val KEY_SPOTIFY_EDGE_QUALITY = "spotify_edge_quality"
    }
}

/**
 * Wraps [ExoPlayer] for [MediaSession] so Android's media controls (shade,
 * lock screen, Bluetooth) show working Previous / Next buttons backed by the
 * server's queue instead of ExoPlayer's single-item playlist.
 */
@OptIn(UnstableApi::class)
private class SessionPlayer(
    player: ExoPlayer,
    private val onPrev: () -> Unit,
    private val onNext: () -> Unit,
) : ForwardingPlayer(player) {
    private var canPrev = false
    private var canNext = false
    // Track listeners so we advertise our augmented availableCommands both on
    // ExoPlayer's own command updates and when the server queue changes.
    private val wrappers = LinkedHashMap<Player.Listener, Player.Listener>()

    fun updateQueueNav(hasPrev: Boolean, hasNext: Boolean) {
        if (canPrev == hasPrev && canNext == hasNext) return
        canPrev = hasPrev
        canNext = hasNext
        val cmds = availableCommands
        val events = Player.Events(
            FlagSet.Builder().add(Player.EVENT_AVAILABLE_COMMANDS_CHANGED).build(),
        )
        for (l in wrappers.keys.toList()) {
            l.onAvailableCommandsChanged(cmds)
            l.onEvents(this, events)
        }
    }

    override fun addListener(listener: Player.Listener) {
        if (wrappers.containsKey(listener)) return
        val wrapped = object : Player.Listener {
            override fun onEvents(player: Player, events: Player.Events) = listener.onEvents(this@SessionPlayer, events)
            override fun onTimelineChanged(timeline: Timeline, reason: Int) = listener.onTimelineChanged(timeline, reason)
            override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) = listener.onMediaItemTransition(mediaItem, reason)
            override fun onTracksChanged(tracks: Tracks) = listener.onTracksChanged(tracks)
            override fun onMediaMetadataChanged(mediaMetadata: MediaMetadata) = listener.onMediaMetadataChanged(mediaMetadata)
            override fun onPlaylistMetadataChanged(mediaMetadata: MediaMetadata) = listener.onPlaylistMetadataChanged(mediaMetadata)
            override fun onIsLoadingChanged(isLoading: Boolean) = listener.onIsLoadingChanged(isLoading)
            override fun onAvailableCommandsChanged(availableCommands: Player.Commands) =
                listener.onAvailableCommandsChanged(this@SessionPlayer.availableCommands)
            override fun onTrackSelectionParametersChanged(parameters: TrackSelectionParameters) =
                listener.onTrackSelectionParametersChanged(parameters)
            override fun onPlaybackStateChanged(playbackState: Int) = listener.onPlaybackStateChanged(playbackState)
            override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) = listener.onPlayWhenReadyChanged(playWhenReady, reason)
            override fun onPlaybackSuppressionReasonChanged(playbackSuppressionReason: Int) =
                listener.onPlaybackSuppressionReasonChanged(playbackSuppressionReason)
            override fun onIsPlayingChanged(isPlaying: Boolean) = listener.onIsPlayingChanged(isPlaying)
            override fun onRepeatModeChanged(repeatMode: Int) = listener.onRepeatModeChanged(repeatMode)
            override fun onShuffleModeEnabledChanged(shuffleModeEnabled: Boolean) = listener.onShuffleModeEnabledChanged(shuffleModeEnabled)
            override fun onPlayerError(error: PlaybackException) = listener.onPlayerError(error)
            override fun onPlayerErrorChanged(error: PlaybackException?) = listener.onPlayerErrorChanged(error)
            override fun onPositionDiscontinuity(oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int) =
                listener.onPositionDiscontinuity(oldPosition, newPosition, reason)
            override fun onPlaybackParametersChanged(playbackParameters: PlaybackParameters) =
                listener.onPlaybackParametersChanged(playbackParameters)
            override fun onSeekBackIncrementChanged(seekBackIncrementMs: Long) = listener.onSeekBackIncrementChanged(seekBackIncrementMs)
            override fun onSeekForwardIncrementChanged(seekForwardIncrementMs: Long) = listener.onSeekForwardIncrementChanged(seekForwardIncrementMs)
            override fun onMaxSeekToPreviousPositionChanged(maxSeekToPreviousPositionMs: Long) =
                listener.onMaxSeekToPreviousPositionChanged(maxSeekToPreviousPositionMs)
            override fun onVideoSizeChanged(videoSize: VideoSize) = listener.onVideoSizeChanged(videoSize)
            override fun onSurfaceSizeChanged(width: Int, height: Int) = listener.onSurfaceSizeChanged(width, height)
            override fun onRenderedFirstFrame() = listener.onRenderedFirstFrame()
            override fun onAudioSessionIdChanged(audioSessionId: Int) = listener.onAudioSessionIdChanged(audioSessionId)
            override fun onAudioAttributesChanged(audioAttributes: AudioAttributes) = listener.onAudioAttributesChanged(audioAttributes)
            override fun onVolumeChanged(volume: Float) = listener.onVolumeChanged(volume)
            override fun onSkipSilenceEnabledChanged(skipSilenceEnabled: Boolean) = listener.onSkipSilenceEnabledChanged(skipSilenceEnabled)
            override fun onCues(cueGroup: CueGroup) = listener.onCues(cueGroup)
            override fun onMetadata(metadata: Metadata) = listener.onMetadata(metadata)
            override fun onDeviceInfoChanged(deviceInfo: DeviceInfo) = listener.onDeviceInfoChanged(deviceInfo)
            override fun onDeviceVolumeChanged(volume: Int, muted: Boolean) = listener.onDeviceVolumeChanged(volume, muted)
        }
        wrappers[listener] = wrapped
        wrappedPlayer.addListener(wrapped)
    }

    override fun removeListener(listener: Player.Listener) {
        wrappers.remove(listener)?.let { wrappedPlayer.removeListener(it) }
    }

    override fun getAvailableCommands(): Player.Commands {
        val b = super.getAvailableCommands().buildUpon()
            .remove(Player.COMMAND_SEEK_TO_PREVIOUS)
            .remove(Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM)
            .remove(Player.COMMAND_SEEK_TO_NEXT)
            .remove(Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM)
        if (canPrev) b.addAll(Player.COMMAND_SEEK_TO_PREVIOUS, Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM)
        if (canNext) b.addAll(Player.COMMAND_SEEK_TO_NEXT, Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM)
        return b.build()
    }

    override fun isCommandAvailable(command: Int): Boolean = when (command) {
        Player.COMMAND_SEEK_TO_PREVIOUS, Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM -> canPrev
        Player.COMMAND_SEEK_TO_NEXT, Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM -> canNext
        else -> super.isCommandAvailable(command)
    }

    override fun hasPreviousMediaItem(): Boolean = canPrev
    override fun hasNextMediaItem(): Boolean = canNext

    override fun seekToPrevious() {
        if (canPrev) onPrev()
    }

    override fun seekToPreviousMediaItem() {
        if (canPrev) onPrev()
    }

    override fun seekToNext() {
        if (canNext) onNext()
    }

    override fun seekToNextMediaItem() {
        if (canNext) onNext()
    }
}

/**
 * Routes `/api/spotify/stream` directly to [directFactory] (skipping the
 * prefetch cache, since live Ogg/Opus streams are not cacheable, and keeping
 * one connection across seeks, see [EdgeHttp]) and reports
 * the `X-Spotify-*` response headers back to [PlaybackDevice].
 */
@OptIn(UnstableApi::class)
private class EdgeSpotifyRoutingFactory(
    private val directFactory: DataSource.Factory,
    private val cachedFactory: DataSource.Factory,
    private val onHeaders: (trackId: String?, startMs: Long?, durationMs: Long?) -> Unit,
) : DataSource.Factory {
    override fun createDataSource(): DataSource = RoutingDataSource(
        direct = directFactory.createDataSource(),
        cached = cachedFactory.createDataSource(),
        onHeaders = onHeaders,
    )

    private class RoutingDataSource(
        private val direct: DataSource,
        private val cached: DataSource,
        private val onHeaders: (trackId: String?, startMs: Long?, durationMs: Long?) -> Unit,
    ) : DataSource {
        private var active: DataSource? = null
        private val listeners = mutableListOf<TransferListener>()

        override fun addTransferListener(transferListener: TransferListener) {
            listeners += transferListener
            direct.addTransferListener(transferListener)
            cached.addTransferListener(transferListener)
        }

        override fun open(dataSpec: DataSpec): Long {
            val isEdgeSpotify = dataSpec.uri.path?.endsWith("/api/spotify/stream") == true
            val ds = if (isEdgeSpotify) direct else cached
            active = ds
            val len = ds.open(dataSpec)
            if (isEdgeSpotify) {
                val headers = ds.responseHeaders
                fun header(name: String): String? =
                    headers.entries.firstOrNull { it.key.equals(name, ignoreCase = true) }?.value?.firstOrNull()
                val trackId = header("X-Spotify-Track-Id")
                val startMs = header("X-Spotify-Start-Ms")?.toLongOrNull()
                val durationMs = header("X-Spotify-Duration-Ms")?.toLongOrNull()
                onHeaders(trackId, startMs, durationMs)
            }
            return len
        }

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int =
            active?.read(buffer, offset, length) ?: C.RESULT_END_OF_INPUT

        override fun getUri(): Uri? = active?.uri

        override fun getResponseHeaders(): Map<String, List<String>> =
            active?.responseHeaders ?: emptyMap()

        override fun close() {
            try {
                active?.close()
            } finally {
                active = null
            }
        }
    }
}
