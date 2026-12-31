package top.weixiansen574.hybridfilexfer;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

/**
 * 通知点击落点的纯策略测试（r27）：
 * 连接级传输（手动发送/接收、←复制拉取、电脑推送自动拉取）只落紧凑进度窗；
 * 分享任务落 ShareActivity 任务面板；完全空闲才回主界面。
 */
public class NotificationClickPolicyTest {
    private static final String RECV = "正在接收文件";

    private static TransferNotification.ClickTarget targetOf(TransferNotification.Frame frame) {
        return TransferNotification.clickTargetFor(frame);
    }

    private static void assertCompact(TransferNotification.ClickTarget t, int expectedConnectionId) {
        assertEquals(TransferNotification.ClickTargetKind.COMPACT_PROGRESS, t.kind);
        assertTrue(t.opensCompactProgress());
        assertFalse("活动传输绝不能回主界面", t.opensMainApp());
        assertEquals("紧凑进度窗不是分享任务", -1, t.taskId);
        assertEquals(expectedConnectionId, t.connectionId);
        assertEquals(TransferNotification.REQUEST_COMPACT_PROGRESS_BASE + expectedConnectionId, t.requestCode);
    }

    @Test
    public void receivingConnectionTransferRoutesToCompactProgressOnly() {
        TransferNotification.View v = TransferNotification.View.connection(5, false, "in.bin", 512, 1024, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertCompact(targetOf(f), 5);
    }

    @Test
    public void sendingConnectionTransferRoutesToCompactProgressOnly() {
        TransferNotification.View v = TransferNotification.View.connection(2, true, "out.bin", 256, 1024, 1024, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertCompact(targetOf(f), 2);
    }

    @Test
    public void pausedConnectionTransferStillRoutesToCompactProgressNotMain() {
        TransferNotification.View v = TransferNotification.View.connection(4, false, "in.bin", 512, 1024, 0, true);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertTrue(f.paused);
        assertCompact(targetOf(f), 4);
    }

    @Test
    public void anyConnectionViewVariantNeverFallsBackToMainApp() {
        for (boolean sending : new boolean[]{true, false}) {
            for (boolean paused : new boolean[]{true, false}) {
                for (int conn = 0; conn <= 3; conn++) {
                    TransferNotification.View v = TransferNotification.View.connection(conn, sending, "f.bin", 1, 2, 0, paused);
                    assertCompact(targetOf(TransferNotification.Frame.progress(v, -1, RECV, false)), conn);
                }
            }
        }
    }

    @Test
    public void connectionTransferWinsOverStaleFinishedTaskPanelTarget() {
        // 队列里残留已收尾任务时 panelTargetTaskId 仍可能给出旧 taskId；连接级传输必须仍走紧凑进度窗
        TransferNotification.View v = TransferNotification.View.connection(6, false, "copy.bin", 10, 100, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 77, RECV, false);
        assertEquals(-1, f.targetTaskId);
        assertEquals(6, f.connectionId);
        assertCompact(targetOf(f), 6);
    }

    @Test
    public void liveShareTaskRoutesToItsOwnSharePanel() {
        TransferNotification.View v = TransferNotification.View.task(11, "a.bin", 1, 2, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 11, RECV, true);
        TransferNotification.ClickTarget t = targetOf(f);
        assertEquals(TransferNotification.ClickTargetKind.SHARE_TASK_PANEL, t.kind);
        assertFalse(t.opensMainApp());
        assertFalse(t.opensCompactProgress());
        assertEquals(11, t.taskId);
        assertEquals(-1, t.connectionId);
        assertEquals(TransferNotification.REQUEST_TASK_PANEL_BASE + 11, t.requestCode);
    }

    @Test
    public void pausedShareTaskAndMultiTaskRouteToSharePanelOfHeadTask() {
        TransferNotification.View single = TransferNotification.View.task(11, "a.bin", 1, 2, 0, true);
        TransferNotification.ClickTarget one = targetOf(TransferNotification.Frame.progress(single, 11, RECV, true));
        assertEquals(TransferNotification.ClickTargetKind.SHARE_TASK_PANEL, one.kind);
        assertEquals(11, one.taskId);
        TransferNotification.View multi = TransferNotification.View.tasks(7, 30, 100, 0, 2, "明细", false);
        TransferNotification.ClickTarget many = targetOf(TransferNotification.Frame.progress(multi, 7, RECV, true));
        assertEquals(TransferNotification.ClickTargetKind.SHARE_TASK_PANEL, many.kind);
        assertEquals(7, many.taskId);
        assertEquals(-1, many.connectionId);
        assertEquals(TransferNotification.REQUEST_TASK_PANEL_BASE + 7, many.requestCode);
    }

    @Test
    public void queuedOrPreparingTasksStillOpenTheirTaskPanel() {
        TransferNotification.Frame queued = TransferNotification.Frame.idle("已连接", "wlan0", 9, true);
        assertFalse(queued.hasProgress);
        TransferNotification.ClickTarget t = targetOf(queued);
        assertEquals(TransferNotification.ClickTargetKind.SHARE_TASK_PANEL, t.kind);
        assertFalse(t.opensMainApp());
        assertEquals(9, t.taskId);
        assertEquals(-1, t.connectionId);
        assertEquals(TransferNotification.REQUEST_TASK_PANEL_BASE + 9, t.requestCode);
    }

    @Test
    public void idlePersistentNotificationOnlyCaseThatOpensMainApp() {
        TransferNotification.Frame idle = TransferNotification.Frame.idle("等待连接", "等待电脑连接", -1, false);
        TransferNotification.ClickTarget t = targetOf(idle);
        assertEquals(TransferNotification.ClickTargetKind.MAIN_APP, t.kind);
        assertTrue(t.opensMainApp());
        assertFalse(t.opensCompactProgress());
        assertEquals(-1, t.taskId);
        assertEquals(-1, t.connectionId);
        assertEquals(TransferNotification.REQUEST_MAIN_APP, t.requestCode);
    }

    @Test
    public void nullFrameDegradesToIdleMainAppWithoutCrash() {
        TransferNotification.ClickTarget t = TransferNotification.clickTargetFor((TransferNotification.Frame) null);
        assertEquals(TransferNotification.ClickTargetKind.MAIN_APP, t.kind);
        assertEquals(0, t.requestCode);
    }

    @Test
    public void requestCodeRangesForMainTaskAndProgressNeverCollide() {
        int id = 3;
        TransferNotification.ClickTarget main = TransferNotification.clickTargetFor(-1, -1);
        TransferNotification.ClickTarget task = TransferNotification.clickTargetFor(id, -1);
        TransferNotification.ClickTarget progress = TransferNotification.clickTargetFor(-1, id);
        assertNotEquals(main.requestCode, task.requestCode);
        assertNotEquals(main.requestCode, progress.requestCode);
        assertNotEquals("同一连接号下任务面板与紧凑进度窗的 requestCode 也必须错开", task.requestCode, progress.requestCode);
        assertEquals(TransferNotification.REQUEST_COMPACT_PROGRESS_BASE + id, progress.requestCode);
        assertTrue(TransferNotification.REQUEST_COMPACT_PROGRESS_BASE > TransferNotification.REQUEST_TASK_PANEL_BASE);
    }

    @Test
    public void directPolicyTreatsAnyConnectionIdAsCompactProgress() {
        TransferNotification.ClickTarget t = TransferNotification.clickTargetFor(-1, 0);
        assertCompact(t, 0);
        TransferNotification.ClickTarget t2 = TransferNotification.clickTargetFor(-1, 42);
        assertCompact(t2, 42);
    }

    @Test
    public void onlyIdleTargetOpensMainApp() {
        assertTrue(TransferNotification.clickTargetFor(-1, -1).opensMainApp());
        assertFalse(TransferNotification.clickTargetFor(1, -1).opensMainApp());
        assertFalse(TransferNotification.clickTargetFor(-1, 1).opensMainApp());
    }
}
