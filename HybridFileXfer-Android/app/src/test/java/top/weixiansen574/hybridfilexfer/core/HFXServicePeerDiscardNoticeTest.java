package top.weixiansen574.hybridfilexfer.core;

import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.BitSet;
import java.util.List;
import java.util.Map;
import java.util.concurrent.LinkedBlockingDeque;

import top.weixiansen574.hybridfilexfer.core.bean.Directory;
import top.weixiansen574.hybridfilexfer.core.bean.RemoteFile;

/**
 * r11：电脑端取消接收并选择「不保留」时发 {@code CANCEL_DISCARD}，手机发件端只据此选文案，
 * 绝不删除手机上的原始源文件。这里在纯 JVM 下验证提示来源与接收方删半成品标志彼此独立、
 * 普通 CANCEL 会清掉旧提示、新一轮会重置，并用源码守卫锁住 SendTask/双语文案的接线。
 */
public class HFXServicePeerDiscardNoticeTest {

    /** 只暴露被测的取消/重置状态，不启动任何网络或传输线程。 */
    private static final class ProbeService extends HFXService {
        void ordinaryPeerCancel() {
            cancelByPeer("test ordinary CANCEL");
        }

        void discardPeerCancel() {
            cancelByPeerDiscard("test CANCEL_DISCARD");
        }

        void resetNoticeForNewRound() {
            resetPeerDiscardNoticeForNewRound();
        }

        /** 模拟 HFXServer.beginTransfer 对新轮次的重置。 */
        void beginFreshRoundForTest() {
            transferCancelled = false;
            peerCancelled = false;
            resetPeerDiscardNoticeForNewRound();
        }

        boolean receiveDiscardFlag() {
            return discardOnCancel;
        }

        @Override
        protected WriteFileCall createWriteFileCall(LinkedBlockingDeque<ByteBuffer> buffers,
                                                    int dequeCount,
                                                    Map<String, BitSet> resumeBits) {
            return null;
        }

        @Override
        protected ReadFileCall createReadFileCall(LinkedBlockingDeque<ByteBuffer> buffers,
                                                  List<RemoteFile> files,
                                                  Directory localDir,
                                                  Directory remoteDir,
                                                  int operateThreadCount,
                                                  String[] channelNames,
                                                  Map<String, BitSet> resumeBits) {
            return null;
        }
    }

    @Test
    public void discardNoticeIsReadOnlyAndSeparateFromReceiveCleanupFlag() {
        ProbeService service = new ProbeService();
        assertFalse(service.isPeerCancelled());
        assertFalse(service.isPeerCancelledWithDiscard());

        service.discardPeerCancel();
        assertTrue("CANCEL_DISCARD 仍是对端取消", service.isPeerCancelled());
        assertTrue("发件端必须看到独立的「不保留」通知", service.isPeerCancelledWithDiscard());
        assertTrue("接收方向删本机半成品的旧标志保持原语义", service.receiveDiscardFlag());

        // 普通 CANCEL 进来时必须清掉旧通知，发件端不能用上一次的不保留文案。
        service.ordinaryPeerCancel();
        assertTrue(service.isPeerCancelled());
        assertFalse("普通 CANCEL 不携带不保留通知", service.isPeerCancelledWithDiscard());
        assertTrue("普通 CANCEL 不应改写接收方向的丢弃标志", service.receiveDiscardFlag());
    }

    @Test
    public void newRoundClearsStaleDiscardNoticeAndBothOutcomesStayDistinct() {
        ProbeService service = new ProbeService();
        service.discardPeerCancel();
        assertTrue(service.isPeerCancelledWithDiscard());

        // 新的一轮发送/接收开始：对端取消旗与提示来源都必须清零。
        service.beginFreshRoundForTest();
        assertFalse(service.isPeerCancelled());
        assertFalse("上一轮的 CANCEL_DISCARD 提示不能串到新一轮", service.isPeerCancelledWithDiscard());

        // 新一轮普通取消：仍显示保留/可续传旧文案（false）。
        service.ordinaryPeerCancel();
        assertTrue(service.isPeerCancelled());
        assertFalse(service.isPeerCancelledWithDiscard());

        // 再来一轮真正的「不保留」取消：通知重新为 true。
        service.beginFreshRoundForTest();
        service.discardPeerCancel();
        assertTrue(service.isPeerCancelledWithDiscard());

        // 仅调用通知重置也必须清掉提示，不能留下旧标记。
        service.resetNoticeForNewRound();
        assertFalse(service.isPeerCancelledWithDiscard());
    }

    private static String readSource(String relativeToAppModule) throws IOException {
        File file = new File(relativeToAppModule);
        assertTrue("测试工作目录应为 app 模块，找不到 " + file, file.exists());
        return new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
    }

    @Test
    public void senderSelectsDedicatedDiscardPromptAndBothLocalesProvideAccurateCopy() throws IOException {
        String sendTask = readSource("src/main/java/top/weixiansen574/hybridfilexfer/SendTask.java");
        assertTrue("发件端取消文案必须读取只读不保留通知",
                sendTask.contains("srv.isPeerCancelledWithDiscard()"));
        assertTrue("电脑端不保留时选专门文案",
                sendTask.contains("R.string.share_peer_cancelled_discarded"));
        assertTrue("普通 CANCEL 继续使用原保留/可续传文案",
                sendTask.contains("R.string.share_peer_cancelled"));
        // Compose 应用内传输页的两处收尾提示也必须按只读通知选新/旧文案。
        String transferScreen = readSource("src/main/java/top/weixiansen574/hybridfilexfer/compose/TransferScreen.kt");
        assertTrue("TransferScreen onIncomplete 必须区分不保留通知",
                occurrences(transferScreen, "isPeerCancelledWithDiscard()") >= 2);
        assertTrue("TransferScreen 不保留时使用新文案",
                occurrences(transferScreen, "R.string.share_peer_cancelled_discarded") >= 2);
        assertTrue("TransferScreen 普通取消仍使用旧保留文案",
                transferScreen.contains("R.string.share_peer_cancelled)"));
        // 旧 Activity 界面同样避免把电脑端「不保留」说成已保留。
        String transferActivity = readSource("src/main/java/top/weixiansen574/hybridfilexfer/TransferActivity.java");
        String clientActivity = readSource("src/main/java/top/weixiansen574/hybridfilexfer/ClientActivity.java");
        for (String legacy : new String[]{transferActivity, clientActivity}) {
            assertTrue("旧界面必须读取不保留通知", legacy.contains("isPeerCancelledWithDiscard()"));
            assertTrue("旧界面不保留时使用新文案", legacy.contains("R.string.share_peer_cancelled_discarded"));
            assertTrue("旧界面普通取消保留旧文案", legacy.contains("R.string.chuan_shu_bei_dian_nao_qu_xiao"));
        }

        String zh = readSource("src/main/res/values-zh/strings.xml");
        String en = readSource("src/main/res/values/strings.xml");
        assertTrue("中文新文案应明确电脑未保留、需重新发送、手机原文件不受影响",
                zh.contains("name=\"share_peer_cancelled_discarded\"")
                        && zh.contains("未保留已收到的部分")
                        && zh.contains("手机里的原文件不受影响"));
        assertTrue("英文新文案应明确未保留与手机原文件不受影响",
                en.contains("name=\"share_peer_cancelled_discarded\"")
                        && en.contains("did not keep")
                        && en.contains("original file on the phone is not affected"));
        assertTrue("旧的保留进度文案仍保留给普通 CANCEL",
                zh.contains("name=\"share_peer_cancelled\"")
                        && en.contains("name=\"share_peer_cancelled\""));
    }

    private static int occurrences(String source, String needle) {
        int count = 0;
        int at = 0;
        while ((at = source.indexOf(needle, at)) >= 0) {
            count++;
            at += needle.length();
        }
        return count;
    }

    @Test
    public void sendAndReceiveRoundBoundariesResetTheDiscardNotice() throws IOException {
        String service = readSource("src/main/java/top/weixiansen574/hybridfilexfer/core/HFXService.java");
        String server = readSource("src/main/java/top/weixiansen574/hybridfilexfer/droidcore/HFXServer.java");
        // sendFiles 与 receiveFiles 开头各有一处按轮清理；HFXServer.beginTransfer 也清零。
        assertTrue("发送/接收轮次开头必须重置不保留通知",
                occurrences(service, "resetPeerDiscardNoticeForNewRound();") >= 2);
        assertTrue("HFXServer.beginTransfer 必须重置不保留通知",
                occurrences(server, "resetPeerDiscardNoticeForNewRound();") >= 1);
        // 发送路径只把通知交给 finishPeerCancelled 选文案，不据此操作任何源文件。
        String sendTask = readSource("src/main/java/top/weixiansen574/hybridfilexfer/SendTask.java");
        assertTrue("isPeerCancelledWithDiscard 只用于只读选择文案",
                occurrences(sendTask, "srv.isPeerCancelledWithDiscard()") == 1);
    }
}
