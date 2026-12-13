package com.uscreen

import kotlin.math.roundToInt

/**
 * Landscape resolution and physical size (in millimetres) reported to the host
 * for EDID generation and virtual display sizing.
 */
data class DisplayArea(
    val width: Int,
    val height: Int,
    val widthMm: Int,
    val heightMm: Int,
) {
    companion object {
        private const val MIN_WIDTH = 640
        private const val MIN_HEIGHT = 480

        /**
         * Compute the landscape [DisplayArea] for a surface of `(surfaceW, surfaceH)`
         * inside a physical panel of `(realW, realH)` pixels at `(xdpi, ydpi)`.
         * Dimensions are rounded down to even pixels for NV12/H.264/HEVC encoding.
         */
        fun forSurface(
            surfaceW: Int,
            surfaceH: Int,
            realW: Int,
            realH: Int,
            xdpi: Float,
            ydpi: Float,
        ): DisplayArea? {
            val realLong = maxOf(realW, realH)
            val realShort = minOf(realW, realH)
            if (realLong <= 0 || realShort <= 0) return null

            val width = maxOf(surfaceW, surfaceH) and 1.inv()
            val height = minOf(surfaceW, surfaceH) and 1.inv()
            if (width < MIN_WIDTH || height < MIN_HEIGHT) return null

            val mmA = if (xdpi > 1f) realW / xdpi * 25.4f else 0f
            val mmB = if (ydpi > 1f) realH / ydpi * 25.4f else 0f
            val panelLongMm = maxOf(mmA, mmB)
            val panelShortMm = minOf(mmA, mmB)

            val widthMm = (panelLongMm * (width.toFloat() / realLong)).roundToInt()
            val heightMm = (panelShortMm * (height.toFloat() / realShort)).roundToInt()
            return DisplayArea(width, height, widthMm, heightMm)
        }
    }
}
