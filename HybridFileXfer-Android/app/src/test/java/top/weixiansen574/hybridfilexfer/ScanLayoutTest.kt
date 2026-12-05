package top.weixiansen574.hybridfilexfer

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

/**
 * 扫码界面底部提示的布局约束（静态结构用例）。
 *
 * 现场：Redmi K70 Ultra（1220x2712，density 520），系统 navigationBars 的 insets 是
 * [0,2660][1220,2712]（高 52 px）。库的 zxing_barcode_scanner.xml 把提示 TextView
 * （zxing_status_view）写成 layout_gravity="bottom|center_horizontal"，而 targetSdk 36 在
 * Android 15+ 被强制 edge-to-edge，窗口铺满整屏 —— 提示整行落在导航条底下，
 * 实测只有 y=2653..2659 这 7 个像素露出来：用户反馈的「最下面文字截断」。
 *
 * 这三条用例钉住的是"修好之后不许退回去"的结构：宿主 Activity 自己声明 + 入口指向它 +
 * 它真的给那一个 View 做了 insets 处理。真正的像素级验收仍然只能在真机看（见 _shots/）。
 */
class ScanLayoutTest {

    private val androidNs = "http://schemas.android.com/apk/res/android"
    private val scanHost = ".compose.HfxScanActivity"

    private val moduleDir: File = listOf(File("."), File("app"), File("../app"))
        .map { it.absoluteFile }
        .firstOrNull { File(it, "src/main/AndroidManifest.xml").isFile }
        ?: throw IllegalStateException("找不到 Android 模块目录（工作目录 = " + File("").absolutePath + "）")

    private fun source(relative: String): String {
        val f = File(moduleDir, relative)
        assertTrue("找不到源文件 " + relative, f.isFile)
        return f.readText()
    }

    /** 去掉注释再断言，免得注释里提到的类名/id 让用例失真。 */
    private fun codeOnly(src: String): String = src
        .replace(Regex("/\\*.*?\\*/", RegexOption.DOT_MATCHES_ALL), "")
        .lines().filterNot { it.trimStart().startsWith("//") }.joinToString("\n")

    private fun manifestActivities(): List<Element> {
        val doc = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(File(moduleDir, "src/main/AndroidManifest.xml"))
        val nodes = doc.getElementsByTagName("activity")
        return (0 until nodes.length).map { nodes.item(it) as Element }
    }

    /** 1) Manifest 要有自己的扫码宿主：方向 unspecified，主题沿用库的扫码主题。 */
    @Test
    fun manifest_declares_the_scan_host_activity() {
        val host = manifestActivities().firstOrNull { it.getAttributeNS(androidNs, "name") == scanHost }
        assertNotNull(
            "Manifest 里没有 " + scanHost + "：扫码界面还在直接用库里的 CaptureActivity，" +
                "底部提示会被导航条盖住",
            host,
        )
        assertEquals("扫码宿主也要跟着进入时的方向走", "unspecified", host!!.getAttributeNS(androidNs, "screenOrientation"))
        assertEquals("false", host.getAttributeNS(androidNs, "exported"))
        assertTrue(
            "扫码宿主要沿用库的扫码主题（全屏相机界面），实际：" + host.getAttributeNS(androidNs, "theme"),
            host.getAttributeNS(androidNs, "theme").endsWith("zxing_CaptureTheme"),
        )
    }

    /** 2) 入口必须真的用这个宿主，否则上面那条形同虚设。 */
    @Test
    fun scan_launch_targets_the_app_scan_host() {
        val code = codeOnly(
            source("src/main/java/top/weixiansen574/hybridfilexfer/compose/HfxApp.kt"),
        )
        assertTrue(
            "扫码入口要 setCaptureActivity(HfxScanActivity::class.java)，否则跑的还是库里的界面",
            code.contains("setCaptureActivity(HfxScanActivity::class.java)"),
        )
    }

    /** 3) 宿主真的处理了 insets，而且只动提示这一行（别把相机预览/扫描框也缩进去）。 */
    @Test
    fun scan_host_pads_the_status_text_for_system_bars() {
        val code = codeOnly(
            source("src/main/java/top/weixiansen574/hybridfilexfer/compose/HfxScanActivity.kt"),
        )
        assertTrue(
            "要找库里的提示控件 zxing_status_view",
            code.contains("zxing_status_view"),
        )
        assertTrue(
            "要用 systemBars 的 insets（导航条/状态栏）来算内边距",
            code.contains("WindowInsetsCompat.Type.systemBars()"),
        )
        assertTrue("底部要让出 navigate bar 的高度", code.contains("bars.bottom"))
        assertTrue(
            "横屏时导航条在侧边，左右也要让开",
            code.contains("bars.left") && code.contains("bars.right"),
        )
    }
}
