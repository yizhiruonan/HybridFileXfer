package top.weixiansen574.hybridfilexfer.core.pairing;

import java.util.concurrent.atomic.AtomicInteger;

/**
 * 「应用现在是不是在前台」的判断口。
 *
 * <p>为什么配对要看这个：确认框是**应用自己的界面**（这一版不做独立 Activity / 通知弹窗），
 * 锁屏或用户在别的页面时它根本不会显示。那种情况下继续等，等于让电脑端一直挂着一条
 * 永远等不到确认的连接 —— 用户看到的是"连不上，没有提示"。
 * 所以不在前台就**当场拒绝**，并在日志里说明"是没看到，不是用户拒绝"。
 *
 * <p>做成接口是为了让 Confirmer 能在 JVM 用例里被断言（真实现在 UI 层维护计数）。
 */
public interface PairingForeground {

    boolean isForeground();

    /**
     * 计数式实现：Activity 的 onStart/onStop 各加减一。
     *
     * <p>为什么用计数而不是布尔：多窗口 / 分屏下可能有多个实例，布尔在"一个退出、
     * 另一个还在"时会把前台判成后台，直接导致配对永远被拒。
     */
    final class Counter implements PairingForeground {
        private final AtomicInteger started = new AtomicInteger();

        public void onActivityStarted() {
            started.incrementAndGet();
        }

        public void onActivityStopped() {
            started.updateAndGet(value -> value > 0 ? value - 1 : 0);
        }

        @Override
        public boolean isForeground() {
            return started.get() > 0;
        }
    }
}
