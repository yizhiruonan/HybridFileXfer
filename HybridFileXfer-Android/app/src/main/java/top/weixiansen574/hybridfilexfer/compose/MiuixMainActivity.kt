package top.weixiansen574.hybridfilexfer.compose

import android.content.res.Configuration
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalConfiguration
import androidx.core.view.WindowCompat
import top.weixiansen574.hybridfilexfer.Config
import top.weixiansen574.hybridfilexfer.compose.design.HfxDesignTheme
import top.weixiansen574.hybridfilexfer.compose.design.HfxStyle
import top.yukonga.miuix.kmp.theme.ThemeController

/**
 * 新的 Miuix 界面入口（Compose）。
 * 原来的 MainActivity 保留为"经典界面"，在设置里可以切回去。
 */
class MiuixMainActivity : ComponentActivity() {
    override fun onResume() {
        super.onResume()
        // 前台时用应用内浮层；退到后台才显示全局悬浮窗
        top.weixiansen574.hybridfilexfer.ServerService.appVisible = true
        // 配对确认框只存在于本界面：锁屏或用户在别的页面时它根本不会显示，
        // 所以"在不在前台"直接决定配对请求是当场拒绝还是等人确认
        top.weixiansen574.hybridfilexfer.core.pairing.PairingHub.onActivityStarted()
    }

    override fun onPause() {
        super.onPause()
        top.weixiansen574.hybridfilexfer.ServerService.appVisible = false
        top.weixiansen574.hybridfilexfer.core.pairing.PairingHub.onActivityStopped()
    }

    // 点通知栏常驻通知回来：让界面把接收进度窗口重新弹出来
    override fun onNewIntent(intent: android.content.Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (intent.getBooleanExtra("hfx_show_transfer", false)) {
            top.weixiansen574.hybridfilexfer.ServerService.requestShowTransfer()
        }
        // 系统相机扫到 hfx://pair 时从这里进来（界面已经画好了）
        QrConnectHandoff.capture(intent)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        // 后台线程没兜住的异常（拔线那类空指针）别把界面一起带走，见 CrashGuard
        top.weixiansen574.hybridfilexfer.CrashGuard.install()
        // 冷启动就是被扫码唤起的：把内容交给界面
        QrConnectHandoff.capture(intent)

        // 冷启动的第一帧：窗口底色必须先按"应用自己的主题"定下来，不能等 Compose 画上来才变。
        // 两句都吃同一份 Config，为什么要两层见 HfxTheme 的类注释
        // （窗口背景我们能改；启动窗口/splash 只能靠"系统眼里的明暗"）。
        val startupMode = HfxTheme.currentMode(this)
        val startupStyle = HfxTheme.currentStyle(this)
        HfxTheme.applyWindowBackground(window, this, startupMode, startupStyle == 1)
        HfxTheme.applySystemNightMode(this, startupMode)

        setContent {
            val config = remember { Config.getInstance(this) }
            var themeMode by remember { mutableIntStateOf(config.themeMode) }
            var uiStyle by remember { mutableIntStateOf(config.uiStyle) }
            var dynamicColor by remember { androidx.compose.runtime.mutableStateOf(config.dynamicColor) }
            // 从后台回到前台时 +1，让"重新读一次系统取色"真的触发重组。
            // 系统换壁纸不会通知应用（没有这种回调），所以能做到的最好程度就是"回前台时更新"。
            var dynamicEpoch by remember { mutableIntStateOf(0) }
            val lifecycleOwner = androidx.compose.ui.platform.LocalLifecycleOwner.current
            androidx.compose.runtime.DisposableEffect(lifecycleOwner) {
                val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
                    if (event == androidx.lifecycle.Lifecycle.Event.ON_RESUME) dynamicEpoch++
                }
                lifecycleOwner.lifecycle.addObserver(observer)
                onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
            }
            // ThemeController 的 colorSchemeMode 对外是只读的，所以换主题靠 key 重建控制器；构造很轻。
            val controller = remember(themeMode) { ThemeController(colorSchemeMode = HfxTheme.colorSchemeModeOf(themeMode)) }

            // 状态栏 / 导航栏图标颜色要跟着"应用自己的主题"走。
            // enableEdgeToEdge 只在启动时按系统主题设一次，应用内强制深色时会出现黑底黑字。
            //
            // 系统明暗从 LocalConfiguration 读（不是从 resources）：Compose 会在配置变化时
            // 自动重组，所以"从强制深色切回跟随系统"这一瞬间就能拿到新的系统值，见 HfxTheme.isDark。
            val configuration = LocalConfiguration.current
            val systemDark = (configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
                Configuration.UI_MODE_NIGHT_YES
            val dark = HfxTheme.isDark(themeMode, systemDark)
            SideEffect {
                WindowCompat.getInsetsController(window, window.decorView).apply {
                    isAppearanceLightStatusBars = !dark
                    isAppearanceLightNavigationBars = !dark
                }
            }

            // 换主题 / 换风格的那两个回调 —— 设置页里的下拉、开关，和调试包里的广播入口，
            // 走的都是这**同一个 lambda**：写 Config → 改 state 触发重组 → 重设窗口底色和系统明暗。
            // 换主题不动 Activity：清单里声明了 configChanges="uiMode"，界面由 state 驱动重绘。
            val applyThemeChange: (Int) -> Unit = { index ->
                themeMode = index
                config.themeMode = index
                HfxTheme.applyWindowBackground(window, this, index, config.uiStyle == 1)
                HfxTheme.applySystemNightMode(this, index)
            }
            val applyStyleChange: (Int) -> Unit = { style ->
                uiStyle = style
                config.uiStyle = style
                // 页面底色在两种风格下不同（MIUIX 的灰 vs M3 的 surface），窗口底色要跟着换，
                // 否则状态栏那一条会露出另一种风格的底色
                HfxTheme.applyWindowBackground(window, this, themeMode, style == 1)
            }
            val applyDynamicChange: (Boolean) -> Unit = { on ->
                dynamicColor = on
                config.dynamicColor = on
            }
            SideEffect {
                HfxCommands.applyTheme = applyThemeChange
                HfxCommands.applyStyle = applyStyleChange
                HfxCommands.applyDynamic = applyDynamicChange
            }

            HfxDesignTheme(
                style = if (uiStyle == 1) HfxStyle.Material3 else HfxStyle.Miuix,
                dark = dark,
                controller = controller,
                // MIUIX 下这个值必须无效：MIUIX 分支要逐像素保持现状
                dynamicColor = dynamicColor && uiStyle == 1,
                dynamicEpoch = dynamicEpoch,
            ) {
                // 六位码确认框挂在根布局：用户在文件列表、设置页任何地方都能看到它
                PairingPromptHost()
                HfxApp(
                    activity = this,
                    themeMode = themeMode,
                    onThemeModeChange = applyThemeChange,
                    uiStyle = uiStyle,
                    onUiStyleChange = applyStyleChange,
                    dynamicColor = dynamicColor,
                    onDynamicColorChange = applyDynamicChange,
                )
            }
        }
    }
}
