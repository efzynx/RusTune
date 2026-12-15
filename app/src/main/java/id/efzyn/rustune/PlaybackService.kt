package id.efzyn.rustune

import android.content.Intent
import android.os.Handler
import android.os.Looper
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.Player
import androidx.media3.common.SimpleBasePlayer
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture

/**
 * Media3 session service: notification, quick-settings toggle, lock
 * screen and Bluetooth controls. The session player is a thin adapter
 * over the Rust core; Media3 never decodes or outputs audio itself, so
 * bit-perfect/DSP behavior stays entirely in Rust.
 */
class PlaybackService : MediaSessionService() {
    private var session: MediaSession? = null
    private lateinit var player: CorePlayer

    override fun onCreate() {
        super.onCreate()
        player = CorePlayer()
        session = MediaSession.Builder(this, player).build()
        player.startPolling()
    }

    override fun onGetSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? =
        session

    override fun onTaskRemoved(rootIntent: Intent?) {
        // Keep playing in the background like a normal music player;
        // the foreground notification remains the stop control.
        if (!player.coreState().playing) {
            stopSelf()
        }
    }

    override fun onDestroy() {
        player.stopPolling()
        session?.run {
            player.release()
            release()
        }
        session = null
        super.onDestroy()
    }
}

class CorePlayer : SimpleBasePlayer(Looper.getMainLooper()) {
    private val handler = Handler(Looper.getMainLooper())
    private var cached = PlaybackState()
    private val poll = object : Runnable {
        override fun run() {
            val fresh = PlaybackState.fromCore(RustCore.stateJson())
            val changed = fresh.track?.key != cached.track?.key ||
                fresh.playing != cached.playing ||
                fresh.queueIndex != cached.queueIndex
            cached = fresh
            if (changed) invalidateState()
            handler.postDelayed(this, 500)
        }
    }

    fun coreState(): PlaybackState = cached

    fun startPolling() {
        cached = PlaybackState.fromCore(RustCore.stateJson())
        handler.post(poll)
    }

    fun stopPolling() {
        handler.removeCallbacks(poll)
    }

    override fun getState(): State {
        val state = cached
        val queue = state.queue.ifEmpty { listOfNotNull(state.track) }
        val items = queue.mapIndexed { index, track ->
            MediaItemData.Builder("rustune-$index-${track.key}")
                .setMediaItem(
                    MediaItem.Builder()
                        .setMediaId(track.key)
                        .setMediaMetadata(
                            MediaMetadata.Builder()
                                .setTitle(track.title)
                                .setArtist(track.artist)
                                .setAlbumTitle(track.album)
                                .build()
                        )
                        .build()
                )
                .setDurationUs(
                    if (track.durationSecs > 0) {
                        (track.durationSecs * 1_000_000).toLong()
                    } else {
                        C.TIME_UNSET
                    }
                )
                .build()
        }
        val builder = State.Builder()
            .setAvailableCommands(
                Player.Commands.Builder()
                    .addAll(
                        Player.COMMAND_PLAY_PAUSE,
                        Player.COMMAND_PREPARE,
                        Player.COMMAND_STOP,
                        Player.COMMAND_SEEK_TO_DEFAULT_POSITION,
                        Player.COMMAND_SEEK_IN_CURRENT_MEDIA_ITEM,
                        Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM,
                        Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM,
                        Player.COMMAND_SEEK_TO_MEDIA_ITEM,
                        Player.COMMAND_GET_CURRENT_MEDIA_ITEM,
                        Player.COMMAND_GET_TIMELINE,
                        Player.COMMAND_GET_METADATA,
                    )
                    .build()
            )
            .setPlayWhenReady(
                state.playing,
                Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST,
            )
            .setPlaybackState(
                when {
                    state.track == null -> Player.STATE_IDLE
                    else -> Player.STATE_READY
                }
            )
            // Media3 1.5 takes a PositionSupplier, not a raw Long; reading
            // `cached` inside the supplier keeps the session position live
            // between the 500 ms polls without invalidating state.
            .setContentPositionMs(
                SimpleBasePlayer.PositionSupplier {
                    (cached.positionSecs * 1000).toLong()
                }
            )
            .setContentBufferedPositionMs(
                SimpleBasePlayer.PositionSupplier {
                    (cached.durationSecs * 1000).toLong()
                }
            )
        if (items.isNotEmpty()) {
            builder.setPlaylist(items)
            builder.setCurrentMediaItemIndex(
                (state.queueIndex ?: 0).coerceIn(0, items.lastIndex)
            )
        }
        return builder.build()
    }

    override fun handleSetPlayWhenReady(playWhenReady: Boolean): ListenableFuture<*> {
        if (playWhenReady) RustCore.resume() else RustCore.pause()
        cached = PlaybackState.fromCore(RustCore.stateJson())
        invalidateState()
        return Futures.immediateVoidFuture()
    }

    override fun handlePrepare(): ListenableFuture<*> = Futures.immediateVoidFuture()

    override fun handleStop(): ListenableFuture<*> {
        RustCore.stop()
        cached = PlaybackState.fromCore(RustCore.stateJson())
        invalidateState()
        return Futures.immediateVoidFuture()
    }

    override fun handleSeek(
        mediaItemIndex: Int,
        positionMs: Long,
        seekCommand: Int,
    ): ListenableFuture<*> {
        val state = cached
        when (seekCommand) {
            Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM -> RustCore.next()
            Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM -> RustCore.previous()
            Player.COMMAND_SEEK_TO_MEDIA_ITEM -> {
                if (mediaItemIndex != state.queueIndex && state.queue.isNotEmpty()) {
                    RustCore.setQueue(Track.listToJson(state.queue), mediaItemIndex)
                } else if (positionMs != C.TIME_UNSET) {
                    RustCore.seek(positionMs / 1000.0)
                }
            }
            else -> {
                if (positionMs != C.TIME_UNSET) {
                    RustCore.seek(positionMs / 1000.0)
                }
            }
        }
        cached = PlaybackState.fromCore(RustCore.stateJson())
        invalidateState()
        return Futures.immediateVoidFuture()
    }

    override fun handleRelease(): ListenableFuture<*> {
        stopPolling()
        return Futures.immediateVoidFuture()
    }
}
