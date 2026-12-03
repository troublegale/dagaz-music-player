package io.dagaz.player

import io.dagaz.player.api.PlaybackState
import io.dagaz.player.api.Repeat
import io.dagaz.player.playback.PlaybackFence
import org.junit.Assert.*
import org.junit.Test
import java.util.UUID

class DevicePlaybackTest {
    @Test fun reconcileBeforeProgress() {
        val phone = UUID.randomUUID()
        val track = UUID.randomUUID()
        val old = PlaybackState(7, phone, track, listOf(track, track), listOf(1, 0), 1,
            1400, false, Repeat.all, 17, 3)
        val fence = PlaybackFence(phone)
        assertNull(fence.report(1400, false))
        assertEquals(PlaybackFence.Decision.Apply, fence.reconcile(old))
        assertEquals(1, fence.report(1420, false)?.queueIndex)
        fence.disconnect()
        assertNull(fence.report(1600, false))
        fence.localChange()
        assertEquals(PlaybackFence.Decision.PublishLocal, fence.reconcile(old))
        assertNull(fence.report(1800, false))
        fence.disconnect()
        val newer = old.copy(epoch = 8, ownerDeviceId = UUID.randomUUID(), lastReportSequence = 0)
        assertEquals(PlaybackFence.Decision.Stop, fence.reconcile(newer))
        assertNull(fence.report(1800, false))
        val operation = UUID.randomUUID()
        assertFalse(fence.start(operation, old))
        val waiting = old.copy(epoch = 9, paused = true, lastReportSequence = 0)
        assertEquals(PlaybackFence.Decision.Apply, fence.reconcile(waiting))
        assertTrue(fence.start(operation, waiting.copy(paused = false)))
        assertFalse(fence.start(operation, waiting.copy(paused = false)))
    }
}
