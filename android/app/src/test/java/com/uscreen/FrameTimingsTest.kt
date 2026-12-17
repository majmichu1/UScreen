package com.uscreen

import org.junit.Assert.assertTrue
import org.junit.Assert.assertEquals
import org.junit.Test

class FrameTimingsTest {
    @Test fun markedWindowSeparatesCallbackDelayAndMissingEvidence() {
        val timings = FrameTimings {}
        timings.noteArrival(3, 1_000_000_000)
        timings.noteArrival(5, 1_050_000_000)
        timings.onRendered(3, 1_020_000_000, 1_820_000_000)
        val report = timings.pauseSummary(2_000_000_000)
        assertTrue(report.contains("missing_seq=1 missing_render=1 samples=1"))
        assertTrue(report.contains("arrival_to_render_ms(p50/p95/max)=20/20/20"))
        assertTrue(report.contains("render_to_callback_ms(p50/p95/max)=800/800/800"))
        val stale = timings.pauseSummary(12_000_000_000)
        assertTrue(stale.contains("arrivals=0 last_seq=5"))
        assertTrue(stale.contains("last_arrival_age_ms=10950"))
        timings.noteArrival(6, 12_000_000_000)
        assertTrue(timings.pauseSummary(12_100_000_000).contains("arrival_gap_max_ms=10950"))
        timings.resetHistory()
        assertTrue(timings.pauseSummary(2_000_000_000).contains("arrivals=0"))
    }

    @Test fun batchedCallbackKeepsRenderAndDeliveryTimesSeparate() {
        val lines = mutableListOf<String>()
        val timings = FrameTimings { lines.add(it) }
        timings.noteArrival(7, 6_000_000_000)
        timings.noteReleased(7, 6_015_000_000)
        assertEquals(820_000, timings.onRendered(7, 6_020_000_000, 6_820_000_000))
        assertEquals(listOf(
            "on-device split: decode 15.0ms present 5.0ms (1 frames)",
            "render callback delay: 800.0ms (1 callbacks)"
        ), lines)
    }

    @Test fun invalidRenderTimePreservesTheLegacyCallbackTime() {
        val lines = mutableListOf<String>()
        val timings = FrameTimings { lines.add(it) }
        timings.noteArrival(1, 100_000)
        assertEquals(5_999_900, timings.onRendered(1, 99_000, 6_000_000_000))
        assertEquals(100, timings.onRendered(1, 201_000, 200_000))
        assertTrue(timings.pauseSummary(200_000).contains("missing_render=1 samples=0"))
        assertEquals(-1, timings.onRendered(1, 101_000, 99_000))
        for (seq in 2..1025) timings.noteArrival(seq, 110_000)
        assertEquals(-1, timings.onRendered(1, 120_000, 200_000))
        assertEquals(90, timings.onRendered(1025, 120_000, 200_000))
        assertEquals(listOf("Frame timing unavailable: render timestamp outside arrival-to-callback interval"), lines)
    }
}
