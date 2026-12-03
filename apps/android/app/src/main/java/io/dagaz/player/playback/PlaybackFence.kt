package io.dagaz.player.playback

import io.dagaz.player.api.PlaybackReport
import io.dagaz.player.api.PlaybackState
import java.util.UUID

internal class PlaybackFence(private val device: UUID) {
    enum class Decision { Apply, Keep, Stop, PublishLocal, Ignore }

    var state: PlaybackState? = null
        private set
    var online = false
        private set
    private var sequence = 0L
    private var dirty = false
    private var publishing = false
    private var started: Pair<Long, UUID>? = null

    fun localChange() { dirty = true }
    fun finishPublish() { publishing = false }
    fun disconnect() {
        online = false
        dirty = dirty || publishing
        publishing = false
    }

    fun reconcile(next: PlaybackState): Decision {
        val old = state
        val same = old?.epoch == next.epoch && old.ownerDeviceId == next.ownerDeviceId
        if (online && old != null && (old.epoch > next.epoch ||
                (same && old.lastReportSequence > next.lastReportSequence))) return Decision.Ignore
        val owner = next.ownerDeviceId == device
        val publish = !online && same && owner && dirty
        sequence = if (same) maxOf(sequence, next.lastReportSequence) else next.lastReportSequence
        if (!same) started = null
        state = next
        online = true
        dirty = false
        publishing = owner && (publish || publishing)
        return when {
            publish -> Decision.PublishLocal
            !owner -> Decision.Stop
            same -> Decision.Keep
            else -> Decision.Apply
        }
    }

    fun start(operation: UUID, next: PlaybackState): Boolean {
        if (!online || state?.epoch != next.epoch || state?.ownerDeviceId != device
            || next.ownerDeviceId != device || next.trackId == null || started?.first == next.epoch) return false
        started = next.epoch to operation
        state = next
        return true
    }

    fun report(position: Long, paused: Boolean): PlaybackReport? {
        val current = state ?: return null
        if (!online || publishing || current.ownerDeviceId != device || sequence == Long.MAX_VALUE) return null
        return PlaybackReport(current.epoch, ++sequence, current.trackId ?: return null,
            current.queueIndex ?: return null, position, paused)
    }
}
