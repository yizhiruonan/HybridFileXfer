package top.weixiansen574.hybridfilexfer;

import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Before;
import org.junit.Test;

/**
 * 进度窗关闭抑制的纯状态机测试（离线 JVM）：
 * 关窗后同一轮传输不得被自动重弹；真正的新一轮传输或用户显式重开才恢复。
 */
public class ProgressWindowPolicyTest {
    @Before
    public void reset() {
        ProgressWindowPolicy.resetForTests();
    }

    @Test
    public void dismissSuppressesRepeatedActiveTicksForSameTransfer() {
        ProgressWindowPolicy.observeTransfer(true);
        ProgressWindowPolicy.dismissCurrentTransfer();
        for (int i = 0; i < 200; i++) {
            ProgressWindowPolicy.observeTransfer(true);
            assertTrue("同一轮传输持续活动期间，关窗状态必须一直生效", ProgressWindowPolicy.isDismissed());
        }
    }

    @Test
    public void dismissMarksActiveSoFirstObserveTrueAfterCloseCannotClearIt() {
        // 用户在前台关掉应用内弹窗时，tick 可能还没观测过 active=true；
        // 关窗后下一拍不能把这次关闭当成“新传输”而清掉。
        ProgressWindowPolicy.dismissCurrentTransfer();
        ProgressWindowPolicy.observeTransfer(true);
        assertTrue(ProgressWindowPolicy.isDismissed());
    }

    @Test
    public void idleThenNewTransferClearsPreviousDismissal() {
        ProgressWindowPolicy.observeTransfer(true);
        ProgressWindowPolicy.dismissCurrentTransfer();
        ProgressWindowPolicy.observeTransfer(false);
        assertFalse("传输结束回到空闲后，上一轮关闭抑制应清掉", ProgressWindowPolicy.isDismissed());
        ProgressWindowPolicy.observeTransfer(true);
        assertFalse("下一轮传输需要重新允许显示进度窗", ProgressWindowPolicy.isDismissed());
        ProgressWindowPolicy.dismissCurrentTransfer();
        assertTrue(ProgressWindowPolicy.isDismissed());
    }

    @Test
    public void explicitReopenClearsDismissalButNextCloseSuppressesAgain() {
        ProgressWindowPolicy.observeTransfer(true);
        ProgressWindowPolicy.dismissCurrentTransfer();
        ProgressWindowPolicy.reopen();
        assertFalse(ProgressWindowPolicy.isDismissed());
        ProgressWindowPolicy.observeTransfer(true);
        ProgressWindowPolicy.dismissCurrentTransfer();
        assertTrue("再次关闭紧凑窗后仍必须抑制，而不是被上一次 reopen 永久放行", ProgressWindowPolicy.isDismissed());
    }

    @Test
    public void beginNewTransferClearsDismissalEvenWithoutIdleTick() {
        ProgressWindowPolicy.observeTransfer(true);
        ProgressWindowPolicy.dismissCurrentTransfer();
        ProgressWindowPolicy.beginNewTransfer();
        assertFalse(ProgressWindowPolicy.isDismissed());
        ProgressWindowPolicy.observeTransfer(true);
        assertFalse(ProgressWindowPolicy.isDismissed());
    }

    @Test
    public void idleAloneDoesNotSuppressNextTransfer() {
        ProgressWindowPolicy.observeTransfer(false);
        assertFalse(ProgressWindowPolicy.isDismissed());
        ProgressWindowPolicy.observeTransfer(true);
        assertFalse(ProgressWindowPolicy.isDismissed());
    }
}
