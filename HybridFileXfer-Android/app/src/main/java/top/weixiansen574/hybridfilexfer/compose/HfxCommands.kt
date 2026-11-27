package top.weixiansen574.hybridfilexfer.compose

/**
 * "换主题 / 换风格"的唯一指令入口。
 *
 * 平时它什么都不做（没人调用）。存在的理由是**调试包**里那个广播入口：
 * 拍片子和自动截图时需要不碰 UI 就能切一次主题，但那个入口必须是"用户的另一只手"，
 * 不能是另一条路 —— 所以广播只负责调用这里，而这里持有的，正是设置页下拉选中时
 * **同一个 lambda**（见 MiuixMainActivity）。这样用广播做的验证，和用户点下拉等价。
 *
 * release 包里没有广播入口（那套代码只在 src/debug/ 里），所以这个类虽然存在但永远为空转。
 */
object HfxCommands {

    /** 由界面注册：写 Config → 通知重组 → 重设状态栏/窗口底色。注册的是界面上真正在用的那个回调 */
    internal var applyTheme: ((Int) -> Unit)? = null
    internal var applyStyle: ((Int) -> Unit)? = null
    internal var applyDynamic: ((Boolean) -> Unit)? = null

    /**
     * @return true 表示界面在线、已经按"用户点下拉"的路径切过去了；
     *         false 表示应用没在前台（调试入口会退化成写配置，只用于冷启动截图）
     */
    fun setThemeMode(mode: Int): Boolean {
        val handler = applyTheme ?: return false
        handler(mode.coerceIn(0, 2))
        return true
    }

    /** 界面是否在线（调试入口据此区分"真切换"和"写配置等冷启动"） */
    fun isLive(): Boolean = applyTheme != null

    fun setUiStyle(style: Int): Boolean {
        val handler = applyStyle ?: return false
        handler(if (style == 1) 1 else 0)
        return true
    }

    /** 动态取色开关。和设置页那个开关走同一个 lambda（理由同上面的注释） */
    fun setDynamicColor(enabled: Boolean): Boolean {
        val handler = applyDynamic ?: return false
        handler(enabled)
        return true
    }
}
