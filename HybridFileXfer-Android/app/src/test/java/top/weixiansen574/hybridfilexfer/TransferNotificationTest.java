package top.weixiansen574.hybridfilexfer;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.util.Arrays;
import java.util.List;

/**
 * 传输通知纯策略的确定性离线测试：文案/进度、按钮路由（任务级/连接级）、
 * 刷新闸门（去重/限频/收尾回落）、服务自有心跳（Ticker）生命周期、子通知签名。
 */
public class TransferNotificationTest {

    private static final String RECV = "正在接收文件";

    // ------------------------------------------------------------------
    // 格式化与百分比
    // ------------------------------------------------------------------

    @Test
    public void formatsSizesAndSpeedsForNotificationText() {
        assertEquals("0 B", TransferNotification.formatSize(0));
        assertEquals("0 B", TransferNotification.formatSize(-5));
        assertEquals("512 B", TransferNotification.formatSize(512));
        assertEquals("1 KB", TransferNotification.formatSize(1024));
        assertEquals("1.0 MB", TransferNotification.formatSize(1024L * 1024));
        assertEquals("3.00 GB", TransferNotification.formatSize(3L * 1024 * 1024 * 1024));
        assertEquals("0 B/s", TransferNotification.formatSpeed(0));
        assertEquals("1.0 MB/s", TransferNotification.formatSpeed(1024.0 * 1024.0));
    }

    @Test
    public void percentClampsToRangeAndHandlesZeroTotal() {
        assertEquals(25, TransferNotification.View.task(1, "a", 100, 400, 0, false).percent());
        assertEquals(100, TransferNotification.View.task(1, "a", 900, 400, 0, false).percent());
        assertEquals(100, TransferNotification.View.task(1, "a", 400, 400, 0, false).percent());
        assertEquals(0, TransferNotification.View.task(1, "a", 100, 0, 0, false).percent());
        assertEquals(0, TransferNotification.View.connection(2, true, "a", 100, 0, 0, false).percent());
    }

    // ------------------------------------------------------------------
    // 标题 / 正文 / 进度
    // ------------------------------------------------------------------

    @Test
    public void sendingFrameHasTitleDetailAndProgress() {
        TransferNotification.View v = TransferNotification.View.connection(2, true, "report.bin", 512, 1024, 1024L * 1024, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertTrue(f.hasProgress);
        assertEquals(50, f.percent);
        assertEquals("正在发送文件 · 50%", f.title);
        assertEquals("report.bin · 512 B / 1 KB · 1.0 MB/s", f.text);
        assertEquals(f.text, f.bigText);
        assertEquals(2, f.connectionId);
        assertEquals(-1, f.targetTaskId);
    }

    @Test
    public void receivingFrameUsesReceivingBaseTitle() {
        TransferNotification.View v = TransferNotification.View.connection(4, false, "in.mp4", 256, 1024, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertEquals("正在接收文件 · 25%", f.title);
        assertEquals("in.mp4 · 256 B / 1 KB", f.text);
        assertEquals(4, f.connectionId);
        assertFalse(f.paused);
    }

    @Test
    public void pausedFrameSaysPausedAndOmitsSpeed() {
        TransferNotification.View v = TransferNotification.View.connection(2, false, "in.mp4", 512, 1024, 1024L * 1024, true);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertTrue(f.paused);
        assertEquals("已暂停 · 50%", f.title);
        assertEquals("in.mp4 · 512 B / 1 KB", f.text);
    }

    @Test
    public void finishedDataShowsWrappingUpWithoutSpeed() {
        TransferNotification.View v = TransferNotification.View.task(9, "movie.mkv", 1024, 1024, 1024L * 1024, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 9, RECV, true);
        assertEquals(100, f.percent);
        assertEquals("正在发送文件 · 收尾中", f.title);
        assertEquals("movie.mkv · 1 KB / 1 KB", f.text);
        assertTrue(f.groupSummary);
        assertEquals(9, f.targetTaskId);
        assertEquals(-1, f.connectionId);
    }

    @Test
    public void multiTaskFrameAggregatesAndKeepsPerTaskDetailInBigText() {
        String detail = "1. a.bin · 50% · 1.0 MB/s\n2. b.bin · 10% · 0 B/s";
        TransferNotification.View v = TransferNotification.View.tasks(3, 300, 1000, 2L * 1024 * 1024, 2, detail, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 3, RECV, true);
        assertEquals("2 个任务 · 30% · 2.0 MB/s", f.title);
        assertEquals("300 B / 1000 B · 2.0 MB/s", f.text);
        assertEquals(detail, f.bigText);
        assertEquals(3, f.targetTaskId);
        assertEquals(-1, f.connectionId);
        assertEquals(Arrays.asList(TransferNotification.ActionKind.PAUSE_TASK,
                TransferNotification.ActionKind.CANCEL_KEEP_TASK,
                TransferNotification.ActionKind.CANCEL_DELETE_TASK), f.actions);
    }

    @Test
    public void multiTaskFrameReflectsPausedHead() {
        TransferNotification.View v = TransferNotification.View.tasks(3, 300, 1000, 0, 2, "明细", true);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 3, RECV, true);
        assertEquals("2 个任务 · 已暂停 · 30%", f.title);
        assertEquals(Arrays.asList(TransferNotification.ActionKind.RESUME_TASK,
                TransferNotification.ActionKind.CANCEL_KEEP_TASK,
                TransferNotification.ActionKind.CANCEL_DELETE_TASK), f.actions);
    }

    @Test
    public void detailClampsDoneToTotal() {
        TransferNotification.View v = TransferNotification.View.task(1, "a.bin", 4096, 1024, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 1, RECV, false);
        assertEquals(100, f.percent);
        assertEquals("a.bin · 1 KB / 1 KB", f.text);
    }

    // ------------------------------------------------------------------
    // 按钮路由：任务级 / 连接级 / 停止
    // ------------------------------------------------------------------

    private static List<TransferNotification.ActionKind> kinds(TransferNotification.ActionKind... k) {
        return Arrays.asList(k);
    }

    @Test
    public void liveTaskShowsPauseAndBothCancelChoices() {
        TransferNotification.View v = TransferNotification.View.task(11, "a.bin", 1, 2, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 11, RECV, true);
        assertEquals(11, f.targetTaskId);
        assertEquals(kinds(TransferNotification.ActionKind.PAUSE_TASK,
                TransferNotification.ActionKind.CANCEL_KEEP_TASK,
                TransferNotification.ActionKind.CANCEL_DELETE_TASK), f.actions);
        assertEquals("暂停", TransferNotification.ActionKind.PAUSE_TASK.label);
        assertEquals("继续", TransferNotification.ActionKind.RESUME_TASK.label);
        assertEquals("取消（保留）", TransferNotification.ActionKind.CANCEL_KEEP_TASK.label);
        assertEquals("取消（删除）", TransferNotification.ActionKind.CANCEL_DELETE_TASK.label);
    }

    @Test
    public void pausedTaskOffersResumeInsteadOfPause() {
        TransferNotification.View v = TransferNotification.View.task(11, "a.bin", 1, 2, 0, true);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 11, RECV, true);
        assertEquals(kinds(TransferNotification.ActionKind.RESUME_TASK,
                TransferNotification.ActionKind.CANCEL_KEEP_TASK,
                TransferNotification.ActionKind.CANCEL_DELETE_TASK), f.actions);
    }

    @Test
    public void connectionTransferGetsRealPauseCancelButtonsNotStopService() {
        // TransferScreen 手动发送/接收、PC 推送自动拉取：没有 SendTasks 任务号，只有连接号。
        TransferNotification.View v = TransferNotification.View.connection(5, false, "in.bin", 512, 1024, 0, false);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertEquals(-1, f.targetTaskId);
        assertEquals(5, f.connectionId);
        assertEquals(kinds(TransferNotification.ActionKind.PAUSE_CONNECTION,
                TransferNotification.ActionKind.CANCEL_KEEP_CONNECTION,
                TransferNotification.ActionKind.CANCEL_DELETE_CONNECTION), f.actions);
        assertFalse(f.actions.contains(TransferNotification.ActionKind.STOP_SERVICE));
        assertEquals("暂停", TransferNotification.ActionKind.PAUSE_CONNECTION.label);
        assertEquals("继续", TransferNotification.ActionKind.RESUME_CONNECTION.label);
        assertEquals("取消（保留）", TransferNotification.ActionKind.CANCEL_KEEP_CONNECTION.label);
        assertEquals("取消（删除）", TransferNotification.ActionKind.CANCEL_DELETE_CONNECTION.label);
    }

    @Test
    public void pausedConnectionOffersResumeAndKeepsConnectionId() {
        TransferNotification.View v = TransferNotification.View.connection(5, true, "out.bin", 512, 1024, 0, true);
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, -1, RECV, false);
        assertEquals(5, f.connectionId);
        assertEquals(kinds(TransferNotification.ActionKind.RESUME_CONNECTION,
                TransferNotification.ActionKind.CANCEL_KEEP_CONNECTION,
                TransferNotification.ActionKind.CANCEL_DELETE_CONNECTION), f.actions);
    }

    @Test
    public void connectionTransferDoesNotStealFinishedTaskPanelTargetOrButtons() {
        // 队列里残留已收尾任务时 panelTargetTaskId 仍可能返回旧 taskId；连接级传输不能被它带偏。
        TransferNotification.View v = TransferNotification.View.connection(2, false, "in.bin", 1, 2, 0, false);
        assertEquals(-1, TransferNotification.resolveTargetTaskId(v, 77));
        TransferNotification.Frame f = TransferNotification.Frame.progress(v, 77, RECV, false);
        assertEquals(-1, f.targetTaskId);
        assertEquals(2, f.connectionId);
        assertEquals(TransferNotification.ActionKind.PAUSE_CONNECTION, f.actions.get(0));
        assertEquals(3, f.actions.size());
    }

    @Test
    public void queuedOrPreparingTasksKeepCancelButtonsWithoutProgress() {
        TransferNotification.Frame f = TransferNotification.Frame.idle("已连接", "wlan0", 9, true);
        assertFalse(f.hasProgress);
        assertEquals(0, f.percent);
        assertEquals(9, f.targetTaskId);
        assertEquals(-1, f.connectionId);
        assertTrue(f.groupSummary);
        assertEquals(kinds(TransferNotification.ActionKind.CANCEL_KEEP_TASK,
                TransferNotification.ActionKind.CANCEL_DELETE_TASK), f.actions);
    }

    @Test
    public void idleWithoutTasksOnlyOffersStopService() {
        TransferNotification.Frame f = TransferNotification.Frame.idle("等待连接", "等待电脑连接", -1, false);
        assertFalse(f.hasProgress);
        assertEquals(-1, f.targetTaskId);
        assertFalse(f.groupSummary);
        assertEquals(kinds(TransferNotification.ActionKind.STOP_SERVICE), f.actions);
    }

    // ------------------------------------------------------------------
    // 帧签名：任何可见变化都要触发重发，完全相同不重发
    // ------------------------------------------------------------------

    @Test
    public void frameSignatureChangesWithAnyVisibleField() {
        TransferNotification.View base = TransferNotification.View.connection(2, false, "a.bin", 512, 1024, 1000, false);
        String sig = TransferNotification.Frame.progress(base, -1, RECV, false).signature();
        assertEquals(sig, TransferNotification.Frame.progress(
                TransferNotification.View.connection(2, false, "a.bin", 512, 1024, 1000, false), -1, RECV, false).signature());
        assertNotEquals(sig, TransferNotification.Frame.progress(
                TransferNotification.View.connection(2, false, "a.bin", 513, 1024, 1000, false), -1, RECV, false).signature());
        assertNotEquals(sig, TransferNotification.Frame.progress(
                TransferNotification.View.connection(2, false, "a.bin", 512, 1024, 1000, true), -1, RECV, false).signature());
        assertNotEquals(sig, TransferNotification.Frame.progress(base, -1, RECV, true).signature());
        assertNotEquals(sig, TransferNotification.Frame.progress(base, -1, "收件", false).signature());
        assertNotEquals(sig, TransferNotification.Frame.progress(
                TransferNotification.View.connection(3, false, "a.bin", 512, 1024, 1000, false), -1, RECV, false).signature());
        assertNotEquals(sig, TransferNotification.Frame.idle("等待连接", "等待电脑连接", -1, false).signature());
    }

    // ------------------------------------------------------------------
    // 刷新闸门
    // ------------------------------------------------------------------

    private static final long T0 = 10_000L;

    @Test
    public void firstProgressPostsImmediatelyThenThrottlesTo500ms() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        assertTrue(g.shouldPost("p1", true, T0, false));
        g.record("p1", true, T0);
        // 同内容永不重发（即使过了门闩）
        assertFalse(g.shouldPost("p1", true, T0 + 600, false));
        // 内容变了但还没到 500ms → 等
        for (long dt = 0; dt < 500; dt += 100) {
            assertFalse("dt=" + dt, g.shouldPost("p2", true, T0 + dt, false));
        }
        assertTrue(g.shouldPost("p2", true, T0 + 500, false));
        g.record("p2", true, T0 + 500);
        assertFalse(g.shouldPost("p3", true, T0 + 900, false));
        assertTrue(g.shouldPost("p3", true, T0 + 1000, false));
    }

    @Test
    public void forceAlwaysPostsEvenForIdenticalFrame() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        g.record("same", true, T0);
        assertFalse(g.shouldPost("same", true, T0 + 1, false));
        assertTrue(g.shouldPost("same", true, T0 + 1, true));
        g.record("idle", false, T0 + 2);
        assertTrue(g.shouldPost("idle", false, T0 + 3, true));
    }

    @Test
    public void finishingTransferFallsBackImmediatelyOnceThenStaysQuiet() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        g.record("progress", true, T0);
        // 进度 → 空闲：即使 10ms 后也立刻撤掉进度条和传输按钮
        assertTrue(g.shouldPost("idle", false, T0 + 10, false));
        g.record("idle", false, T0 + 10);
        assertFalse(g.isProgressShown());
        // 之后的空闲帧完全一样 → 不再 notify（不会每拍刷常驻通知）
        for (long dt = 100; dt <= 3000; dt += 100) {
            assertFalse("dt=" + dt, g.shouldPost("idle", false, T0 + 10 + dt, false));
        }
        // 但空闲状态本身变化（连接/断开/落点变化）→ 发一次
        assertTrue(g.shouldPost("idle-connected", false, T0 + 4000, false));
        g.record("idle-connected", false, T0 + 4000);
        assertFalse(g.shouldPost("idle-connected", false, T0 + 4100, false));
    }

    @Test
    public void newTransferAfterIdlePostsProgressImmediately() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        g.record("idle", false, T0);
        assertTrue(g.shouldPost("next-progress", true, T0 + 50, false));
        g.record("next-progress", true, T0 + 50);
        assertFalse(g.shouldPost("next-progress-2", true, T0 + 200, false));
        assertTrue(g.shouldPost("next-progress-2", true, T0 + 550, false));
    }

    @Test
    public void gateResetForgetsPreviousFrame() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        g.record("x", true, T0);
        assertFalse(g.shouldPost("x", true, T0 + 10, false));
        g.reset();
        assertTrue(g.shouldPost("x", true, T0 + 10, false));
        assertFalse(g.isProgressShown());
        assertEquals(0L, g.lastPostedAt());
    }

    @Test
    public void tenHzTickerWithContinuouslyChangingProgressNeverExceedsTwoNotifiesPerSecond() {
        // 模拟服务心跳每 100ms 一拍、进度每拍都在变：真正 notify 只能约 2Hz，且没有重复签名。
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        long first = -1;
        String lastSig = null;
        int posts = 0;
        for (long dt = 0; dt < 10_000; dt += 100) {
            long now = T0 + dt;
            String sig = "progress-" + dt;
            if (g.shouldPost(sig, true, now, false)) {
                if (first < 0) {
                    first = now;
                    assertEquals("first progress frame must be immediate", T0, now);
                }
                assertFalse("duplicate signature", sig.equals(lastSig));
                g.record(sig, true, now);
                lastSig = sig;
                posts++;
            }
        }
        // 10 秒内首次立即 + 每 500ms 一帧：最多 20 帧（2/s），远低于系统每包 5/s 上限
        assertTrue(posts <= 20);
        assertTrue(posts >= 19);
        assertEquals(20, posts);
    }

    @Test
    public void idleTickerProducesNoPostsAtAll() {
        TransferNotification.RefreshGate g = new TransferNotification.RefreshGate();
        int posts = 0;
        for (long dt = 0; dt <= 5_000; dt += 100) {
            if (g.shouldPost("idle", false, T0 + dt, false)) {
                g.record("idle", false, T0 + dt);
                posts++;
            }
        }
        assertEquals(1, posts);
    }

    // ------------------------------------------------------------------
    // 服务自有心跳 Ticker 生命周期
    // ------------------------------------------------------------------

    @Test
    public void tickerStartsOnceAndIsIdempotent() {
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertFalse(t.isScheduled());
        assertFalse(t.isBlocked());
        assertTrue(t.ensureScheduled());
        assertTrue(t.isScheduled());
        // onStartCommand 再次 ensure 不会起第二条链
        assertFalse(t.ensureScheduled());
        assertFalse(t.ensureScheduled());
        assertTrue(t.isScheduled());
    }

    @Test
    public void tickerTickConsumesScheduleAndCanRescheduleItself() {
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertTrue(t.ensureScheduled());
        assertTrue(t.onTickStart());
        assertFalse(t.isScheduled());
        // 一拍进行中又有 ensure（例如再收到一次 start intent）不会插队排第二拍
        assertFalse(t.ensureScheduled());
        assertTrue(t.reschedule());
        assertTrue(t.isScheduled());
        assertTrue(t.onTickStart());
    }

    @Test
    public void tickerBlockStopsInFlightTickAndRefusesReschedule() {
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertTrue(t.ensureScheduled());
        long gen = t.generation();
        t.block(); // stopEverything / onDestroy
        assertTrue(t.isBlocked());
        assertFalse(t.isScheduled());
        assertNotEquals(gen, t.generation());
        // 在途 tick 若仍然跑到：onTickStart 拒绝，run() 直接退出
        assertFalse(t.onTickStart());
        // 停止后旧链不得续命
        assertFalse(t.reschedule());
        assertFalse(t.ensureScheduled());
        assertFalse(t.isScheduled());
    }

    @Test
    public void tickerStopAfterScheduledTickDropsIt() {
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertTrue(t.ensureScheduled());
        t.block();
        // 即便系统已经派发了旧回调，onTickStart 也返回 false
        assertFalse(t.onTickStart());
        assertFalse(t.reschedule());
        assertFalse(t.isScheduled());
    }

    @Test
    public void tickerReopenOnServiceRevivalStartsFreshChainAndInvalidatesOldGeneration() {
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertTrue(t.ensureScheduled());
        long oldGen = t.generation();
        t.block(); // 用户点了停止
        t.reopen(); // 同一实例又被电脑/adb 拉起
        assertFalse(t.isBlocked());
        assertFalse(t.isScheduled());
        assertNotEquals(oldGen, t.generation());
        assertTrue(t.ensureScheduled());
        assertTrue(t.isScheduled());
        // 旧代次的在途 tick 不能再排下一拍（ServerService.run 比对 generation）
        long current = t.generation();
        assertTrue(t.onTickStart());
        assertTrue(t.reschedule());
        assertEquals(current, t.generation());
    }

    @Test
    public void tickerSurvivesFrameErrorsBecauseScheduleIsIndependentOfRefresh() {
        // 一拍内刷新抛异常只应被记录：状态机照常允许续排；这里验证续排不依赖任何刷新结果。
        TransferNotification.Ticker t = new TransferNotification.Ticker();
        assertTrue(t.ensureScheduled());
        try {
            assertTrue(t.onTickStart());
            throw new IllegalStateException("simulated refresh failure");
        } catch (IllegalStateException expected) {
            // ServerService.run 在 catch 之后仍会调用 scheduleNotificationTicker()
        }
        assertTrue(t.reschedule());
        assertTrue(t.isScheduled());
    }

    // ------------------------------------------------------------------
    // 子通知签名
    // ------------------------------------------------------------------

    @Test
    public void taskChildSignatureChangesOnlyWhenChildContentChanges() {
        String base = TransferNotification.taskChildSignature(3, SendTask.STATE_SENDING, 100, 1000, 50, 0, false);
        assertEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_SENDING, 100, 1000, 50, 0, false));
        assertNotEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_SENDING, 101, 1000, 50, 0, false));
        assertNotEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_SENDING, 100, 1000, 51, 0, false));
        assertNotEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_PAUSED, 100, 1000, 0, 0, false));
        assertNotEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_SENDING, 100, 1000, 0, 0, true));
        assertNotEquals(base, TransferNotification.taskChildSignature(3, SendTask.STATE_WAITING, 100, 1000, 50, 2, false));
        assertNotEquals(base, TransferNotification.taskChildSignature(4, SendTask.STATE_SENDING, 100, 1000, 50, 0, false));
    }
}
