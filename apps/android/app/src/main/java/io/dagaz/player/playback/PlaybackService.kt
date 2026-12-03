package io.dagaz.player.playback

import android.os.Bundle
import androidx.core.os.BundleCompat
import androidx.media3.common.*
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.session.*
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import io.dagaz.player.api.*
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import java.util.UUID

private const val DESCRIPTOR="dagaz.descriptor"
internal const val OFFER_QUEUE = "dagaz.offer_queue"
internal const val TRANSFER = "dagaz.transfer"
internal const val CONFIRM_TAKEOVER = "dagaz.confirm_takeover"
internal const val DETACH_PLAYBACK = "dagaz.detach_playback"
@UnstableApi
fun playbackItem(media:MediaDescriptor,title:String="Трек",artist:String=""):MediaItem = MediaItem.Builder()
    .setMediaId(media.trackId.toString()).setRequestMetadata(MediaItem.RequestMetadata.Builder().setExtras(Bundle().apply{putString(DESCRIPTOR,Wire.json.encodeToString(MediaDescriptor.serializer(),media))}).build())
    .setMediaMetadata(MediaMetadata.Builder().setTitle(title.take(256)).setArtist(artist.take(256)).build()).build()

@UnstableApi
fun queueItem(track:Track,quality:Quality,baseUrl:String):MediaItem {
    val url=ServerAddress.parse(baseUrl).newBuilder().addPathSegments("api/v1/tracks/${track.id}/media").addQueryParameter("revision",track.revision.toString()).addQueryParameter("quality",quality.name).build()
    return MediaItem.Builder().setMediaId(track.id.toString()).setRequestMetadata(MediaItem.RequestMetadata.Builder().setMediaUri(android.net.Uri.parse(url.toString())).setExtras(Bundle().apply{
        putString("dagaz.id",track.id.toString());putLong("dagaz.revision",track.revision);putString("dagaz.quality",quality.name)
    }).build()).setMediaMetadata(MediaMetadata.Builder().setTitle((track.title?.takeUnless{it.isBlank()}?:track.filename).take(256)).setArtist(track.artist?.take(256)).build()).build()
}

@UnstableApi
internal fun queueReference(id: UUID, baseUrl: String, quality: Quality): MediaItem {
    val url = ServerAddress.parse(baseUrl).newBuilder().addPathSegments("api/v1/tracks/$id/media")
        .addQueryParameter("quality", quality.name).build()
    return MediaItem.Builder().setMediaId(id.toString())
        .setRequestMetadata(MediaItem.RequestMetadata.Builder().setMediaUri(android.net.Uri.parse(url.toString()))
            .setExtras(Bundle().apply { putString("dagaz.id", id.toString()); putString("dagaz.quality", quality.name) }).build())
        .setMediaMetadata(MediaMetadata.Builder().setTitle("Трек").build()).build()
}

@UnstableApi
class PlaybackService:MediaSessionService() {
    companion object { internal val activePlayers=AtomicInteger() }
    private lateinit var session:MediaSession
    private lateinit var engine: ExoPlayer
    private lateinit var coordinated: DevicePlaybackController
    private val descriptors=ConcurrentHashMap<String,MediaDescriptor>()
    private val pending=ConcurrentHashMap<String,PendingMedia>()
    override fun onCreate() {
        super.onCreate()
        val player=ExoPlayer.Builder(this)
            .setLoadControl(DefaultLoadControl.Builder().setBufferDurationsMs(5000,120000,1000,2000).setTargetBufferBytes(64*1024*1024).setPrioritizeTimeOverSizeThresholds(false).build())
            .setMediaSourceFactory(DefaultMediaSourceFactory(MediaTransport(this,descriptors,pending)).setLoadErrorHandlingPolicy(MediaRetryPolicy()))
            .setAudioAttributes(AudioAttributes.DEFAULT,true).setHandleAudioBecomingNoisy(true).setWakeMode(C.WAKE_MODE_LOCAL).build()
        activePlayers.incrementAndGet()
        engine = player
        coordinated = DevicePlaybackController(this, player, ::resolveItem)
        val controls = object : ForwardingPlayer(player) {
            override fun play() = coordinated.play()
            override fun pause() = coordinated.pause()
            override fun setPlayWhenReady(playWhenReady: Boolean) = if (playWhenReady) play() else pause()
            override fun stop() = coordinated.stop()
            override fun seekTo(positionMs: Long) = coordinated.seek(currentMediaItemIndex, positionMs)
            override fun seekTo(mediaItemIndex: Int, positionMs: Long) = coordinated.seek(mediaItemIndex, positionMs)
            override fun seekToDefaultPosition() = seekTo(C.TIME_UNSET)
            override fun seekToDefaultPosition(mediaItemIndex: Int) = seekTo(mediaItemIndex, C.TIME_UNSET)
            override fun seekBack() = seekTo(currentPosition - seekBackIncrement)
            override fun seekForward() = seekTo(currentPosition + seekForwardIncrement)
            override fun seekToNext() = coordinated.next()
            override fun seekToNextMediaItem() = coordinated.next()
            override fun seekToPrevious() = coordinated.previous()
            override fun seekToPreviousMediaItem() = coordinated.previous()
            override fun setRepeatMode(repeatMode: Int) = coordinated.setRepeatMode(repeatMode)
            override fun setShuffleModeEnabled(shuffleModeEnabled: Boolean) = coordinated.setShuffle(shuffleModeEnabled)
        }
        val activity=android.app.PendingIntent.getActivity(this,0,android.content.Intent(this,io.dagaz.player.MainActivity::class.java).addFlags(android.content.Intent.FLAG_ACTIVITY_SINGLE_TOP or android.content.Intent.FLAG_ACTIVITY_CLEAR_TOP),android.app.PendingIntent.FLAG_IMMUTABLE or android.app.PendingIntent.FLAG_UPDATE_CURRENT)
        session=MediaSession.Builder(this,controls).setSessionActivity(activity).setCallback(object:MediaSession.Callback {
            override fun onConnect(session: MediaSession, controller: MediaSession.ControllerInfo): MediaSession.ConnectionResult {
                if (controller.packageName != packageName) return super.onConnect(session, controller)
                val commands = MediaSession.ConnectionResult.DEFAULT_SESSION_COMMANDS.buildUpon()
                listOf(OFFER_QUEUE, TRANSFER, CONFIRM_TAKEOVER, DETACH_PLAYBACK).forEach { commands.add(SessionCommand(it, Bundle.EMPTY)) }
                return MediaSession.ConnectionResult.AcceptedResultBuilder(session).setAvailableSessionCommands(commands.build()).build()
            }

            override fun onPostConnect(session: MediaSession, controller: MediaSession.ControllerInfo) {
                if (controller.packageName == packageName) coordinated.attach()
            }

            override fun onCustomCommand(session: MediaSession, controller: MediaSession.ControllerInfo,
                customCommand: SessionCommand, args: Bundle): ListenableFuture<SessionResult> {
                if (controller.packageName != packageName) return Futures.immediateFuture(SessionResult(SessionError.ERROR_PERMISSION_DENIED))
                val result = try {
                    when (customCommand.customAction) {
                        OFFER_QUEUE -> coordinated.offer(requireNotNull(BundleCompat.getParcelableArrayList(args, "items", Bundle::class.java))
                            .map(MediaItem::fromBundle), args.getInt("index", -1))
                        TRANSFER -> coordinated.transfer(UuidSerializer.parse(requireNotNull(args.getString("device"))))
                        CONFIRM_TAKEOVER -> coordinated.confirm(args.getBoolean("confirmed"))
                        DETACH_PLAYBACK -> coordinated.detach()
                        else -> return super.onCustomCommand(session, controller, customCommand, args)
                    }
                    SessionResult.RESULT_SUCCESS
                } catch (_: IllegalArgumentException) {
                    SessionError.ERROR_BAD_VALUE
                }
                return Futures.immediateFuture(SessionResult(result))
            }

            override fun onAddMediaItems(session:MediaSession,controller:MediaSession.ControllerInfo,mediaItems:List<MediaItem>):ListenableFuture<List<MediaItem>> {
                return try { Futures.immediateFuture(mediaItems.map(::resolveItem)) }
                catch(error:Exception){Futures.immediateFailedFuture(error)}
            }
        }).build()
        player.addListener(object:Player.Listener {
            override fun onTimelineChanged(timeline:Timeline,reason:Int) {
                val active=(0 until player.mediaItemCount).mapNotNull{player.getMediaItemAt(it).localConfiguration?.uri?.toString()}.toSet()
                val canonical=active.mapNotNull{descriptors[it]?.url}.toSet()
                descriptors.keys.retainAll(active+canonical)
                pending.keys.retainAll(active)
            }
        })
    }
    private fun resolveItem(item: MediaItem): MediaItem {
        val extras = item.requestMetadata.extras ?: throw MediaValidationException()
        val json = extras.getString(DESCRIPTOR)
        val url = if (json != null) {
            val media = Wire.json.decodeFromString<MediaDescriptor>(json)
            require(item.mediaId == media.trackId.toString())
            descriptors[media.url] = media
            media.url
        } else {
            val id = UuidSerializer.parse(extras.getString("dagaz.id") ?: throw MediaValidationException())
            val revision = extras.getLong("dagaz.revision").takeIf { it > 0 }
            require(item.mediaId == id.toString() && (!extras.containsKey("dagaz.revision") || revision != null))
            val uri = item.requestMetadata.mediaUri?.toString() ?: throw MediaValidationException()
            pending[uri] = PendingMedia(id, revision, Quality.valueOf(extras.getString("dagaz.quality") ?: throw MediaValidationException()))
            uri
        }
        return item.buildUpon().setUri(url).setCustomCacheKey(url).build()
    }
    override fun onGetSession(controllerInfo:MediaSession.ControllerInfo):MediaSession? = if(controllerInfo.packageName==packageName||controllerInfo.isTrusted)session else null
    override fun onDestroy(){coordinated.release();engine.release();session.release();activePlayers.decrementAndGet();descriptors.clear();super.onDestroy()}
}
