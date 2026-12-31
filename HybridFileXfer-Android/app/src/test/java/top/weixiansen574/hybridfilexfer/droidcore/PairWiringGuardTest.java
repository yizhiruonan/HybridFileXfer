package top.weixiansen574.hybridfilexfer.droidcore;

import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;

/**
 * 接线守卫：{@code HFXServer} / {@code ServerService} 里那几句"把配对接进真实路径"的话还在不在。
 *
 * <p>为什么要有这种不看行为的用例：今天已经被同一个病咬了三次 —— **零件全绿、
 * 就是没接上**（配对库写完了零引用；传输通道取到了没人包装；重建路径忘了改）。
 * 行为测试抓不到"没人调用"这种死代码，只有盯着调用点才行。
 *
 * <p>它不是行为测试的替代品（行为由 {@code PairSecureBindingTest} 走真回环 socket 覆盖），
 * 它的职责只有一个：**谁把这行删了/注释了，立刻红**。
 */
public class PairWiringGuardTest {

    /** 这些片段必须在主源码里同时出现，少一个就说明这条路断了。 */
    private static final String[][] MUST_EXIST = {
            {"droidcore/HFXServer.java", "PairSession pairing"},
            {"droidcore/HFXServer.java", "pairing.handshake(ctChannel)"},
            {"droidcore/HFXServer.java", "recordRegistry.openControl("},
            {"droidcore/HFXServer.java", "ctrlChannel.wrap(control.socket)"},
            {"droidcore/HFXServer.java", "listener.wantBoundTransfers(interfaceList.size())"},
            {"droidcore/HFXServer.java", "listener.takeSecureTransferFor("},
            {"droidcore/HFXServer.java", "acceptTransferChannel(socket, pairHeader, name)"},
            {"droidcore/HFXServer.java", "addRebuiltConnection(String name, SocketChannel socket, byte[] header)"},
            {"droidcore/HFXServer.java", "listener.endWantBoundTransfers()"},
            {"ServerService.java", "PairSession.load(this)"},
            {"ServerService.java", "newSessionCallback(server), pairing"},
            {"ServerService.java", "listener.takeSecureTransfer(REBUILD_TAKE_MS)"},
            {"ServerService.java", "server.addRebuiltConnection(name, socket, pairHeader)"},
            // 两端配对开关不一致时"把 PAIR 当限速读"的保护：只记日志不拒绝等于没保护
            {"droidcore/HFXServer.java", "MAX_PLAUSIBLE_LIMIT_MBPS"},
            {"core/pairing/UiPairingConfirmer.java", "正在等待用户确认配对"},
            {"core/pairing/UiPairingConfirmer.java", "notifier.onPending(request)"},
            {"droidcore/PairSession.java", "new PairingNotifier(context)"},
            {"PairingNotifier.java", "NotificationManager.IMPORTANCE_HIGH"},
            {"PairingNotifier.java", "manager.notify(NOTIFICATION_ID, builder.build())"},
            // 配对成功后要记住开关，否则扫码配对后的下一次自动重连会把 PAIR_HELLO 当限速帧
            {"ServerService.java", "rememberPairingAfterConnect(pairing)"},
            {"ServerService.java", "cfg.setPairingEnabled(true)"},
    };

    @Test
    public void encryptedControlRemainsActiveAfterHandshake() throws IOException {
        File file = new File("src/main/java/top/weixiansen574/hybridfilexfer/droidcore/HFXServer.java");
        String source = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
        int wrap = source.indexOf("ctrlChannel.wrap(control.socket)");
        int publish = source.indexOf("this.ctChannel = ctChannel;", wrap);
        int finish = source.indexOf("Tail tail = finishHandshake", wrap);
        assertTrue("加密包装必须在握手完成前交给后续会话使用",
                wrap >= 0 && publish > wrap && finish > publish);
    }

    /**
     * 单元测试的工作目录是 app 模块目录，主源码在 src/main/java 下。
     * 找不到源码就直接红：这个用例的意义就在于"真的看了那个文件"。
     */
    @Test
    public void pairingIsWiredIntoTheRealFlow() throws IOException {
        List<String> missing = new ArrayList<>();
        for (String[] rule : MUST_EXIST) {
            String path = rule[0];
            String needle = rule[1];
            File file = new File("src/main/java/top/weixiansen574/hybridfilexfer/" + path);
            if (!file.exists()) {
                missing.add(path + "（文件不存在）");
                continue;
            }
            String source = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
            // 只看"没被注释掉"的出现：行首（去空白后）不是 // 或 *
            boolean found = false;
            for (String line : source.split("\n")) {
                String trimmed = line.trim();
                if (trimmed.startsWith("//") || trimmed.startsWith("*")) {
                    continue;
                }
                if (line.contains(needle)) {
                    found = true;
                    break;
                }
            }
            if (!found) {
                missing.add(path + " 里没有 " + needle);
            }
        }
        if (!missing.isEmpty()) {
            fail("配对没有接进真实路径：\n  " + String.join("\n  ", missing));
        }
        assertTrue(true);
    }

    /**
     * 回归：配对握手成功之后必须持久化打开「配对与加密」开关。
     *
     * <p>扫码轮（HFXQ）不看这个开关，成功后信任表已写入；但电脑端之后自动重连走的是
     * 普通 HFXC + PAIR。如果这里不把开关记住，扫码配对能成功一次、重启后手机却把电脑的
     * PAIR_HELLO 当成明文限速帧，自动重连永远失败。
     */
    @Test
    public void successfulPairingIsRememberedForAutomaticReconnect() throws IOException {
        File file = new File("src/main/java/top/weixiansen574/hybridfilexfer/ServerService.java");
        String source = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
        int connected = source.indexOf("if (connected && gen == generation)");
        assertTrue("找不到握手成功分支", connected >= 0);
        int remember = source.indexOf("rememberPairingAfterConnect(pairing);", connected);
        int nextBranch = source.indexOf("} else {", connected);
        assertTrue("配对成功后必须在成功分支里持久化开关，且不能放在失败分支",
                remember > connected && (nextBranch < 0 || remember < nextBranch));
        int method = source.indexOf("private void rememberPairingAfterConnect(PairSession pairing)");
        assertTrue("缺少 rememberPairingAfterConnect 实现", method >= 0);
        int set = source.indexOf("cfg.setPairingEnabled(true)", method);
        assertTrue("rememberPairingAfterConnect 必须真正把 pairing_enabled 落盘", set > method);
    }
}
