package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;
import java.nio.file.Files;
import java.security.KeyPair;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

import top.weixiansen574.nio.DataByteChannel;

/**
 * B4 的验收用例：交接之后 accept 线程必须**立刻**空出来。
 *
 * <p>真机上还要验 PE_BUSY 和 20s 续期（那两块要两台电脑），但「accept 有没有被占住」
 * 用假通道 + 单线程 executor 就能测出形状 —— 而这正是这个功能唯一可能「偶尔连不上」的地方。
 */
public class PairingManagerTest {

    private static final class End implements ByteChannel {
        private final BlockingQueue<byte[]> inbound = new LinkedBlockingQueue<>();
        private End peer;
        private byte[] current;
        private int pos;
        private boolean closed;

        void connect(End other) {
            this.peer = other;
            other.peer = this;
        }

        @Override
        public int read(ByteBuffer dst) {
            if (current == null || pos >= current.length) {
                try {
                    current = inbound.poll(2, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return -1;
                }
                pos = 0;
                if (current == null) {
                    return -1;
                }
            }
            int n = Math.min(dst.remaining(), current.length - pos);
            dst.put(current, pos, n);
            pos += n;
            return n;
        }

        @Override
        public int write(ByteBuffer src) {
            byte[] chunk = new byte[src.remaining()];
            src.get(chunk);
            peer.inbound.add(chunk);
            return chunk.length;
        }

        @Override
        public boolean isOpen() {
            return !closed;
        }

        @Override
        public void close() {
            closed = true;
        }
    }

    /** 记录续期调用的守卫。 */
    private static final class RecordingGuard implements PairingManager.Guard {
        final List<Integer> holds = new ArrayList<>();
        int releases;

        @Override
        public void holdFor(int ms) {
            holds.add(ms);
        }

        @Override
        public void release() {
            releases++;
        }
    }

    private static File tempDir() throws IOException {
        File dir = Files.createTempDirectory("pair-mgr").toFile();
        dir.deleteOnExit();
        return dir;
    }

    /** 交接的核心断言：begin 返回之后，accept 线程能立刻接着干别的活（哪怕配对还卡在用户确认上）。 */
    @Test
    public void acceptThreadIsFreeWhilePairingWaits() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());

        End phoneEnd = new End();
        End pcEnd = new End();
        phoneEnd.connect(pcEnd);

        ExecutorService accept = Executors.newSingleThreadExecutor();
        ExecutorService workers = Executors.newSingleThreadExecutor();
        try {
            PairingManager manager = new PairingManager(workers);
            RecordingGuard guard = new RecordingGuard();
            CountDownLatch userSaw = new CountDownLatch(1);
            CountDownLatch userDone = new CountDownLatch(1);

            Thread pc = new Thread(() -> {
                try {
                    DataByteChannel io = new DataByteChannel(pcEnd);
                    KeyPair eph = PairCrypto.generateEphemeral();
                    byte[] nonce = new byte[PairWire.NONCE_LEN];
                    byte[] hello = PairWire.encodeHello(PairWire.FLAG_REQUEST_PAIRING,
                            PairCrypto.rawPublic(eph.getPublic()), pcId.publicRaw(), nonce, "PC");
                    io.writeFully(hello);
                    PairWire.Message reply = PairWire.read(io);
                    byte[] z = PairCrypto.agree(eph.getPrivate(), reply.ephPub);
                    byte[] t = PairCrypto.transcript(Arrays.copyOfRange(hello, 1, hello.length), reply.body);
                    PairWire.read(io);
                    io.writeFully(PairWire.encodeConfirm(pcId.sign(t), PairWire.ERR_NONE));
                } catch (Exception ignored) {
                }
            }, "fake-pc");
            pc.setDaemon(true);
            pc.start();

            Future<PairingManager.Pending> handed = accept.submit(() -> manager.begin(
                    new DataByteChannel(phoneEnd), guard, phoneId, trust,
                    (code, name, ms) -> {
                        userSaw.countDown();
                        try {
                            userDone.await(5, TimeUnit.SECONDS);
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                        }
                        return PairWire.ERR_NONE;
                    }, new PairHandshake.Timeouts(), 99L));
            PairingManager.Pending pending = handed.get(2, TimeUnit.SECONDS);
            assertTrue("用户确认界面没有出现", userSaw.await(5, TimeUnit.SECONDS));
            assertTrue(manager.isBusy());

            // ← 全部重点：配对卡在用户确认时，accept 线程必须能立刻接下一个任务
            Future<String> next = accept.submit(() -> "accept-ok");
            assertEquals("accept-ok", next.get(1, TimeUnit.SECONDS));

            userDone.countDown();
            assertTrue(pending.await(5000));
            assertNull(pending.error());
            assertTrue(pending.result().newlyPaired);
            assertFalse(manager.isBusy());
            assertEquals(1, trust.size());
            // 20s 守卫只在这条连接上续期，且幅度够覆盖 180s 的人工确认
            assertEquals(1, guard.holds.size());
            assertTrue(guard.holds.get(0) >= 180_000);
            assertEquals(1, guard.releases);
            // 谁打开谁关闭：manager 不许关这条 socket（B5 的关闭路径负责）
            assertTrue(phoneEnd.isOpen());
        } finally {
            accept.shutdownNow();
            workers.shutdownNow();
        }
    }

    /** 忙线拒绝：第二条配对请求立刻收到 err=PE_BUSY（线上就是 7），且不动守卫。 */
    @Test
    public void busyRequestGetsBusyReplyAndNoGuardRenewal() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());

        End phoneEnd = new End();
        End pcEnd = new End();
        phoneEnd.connect(pcEnd);
        ExecutorService workers = Executors.newSingleThreadExecutor();
        try {
            PairingManager manager = new PairingManager(workers);
            DataByteChannel pcIo = new DataByteChannel(pcEnd);
            KeyPair eph = PairCrypto.generateEphemeral();
            byte[] nonce = new byte[PairWire.NONCE_LEN];
            pcIo.writeFully(PairWire.encodeHello(PairWire.FLAG_REQUEST_PAIRING,
                    PairCrypto.rawPublic(eph.getPublic()), pcId.publicRaw(), nonce, "PC-2"));

            manager.refuse(new DataByteChannel(phoneEnd), phoneId, new PairHandshake.Timeouts());

            PairWire.Message reply = PairWire.read(pcIo);
            assertEquals(PairWire.TAG_REPLY, reply.tag);
            assertEquals("忙线必须回 PE_BUSY", PairWire.PE_BUSY, reply.err);
            // 线上发的是 7：电脑侧现有表里 7 = 「稍后重试」，对用户要做的动作一样
            assertEquals(7, reply.err);
        } finally {
            workers.shutdownNow();
        }
    }
}
