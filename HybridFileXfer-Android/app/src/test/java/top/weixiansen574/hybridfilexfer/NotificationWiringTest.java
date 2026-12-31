package top.weixiansen574.hybridfilexfer;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * 传输通知接线的源码守卫（纯 JVM，不访问设备/真实数据）。
 *
 * <p>锁住本次修复的结构性约束：通知由 ServerService 自有心跳驱动、GlobalProgress 只画浮窗、
 * 连接级按钮走真实 pause/resume/cancel 控制路径、取消删除用权威未完成清单、子通知去重。
 * 运行时行为另见 {@link TransferNotificationTest} 与 core.WriteFileCallUnfinishedTest。
 */
public class NotificationWiringTest {
    private static final Path MAIN = Path.of("src/main/java/top/weixiansen574/hybridfilexfer");
    private static final Path APP_MAIN = Path.of("src/main");

    private static String raw(String relative) throws IOException {
        return Files.readString(APP_MAIN.resolve(relative), StandardCharsets.UTF_8);
    }

    private static String extract(String text, String regex) {
        Matcher m = Pattern.compile(regex).matcher(text);
        assertTrue("找不到匹配: " + regex, m.find());
        return m.group();
    }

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

    private static String method(String source, String signature, String nextSignature) {
        int start = source.indexOf(signature);
        assertTrue("找不到方法: " + signature, start >= 0);
        int end = source.indexOf(nextSignature, start + signature.length());
        assertTrue("找不到方法结尾: " + nextSignature, end > start);
        return source.substring(start, end);
    }

    @Test
    public void globalProgressOnlyDrawsOverlayAndNoLongerDrivesNotifications() throws IOException {
        String gp = code("GlobalProgress.java");
        assertFalse("GlobalProgress.tick 不得再调通知刷新（通知由 ServerService 自有心跳驱动）",
                gp.contains("refreshProgressNotification"));
        String tick = method(gp, "private void tick() {", "private boolean ensureView()");
        assertTrue("悬浮窗刷新保留", tick.contains("GlobalTransferOverlay.INSTANCE.refresh(service);"));
        assertFalse(tick.contains("notification"));
    }

    @Test
    public void serviceOwnsNotificationTickerFromCreateToDestroyAndStop() throws IOException {
        String s = code("ServerService.java");
        String onCreate = method(s, "public void onCreate() {", "public int onStartCommand(");
        assertTrue("服务一建好就起通知心跳，不等 begin()/GlobalProgress",
                onCreate.contains("ensureNotificationTicker();"));
        String onStart = method(s, "public int onStartCommand(Intent intent, int flags, int startId) {",
                "private boolean isSameConfiguration(");
        assertTrue("再次拉起时幂等补排心跳", onStart.contains("ensureNotificationTicker();"));
        String onDestroy = method(s, "public void onDestroy() {", "private void registerNetworkWatcher() {");
        assertTrue("销毁时先停止心跳", onDestroy.contains("stopNotificationTicker();"));
        String stop = method(s, "private void stopEverything() {", "@Override\n    public void onDestroy()");
        assertTrue("停止时先封停心跳", stop.contains("stopNotificationTicker();"));
        String ticker = method(s, "private final Runnable notificationTicker = new Runnable() {",
                "private void scheduleNotificationTicker() {");
        assertTrue("单拍异常不得杀死心跳：catch Throwable 后仍续排", ticker.contains("catch (Throwable e)"));
        assertTrue("续排不依赖刷新结果", ticker.contains("scheduleNotificationTicker();"));
        assertFalse("通知心跳里不得依赖悬浮窗/前台界面", ticker.contains("GlobalTransferOverlay"));
        assertTrue("停止/重建用代次防止旧拍续命", ticker.contains("notifyTicker.generation() == gen"));
    }

    @Test
    public void refreshNotificationUsesGateRecordAndTaskSync() throws IOException {
        String s = code("ServerService.java");
        String refresh = method(s, "private void refreshNotification(boolean force) {",
                "void refreshProgressNotification() {");
        int gate = refresh.indexOf("notifyGate.shouldPost(signature, hasProgress, now, force)");
        int notify = refresh.indexOf("manager.notify(NOTIFICATION_ID, buildNotification(frame));");
        int record = refresh.indexOf("notifyGate.record(signature, hasProgress, now);");
        int sync = refresh.indexOf("syncTaskNotifications();");
        assertTrue("先过闸门", gate > 0);
        assertTrue("闸门放行后才 notify", notify > gate);
        assertTrue("notify 成功后才记账", record > notify);
        assertTrue("同一帧对齐子通知", sync > record);
        assertTrue("刷新入口认 stopping 旗", refresh.contains("if (stopping) {"));
        assertTrue("连接级视图也采样（非任务路径）", refresh.contains("view.taskId <= 0"));
        String update = method(s, "private void updateNotification() {", "private void cancelNotification() {");
        assertTrue("后台线程调用状态刷新必须投递主线程，不能与心跳并发改闸门",
                update.contains("Looper.myLooper() == Looper.getMainLooper()")
                        && update.contains("mainHandler.post(() -> refreshNotification(false));"));
    }

    @Test
    public void connectionButtonsRouteToRealPauseResumeCancelApis() throws IOException {
        String s = code("ServerService.java");
        assertTrue(s.contains("ACTION_CONNECTION_PAUSE"));
        assertTrue(s.contains("ACTION_CONNECTION_RESUME"));
        assertTrue(s.contains("ACTION_CONNECTION_CANCEL_KEEP"));
        assertTrue(s.contains("ACTION_CONNECTION_CANCEL_DELETE"));
        assertTrue(s.contains("EXTRA_CONNECTION_ID"));
        String onStart = method(s, "public int onStartCommand(Intent intent, int flags, int startId) {",
                "private boolean isSameConfiguration(");
        assertTrue("暂停按钮调真实 pauseTransfer()", onStart.contains("target.pauseTransfer();"));
        assertTrue("继续按钮调真实 resumeTransfer()", onStart.contains("target.resumeTransfer();"));
        assertTrue("取消按钮取消即保留/删除", onStart.contains("cancelTransferFromNotification(connectionId,"));
        assertTrue("按钮处理后强制刷新一帧", onStart.contains("refreshNotification(true);"));
    }

    @Test
    public void notificationCancelDeleteUsesAuthoritativeUnfinishedList() throws IOException {
        String s = code("ServerService.java");
        String internal = method(s, "private static void cancelTransferInternal(int connectionId, boolean discardPartial,",
                "public static void pauseTransfer(int connectionId) {");
        assertTrue("先把暂停线程叫醒", internal.contains("target.resumeTransfer();"));
        assertTrue("通知删除请求核心只清理未完成文件", internal.contains("target.requestDiscardUnfinishedOnCancel();"));
        assertTrue("真实走 CANCEL / CANCEL_DISCARD 协议帧", internal.contains("target.abortTransfer(discardPartial);"));
        assertFalse("不再用滞后的 live.name 猜删文件", internal.contains("live.name") || internal.contains("deleteUnfinishedLivePartials"));
        String settle = method(s, "private static void settleLiveUserCancel(Live live, java.io.File dir,",
                "private java.io.File ensurePushDir() {");
        assertFalse("Live 收尾不再自行删文件", settle.contains("deleteUnfinishedLivePartials"));
        assertTrue("界面取消仍走原有保留/删除确认收集", settle.contains("collectPartials(dir, files);"));
        assertTrue("通知取消不再弹确认框", settle.contains("!live.cancelFromNotification"));

        String core = code("core/HFXService.java");
        assertTrue("核心接收轮次开头清零通知删除标志", core.contains("discardUnfinishedOnCancel = false;"));
        assertTrue("提供通知删除入口", core.contains("public void requestDiscardUnfinishedOnCancel()"));
        String settleCore = method(core, "private void settleCancelledReceive(WriteFileCall writeFileCall, FutureTask<Void> writeFileTask) {",
                "protected void pollPeerControlWhileReceiving() {");
        assertTrue("只取写盘侧权威未完成清单", settleCore.contains("writeFileCall.unfinishedPaths()"));
        assertTrue("先摘日志", settleCore.contains("ResumeJournal.remove(path);"));
        assertTrue("只删清单内文件", settleCore.contains("removeIncompleteFiles(unfinished);"));
        int unfinishedBranch = settleCore.indexOf("writeFileCall.unfinishedPaths()");
        int peerDiscardBranch = settleCore.indexOf("discardJournalsAndListWritten");
        assertTrue("通知的未完成清理与对端 CANCEL_DISCARD 的整批语义分开：前者先出现且不用整批 written 列表",
                unfinishedBranch > 0 && peerDiscardBranch > unfinishedBranch);
        String notifyBranch = settleCore.substring(0, peerDiscardBranch);
        assertFalse("通知取消删除分支不得调用整批 written 列表", notifyBranch.contains("discardJournalsAndListWritten"));

        String wfc = code("core/WriteFileCall.java");
        assertTrue(wfc.contains("public synchronized List<String> unfinishedPaths()"));
        assertTrue(wfc.contains("!journal.allDone()"));
        assertTrue("只从内存 journals 选，不看 live.name/.hfxpart", wfc.contains("static List<String> selectUnfinished(java.util.Map<String, ResumeJournal> journals)"));
    }

    @Test
    public void mainNotificationIsGroupSummaryOnlyWhenTaskChildrenExist() throws IOException {
        String s = code("ServerService.java");
        String build = method(s, "private Notification buildNotification(TransferNotification.Frame frame) {",
                "private PendingIntent stopServicePendingIntent() {");
        int conditional = build.indexOf("if (frame.groupSummary) {");
        int setGroup = build.indexOf("builder.setGroup(GROUP_TASKS).setGroupSummary(true);");
        assertTrue("只有有子通知时才标 group summary", conditional > 0 && setGroup > conditional);
        assertEquals("主通知只有条件分支里这一处 setGroup", 1, countOf(build, ".setGroup(GROUP_TASKS)"));
        String frame = method(s, "private TransferNotification.Frame frameFor(TransferNotification.View view) {",
                "private boolean hasUnfinishedSendTasks() {");
        assertTrue("groupSummary 依据未收尾的分享任务", frame.contains("boolean groupSummary = hasUnfinishedSendTasks();"));
        assertTrue("进度与常驻文案都经过同一帧", frame.contains("TransferNotification.Frame.progress(")
                && frame.contains("TransferNotification.Frame.idle("));
        String go = method(s, "private void goForeground() {", "private void stopForegroundCompat() {");
        assertTrue("goForeground 用同一套帧", go.contains("TransferNotification.Frame frame = currentFrame();"));
        assertTrue("startForeground 后记入闸门", go.contains("notifyGate.record(frame.signature(), frame.hasProgress, now);"));
    }

    @Test
    public void taskChildNotificationsAreOnlyPostedWhenTheirSignatureChanges() throws IOException {
        String s = code("ServerService.java");
        String sync = method(s, "private void syncTaskNotifications() {", "private void cancelTaskNotifications() {");
        int sig = sync.indexOf("String signature = TransferNotification.taskChildSignature(");
        int compare = sync.indexOf("if (!signature.equals(taskNotifySignatures.get(id)))");
        int notify = sync.indexOf("manager.notify(id, buildTaskNotification(info, order));");
        int put = sync.indexOf("taskNotifySignatures.put(id, signature);");
        assertTrue("先算签名", sig > 0);
        assertTrue("同签名跳过", compare > sig);
        assertTrue("只有变化才 notify", notify > compare);
        assertTrue("成功后记签名", put > notify);
        assertTrue("撤任务时清签名", sync.contains("taskNotifySignatures.remove(id);"));
        String child = method(s, "private Notification buildTaskNotification(SendTasks.TaskInfo info, int order) {",
                "private void updateNotification() {");
        assertTrue("子通知体现电脑端暂停", child.contains("boolean pausedByConnection = sending && taskPaused(info);"));
        assertTrue("电脑端暂停时按钮为继续", child.contains("boolean showResume = paused || suspended || pausedByConnection;"));
        String sendView = method(s, "private TransferNotification.View sendTaskView(", "private boolean taskPaused(");
        assertTrue("任务视图的有效暂停看 isPausedByConnection", s.contains("task.isPausedByConnection()"));
        assertTrue("暂停任务速率为 0", sendView.contains("boolean taskPaused = taskPaused(info);"));
    }

    @Test
    public void pauseSyncFixesForAndroidR22R23AreStillWired() throws IOException {
        String core = code("core/HFXService.java");
        assertTrue("接收线程仍每 20ms 等写盘并轮询控制帧",
                core.contains("writeFileTask.get(20, TimeUnit.MILLISECONDS);"));
        assertTrue(core.contains("pollPeerControlWhileReceiving();"));
        String session = code("ServerService.java");
        assertTrue(session.contains("server.setReceivePumpDrivesPauseSync(true);"));
        assertTrue(session.contains("server.setReceivePumpDrivesPauseSync(false);"));
        String task = code("SendTask.java");
        assertTrue(task.contains("public boolean isPausedByConnection()"));
        assertTrue(task.contains("public boolean isEffectivelyPaused()"));
    }

    @Test
    public void activeTransfersNeverTargetMainActivityFromNotificationClick() throws IOException {
        String s = code("ServerService.java");
        String build = method(s, "private Notification buildNotification(TransferNotification.Frame frame) {",
                "private PendingIntent stopServicePendingIntent() {");
        assertTrue("点击落点必须由纯策略裁决",
                build.contains("TransferNotification.ClickTarget click = TransferNotification.clickTargetFor(frame);"));
        assertTrue("requestCode 用策略给出的值", build.contains("int requestCode = click.requestCode;"));
        assertTrue(build.contains("switch (click.kind) {"));
        int share = build.indexOf("case SHARE_TASK_PANEL:");
        int compact = build.indexOf("case COMPACT_PROGRESS:");
        int main = build.indexOf("case MAIN_APP:");
        int pi = build.indexOf("PendingIntent contentIntent = PendingIntent.getActivity(this, requestCode, openIntent,");
        assertTrue("三种落点分支必须齐全且顺序固定", share > 0 && compact > share && main > compact && pi > main);
        String shareBranch = build.substring(share, compact);
        assertTrue("分享任务继续落 ShareActivity 紧凑面板",
                shareBranch.contains("openIntent = SendTasks.panelIntent(this, click.taskId);"));
        assertFalse("分享任务分支不得指向主界面", shareBranch.contains("MiuixMainActivity"));
        String compactBranch = build.substring(compact, main);
        assertTrue("连接级传输必须指向紧凑进度窗 Activity",
                compactBranch.contains("top.weixiansen574.hybridfilexfer.compose.TransferProgressActivity.class"));
        assertTrue("连接号随 Intent 传入", compactBranch.contains(".EXTRA_CONNECTION_ID"));
        assertTrue(compactBranch.contains("click.connectionId"));
        assertTrue("新任务 + 重复点复用同窗", compactBranch.contains("Intent.FLAG_ACTIVITY_NEW_TASK")
                && compactBranch.contains("Intent.FLAG_ACTIVITY_SINGLE_TOP")
                && compactBranch.contains("Intent.FLAG_ACTIVITY_CLEAR_TOP"));
        assertFalse("连接级传输点击分支绝不能指向主界面", compactBranch.contains("MiuixMainActivity"));
        assertFalse("紧凑进度窗不靠主界面的 hfx_show_transfer 弹层", compactBranch.contains("hfx_show_transfer"));
        String mainBranch = build.substring(main, pi);
        assertTrue("只有 MainApp 分支才构造主界面 Intent",
                mainBranch.contains("new Intent(this, top.weixiansen574.hybridfilexfer.compose.MiuixMainActivity.class)"));
        assertTrue(mainBranch.contains("hfx_show_transfer"));
        assertEquals("整个 buildNotification 里主界面构造只能有这一处（空闲分支）",
                1, countOf(build, "MiuixMainActivity.class"));
        String child = method(s, "private Notification buildTaskNotification(SendTasks.TaskInfo info, int order) {",
                "private void updateNotification() {");
        assertTrue("任务子通知仍落该任务自己的紧凑面板",
                child.contains("Intent openIntent = SendTasks.panelIntent(this, info.taskId);"));
        assertFalse(child.contains("MiuixMainActivity"));
    }

    @Test
    public void compactProgressWindowIsIsolatedFloatingCardNotMainUi() throws IOException {
        String manifest = raw("AndroidManifest.xml");
        String decl = extract(manifest, "<activity\\s+android:name=\\\"\\.compose\\.TransferProgressActivity\\\"[\\s\\S]*?/>");
        assertTrue("只允许本应用通知拉起", decl.contains("android:exported=\"false\""));
        assertTrue("singleTask：重复点通知复用同窗", decl.contains("android:launchMode=\"singleTask\""));
        assertTrue("独立 taskAffinity：不把主界面任务带到前台",
                decl.contains("android:taskAffinity=\"${applicationId}.progress\""));
        assertTrue("不进最近任务", decl.contains("android:excludeFromRecents=\"true\""));
        assertTrue("Dialog 浮动主题", decl.contains("android:theme=\"@style/Theme.HybridFileXfer2.ProgressWindow\""));
        String mainDecl = extract(manifest, "<activity\\s+android:name=\\\"\\.compose\\.MiuixMainActivity\\\"[\\s\\S]*?</activity>");
        assertFalse("不靠给主界面加 singleTop 冒充进度窗", mainDecl.contains("singleTop"));

        String themes = raw("res/values/themes.xml");
        String style = extract(themes, "<style name=\\\"Theme\\.HybridFileXfer2\\.ProgressWindow\\\"[\\s\\S]*?</style>");
        assertTrue(style.contains("parent=\"Theme.HybridFileXfer2.Dialog\""));
        assertTrue(style.contains("<item name=\"android:windowIsFloating\">true</item>"));
        assertTrue(style.contains("<item name=\"android:backgroundDimEnabled\">true</item>"));
        assertTrue(style.contains("<item name=\"android:windowBackground\">@android:color/transparent</item>"));
        assertTrue(style.contains("<item name=\"android:windowNoTitle\">true</item>"));
        assertTrue(style.contains("<item name=\"windowNoTitle\">true</item>"));

        String layout = raw("res/layout/activity_transfer_progress.xml");
        assertTrue(layout.contains("<FrameLayout"));
        assertTrue(layout.contains("android:id=\"@+id/progress_panel_host\""));
        assertEquals("窗口占位容器宽必须 wrap_content", 1, countOf(layout, "android:layout_width=\"wrap_content\""));
        assertEquals("窗口占位容器高必须 wrap_content", 1, countOf(layout, "android:layout_height=\"wrap_content\""));

        String act = code("compose/TransferProgressActivity.kt");
        assertTrue(act.contains("class TransferProgressActivity : AppCompatActivity()"));
        assertTrue("窗口透明 + dim + 只看卡片", act.contains("window.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))"));
        assertTrue(act.contains("window.setDimAmount(0.35f)"));
        assertTrue(act.contains("window.addFlags(WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH)"));
        assertTrue(act.contains("window.setLayout(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)"));
        assertFalse("窗口不搭载主界面 Compose", act.contains("MiuixMainActivity") || act.contains("HfxApp("));
        assertFalse("窗口不直接画悬浮窗实现", act.contains("GlobalProgress"));
        assertFalse("紧凑窗不依赖悬浮窗权限（无权限也能从通知点开）",
                act.contains("canDrawOverlays") || act.contains("SYSTEM_ALERT_WINDOW"));
        assertTrue("叠窗来自真实服务进度读取器", act.contains("reader = ConnectionProgressReader(requested)"));
        assertTrue("复用的卡片带真实状态/方向", act.contains("ReceiveProgressPanel(")
                && act.contains("state = current.state") && act.contains("sending = current.sending"));
        assertTrue("卡片只画自身（窗口负责 dim/wrap）", act.contains("bare = true"));
        assertTrue("暂停接真实连接级控制", act.contains("onPause = { ServerService.pauseTransfer(current.connectionId) }"));
        assertTrue("继续接真实连接级控制", act.contains("onResume = { ServerService.resumeTransfer(current.connectionId) }"));
        assertTrue("取消走保留/不保留确认框", act.contains("CancelTransferDialog(") && act.contains("onCancel = { cancelConfirm.value = true }"));
        assertTrue("保留/删除与通知按钮 r25 同一套真实控制路径",
                act.contains("ServerService.cancelTransferFromNotification(current.connectionId, false)")
                        && act.contains("ServerService.cancelTransferFromNotification(current.connectionId, true)"));
        int initialRead = act.indexOf("val initial = try {");
        int setContent = act.indexOf("setContentView(R.layout.activity_transfer_progress)");
        int nullFinish = act.indexOf("if (initial == null) {");
        assertTrue("首次读取先于建界面", initialRead > 0 && setContent > initialRead);
        assertTrue("进度已结束时 onCreate 直接收尾，不显示空窗",
                nullFinish > initialRead && nullFinish < setContent
                        && act.contains("if (initial == null) {\n            finish()\n            return\n        }"));
        assertTrue("显示期间传输结束：下一拍关窗", act.contains("if (fresh == null) {") && act.contains("closeWindow()"));
        assertTrue("关窗用 finishAndRemoveTask 摘掉独立任务", act.contains("finishAndRemoveTask()"));
        assertTrue("重复点通知复用同窗并由 onNewIntent 刷新", act.contains("override fun onNewIntent(intent: Intent)"));
        assertTrue("退到后台/关闭后释放悬浮窗抑制标志",
                countOf(act, "ServerService.progressWindowVisible = false") >= 2);
        assertFalse("进度窗不读双窗口最近 2.5s 的上报缓存", act.contains("reportSend") || act.contains("sendSnapshot"));

        String reader = code("compose/TransferProgressReader.kt");
        assertTrue(reader.contains("class ConnectionProgressReader"));
        assertTrue("只在服务侧真的在传时才返回进度", reader.contains("it.isTransferring"));
        assertTrue("发送方向读按块发送账本", reader.contains("server.sendProgress.snapshot()"));
        assertTrue("接收/←复制/推送读按块接收账本", reader.contains("server.blockProgress.snapshot()"));
        assertTrue("各通道真实累计字节", reader.contains("server.trafficSnapshot()"));
        assertTrue("暂停状态读真实连接闸门", reader.contains("server.isTransferPaused"));
        assertTrue("校验阶段读真实校验进度", reader.contains("HFXService.verifyTotalBytes()") && reader.contains("HFXService.verifyDoneBytes()"));
        assertTrue("没有任何活动连接时返回 null（不造进度）", reader.contains("resetAll()") && reader.contains("return null"));
        assertFalse("不读界面上报缓存", reader.contains("sendSnapshot") || reader.contains("reportSend") || reader.contains("GlobalTransferOverlay"));
    }

    @Test
    public void compactProgressWindowSuppressesDuplicateGlobalOverlayWhileVisible() throws IOException {
        String overlay = code("compose/GlobalTransferOverlay.kt");
        int observe = overlay.indexOf("ProgressWindowPolicy.observeTransfer(recvActive || send != null)");
        int guard = overlay.indexOf("if (ServerService.appVisible || ServerService.progressWindowVisible");
        int dismissed = overlay.indexOf("ProgressWindowPolicy.isDismissed()", guard);
        int hide = overlay.indexOf("hide()", guard);
        assertTrue("前台/紧凑窗可见/用户关闭时全局悬浮窗必须让位", guard > 0 && hide > guard && dismissed > guard);
        assertTrue("先观测当前是否活动传输，再决定去留", observe > 0 && observe < guard);
        String s = code("ServerService.java");
        assertTrue(s.contains("public static volatile boolean progressWindowVisible = false;"));
        String act = code("compose/TransferProgressActivity.kt");
        assertTrue(act.contains("override fun onStart()"));
        assertTrue("显示时立刻隐藏已存在的全局悬浮窗", countOf(act, "GlobalTransferOverlay.hide()") >= 2);
        assertTrue("onStart/onResume 都置位可见标志", countOf(act, "ServerService.progressWindowVisible = true") >= 2);
    }

    private static int countOf(String text, String needle) {
        int count = 0;
        int from = 0;
        while (true) {
            int at = text.indexOf(needle, from);
            if (at < 0) {
                return count;
            }
            count++;
            from = at + needle.length();
        }
    }
}
