package dev.shulhi.rex

import android.app.Application
import android.graphics.Bitmap
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asAndroidBitmap
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.lifecycle.ViewModelStore
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

@RunWith(AndroidJUnit4::class)
class AppearanceSheetTest {
    @get:Rule val ui=createComposeRule()
    private val app=InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as Application
    private val themes=ThemeCatalog.load(app)
    @Test fun defaultRemainsFirstAndDarkThemeSelectionDoesNotChangeAppearanceMode() {
        var chosen="";var mode=Appearance.SYSTEM
        ui.setContent {MaterialTheme {AppearanceSheet(mode,themes,ThemeCatalog.defaults[1],ThemeCatalog.defaults[0],{mode=it},{chosen=it},onClose={})}}
        ui.onNodeWithText("Dark theme").performClick()
        ui.onNodeWithContentDescription("Theme Rexling Default").assertIsSelected()
        ui.onNodeWithContentDescription("Theme Abyssal Trench").performClick()
        ui.runOnIdle {assertEquals("abyssal-trench",chosen);assertEquals(Appearance.SYSTEM,mode)}
    }
    @Test fun textSizeStepsHalfAnSpAtATimeInItsOwnRowAndStopsAtTheLimits() {
        val size=mutableFloatStateOf(TerminalFontSizes.endInclusive-TerminalFontSizeStep)
        ui.setContent {MaterialTheme {PreferencesSheet({},fontSize=size.floatValue,onFontSize={size.floatValue=it})}}
        val maxLabel=TerminalFontSizes.endInclusive.toInt().toString()
        ui.onNodeWithContentDescription("Increase text size").performClick()
        ui.onNodeWithContentDescription("Text size $maxLabel").assertIsDisplayed()
        ui.onNodeWithContentDescription("Increase text size").assertIsNotEnabled()
        ui.onNodeWithContentDescription("Decrease text size").performClick()
        ui.runOnIdle {assertEquals(TerminalFontSizes.endInclusive-TerminalFontSizeStep,size.floatValue)}
    }
    @Test fun lightAndDarkChoicesAndFontSizeSurviveModelRecreation() {
        val name="rexlink-theme-test-${System.nanoTime()}";val store=ViewModelStore()
        fun main(block: ()->Unit)=InstrumentationRegistry.getInstrumentation().runOnMainSync(block)
        try {
            main {
                app.getSharedPreferences(name,0).edit().putInt("font_size",12).putInt("font_size_medium",13).apply()
                val first=RexModel(app,name);store.put("theme",first)
                assertEquals(mapOf(TabWidthClass.NARROW to 12f,TabWidthClass.MEDIUM to 13f,TabWidthClass.WIDE to 12f),first.fontSizes)
                first.chooseTheme("merino-dark");first.chooseTheme("merino-light")
                first.changeFontSize(TabWidthClass.NARROW,11.5f)
                first.changeFontSize(TabWidthClass.WIDE,21f)
                first.changeAppearance(Appearance.DARK)
                assertTrue(first.arrowJoystickEnabled)
                first.changeArrowJoystick(false)
                assertEquals(ControlShortcutGesture.HOLD,first.shortcutGesture)
                assertFalse(first.toolbarSystemColors)
                first.changeToolbarSystemColors(true)
                first.changeShortcutGesture(ControlShortcutGesture.DOUBLE_TAP)
                assertNull(first.saveNeovimShortcuts(":w\n[Git]\n"+(1..40).joinToString("\n") {"Action $it = <Space>lg"}))
                assertEquals(NeovimShortcutLayout.CIRCULAR,first.neovimShortcutLayout)
                first.changeNeovimShortcutLayout(NeovimShortcutLayout.GRID)
                assertEquals(NeovimShortcutEffect.FAN_OUT,first.neovimShortcutEffect)
                first.changeNeovimShortcutEffect(NeovimShortcutEffect.SPIN)
                assertTrue(first.neovimShortcutHaptics)
                first.changeNeovimShortcutHaptics(false)
                assertTrue(first.neovimShortcutsEnabled)
                first.enableNeovimShortcuts(false)
                first.moveNeovimShortcut(androidx.compose.ui.geometry.Offset(.7f,.2f))
                val second=RexModel(app,name);store.put("theme2",second)
                assertEquals("merino-dark",second.theme(true).id);assertEquals("merino-light",second.theme(false).id)
                assertEquals(mapOf(TabWidthClass.NARROW to 11.5f,TabWidthClass.MEDIUM to 13f,TabWidthClass.WIDE to 20f),second.fontSizes)
                assertEquals(Appearance.DARK,second.appearance)
                assertFalse(second.arrowJoystickEnabled)
                assertTrue(second.toolbarSystemColors)
                assertEquals(ControlShortcutGesture.DOUBLE_TAP,second.shortcutGesture)
                assertEquals(NeovimShortcuts.parse(":w\n[Git]\n"+(1..40).joinToString("\n") {"Action $it = <Space>lg"}),second.neovimShortcuts)
                assertEquals(NeovimShortcutLayout.GRID,second.neovimShortcutLayout)
                assertEquals(NeovimShortcutEffect.SPIN,second.neovimShortcutEffect)
                assertFalse(second.neovimShortcutHaptics)
                second.changeNeovimShortcutEffect(NeovimShortcutEffect.NONE)
                val third=RexModel(app,name);store.put("theme3",third)
                assertEquals(NeovimShortcutEffect.NONE,third.neovimShortcutEffect)
                app.getSharedPreferences(name,0).edit().putString("neovim_shortcut_effect","SHUTTER").apply()
                val fourth=RexModel(app,name);store.put("theme4",fourth)
                assertEquals(NeovimShortcutEffect.EXPAND,fourth.neovimShortcutEffect)
                assertFalse(second.neovimShortcutsEnabled)
                assertEquals(androidx.compose.ui.geometry.Offset(.7f,.2f),second.neovimShortcutPosition)
                second.chooseTheme("rexlink-default-dark");assertSame(TerminalPalette.Dark,second.theme(true).terminal)
            }
        } finally {main {store.clear()};app.deleteSharedPreferences(name)}
    }
    @Test fun everyChoiceIsMadeInItsOwnRow() {
        val gesture=mutableStateOf(ControlShortcutGesture.HOLD)
        val joystick=mutableStateOf(true);val mode=mutableStateOf(Appearance.SYSTEM);val awake=mutableStateOf(KeepScreenAwake.SYSTEM)
        ui.setContent {MaterialTheme {PreferencesSheet({},appearance=mode.value,onAppearance={mode.value=it},keepScreenAwake=awake.value,onKeepScreenAwake={awake.value=it},
            shortcutGesture=gesture.value,onShortcutGesture={gesture.value=it},arrowJoystickEnabled=joystick.value,onArrowJoystick={joystick.value=it})}}
        ui.onNodeWithText("Hold").performScrollTo().assertIsSelected()
        ui.onNodeWithText("Double tap").performClick().assertIsSelected()
        ui.runOnIdle {assertEquals(ControlShortcutGesture.DOUBLE_TAP,gesture.value)}
        ui.onNodeWithText("Joystick").performScrollTo().assertIsSelected()
        ui.onNodeWithText("Keys").performClick().assertIsSelected()
        ui.runOnIdle {assertFalse(joystick.value)}
        ui.onNodeWithText("System").performScrollTo().assertIsSelected()
        ui.onNodeWithText("Dark").performClick().assertIsSelected()
        ui.onNodeWithText("Active").performClick().assertIsSelected()
        ui.runOnIdle {assertEquals(Appearance.DARK,mode.value);assertEquals(KeepScreenAwake.ACTIVE,awake.value)}
    }
    @Test fun theKeyRowPreviewsItsKeysAndOpensTheEditor() {
        var opened=0
        ui.setContent {MaterialTheme {PreferencesSheet({},toolbarKeys=listOf(ToolbarKey.HOME,ToolbarKey.CTRL_C),onToolbar={opened++})}}
        ui.onNodeWithText("home").assertIsDisplayed();ui.onNodeWithText("^C").assertIsDisplayed()
        ui.onNodeWithText("Key row").performClick()
        ui.runOnIdle {assertEquals(1,opened)}
    }
    @Test fun themedSheetsRenderInLightAndDark() {
        val selected=mutableStateOf(themes.first {it.id=="abyssal-trench"})
        ui.setContent {val theme=selected.value;RexTheme(theme.terminal.dark,theme) {
            Surface(Modifier.fillMaxSize()) {AppearanceSheet(Appearance.SYSTEM,themes,themes.first {it.id=="alpine-milk"},themes.first {it.id=="abyssal-trench"},{},{},onClose={})}
        }}
        for(id in listOf("abyssal-trench","alpine-milk")) {
            ui.runOnIdle {selected.value=themes.first {it.id==id}};ui.waitForIdle()
            ui.onNodeWithText("Appearance").assertIsDisplayed()
            File(app.cacheDir,"theme-$id.png").outputStream().use {InstrumentationRegistry.getInstrumentation().uiAutomation.takeScreenshot().compress(Bitmap.CompressFormat.PNG,100,it)}
        }
    }
}
