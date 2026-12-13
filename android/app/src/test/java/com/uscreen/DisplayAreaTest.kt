package com.uscreen

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DisplayAreaTest {
    @Test
    fun fullPanelWithoutCutoutMatchesPhysicalSize() {
        val area = DisplayArea.forSurface(
            surfaceW = 2400,
            surfaceH = 1080,
            realW = 2400,
            realH = 1080,
            xdpi = 429f,
            ydpi = 429f,
        )!!
        assertEquals(2400, area.width)
        assertEquals(1080, area.height)
        assertEquals(142, area.widthMm)
        assertEquals(64, area.heightMm)
    }

    @Test
    fun cutoutCroppedOddWidthRoundsDownToEvenAndScalesPhysicalWidth() {
        val full = DisplayArea.forSurface(2400, 1080, 2400, 1080, 429f, 429f)!!
        val cropped = DisplayArea.forSurface(2261, 1080, 2400, 1080, 429f, 429f)!!
        assertEquals(2260, cropped.width)
        assertEquals(1080, cropped.height)
        assertEquals(full.heightMm, cropped.heightMm)
        assertEquals(134, cropped.widthMm)
    }

    @Test
    fun portraitInputsNormalizeToLandscape() {
        val area = DisplayArea.forSurface(1080, 2260, 1080, 2400, 429f, 429f)!!
        assertEquals(2260, area.width)
        assertEquals(1080, area.height)
    }

    @Test
    fun implausibleOrZeroSurfacesReturnNull() {
        assertNull(DisplayArea.forSurface(0, 0, 2400, 1080, 429f, 429f))
        assertNull(DisplayArea.forSurface(400, 300, 2400, 1080, 429f, 429f))
        assertNull(DisplayArea.forSurface(2400, 1080, 0, 1080, 429f, 429f))
    }
}
