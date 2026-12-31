package top.weixiansen574.hybridfilexfer;

/**
 * 进度窗口的进程级关闭策略（纯 Java 状态机，离线单测可直接驱动）。
 *
 * <p>为什么需要它：进度窗有三条显示路径——应用内 Compose 弹窗、通知点开的
 * {@code TransferProgressActivity} 紧凑窗、以及服务在后台用 {@code TYPE_APPLICATION_OVERLAY}
 * 画的全局悬浮窗。前两者关闭时只把自己的界面收起，传输仍在继续；后台全局刷新每 50ms
 * 看到「不在前台 + 紧凑窗不可见 + 传输仍活动」就会自动把悬浮窗重新显示出来，用户表现为
 * 关掉窗口后退出应用又突然弹出一个无遮罩、返回键也关不掉的悬浮窗。
 *
 * <p>规则：
 * <ul>
 *   <li>{@link #dismissCurrentTransfer()}：用户主动关闭任一进度窗，只关显示、不打断传输；
 *       本轮活动传输期间后台悬浮窗不得再自动显示，{@link #observeTransfer(boolean)} 连续看到
 *       active=true 也不会把这次关闭洗掉；</li>
 *   <li>{@link #observeTransfer(boolean)}：每拍报告当前是否有活动传输。从空闲进入活动态
 *       （真正的下一轮传输）才清除上一轮的关闭抑制；</li>
 *   <li>{@link #reopen()}：用户再次明确显示进度窗（重新点通知、回到应用使应用内进度窗
 *       再次可见、在传输页重新打开弹窗），清除抑制；</li>
 *   <li>{@link #beginNewTransfer()}：界面开始新一批传输时使用，同时把状态置为活动并清除抑制，
 *       覆盖前后两批之间短于一个 tick 的情况。</li>
 * </ul>
 */
public final class ProgressWindowPolicy {
    private static boolean transferActive;
    private static boolean dismissed;

    private ProgressWindowPolicy() {
    }

    /**
     * 每次刷新观测当前是否存在活动传输（包括电脑推送接收和双窗口上报的发送/接收）。
     * 空闲后再次活动的第一拍视为新一轮传输，上一轮关窗的抑制不再沿用。
     */
    public static synchronized void observeTransfer(boolean active) {
        if (!active) {
            transferActive = false;
            dismissed = false;
            return;
        }
        if (!transferActive) {
            transferActive = true;
            dismissed = false;
        }
    }

    /** 用户明确要求显示进度窗（重新点通知 / 回到应用看到应用内窗 / 手动重开弹窗）。 */
    public static synchronized void reopen() {
        dismissed = false;
    }

    /**
     * 用户主动关闭当前进度窗：只抑制自动重弹，不停止传输。
     * 同时把状态标成活动态，防止「关窗后第一拍 observeTransfer(true)」被误判成新传输而清掉抑制。
     */
    public static synchronized void dismissCurrentTransfer() {
        transferActive = true;
        dismissed = true;
    }

    /** 界面开始新一批传输：清除上一轮的关闭抑制并记为活动态。 */
    public static synchronized void beginNewTransfer() {
        transferActive = true;
        dismissed = false;
    }

    /** 当前活动传输是否被用户关闭过进度窗（后台全局悬浮窗此时不得自动显示）。 */
    public static synchronized boolean isDismissed() {
        return dismissed;
    }

    /** 仅离线单测使用：清空进程级状态，避免用例互相影响。 */
    public static synchronized void resetForTests() {
        transferActive = false;
        dismissed = false;
    }
}
