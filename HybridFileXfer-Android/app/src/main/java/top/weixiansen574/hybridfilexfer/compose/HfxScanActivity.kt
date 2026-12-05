package top.weixiansen574.hybridfilexfer.compose

import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.widget.TextView
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import com.journeyapps.barcodescanner.CaptureActivity

/**
 * 扫码界面的宿主 Activity（3.9 起由 App 自己声明，不再直接用库里的 CaptureActivity）。
 *
 * 它只做一件事：把 zxing 的底部提示（库布局里的 TextView id=zxing_status_view）从系统导航条里
 * 挪出来。库的 zxing_barcode_scanner.xml 把它写成 layout_gravity="bottom|center_horizontal"，
 * 贴在窗口最底下，而且库全篇没有处理 window insets；而本项目 targetSdk 36 在 Android 15+
 * 被强制 edge-to-edge（窗口 flags 实测带 EDGE_TO_EDGE_ENFORCED），窗口铺满整块屏。
 * 于是这行提示正好躺在手势导航条底下：实测（Redmi K70 Ultra，1220x2712，density 520）
 * navigationBars 的 insets 是 [0,2660][1220,2712]，提示文字只露出 y=2653..2659 这 7 个像素
 * —— 就是用户反馈的「最下面有文字截断，但看不出来是什么」。
 *
 * 处理方式是最小改动：只给这一个 TextView 加 systemBars 的内边距（bottom/left/right），
 * 相机预览仍然全屏（扫码要的就是全屏预览），扫描框在中间不受影响，横屏时侧边导航条也一起让开。
 *
 * 方向：这个类里一行方向代码都没有。扫码界面按进入时的方向起来，由入口的
 * ScanOptions.setOrientationLocked(true) 钉住，Manifest 里声明为 unspecified
 * （见 AndroidManifest 里 CaptureActivity / HfxScanActivity 两处注释）。
 */
class HfxScanActivity : CaptureActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        liftStatusTextAboveSystemBars()
    }

    private fun liftStatusTextAboveSystemBars() {
        val status = findStatusTextView() ?: return
        // 记住库布局原本的 padding，insets 多次回调时不会层层累加
        val baseLeft = status.paddingLeft
        val baseTop = status.paddingTop
        val baseRight = status.paddingRight
        val baseBottom = status.paddingBottom
        ViewCompat.setOnApplyWindowInsetsListener(status) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            view.setPadding(
                baseLeft + bars.left,
                baseTop,
                baseRight + bars.right,
                baseBottom + bars.bottom,
            )
            insets
        }
        ViewCompat.requestApplyInsets(status)
    }

    /**
     * 库里的提示控件是 zxing_status_view。这里不直接写 com.journeyapps.barcodescanner.R.id：
     * 本项目开着 nonTransitiveRClass，库的 R 类在编译期拿不到（会报 Unresolved reference R），
     * 所以按资源名在运行时查；万一查不到（库升级改名），退化成"界面里唯一的 TextView"。
     */
    private fun findStatusTextView(): TextView? {
        val id = resources.getIdentifier("zxing_status_view", "id", packageName)
        if (id != 0) {
            (findViewById<View>(id) as? TextView)?.let { return it }
        }
        return firstTextView(window.decorView)
    }

    private fun firstTextView(view: View): TextView? {
        if (view is TextView) return view
        if (view is ViewGroup) {
            for (i in 0 until view.childCount) {
                firstTextView(view.getChildAt(i))?.let { return it }
            }
        }
        return null
    }
}
