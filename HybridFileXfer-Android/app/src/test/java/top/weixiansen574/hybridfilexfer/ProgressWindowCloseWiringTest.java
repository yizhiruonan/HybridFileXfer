package top.weixiansen574.hybridfilexfer;

import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * 幽灵进度条修复（安卓 notify-r28）的接线守卫（纯 JVM，不访问设备/真实数据）：
 * 应用内弹窗、通知紧凑窗、全局系统悬浮窗三条路径必须共用 ProgressWindowPolicy：
 * 主动关窗只关显示且当前传输不再自动重弹；悬浮窗自身必须有可点击关闭；显式重开/新传输恢复。
 */
public class ProgressWindowCloseWiringTest {
    private static final Path MAIN = Path.of("src/main/java/top/weixiansen574/hybridfilexfer");

    private static String code(String relative) throws IOException {
        StringBuilder kept = new StringBuilder();
        for (String line : Files.readAllLines(MAIN.resolve(relative), StandardCharsets.UTF_8)) {
            String trimmed = line.trim();
            if (trimmed.startsWith("//") || trimmed.startsWith("*") || trimmed.startsWith("/*")) {
                continue;
            }
            kept.append(line).append('\n');
        }
        return kept.toString();
    }

    private static int near(String source, String anchor, String needle, int window) {
        int at = source.indexOf(anchor);
        assertTrue("找不到锚点: " + anchor, at >= 0);
        int hit = source.indexOf(needle, at);
        assertTrue("锚点后找不到: " + needle, hit >= at);
        return hit - at <= window ? hit : -1;
    }

    @Test
    public void overlayClosesWithoutTouchingTransferAndSuppressesAutoReshow() throws IOException {
        String overlay = code("compose/GlobalTransferOverlay.kt");
        int dismiss = overlay.indexOf("internal fun dismissForCurrentTransfer() {");
        assertTrue("悬浮窗关闭入口必须存在", dismiss > 0);
        int end = overlay.indexOf("fun hide()", dismiss);
        assertTrue(end > dismiss);
        String body = overlay.substring(dismiss, end);
        assertTrue("关闭先记录本轮抑制", body.contains("ProgressWindowPolicy.dismissCurrentTransfer()"));
        assertTrue("关闭同时从 WindowManager 移除视图", body.contains("hide()"));
        assertFalse("关闭悬浮窗绝不暂停/取消真实传输",
                body.contains("pauseTransfer") || body.contains("cancelTransfer") || body.contains("abortTransfer"));
        assertTrue("刷新在显示前检查关闭抑制",
                near(overlay, "fun refresh(context: Context)", "ProgressWindowPolicy.isDismissed()", 2400) > 0);
        assertTrue("关闭抑制生效时先隐藏已有悬浮窗",
                near(overlay, "ProgressWindowPolicy.isDismissed()", "hide()", 120) > 0);
        int suppressedGuard = overlay.indexOf("if (ServerService.appVisible || ServerService.progressWindowVisible");
        int suppressedReturn = overlay.indexOf("return", suppressedGuard);
        int showCall = overlay.indexOf("show(context)", suppressedGuard);
        assertTrue("抑制分支在调用 show(context) 前直接 return，不会 50ms 后重弹",
                suppressedGuard > 0 && suppressedReturn > suppressedGuard && suppressedReturn < showCall);
    }

    @Test
    public void overlayPassesExplicitCloseControlToSharedPanel() throws IOException {
        String overlay = code("compose/GlobalTransferOverlay.kt");
        assertTrue("悬浮窗卡片必须显示关闭控件", near(overlay, "ReceiveProgressPanel(", "showWindowClose = true", 700) > 0);
        assertTrue("按钮回调走抑制关闭而非裸 hide() 后等刷新重弹",
                near(overlay, "onDismiss = { dismissForCurrentTransfer() }", "dismissForCurrentTransfer()", 80) > 0);
        String dialogs = code("compose/Dialogs.kt");
        assertTrue("共享面板新增默认关闭的 showWindowClose 参数",
                dialogs.contains("showWindowClose: Boolean = false,"));
        int branch = dialogs.indexOf("if (showWindowClose) {");
        assertTrue("仅在显式开启时渲染关闭控件（其他窗口外观不变）", branch > 0);
        String control = dialogs.substring(branch, dialogs.indexOf("} else {", branch));
        assertTrue("关闭控件可点击并调用 onDismiss", control.contains(".clickable {") && control.contains("onDismiss()"));
        assertTrue("关闭控件有文字与无障碍标签", control.contains("×") && control.contains("关闭进度窗口"));
        assertTrue("关闭控件在标题行内并保留原标题", control.contains("title"));
        assertFalse("关闭控件不调用取消/暂停，只关窗",
                control.contains("cancelTransfer") || control.contains("pauseTransfer"));
    }

    @Test
    public void compactActivityUserCloseSuppressesButAutoFinishDoesNot() throws IOException {
        String act = code("compose/TransferProgressActivity.kt");
        int close = act.indexOf("private fun closeWindow(userDismissed: Boolean = false) {");
        assertTrue("closeWindow 区分用户关闭与传输结束自动收窗", close > 0);
        int closeEnd = act.indexOf("override fun dispatchTouchEvent", close);
        String closeBody = act.substring(close, closeEnd);
        assertTrue("用户关闭时记录当前传输的抑制", closeBody.contains("if (userDismissed) {")
                && closeBody.contains("ProgressWindowPolicy.dismissCurrentTransfer()"));
        assertTrue("两种关闭都摘掉独立任务", closeBody.contains("finishAndRemoveTask()"));
        assertTrue("返回键按用户关闭处理",
                near(act, "override fun handleOnBackPressed()", "closeWindow(userDismissed = true)", 160) > 0);
        assertTrue("点窗口外按用户关闭处理",
                near(act, "ACTION_OUTSIDE", "closeWindow(userDismissed = true)", 500) > 0);
        assertTrue("卡片 onDismiss 按用户关闭处理",
                near(act, "onDismiss = { closeWindow(", "userDismissed = true", 100) > 0);
        String tick = act.substring(act.indexOf("private val tick = object"),
                act.indexOf("private fun refreshNow()"));
        assertTrue("传输结束自动收窗不写用户关闭抑制",
                tick.contains("closeWindow()") && !tick.contains("userDismissed = true"));
        assertTrue("重新点通知/再次可见时清除抑制",
                near(act, "override fun onNewIntent", "ProgressWindowPolicy.reopen()", 600) > 0
                        && near(act, "override fun onStart()", "ProgressWindowPolicy.reopen()", 500) > 0
                        && near(act, "override fun onResume()", "ProgressWindowPolicy.reopen()", 700) > 0);
        assertTrue("onStop/onDestroy 仍释放可见标志，让抑制逻辑而不是常亮标记接管",
                act.contains("override fun onStop()") && act.contains("progressWindowVisible = false"));
    }

    @Test
    public void appInternalPanelsAndNewTransfersDriveSamePolicy() throws IOException {
        String app = code("compose/HfxApp.kt");
        int panel = app.indexOf("ReceiveProgressPanel(\n                state,");
        if (panel < 0) {
            panel = app.indexOf("ReceiveProgressPanel(");
        }
        assertTrue("应用内接收浮层存在", panel > 0);
        String panelBlock = app.substring(panel, Math.min(app.length(), panel + 600));
        assertTrue("应用内接收浮层 onDismiss 只关窗并记入统一抑制",
                panelBlock.contains("xferPanelHidden = true")
                        && panelBlock.contains("ProgressWindowPolicy.dismissCurrentTransfer()"));
        assertTrue("应用内浮层真正可见时解除旧抑制（点通知回来/新传输）",
                app.contains("LaunchedEffect(state.xferActive, xferPanelHidden)")
                        && app.contains("ProgressWindowPolicy.reopen()"));

        String screen = code("compose/TransferScreen.kt");
        int run = screen.indexOf("fun runTransfer(job: TransferJob) {");
        assertTrue(run > 0);
        assertTrue("新一批传输清除上一批的关闭抑制",
                screen.substring(run, run + 900).contains("ProgressWindowPolicy.beginNewTransfer()"));
        assertTrue("双窗口弹窗 onDismiss 只关弹窗并记入抑制，传输继续",
                near(screen, "onDismiss = {\n                xferPopup = false", "ProgressWindowPolicy.dismissCurrentTransfer()", 220) > 0);
        assertFalse("双窗口 onDismiss 不取消/中止传输",
                near(screen, "onDismiss = {\n                xferPopup = false",
                        "cancelTransfer", 220) >= 0);
        assertTrue("双窗口用户重新打开队列弹窗时解除抑制",
                near(screen, "xferPopup = true\n            top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.reopen()",
                        "ProgressWindowPolicy.reopen()", 160) > 0);
    }

    @Test
    public void outsideBlankTapClosesCompactWindowBecauseCardWrapsAndWatchesOutsideTouch() throws IOException {
        String act = code("compose/TransferProgressActivity.kt");
        assertFalse("不能再 clear FLAG_NOT_TOUCH_MODAL：WATCH_OUTSIDE_TOUCH 需要它才递 ACTION_OUTSIDE",
                act.contains("clearFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL)"));
        assertTrue("紧凑窗设置 NOT_TOUCH_MODAL",
                act.contains("addFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL)"));
        assertTrue("紧凑窗监听窗外触摸",
                act.contains("addFlags(WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH)"));
        int outside = act.indexOf("ev.actionMasked == MotionEvent.ACTION_OUTSIDE");
        assertTrue("ACTION_OUTSIDE 在宽限期后走用户关闭",
                outside > 0 && near(act, "ev.actionMasked == MotionEvent.ACTION_OUTSIDE", "closeWindow(userDismissed = true)", 400) > 0);
        assertTrue("ComposeView 显式 WRAP_CONTENT，避免 FrameLayout 默认 MATCH_PARENT 撑满窗口",
                act.contains("FrameLayout.LayoutParams(")
                        && act.contains("ViewGroup.LayoutParams.WRAP_CONTENT"));
        assertTrue("窗口内部空白 ACTION_DOWN 兜底仍关闭窗口",
                act.contains("ev.actionMasked == MotionEvent.ACTION_DOWN")
                        && act.contains("host.getLocationOnScreen(loc)")
                        && near(act, "val outside = x < loc[0]", "closeWindow(userDismissed = true)", 350) > 0);

        String share = code("ShareActivity.java");
        assertFalse("分享紧凑窗同样不能 clear NOT_TOUCH_MODAL",
                share.contains("clearFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL)"));
        assertTrue("分享紧凑窗设置 NOT_TOUCH_MODAL + WATCH_OUTSIDE_TOUCH",
                share.contains("addFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL)")
                        && share.contains("addFlags(WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH)"));
        assertTrue("分享面板 ComposeView 显式 WRAP_CONTENT",
                share.contains("panelHost.addView(panel.view(this), new ViewGroup.LayoutParams(")
                        && share.contains("ViewGroup.LayoutParams.WRAP_CONTENT"));
        assertTrue("分享窗空白 ACTION_DOWN 兜底关闭",
                share.contains("ev.getActionMasked() == MotionEvent.ACTION_DOWN")
                        && share.contains("host.getLocationOnScreen(loc)")
                        && share.contains("dismissPanel();"));
    }
}
