package dev.shulhi.rex

import android.os.SystemClock
import android.view.MotionEvent
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.performClick
import androidx.compose.ui.unit.dp
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class TerminalBrowserUxTest {
    @get:Rule val ui=createComposeRule()
    private val instrumentation=InstrumentationRegistry.getInstrumentation()

    private fun pictureScreen(columns: Int=40,rows: Int=30,scrollTotal: Long=0L): TerminalScreen {
        val image=TerminalImage(1L,1L,100,100,null)
        val placement=TerminalImagePlacement(
            image=image,layer=0,z=0,col=0,row=0,offsetX=0,offsetY=0,
            width=columns*10,height=rows*20,sourceX=0,sourceY=0,sourceWidth=100,sourceHeight=100,
        )
        return TerminalScreen(
            columns=columns,rows=rows,cursorX=null,cursorY=null,foreground=-1,background=0,
            cells=emptyList(),scroll=TerminalScroll(scrollTotal,scrollTotal,0),
            inputFlags=1,images=listOf(placement),imageCellWidth=10,imageCellHeight=20,
        )
    }

    private fun dispatchTap(view: TerminalView,x: Float,y: Float) {
        val t=SystemClock.uptimeMillis()
        val down=MotionEvent.obtain(t,t,MotionEvent.ACTION_DOWN,x,y,0)
        val up=MotionEvent.obtain(t,t+20,MotionEvent.ACTION_UP,x,y,0)
        try {
            view.dispatchTouchEvent(down)
            view.dispatchTouchEvent(up)
        } finally {
            down.recycle()
            up.recycle()
        }
    }

    @Test fun cellPixelsAreReportedImmediatelyWhenListenerIsBound() {
        instrumentation.runOnMainSync {
            val view=TerminalView(instrumentation.targetContext)
            var reported: Pair<Int,Int>?=null
            view.onCellPixels={w,h->reported=w to h}
            assertNotNull(reported)
            assertTrue(reported!!.first>0 && reported!!.second>0)
        }
    }

    @Test fun tappingPictureTakesControlQuietlyUpdatesFocusAndScrollClearsFocus() {
        instrumentation.runOnMainSync {
            val view=TerminalView(instrumentation.targetContext)
            view.setTerminalPaddingDp(0,0,0)
            view.layout(0,0,800,1200)
            view.screen=pictureScreen()

            val activations=mutableListOf<Boolean>()
            val pointerCalls=mutableListOf<String>()
            view.onActivate={activations+=it}
            view.onPointer={phase,_,x,y,_,_->pointerCalls+="$phase:${x.toInt()}:${y.toInt()}"}

            dispatchTap(view,200f,750f)
            assertEquals(listOf(false),activations)
            assertTrue(pointerCalls.isEmpty())
            assertEquals(750f,view.lastPictureTapY ?: -1f,1f)
            val focus=view.keyboardFocus
            assertNotNull(focus)
            assertTrue(focus!!.top<750f && focus.cursorBottom>750f)

            view.controlled=true
            dispatchTap(view,210f,820f)
            assertEquals(1,pointerCalls.size)
            assertTrue(pointerCalls[0].startsWith("click:"))
            assertEquals(820f,view.lastPictureTapY ?: -1f,1f)

            view.scrollByPixels(100f)
            assertNull(view.lastPictureTapY)
        }
    }

    @Test fun contextualPictureKeyboardAndBackPillsFollowPictureVisibility() {
        var shown by mutableStateOf(true)
        var keyboardClicks=0
        var backClicks=0
        val screen=pictureScreen()
        ui.setContent {
            MaterialTheme {
                TerminalCarousel(
                    blocks=listOf(BlockItem("a","browser"),BlockItem("b","shell")),
                    selectedBlock="a",liveBlock="a",liveScreen=screen,previewFrame={screen},
                    programs=mapOf("a" to ProgramIdentity.resolve(listOf("terminal-browser")),"b" to ProgramIdentity.Terminal),
                    controlled=true,fontSize=10f,
                    onInput={},onScroll={},onWheel={_,_,_,_,_->},onActivate={},onBottom={},onDimensions={_,_->},
                    onSelect={},onPanes={},onView={},modifier=Modifier.size(320.dp,480.dp),
                    showPictureKeyboard=shown,
                    onShowKeyboard={keyboardClicks++},
                    onBrowserBack={backClicks++},
                )
            }
        }
        ui.onNodeWithContentDescription("Show keyboard").performClick()
        ui.onNodeWithContentDescription("Browser back").performClick()
        ui.runOnIdle {
            assertEquals(1,keyboardClicks)
            assertEquals(1,backClicks)
            shown=false
        }
        ui.onNodeWithContentDescription("Show keyboard").assertDoesNotExist()
        ui.onNodeWithContentDescription("Browser back").assertDoesNotExist()
    }

    @Test fun singlePanePictureShowsFloatingPillsAndTwoFingerPinchTriggersZoomWithoutClick() {
        var keyboardClicks=0
        val screen=pictureScreen()
        ui.setContent {
            MaterialTheme {
                TerminalCarousel(
                    blocks=listOf(BlockItem("a","browser")),
                    selectedBlock="a",liveBlock="a",liveScreen=screen,previewFrame={screen},
                    programs=mapOf("a" to ProgramIdentity.resolve(listOf("terminal-browser"))),
                    controlled=true,fontSize=10f,
                    onInput={},onScroll={},onWheel={_,_,_,_,_->},onActivate={},onBottom={},onDimensions={_,_->},
                    onSelect={},onPanes={},onView={},modifier=Modifier.size(320.dp,480.dp),
                    showPictureKeyboard=true,
                    onShowKeyboard={keyboardClicks++},
                )
            }
        }
        ui.onNodeWithContentDescription("Show keyboard").performClick()
        ui.onNodeWithContentDescription("Browser back").assertDoesNotExist()
        ui.runOnIdle { assertEquals(1,keyboardClicks) }

        instrumentation.runOnMainSync {
            val view=TerminalView(instrumentation.targetContext)
            view.setTerminalPaddingDp(0,0,0)
            view.layout(0,0,800,1200)
            view.screen=screen
            view.controlled=true
            val zooms=mutableListOf<Int>()
            val pointerCalls=mutableListOf<String>()
            view.onPinchZoom={zooms+=it}
            view.onPointer={phase,_,x,y,_,_->pointerCalls+="$phase:${x.toInt()}:${y.toInt()}"}

            val p0=MotionEvent.PointerProperties().apply { id=0; toolType=MotionEvent.TOOL_TYPE_FINGER }
            val p1=MotionEvent.PointerProperties().apply { id=1; toolType=MotionEvent.TOOL_TYPE_FINGER }
            fun coords(x0: Float,y0: Float,x1: Float,y1: Float)=arrayOf(
                MotionEvent.PointerCoords().apply { x=x0; y=y0 },
                MotionEvent.PointerCoords().apply { x=x1; y=y1 },
            )
            val t=SystemClock.uptimeMillis()
            val down=MotionEvent.obtain(t,t,MotionEvent.ACTION_DOWN,400f,500f,0)
            val pDown=MotionEvent.obtain(t,t+10,MotionEvent.ACTION_POINTER_DOWN or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT),2,arrayOf(p0,p1),coords(350f,500f,450f,500f),0,0,1f,1f,0,0,0,0)
            val spread=MotionEvent.obtain(t,t+20,MotionEvent.ACTION_MOVE,2,arrayOf(p0,p1),coords(250f,500f,550f,500f),0,0,1f,1f,0,0,0,0)
            val pUp=MotionEvent.obtain(t,t+30,MotionEvent.ACTION_POINTER_UP or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT),2,arrayOf(p0,p1),coords(250f,500f,550f,500f),0,0,1f,1f,0,0,0,0)
            val up=MotionEvent.obtain(t,t+40,MotionEvent.ACTION_UP,250f,500f,0)
            try {
                view.dispatchTouchEvent(down)
                view.dispatchTouchEvent(pDown)
                view.dispatchTouchEvent(spread)
                view.dispatchTouchEvent(pUp)
                view.dispatchTouchEvent(up)
            } finally {
                listOf(down,pDown,spread,pUp,up).forEach { it.recycle() }
            }
            assertEquals(listOf(1),zooms)
            assertTrue(pointerCalls.isEmpty())
        }
    }
}
