package com.uscreen

import org.junit.Assert.assertEquals
import org.junit.Test

class AudioPacingTest {
    private val ms = AudioPacing.SAMPLE_RATE / 1000
    private val shortWait = 100_000_000L

    private fun nothing() = AudioPacing.Step(0, 0)

    @Test fun aSteadyLinkKeepsTheShortDelay() {
        val pacing = AudioPacing()
        assertEquals(AudioPacing.Step(0, 50 * ms), pacing.next(0, 0, 0))
        repeat(100) { assertEquals(nothing(), pacing.next(50 * ms, 5 * ms, 5_000_000)) }
        assertEquals(50 * ms, pacing.targetFrames)
    }

    @Test fun eachGapAllowsMoreDelayUpToTheLimit() {
        val pacing = AudioPacing()
        pacing.next(0, 0, 0)
        val targets = List(4) { pacing.next(0, 0, shortWait).silenceFrames / ms }
        assertEquals(listOf(100, 200, 250, 250), targets)
    }

    @Test fun soundThatArrivedLateIsUsedInsteadOfSilence() {
        val pacing = AudioPacing()
        pacing.next(0, 0, 0)
        assertEquals(AudioPacing.Step(0, 30 * ms), pacing.next(0, 70 * ms, shortWait))
    }

    @Test fun startingAgainAfterSilenceIsNotAGap() {
        val pacing = AudioPacing()
        pacing.next(0, 0, 0)
        assertEquals(AudioPacing.Step(0, 50 * ms), pacing.next(0, 0, AudioPacing.IDLE_NS))
        assertEquals(50 * ms, pacing.targetFrames)
    }

    @Test fun beingFarBehindIsSkippedDownToTheTarget() {
        val pacing = AudioPacing()
        pacing.next(0, 0, 0)
        assertEquals(nothing(), pacing.next(80 * ms, 50 * ms, 0))
        assertEquals(AudioPacing.Step(81 * ms, 0), pacing.next(50 * ms, 81 * ms, 0))
        // Only what is unread can be skipped, never what the player has.
        assertEquals(AudioPacing.Step(51 * ms, 0), pacing.next(80 * ms, 51 * ms, 0))
    }
}
