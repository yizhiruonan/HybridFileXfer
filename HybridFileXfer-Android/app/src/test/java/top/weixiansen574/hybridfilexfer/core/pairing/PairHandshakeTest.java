package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;
import java.nio.file.Files;
import java.security.KeyPair;
import java.util.Arrays;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

import top.weixiansen574.nio.DataByteChannel;

/**
 * B3 的验收用例：手机侧握手状态机。用一个「假电脑」在线程里跑对面，
 * 断言四件事：认证通过、首次配对、用户拒绝、签名不对。
 *
 * <p>为什么不用真的 socket：单元测试要的是**确定性**（不占端口、不受网络影响），
 * 这里用一对内存通道就够，真 socket 留给 B4 的真机联调。
 */
public class PairHandshakeTest {

    /** 内存双向通道：一端 write 就是另一端 read 的输入。 */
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

    /** 假电脑（发起方）跑完整个握手，结果都记在这里。 */
    private static final class PcReport {
        byte[] keysC2s;
        byte[] keysS2c;
        byte[] prk;
        String sasCode;
        byte[] replyBody;
        int abortCode = -1;
        boolean phoneSigOk;
        Throwable error;
    }

    private static PcReport runFakePc(DataByteChannel io, PairIdentity pcId, boolean requestPairing,
                                      boolean signGarbage) {
        PcReport report = new PcReport();
        try {
            KeyPair eph = PairCrypto.generateEphemeral();
            byte[] nonce = new byte[PairWire.NONCE_LEN];
            for (int i = 0; i < nonce.length; i++) {
                nonce[i] = (byte) i;
            }
            byte[] hello = PairWire.encodeHello(requestPairing ? PairWire.FLAG_REQUEST_PAIRING : 0,
                    PairCrypto.rawPublic(eph.getPublic()), pcId.publicRaw(), nonce, "PC-TEST");
            io.writeFully(hello);

            PairWire.Message reply = PairWire.read(io);
            if (reply.tag == PairWire.TAG_ABORT) {
                report.abortCode = reply.err;
                return report;
            }
            report.replyBody = reply.body;
            byte[] z = PairCrypto.agree(eph.getPrivate(), reply.ephPub);
            byte[] t = PairCrypto.transcript(Arrays.copyOfRange(hello, 1, hello.length), reply.body);
            PairCrypto.Keys keys = PairCrypto.derive(z, t);
            report.prk = keys.prk;
            report.keysC2s = keys.c2s;
            report.keysS2c = keys.s2c;
            report.sasCode = keys.sasCode;

            // 故意签错的用例：签一个随机 32 字节，手机必须验不过并拒绝。
            byte[] toSign = signGarbage ? new byte[32] : t;
            io.writeFully(PairWire.encodeConfirm(pcId.sign(toSign), PairWire.ERR_NONE));

            PairWire.Message confirm = PairWire.read(io);
            if (confirm.tag == PairWire.TAG_ABORT) {
                report.abortCode = confirm.err;
                return report;
            }
            report.phoneSigOk = PairIdentity.verify(reply.statPub, t, confirm.sig);
            // 手机是先发自己的 CONFIRM、再验我们的签名：验不过它会随后补一条 ABORT。
            // 这条 ABORT 在管道里等着，所以要再读一次才知道它报了哪个错（超时就算了，
            // 本用例只关心「报了 PE_BAD_SIGNATURE」这件事）。
            try {
                PairWire.Message extra = PairWire.read(io);
                if (extra.tag == PairWire.TAG_ABORT) {
                    report.abortCode = extra.err;
                }
            } catch (Throwable ignored) {
            }
        } catch (Throwable e) {
            report.error = e;
        }
        return report;
    }

    private static File tempDir() throws IOException {
        File dir = Files.createTempDirectory("pair-hs").toFile();
        dir.deleteOnExit();
        return dir;
    }

    /** 持有两端的通道对 + 在独立线程跑 respond 的脚手架。 */
    private static final class Session {
        final ExecutorService pool = Executors.newFixedThreadPool(1);
        final End phoneEnd = new End();
        final End pcEnd = new End();
        final DataByteChannel phoneIo;
        final DataByteChannel pcIo;
        Future<PairHandshake.Result> result;

        Session() {
            phoneEnd.connect(pcEnd);
            phoneIo = new DataByteChannel(phoneEnd);
            pcIo = new DataByteChannel(pcEnd);
        }

        void startRespond(PairIdentity id, PairTrustStore trust, PairHandshake.Confirmer confirmer) {
            PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
            result = pool.submit(() -> PairHandshake.respond(phoneIo, id, trust, confirmer, timeouts, 1234L));
        }

        PairHandshake.Result get() throws Exception {
            try {
                return result.get(10, TimeUnit.SECONDS);
            } finally {
                pool.shutdownNow();
            }
        }

        Throwable failure() throws Exception {
            try {
                PairHandshake.Result r = result.get(10, TimeUnit.SECONDS);
                return null;
            } catch (ExecutionException e) {
                return e.getCause();
            } finally {
                pool.shutdownNow();
            }
        }
    }

    /** 已配对的电脑：认证通过，双方派生出同一套密钥，信任表只刷新时间。 */
    @Test
    public void knownDeviceIsAuthenticated() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        trust.add(pcId.fingerprint(), "PC-TEST", 100L);

        Session s = new Session();
        s.startRespond(phoneId, trust, null);
        PcReport pc = runFakePc(s.pcIo, pcId, false, false);
        PairHandshake.Result result = s.get();

        assertEquals(null, pc.error);
        assertTrue("电脑没验过手机的签名", pc.phoneSigOk);
        assertFalse(result.newlyPaired);
        assertArrayEquals(pc.prk, result.prk);
        assertArrayEquals(pc.keysC2s, result.c2s);
        assertArrayEquals(pc.keysS2c, result.s2c);
        assertEquals(pc.sasCode, result.sasCode);
        assertEquals(1234L, trust.get(pcId.fingerprint()).lastSeen);
        assertEquals(100L, trust.get(pcId.fingerprint()).pairedAt);
    }

    /** 陌生电脑 + bit0=0（仅重连）：必须拒，且**不弹**配对框（用户不在场）。 */
    @Test
    public void unknownDeviceWithoutRequestIsRefused() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());

        boolean[] asked = {false};
        Session s = new Session();
        s.startRespond(phoneId, trust, (code, name, ms) -> {
            asked[0] = true;
            return PairWire.ERR_NONE;
        });
        PcReport pc = runFakePc(s.pcIo, pcId, false, false);
        Throwable error = s.failure();

        assertFalse("陌生设备竟然弹了配对框", asked[0]);
        assertTrue(error instanceof PairException);
        assertEquals(PairWire.PE_UNKNOWN_DEVICE, ((PairException) error).code());
        assertEquals(0, trust.size());
    }

    /** 陌生电脑 + 请求配对 + 用户同意：落库，并把同一个六位码给到界面。 */
    @Test
    public void pairingAddsDeviceAfterConfirm() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        String[] shown = {null};

        Session s = new Session();
        s.startRespond(phoneId, trust, (code, name, ms) -> {
            shown[0] = code;
            assertEquals("PC-TEST", name);
            assertTrue(ms >= 60_000);
            return PairWire.ERR_NONE;
        });
        PcReport pc = runFakePc(s.pcIo, pcId, true, false);
        PairHandshake.Result result = s.get();

        assertTrue(pc.phoneSigOk);
        assertTrue(result.newlyPaired);
        assertNotNull(shown[0]);
        assertEquals(6, shown[0].length());
        assertEquals(pc.sasCode, shown[0]);
        assertEquals(1, trust.size());
        assertTrue(trust.isTrusted(pcId.fingerprint()));
        assertEquals("PC-TEST", trust.get(pcId.fingerprint()).name);
    }

    /** 用户点「不一致」：必须回 ABORT（电脑要能看出原因），且不落库。 */
    @Test
    public void userDeclineSendsAbort() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());

        Session s = new Session();
        s.startRespond(phoneId, trust, (code, name, ms) -> PairWire.PE_SAS_MISMATCH);
        PcReport pc = runFakePc(s.pcIo, pcId, true, false);
        Throwable error = s.failure();

        assertEquals(PairWire.PE_SAS_MISMATCH, pc.abortCode);
        assertTrue(error instanceof PairException);
        assertEquals(PairWire.PE_SAS_MISMATCH, ((PairException) error).code());
        assertEquals(0, trust.size());
    }

    /** 电脑签名不对（冒充 / 中间有人改字节）：必须拒，且给出 ABORT。 */
    @Test
    public void badPeerSignatureIsRejected() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        trust.add(pcId.fingerprint(), "PC-TEST", 100L);

        Session s = new Session();
        s.startRespond(phoneId, trust, null);
        PcReport pc = runFakePc(s.pcIo, pcId, false, true);
        Throwable error = s.failure();

        assertTrue(error instanceof PairException);
        assertEquals(PairWire.PE_BAD_SIGNATURE, ((PairException) error).code());
        assertEquals(PairWire.PE_BAD_SIGNATURE, pc.abortCode);
    }
}
