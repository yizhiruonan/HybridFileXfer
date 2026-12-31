package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;
import java.nio.file.Files;
import java.security.KeyPair;
import java.security.MessageDigest;
import java.util.Arrays;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import top.weixiansen574.nio.DataByteChannel;

/**
 * 扫码配对的手机侧用例（3.9.2）。
 *
 * <p>守的是四件"改了就出事、出事还看不出来"的事：
 * <ol>
 *   <li><b>KAT</b>：proof 的字节与电脑侧硬编码 fixture 逐字节相同。跨语言实现之间没有别的
 *       办法证明"两边算的是同一个函数" —— 单测各测各的，两边都可能自洽地错；</li>
 *   <li><b>顺序</b>：手机必须**先验电脑、再回自己的 CONFIRM**（反了就有"半截认可"可被拼装）；</li>
 *   <li><b>一次性</b>：消费点在"验过之后、写信任表之前"，并发/重放不能产生第二份信任；</li>
 *   <li><b>失败不留痕</b>：验不过时磁盘上不能多出一条已配对记录。</li>
 * </ol>
 *
 * <p>假电脑（{@link FakePc}）是照着电脑侧 {@code Mode::QrPairing} 的顺序写的：
 * 发 HELLO(flags=0x0002) → 读 REPLY → 算 T → **先发自己的 CONFIRM** → 再读手机的。
 */
public class PairHandshakeQrTest {

    /** 与电脑侧测试同源的 fixture：密钥 32×0x07，转录 32×0x09。 */
    private static final byte[] KAT_SECRET = filled(PairQrCrypto.SECRET_LEN, (byte) 0x07);
    private static final byte[] KAT_TRANSCRIPT = filled(PairQrCrypto.PROOF_LEN, (byte) 0x09);

    private static byte[] filled(int len, byte value) {
        byte[] out = new byte[len];
        Arrays.fill(out, value);
        return out;
    }

    private static String hex(byte[] bytes) {
        StringBuilder sb = new StringBuilder(bytes.length * 2);
        for (byte b : bytes) {
            sb.append(String.format("%02x", b & 0xff));
        }
        return sb.toString();
    }

    // ------------------------------------------------------------------
    // 1. KAT：跨语言一致的唯一证据
    // ------------------------------------------------------------------

    /**
     * 电脑角色（'C'）的 proof 必须逐字节等于电脑侧算出来的那串。
     *
     * <p>期望值由电脑侧实现（Rust 的 {@code qr_signature_input}）在同一组 fixture 上产生，
     * 写死在这里。**这个值一旦变了就说明两侧中有一侧改了算法** —— 那不是"更新期望值"，
     * 是协议不兼容，必须两端同批发版。
     */
    @Test
    public void proofMatchesPcFixture() throws Exception {
        byte[] proof = PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT);
        assertEquals(
                "bbdb56688a997d3643458a3152c84c21feecaf695f4afc2efe555807f68f85b8",
                hex(proof));
    }

    /**
     * 手机角色（'S'）的 proof 必须逐字节等于电脑侧算出来的那串。
     *
     * <p>两个角色的值必须不同 —— 这一条就是"中间人不能把电脑的签名当手机的转回去"
     * 的实测依据，光看代码里的 role 参数说明不了问题。
     */
    @Test
    public void proofMatchesPhoneFixture() throws Exception {
        byte[] proof = PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PHONE, KAT_TRANSCRIPT);
        assertEquals(
                "c1bfccb089a0b2ba82faaf3df5b17932491d61d9208c656e1defb261c16f2a4c",
                hex(proof));
        assertFalse("两个角色的 proof 相同，方向绑定失效",
                PairQrCrypto.proofEquals(
                        proof, PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT)));
    }

    /** 上面那两个期望值确实是 HMAC-SHA256(secret, LABEL‖role‖T)，不是随便一串。 */
    @Test
    public void proofIsHmacOverLabelRoleTranscript() throws Exception {
        javax.crypto.Mac mac = javax.crypto.Mac.getInstance("HmacSHA256");
        mac.init(new javax.crypto.spec.SecretKeySpec(KAT_SECRET, "HmacSHA256"));
        byte[] msg = new byte[PairQrCrypto.LABEL.length() + 1 + PairQrCrypto.PROOF_LEN];
        System.arraycopy(PairQrCrypto.LABEL.getBytes(java.nio.charset.StandardCharsets.US_ASCII),
                0, msg, 0, PairQrCrypto.LABEL.length());
        msg[PairQrCrypto.LABEL.length()] = PairQrCrypto.ROLE_PHONE;
        System.arraycopy(KAT_TRANSCRIPT, 0, msg, PairQrCrypto.LABEL.length() + 1, KAT_TRANSCRIPT.length);
        byte[] expected = mac.doFinal(msg);
        assertArrayEquals(expected,
                PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PHONE, KAT_TRANSCRIPT));
    }

    /** 密钥少一截 / 转录长度不对 / 角色字节写错：都必须在算之前就拒掉。 */
    @Test
    public void proofRejectsBadInputs() throws Exception {
        try {
            PairQrCrypto.proof(new byte[31], PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT);
            org.junit.Assert.fail("31 字节的密钥竟然算出了 proof");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
        try {
            PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, new byte[31]);
            org.junit.Assert.fail("31 字节的转录竟然算出了 proof");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
        try {
            PairQrCrypto.proof(KAT_SECRET, (byte) 'c', KAT_TRANSCRIPT);
            org.junit.Assert.fail("小写角色字节竟然算出了 proof");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    // ------------------------------------------------------------------
    // 2. 内存通道 + 假电脑
    // ------------------------------------------------------------------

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

    /** 假电脑跑完扫码握手之后留下的观察值。 */
    private static final class PcReport {
        int replyFlags = -1;
        int replyErr = -1;
        byte[] prk;
        byte[] keysC2s;
        byte[] keysS2c;
        byte[] transcript;
        /** 手机回过来的 CONFIRM 是否验得过（用手机的 proof 算）。 */
        boolean phoneProofOk;
        /** 手机回过来的 CONFIRM 是否能用"裸转录 T"验过（必须 false）。 */
        boolean phoneSignedRawTranscript;
        /** 电脑读手机 CONFIRM 时是否在**电脑先发之前**就收到了东西（顺序监视）。 */
        boolean receivedBeforeWeSent;
        int abortCode = -1;
        Throwable error;

        /** 观察点：手机发来的第一帧是不是 ABORT/超时（= 它没等我们发就先发了）。 */
        long phoneReplyDelayMs = -1;
    }

    /**
     * 假电脑：完整跑一遍扫码轮。
     *
     * @param helloFlags        HELLO 里的 flags（用例要试 0x0002 / 0x0003 / 0x0000）
     * @param sendBadProof      true = 电脑故意发一个用**错密钥**算的 proof
     * @param skipOurConfirm    true = 电脑不发 CONFIRM（用例要验手机的超时与"没有信任"）
     * @param waitForPhoneFirst true = 电脑**不发** CONFIRM 而直接读（用例要验手机不会先发）
     */
    private static PcReport runFakePc(DataByteChannel io, PairIdentity pcId, byte[] secret,
                                      int helloFlags, boolean sendBadProof, boolean skipOurConfirm,
                                      boolean waitForPhoneFirst) {
        PcReport report = new PcReport();
        try {
            KeyPair eph = PairCrypto.generateEphemeral();
            byte[] nonce = new byte[PairWire.NONCE_LEN];
            for (int i = 0; i < nonce.length; i++) {
                nonce[i] = (byte) i;
            }
            byte[] hello = PairWire.encodeHello(helloFlags,
                    PairCrypto.rawPublic(eph.getPublic()), pcId.publicRaw(), nonce, "PC-QR");
            io.writeFully(hello);

            PairWire.Message reply = PairWire.read(io);
            if (reply.tag == PairWire.TAG_ABORT) {
                report.abortCode = reply.err;
                return report;
            }
            report.replyFlags = reply.flags;
            report.replyErr = reply.err;
            if (reply.err != PairWire.ERR_NONE) {
                // 被拒：REPLY.err 已经说明原因，不需要再读 CONFIRM
                return report;
            }
            byte[] z = PairCrypto.agree(eph.getPrivate(), reply.ephPub);
            byte[] t = PairCrypto.transcript(Arrays.copyOfRange(hello, 1, hello.length), reply.body);
            PairCrypto.Keys keys = PairCrypto.derive(z, t);
            report.prk = keys.prk;
            report.keysC2s = keys.c2s;
            report.keysS2c = keys.s2c;
            report.transcript = t;

            if (waitForPhoneFirst) {
                // 手机如果先发自己的 CONFIRM，这一读就会拿到它（用例据此判"顺序反了"）。
                io.setReadTimeout(1500);
                try {
                    PairWire.Message early = PairWire.read(io);
                    report.receivedBeforeWeSent = early.tag == PairWire.TAG_CONFIRM
                            || early.tag == PairWire.TAG_ABORT;
                } catch (Throwable ignored) {
                    // 超时 = 手机没先发，正是期望
                }
                return report;
            }
            if (skipOurConfirm) {
                return report;
            }

            byte[] proof = PairQrCrypto.proof(
                    sendBadProof ? filled(PairQrCrypto.SECRET_LEN, (byte) 0x5a) : secret,
                    PairQrCrypto.ROLE_PC, t);
            io.writeFully(PairWire.encodeConfirm(pcId.sign(proof), PairWire.ERR_NONE));

            long sentAt = System.nanoTime();
            io.setReadTimeout(8000);
            PairWire.Message confirm = PairWire.read(io);
            report.phoneReplyDelayMs = (System.nanoTime() - sentAt) / 1_000_000L;
            if (confirm.tag == PairWire.TAG_ABORT) {
                report.abortCode = confirm.err;
                return report;
            }
            byte[] phoneProof = PairQrCrypto.proof(secret, PairQrCrypto.ROLE_PHONE, t);
            report.phoneProofOk = PairIdentity.verify(reply.statPub, phoneProof, confirm.sig);
            report.phoneSignedRawTranscript = PairIdentity.verify(reply.statPub, t, confirm.sig);
        } catch (Throwable e) {
            report.error = e;
        }
        return report;
    }

    private static File tempDir() throws IOException {
        File dir = Files.createTempDirectory("pair-qr").toFile();
        dir.deleteOnExit();
        return dir;
    }

    /**
     * 可编程的一次性凭据：记录"被消费了几次"，让用例能断言消费**恰好一次**。
     *
     * <p>不直接用 {@link QrAuthorizationStore.Grant} 是为了把"顺序/次数"与"表的状态机"
     * 分开测：这里只问"握手有没有在该消费的时候消费一次"，表的并发语义另有
     * {@link QrAuthorizationStoreTest} 守。
     */
    private static final class CountingCredential implements PairHandshake.QrCredential {
        private final byte[] secret;
        private final AtomicInteger consumed = new AtomicInteger();
        private int allow = 1;

        CountingCredential(byte[] secret) {
            this.secret = Arrays.copyOf(secret, secret.length);
        }

        @Override
        public byte[] secret() {
            return Arrays.copyOf(secret, secret.length);
        }

        @Override
        public boolean consume() {
            return consumed.incrementAndGet() <= allow;
        }

        int timesConsumed() {
            return consumed.get();
        }
    }

    /** 持有两端通道对 + 在独立线程跑 respond 的脚手架。 */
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

        void startRespond(PairIdentity id, PairTrustStore trust, PairHandshake.QrCredential credential) {
            PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
            timeouts.qrConfirmMs = 2000;
            result = pool.submit(
                    () -> PairHandshake.respond(phoneIo, id, trust, null, timeouts, 1234L, credential));
        }

        PairHandshake.Result get() throws Exception {
            try {
                return result.get(20, TimeUnit.SECONDS);
            } finally {
                pool.shutdownNow();
            }
        }

        Throwable failure() throws Exception {
            try {
                result.get(20, TimeUnit.SECONDS);
                return null;
            } catch (ExecutionException e) {
                return e.getCause();
            } finally {
                pool.shutdownNow();
            }
        }
    }

    // ------------------------------------------------------------------
    // 3. 成功路径
    // ------------------------------------------------------------------

    /** 陌生电脑 + 扫码凭据：认证通过、授权恰好消费一次、信任表里多一条。 */
    @Test
    public void qrPairingAuthenticatesAndConsumesOnce() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x11);
        CountingCredential credential = new CountingCredential(secret);

        Session s = new Session();
        s.startRespond(phoneId, trust, credential);
        PcReport pc = runFakePc(s.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, false, false, false);
        PairHandshake.Result result = s.get();

        assertEquals(null, pc.error);
        assertEquals(PairWire.QR_PAIR_FLAGS, pc.replyFlags);
        assertTrue("电脑没验过手机的扫码 proof", pc.phoneProofOk);
        assertFalse("手机竟然签了裸转录 T（扫码轮的签名必须是 HMAC 派生的 proof）",
                pc.phoneSignedRawTranscript);
        assertEquals(1, credential.timesConsumed());
        assertTrue(result.qr);
        assertTrue("扫码配对后信任表里应该多一条", result.newlyPaired);
        assertArrayEquals(pc.prk, result.prk);
        assertArrayEquals(pc.keysC2s, result.c2s);
        assertArrayEquals(pc.keysS2c, result.s2c);
        assertNotNull(trust.get(pcId.fingerprint()));
        assertEquals(1234L, trust.get(pcId.fingerprint()).lastSeen);
    }

    /**
     * 扫码轮的签名输入**必须**是 proof 而不是 T。
     *
     * <p>这一条单独测的理由：如果实现"顺手"按普通轮那样签 T，成功路径仍然会通
     * （电脑要是也按 T 验的话），只有这条断言能在**单侧**发现"签名没绑密钥"。
     * 用固定密钥 + 比"电脑验得过 proof"更强的否定判据：裸 T 一定验不过。
     */
    @Test
    public void phoneNeverSignsRawTranscriptInQrMode() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x22);

        Session s = new Session();
        s.startRespond(phoneId, trust, new CountingCredential(secret));
        PcReport pc = runFakePc(s.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, false, false, false);
        s.get();

        assertTrue(pc.phoneProofOk);
        assertFalse("手机的 CONFIRM 用裸 T 竟然也验得过", pc.phoneSignedRawTranscript);
    }

    // ------------------------------------------------------------------
    // 4. 顺序：先验电脑，再回自己的
    // ------------------------------------------------------------------

    /**
     * 电脑不发 CONFIRM（超时）：手机**不许**先把自己的 CONFIRM 发出去，也不许写信任表。
     *
     * <p>这正是"扫码轮顺序相反"的验金石。手机要是先发后验，这里就会读到一条 CONFIRM ——
     * 而那条 CONFIRM 相当于对一段"对面还没证明过自己有密钥"的转录盖了章。
     */
    @Test
    public void phoneWaitsForPcConfirmBeforeSendingItsOwn() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x33);
        CountingCredential credential = new CountingCredential(secret);

        Session s = new Session();
        s.startRespond(phoneId, trust, credential);
        PcReport pc = runFakePc(s.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, false, false, true);
        // 假电脑读到"手机先发了东西"时**不关通道**，手机那边就会一直等到超时。
        // 用例这侧先把它关掉，让手机的读立刻收到 EOF（比等满 2 秒快得多），
        // 结论完全一样：手机发过东西的话，pc.receivedBeforeWeSent 已经是 true。
        s.pcIo.close();
        Throwable error = s.failure();

        assertFalse("手机在电脑发 CONFIRM 之前就发了东西", pc.receivedBeforeWeSent);
        assertEquals(0, credential.timesConsumed());
        assertEquals(0, trust.size());
        assertTrue("电脑不说话/断线时必须抛异常（绝不往下走）", error instanceof java.io.IOException);
        assertFalse("不能因为对面不说话就当成功", error instanceof java.lang.AssertionError);
    }

    // ------------------------------------------------------------------
    // 5. 失败路径
    // ------------------------------------------------------------------

    /** 电脑的 proof 用错了密钥（= 它没有二维码里那把密钥）：必须拒，且不消耗、不落盘。 */
    @Test
    public void badPcProofIsRejectedWithoutConsumingOrTrusting() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x44);
        CountingCredential credential = new CountingCredential(secret);

        Session s = new Session();
        s.startRespond(phoneId, trust, credential);
        PcReport pc = runFakePc(s.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, true, false, false);
        Throwable error = s.failure();

        assertTrue(error instanceof PairException);
        assertEquals(PairWire.PE_BAD_SIGNATURE, ((PairException) error).code());
        assertEquals(PairWire.PE_BAD_SIGNATURE, pc.abortCode);
        assertEquals("验证失败绝不应该消耗授权（用户还要重试）", 0, credential.timesConsumed());
        assertEquals("验证失败绝不应该在磁盘上留下已配对记录", 0, trust.size());
    }

    /** HELLO 的 flags 里多出 bit0（或干脆是 0）：扫码轮一律拒，手机不猜。 */
    @Test
    public void qrModeRequiresExactFlags() throws Exception {
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x55);
        int[] badFlags = {
                PairWire.QR_PAIR_FLAGS | PairWire.FLAG_REQUEST_PAIRING, // 0x0003
                0,
                0x0004,
        };
        for (int flags : badFlags) {
            File dir = tempDir();
            PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
            PairTrustStore trust = PairTrustStore.load(dir);
            PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
            CountingCredential credential = new CountingCredential(secret);

            Session s = new Session();
            s.startRespond(phoneId, trust, credential);
            PcReport pc = runFakePc(s.pcIo, pcId, secret, flags, false, false, false);
            Throwable error = s.failure();

            assertTrue("flags=0x" + Integer.toHexString(flags) + " 应该被拒",
                    error instanceof PairException);
            assertEquals(PairWire.PE_BAD_RECORD, ((PairException) error).code());
            assertEquals(PairWire.PE_BAD_RECORD, pc.abortCode);
            assertEquals(0, credential.timesConsumed());
            assertEquals(0, trust.size());
        }
    }

    /**
     * 同一枚授权被第二条连接重放：第一条配对成功，第二条必须失败，且信任表只多一条。
     *
     * <p>用同一个 {@link CountingCredential}（allow=1）串起两条独立会话，模拟"同一枚码
     * 被用两次"的线上情形。这也是把"原子消费"和"验证顺序"绑在一起的用例：第二条连接
     * 的 proof 验得过（密钥是对的），但授权已经被用掉了。
     */
    @Test
    public void replayedQrCredentialCannotCreateSecondTrust() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        byte[] secret = filled(PairQrCrypto.SECRET_LEN, (byte) 0x66);
        CountingCredential credential = new CountingCredential(secret);

        Session first = new Session();
        first.startRespond(phoneId, trust, credential);
        PcReport pcFirst = runFakePc(first.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, false, false, false);
        PairHandshake.Result firstResult = first.get();
        assertTrue(firstResult.newlyPaired);
        assertEquals(1, credential.timesConsumed());

        Session second = new Session();
        second.startRespond(phoneId, trust, credential);
        PcReport pcSecond = runFakePc(second.pcIo, pcId, secret, PairWire.QR_PAIR_FLAGS, false, false, false);
        Throwable error = second.failure();

        assertEquals(null, pcFirst.error);
        assertTrue("重放的那条竟然成功了", error instanceof PairException);
        assertEquals(PairWire.PE_REVOKED, ((PairException) error).code());
        assertEquals(PairWire.PE_REVOKED, pcSecond.abortCode);
        assertEquals("消费次数应该恰好是 2（第二条被 deny）", 2, credential.timesConsumed());
        assertEquals("重放不得改写信任表", 1, trust.size());
    }

    // ------------------------------------------------------------------
    // 6. 与普通配对的隔离
    // ------------------------------------------------------------------

    /**
     * 普通轮（qrCredential == null）不被扫码逻辑影响：陌生电脑 + bit0=0 仍然按老规矩拒。
     *
     * <p>这条是"普通配对一个字节都没变"的最小守护：<b>不</b>提供扫码凭据时，
     * {@code !known && !wantsPairing} 必须照旧生效（否则就等于给普通路上开了一个绕过
     * 用户确认的口子）。
     */
    @Test
    public void normalModeStillRefusesUnknownWithoutPairRequest() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());

        Session s = new Session();
        PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
        s.result = s.pool.submit(
                () -> PairHandshake.respond(s.phoneIo, phoneId, trust, null, timeouts, 1234L, null));
        PcReport pc = runFakePc(s.pcIo, pcId, new byte[PairQrCrypto.SECRET_LEN], 0, false, true, true);
        Throwable error = s.failure();

        assertEquals(PairWire.PE_UNKNOWN_DEVICE, pc.replyErr);
        assertEquals("普通轮的 REPLY flags 必须是 0", 0, pc.replyFlags);
        assertTrue(error instanceof PairException);
        assertEquals(PairWire.PE_UNKNOWN_DEVICE, ((PairException) error).code());
        assertEquals(0, trust.size());
    }

    /**
     * 反向隔离：**没有**扫码凭据的连接上出现 bit1（0x0002 或混合的 0x0003）必须拒。
     *
     * <p>没有这条，"扫码"和"六位码"两条路就会在线上混起来：一条 HFXC 连接只要把 bit1 置上，
     * 就能以"半扫码"的身份进入普通轮的 SAS 流程。那虽然不是信任绕过（用户还要核对码），
     * 但它让"这次会话到底走哪条路"变成靠猜 —— 而这正是降级攻击需要的那种模糊状态。
     */
    @Test
    public void qrFlagWithoutCredentialIsRejected() throws Exception {
        int[] badFlags = {
                PairWire.QR_PAIR_FLAGS,                                // 0x0002 纯扫码标志
                PairWire.QR_PAIR_FLAGS | PairWire.FLAG_REQUEST_PAIRING, // 0x0003 混合
        };
        for (int flags : badFlags) {
            File dir = tempDir();
            PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
            PairTrustStore trust = PairTrustStore.load(dir);
            PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
            boolean[] asked = {false};

            Session s = new Session();
            PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
            s.result = s.pool.submit(() -> PairHandshake.respond(
                    s.phoneIo, phoneId, trust,
                    (code, name, ms) -> {
                        asked[0] = true;
                        return PairWire.ERR_NONE;
                    },
                    timeouts, 1234L, null));
            PcReport pc = runFakePc(s.pcIo, pcId, filled(PairQrCrypto.SECRET_LEN, (byte) 0x77),
                    flags, false, true, false);
            Throwable error = s.failure();

            assertTrue("flags=0x" + Integer.toHexString(flags) + " 在普通轮里应该被拒",
                    error instanceof PairException);
            assertEquals(PairWire.PE_BAD_RECORD, ((PairException) error).code());
            assertEquals("应该回一条 ABORT", PairWire.PE_BAD_RECORD, pc.abortCode);
            assertFalse("被拒的连接不该弹配对框", asked[0]);
            assertEquals(0, trust.size());
        }
    }

    /** 普通轮 bit0=1（正常请求配对）不受反向隔离影响：仍然走用户确认。 */
    @Test
    public void plainPairRequestStillReachesConfirmer() throws Exception {
        File dir = tempDir();
        PairIdentity phoneId = PairIdentity.loadOrCreate(dir);
        PairTrustStore trust = PairTrustStore.load(dir);
        PairIdentity pcId = PairIdentity.loadOrCreate(tempDir());
        boolean[] asked = {false};

        Session s = new Session();
        PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
        s.result = s.pool.submit(() -> PairHandshake.respond(
                s.phoneIo, phoneId, trust,
                (code, name, ms) -> {
                    asked[0] = true;
                    return PairWire.ERR_NONE;
                },
                timeouts, 1234L, null));
        PcReport pc = runFakePc(s.pcIo, pcId, filled(PairQrCrypto.SECRET_LEN, (byte) 0x88),
                PairWire.FLAG_REQUEST_PAIRING, false, true, false);

        // 六位码是**人工**确认的，会一直等（pairPendingMs 默认 180 秒）：用例这侧要等
        // 它真的进到 Confirmer，不能读完 REPLY 就断言。
        long deadline = System.nanoTime() + 5_000_000_000L;
        while (!asked[0] && System.nanoTime() < deadline) {
            Thread.sleep(20);
        }
        assertTrue("普通轮的 bit0=1 应该弹配对框", asked[0]);
        assertEquals("普通轮的 REPLY flags 必须是 0", 0, pc.replyFlags);
    }

    /** 解码：64 个小写十六进制 → 32 字节；大写/奇数长度/非十六进制一律拒。 */
    @Test
    public void decodeHexSecretAcceptsOnlyLowercasePairs() {
        String lower = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        byte[] decoded = PairQrCrypto.decodeHexSecret(lower);
        assertEquals(PairQrCrypto.SECRET_LEN, decoded.length);
        assertEquals(0x00, decoded[0] & 0xff);
        assertEquals(0xff, decoded[31] & 0xff);

        String[] bad = {
                lower.toUpperCase(java.util.Locale.ROOT), // 大写不认
                lower.substring(0, lower.length() - 1),    // 少一个字符
                lower + "00",                              // 多两个字符
                lower.substring(0, 62) + "zz",             // 非十六进制
        };
        for (String value : bad) {
            try {
                PairQrCrypto.decodeHexSecret(value);
                org.junit.Assert.fail("坏密钥竟然解出来了：" + value);
            } catch (IllegalArgumentException expected) {
                // 期望
            }
        }
    }

    /** fingerprint 打出来的是摘要前缀，绝不能是密钥本身。 */
    @Test
    public void fingerprintNeverLeaksSecret() throws Exception {
        String fp = PairQrCrypto.fingerprint(KAT_SECRET);
        assertEquals(16, fp.length());
        assertFalse(fp.contains("07"));
        assertEquals("<无密钥>", PairQrCrypto.fingerprint(new byte[1]));
    }

    /** 常量时间比较：null 与非 32 字节一律 false，正确的两份 true。 */
    @Test
    public void proofEqualsIsNullSafe() throws Exception {
        byte[] a = PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT);
        byte[] b = PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT);
        assertTrue(PairQrCrypto.proofEquals(a, b));
        assertFalse(PairQrCrypto.proofEquals(a, null));
        assertFalse(PairQrCrypto.proofEquals(null, b));
        assertFalse(PairQrCrypto.proofEquals(a, new byte[31]));
    }

    /** 摘要一致性：proof 的长度必须是 PROOF_LEN，且不是 T 本身。 */
    @Test
    public void proofLengthAndIndependenceFromTranscript() throws Exception {
        byte[] proof = PairQrCrypto.proof(KAT_SECRET, PairQrCrypto.ROLE_PC, KAT_TRANSCRIPT);
        assertEquals(PairQrCrypto.PROOF_LEN, proof.length);
        assertFalse(java.util.Arrays.equals(proof, KAT_TRANSCRIPT));
        assertFalse(java.util.Arrays.equals(proof, MessageDigest.getInstance("SHA-256").digest(KAT_TRANSCRIPT)));
    }
}
