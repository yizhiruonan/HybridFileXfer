package top.weixiansen574.hybridfilexfer.core.pairing;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * 「等用户在手机上确认配对」的那**一个**待决请求（§5.13：一次只问一个人）。
 *
 * <p>为什么是单槽而不是队列：用户屏幕上只可能有一个六位码。若允许两个请求同时挂着，
 * 用户看到的码和他正在确认的那台设备就对不上号了 —— 那正是配对最怕的错。
 * 所以这里写死：槽被占时**后来者直接被拒**（{@link #offer} 返回 null），正在确认的那条不受影响。
 *
 * <p>时钟是注入的（{@link Clock}）：超时行为要靠用例断言，而 {@code System.currentTimeMillis()}
 * 会让用例只能靠 sleep —— 慢，而且不稳。
 */
public final class PairingRequests {

    /** 注入时钟（用例用可控时钟，生产用 {@link #SYSTEM_CLOCK}）。 */
    public interface Clock {
        long now();
    }

    public static final Clock SYSTEM_CLOCK = new Clock() {
        @Override
        public long now() {
            return System.currentTimeMillis();
        }
    };

    /**
     * 请求没被确认的原因。
     *
     * <p><b>协议码可以合并，日志不许合并</b>：三种情况对电脑端都是"没确认"（都回
     * {@code PE_USER_DECLINED}），但对排查的人来说是完全不同的事 —— 一个是用户没看到，
     * 一个是用户点了取消，一个是用户一直没点。日志里全写成 declined，等于没有日志。
     */
    public enum Reason {
        /** 手机不在前台（锁屏 / 用户在别的页面）：请求根本没让用户看到。 */
        NOT_FOREGROUND(PairWire.PE_USER_DECLINED, "手机不在前台（用户在别的页面或锁屏）"),
        /** 已经有一条在等确认：后来者被拒（保证用户看到的码与被确认的设备一一对应）。 */
        BUSY(PairWire.PE_BUSY, "已有待确认请求"),
        /** 用户明确点了取消。 */
        USER_CANCELLED(PairWire.PE_USER_DECLINED, "用户点了取消"),
        /** 等满超时没人点。 */
        TIMEOUT(PairWire.PE_USER_DECLINED, "等满等待时间未确认"),
        /** 用户点了确认（不是"没被确认"，单独列出来免得日志口径混在一起）。 */
        APPROVED(PairWire.ERR_NONE, "用户已确认");

        public final int code;
        public final String text;

        Reason(int code, String text) {
            this.code = code;
            this.text = text;
        }
    }

    /** 一条待决请求：界面读它来画对话框，{@link #await} 让握手线程等结果。 */
    public static final class Request {
        public final String peerName;
        public final String sasCode;
        public final long deadlineMs;
        private final CompletableFuture<Integer> promise = new CompletableFuture<>();

        Request(String peerName, String sasCode, long deadlineMs) {
            this.peerName = peerName;
            this.sasCode = sasCode;
            this.deadlineMs = deadlineMs;
        }

        public boolean isDecided() {
            return promise.isDone();
        }

        public boolean isDue(long now) {
            return now >= deadlineMs;
        }

        /** 等界面给结果；到点没结果就按超时返回（调用方随后清槽）。 */
        public int await(long ms) {
            try {
                return promise.get(Math.max(0, ms), TimeUnit.MILLISECONDS);
            } catch (TimeoutException e) {
                return Reason.TIMEOUT.code;
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return Reason.USER_CANCELLED.code;
            } catch (ExecutionException e) {
                return Reason.USER_CANCELLED.code;
            }
        }

        void complete(int code) {
            promise.complete(code);
        }
    }

    private final Clock clock;
    private Request pending;

    public PairingRequests(Clock clock) {
        this.clock = clock == null ? SYSTEM_CLOCK : clock;
    }

    /**
     * 挂一条待确认请求。
     *
     * @return 新建的请求；槽里已经有一条没决的，返回 {@code null}（**后来者被拒**）
     */
    public synchronized Request offer(String peerName, String sasCode, int timeoutMs) {
        if (pending != null && !pending.isDecided()) {
            return null;
        }
        pending = new Request(peerName, sasCode, clock.now() + Math.max(0, timeoutMs));
        return pending;
    }

    /** 当前待确认的那条（界面轮询用）；没有就 null。 */
    public synchronized Request current() {
        return pending != null && !pending.isDecided() ? pending : null;
    }

    /** 用户点了确认。 */
    public synchronized boolean approve(Request request) {
        return decide(request, Reason.APPROVED.code);
    }

    /** 拒绝（取消 / 不在前台 / 超时）。 */
    public synchronized boolean refuse(Request request, Reason reason) {
        return decide(request, reason.code);
    }

    /**
     * 到点自动收尾：超时后**必须把槽清掉**，否则界面上留着一个永远点不动的对话框。
     *
     * @return 刚被收尾的那条请求；没到期或槽是空的返回 null
     */
    public synchronized Request expireIfDue() {
        Request request = current();
        if (request == null || !request.isDue(clock.now())) {
            return null;
        }
        decide(request, Reason.TIMEOUT.code);
        return request;
    }

    /**
     * 定结果并清槽。
     *
     * <p>只对"当前这条 + 尚未决定"生效：**重复 resolve 不许覆盖已决结果**
     * （界面连点两下、或者超时和用户点取消撞在一起时，先到的那个说了算）。
     */
    private boolean decide(Request request, int code) {
        if (request == null || request != pending || request.isDecided()) {
            return false;
        }
        request.complete(code);
        pending = null;
        return true;
    }

    /**
     * 一条能直接写进日志的话（四种原因四句话）。
     *
     * <p>要求出成纯函数，是为了让"日志有没有说谎"这件事能被用例断言 ——
     * 日志写错不会报错，只会在半年后有人查"为什么连不上"时才暴露。
     */
    public static String logText(Reason reason, String peerName) {
        String who = peerName == null || peerName.isEmpty() ? "" : "（对方 " + peerName + "）";
        return "配对请求被拒：" + reason.text + who + " → 回 " + codeName(reason.code);
    }

    /** 确认那条不是"被拒"，单独一句，免得日志口径混在一起。 */
    public static String approvedText(String peerName) {
        String who = peerName == null || peerName.isEmpty() ? "" : "（对方 " + peerName + "）";
        return "配对已确认" + who;
    }

    private static String codeName(int code) {
        if (code == PairWire.ERR_NONE) {
            return "ERR_NONE";
        }
        if (code == PairWire.PE_BUSY) {
            return "PE_BUSY";
        }
        if (code == PairWire.PE_USER_DECLINED) {
            return "PE_USER_DECLINED";
        }
        return "PE(" + code + ")";
    }
}
