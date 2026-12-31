package top.weixiansen574.hybridfilexfer.core.pairing;

/**
 * 手机侧真正实现"问用户"的那一层（§5.13「发 CONFIRM 之前给用户看码」）。
 *
 * <p>它只做三件事：判前置条件 → 挂一条待确认请求 → 等界面给结果。
 * 六位码怎么画、按钮放哪儿是 Compose 的事（{@code PairingPromptHost}），两者通过
 * {@link PairingRequests} 那一个槽通信 —— 这样这一层能在 JVM 上被测，不用起界面。
 *
 * <p>后台且提供了 {@link Notifier} 时，请求仍会挂起并通过通知显示六位码；用户点通知打开
 * 应用后在同一确认框批准。没有通知呈现手段时仍立即拒绝，绝不让电脑空等用户看不到的提示。
 */
public final class UiPairingConfirmer implements PairHandshake.Confirmer {

    /** 后台把待确认请求显示到通知栏/横幅，并在决议或超时后清除。 */
    public interface Notifier {
        void onPending(PairingRequests.Request request);

        void onResolved(PairingRequests.Request request);
    }

    /** 日志口（生产传 HFXLog::d，用例传一个收集器）。 */
    public interface Logger {
        void log(String message);
    }

    private final PairingRequests requests;
    private final PairingForeground foreground;
    private final Logger logger;
    private final Notifier notifier;

    public UiPairingConfirmer(PairingRequests requests, PairingForeground foreground, Logger logger) {
        this(requests, foreground, logger, null);
    }

    public UiPairingConfirmer(PairingRequests requests, PairingForeground foreground,
                              Logger logger, Notifier notifier) {
        this.requests = requests;
        this.foreground = foreground;
        this.logger = logger;
        this.notifier = notifier;
    }

    @Override
    public int confirm(String sasCode, String peerName, int timeoutMs) {
        boolean foregroundVisible = foreground != null && foreground.isForeground();
        if (!foregroundVisible && notifier == null) {
            // 没有后台呈现手段时仍立即拒绝：不能让电脑端空等一个用户看不到的框。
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
        boolean notified = false;
        try {
            if (!foregroundVisible) {
                // 通知本身显示六位码；请求继续挂着，用户打开应用或点通知后可在确认框里批准。
                logger.log("配对请求：手机不在前台，已发通知显示六位码并等待确认（对方 "
                        + peerName + "，最长 " + seconds + " 秒）");
                notifier.onPending(request);
                notified = true;
            } else {
                logger.log("正在等待用户确认配对（对方 " + peerName + "），期间的连接会排队（最长 "
                        + seconds + " 秒）");
            }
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
        } finally {
            if (notified) {
                notifier.onResolved(request);
            }
        }
    }

    private void log(PairingRequests.Reason reason, String peerName) {
        if (logger != null) {
            logger.log(PairingRequests.logText(reason, peerName));
        }
    }
}
