package io.dagaz.player

import android.content.ComponentName
import android.content.Context
import android.os.SystemClock
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.session.MediaController
import androidx.media3.session.SessionToken
import androidx.test.core.app.ActivityScenario
import androidx.test.core.app.ApplicationProvider
import androidx.test.platform.app.InstrumentationRegistry
import io.dagaz.player.api.*
import io.dagaz.player.auth.Credentials
import io.dagaz.player.playback.DevicePlaybackController
import io.dagaz.player.playback.PlaybackService
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import okio.Buffer
import org.junit.Assert.*
import org.junit.Test
import java.io.File
import java.net.InetAddress
import java.security.KeyStore
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

@UnstableApi
class DeviceHandoffTest {
    @Test fun offlinePhoneYields() {
        val context = ApplicationProvider.getApplicationContext<Context>()
        val profile = File(context.noBackupFilesDir, "connection.json")
        requireEmptyConnectionFixture(profile)
        val phone = UUID.randomUUID()
        val other = UUID.randomUUID()
        val id = UUID.randomUUID()
        val bytes = InstrumentationRegistry.getInstrumentation().context.assets.open("profiles/low.mp3").use { it.readBytes() }
        val hash = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
        val track = Track(id, 1, "handoff.mp3", durationMs = 30_000, format = AudioFormat.mp3,
            originalBytes = bytes.size.toLong(), readyQualities = listOf(Quality.original))
        val initial = PlaybackState(5, phone, id, listOf(id, id), listOf(1, 0), 1,
            3000, false, Repeat.off, 19, 0)
        val current = AtomicReference(initial)
        val sockets = LinkedBlockingQueue<WebSocket>()
        val acks = LinkedBlockingQueue<PlaybackAck>()
        val reports = LinkedBlockingQueue<PlaybackReport>()
        val starts = AtomicInteger()
        val startedAt = AtomicReference(0L)
        val token = "e".repeat(64)
        fun json(body: String) = MockResponse().setHeader("Content-Type", "application/json").setBody(body)
        fun event(type: String, state: PlaybackState, operation: UUID? = null, epoch: Long? = null) =
            Wire.json.encodeToString(PlaybackEvent(type, state, operation, epoch))

        MockWebServer().use { server ->
            server.dispatcher = object : Dispatcher() {
                override fun dispatch(request: RecordedRequest): MockResponse {
                    if (request.getHeader("Authorization") != "Bearer $token") return MockResponse().setResponseCode(401)
                    return when (request.path?.substringBefore('?')) {
                        "/api/v1/events" -> MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                            override fun onOpen(webSocket: WebSocket, response: Response) { sockets.offer(webSocket) }
                            override fun onClosing(webSocket: WebSocket, code: Int, reason: String) { webSocket.close(1000, null) }
                        })
                        "/api/v1/playback" -> json(Wire.json.encodeToString(current.get()))
                        "/api/v1/playback/reports" -> {
                            reports.offer(Wire.json.decodeFromString(request.body.readUtf8()))
                            json(Wire.json.encodeToString(current.get()))
                        }
                        "/api/v1/playback/acks" -> {
                            acks.offer(Wire.json.decodeFromString(request.body.readUtf8()))
                            json(Wire.json.encodeToString(current.get()))
                        }
                        "/api/v1/tracks/$id" -> json(Wire.json.encodeToString(track))
                        "/api/v1/tracks/$id/media" -> {
                            val response = MockResponse().setHeader("ETag", "\"$hash\"")
                                .setHeader("X-Content-SHA256", hash).setHeader("X-Effective-Quality", "original")
                                .setHeader("Accept-Ranges", "bytes").setHeader("Content-Type", "audio/mpeg")
                            if (request.method == "HEAD") response.setHeader("Content-Length", bytes.size)
                            else {
                                val range = request.getHeader("Range")?.removePrefix("bytes=")?.split("-", limit = 2)
                                val start = range?.first()?.toInt() ?: 0
                                val end = range?.getOrNull(1)?.toIntOrNull()?.coerceAtMost(bytes.lastIndex) ?: bytes.lastIndex
                                if (range != null) response.setResponseCode(206).setHeader("Content-Range", "bytes $start-$end/${bytes.size}")
                                response.setBody(Buffer().write(bytes, start, end - start + 1))
                            }
                        }
                        "/api/v1/devices", "/api/v1/tracks" -> json("""{"items":[],"next_cursor":null}""")
                        else -> MockResponse().setResponseCode(404)
                    }
                }
            }
            server.start(InetAddress.getByName("127.0.0.1"), 0)
            val base = server.url("/").newBuilder().host("127.0.0.1").build().toString()
            Credentials(context).save(Session(base, phone, token))
            val scenario = ActivityScenario.launch(MainActivity::class.java)
            val controller = main {
                MediaController.Builder(context, SessionToken(context, ComponentName(context, PlaybackService::class.java))).buildAsync()
            }.get(10, TimeUnit.SECONDS)
            try {
                main {
                    controller.addListener(object : Player.Listener {
                        override fun onIsPlayingChanged(isPlaying: Boolean) {
                            if (isPlaying) {
                                starts.incrementAndGet()
                                startedAt.set(controller.currentPosition)
                            }
                        }
                    })
                }
                val first = requireNotNull(sockets.poll(10, TimeUnit.SECONDS))
                first.send(event("playback_state", initial))
                assertEquals(1, requireNotNull(reports.poll(12, TimeUnit.SECONDS)).queueIndex)
                assertTrue(main { controller.isPlaying })
                first.close(1001, "test reconnect")
                val second = requireNotNull(sockets.poll(10, TimeUnit.SECONDS))
                reports.clear()
                assertNull("position leaked before the reconnect snapshot", reports.poll(1400, TimeUnit.MILLISECONDS))
                assertTrue(main { controller.isPlaying })
                val remote = initial.copy(epoch = 6, ownerDeviceId = other)
                current.set(remote)
                second.send(event("playback_state", remote))
                await("phone kept playing after new owner") { main { !controller.isPlaying && controller.mediaItemCount == 0 } }
                val operation = UUID.randomUUID()
                val prepare = remote.copy(epoch = 7, ownerDeviceId = phone, positionMs = 6000)
                second.send(event("prepare", prepare, operation, 6))
                assertEquals(AckPhase.ready, requireNotNull(acks.poll(10, TimeUnit.SECONDS)).phase)
                assertFalse(main { controller.isPlaying })
                val before = starts.get()
                current.set(prepare.copy(paused = true))
                second.send(event("playback_state", current.get()))
                current.set(prepare)
                val start = event("start", prepare, operation, 7)
                second.send(start)
                second.send(start)
                assertEquals(AckPhase.started, requireNotNull(acks.poll(8, TimeUnit.SECONDS)).phase)
                val report = requireNotNull(reports.poll(8, TimeUnit.SECONDS))
                assertEquals(7L, report.epoch)
                assertEquals(1, report.queueIndex)
                assertEquals(before + 1, starts.get())
                assertTrue("start position ${startedAt.get()}", kotlin.math.abs(startedAt.get() - 6000) <= 500)
                assertTrue(DevicePlaybackController.ui.value.connected)
                second.send(event("stop", initial, UUID.randomUUID(), 5))
                acks.poll(500, TimeUnit.MILLISECONDS)?.let { duplicate ->
                    assertEquals(operation, duplicate.operationId)
                    assertEquals(7L, duplicate.epoch)
                    assertEquals(AckPhase.started, duplicate.phase)
                }
                assertTrue(main { controller.isPlaying })

                val reassigned = remote.copy(epoch = 8)
                current.set(reassigned)
                second.send(event("playback_state", reassigned))
                await("phone did not yield after the second transfer") {
                    main { !controller.isPlaying && controller.mediaItemCount == 0 }
                }
                val missing = UUID.randomUUID()
                val failedOperation = UUID.randomUUID()
                val unavailable = prepare.copy(epoch = 9, trackId = missing, queue = listOf(missing),
                    playOrder = listOf(0), queueIndex = 0)
                second.send(event("prepare", unavailable, failedOperation, 8))
                val failure = requireNotNull(acks.poll(11, TimeUnit.SECONDS))
                assertEquals(failedOperation, failure.operationId)
                assertEquals(AckPhase.failed, failure.phase)
                assertFalse(main { controller.isPlaying })
            } finally {
                main { controller.release() }
                scenario.close()
                context.stopService(android.content.Intent(context, PlaybackService::class.java))
                android.util.AtomicFile(profile).delete()
                KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry("dagaz.connection") }
            }
        }
    }

    private fun await(label: String, ready: () -> Boolean) {
        val until = SystemClock.elapsedRealtime() + 10_000
        while (!ready()) {
            assertTrue(label, SystemClock.elapsedRealtime() < until)
            Thread.sleep(30)
        }
    }

    private fun <T> main(block: () -> T): T {
        val result = AtomicReference<Result<T>>()
        InstrumentationRegistry.getInstrumentation().runOnMainSync { result.set(runCatching(block)) }
        return result.get().getOrThrow()
    }
}
