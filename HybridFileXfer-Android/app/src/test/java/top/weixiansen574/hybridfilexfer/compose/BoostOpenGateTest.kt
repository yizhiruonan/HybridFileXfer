package top.weixiansen574.hybridfilexfer.compose

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 「榨干 IO」Root 模式自动开通道的确认闸门回归测试。
 *
 * <p>复现的现场：Root 模式下弹窗一出现通道就被打开了，用户点没点「确定」都一样；
 * 取消 / 返回 / 点弹窗外 / 界面重建 / 授权回调也没被当成「没确认」。
 *
 * <p>判据全在 [BoostOpenGate] / [BoostPrivilege] 里，这里直接构造它们断言，
 * 不需要真机、不需要 Compose 运行时。
 */
class BoostOpenGateTest {

    private val root = BoostPrivilege.ROOT
    private val shizuku = BoostPrivilege.SHIZUKU

    /** bug 正现场：特意从设置「榨干 IO」点进来，没点「确定」就不许开通道 */
    @Test
    fun explicitEntryWithoutConfirm_doesNotOpen() {
        val gate = BoostOpenGate()
        gate.onShown(true)
        assertFalse("没点「确定」也放行了自动开通道", gate.canOpen(root))
        assertFalse("没点「确定」也跑去跑了 su / adb", gate.acquireOpenPermit(root))
        assertFalse(gate.hasOpened())
    }

    /** 主页自己冒出来的那次同样不许自己开 */
    @Test
    fun autoPromptWithoutConfirm_doesNotOpen() {
        val gate = BoostOpenGate()
        gate.onShown(false)
        assertFalse(gate.canOpen(root))
        assertFalse(gate.acquireOpenPermit(shizuku))
    }

    /** 取消 / 返回 / 点弹窗外 / 弹窗销毁：都不算确认 */
    @Test
    fun dismiss_neverCountsAsConfirm() {
        val gate = BoostOpenGate()
        gate.onShown(true)
        gate.dismiss()
        assertFalse("关掉弹窗后还能开", gate.canOpen(root))
        assertFalse(gate.acquireOpenPermit(root))
    }

    /** 先确认、再取消（弹窗被关掉）：已经跑过的许可作废，不许再开 */
    @Test
    fun dismissAfterConfirm_revokesPendingOpen() {
        val gate = BoostOpenGate()
        gate.onShown(false)
        assertTrue(gate.confirm())
        gate.dismiss()
        assertFalse("弹窗都关了还去开通道", gate.canOpen(root))
        assertFalse(gate.acquireOpenPermit(root))
        assertFalse(gate.hasOpened())
    }

    /** 点了「确定」：开一次，而且只开一次 */
    @Test
    fun confirm_opensExactlyOnce() {
        val gate = BoostOpenGate()
        gate.onShown(false)
        assertTrue(gate.confirm())
        assertTrue("点了确定却没开", gate.acquireOpenPermit(root))
        assertFalse("确认回调触发了第二次", gate.acquireOpenPermit(root))
        assertTrue(gate.hasOpened())
    }

    /** 重复点「确定」（误触 / 重组后再点）：后面的都不算新的确认，也不会再开一遍 */
    @Test
    fun repeatedConfirm_onlyFirstCounts() {
        val gate = BoostOpenGate()
        gate.onShown(false)
        assertTrue(gate.confirm())
        // 第一次确认领走那唯一的许可
        assertTrue(gate.acquireOpenPermit(root))
        assertFalse("第二次「确定」又被当成一次新确认", gate.confirm())
        assertFalse("第二次「确定」又开了一遍", gate.acquireOpenPermit(root))
        assertTrue(gate.hasOpened())
    }

    /** 界面重建 / 状态恢复：新闸门一定回到「没确认过」，重建不能绕过确认也不能重复开 */
    @Test
    fun rebuild_neitherBypassesConfirmNorRepeatsOpen() {
        val before = BoostOpenGate()
        before.onShown(true)
        before.confirm()
        assertTrue(before.acquireOpenPermit(root))

        // Activity 重建 → 闸门是 remember 的，会重新构造一个
        val rebuilt = BoostOpenGate()
        rebuilt.onShown(true) // 重建时仍然是从「榨干 IO」进来的
        assertFalse("重建后没确认就开", rebuilt.canOpen(root))
        assertFalse("重建后没确认就开", rebuilt.acquireOpenPermit(root))
        // 重建后再确认一次，才允许开（而且照样只开一次）
        assertTrue(rebuilt.confirm())
        assertTrue(rebuilt.acquireOpenPermit(root))
        assertFalse(rebuilt.acquireOpenPermit(root))
    }

    /** 权限没到手（等待授权 / 未授权）：点了「确定」也不能开，await 授权框不能算数 */
    @Test
    fun confirmWithoutGrantedPrivilege_doesNotOpen() {
        val gate = BoostOpenGate()
        gate.onShown(true)
        assertTrue(gate.confirm())
        assertFalse(gate.acquireOpenPermit(null))
        assertFalse("没权限还是开了", gate.hasOpened())
    }

    /** 非 Root 模式（没有高权限）：确认照样算数，只是没东西可自动开，走逐条手动引导 */
    @Test
    fun confirmWithoutPrivilege_stillCountsForManualGuide() {
        val gate = BoostOpenGate()
        gate.onShown(false)
        assertTrue(gate.confirm())
        assertTrue(gate.hasConfirmed())
        assertFalse(gate.acquireOpenPermit(null))
    }

    /** Root 授权还在等用户点（"等待授权"）不能当成授权成功 */
    @Test
    fun waitingForRootGrant_isNotPrivilege() {
        assertNull("授权框还挂着就算 ROOT 了", BoostPrivilege.of("等待授权", "未运行"))
        assertNull(BoostPrivilege.of("未授权", "未运行"))
        assertNull(BoostPrivilege.of("未授权", "未授权"))
        assertNull(BoostPrivilege.of("不可用", "不可用"))
    }

    @Test
    fun grantedRoot_isRoot() {
        assertEquals(BoostPrivilege.ROOT, BoostPrivilege.of("已授权", "未运行"))
    }

    @Test
    fun grantedShizuku_isShizuku() {
        assertEquals(BoostPrivilege.SHIZUKU, BoostPrivilege.of("未授权", "已授权"))
    }

    /** 入口来源只记录，不影响放行（「特意点进来」不是确认） */
    @Test
    fun entryOrigin_isRecordedButNeverGrants() {
        val explicit = BoostOpenGate()
        explicit.onShown(true)
        assertTrue(explicit.entryIsExplicit)
        assertFalse(explicit.canOpen(root))

        val automatic = BoostOpenGate()
        automatic.onShown(false)
        assertFalse(automatic.entryIsExplicit)
        assertFalse(automatic.canOpen(root))
    }
}
