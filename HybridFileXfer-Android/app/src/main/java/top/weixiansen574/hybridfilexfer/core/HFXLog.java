package top.weixiansen574.hybridfilexfer.core;

import java.io.File;
import java.io.FileWriter;
import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.Locale;

import top.weixiansen574.hybridfilexfer.BuildConfig;

/**
 * 协议层时序插桩：把关键时序 append 到 /sdcard/Download/hfx_core.log（排查控制通道读串用）。
 *
 * 只在 DEBUG 构建里生效：release 包第一行就 return，零开销、不写文件。
 * 排障时用 debug 包即可复现完整时序（见 HANDOFF 第 5 节的时间对齐方法）。
 */
public final class HFXLog {
    /** SimpleDateFormat 非线程安全，而这里会被 6 条传输线程同时调用。 */
    private static final ThreadLocal<SimpleDateFormat> FMT = new ThreadLocal<SimpleDateFormat>() {
        @Override
        protected SimpleDateFormat initialValue() {
            return new SimpleDateFormat("HH:mm:ss.SSS", Locale.US);
        }
    };

    private HFXLog() {
    }

    /**
     * 配对/扫码相关日志：**无条件**进 logcat（release 也打），并顺手写进调试文件。
     *
     * <p>为什么单独开一条口子：{@link #d} 被 {@code BuildConfig.DEBUG} 挡着，release 包里
     * 一行都不输出 —— 真机上出了问题，logcat 里什么都看不到。配对与扫码报到都是"看不见的
     * 拒绝"（对端只看到连接被关掉），没有日志就完全无法定位。tag 固定 {@code HFXPAIR}。
     */
    public static void pair(String line) {
        // try/catch 是必须的：JVM 单测里没有 android.util.Log（调用会抛
        // "Method i in android.util.Log not mocked"）。日志是诊断用的，
        // **绝不能**因为写日志把协议流程打断。
        try {
            android.util.Log.i("HFXPAIR", line);
        } catch (Throwable ignored) {
        }
        d("PAIR " + line);
    }

    public static void pair(String line, Throwable e) {
        try {
            android.util.Log.i("HFXPAIR", line + " : " + e);
        } catch (Throwable ignored) {
        }
        d("PAIR " + line, e);
    }

    public static void d(String line) {
        if (!BuildConfig.DEBUG) {
            return;
        }
        try {
            File f = new File(android.os.Environment.getExternalStoragePublicDirectory(
                    android.os.Environment.DIRECTORY_DOWNLOADS), "hfx_core.log");
            FileWriter w = new FileWriter(f, true);
            w.write(FMT.get().format(new Date()) + "  " + line + "\n");
            w.close();
        } catch (Throwable ignored) {
        }
    }

    public static void d(String line, Throwable e) {
        if (!BuildConfig.DEBUG) {
            return;
        }
        StringBuilder sb = new StringBuilder(line);
        if (e != null) {
            sb.append(" : ").append(e);
            StackTraceElement[] st = e.getStackTrace();
            for (int i = 0; i < Math.min(4, st.length); i++) {
                sb.append(" | ").append(st[i]);
            }
        }
        d(sb.toString());
    }
}
