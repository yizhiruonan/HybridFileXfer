package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

/**
 * 通道准入（§5.15 的四条失败用例）：每一条失败都必须是"关连接"，不是"报错帧"。
 *
 * <p>这一层把"报头自称是谁"和"我们认不认"分开：kcommit 不是密钥（谁都能填），认不认由这里判；
 * 认了之后的**真正认证**是第一条记录能不能解开 —— 所以最后的用例落在"旧密钥解不开新连接"上。
 */
public class PairChannelRegistryTest {

    private static final String PRK = "662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c";
    private static final String NPREFIX_C2S = "f8d52559";
    private static final String NPREFIX_S2C = "7c6ac1ce";
    private static final byte[] NAME = ascii("wlan0#2");

    private static byte[] hex(String s) {
        String clean = s.replaceAll("[^0-9a-fA-F]", "");
        byte[] out = new byte[clean.length() / 2];
        for (int i = 0; i < out.length; i++) {
            out[i] = (byte) Integer.parseInt(clean.substring(i * 2, i * 2 + 2), 16);
        }
        return out;
    }

    private static String hexOf(byte[] b) {
        StringBuilder sb = new StringBuilder(b.length * 2);
        for (byte x : b) {
            sb.append(String.format("%02x", x & 0xff));
        }
        return sb.toString();
    }

    private static byte[] ascii(String s) {
        return s.getBytes(StandardCharsets.US_ASCII);
    }

    private static byte[] salt(byte fill) {
        byte[] s = new byte[PairHeader.CSALT_LEN];
        Arrays.fill(s, fill);
        return s;
    }

    private static PairChannelRegistry registry() throws Exception {
        return new PairChannelRegistry(hex(PRK), hex(NPREFIX_C2S), hex(NPREFIX_S2C));
    }

    /** 造一份"合法"报头：kcommit 用 prk 真派出来，所以能通过准入。 */
    private static PairHeader header(int cid, byte fillSalt, long connSeq) throws Exception {
        return new PairHeader(cid, PairCrypto.kcommit(hex(PRK), cid, NAME), salt(fillSalt), connSeq);
    }

    /** 正常认领：拿到通道对象，状态推进（盐记下、序号抬高、cid 占用）。 */
    @Test
    public void acceptsAWellFormedHeader() throws Exception {
        PairChannelRegistry reg = registry();
        PairChannel channel = reg.open(header(5, (byte) 0xa0, 1), NAME);
        assertEquals(5, channel.cid);
        assertEquals(1, channel.connSeq);
        assertEquals(1, reg.activeCount());
        assertEquals(1, reg.seenSaltCount());
        assertEquals(1, reg.highestConnSeq());
        assertTrue(reg.isActive(5));
    }

    /** kcommit 对不上（报头自称的通道名与 cid 不匹配）必须拒。 */
    @Test
    public void unknownKcommitIsRejected() throws Exception {
        PairChannelRegistry reg = registry();
        byte[] kcommit = PairCrypto.kcommit(hex(PRK), 5, NAME);
        kcommit[0] ^= 1;
        expectRejected(reg, new PairHeader(5, kcommit, salt((byte) 0xa1), 1));
        assertEquals(0, reg.activeCount());
    }

    /** 同一个 cid 但通道名不同（kcommit 不同）也必须拒：cid 与名字是绑定的。 */
    @Test
    public void kcommitFromAnotherChannelNameIsRejected() throws Exception {
        PairChannelRegistry reg = registry();
        byte[] wrong = PairCrypto.kcommit(hex(PRK), 5, ascii("wlan0#3"));
        expectRejected(reg, new PairHeader(5, wrong, salt((byte) 0xa2), 1));
    }

    /** §5.15 用例 2：重复盐必须被拒（盐复用 = 同密钥 + 计数器归零 = nonce 复用）。 */
    @Test
    public void duplicateCsaltIsRejected() throws Exception {
        PairChannelRegistry reg = registry();
        reg.open(header(5, (byte) 0x11, 1), NAME);
        reg.close(5);
        // 换 cid、换序号，但盐一样：仍然必须拒
        expectRejected(reg, header(6, (byte) 0x11, 2));
        // 盐只差最后一个字节就放行
        byte[] tweaked = salt((byte) 0x11);
        tweaked[15] ^= 1;
        PairHeader ok = new PairHeader(6, PairCrypto.kcommit(hex(PRK), 6, NAME), tweaked, 3);
        assertEquals(6, reg.open(ok, NAME).cid);
    }

    /** §5.15 用例 3：conn_seq 必须严格递增（相等也不行 —— 相等意味着重放）。 */
    @Test
    public void connSeqRegressionIsRejected() throws Exception {
        PairChannelRegistry reg = registry();
        reg.open(header(5, (byte) 0x21, 5), NAME);
        reg.close(5);
        expectRejected(reg, header(5, (byte) 0x22, 5));
        expectRejected(reg, header(5, (byte) 0x23, 4));
        // 大跳变合法：序号只要求单调
        assertEquals(1000, reg.open(header(5, (byte) 0x24, 1000), NAME).connSeq);
    }

    /** 同一 cid 已有活跃通道：必须拒（否则同一把密钥被两条 socket 各用一遍计数器）。 */
    @Test
    public void duplicateActiveCidIsRejected() throws Exception {
        PairChannelRegistry reg = registry();
        reg.open(header(5, (byte) 0x31, 1), NAME);
        expectRejected(reg, header(5, (byte) 0x32, 2));
        assertEquals(1, reg.activeCount());
        // 关掉之后同一个 cid 才能再被认领（重建路径就是这样）
        reg.close(5);
        assertEquals(5, reg.open(header(5, (byte) 0x33, 3), NAME).cid);
    }

    /**
     * §5.15 用例 1：重建通道后旧密钥必须不可用。
     *
     * <p>第一轮 (cid=5, seq=1, 盐 0x41) 与第二轮 (cid=5, seq=2, 盐 0x42) 派生出不同的密钥：
     * 用第一轮的记录密钥解第二轮的数据必须失败。这就是"重建 ≠ nonce 复用"的证据。
     */
    @Test
    public void rebuiltChannelUsesANewKey() throws Exception {
        PairChannelRegistry reg = registry();
        reg.open(header(5, (byte) 0x41, 1), NAME);
        // 第二轮的记录：cid=5、conn_seq=2、盐 0x42（与它自己的报头一致）
        String wireSecondRound = seal(recordKey(5, 2, (byte) 0x42), "second connection");
        reg.close(5);
        reg.open(header(5, (byte) 0x42, 2), NAME);

        assertEquals("second connection", open(recordKey(5, 2, (byte) 0x42), wireSecondRound));
        try {
            open(recordKey(5, 1, (byte) 0x41), wireSecondRound);
            fail("旧连接的密钥居然解开了新连接的记录");
        } catch (IOException expected) {
            assertTrue(expected instanceof PairException);
        }
    }

    /** 被拒的那一次绝不能留下状态：盐不能算用过、序号不能抬高，否则下一轮真连接反被拒。 */
    @Test
    public void rejectedAttemptLeavesNoState() throws Exception {
        PairChannelRegistry reg = registry();
        byte[] badKcommit = PairCrypto.kcommit(hex(PRK), 5, NAME);
        badKcommit[7] ^= 1;
        expectRejected(reg, new PairHeader(5, badKcommit, salt((byte) 0x51), 9));
        assertEquals(0, reg.seenSaltCount());
        assertEquals(0, reg.highestConnSeq());

        // 同一把盐 + 合法报头：必须能过（说明上面那次没把它吃掉）
        PairHeader good = new PairHeader(5, PairCrypto.kcommit(hex(PRK), 5, NAME), salt((byte) 0x51), 1);
        assertEquals(1, reg.open(good, NAME).connSeq);
        assertEquals(1, reg.seenSaltCount());
    }

    /** 控制通道：cid=0xFF、conn_seq=0；AAD 里的通道号就是 0xFF。 */
    @Test
    public void controlChannelUsesReservedCidAndZeroSeq() throws Exception {
        PairChannelRegistry reg = registry();
        byte[] c2s = PairCrypto.expand(hex(PRK), ascii("hfx-pair-v1 c2s"), 32);
        byte[] s2c = PairCrypto.expand(hex(PRK), ascii("hfx-pair-v1 s2c"), 32);
        PairChannel control = reg.openControl(c2s, s2c);
        assertEquals(PairHeader.CID_CONTROL, control.cid);
        assertEquals(0L, control.connSeq);
        byte[] aad = PairRecordKey.of(c2s, hex(NPREFIX_C2S), PairHeader.CID_CONTROL, 0,
                PairRecordKey.DIR_C2S).aad(30);
        assertEquals(0xFF, aad[5] & 0xff);
    }

    /**
     * 方向决定一切：手机写 s2c、电脑读 s2c；拿 c2s 的密钥（或反过来）解同一串字节必须失败。
     *
     * <p>这条守的是"两个方向的 nonce 前缀必须不同"这件事的**后果**：只要有人把两个前缀
     * 写成同一个值，同一把密钥 + 同一个计数器就凑成 nonce 复用，而这里会红。
     */
    @Test
    public void directionsAreNotInterchangeable() throws Exception {
        byte[] channelKey = PairCrypto.channelKey(hex(PRK), 5, NAME, salt((byte) 0x61));
        PairRecordKey s2c = PairRecordKey.of(channelKey, hex(NPREFIX_S2C), 5, 1, PairRecordKey.DIR_S2C);
        PairRecordKey c2s = PairRecordKey.of(channelKey, hex(NPREFIX_C2S), 5, 1, PairRecordKey.DIR_C2S);

        String wire = seal(s2c, "from phone");
        assertEquals("from phone", open(s2c, wire));
        try {
            open(c2s, wire);
            fail("反方向的密钥居然能解开");
        } catch (IOException expected) {
            assertTrue(expected instanceof PairException);
        }
        // 前缀不同 ⇒ 同一把密钥、同一段明文、同一个计数器，密文也不同
        assertNotEquals(wire, seal(c2s, "from phone"));
    }

    /**
     * 真正要上线的那条路：{@code DataByteChannel(记录层(socket))}。
     *
     * <p>为什么值得单独一条：上层（PairWire、会话、传输）看到的全是 {@code DataByteChannel}
     * 的 writeInt / writeUTF / writeFully。只要记录层能顶替 socket 当它的 origin，
     * 上层就一个字节都不用改 —— 这条用例证明"顶替"这件事成立，而不只是"能加解密"。
     */
    @Test
    public void worksUnderDataByteChannel() throws Exception {
        byte[] channelKey = PairCrypto.channelKey(hex(PRK), 5, NAME, salt((byte) 0x71));
        PairRecordKey key = PairRecordKey.of(channelKey, hex(NPREFIX_C2S), 5, 1,
                PairRecordKey.DIR_C2S);

        ByteArrayOutputStream wire = new ByteArrayOutputStream();
        top.weixiansen574.nio.DataByteChannel out =
                new top.weixiansen574.nio.DataByteChannel(new PairRecordChannel(
                        new MemChannel(wire, null), key, key));
        out.writeInt(319);
        out.writeUTF("wlan0#2");
        byte[] block = new byte[1024 * 1024];
        Arrays.fill(block, (byte) 0x5a);
        out.writeFully(block);

        // 每次 write 封一条记录：writeInt=1 条、writeUTF=2 条（u16 长度 + 名字）、块=1 条
        int recordOverhead = PairRecordKey.HEADER_LEN + PairRecordKey.TAG_LEN;
        int expected = (4 + recordOverhead)
                + (2 + recordOverhead)
                + ("wlan0#2".length() + recordOverhead)
                + (block.length + recordOverhead);
        assertEquals("线上字节数不对（记录条数或长度头错了）", expected, wire.size());
        top.weixiansen574.nio.DataByteChannel in =
                new top.weixiansen574.nio.DataByteChannel(new PairRecordChannel(
                        new MemChannel(new ByteArrayOutputStream(),
                                new ByteArrayInputStream(wire.toByteArray())), key, key));
        assertEquals(319, in.readInt());
        assertEquals("wlan0#2", in.readUTF());
        byte[] got = new byte[block.length];
        in.readFully(got);
        assertTrue(Arrays.equals(block, got));
    }

    // ---- 小工具：用内存里的 ByteChannel 跑一遍真实的记录层 ----

    /** 按 (cid, connSeq, 盐) 造一把 c2s 方向的记录密钥（等价于电脑侧那一把）。 */
    private static PairRecordKey recordKey(int cid, long connSeq, byte fillSalt) throws Exception {
        byte[] channelKey = PairCrypto.channelKey(hex(PRK), cid, NAME, salt(fillSalt));
        return PairRecordKey.of(channelKey, hex(NPREFIX_C2S), cid, connSeq, PairRecordKey.DIR_C2S);
    }

    private static String seal(PairRecordKey key, String text) throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordChannel io = new PairRecordChannel(new MemChannel(out, null), key, key);
        io.write(ByteBuffer.wrap(text.getBytes(StandardCharsets.UTF_8)));
        return hexOf(out.toByteArray());
    }

    private static String open(PairRecordKey key, String wireHex) throws Exception {
        byte[] wire = hex(wireHex);
        PairRecordChannel io = new PairRecordChannel(
                new MemChannel(new ByteArrayOutputStream(), new ByteArrayInputStream(wire)), key, key);
        ByteBuffer buf = ByteBuffer.allocate(256);
        int n = io.read(buf);
        if (n < 0) {
            throw new IOException("EOF");
        }
        return new String(buf.array(), 0, n, StandardCharsets.UTF_8);
    }

    /** 一个同时能读能写的最小 ByteChannel（读用给定的输入，写进给定的输出）。 */
    private static final class MemChannel implements ByteChannel {
        private final ByteArrayOutputStream out;
        private final ByteArrayInputStream in;

        MemChannel(ByteArrayOutputStream out, ByteArrayInputStream in) {
            this.out = out;
            this.in = in;
        }

        @Override
        public int read(ByteBuffer dst) {
            if (in == null) {
                return -1;
            }
            int n = Math.min(dst.remaining(), in.available());
            if (n == 0) {
                return -1;
            }
            byte[] tmp = new byte[n];
            int got = in.read(tmp, 0, n);
            if (got <= 0) {
                return -1;
            }
            dst.put(tmp, 0, got);
            return got;
        }

        @Override
        public int write(ByteBuffer src) {
            int n = src.remaining();
            byte[] tmp = new byte[n];
            src.get(tmp);
            out.write(tmp, 0, n);
            return n;
        }

        @Override
        public boolean isOpen() {
            return true;
        }

        @Override
        public void close() {
        }
    }

    private static void expectRejected(PairChannelRegistry reg, PairHeader header) throws Exception {
        try {
            reg.open(header, NAME);
            fail("这份报头必须被拒：" + header);
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }
}
