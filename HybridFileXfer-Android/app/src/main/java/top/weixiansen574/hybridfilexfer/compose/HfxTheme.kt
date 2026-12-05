package top.weixiansen574.hybridfilexfer.compose

import android.app.UiModeManager
import android.content.Context
import android.content.res.Configuration
import android.graphics.drawable.ColorDrawable
import android.os.Build
import android.view.Window
import androidx.appcompat.app.AppCompatDelegate
import androidx.core.content.ContextCompat
import top.weixiansen574.hybridfilexfer.Config
import top.weixiansen574.hybridfilexfer.R
import top.yukonga.miuix.kmp.theme.ColorSchemeMode

/**
 * 「应用自己的明暗」这一层。
 *
 * 为什么要有它：系统 uiMode、窗口主题里的 `@color/bg`、Miuix 的 ColorSchemeMode、
 * 状态栏图标明暗，是**四份互相独立**的"现在算不算深色"。以前它们各自读系统，
 * 所以只能"跟随系统"；一旦用户能强制浅色/深色，这四处必须用同一个判断，
 * 否则就会出现「界面浅了、状态栏还是深色图标」「冷启动先闪一下深色」这类瑕疵。
 */
internal object HfxTheme {

    /**
     * 主题下拉的三个选项，**下标就是 Config.themeMode 的取值**。
     * 顺序沿用 Miuix 的 [ColorSchemeMode]（System / Light / Dark）的头三项，
     * 老配置里 Monet 那三档（3/4/5）由 [Config.getThemeMode] 收敛成 Dark。
     */
    internal val modeLabels = listOf("跟随系统", "浅色", "深色")

    /** 下标 → Miuix 的 ColorSchemeMode（Miuix 只认它自己的枚举，不认我们的下标） */
    internal fun colorSchemeModeOf(index: Int): ColorSchemeMode = when (index) {
        1 -> ColorSchemeMode.Light
        2 -> ColorSchemeMode.Dark
        else -> ColorSchemeMode.System
    }

    /**
     * 当前主题下"算不算深色"。
     *
     * 状态栏/导航栏图标明暗、窗口底色、启动时的 uiMode 全部走这里，
     * 保证同一次绘制里四处的结论一致。
     */
    internal fun isDark(context: Context, mode: Int): Boolean = isDark(mode, isSystemDark(context))

    /** 系统现在是深色吗（只看系统，不看应用自己的选择） */
    internal fun isSystemDark(context: Context): Boolean =
        (context.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES

    /**
     * 同上，但"系统是不是深色"由调用方给。
     *
     * Compose 里必须走这个重载、并把 [androidx.compose.ui.platform.LocalConfiguration] 的
     * systemDark 传进来：改用 context.resources.configuration 读会读到**上一次**的值。
     * 因为「跟随系统」切回来时我们先调 UiModeManager.setApplicationNightMode(AUTO) 再重组，
     * 而 Activity 的 Configuration 是异步更新的 —— 重组时读到的还是刚才被强制的那一档，
     * 于是"从深色切回跟随系统"会维持深色，直到下一次别的原因触发重组。
     * LocalConfiguration 是 CompositionLocal，配置真变了会自己触发重组，读到的一定是最新值。
     */
    internal fun isDark(mode: Int, systemDark: Boolean): Boolean = when (mode) {
        1 -> false
        2 -> true
        // 跟随系统
        else -> systemDark
    }

    /**
     * 冷启动第一帧的底色。
     *
     * 要解决的问题：窗口主题里的 `android:windowBackground` 是 `@color/bg`，它由
     * **系统** uiMode 决定（values / values-night 两套）。用户选「浅色」而系统是深色时，
     * 第一帧会先按深色画出 #0E0F12，等 Compose 把浅色界面画上来才变 —— 这就是
     * 「先闪一下深色再变浅色」。
     *
     * 做法上刻意**不新增任何色值**：还是取同一份 `R.color.bg`，只是在一个"按应用主题
     * 改过 night 位"的 Configuration 里再解析一次。这样深色/浅色两支与现有
     * values/values-night 逐字一致，"深色 = 现状"是结构上成立的，不靠人眼核对。
     *
     * 必须在 setContent 之前调用（第一帧画的就是它）。
     */
    internal fun applyWindowBackground(window: Window, context: Context, mode: Int, material3: Boolean = false) {
        try {
            val cfg = Configuration(context.resources.configuration)
            cfg.uiMode = (cfg.uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
                (if (isDark(context, mode)) Configuration.UI_MODE_NIGHT_YES else Configuration.UI_MODE_NIGHT_NO)
            val themed = context.createConfigurationContext(cfg)
            // Material 3 风格的页面底色不是 @color/bg（那是 MIUIX 的灰），而是 M3 的 surface。
            // 窗口底色只能在 Compose 之外设，拿不到 MaterialTheme.colorScheme，所以这里抄一份常量，
            // 值必须和 design/HfxStyle.kt 里 M3LightColors / M3DarkColors 的 surface 一致。
            val color = if (material3) {
                if (isDark(context, mode)) M3_SURFACE_DARK else M3_SURFACE_LIGHT
            } else {
                ContextCompat.getColor(themed, R.color.bg)
            }
            window.setBackgroundDrawable(ColorDrawable(color))
        } catch (t: Throwable) {
            // 取色/换配置失败就退回主题里那份 @color/bg（等于回到改造前的行为），不能让界面起不来
            android.util.Log.w("HfxTheme", "window background failed", t)
        }
    }

    /**
     * 把"应用自己的明暗"告诉系统。
     *
     * 为什么非要做这一步：窗口背景我们能自己改，但**启动窗口**（Android 12 起是 splash）
     * 是系统在进程起来之前用 Activity 主题画的，我们改不了它 —— 只能让"系统认为这个应用
     * 是深色还是浅色"从一开始就是对的。
     * <ul>
     *   <li>API 31+：`UiModeManager.setApplicationNightMode`，系统会把选择**存下来**，
     *       下次冷启动连 splash 都是对的；</li>
     *   <li>更低版本：退回 `AppCompatDelegate.setDefaultNightMode`（ShareActivity 这类
     *       AppCompat 界面吃这个；纯 Compose 的界面由 [colorSchemeModeOf] 负责，不依赖它）。</li>
     * </ul>
     * 调用时机：冷启动 onCreate 里一次，用户在设置里换主题时再一次。
     */
    internal fun applySystemNightMode(context: Context, mode: Int) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                val mgr = context.getSystemService(UiModeManager::class.java) ?: return
                val wanted = when (mode) {
                    1 -> UiModeManager.MODE_NIGHT_NO
                    2 -> UiModeManager.MODE_NIGHT_YES
                    // "跟随系统"要显式写 AUTO：只跳过不调用的话，上一次强制过的值会一直留着
                    else -> UiModeManager.MODE_NIGHT_AUTO
                }
                mgr.setApplicationNightMode(wanted)
            } else {
                AppCompatDelegate.setDefaultNightMode(
                    when (mode) {
                        1 -> AppCompatDelegate.MODE_NIGHT_NO
                        2 -> AppCompatDelegate.MODE_NIGHT_YES
                        else -> AppCompatDelegate.MODE_NIGHT_FOLLOW_SYSTEM
                    },
                )
            }
        } catch (t: Throwable) {
            // 系统不给改（个别 ROM）不算致命：界面本身是 Compose 自己画的，只是启动窗口会退回系统色
            android.util.Log.w("HfxTheme", "apply system night mode failed", t)
        }
    }

    /** 当前配置里的主题；Activity 和悬浮窗都要用它，别各读各的 */
    internal fun currentMode(context: Context): Int = Config.getInstance(context).themeMode

    /** 当前配置里的界面风格 0=MIUIX 1=Material 3 */
    internal fun currentStyle(context: Context): Int = Config.getInstance(context).uiStyle

    // Material 3 的 surface（浅/深），见上面 applyWindowBackground 的说明
    private const val M3_SURFACE_LIGHT = 0xFFFBF8FD.toInt()
    private const val M3_SURFACE_DARK = 0xFF131316.toInt()
}
