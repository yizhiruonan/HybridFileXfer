package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertSame;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 「等用户确认」这个槽的用例：**占槽拒绝 / 超时清槽 / 决议不可覆盖**，加四种日志互不相同。
 *
 * <p>为什么这些值得单独测：这一层全是"出错时的行为"，正常路径根本走不到 ——
 * 而它出错的表现是"用户看到一个点不动的框"或者"两个请求的码串了"，
 * 两种都不会报错，只会被当成"这软件连不上"。
 */
public class PairingRequestsTest {

    /** 可控时钟：超时行为必须能被断言，靠 sleep 会又慢又飘。 */
    private static final class FakeClock implements PairingRequests.Clock {
        long now = 1_000_000L;

        @Override
        public long now() {
            return now;
        }
    }

    private static final class RecordingLogger implements UiPairingConfirmer.Logger {
        final List<String> lines = Collections.synchronizedList(new ArrayList<>());

        @Override
        public void log(String message) {
            lines.add(message);
        }
    }

    private static final PairingForeground ALWAYS = new PairingForeground() {
        @Override
        public boolean isForeground() {
            return true;
        }
    };

    private static final class RecordingNotifier implements UiPairingConfirmer.Notifier {
        final List<PairingRequests.Request> pending = Collections.synchronizedList(new ArrayList<>());
        final List<PairingRequests.Request> resolved = Collections.synchronizedList(new ArrayList<>());

        @Override
        public void onPending(PairingRequests.Request request) {
            pending.add(request);
        }

        @Override
        public void onResolved(PairingRequests.Request request) {
            resolved.add(request);
        }
    }

    /** 第二个请求必须被拒，而且**第一个不受影响**（码、截止时间都不能被动过）。 */
    @Test
    public void secondOfferIsRefusedAndFirstUnaffected() {
        PairingRequests requests = new PairingRequests(new FakeClock());
        PairingRequests.Request first = requests.offer("电脑-A", "123456", 60_000);
        assertNotNull(first);
        long deadline = first.deadlineMs;

        assertNull("槽里已有请求时，后来者必须被拒", requests.offer("电脑-B", "654321", 60_000));
        assertEquals("123456", first.sasCode);
        assertEquals(deadline, first.deadlineMs);
        assertSame(first, requests.current());
    }

    /** 到点没确认 ⇒ 回 declined **并且槽被清掉**（否则界面上就是那个点不动的框）。 */
    @Test
    public void expiryClearsTheSlot() {
        FakeClock clock = new FakeClock();
        PairingRequests requests = new PairingRequests(clock);
        PairingRequests.Request request = requests.offer("电脑-A", "123456", 60_000);

        clock.now += 59_999;
        assertNull("还没到点不许收尾", requests.expireIfDue());
        assertSame(request, requests.current());

        clock.now += 1;
        assertSame(request, requests.expireIfDue());
        assertNull("超时之后槽必须是空的", requests.current());
        assertEquals(PairWire.PE_USER_DECLINED, request.await(0));
        assertTrue(request.isDecided());
    }

    /** 确认一次之后槽空了，**再确认一次不许覆盖已决结果**。 */
    @Test
    public void approveClearsSlotAndRepeatDoesNotOverwrite() throws Exception {
        PairingRequests requests = new PairingRequests(new FakeClock());
        PairingRequests.Request request = requests.offer("电脑-A", "123456", 60_000);

        assertTrue(requests.approve(request));
        assertNull(requests.current());
        assertEquals(PairWire.ERR_NONE, request.await(0));

        assertFalse("重复决议必须被忽略", requests.approve(request));
        assertFalse(requests.refuse(request, PairingRequests.Reason.USER_CANCELLED));
        assertEquals("已决结果不许被覆盖", PairWire.ERR_NONE, request.await(0));
    }

    /** 取消同理：清槽 + 回 declined，重复决议无效。 */
    @Test
    public void refuseClearsSlot() {
        PairingRequests requests = new PairingRequests(new FakeClock());
        PairingRequests.Request request = requests.offer("电脑-A", "123456", 60_000);

        assertTrue(requests.refuse(request, PairingRequests.Reason.USER_CANCELLED));
        assertNull(requests.current());
        assertEquals(PairWire.PE_USER_DECLINED, request.await(0));
        assertFalse(requests.refuse(request, PairingRequests.Reason.TIMEOUT));
    }

    /** 四种原因 ⇒ 四句不同的话（协议码可以合并，日志不许合并）。 */
    @Test
    public void fourReasonsProduceFourDistinctLogLines() {
        String notForeground = PairingRequests.logText(PairingRequests.Reason.NOT_FOREGROUND, "电脑-A");
        String busy = PairingRequests.logText(PairingRequests.Reason.BUSY, "电脑-A");
        String cancelled = PairingRequests.logText(PairingRequests.Reason.USER_CANCELLED, "电脑-A");
        String timeout = PairingRequests.logText(PairingRequests.Reason.TIMEOUT, "电脑-A");

        List<String> all = new ArrayList<>();
        Collections.addAll(all, notForeground, busy, cancelled, timeout);
        assertEquals("四句话必须互不相同", 4, all.stream().distinct().count());

        assertTrue(notForeground.contains("不在前台"));
        assertTrue(busy.contains("已有待确认请求"));
        assertTrue(cancelled.contains("取消"));
        assertTrue(timeout.contains("未确认"));
        // 码也写进日志里：查问题时能直接对上电脑端那句
        assertTrue(busy.contains("PE_BUSY"));
        assertTrue(notForeground.contains("PE_USER_DECLINED"));
        assertTrue(cancelled.contains("PE_USER_DECLINED"));
        assertTrue(timeout.contains("PE_USER_DECLINED"));
        // 对方名字要出现，否则多台电脑时不知道是谁
        assertTrue(all.stream().allMatch(line -> line.contains("电脑-A")));
    }

    /** 不在前台：立刻回 declined，日志说"没看到"而不是"用户拒绝"。 */
    @Test
    public void confirmerRefusesWhenNotForeground() {
        PairingRequests requests = new PairingRequests(new FakeClock());
        RecordingLogger logger = new RecordingLogger();
        UiPairingConfirmer confirmer = new UiPairingConfirmer(requests, new PairingForeground() {
            @Override
            public boolean isForeground() {
                return false;
            }
        }, logger);

        assertEquals(PairWire.PE_USER_DECLINED, confirmer.confirm("123456", "电脑-A", 60_000));
        assertEquals(1, logger.lines.size());
        assertEquals(PairingRequests.logText(PairingRequests.Reason.NOT_FOREGROUND, "电脑-A"),
                logger.lines.get(0));
        assertNull("拒绝之后槽不许被占着", requests.current());
    }

    /** 后台有通知呈现时不能立刻拒绝：挂起请求、通知显示并等待确认，结束后清除通知。 */
    @Test
    public void backgroundRequestIsNotifiedAndWaitsForApproval() throws Exception {
        PairingRequests requests = new PairingRequests(new FakeClock());
        RecordingLogger logger = new RecordingLogger();
        RecordingNotifier notifier = new RecordingNotifier();
        UiPairingConfirmer confirmer = new UiPairingConfirmer(requests, new PairingForeground() {
            @Override
            public boolean isForeground() {
                return false;
            }
        }, logger, notifier);

        final int[] result = {Integer.MIN_VALUE};
        Thread worker = new Thread(() -> result[0] = confirmer.confirm("654321", "电脑-B", 5_000));
        worker.start();

        PairingRequests.Request pending = waitForRequest(requests);
        assertEquals("654321", pending.sasCode);
        assertEquals(1, notifier.pending.size());
        assertSame(pending, notifier.pending.get(0));
        assertTrue(logger.lines.get(0).contains("已发通知"));
        assertTrue(logger.lines.get(0).contains("电脑-B"));

        assertTrue(requests.approve(pending));
        worker.join(5_000);
        assertEquals(PairWire.ERR_NONE, result[0]);
        assertNull(requests.current());
        assertEquals(1, notifier.resolved.size());
        assertSame(pending, notifier.resolved.get(0));
        assertEquals(PairingRequests.approvedText("电脑-B"), logger.lines.get(1));
    }

    /** 已有一条在等：后来者立刻拿 PE_BUSY，且**不打扰**正在确认的那条。 */
    @Test
    public void confirmerReturnsBusyWhenSlotOccupied() {
        PairingRequests requests = new PairingRequests(new FakeClock());
        RecordingLogger logger = new RecordingLogger();
        UiPairingConfirmer confirmer = new UiPairingConfirmer(requests, ALWAYS, logger);
        PairingRequests.Request occupant = requests.offer("电脑-A", "123456", 60_000);

        assertEquals(PairWire.PE_BUSY, confirmer.confirm("654321", "电脑-B", 60_000));
        assertSame("正在确认的那条必须原封不动", occupant, requests.current());
        assertEquals("123456", occupant.sasCode);
        assertTrue(logger.lines.get(0).contains("PE_BUSY"));
        assertTrue("日志要指出占着槽的是谁", logger.lines.get(0).contains("电脑-A"));
    }

    /** 正常路径：界面点确认 → confirm 返回 ERR_NONE，日志写"已确认"。 */
    @Test
    public void confirmerApprovesFromUi() throws Exception {
        PairingRequests requests = new PairingRequests(new FakeClock());
        RecordingLogger logger = new RecordingLogger();
        UiPairingConfirmer confirmer = new UiPairingConfirmer(requests, ALWAYS, logger);

        final int[] result = {Integer.MIN_VALUE};
        Thread worker = new Thread(() -> result[0] = confirmer.confirm("123456", "电脑-A", 5_000));
        worker.start();

        PairingRequests.Request pending = waitForRequest(requests);
        assertEquals("123456", pending.sasCode);
        assertTrue(requests.approve(pending));
        worker.join(5_000);

        assertEquals(PairWire.ERR_NONE, result[0]);
        assertNull(requests.current());
        // 第一句必须是"正在等确认"：这条日志解释的是"别的电脑为什么连不进来"
        assertEquals(true, logger.lines.get(0).contains("正在等待用户确认配对"));
        assertEquals(true, logger.lines.get(0).contains("排队"));
        assertEquals(PairingRequests.approvedText("电脑-A"), logger.lines.get(1));
        assertNotEquals(0, logger.lines.get(0).length());
    }

    private static PairingRequests.Request waitForRequest(PairingRequests requests) throws Exception {
        long deadline = System.currentTimeMillis() + 5_000;
        while (System.currentTimeMillis() < deadline) {
            PairingRequests.Request request = requests.current();
            if (request != null) {
                return request;
            }
            Thread.sleep(10);
        }
        throw new AssertionError("等不到挂起的配对请求");
    }
}
