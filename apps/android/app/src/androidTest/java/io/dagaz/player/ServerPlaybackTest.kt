package io.dagaz.player

import android.content.ComponentName
import android.content.Context
import android.os.PowerManager
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.session.MediaController
import androidx.media3.session.SessionToken
import androidx.test.core.app.ActivityScenario
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import io.dagaz.player.api.*
import io.dagaz.player.auth.Credentials
import io.dagaz.player.playback.*
import kotlinx.coroutines.*
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import org.junit.Assert.*
import org.junit.Assume.*
import org.junit.Test
import org.junit.runner.RunWith
import java.util.UUID
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

@UnstableApi
@RunWith(AndroidJUnit4::class)
class ServerPlaybackTest {
    @Test fun transfersBetweenWindowsAndAndroid(): Unit = runBlocking {
        val args = InstrumentationRegistry.getArguments()
        val address = args.getString("server_url")
        val code = args.getString("pairing_code")
        val trackId = args.getString("track_id")
        val windowsId = args.getString("windows_device_id")
        assumeNotNull(address, code, trackId, windowsId)
        val api = DagazApi(address!!)
        val track = UUID.fromString(trackId)
        val windows = UUID.fromString(windowsId)
        val context = ApplicationProvider.getApplicationContext<Context>()
        val profile = java.io.File(context.noBackupFilesDir, "connection.json")
        requireEmptyConnectionFixture(profile)
        val power = context.getSystemService(PowerManager::class.java)
        assertTrue("Unlock Poco before starting handoff", power.isInteractive)
        @Suppress("DEPRECATION")
        val awake = power.newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "dagaz:cross-device")
        awake.acquire(120000)
        var scenario: ActivityScenario<MainActivity>? = null
        var controller: MediaController? = null
        val starts = AtomicInteger()
        val startPosition = AtomicLong()
        try {
            val paired = api.pair(code!!, "Android cross-device fixture")
            val session = Session(api.baseUrl, paired.deviceId, paired.token)
            Credentials(context).save(session)
            scenario = ActivityScenario.launch(MainActivity::class.java)
            val future = withContext(Dispatchers.Main) {
                MediaController.Builder(context, SessionToken(context, ComponentName(context, PlaybackService::class.java))).buildAsync()
            }
            val player = future.get(10, TimeUnit.SECONDS)
            controller = player
            withContext(Dispatchers.Main) {
                player.addListener(object : Player.Listener {
                    override fun onIsPlayingChanged(isPlaying: Boolean) {
                        if (isPlaying) {
                            startPosition.set(player.currentPosition)
                            starts.incrementAndGet()
                        }
                    }
                })
            }
            withTimeout(12_000) {
                while (api.devices(session).count { it.online && it.id in setOf(windows, paired.deviceId) } != 2) delay(100)
            }
            val queue = QueueUpdate(listOf(track, track), listOf(1, 0), 1, 3_000, Repeat.all, 42)
            api.playbackCommand(session, PlaybackCommand(
                UUID.randomUUID(), api.playbackState(session).epoch, PlaybackAction.play_here,
                Wire.json.encodeToJsonElement(queue).jsonObject
            ))
            suspend fun awaitState(ready: (PlaybackState) -> Boolean): PlaybackState = withTimeout(12_000) {
                var state = api.playbackState(session)
                while (!ready(state)) {
                    delay(50)
                    state = api.playbackState(session)
                }
                state
            }
            suspend fun playing(device: UUID): PlaybackState {
                val state = awaitState { it.ownerDeviceId == device && !it.paused && it.lastReportSequence > 0 }
                assertEquals(queue.queue, state.queue)
                assertEquals(queue.playOrder, state.playOrder)
                assertEquals(queue.queueIndex, state.queueIndex)
                assertEquals(queue.repeat, state.repeat)
                assertEquals(queue.shuffleSeed, state.shuffleSeed)
                return state
            }
            fun transfer(epoch: Long, target: UUID) = PlaybackCommand(
                UUID.randomUUID(), epoch, PlaybackAction.transfer,
                buildJsonObject { put("target_device_id", target.toString()) }
            )
            val phone = playing(paired.deviceId)
            assertTrue(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(1, starts.get())
            val outgoing = transfer(phone.epoch, windows)
            api.playbackCommand(session, outgoing)
            val pc = playing(windows)
            assertTrue(pc.epoch > phone.epoch)
            assertFalse(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(1, starts.get())
            val incoming = transfer(pc.epoch, paired.deviceId)
            val accepted = api.playbackCommand(session, incoming)
            assertEquals(accepted, api.playbackCommand(session, incoming))
            val returned = playing(paired.deviceId)
            assertTrue(returned.epoch > pc.epoch)
            assertTrue(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(2, starts.get())
            assertTrue("Playback position moved backwards on Windows", pc.positionMs >= phone.positionMs - 500)
            assertTrue("Playback position moved backwards on Android", startPosition.get() >= pc.positionMs - 500)
            android.util.Log.i(
                "DagazCrossDevice",
                "phone=${phone.epoch}/${phone.positionMs} windows=${pc.epoch}/${pc.positionMs} " +
                    "returned=${returned.epoch}/${startPosition.get()} transfers=${outgoing.operationId},${incoming.operationId}"
            )
            withContext(Dispatchers.Main) { player.pause() }
            val paused = awaitState { it.epoch > returned.epoch && it.paused }
            withTimeout(5_000) {
                while (withContext(Dispatchers.Main) { player.isPlaying }) delay(50)
            }
            withContext(Dispatchers.Main) { player.seekTo(12_000) }
            awaitState { it.epoch > paused.epoch && it.paused && it.positionMs == 12_000L }
            withTimeout(5_000) {
                while (withContext(Dispatchers.Main) { kotlin.math.abs(player.currentPosition - 12_000) > 500 }) delay(50)
            }
            assertFalse(withContext(Dispatchers.Main) { player.isPlaying })
        } finally {
            withContext(Dispatchers.Main) { controller?.let { it.stop(); it.clearMediaItems(); it.release() } }
            scenario?.close()
            context.stopService(android.content.Intent(context, PlaybackService::class.java))
            android.util.AtomicFile(profile).delete()
            java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry("dagaz.connection") }
            if (awake.isHeld) awake.release()
        }
    }

    @Test fun playsRealServerQualitiesAndOriginalAlias() = runBlocking {
        val args=InstrumentationRegistry.getArguments()
        val address=args.getString("server_url");val code=args.getString("pairing_code");val track=args.getString("track_id");val alias=args.getString("alias_track_id")
        assumeNotNull(address,code,track,alias)
        val context=ApplicationProvider.getApplicationContext<Context>()
        val file=java.io.File(context.noBackupFilesDir,"connection.json");requireEmptyConnectionFixture(file)
        val power=context.getSystemService(PowerManager::class.java);assertTrue("Unlock the phone before the real-server test",power.isInteractive)
        @Suppress("DEPRECATION") val awake=power.newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK,"dagaz:server-test")
        var scenario:ActivityScenario<MainActivity>?=null;var controller:MediaController?=null
        var connection: PlayerConnection? = null
        awake.acquire(120000)
        try{
            val api=DagazApi(address!!);val paired=api.pair(code!!,"Poco server playback test");val session=Session(api.baseUrl,paired.deviceId,paired.token);Credentials(context).save(session)
            scenario=ActivityScenario.launch(MainActivity::class.java)
            val future=withContext(Dispatchers.Main){MediaController.Builder(context,SessionToken(context,ComponentName(context,PlaybackService::class.java))).buildAsync()}
            val player=future.get(10,TimeUnit.SECONDS);controller=player
            val controls = withContext(Dispatchers.Main) { PlayerConnection(context) }
            connection = controls
            withTimeout(12_000) {
                while (api.devices(session).none { it.id == session.deviceId && it.online }) delay(50)
            }
            val lengths=mutableMapOf<Quality,Long>()
            for(quality in listOf(Quality.original,Quality.high,Quality.low)){
                val media=api.media(session,UUID.fromString(track),1,quality);assertEquals(quality,media.effectiveQuality);lengths[quality]=media.byteLength
                play(player, controls, api, session, media)
            }
            assertTrue(lengths[Quality.low]!!<lengths[Quality.high]!!)
            val reused=api.media(session,UUID.fromString(alias),1,Quality.high)
            assertEquals(Quality.original,reused.effectiveQuality);assertTrue(reused.url.endsWith("quality=original"));play(player,controls,api,session,reused)
            val cacheKey="${reused.url}#sha256=${reused.sha256}";assertTrue(StreamCache.get(context).keys.contains(cacheKey));assertFalse(StreamCache.get(context).keys.contains(cacheKey.replace("quality=original","quality=high")))
            assertEquals(1,PlaybackService.activePlayers.get())
        }finally{
            withContext(Dispatchers.Main){
                connection?.release()
                controller?.let{it.stop();it.clearMediaItems();it.release()}
            }
            scenario?.close();context.stopService(android.content.Intent(context,PlaybackService::class.java))
            android.util.AtomicFile(file).delete();java.security.KeyStore.getInstance("AndroidKeyStore").apply{load(null);deleteEntry("dagaz.connection")}
            if(awake.isHeld)awake.release()
        }
    }
    private suspend fun play(player: MediaController, controls: PlayerConnection, api: DagazApi, session: Session, media: MediaDescriptor) {
        val before = api.playbackState(session)
        controls.setQueue(listOf(playbackItem(media, "Server quality test")), 0)
        withTimeout(15_000) {
            while (true) {
                val state = api.playbackState(session)
                assertNull(withContext(Dispatchers.Main) { player.playerError })
                if (state.epoch > before.epoch && state.ownerDeviceId == session.deviceId &&
                    !state.paused && withContext(Dispatchers.Main) { player.isPlaying && player.currentPosition > 250 }) break
                delay(50)
            }
        }
        withContext(Dispatchers.Main) { player.pause() }
        withTimeout(5_000) {
            while (!api.playbackState(session).paused || withContext(Dispatchers.Main) { player.isPlaying }) delay(50)
        }
    }
}
