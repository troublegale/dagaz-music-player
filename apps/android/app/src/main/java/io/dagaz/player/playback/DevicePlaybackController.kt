package io.dagaz.player.playback

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ShuffleOrder.DefaultShuffleOrder
import io.dagaz.player.api.*
import io.dagaz.player.auth.Credentials
import kotlinx.coroutines.*
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.ReceiveChannel
import kotlinx.coroutines.flow.*
import kotlinx.serialization.json.*
import java.util.UUID
import kotlin.random.Random

private const val MAX_RECONNECT_DELAY_MS = 5_000L

internal suspend fun awaitNetworkOrRetry(network: ReceiveChannel<Unit>, delayMs: Long): Boolean =
    withTimeoutOrNull(delayMs.coerceAtMost(MAX_RECONNECT_DELAY_MS)) { network.receive() } != null

internal data class DevicesUi(
    val devices: List<Device> = emptyList(),
    val owner: UUID? = null,
    val self: UUID? = null,
    val connected: Boolean = false,
    val canTransfer: Boolean = false,
    val confirmTakeover: Boolean = false,
    val message: String? = null,
)

@UnstableApi
internal class DevicePlaybackController(
    private val context: Context,
    private val player: ExoPlayer,
    private val materialize: (MediaItem) -> MediaItem,
) {
    companion object {
        private val mutableUi = MutableStateFlow(DevicesUi())
        val ui = mutableUi.asStateFlow()
        val visible = MutableStateFlow(false)
        val catalogChanges = MutableSharedFlow<Unit>(extraBufferCapacity = 1)
    }

    private data class Offer(val items: List<MediaItem>, val update: QueueUpdate)
    private data class Phase(val operation: UUID, val epoch: Long)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var connection: Job? = null
    private var phaseJob: Job? = null
    private var sending: Job? = null
    private var listing: Job? = null
    private var reporting: Job? = null
    private var phase: Phase? = null
    private var ready: Phase? = null
    private var stopped: Pair<Phase, Long>? = null
    private var started: Phase? = null
    private var candidate: Offer? = null
    private var offered: Offer? = null
    private var seed: Long? = null
    private var session: Session? = null
    private var api: DagazApi? = null
    private var fence: PlaybackFence? = null
    private var publishing = false
    private var rejected: UUID? = null
    private var detached = false

    init {
        player.addListener(object : Player.Listener {
            override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) = watchVisibility()
            override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
                if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO && phase == null
                    && fence?.online == true && fence?.state?.ownerDeviceId == session?.deviceId
                    && fence?.state?.queueIndex != player.currentMediaItemIndex
                ) submit(PlaybackAction.next)
            }
            override fun onPlaybackStateChanged(playbackState: Int) {
                if (playbackState == Player.STATE_ENDED && phase == null && fence?.online == true
                    && fence?.state?.ownerDeviceId == session?.deviceId
                ) submit(PlaybackAction.next)
                watchVisibility()
            }
        })
        scope.launch { visible.collect { watchVisibility() } }
        scope.launch { while (isActive) { delay(1000); report() } }
    }

    private fun watchVisibility() {
        if (detached || rejected == session?.deviceId && rejected != null) return
        if (visible.value || (player.playWhenReady && player.mediaItemCount != 0) || phase != null) {
            if (connection?.isActive != true) connection = scope.launch { connect() }
        } else {
            connection?.cancel()
            connection = null
            fence?.disconnect()
            mutableUi.update { it.copy(connected = false) }
        }
    }

    private suspend fun connect() {
        val credentials = try { withContext(Dispatchers.IO) { Credentials(context).load() } }
        catch (_: ClientException) { return }
        if (credentials == null) return
        if (session?.deviceId != credentials.deviceId || session?.baseUrl != credentials.baseUrl) {
            session = credentials
            api = DagazApi(credentials.baseUrl)
            fence = PlaybackFence(credentials.deviceId)
            mutableUi.value = DevicesUi(self = credentials.deviceId)
        } else {
            session = credentials
        }
        val client = api ?: return
        val network = Channel<Unit>(Channel.CONFLATED)
        val connectivity = context.getSystemService(ConnectivityManager::class.java)
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(current: Network) {
                network.trySend(Unit)
            }
        }
        val watchingNetwork = connectivity != null &&
            runCatching { connectivity.registerDefaultNetworkCallback(callback) }.isSuccess
        var retry = 1000L
        try {
            while (currentCoroutineContext().isActive) {
                var reconciled = false
                try {
                    client.playbackEvents(credentials).collect { text ->
                        val event = withContext(Dispatchers.Default) { Wire.json.decodeFromString<PlaybackEvent>(text) }
                        if (!reconciled) {
                            if (event.type != "playback_state" || event.state == null) throw ClientException(Failure.InvalidResponse)
                            reconciled = true
                            retry = 1000
                            network.tryReceive()
                        }
                        event(event)
                    }
                } catch (error: CancellationException) {
                    throw error
                } catch (error: ClientException) {
                    if (error.failure == Failure.PairingRequired) {
                        rejected = credentials.deviceId
                        cancelPhase()
                        stopAudio()
                        mutableUi.update { it.copy(message = error.failure.label) }
                        return
                    }
                } catch (_: IllegalArgumentException) {
                    mutableUi.update { it.copy(message = Failure.InvalidResponse.label) }
                }
                fence?.disconnect()
                reporting?.cancel()
                if (phase != null || ready != null) cancelPhase()
                mutableUi.update { it.copy(connected = false) }
                retry = if (awaitNetworkOrRetry(network, retry + Random.nextLong(retry / 5 + 1))) 1000
                else (retry * 2).coerceAtMost(MAX_RECONNECT_DELAY_MS)
            }
        } finally {
            if (watchingNetwork) connectivity?.unregisterNetworkCallback(callback)
            network.close()
            fence?.disconnect()
            reporting?.cancel()
            mutableUi.update { it.copy(connected = false) }
        }
    }

    private fun event(event: PlaybackEvent) {
        val state = event.state
        val key = event.operationId?.let { id -> event.epoch?.takeIf { it > 0 }?.let { Phase(id, it) } }
        when (event.type) {
            "playback_state" -> if (state != null) reconcile(state)
            "prepare" -> if (key != null && state != null && fence?.state?.epoch == key.epoch
                && state.ownerDeviceId == session?.deviceId && state.epoch == key.epoch + 1) {
                if (ready == key) ack(key, AckPhase.ready)
                else if (phase != key) prepare(key, state, false)
            }
            "stop" -> if (key != null && fence?.state?.epoch == key.epoch
                && fence?.state?.ownerDeviceId == session?.deviceId) {
                val previous = stopped?.takeIf { it.first == key }?.second
                val position = previous ?: player.currentPosition.coerceAtLeast(0)
                if (previous == null) {
                    stopAudio()
                    stopped = key to position
                }
                ack(key, AckPhase.stopped, position)
            }
            "start" -> if (key != null && state != null && state.epoch == key.epoch) {
                if (started == key && fence?.state?.epoch == key.epoch) ack(key, AckPhase.started)
                else if (fence?.start(key.operation, state) == true) prepare(key, state, true)
            }
            "transfer_failed" -> {
                if (phase?.operation == event.operationId || ready?.operation == event.operationId) cancelPhase()
                if (state != null) reconcile(state)
                mutableUi.update { it.copy(message = "Перенос воспроизведения не завершён.") }
            }
            "device_revoked" -> throw ClientException(Failure.PairingRequired)
            "device_presence" -> refreshDevices()
            "catalog_changed" -> catalogChanges.tryEmit(Unit)
        }
    }

    private fun reconcile(state: PlaybackState) {
        val gate = fence ?: return
        val previous = gate.state
        val wasOnline = gate.online
        val decision = gate.reconcile(state)
        if (decision == PlaybackFence.Decision.Ignore) return
        mutableUi.update { it.copy(connected = true, owner = state.ownerDeviceId,
            canTransfer = state.ownerDeviceId != null && state.trackId != null,
            message = if (previous?.ownerDeviceId != state.ownerDeviceId) null else it.message) }
        if (!wasOnline) {
            refreshDevices()
            catalogChanges.tryEmit(Unit)
        }
        if (publishing && state.ownerDeviceId == session?.deviceId) return
        when (decision) {
            PlaybackFence.Decision.PublishLocal -> publishLocal(state)
            PlaybackFence.Decision.Stop -> {
                val preparing = (phase?.epoch == state.epoch || ready?.epoch == state.epoch)
                if (!preparing) {
                    cancelPhase()
                    if (player.mediaItemCount != 0) stopAudio()
                }
            }
            PlaybackFence.Decision.Apply -> {
                if ((phase?.epoch == state.epoch - 1 || ready?.epoch == state.epoch - 1)
                    && previous?.ownerDeviceId != state.ownerDeviceId && state.paused) return
                val changed = previous?.queueIndex != state.queueIndex || previous?.queue != state.queue
                    || previous?.ownerDeviceId != state.ownerDeviceId
                val seek = changed || previous?.positionMs != state.positionMs
                applyState(state, seek)
            }
            else -> Unit
        }
    }

    private fun prepare(key: Phase, state: PlaybackState, start: Boolean) {
        phaseJob?.cancel()
        phase = key
        phaseJob = scope.launch {
            try {
                withTimeout(if (start) 2500L else 9000L) {
                    applyState(state.copy(paused = true), true)
                    while (player.playbackState != Player.STATE_READY) {
                        player.playerError?.let { throw it }
                        delay(25)
                    }
                    if (start && !state.paused) {
                        player.play()
                        while (!player.isPlaying) {
                            player.playerError?.let { throw it }
                            delay(25)
                        }
                    }
                }
                if (start) {
                    started = key
                    ready = null
                    ack(key, AckPhase.started, player.currentPosition.coerceAtLeast(0))
                } else {
                    ready = key
                    ack(key, AckPhase.ready)
                }
            } catch (_: TimeoutCancellationException) {
                stopAudio()
                ack(key, AckPhase.failed)
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                stopAudio()
                ack(key, AckPhase.failed)
            } finally {
                if (phase == key) phase = null
            }
        }
    }

    private fun applyState(state: PlaybackState, seek: Boolean) {
        val index = state.queueIndex ?: run { stopAudio(); return }
        val credentials = session ?: return
        val offered = offered?.takeIf { it.update.queue == state.queue }
        val current = queueIds()
        if (state.paused) player.pause()
        if (current != state.queue || offered != null) {
            val items = offered?.items ?: state.queue.map { queueReference(it, credentials.baseUrl, Quality.original) }
            player.setMediaItems(items.map(materialize), index, state.positionMs)
            this.offered = null
            player.prepare()
        } else {
            if (seek && (player.currentMediaItemIndex != index ||
                    kotlin.math.abs(player.currentPosition - state.positionMs) > 30)) {
                player.seekTo(index, state.positionMs)
            }
            if (player.playbackState == Player.STATE_IDLE) player.prepare()
        }
        modes(state.repeat, state.shuffleSeed, state.playOrder)
        if (!state.paused) player.play()
    }

    private fun modes(repeat: Repeat, requestedSeed: Long?, order: List<Int>) {
        seed = requestedSeed
        player.repeatMode = when (repeat) {
            Repeat.off -> Player.REPEAT_MODE_OFF
            Repeat.one -> Player.REPEAT_MODE_ONE
            Repeat.all -> Player.REPEAT_MODE_ALL
        }
        if (requestedSeed != null) player.setShuffleOrder(DefaultShuffleOrder(order.toIntArray(), requestedSeed))
        player.shuffleModeEnabled = requestedSeed != null
    }

    private fun repeat() = when (player.repeatMode) {
        Player.REPEAT_MODE_ONE -> Repeat.one
        Player.REPEAT_MODE_ALL -> Repeat.all
        else -> Repeat.off
    }

    private fun queueIds(): List<UUID> = (0 until player.mediaItemCount).mapNotNull { index ->
        runCatching { UuidSerializer.parse(player.getMediaItemAt(index).mediaId) }.getOrNull()
    }

    private fun localQueue(position: Long, index: Int = player.currentMediaItemIndex): QueueUpdate {
        val ids = queueIds()
        val timeline = player.currentTimeline
        val order = buildList {
            var item = timeline.getFirstWindowIndex(player.shuffleModeEnabled)
            while (item != C.INDEX_UNSET && size < ids.size) {
                add(item)
                item = timeline.getNextWindowIndex(item, Player.REPEAT_MODE_OFF, player.shuffleModeEnabled)
            }
        }
        return QueueUpdate(ids, if (order.size == ids.size) order else ids.indices.toList(),
            index.takeIf { it in ids.indices }, position, repeat(), seed)
    }

    fun offer(items: List<MediaItem>, index: Int) {
        if (index !in items.indices) return
        val ids = items.map { UuidSerializer.parse(it.mediaId) }
        val current = fence?.state
        val requestedSeed = if (fence?.online == true) current?.shuffleSeed else seed
        val order = requestedSeed?.let { ids.indices.shuffled(Random(it)) } ?: ids.indices.toList()
        val offer = Offer(items, QueueUpdate(ids, order, index, 0,
            if (fence?.online == true) current?.repeat ?: Repeat.off else repeat(), requestedSeed))
        val owner = current?.ownerDeviceId
        if (fence?.online == true && owner != null && owner != session?.deviceId
            && mutableUi.value.devices.none { it.id == owner && it.online }) {
            candidate = offer
            mutableUi.update { it.copy(confirmTakeover = true) }
        } else playOffer(offer)
    }

    fun confirm(value: Boolean) {
        val next = candidate
        candidate = null
        mutableUi.update { it.copy(confirmTakeover = false) }
        if (value && next != null) playOffer(next)
    }

    private fun playOffer(offer: Offer) {
        if (fence?.online == true) {
            if (sending?.isActive == true || publishing) return
            offered = offer
            submit(PlaybackAction.play_here, Wire.json.encodeToJsonElement(offer.update).jsonObject)
        } else {
            fence?.localChange()
            player.setMediaItems(offer.items.map(materialize), requireNotNull(offer.update.queueIndex), 0)
            modes(offer.update.repeat, offer.update.shuffleSeed, offer.update.playOrder)
            player.prepare()
            player.play()
        }
    }

    fun transfer(target: UUID) = submit(PlaybackAction.transfer, buildJsonObject { put("target_device_id", target.toString()) })
    fun play() = action(PlaybackAction.resume) {
        if (player.playerError != null) player.prepare()
        player.play()
    }
    fun pause() = action(PlaybackAction.pause, local = player::pause)
    fun stop() = action(PlaybackAction.pause, local = ::stopAudio)
    fun next() = action(PlaybackAction.next, local = player::seekToNextMediaItem)
    fun previous() = action(PlaybackAction.previous, local = player::seekToPreviousMediaItem)
    fun seek(index: Int, position: Long) {
        val ms = if (position == C.TIME_UNSET) 0 else position.coerceAtLeast(0)
        if (fence?.online != true) {
            fence?.localChange()
            player.seekTo(index, if (position == C.TIME_UNSET) position else ms)
            return
        }
        val state = fence?.state ?: return
        if (index == player.currentMediaItemIndex) {
            submit(PlaybackAction.seek, buildJsonObject { put("position_ms", ms) })
        } else if (state.ownerDeviceId == session?.deviceId && index in state.queue.indices) {
            submit(PlaybackAction.replace_queue, Wire.json.encodeToJsonElement(
                QueueUpdate(state.queue, state.playOrder, index, ms, state.repeat, state.shuffleSeed)
            ).jsonObject)
        }
    }

    fun setModes(repeat: Repeat, shuffle: Boolean) {
        val current = fence?.state?.takeIf { fence?.online == true }
        val queue = current?.queue ?: queueIds()
        val existingSeed = if (current != null) current.shuffleSeed else seed
        val requestedSeed = if (shuffle) existingSeed ?: Random.nextLong() else null
        val order = when {
            requestedSeed == null -> queue.indices.toList()
            requestedSeed == existingSeed -> current?.playOrder ?: localQueue(0).playOrder
            else -> queue.indices.shuffled(Random(requestedSeed))
        }
        action(PlaybackAction.set_modes, buildJsonObject {
            put("repeat", repeat.name)
            put("shuffle_seed", requestedSeed?.let(::JsonPrimitive) ?: JsonNull)
            put("play_order", JsonArray(order.map(::JsonPrimitive)))
        }) { modes(repeat, requestedSeed, order) }
    }

    fun setRepeatMode(mode: Int) = setModes(when (mode) {
        Player.REPEAT_MODE_ONE -> Repeat.one
        Player.REPEAT_MODE_ALL -> Repeat.all
        else -> Repeat.off
    }, fence?.state?.takeIf { fence?.online == true }?.let { it.shuffleSeed != null } ?: player.shuffleModeEnabled)

    fun setShuffle(enabled: Boolean) = setModes(fence?.state?.takeIf { fence?.online == true }?.repeat ?: repeat(), enabled)

    private fun action(action: PlaybackAction, payload: JsonObject? = null, local: () -> Unit) {
        if (fence?.online == true) submit(action, payload)
        else {
            fence?.localChange()
            local()
        }
    }

    private fun submit(action: PlaybackAction, payload: JsonObject? = null) {
        val current = fence?.state ?: return
        val client = api ?: return
        val credentials = session ?: return
        if (fence?.online != true || sending?.isActive == true || publishing) return
        val command = PlaybackCommand(UUID.randomUUID(), current.epoch, action, payload)
        sending = scope.launch {
            try {
                try { client.playbackCommand(credentials, command) }
                catch (error: ClientException) {
                    if (error.failure != Failure.Unavailable) throw error
                    client.playbackCommand(credentials, command)
                }
            } catch (error: ClientException) {
                offered = null
                mutableUi.update { it.copy(message = error.failure.label) }
            }
        }
    }

    private fun publishLocal(state: PlaybackState) {
        val client = api ?: return
        val credentials = session ?: return
        val gate = fence ?: return
        val queue = localQueue(player.currentPosition.coerceAtLeast(0))
        val paused = !player.playWhenReady
        publishing = true
        scope.launch {
            try {
                val action = when {
                    queue.queueIndex != null -> PlaybackAction.replace_queue
                    paused -> PlaybackAction.pause
                    else -> PlaybackAction.resume
                }
                val payload = if (action == PlaybackAction.replace_queue) Wire.json.encodeToJsonElement(queue).jsonObject else null
                val result = client.playbackCommand(credentials, PlaybackCommand(UUID.randomUUID(), state.epoch, action, payload))
                val finalState = if (result.paused != paused && result.trackId != null) {
                    client.playbackCommand(credentials, PlaybackCommand(UUID.randomUUID(), result.epoch,
                        if (paused) PlaybackAction.pause else PlaybackAction.resume))
                } else result
                if (gate.online) gate.reconcile(finalState)
            } catch (error: ClientException) {
                if (gate.online) {
                    stopAudio()
                    val actual = try { client.playbackState(credentials) } catch (_: ClientException) { null }
                    if (actual != null && gate.online) {
                        gate.reconcile(actual)
                        if (actual.ownerDeviceId == credentials.deviceId) applyState(actual, true)
                    }
                }
                mutableUi.update { it.copy(message = error.failure.label) }
            } finally {
                publishing = false
                gate.finishPublish()
            }
        }
    }

    private fun report() {
        val gate = fence ?: return
        val state = gate.state ?: return
        val client = api ?: return
        val credentials = session ?: return
        val paused = !player.playWhenReady
        if (reporting?.isActive == true || phase != null || publishing || !gate.online || player.playbackState == Player.STATE_IDLE
            || state.trackId?.toString() != player.currentMediaItem?.mediaId
            || state.queueIndex != player.currentMediaItemIndex
            || (paused && state.paused && state.lastReportSequence > 0)
            || (!paused && !player.isPlaying)) return
        val report = gate.report(player.currentPosition.coerceAtLeast(0), paused) ?: return
        reporting = scope.launch { try { client.playbackReport(credentials, report) } catch (_: ClientException) {} }
    }

    private fun ack(key: Phase, phase: AckPhase, position: Long? = null) {
        val client = api ?: return
        val credentials = session ?: return
        scope.launch {
            val ack = PlaybackAck(key.operation, key.epoch, phase, position)
            try { client.playbackAck(credentials, ack) }
            catch (error: ClientException) {
                if (error.failure == Failure.Unavailable) {
                    try { client.playbackAck(credentials, ack) } catch (_: ClientException) {}
                }
            }
        }
    }

    fun refreshDevices() {
        val client = api ?: return
        val credentials = session ?: return
        if (listing?.isActive == true) return
        listing = scope.launch {
            try {
                val devices = client.devices(credentials)
                mutableUi.update { it.copy(devices = devices) }
            } catch (_: ClientException) {}
        }
    }

    private fun cancelPhase() {
        if (phase != null || ready != null) {
            phaseJob?.cancel()
            phase = null
            ready = null
            stopAudio()
        }
    }

    private fun stopAudio() {
        player.pause()
        player.stop()
        player.clearMediaItems()
    }

    fun detach() {
        detached = true
        connection?.cancel()
        connection = null
        sending?.cancel()
        reporting?.cancel()
        listing?.cancel()
        cancelPhase()
        stopAudio()
        fence = null
        session = null
        api = null
        offered = null
        candidate = null
        started = null
        stopped = null
        rejected = null
        mutableUi.value = DevicesUi()
    }

    fun attach() {
        detached = false
        watchVisibility()
    }

    fun release() {
        scope.cancel()
        mutableUi.value = DevicesUi()
    }
}
