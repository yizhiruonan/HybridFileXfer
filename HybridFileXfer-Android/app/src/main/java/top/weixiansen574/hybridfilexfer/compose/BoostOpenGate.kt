package top.weixiansen574.hybridfilexfer.compose

/**
 * 「榨干 IO」自动开通道的确认闸门。
 *
 * <p>这个类只回答一个问题：**这一拍该不该去跑 su / adb 改系统开关**。
 * 弹窗出现、权限探测回来、用户点「确定」、取消 / 返回 / 点弹窗外、界面重建 —— 全部只经过这里，
 * 所以 `app/src/test` 里直接构造它就能把这些路径全测到（原先这段判断散在 BoostDialog 的两个
 * LaunchedEffect 里，Compose 状态在没有真机的情况下一条都断言不了）。
 *
 * <p>公开而不是 internal：JVM 单测要直接构造它，Kotlin 的 internal 会把成员名字改掉。
 *
 * <p>纯 Kotlin：不碰 Android / Compose。
 */
class BoostOpenGate {

    /** 这次弹窗是用户特意点进来的（设置 →「榨干 IO」），还是主页自己冒出来的（只记录，不影响放行） */
    private var explicitEntry = false
    /** 用户点过「确定」 */
    private var confirmed = false
    /** 自动那一遍已经跑过了（许可只能领一次） */
    private var opened = false
    /** 弹窗被取消 / 关掉了 */
    private var closed = false

    val entryIsExplicit: Boolean
        get() = explicitEntry

    /**
     * 弹窗出现。
     *
     * @param explicitEntry 是不是用户特意从设置里点进来的。
     *   这个参数**只**记录入口来源，不参与任何放行判断：不管谁、从哪儿点开的弹窗，
     *   出现本身都不等于用户点了「确定」。
     */
    fun onShown(explicitEntry: Boolean) {
        this.explicitEntry = explicitEntry
    }

    /**
     * 用户明确点了「确定」。
     *
     * <p>这是**唯一**的确认入口：探测到权限、授权回调、界面重建、状态恢复都不算。
     *
     * @return 这次算不算一次新的确认。第二次起（误触 / 重组后再点）返回 false，
     *   调方据此保证「确认回调只触发一次」。
     */
    fun confirm(): Boolean {
        if (closed || confirmed) return false
        confirmed = true
        return true
    }

    /** 取消 / 返回 / 点弹窗外 / 弹窗销毁：一律不算确认，并且此前的确认一并作废 */
    fun dismiss() {
        closed = true
        confirmed = false
    }

    /** 现在放不放行自动开：用户确认过、权限真的到手、还没跑过、弹窗没被关掉 */
    fun canOpen(level: String?): Boolean = !closed && confirmed && !opened && level != null

    /**
     * 领一次性许可：返回 true 的那一次才真的去跑 kick，之后再问都是 false。
     */
    fun acquireOpenPermit(level: String?): Boolean {
        if (!canOpen(level)) return false
        opened = true
        return true
    }

    fun hasConfirmed(): Boolean = confirmed

    fun hasOpened(): Boolean = opened
}

/**
 * 「这台设备现在能用哪种高权限」的判定：只把 [PrivCheck] 的状态字符串翻译成人话，不碰 Android。
 *
 * <p>ROOT 的唯一判据是 `su` 真的拿到了 uid=0（PrivCheck 给「已授权」）。
 * 「等待授权」（授权框还挂着 / 用户没点）、「未授权」、「不可用」都不是权限到手。
 */
object BoostPrivilege {
    const val ROOT = "ROOT"
    const val SHIZUKU = "Shizuku（ADB）"

    fun of(rootStatus: String, shizukuStatus: String): String? = when {
        // 只有 su 真的拿到 uid=0 才算。之前「等待授权」也算 ROOT —— 授权框还挂着、
        // 用户还没点（或者点了拒绝但进程还在等）的那几秒里，代码会当成有权限直接去动系统开关
        rootStatus == "已授权" -> ROOT
        shizukuStatus == "已授权" -> SHIZUKU
        else -> null
    }
}
