package top.weixiansen574.hybridfilexfer

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

/**
 * 扫码界面的方向策略（静态结构用例）。
 *
 * 为什么只能这样测：Activity 的真实朝向要跑起来才看得见 —— JVM 单测里既没有 Activity，
 * 也没有 Display / Camera。所以这里钉的是"配置层面不再把扫一扫钉成横屏"这半边，
 * 而它恰好就是这次 bug 的来源：
 *
 *   zxing-android-embedded 4.3.0 的**库 Manifest** 把 CaptureActivity 写成
 *   android:screenOrientation="sensorLandscape"（AAR 里那份），App 的 Manifest 不覆盖它，
 *   竖屏点「扫一扫」就必然横屏。ScanOptions.setOrientationLocked(true) 也救不了：
 *   库的 CaptureManager.lockOrientation() 读的是"本 Activity 当前的 configuration"，
 *   而那个 configuration 已经被 sensorLandscape 变成横屏了，于是又锁回 LANDSCAPE。
 *
 * 覆盖边界（要说清楚）：相机预览比例、扫描框、旋转动画、返回/取消后的方向恢复，
 * 都得真机看，本轮状态是 ⬜，本文件**不**覆盖。
 */
class ScanOrientationTest {

    private val androidNs = "http://schemas.android.com/apk/res/android"
    private val toolsNs = "http://schemas.android.com/tools"
    private val captureActivity = "com.journeyapps.barcodescanner.CaptureActivity"
    private val mainActivity = ".compose.MiuixMainActivity"

    /** 单测的工作目录是 app/（AGP 默认），但从别处跑也认。 */
    private val moduleDir: File = listOf(File("."), File("app"), File("../app"))
        .map { it.absoluteFile }
        .firstOrNull { File(it, "src/main/AndroidManifest.xml").isFile }
        ?: throw IllegalStateException("找不到 Android 模块目录（工作目录 = " + File("").absolutePath + "）")

    private fun manifestActivities(): List<Element> {
        val file = File(moduleDir, "src/main/AndroidManifest.xml")
        val doc = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(file)
        val nodes = doc.getElementsByTagName("activity")
        return (0 until nodes.length).map { nodes.item(it) as Element }
    }

    private fun Element.actName(): String = getAttributeNS(androidNs, "name")
    private fun Element.screenOrientation(): String = getAttributeNS(androidNs, "screenOrientation")

    /**
     * 红线用例：App 必须自己覆盖 zxing 的 CaptureActivity 方向，而且只能写 unspecified。
     *
     * 写死 portrait 会把"横屏进扫码"掰回竖屏；写死 landscape / sensorLandscape 就是这次的 bug。
     * unspecified = 按设备当下（也就是用户进入时）的方向起来，再由 ScanOptions 的锁钉住那一帧。
     */
    @Test
    fun app_overrides_the_scan_screen_orientation_to_unspecified() {
        val scan = manifestActivities().firstOrNull { it.actName() == captureActivity }
        assertNotNull(
            "App 的 Manifest 没有覆盖 zxing 的 CaptureActivity：库里那份是 " +
                "android:screenOrientation=\"sensorLandscape\"，竖屏点「扫一扫」会被强制横屏。",
            scan,
        )
        assertEquals(
            "扫码界面不能钉死在某一侧：竖屏进入要竖屏、横屏进入要横屏",
            "unspecified",
            scan!!.screenOrientation(),
        )
    }

    /** 覆盖要真的盖得住：合并时得明确 replace，否则库里那句 sensorLandscape 还会赢。 */
    @Test
    fun the_override_is_marked_for_manifest_merge() {
        val scan = manifestActivities().firstOrNull { it.actName() == captureActivity }
        assertNotNull("没有 CaptureActivity 的覆盖声明（见上面的用例）", scan)
        val replace = scan!!.getAttributeNS(toolsNs, "replace")
        assertTrue(
            "tools:replace 要写上 screenOrientation，合并器才会用这里的值（实际：\"" + replace + "\"）",
            replace.contains("screenOrientation"),
        )
    }

    /** 本 App 的其它页面（含扫码的调用页）不许有方向策略 —— 返回后照旧走它们自己的规矩。 */
    @Test
    fun no_page_in_the_app_pins_an_orientation() {
        val pinned = manifestActivities()
            .map { it.actName() to it.screenOrientation() }
            .filter { it.second.isNotEmpty() && it.second != "unspecified" }
        assertTrue("这些页面把方向写死了：" + pinned, pinned.isEmpty())

        val caller = manifestActivities().firstOrNull { it.actName() == mainActivity }
        assertNotNull("找不到扫码的调用页 " + mainActivity, caller)
        assertEquals(
            "调用页自己不能有方向策略，否则从扫码退回来时方向不会按它原来的规矩恢复",
            "",
            caller!!.screenOrientation(),
        )
    }

    /**
     * 入口那行不能丢：setOrientationLocked(true) 是"钉住进入时那一刻的方向"，
     * 关掉它就变成自由传感器乱转（12-04 真机踩过：退出后整台设备留在横屏）。
     * 同时不许出现方向常量 —— 那是写死横屏/竖屏的复现路径。
     */
    @Test
    fun scanner_launch_locks_to_the_entry_orientation() {
        val src = File(moduleDir, "src/main/java/top/weixiansen574/hybridfilexfer/compose/HfxApp.kt")
        assertTrue("找不到扫码入口 HfxApp.kt", src.isFile)
        // 只看代码，不看注释：注释里为了说清楚 bug 会提到 sensorLandscape 这类字样
        val code = src.readText()
            .replace(Regex("/\\*.*?\\*/", RegexOption.DOT_MATCHES_ALL), "")
            .lines().filterNot { it.trimStart().startsWith("//") }.joinToString("\n")
        assertTrue(
            "扫码入口要保留 setOrientationLocked(true)，否则扫码界面会跟着传感器自由旋转",
            code.contains("setOrientationLocked(true)"),
        )
        assertFalse(
            "扫码入口里不许出现写死方向的常量",
            Regex("SCREEN_ORIENTATION_|sensorLandscape|requestedOrientation\\s*=").containsMatchIn(code),
        )
    }
}
