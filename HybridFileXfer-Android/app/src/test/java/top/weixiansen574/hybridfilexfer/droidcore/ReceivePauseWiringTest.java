package top.weixiansen574.hybridfilexfer.droidcore;

import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * 防「零件写了却没人接」的源码接线守卫（纯 JVM，不访问网络/设备/真实数据）。
 *
 * <p>r11 的电脑推送接收由 ServerService.sessionLoop 同步调用 pullPendingFiles：
 * 下载期间会话线程不再发 PAUSE_STATE，receiveFiles 也只等写盘从不读 PC 的
 * PAUSE_REPLY / SPEED_LIMIT / CANCEL。于是 PC 暂停传不到手机、手机的暂停也
 * 传不到 PC。这里锁住真实调用点；协议/回执行为仍需真机复验。
 */
public class ReceivePauseWiringTest {
    private static final Path MAIN = Path.of("src/main/java/top/weixiansen574/hybridfilexfer");

    private static String code(String relative) throws IOException {
        StringBuilder kept = new StringBuilder();
        for (String line : Files.readAllLines(MAIN.resolve(relative), StandardCharsets.UTF_8)) {
            String trimmed = line.trim();
            // 只保留非注释行；块注释内的说明不当作接线证据。
            if (trimmed.startsWith("//") || trimmed.startsWith("*") || trimmed.startsWith("/*")) {
                continue;
            }
            kept.append(line).append('\n');
        }
        return kept.toString();
    }

    @Test
    public void receiveWaitsInShortSlicesAndInvokesControlPump() throws IOException {
        String service = code("core/HFXService.java");
        int receive = service.indexOf("protected boolean receiveFiles(TransferFileCallback callback,");
        assertTrue("找不到 receiveFiles", receive >= 0);
        int wait = service.indexOf("writeFileTask.get(20, TimeUnit.MILLISECONDS)", receive);
        int poll = service.indexOf("pollPeerControlWhileReceiving();", wait);
        assertTrue("等待写盘期间必须周期调用控制帧轮询钩子", wait > receive && poll > wait);
        assertTrue("钩子必须是子类可覆写的 protected 方法",
                service.contains("protected void pollPeerControlWhileReceiving()"));
    }

    @Test
    public void serverPumpReadsFramesAndHandlesStopAndPause() throws IOException {
        String server = code("droidcore/HFXServer.java");
        int hook = server.indexOf("protected void pollPeerControlWhileReceiving()");
        assertTrue("HFXServer 必须真正实现接收轮询钩子", hook >= 0);
        int end = server.indexOf("public String readRebuildName()", hook);
        assertTrue(end > hook);
        String pump = server.substring(hook, end);
        // readControlOpcode 在 controlLock 内整帧读取并就地 applyPcPause/onPeerSpeedLimit。
        assertTrue("只在控制锁内整帧读取", pump.contains("readControlOpcode(drained == 0 ? 20 : 1)"));
        assertTrue("PAUSE_REPLY 由已应用的帧继续排空", pump.contains("case ControllerIdentifiers.PAUSE_REPLY:"));
        assertTrue("SPEED_LIMIT 不得被当成带未知载荷的帧留下", pump.contains("case ControllerIdentifiers.SPEED_LIMIT:"));
        assertTrue("取消经既有错误分类收尾", pump.contains("cancelByPeer(\"receive control pump: peer CANCEL\")"));
        assertTrue("不保留取消保留独立标志", pump.contains("cancelByPeerDiscard(\"receive control pump: peer CANCEL_DISCARD\")"));
        assertFalse(pump.contains("applyPcPause(ctChannel.readBoolean())"));
    }

    @Test
    public void synchronousAutomaticPullDelegatesPauseHeartbeatToReceivePump() throws IOException {
        String session = code("ServerService.java");
        int start = session.indexOf("private void sessionLoop(HFXServer server, int gen)");
        int end = session.indexOf("private static final long REBUILD_WINDOW_MS", start);
        assertTrue("找不到 sessionLoop", start >= 0 && end > start);
        String loop = session.substring(start, end);
        int enable = loop.indexOf("server.setReceivePumpDrivesPauseSync(true);");
        int pull = loop.indexOf("pullPendingFiles(server, pending);", enable);
        int disable = loop.indexOf("server.setReceivePumpDrivesPauseSync(false);", pull);
        assertTrue("自动拉取必须仍由会话线程同步执行（不能在断连时并发释放缓冲）",
                enable > 0 && pull > enable && disable > pull);
        assertFalse("不得后台另起拉取线程绕过会话生命周期",
                loop.contains("HFX-Pull-") || loop.contains("pullInFlight"));
        assertTrue("try/finally 保证退出时归还暂停同步权",
                loop.substring(pull, disable).contains("finally"));

        String server = code("droidcore/HFXServer.java");
        int hook = server.indexOf("protected void pollPeerControlWhileReceiving()");
        assertTrue(hook >= 0);
        String pump = server.substring(hook, server.indexOf("public String readRebuildName()", hook));
        assertTrue("只有会话自动拉取期间由 pump 代写心跳",
                pump.contains("if (receivePumpDrivesPauseSync)"));
        assertTrue("pump 必须在写 PAUSE_STATE 前经同一 controlLock",
                pump.indexOf("synchronized (controlLock)") < pump.indexOf("writePauseStateLocked(isTransferPaused());"));
        assertTrue("心跳按250ms节流，不能每次20ms轮询都发",
                server.contains("RECEIVE_PUMP_PAUSE_INTERVAL_NS = 250_000_000L")
                        && pump.contains("now - lastReceivePumpPauseNs >= RECEIVE_PUMP_PAUSE_INTERVAL_NS"));
        assertTrue("控制通道已断时不再写心跳", pump.contains("if (ctChannel == null)"));
    }

    @Test
    public void shareSendShowsAndReleasesPcGatePauseAndPullAlwaysCleansProgress() throws IOException {
        String task = code("SendTask.java");
        int gate = task.indexOf("public boolean isPausedByConnection()");
        assertTrue("分享任务必须能识别PC仅关连接闸门的暂停", gate >= 0);
        assertTrue("有效暂停必须包含连接闸门",
                task.contains("srv != null && state == STATE_SENDING && srv.isTransferPaused()"));
        int sendingResume = task.indexOf("if (state == STATE_SENDING && srv != null && srv.isTransferPaused())");
        assertTrue("PC暂停后手机继续必须在SENDING状态也释放闸门", sendingResume > 0);
        int gateResume = task.indexOf("srv.resumeTransfer();", sendingResume);
        int gateNotify = task.indexOf("SendTasks.notifyQueueGate(srv.getId());", sendingResume);
        assertTrue("释放闸门后必须叫醒同连接排队者", gateResume > sendingResume && gateNotify > gateResume);

        String share = code("ShareActivity.java");
        assertTrue("面板必须显示有效暂停", share.contains("boolean paused = current.isEffectivelyPaused();"));
        assertTrue("当前队列行也要显示PC触发的暂停", share.contains("current.isPausedByConnection();"));

        String session = code("ServerService.java");
        int pull = session.indexOf("private void pullPendingFiles(HFXServer server,");
        // 正常回调和成功路径早就有清理；守卫要看 pullPendingFiles 末尾 finally 里的最后一份。
        int cleanup = session.lastIndexOf("live.finishAllChannels();");
        int done = session.indexOf("live.active = false;", cleanup);
        int finallyIndex = session.lastIndexOf("} finally {", cleanup);
        assertTrue("自动拉取任何退出路径都必须清通道速率和活动标记",
                pull >= 0 && finallyIndex > pull && cleanup > finallyIndex && done > cleanup);
        int afterCleanup = session.indexOf("private static final java.util.List", done);
        assertTrue("finally 兜底必须在 pullPendingFiles 内部收尾", afterCleanup > done);
        assertTrue("不能只靠正常回调清理", session.substring(finallyIndex, done).contains("live.finishAllChannels();"));
    }
}
