package com.uscreen

/**
 * How much sound waits on the tablet, for one connection.
 *
 * The computer's clock and the tablet's never run at exactly the same speed,
 * and a busy link delivers in bursts. Too little waiting and every hiccup is
 * a gap; too much and the sound trails the picture for good, because nothing
 * ever plays faster to catch up.
 *
 * So it starts low, which is enough over the cable, and doubles each time the
 * link leaves the player dry, as Wi-Fi does. It does not shrink again: the
 * next hiccup would only bring the gap back. A new connection starts over.
 */
class AudioPacing {
    companion object {
        const val SAMPLE_RATE = 48_000
        /** Two channels of 16 bits. */
        const val FRAME_BYTES = 4
        private const val MS = SAMPLE_RATE / 1000

        const val START_FRAMES = 50 * MS
        const val MAX_FRAMES = 250 * MS
        /** How far above the target the sound may run before some is skipped. */
        const val SLACK_FRAMES = 80 * MS
        /** What the player itself holds; the rest waits in the socket. */
        const val BUFFER_FRAMES = 80 * MS
        /** A longer wait is the computer playing nothing, not a bad link. */
        const val IDLE_NS = 2_000_000_000L
    }

    /** What to do before playing the next sound. */
    data class Step(val skipFrames: Int, val silenceFrames: Int)

    var targetFrames = START_FRAMES
        private set
    private var started = false

    /**
     * @param playing frames the player still has; 0 or less once it ran dry
     * @param unread frames that arrived and were not read yet
     * @param waitedNs how long the last read had to wait
     */
    fun next(playing: Int, unread: Int, waitedNs: Long): Step {
        val dry = playing <= 0
        if (dry && started && waitedNs < IDLE_NS) {
            targetFrames = minOf(targetFrames * 2, MAX_FRAMES)
        }
        started = true
        val waiting = maxOf(playing, 0) + unread
        val skip = if (waiting > targetFrames + SLACK_FRAMES) minOf(unread, waiting - targetFrames) else 0
        // Silence only for what the sound that is already here does not cover.
        val silence = if (dry) maxOf(0, targetFrames - (unread - skip)) else 0
        return Step(skip, silence)
    }
}
