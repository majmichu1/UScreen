package com.uscreen

private const val ARRIVAL_RING = 1024

internal class FrameTimings(private val log: (String) -> Unit) {
    // Arrival, release and callback run on three different threads.
    private val arrivalSeq = IntArray(ARRIVAL_RING)
    private val arrivalNanos = LongArray(ARRIVAL_RING)
    private var arrivalWrite = 0
    private val renderNanos = LongArray(ARRIVAL_RING)
    private val callbackNanos = LongArray(ARRIVAL_RING)
    private val releaseNanos = LongArray(ARRIVAL_RING)
    private var decodeSumUs = 0L
    private var presentSumUs = 0L
    private var callbackDelaySumUs = 0L
    private var callbackCount = 0
    private var splitCount = 0
    private var lastInvalidLogNanos = 0L
    private var lastSplitLogNanos = 0L

    @Synchronized
    fun resetHistory() {
        arrivalNanos.fill(0)
        arrivalWrite = 0
        decodeSumUs = 0
        presentSumUs = 0
        callbackDelaySumUs = 0
        callbackCount = 0
        splitCount = 0
    }

    @Synchronized
    fun pauseSummary(now: Long): String {
        val history = (0 until ARRIVAL_RING).map { (arrivalWrite + it) % ARRIVAL_RING }
            .filter { arrivalNanos[it] != 0L }
        val slots = history.filter { now - arrivalNanos[it] in 0..8_000_000_000L }
        val latest = history.lastOrNull()
        val rendered = slots.filter { renderNanos[it] != 0L }
        val renderDelays = rendered.map { renderNanos[it] - arrivalNanos[it] }.sorted()
        val callbackDelays = rendered.map { callbackNanos[it] - renderNanos[it] }.sorted()
        fun ms(nanos: Long?) = nanos?.let { (it / 1_000_000).toString() } ?: "n/a"
        fun percentiles(samples: List<Long>): String {
            if (samples.isEmpty()) return "n/a"
            fun pct(p: Int) = ms(samples[((samples.size * p + 99) / 100) - 1])
            return "${pct(50)}/${pct(95)}/${ms(samples.last())}"
        }
        val gap = history.zipWithNext().filter { (_, b) -> now - arrivalNanos[b] in 0..8_000_000_000L }
            .maxOfOrNull { (a, b) -> arrivalNanos[b] - arrivalNanos[a] }
        val steps = slots.zipWithNext { a, b -> arrivalSeq[b] - arrivalSeq[a] }
        val missing = steps.sumOf { if (it > 1) it.toLong() - 1 else 0L }
        val discontinuities = steps.count { it <= 0 }
        return "last 8s arrivals=${slots.size} last_seq=${latest?.let { Integer.toUnsignedLong(arrivalSeq[it]) }} " +
            "arrival_gap_max_ms=${ms(gap)} last_arrival_age_ms=${ms(latest?.let { now - arrivalNanos[it] })} " +
            "seq_resets_or_duplicates=$discontinuities missing_seq=$missing missing_render=${slots.size - rendered.size} samples=${rendered.size} " +
            "arrival_to_render_ms(p50/p95/max)=${percentiles(renderDelays)} " +
            "render_to_callback_ms(p50/p95/max)=${percentiles(callbackDelays)}"
    }

    private fun slotFor(seq: Int): Int {
        for (n in 0 until ARRIVAL_RING) {
            val i = (arrivalWrite - 1 - n + ARRIVAL_RING) % ARRIVAL_RING
            if (arrivalSeq[i] == seq && arrivalNanos[i] != 0L) return i
        }
        return -1
    }

    @Synchronized
    fun noteReleased(seq: Int, now: Long) {
        val i = slotFor(seq)
        if (i >= 0) releaseNanos[i] = now
    }

    @Synchronized
    fun noteArrival(seq: Int, now: Long) {
        val i = arrivalWrite
        renderNanos[i] = 0L
        callbackNanos[i] = 0L
        releaseNanos[i] = 0L
        arrivalSeq[i] = seq
        arrivalNanos[i] = now
        arrivalWrite = (i + 1) % ARRIVAL_RING
    }

    /** Keep decode_us on the wire compatible with hosts measuring arrival to callback. */
    @Synchronized
    fun onRendered(seq: Int, renderedAt: Long, callbackAt: Long): Int {
        val i = slotFor(seq)
        if (i < 0) return -1
        val arrivedAt = arrivalNanos[i]
        if (callbackAt < arrivedAt) return -1
        val callbackUs = ((callbackAt - arrivedAt) / 1000L).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        if (renderedAt < arrivedAt || renderedAt > callbackAt) {
            if (callbackAt - lastInvalidLogNanos > 5_000_000_000L) {
                log("Frame timing unavailable: render timestamp outside arrival-to-callback interval")
                lastInvalidLogNanos = callbackAt
            }
            return callbackUs
        }
        renderNanos[i] = renderedAt
        callbackNanos[i] = callbackAt
        val releasedAt = releaseNanos[i]
        if (releasedAt in arrivedAt..renderedAt) {
            decodeSumUs += (releasedAt - arrivedAt) / 1000L
            presentSumUs += (renderedAt - releasedAt) / 1000L
            splitCount++
        }
        callbackDelaySumUs += (callbackAt - renderedAt) / 1000L
        callbackCount++
        if (callbackAt - lastSplitLogNanos > 5_000_000_000L) {
            if (splitCount > 0) {
                log("on-device split: decode ${decodeSumUs / splitCount / 1000.0}ms " +
                    "present ${presentSumUs / splitCount / 1000.0}ms ($splitCount frames)")
            }
            log("render callback delay: ${callbackDelaySumUs / callbackCount / 1000.0}ms " +
                "($callbackCount callbacks)")
            lastSplitLogNanos = callbackAt
            decodeSumUs = 0
            presentSumUs = 0
            splitCount = 0
            callbackDelaySumUs = 0
            callbackCount = 0
        }
        return callbackUs
    }
}
