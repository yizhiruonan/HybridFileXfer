package top.weixiansen574.hybridfilexfer.debug

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import top.weixiansen574.hybridfilexfer.Config
import top.weixiansen574.hybridfilexfer.compose.HfxCommands

/**
 * 调试包专用的"换主题 / 换风格"入口（release 包里不存在这个类）。
 *
 * 用法（脚本、拍片子用，不用手点）：
 * <pre>
 * adb shell am broadcast -n top.weixiansen574.hybridfilexfer/.debug.HfxDebugThemeReceiver \
 *     -a top.weixiansen574.hybridfilexfer.DEBUG_THEME --ei mode 1
 * adb shell am broadcast -n top.weixiansen574.hybridfilexfer/.debug.HfxDebugThemeReceiver \
 *     -a top.weixiansen574.hybridfilexfer.DEBUG_STYLE --ei style 1
 * </pre>
 *
 * 两条硬性要求（设计时就是这么定的）：
 * 1. **走用户那条路**：这里只调用 [HfxCommands]，而它持有的是设置页下拉选中时的**同一个 lambda**
 *    （写 Config → 改 state 触发表情重组 → 重设窗口底色和系统明暗）。绝不在这里直接改
 *    Miuix 的 ColorSchemeMode —— 否则用它做的验证就证明不了"用户点下拉能用"。
 * 2. **只认本机调试调用**：清单里限定了 DUMP 权限（只有 shell/system 能发），
 *    这里再要求 intent 显式点名本应用的组件。
 */
class HfxDebugThemeReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        val component = intent.component
        if (component == null || component.packageName != context.packageName) {
            // 不是点名给本应用的广播，直接丢掉（防止被别的应用当成"改配置"的后门）
            Log.w(TAG, "拒绝非显式广播：${intent.action}")
            return
        }
        when (intent.action) {
            ACTION_THEME -> {
                val mode = intent.getIntExtra("mode", -1)
                if (mode !in 0..2) {
                    Log.w(TAG, "mode 必须是 0/1/2，收到 $mode")
                    return
                }
                val live = HfxCommands.setThemeMode(mode)
                if (!live) {
                    // 界面没在前台：退化成"写配置 + 下次冷启动生效"。
                    // 这条路只能用来拍冷启动，不能用来证明"切换"（日志里会明确写出来）。
                    Config.getInstance(context).themeMode = mode
                    Log.w(TAG, "界面不在前台，只写了配置 mode=$mode（冷启动才会生效）")
                } else {
                    Log.i(TAG, "已按用户点下拉的同一条路径切换明暗 mode=$mode")
                }
            }

            ACTION_STYLE -> {
                val style = intent.getIntExtra("style", -1)
                if (style !in 0..1) {
                    Log.w(TAG, "style 必须是 0/1，收到 $style")
                    return
                }
                val live = HfxCommands.setUiStyle(style)
                if (!live) {
                    Config.getInstance(context).uiStyle = style
                    Log.w(TAG, "界面不在前台，只写了配置 style=$style")
                } else {
                    Log.i(TAG, "已按用户点下拉的同一条路径切换风格 style=$style")
                }
            }

            ACTION_DYNAMIC -> {
                val on = intent.getBooleanExtra("on", false)
                val live = HfxCommands.setDynamicColor(on)
                if (!live) {
                    Config.getInstance(context).dynamicColor = on
                    Log.w(TAG, "界面不在前台，只写了配置 dynamic=$on")
                } else {
                    Log.i(TAG, "已按用户拨开关的同一条路径切换动态取色 on=$on")
                }
            }

            ACTION_DUMP -> {
                val config = Config.getInstance(context)
                Log.i(
                    TAG,
                    "themeMode=${config.themeMode} uiStyle=${config.uiStyle} " +
                        "dynamic=${config.dynamicColor} 界面在线=${HfxCommands.isLive()}",
                )
            }

            else -> Log.w(TAG, "不认识的 action：${intent.action}")
        }
    }

    private companion object {
        const val TAG = "HfxDebugTheme"
        const val ACTION_THEME = "top.weixiansen574.hybridfilexfer.DEBUG_THEME"
        const val ACTION_STYLE = "top.weixiansen574.hybridfilexfer.DEBUG_STYLE"
        const val ACTION_DYNAMIC = "top.weixiansen574.hybridfilexfer.DEBUG_DYNAMIC"
        const val ACTION_DUMP = "top.weixiansen574.hybridfilexfer.DEBUG_DUMP"
    }
}
