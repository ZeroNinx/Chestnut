package org.lighttouch.android

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import org.junit.Assert.assertEquals
import org.junit.Test

class FullscreenEdgeTest {
    private val screen = Rect(0f, 0f, 320f, 480f)

    @Test fun fastSwipesStartOnTheEdgeEvenWhenTheFirstInsideSampleIsFarIn() {
        assertEquals(Offset(110f, 0f), screen.entryPoint(Offset(100f, -20f), Offset(160f, 100f)))
        assertEquals(Offset(80f, 480f), screen.entryPoint(Offset(80f, 520f), Offset(80f, 440f)))
        assertEquals(Offset(0f, 70f), screen.entryPoint(Offset(-20f, 50f), Offset(20f, 90f)))
        assertEquals(Offset(320f, 40f), screen.entryPoint(Offset(320f, 40f), Offset(300f, 80f)))
    }

    @Test fun diagonalSwipesEnterOnlyAfterBothAxesAreOnScreen() {
        assertEquals(Offset(10f, 0f), screen.entryPoint(Offset(-10f, -30f), Offset(30f, 30f)))
        assertEquals(Offset(0f, 10f), screen.entryPoint(Offset(-30f, -10f), Offset(30f, 30f)))
        assertEquals(Offset.Zero, screen.entryPoint(Offset(-10f, -10f), Offset.Zero))
    }
}
