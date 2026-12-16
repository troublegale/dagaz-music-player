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
import io.dagaz.player.downloads.DagazDownloadService
import io.dagaz.player.downloads.DownloadRepository
import io.dagaz.player.playback.*
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.produceIn
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import org.junit.Assert.*
import org.junit.Assume.*
import org.junit.Test
import org.junit.runner.RunWith
import java.util.UUID
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

@UnstableApi
@RunWith(AndroidJUnit4::class)
class ServerPlaybackTest {
    @Test fun recoversStreamOnSamePhone(): Unit = runBlocking {
        val args = InstrumentationRegistry.getArguments()
        val address = args.getString("server_url")
        val code = args.getString("pairing_code")
        val trackId = args.getString("track_id")
        assumeNotNull(address, code, trackId)
        val api = DagazApi(address!!)
        val track = UUID.fromString(trackId)
        val context = ApplicationProvider.getApplicationContext<Context>()
        val profile = java.io.File(context.noBackupFilesDir, "connection.json")
        requireEmptyConnectionFixture(profile)
        val power = context.getSystemService(PowerManager::class.java)
        assertTrue("Unlock Poco before starting stream recovery", power.isInteractive)
        @Suppress("DEPRECATION")
        val awake = power.newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "dagaz:stream-recovery")
        awake.acquire(120_000)
        var scenario: ActivityScenario<MainActivity>? = null
        var controller: MediaController? = null
        try {
            val paired = api.pair(code!!, "Android stream recovery fixture")
            val session = Session(api.baseUrl, paired.deviceId, paired.token)
            Credentials(context).save(session)
            scenario = ActivityScenario.launch(MainActivity::class.java)
            val player = withContext(Dispatchers.Main) {
                MediaController.Builder(context, SessionToken(context, ComponentName(context, PlaybackService::class.java))).buildAsync()
            }.get(10, TimeUnit.SECONDS)
            controller = player
            suspend fun awaitPlayer(message: String, ready: () -> Boolean) {
                val passed = withTimeoutOrNull(25_000) {
                    while (!withContext(Dispatchers.Main) {
                        assertNull(player.playerError)
                        ready()
                    }) delay(50)
                    true
                }
                assertTrue(message, passed == true)
            }
            val starts = CopyOnWriteArrayList<Long>()
            withContext(Dispatchers.Main) {
                player.addListener(object : Player.Listener {
                    override fun onIsPlayingChanged(isPlaying: Boolean) {
                        if (isPlaying) starts.add(player.currentPosition)
                    }
                })
            }
            awaitPlayer("The phone must connect to the coordinator") { DevicePlaybackController.ui.value.connected }
            val repo = DownloadRepository.get(context, session)
            assertNull(withContext(Dispatchers.IO) { repo.ready(track.toString()) })
            val queue = QueueUpdate(listOf(track), listOf(0), 0, 0, Repeat.off)
            val start = api.playbackCommand(session, PlaybackCommand(
                UUID.randomUUID(), api.playbackState(session).epoch, PlaybackAction.play_here,
                Wire.json.encodeToJsonElement(queue).jsonObject
            ))
            awaitPlayer("Stream did not start with a partial buffer") {
                player.isPlaying && player.currentPosition >= 500 && player.bufferedPosition < player.duration
            }
            awaitPlayer("The first outage must be visible while the buffer is still playing") {
                !DevicePlaybackController.ui.value.connected && player.isPlaying
            }
            val offlinePosition = withContext(Dispatchers.Main) { player.currentPosition }
            awaitPlayer("Playback must advance from the buffer while offline") {
                !DevicePlaybackController.ui.value.connected && player.currentPosition >= offlinePosition + 250
            }
            awaitPlayer("The buffer must run out while play remains requested") {
                !DevicePlaybackController.ui.value.connected && player.playWhenReady && !player.isPlaying &&
                    player.playbackState == Player.STATE_BUFFERING
            }
            val stalledPosition = withContext(Dispatchers.Main) { player.currentPosition }
            val startsAtStall = starts.size
            assertTrue(stalledPosition > offlinePosition)
            awaitPlayer("The stream must resume without rewinding after reconnect") {
                DevicePlaybackController.ui.value.connected && player.isPlaying &&
                    player.currentPosition >= stalledPosition + 300
            }
            val restartedAt = starts.getOrNull(startsAtStall)
            assertNotNull("Resume must start the native player after buffering", restartedAt)
            assertTrue(
                "The stream stalled at $stalledPosition ms and started again at $restartedAt ms",
                kotlin.math.abs(requireNotNull(restartedAt) - stalledPosition) <= 500
            )
            val resumed = api.playbackState(session)
            assertEquals(start.epoch, resumed.epoch)
            assertEquals(paired.deviceId, resumed.ownerDeviceId)
            assertEquals(queue.queue, resumed.queue)
            assertFalse(resumed.paused)
            val resumedPosition = withContext(Dispatchers.Main) { player.currentPosition }

            withContext(Dispatchers.Main) { player.seekTo(32_000) }
            awaitPlayer("Seek must reach the second streamed segment") {
                player.isPlaying && player.currentPosition >= 32_000
            }
            awaitPlayer("The second outage must occur before pausing") { !DevicePlaybackController.ui.value.connected }
            withContext(Dispatchers.Main) { player.pause() }
            awaitPlayer("Offline pause must stop audio") { !player.playWhenReady && !player.isPlaying }
            val startsAtPause = starts.size
            val pausePosition = withContext(Dispatchers.Main) { player.currentPosition }
            awaitPlayer("The phone must reconnect and refill without starting audio") {
                DevicePlaybackController.ui.value.connected && player.playbackState == Player.STATE_READY
            }
            val paused = withTimeout(12_000) {
                var state = api.playbackState(session)
                while (!state.paused || kotlin.math.abs(state.positionMs - pausePosition) > 500) {
                    delay(200)
                    state = api.playbackState(session)
                }
                state
            }
            assertEquals(paired.deviceId, paused.ownerDeviceId)
            assertEquals(queue.queue, paused.queue)
            assertEquals(startsAtPause, starts.size)
            withContext(Dispatchers.Main) {
                assertFalse(player.playWhenReady)
                assertFalse(player.isPlaying)
                assertTrue(kotlin.math.abs(player.currentPosition - pausePosition) <= 500)
            }
            android.util.Log.i(
                "DagazCrossDevice",
                "stream owner unchanged, buffered=$offlinePosition->$stalledPosition " +
                    "restarted=$restartedAt advanced=$resumedPosition paused=$pausePosition/${paused.positionMs}"
            )
        } finally {
            withContext(Dispatchers.Main) { controller?.let { it.clearMediaItems(); it.release() } }
            scenario?.close()
            context.stopService(android.content.Intent(context, PlaybackService::class.java))
            android.util.AtomicFile(profile).delete()
            java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry("dagaz.connection") }
            if (awake.isHeld) awake.release()
        }
    }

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
        val scenarioName = args.getString("playback_scenario")
        val metroWifi = scenarioName == "MetroWifi"
        val metro = metroWifi || scenarioName == "Metro"
        val context = ApplicationProvider.getApplicationContext<Context>()
        val profile = java.io.File(context.noBackupFilesDir, "connection.json")
        requireEmptyConnectionFixture(profile)
        val power = context.getSystemService(PowerManager::class.java)
        assertTrue("Unlock Poco before starting handoff", power.isInteractive)
        @Suppress("DEPRECATION")
        val awake = power.newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "dagaz:cross-device")
        awake.acquire(if (metroWifi) 150_000 else 120_000)
        var scenario: ActivityScenario<MainActivity>? = null
        var controller: MediaController? = null
        val starts = AtomicInteger()
        val startPosition = AtomicLong()
        var selection: String? = null
        var downloads: DownloadRepository? = null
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
            if (scenarioName == "HandoffFailure") {
                val observer = api.pair(requireNotNull(args.getString("observer_code")), "Handoff observer")
                verifyFailedTransfers(api, session, Session(api.baseUrl, observer.deviceId, observer.token), windows, player, starts)
                return@runBlocking
            }
            if (scenarioName == "HandoffReplay") {
                val received = withTimeout(15_000) {
                    var state = api.playbackState(session)
                    while (state.ownerDeviceId != session.deviceId || state.paused || state.lastReportSequence == 0L) {
                        delay(100)
                        state = api.playbackState(session)
                    }
                    state
                }
                assertEquals(track, received.trackId)
                val position = withContext(Dispatchers.Main) { player.currentPosition }
                delay(1_000)
                assertTrue(withContext(Dispatchers.Main) { player.isPlaying && player.currentPosition > position })
                assertEquals(1, starts.get())
                assertEquals(received.epoch, api.playbackState(session).epoch)
                return@runBlocking
            }
            if (metro) {
                val repo = DownloadRepository.get(context, session)
                downloads = repo
                selection = repo.enqueue(SelectionKind.track, track, Quality.original, "Metro fixture")
                withTimeout(25_000) {
                    while (!withContext(Dispatchers.IO) {
                        repo.ready(track.toString())?.let { repo.cache.isCached(it.cacheKey, 0, it.byteLength) } == true
                    }) delay(100)
                }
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
            suspend fun listenOn(device: String) {
                if (scenarioName == "CrossDeviceListen") {
                    android.util.Log.i("DagazCrossDevice", "Listening on $device for 7 seconds")
                    delay(7_000)
                }
            }
            val phone = playing(paired.deviceId)
            assertTrue(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(1, starts.get())
            if (metro) {
                verifyOfflineTakeover(api, session, windows, player, starts, phone, metroWifi)
                return@runBlocking
            }
            listenOn("Poco")
            val outgoing = transfer(phone.epoch, windows)
            api.playbackCommand(session, outgoing)
            val pc = playing(windows)
            assertTrue(pc.epoch > phone.epoch)
            assertFalse(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(1, starts.get())
            listenOn("Windows")
            val incoming = transfer(pc.epoch, paired.deviceId)
            val accepted = api.playbackCommand(session, incoming)
            assertEquals(accepted, api.playbackCommand(session, incoming))
            val returned = playing(paired.deviceId)
            assertTrue(returned.epoch > pc.epoch)
            assertTrue(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(2, starts.get())
            assertTrue("Playback position moved backwards on Windows", pc.positionMs >= phone.positionMs - 500)
            assertTrue("Playback position moved backwards on Android", startPosition.get() >= pc.positionMs - 500)
            listenOn("Poco")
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
            withContext(Dispatchers.Main) {
                controller?.let {
                    if (!metro) it.stop()
                    it.clearMediaItems()
                    it.release()
                }
            }
            scenario?.close()
            context.stopService(android.content.Intent(context, PlaybackService::class.java))
            val repo = downloads
            if (repo != null) {
                withContext(Dispatchers.IO) {
                    androidx.work.WorkManager.getInstance(context)
                        .cancelUniqueWork("downloads-${repo.scope}").result.get(10, TimeUnit.SECONDS)
                }
                selection?.let { repo.removeSelection(it) }
                context.stopService(android.content.Intent(context, DagazDownloadService::class.java))
            }
            android.util.AtomicFile(profile).delete()
            java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry("dagaz.connection") }
            if (awake.isHeld) awake.release()
        }
    }

    private suspend fun verifyOfflineTakeover(
        api: DagazApi,
        session: Session,
        windows: UUID,
        player: MediaController,
        starts: AtomicInteger,
        phone: PlaybackState,
        metroWifi: Boolean,
    ) {
        suspend fun state(): PlaybackState? = try {
            api.playbackState(session)
        } catch (error: ClientException) {
            if (error.failure != Failure.Unavailable) throw error
            null
        }
        val outage = withTimeoutOrNull(if (metroWifi) 45_000 else 12_000) {
            while (state() != null) delay(500)
            true
        }
        assertTrue("The phone must lose access to the test server", outage == true)
        val offlinePosition = withContext(Dispatchers.Main) {
            assertTrue(player.isPlaying)
            player.currentPosition
        }
        delay(700)
        val advanced = withContext(Dispatchers.Main) {
            assertTrue(player.isPlaying)
            player.currentPosition
        }
        assertTrue("Downloaded audio must advance offline", advanced >= offlinePosition + 400)
        assertNull("Takeover must occur during the outage", state())
        val resumed = withTimeout(if (metroWifi) 90_000 else 20_000) {
            var current = state()
            while (current?.ownerDeviceId != windows || current.paused || current.lastReportSequence == 0L) {
                delay(100)
                current = state()
            }
            current
        }
        val reachableAt = android.os.SystemClock.elapsedRealtime()
        withTimeout(12_000) {
            while (!DevicePlaybackController.ui.value.connected ||
                withContext(Dispatchers.Main) { player.isPlaying }) delay(100)
        }
        val stopDelay = android.os.SystemClock.elapsedRealtime() - reachableAt
        val later = withTimeout(5_000) {
            var current = api.playbackState(session)
            while (current.lastReportSequence <= resumed.lastReportSequence) {
                delay(100)
                current = api.playbackState(session)
            }
            current
        }
        assertEquals(1, starts.get())
        assertTrue(resumed.epoch > phone.epoch)
        assertEquals(windows, later.ownerDeviceId)
        assertEquals(resumed.epoch, later.epoch)
        assertEquals(resumed.queue, later.queue)
        assertNotEquals(phone.queue, later.queue)
        assertEquals(resumed.playOrder, later.playOrder)
        assertEquals(resumed.queueIndex, later.queueIndex)
        assertFalse(later.paused)
        assertTrue(later.positionMs > resumed.positionMs)
        android.util.Log.i(
            "DagazCrossDevice",
            "metro epoch=${phone.epoch}->${later.epoch} android=$offlinePosition->$advanced " +
                "windows=${resumed.positionMs}->${later.positionMs} connected=true androidPlaying=false stopDelayMs=$stopDelay"
        )
        if (metroWifi) {
            android.util.Log.i("DagazCrossDevice", "Listening window: Android stopped, Windows continues")
            delay(20_000)
            assertFalse(withContext(Dispatchers.Main) { player.isPlaying })
            assertEquals(1, starts.get())
            val afterListening = api.playbackState(session)
            assertEquals(windows, afterListening.ownerDeviceId)
            assertEquals(later.epoch, afterListening.epoch)
            assertFalse(afterListening.paused)
            assertTrue(afterListening.positionMs > later.positionMs)
        }
    }

    private suspend fun verifyFailedTransfers(
        api: DagazApi, session: Session, observer: Session, windows: UUID, player: MediaController, starts: AtomicInteger,
    ) = coroutineScope {
        val events = api.playbackEvents(observer).produceIn(this)
        try {
            suspend fun nextEvent(predicate: (PlaybackEvent) -> Boolean): PlaybackEvent = withTimeout(15_000) {
                var event = Wire.json.decodeFromString<PlaybackEvent>(events.receive())
                while (!predicate(event)) {
                    event = Wire.json.decodeFromString<PlaybackEvent>(events.receive())
                }
                event
            }
            suspend fun windowsPlaying(after: Long): PlaybackState = withTimeout(7_000) {
                var state = api.playbackState(session)
                while (state.ownerDeviceId != windows || state.paused || state.lastReportSequence <= after) {
                    delay(100)
                    state = api.playbackState(session)
                }
                state
            }
            suspend fun request(state: PlaybackState): UUID {
                val operation = UUID.randomUUID()
                api.playbackCommand(session, PlaybackCommand(
                    operation, state.epoch, PlaybackAction.transfer,
                    buildJsonObject { put("target_device_id", session.deviceId.toString()) }
                ))
                return operation
            }
            suspend fun failed(operation: UUID, code: String) {
                val event = nextEvent { event ->
                    assertNotEquals(session.deviceId, event.state?.ownerDeviceId)
                    event.operationId == operation && event.type == "transfer_failed"
                }
                assertEquals(code, event.code)
                assertEquals(0, starts.get())
                assertFalse(withContext(Dispatchers.Main) { player.isPlaying })
            }

            nextEvent { it.type == "playback_state" }
            val initial = windowsPlaying(0)
            val first = request(initial)
            val advancing = windowsPlaying(initial.lastReportSequence)
            assertEquals(initial.epoch, advancing.epoch)
            assertTrue(advancing.positionMs > initial.positionMs)
            failed(first, "prepare_timeout")
            val stillPlaying = windowsPlaying(advancing.lastReportSequence)
            assertEquals(initial.epoch, stillPlaying.epoch)

            failed(request(stillPlaying), "stop_timeout")
            val paused = api.playbackState(session)
            assertEquals(windows, paused.ownerDeviceId)
            assertTrue(paused.paused)
            assertFalse(api.devices(session).single { it.id == windows }.online)
        } finally {
            events.cancel()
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
