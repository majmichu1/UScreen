package com.uscreen

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Build
import android.util.Log
import java.io.DataInputStream
import java.io.IOException
import java.net.Socket

/**
 * Plays the computer's sound. Bare 48 kHz stereo, 16 bit little endian, on a
 * port of its own: no codec, no framing. The host says over the control
 * channel when there is something to connect to.
 */
class AudioReceiver {
    companion object {
        const val TAG = "UScreenAudio"
        const val HOST = "127.0.0.1"
        const val PORT = 8898
        private const val RECONNECT_DELAY_MS = 1000L
        /** 5 ms, the size the computer plays in. */
        private const val CHUNK_BYTES = 240 * AudioPacing.FRAME_BYTES
        private const val LOG_EVERY_NS = 10_000_000_000L
    }

    /// Session token; written as the first 64 bytes on the socket. The host
    /// sends nothing until it has seen it.
    @Volatile var token: String? = null

    private var session: Session? = null

    @Synchronized
    fun start() {
        if (session != null) return
        session = Session().also { it.start() }
    }

    @Synchronized
    fun stop() {
        session?.close()
        session = null
    }

    /** One start/stop cycle, so a stopped one can never touch the next. */
    private inner class Session : Thread("uscreen-audio") {
        @Volatile private var open = true
        @Volatile private var socket: Socket? = null

        fun close() {
            open = false
            interrupt()
            // What actually ends a blocked read.
            try { socket?.close() } catch (_: Exception) {}
        }

        override fun run() {
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
            while (open) {
                try {
                    Socket(HOST, PORT).use { s ->
                        socket = s
                        // close() may have run before there was a socket.
                        if (open) receive(s)
                    }
                } catch (e: Exception) {
                    if (open) Log.i(TAG, "Sound interrupted: ${e.message}")
                }
                if (!open) break
                try { sleep(RECONNECT_DELAY_MS) } catch (_: InterruptedException) {}
            }
        }

        private fun receive(s: Socket) {
            s.tcpNoDelay = true
            // Small, so that what piles up is seen and skipped here.
            s.receiveBufferSize = 64 * 1024
            token?.let { t ->
                s.getOutputStream().apply {
                    write(t.toByteArray(Charsets.US_ASCII))
                    flush()
                }
            }
            val track = newTrack()
            try {
                track.play()
                play(DataInputStream(s.getInputStream()), track)
            } finally {
                track.release()
            }
        }

        private fun play(input: DataInputStream, track: AudioTrack) {
            val pacing = AudioPacing()
            val chunk = ByteArray(CHUNK_BYTES)
            val silence = ByteArray(AudioPacing.MAX_FRAMES * AudioPacing.FRAME_BYTES)
            // Frames, like the player's own count. Both wrap after a day,
            // which the subtraction below survives.
            var written = 0
            var starts = 0
            var skipped = 0
            var loggedAt = System.nanoTime()
            Log.i(TAG, "Connected")
            while (open) {
                val before = System.nanoTime()
                input.readFully(chunk)
                val now = System.nanoTime()
                val step = pacing.next(
                    playing = written - track.playbackHeadPosition,
                    unread = input.available() / AudioPacing.FRAME_BYTES,
                    waitedNs = now - before,
                )
                if (step.skipFrames > 0) {
                    skipped += step.skipFrames
                    skip(input, step.skipFrames * AudioPacing.FRAME_BYTES)
                }
                if (step.silenceFrames > 0) {
                    starts++
                    written += write(track, silence, step.silenceFrames * AudioPacing.FRAME_BYTES)
                }
                written += write(track, chunk, CHUNK_BYTES)

                if (now - loggedAt >= LOG_EVERY_NS) {
                    loggedAt = now
                    val waiting = written - track.playbackHeadPosition +
                        input.available() / AudioPacing.FRAME_BYTES
                    Log.i(TAG, "waiting=${ms(waiting)} target=${ms(pacing.targetFrames)} " +
                        "starts=$starts skipped=${ms(skipped)}")
                }
            }
        }

        private fun ms(frames: Int) = "${frames / (AudioPacing.SAMPLE_RATE / 1000)}ms"

        private fun skip(input: DataInputStream, bytes: Int) {
            var left = bytes
            while (left > 0) {
                val n = input.skipBytes(left)
                if (n <= 0) throw IOException("Stream closed")
                left -= n
            }
        }

        /** Blocks until all of it is in the player. Returns the frames written. */
        private fun write(track: AudioTrack, data: ByteArray, size: Int): Int {
            var done = 0
            while (done < size) {
                val n = track.write(data, done, size - done)
                // Dead after the audio server restarts; reconnecting makes a new one.
                if (n <= 0) throw IOException("AudioTrack.write returned $n")
                done += n
            }
            return size / AudioPacing.FRAME_BYTES
        }

        private fun newTrack(): AudioTrack {
            val minimum = AudioTrack.getMinBufferSize(
                AudioPacing.SAMPLE_RATE,
                AudioFormat.CHANNEL_OUT_STEREO,
                AudioFormat.ENCODING_PCM_16BIT,
            )
            val track = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(AudioPacing.SAMPLE_RATE)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                        .build()
                )
                .setBufferSizeInBytes(maxOf(minimum, AudioPacing.BUFFER_FRAMES * AudioPacing.FRAME_BYTES))
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
            if (track.state != AudioTrack.STATE_INITIALIZED) {
                track.release()
                throw IOException("AudioTrack did not initialize")
            }
            // The system may have made it larger, and it fills up before it blocks.
            track.setBufferSizeInFrames(AudioPacing.BUFFER_FRAMES)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                // Otherwise the first sound waits until the buffer is full.
                track.setStartThresholdInFrames(AudioPacing.START_FRAMES)
            }
            return track
        }
    }
}
