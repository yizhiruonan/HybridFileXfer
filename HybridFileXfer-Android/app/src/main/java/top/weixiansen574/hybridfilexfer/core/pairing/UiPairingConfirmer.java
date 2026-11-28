package top.weixiansen574.hybridfilexfer.core.pairing;

/**
 * 手机侧真正实现"问用户"的那一层（§5.13「发 CONFIRM 之前给用户看码」）。
 *
 * <p>它只做三件事：判前置条件 → 挂一条待确认请求 → 等界面给结果。
 * 六位码怎么画、按钮放哪儿是 Compose 的事（{@code PairingPromptHost}），两者通过
 * {@link PairingRequests} 那一个槽通信 —— 这样这一层能在 JVM 上被测，不用起界面。
 *
 * <p>三条硬规则（都是"别让用户莫名其妙连不上"）：
 * <ul>
 *   <li>不在前台 → 立刻回 {@link PairingRequests.Reason#NOT_FOREGROUND}，不让电脑干等；</li>
 *   <li>已有一条在等 → 回 {@link PairingRequests.Reason#BUSY}，正在确认的那条不受影响；</li>
 *   <li>超时/取消 → 回 {@link PairingRequests.Reason#USER_CANCELLED}/{@code TIMEOUT} <b>并清槽</b>，
 *       界面上不会留一个点不动的框。</li>
 * </ul>
 */
public final class UiPairingConfirmer implements PairHandshake.Confirmer {

    /** 日志口（生产传 {@code HFXLog::d}，用例传一个收集器）。 */
    public interface Logger {
        void log(String message);
    }

    private final PairingRequests requests;
    private final PairingForeground foreground;
    private final Logger logger;

    public UiPairingConfirmer(PairingRequests requests, PairingForeground foreground, Logger logger) {
        this.requests = requests;
        this.foreground = foreground;
        this.logger = logger;
    }

    @Override
    public int confirm(String sasCode, String peerName, int timeoutMs) {
        if (foreground == null || !foreground.isForeground()) {
            // 用户根本没看到这个框：协议码只能是"没确认"，但日志必须说清是哪种
            log(PairingRequests.Reason.NOT_FOREGROUND, peerName);
            return PairingRequests.Reason.NOT_FOREGROUND.code;
        }
        PairingRequests.Request request = requests.offer(peerName, sasCode, timeoutMs);
        if (request == null) {
            PairingRequests.Request occupant = requests.current();
            log(PairingRequests.Reason.BUSY,
                    occupant != null ? occupant.peerName : peerName);
            return PairingRequests.Reason.BUSY.code;
        }
        // 这条日志是给"第二台电脑连不进来"准备的：接受循环是串行的，等确认的这段时间
        // 别的电脑只能排队。不说清楚的话，用户看到的现象是"连不上"，而真正原因是
        // 我们在等另一台电脑的确认 —— 两种情况的排查方向完全相反。
        int seconds = Math.max(1, timeoutMs / 1000);
        logger.log("正在等待用户确认配对（对方 " + peerName + "），期间的连接会排队（最长 "
                + seconds + " 秒）");
        int code = request.await(timeoutMs);
        if (code == PairWire.ERR_NONE) {
            requests.approve(request);
            logger.log(PairingRequests.approvedText(peerName));
            return code;
        }
        if (code == PairingRequests.Reason.TIMEOUT.code) {
            // 超时可能是"界面没来得及收尾"：这里补一刀，保证槽一定被清掉
            requests.expireIfDue();
            if (!request.isDecided()) {
                requests.refuse(request, PairingRequests.Reason.TIMEOUT);
            }
            log(PairingRequests.Reason.TIMEOUT, peerName);
            return PairingRequests.Reason.TIMEOUT.code;
        }
        // 界面点了取消（或返回键）：它自己已经清槽，这里只补日志
        requests.refuse(request, PairingRequests.Reason.USER_CANCELLED);
        log(PairingRequests.Reason.USER_CANCELLED, peerName);
        return code;
    }

    private void log(PairingRequests.Reason reason, String peerName) {
        if (logger != null) {
            logger.log(PairingRequests.logText(reason, peerName));
        }
    }
}
