package top.weixiansen574.hybridfilexfer.compose

import org.junit.Assert.assertEquals
import top.weixiansen574.hybridfilexfer.compose.design.HfxButtonTokens
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 「把通道开满」弹窗的可见性 / 配色判据。
 *
 * <p>对应用户报的那个小 bug：点「榨干 IO」时先闪一下「用 ROOT 一键开启」再消失。
 * 契约（用户 2026-12-05 明确）：
 * - 「一键开启」只能在**点「确定」之后**的子窗口里出现，点确定前完全不渲染；
 * - 权限还在探测（未知）时也不许出现，不能靠延迟/动画盖住；
 * - 取消 / 返回 / 点弹窗外 / 界面重建 → 不进子窗口、不出现按钮；
 * - 「确定」是主色（蓝）按钮，「稍后」「不再提示」是次级（灰）按钮。
 */
class BoostDialogUiTest {

    private val root = BoostPrivilege.ROOT
    private val shizuku = BoostPrivilege.SHIZUKU

    private fun shownGate() = BoostOpenGate().apply { onShown(true) }
    private fun confirmedGate() = shownGate().apply { confirm() }

    // —— 1) 点「确定」之前：不进子窗口，也不出现「一键开启」 ——

    @Test
    fun beforeConfirm_subWindowStaysClosed() {
        assertFalse("没点确定就不该进子窗口", BoostDialogUi.subWindow(shownGate()))
    }

    @Test
    fun beforeConfirm_oneTapOpenNeverRenders() {
        assertFalse(
            "没点确定就出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = shownGate()),
        )
    }

    @Test
    fun beforeConfirm_evenWithExplicitEntry_noButton() {
        // 设置 →「榨干 IO」特意点进来，同样不算确认
        val gate = BoostOpenGate().apply { onShown(true) }
        assertFalse(
            "从设置特意点进来也不许先冒出按钮",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = gate),
        )
    }

    // —— 2) 探测中（权限未知）：不渲染，即使手里有上一次的缓存结论 ——

    @Test
    fun probing_hidesOneTapOpen() {
        assertFalse(
            "权限还在探测就出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = true, privilege = null, missingCount = 2, gate = confirmedGate()),
        )
    }

    @Test
    fun probingWithCachedPrivilege_stillHides() {
        // PrivCheck 有 30 秒缓存：探测中就可能已经握着「已授权」这个旧结论，
        // 这时若按 privilege != null 渲染，按钮会先冒出来再被探测结果收回去 —— 就是用户看到的那一闪
        assertFalse(
            "探测中拿着缓存结论也不能渲染按钮",
            BoostDialogUi.oneTapOpenVisible(probing = true, privilege = root, missingCount = 2, gate = confirmedGate()),
        )
    }

    // —— 3) 未知 → 已授权：仍然要等「确定」 ——

    @Test
    fun unknownToGranted_needsConfirmBeforeButton() {
        // 探测前
        assertFalse(
            "探测前就出现按钮",
            BoostDialogUi.oneTapOpenVisible(probing = true, privilege = null, missingCount = 2, gate = shownGate()),
        )
        // 探测回来：已授权，但用户还没点确定
        assertFalse(
            "刚探到 ROOT、用户还没点确定就出现按钮",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = shownGate()),
        )
        // 点了确定 → 子窗口里才出现
        val gate = shownGate()
        assertTrue(gate.confirm())
        assertTrue(
            "确认之后子窗口里应该有「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = gate),
        )
    }

    @Test
    fun unknownToGranted_shizukuAlsoNeedsConfirm() {
        assertFalse(
            "Shizuku 已授权也要先点确定",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = shizuku, missingCount = 2, gate = shownGate()),
        )
        val gate = shownGate().apply { confirm() }
        assertTrue(BoostDialogUi.oneTapOpenVisible(probing = false, privilege = shizuku, missingCount = 2, gate = gate))
    }

    // —— 4) 未知 → 无权限 / 等待授权 / 探测失败：一律没有按钮 ——

    @Test
    fun unknownToNoPermission_neverShowsButton() {
        assertNull("未授权不该算有权限", BoostPrivilege.of("未授权", "未运行"))
        assertFalse(
            "没有权限时出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = null, missingCount = 2, gate = confirmedGate()),
        )
    }

    @Test
    fun waitingForGrant_neverShowsButton() {
        val waiting = BoostPrivilege.of("等待授权", "未运行")
        assertNull("授权框还挂着不算有权限", waiting)
        assertFalse(
            "等待授权时出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = waiting, missingCount = 2, gate = confirmedGate()),
        )
    }

    @Test
    fun probeFailure_neverShowsButton() {
        // PrivCheck 探测抛异常时给「未授权」/「不可用」；弹窗侧则是 probing 一直没落地
        val failed = BoostPrivilege.of("未授权", "不可用")
        assertNull(failed)
        assertFalse(
            "探测失败后出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = failed, missingCount = 2, gate = confirmedGate()),
        )
        assertFalse(
            "探测卡住（probing 一直为 true）时出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = true, privilege = null, missingCount = 2, gate = confirmedGate()),
        )
    }

    // —— 5) 取消 / 返回 / 点外面 / 重建：不进子窗口、没有按钮 ——

    @Test
    fun dismissAfterConfirm_hidesSubWindowAndButton() {
        val gate = confirmedGate()
        assertTrue(BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = gate))
        gate.dismiss()
        assertFalse("关掉弹窗后还在子窗口里", BoostDialogUi.subWindow(gate))
        assertFalse(
            "关掉弹窗后还留着「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = gate),
        )
    }

    @Test
    fun rebuild_startsFromNoButton() {
        val rebuilt = shownGate()
        assertFalse("界面重建后不该继承确认", BoostDialogUi.subWindow(rebuilt))
        assertFalse(
            "界面重建后出现了「一键开启」",
            BoostDialogUi.oneTapOpenVisible(probing = false, privilege = root, missingCount = 2, gate = rebuilt),
        )
    }

    // —— 6) 「一键开启」逐条补开：同一条只开一次，换下一条可以再开 ——

    @Test
    fun oneTapOpen_sameSlotOnlyOnce() {
        val gate = confirmedGate()
        assertTrue(
            "确认后这一条还没试过，应该可点",
            BoostDialogUi.oneTapOpenEnabled(0, emptySet(), probing = false, privilege = root, missingCount = 2, gate = gate),
        )
        assertFalse(
            "同一条已经开过还允许再开",
            BoostDialogUi.oneTapOpenEnabled(0, setOf(0), probing = false, privilege = root, missingCount = 2, gate = gate),
        )
        assertTrue(
            "换到下一条应该还能开",
            BoostDialogUi.oneTapOpenEnabled(1, setOf(0), probing = false, privilege = root, missingCount = 2, gate = gate),
        )
    }

    @Test
    fun oneTapOpen_disabledBeforeConfirm() {
        assertFalse(
            "没确认时「一键开启」不能是可点的",
            BoostDialogUi.oneTapOpenEnabled(0, emptySet(), probing = false, privilege = root, missingCount = 2, gate = shownGate()),
        )
    }

    // —— 7) 配色：确定=主色，稍后/不再提示=次级；浅色深色都要看得清 ——

    @Test
    fun confirmIsPrimaryButton() {
        assertEquals(
            "「确定」应该是蓝色主按钮",
            BoostDialogUi.Emphasis.PRIMARY,
            BoostDialogUi.emphasis(BoostDialogUi.Action.CONFIRM),
        )
    }

    @Test
    fun cancelButtonsAreSecondary() {
        assertEquals(BoostDialogUi.Emphasis.SECONDARY, BoostDialogUi.emphasis(BoostDialogUi.Action.LATER))
        assertEquals(BoostDialogUi.Emphasis.SECONDARY, BoostDialogUi.emphasis(BoostDialogUi.Action.NEVER_ASK_AGAIN))
    }

    @Test
    fun oneTapOpenIsPrimaryAction() {
        assertEquals(BoostDialogUi.Emphasis.PRIMARY, BoostDialogUi.emphasis(BoostDialogUi.Action.ONE_TAP_OPEN))
    }

    @Test
    fun primaryButtonContrastIsReadableInBothThemes() {
        val light = HfxButtonTokens.contrastRatio(HfxButtonTokens.ON_PRIMARY, HfxButtonTokens.PRIMARY_LIGHT)
        val dark = HfxButtonTokens.contrastRatio(HfxButtonTokens.ON_PRIMARY, HfxButtonTokens.PRIMARY_DARK)
        assertTrue("浅色主题主按钮对比度只有 " + light, light >= 4.5)
        assertTrue("深色主题主按钮对比度只有 " + dark, dark >= 4.5)
    }

    @Test
    fun secondaryButtonContrastIsReadableInBothThemes() {
        val light = HfxButtonTokens.contrastRatio(HfxButtonTokens.ON_SECONDARY_LIGHT, HfxButtonTokens.SECONDARY_LIGHT)
        val dark = HfxButtonTokens.contrastRatio(HfxButtonTokens.ON_SECONDARY_DARK, HfxButtonTokens.SECONDARY_DARK)
        assertTrue("浅色主题次级按钮对比度只有 " + light, light >= 4.5)
        assertTrue("深色主题次级按钮对比度只有 " + dark, dark >= 4.5)
    }

    @Test
    fun primaryAndSecondaryAreVisuallyDistinct() {
        val lightDelta = HfxButtonTokens.contrastRatio(HfxButtonTokens.PRIMARY_LIGHT, HfxButtonTokens.SECONDARY_LIGHT)
        assertTrue("主/次按钮底色几乎分不出来（对比度 " + lightDelta + "）", lightDelta >= 1.4)
    }
}
