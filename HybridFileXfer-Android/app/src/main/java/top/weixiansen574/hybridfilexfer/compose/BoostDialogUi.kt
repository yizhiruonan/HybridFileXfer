package top.weixiansen574.hybridfilexfer.compose

/**
 * 「把通道开满」弹窗里"什么该看得见、按钮该是哪一档"的判断，全部收在这里。
 *
 * <p>纯 Kotlin：不碰 Compose / Android，`app/src/test` 里直接构造断言，
 * 不必等真机 —— 之前这些判断散在 @Composable 里，一条都测不了，于是"按钮先出现再消失"
 * 这种一闪而过的渲染问题只能靠人眼发现。
 *
 * <p>为什么按钮不能只看 `privilege != null`：PrivCheck 有 30 秒缓存，探测还没落地时
 * 手里可能已经握着上一次的「已授权」；照那个值渲染，按钮就会先冒出来再被真正的探测结果收回，
 * 正是用户看到的那一闪。所以这里把「探测中」「还没确认」「不在子窗口」全部当成**不渲染**。
 */
object BoostDialogUi {

    /** 弹窗里可点的动作（只区分配色/可见性，不承载行为） */
    enum class Action { CONFIRM, LATER, NEVER_ASK_AGAIN, ONE_TAP_OPEN }

    /** 视觉层级：主（品牌蓝实心）/ 次（灰底） */
    enum class Emphasis { PRIMARY, SECONDARY }

    /**
     * 按钮层级：「确定」和子窗口里的「一键开启」是主色；
     * 「稍后」「不再提示」是次级 —— 让用户一眼看出"哪个是继续"。
     */
    fun emphasis(action: Action): Emphasis = when (action) {
        Action.CONFIRM, Action.ONE_TAP_OPEN -> Emphasis.PRIMARY
        Action.LATER, Action.NEVER_ASK_AGAIN -> Emphasis.SECONDARY
    }

    /**
     * 子窗口（逐条引导）是否该出现。
     *
     * <p>只有点过「确定」才有；取消 / 返回 / 点弹窗外会把闸门关掉（[BoostOpenGate.dismiss]），
     * 界面重建则是新闸门，两者都回到 false。
     */
    fun subWindow(gate: BoostOpenGate): Boolean = gate.hasConfirmed()

    /**
     * 「一键开启」按钮渲染不渲染。
     *
     * <p>四个条件缺一不可：在子窗口里（＝点过确定）、探测已落地、权限真的到手、还有缺的链路。
     */
    fun oneTapOpenVisible(
        probing: Boolean,
        privilege: String?,
        missingCount: Int,
        gate: BoostOpenGate,
    ): Boolean = subWindow(gate) && !probing && privilege != null && missingCount > 0

    /** 可不可点：可见 + 这一条还没试过（同一条只补开一次，逐条往下走） */
    fun oneTapOpenEnabled(
        index: Int,
        tried: Set<Int>,
        probing: Boolean,
        privilege: String?,
        missingCount: Int,
        gate: BoostOpenGate,
    ): Boolean = oneTapOpenVisible(probing, privilege, missingCount, gate) && index !in tried
}
