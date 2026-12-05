package dev.shulhi.rex

import org.junit.Assert.*
import org.junit.Test

class TerminalImePanTest {
    @Test fun dragRevealsClippedRowsAndReturnsUnusedMovement() {
        val pan=TerminalImePanState()
        val prompt=TerminalKeyboardFocus(680f,700f,710f)
        assertEquals(210,pan.position(prompt,500,240,40))
        assertEquals(0f,pan.consumeDrag(-80f),0f)
        assertEquals(130,pan.position(null,500,240,40))
        assertEquals(-30f,pan.consumeDrag(-200f),0f)
        assertEquals(-40,pan.position(null,500,240,40))
        assertEquals(30f,pan.consumeDrag(280f),0f)
        assertEquals(210,pan.position(null,500,240,40))

        pan.consumeDrag(-100f)
        pan.followCursor()
        assertEquals(210,pan.position(null,500,240,40))
        pan.consumeDrag(-100f)
        assertEquals(0,pan.position(null,740,0))
        assertEquals(210,pan.position(prompt,500,240,40))
    }

    @Test fun compactHeaderKeepsShortOutputBelowTheGlass() {
        val pan=TerminalImePanState()
        val prompt=TerminalKeyboardFocus(20f,40f,40f)
        assertEquals(-40,pan.position(null,500,200,40))
        assertEquals(-40,pan.position(prompt,500,200,40))
        assertEquals(120,pan.position(TerminalKeyboardFocus(600f,620f,650f),500,200,40))
        assertEquals(120,pan.position(null,500,200,40))
        assertEquals(-40,pan.position(prompt,500,200,40))
        assertEquals(0,pan.position(prompt,740,0))
    }

    @Test fun editorCursorMovesDoNotRecenterAVisibleViewport() {
        val pan=TerminalImePanState()
        assertEquals(400,pan.position(TerminalKeyboardFocus(600f,620f,1000f),500,400))
        for(y in listOf(590f,500f,499f,480f,600f,700f)) {
            assertEquals(400,pan.position(TerminalKeyboardFocus(y,y+20,1000f),500,400))
        }
        assertEquals(399,pan.position(TerminalKeyboardFocus(399f,419f,1000f),500,400))
        assertEquals(399,pan.position(null,500,400))
        assertEquals(400,pan.position(TerminalKeyboardFocus(880f,901f,1000f),500,400))
        assertEquals(0,pan.position(null,900,0))
    }

    @Test fun keyboardCoverageCancelsRevealedToolbarHeightAcrossImeFrames() {
        val density=androidx.compose.ui.unit.Density(2f)
        val nav=androidx.compose.foundation.layout.WindowInsets(bottom=48)
        var chrome=92
        val totalHeight=1800
        for(imeBottom in listOf(48,80,140,320,640,640,220,48)) {
            val ime=androidx.compose.foundation.layout.WindowInsets(bottom=imeBottom)
            val keyboardCover=(imeBottom-48).coerceAtLeast(0)
            val shownChrome=minOf(chrome,keyboardCover)
            val visibleSpace=totalHeight-keyboardCover-shownChrome
            val coverage=with(density) {keyboardCoverage(ime,nav,{chrome})}
            assertEquals(totalHeight,visibleSpace+coverage)
        }
        // Expanding extra keys while open keeps visibleSpace + coverage unchanged.
        val openIme=androidx.compose.foundation.layout.WindowInsets(bottom=640)
        for(nextChrome in listOf(92,260,92)) {
            chrome=nextChrome
            val visibleSpace=totalHeight-(640-48)-minOf(chrome,640-48)
            val coverage=with(density) {keyboardCoverage(openIme,nav,{chrome})}
            assertEquals(totalHeight,visibleSpace+coverage)
        }
    }

    @Test fun pictureTapFocusPansLowerInputsAndPinsTopUrlBarBelowHeader() {
        val pan=TerminalImePanState()
        // Lower-half web form input at tapY=700 in a 1000px view, covered by 500px keyboard.
        val lower=pictureTapKeyboardFocus(tapY=700f,insetTop=50f,insetBottom=0f,viewHeight=1000,cellHeight=20f)
        assertEquals(660f,lower.top,0f)
        assertEquals(760f,lower.cursorBottom,0f)
        assertEquals(260,pan.position(lower,visibleHeight=500,covered=500,topOcclusion=40))

        // Top URL bar tap stays pinned right under the header instead of panning off-screen.
        val topBar=pictureTapKeyboardFocus(tapY=60f,insetTop=50f,insetBottom=0f,viewHeight=1000,cellHeight=20f)
        assertEquals(50f,topBar.top,0f)
        assertEquals(120f,topBar.cursorBottom,0f)
        assertEquals(-40,pan.position(topBar,visibleHeight=500,covered=500,topOcclusion=40))

        // Tapping another lower field while keyboard stays open scrolls it back into view.
        pan.followCursor()
        assertEquals(260,pan.position(lower,visibleHeight=500,covered=500,topOcclusion=40))
        val deeper=pictureTapKeyboardFocus(tapY=860f,insetTop=50f,insetBottom=0f,viewHeight=1000,cellHeight=20f)
        assertEquals(420,pan.position(deeper,visibleHeight=500,covered=500,topOcclusion=40))
    }
}
