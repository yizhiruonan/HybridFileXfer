package top.weixiansen574.hybridfilexfer.core.pairing;

/**
 * 配对相关运行期单例的**唯一入口**。
 *
 * <p>为什么集中在一个类里：配对要跨三层共享同一份状态 —— 服务端（握手线程）挂请求、
 * 界面（Compose）取请求并给结果、Activity 维护前台标志。以前这些状态各建各的，
 * 结果就是"库里都有、谁也没接上"。这里只放**必须全局唯一**的东西：
 * 一个待确认槽、一个前台计数。
 *
 * <p>密钥材料（身份、信任表）不在这里：它们要按 Context 的私有目录加载，
 * 属于会话装配那一步（见 {@code HFXServer} 的接线）。
 */
public final class PairingHub {

    private static final PairingRequests REQUESTS =
            new PairingRequests(PairingRequests.SYSTEM_CLOCK);

    private static final PairingForeground.Counter FOREGROUND = new PairingForeground.Counter();

    private PairingHub() {
    }

    public static PairingRequests requests() {
        return REQUESTS;
    }

    public static PairingForeground foreground() {
        return FOREGROUND;
    }

    /** UI 层用：把当前待确认的那条取出来画对话框（没有就 null）。 */
    public static PairingRequests.Request pending() {
        // 顺手收尾：到点没确认的那条必须在这里被清掉，否则界面上会留一个点不动的框
        REQUESTS.expireIfDue();
        return REQUESTS.current();
    }

    /** UI 层用：用户点了确认。 */
    public static boolean approve(PairingRequests.Request request) {
        return REQUESTS.approve(request);
    }

    /** UI 层用：用户点了取消。 */
    public static boolean cancel(PairingRequests.Request request) {
        return REQUESTS.refuse(request, PairingRequests.Reason.USER_CANCELLED);
    }

    /** Activity 生命周期挂钩（onStart / onStop）。 */
    public static void onActivityStarted() {
        FOREGROUND.onActivityStarted();
    }

    public static void onActivityStopped() {
        FOREGROUND.onActivityStopped();
    }
}
