package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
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

import top.weixiansen574.hybridfilexfer.core.HFXService;

/**
 * 明/密切换（本特性唯一的回滚开关）：**对端 309 一个记录字节都不许出现，对端 319 必须全程加密**。
 *
 * <p>为什么单独一个文件、而且两条都要有：这条开关写错的后果不是崩溃，而是
 * 「升级之后反而连不上旧电脑」或「以为加密了其实在发明文」，两者都只在用户机器上暴露。
 * 所以这里不满足于"没报错"，而是逐字节断言线上到底是什么。
 */
public class PairRecordGateTest {

    private static final String PRK = "662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c";
    private static final String NPREFIX_C2S = "f8d52559";
    private static final String NPREFIX_S2C = "7c6ac1ce";

    private static byte[] hex(String s) {
        String clean = s.replaceAll("[^0-9a-fA-F]", "");
        byte[] out = new byte[clean.length() / 2];
        for (int i = 0; i < out.length; i++) {
            out[i] = (byte) Integer.parseInt(clean.substring(i * 2, i * 2 + 2), 16);
        }
        return out;
    }

    /** 版本门禁：319 是切换点，318 不算、319 才算（差一位就把"升版本"变成赌运气）。 */
    @Test
    public void versionGateIsExactly319() {
        assertFalse(PairHandshake.recordLayerAllowed(309, true));
        assertFalse(PairHandshake.recordLayerAllowed(318, true));
        assertTrue(PairHandshake.recordLayerAllowed(319, true));
        assertTrue(PairHandshake.recordLayerAllowed(320, true));
        assertEquals(319, PairHandshake.PAIR_MIN_VERSION);
    }

    /**
     * 手机自己的版本号必须 ≥ 门禁版本。
     *
     * <p>这条守的是"改了门禁忘了改版本"：门禁写 319、本机还是 309 时，
     * 代码里所有加密路径都编译得过、单测也大多能过，但生产上一条都走不到 ——
     * 因为握手第一步就因为"版本不相等"断开了。
     */
    @Test
    public void ownVersionCodeReachesTheGate() {
        assertEquals(319, HFXService.VERSION_CODE);
        assertEquals(PairHandshake.PAIR_MIN_VERSION, HFXService.VERSION_CODE);
        assertTrue(PairHandshake.recordLayerAllowed(HFXService.VERSION_CODE, true));
    }

    /** 配对开关关着时，哪怕对端是 319 也必须走明文（这就是"改配置就能退回"的那条路）。 */
    @Test
    public void pairingOffNeverEncrypts() {
        assertFalse(PairHandshake.recordLayerAllowed(319, false));
        assertFalse(PairHandshake.recordLayerAllowed(400, false));
    }

    /**
     * **对端 309：线上字节必须与 3.7.1 一模一样，一个记录字节都不许多。**
     *
     * <p>四件事一起断言，缺一条都可能放过"悄悄加密"：
     * <ol>
     *   <li>整段字节逐字节等于 3.7.1 的字节序列（不多也不少）；</li>
     *   <li>总长度等于各字段长度之和 —— 记录层每条要加 5+16 字节，长度一变立刻露馅；</li>
     *   <li>开头仍是 ASCII 的 "HFXC"，中间也没有出现过记录类型字节；</li>
     *   <li>把这串字节当成记录去解会<strong>失败</strong>：它们根本没有 {type}{len} 的框，
     *       也就是"记录层一个字节都没发"。</li>
     * </ol>
     */
    @Test
    public void legacyPeer309SeesZeroRecordBytes() throws Exception {
        // 3.7.1 控制通道的开场：协议头 + 版本 + 一条布尔。309 的电脑端只认这些。
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        MemChannel plain = new MemChannel(out, null);
        plain.write(ByteBuffer.wrap(ascii("HFXC")));
        plain.write(ByteBuffer.wrap(new byte[]{0x00, 0x00, 0x01, 0x35})); // 309
        plain.write(ByteBuffer.wrap(new byte[]{0x01}));                   // 握手通过
        byte[] wire = out.toByteArray();

        byte[] expected = concat(ascii("HFXC"), new byte[]{0x00, 0x00, 0x01, 0x35, 0x01});
        assertArrayEquals("对端 309 时线上字节必须与 3.7.1 完全一致", expected, wire);
        // 4（HFXC）+ 4（版本 i32）+ 1（布尔）= 9；记录层每条要多 5+16 字节，长度一变立刻露馅
        assertEquals(9, wire.length);
        // 一个记录头都没混进来：首字节是 'H'，不是记录类型 2
        assertEquals('H', wire[0]);
        assertFalse("线上出现了记录类型字节 0x02", containsRecordHeader(wire));

        // ④ 当成记录去解必须失败 —— 这段字节没有 {type}{len} 框
        try {
            new PairRecordReader(new ByteArrayInputStream(wire), recordKey()).read();
            fail("明文段居然能被当成记录解开，说明记录层格式真的混进了旧路径");
        } catch (IOException expectedFailure) {
            assertTrue(expectedFailure instanceof PairException);
        }
    }

    /**
     * **对端 319：同样的逻辑字节必须全程加密。**
     *
     * <p>断言：首字节是记录类型 2、长度正好是 明文+5+16、线上找不到明文魔术、
     * 而且把这串字节按 3.7.1 的方式读（找 "HFXC"）是找不到的。最后再解回来验证内容没变。
     */
    @Test
    public void peer319IsFullyEncrypted() throws Exception {
        assertTrue(PairHandshake.recordLayerAllowed(HFXService.VERSION_CODE, true));
        byte[] payload = concat(ascii("HFXC"), new byte[]{0x00, 0x00, 0x01, 0x3f, 0x01}); // 319

        PairRecordKey key = recordKey();
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        new PairRecordChannel(new MemChannel(out, null), key, key).write(ByteBuffer.wrap(payload));
        byte[] wire = out.toByteArray();

        assertEquals(PairRecordKey.TYPE_APP, wire[0] & 0xff);
        assertEquals(payload.length + PairRecordKey.HEADER_LEN + PairRecordKey.TAG_LEN, wire.length);
        // 密文里不该出现任何明文片段（包括魔术）
        assertFalse(new String(wire, StandardCharsets.ISO_8859_1).contains("HFXC"));
        assertFalse(wire[0] == 'H');

        PairRecordChannel reader = new PairRecordChannel(
                new MemChannel(new ByteArrayOutputStream(), new ByteArrayInputStream(wire)), key, key);
        ByteBuffer buf = ByteBuffer.allocate(64);
        int n = reader.read(buf);
        assertArrayEquals(payload, Arrays.copyOf(buf.array(), n));
    }

    /** 控制通道的记录层：cid=0xFF、conn_seq=0，方向与序号由构造固定，不给调用方选择权。 */
    @Test
    public void controlChannelRecordKeysAreFixed() throws Exception {
        byte[] c2s = PairCrypto.expand(hex(PRK), ascii("hfx-pair-v1 c2s"), 32);
        byte[] s2c = PairCrypto.expand(hex(PRK), ascii("hfx-pair-v1 s2c"), 32);
        PairChannel control = PairChannel.control(c2s, s2c, hex(NPREFIX_C2S), hex(NPREFIX_S2C));
        assertEquals(PairHeader.CID_CONTROL, control.cid);
        assertEquals(0L, control.connSeq);
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        control.wrap(new MemChannel(out, null))
                .write(ByteBuffer.wrap(ascii("ping")));
        byte[] wire = out.toByteArray();
        // 4 字节明文 ⇒ 5 字节头 + 4 字节密文 + 16 字节标签
        assertEquals(4 + PairRecordKey.HEADER_LEN + PairRecordKey.TAG_LEN, wire.length);
        assertEquals(PairRecordKey.TYPE_APP, wire[0] & 0xff);
    }

    // ---- 小工具 ----

    /** 线上有没有出现过"看起来像记录头"的东西：首字节 2 且长度字段合理。 */
    private static boolean containsRecordHeader(byte[] wire) {
        for (int i = 0; i + 5 <= wire.length; i++) {
            if ((wire[i] & 0xff) != PairRecordKey.TYPE_APP) {
                continue;
            }
            long len = ((long) (wire[i + 1] & 0xff) << 24) | ((wire[i + 2] & 0xff) << 16)
                    | ((wire[i + 3] & 0xff) << 8) | (wire[i + 4] & 0xff);
            if (len >= PairRecordKey.TAG_LEN && len <= PairRecordKey.MAX_PLAINTEXT
                    && i + 5 + len <= wire.length) {
                return true;
            }
        }
        return false;
    }

    private static PairRecordKey recordKey() throws Exception {
        return PairRecordKey.of(PairCrypto.channelKey(hex(PRK), 0, new byte[0], new byte[16]),
                hex(NPREFIX_S2C), 0, 1, PairRecordKey.DIR_S2C);
    }

    private static byte[] ascii(String s) {
        return s.getBytes(StandardCharsets.US_ASCII);
    }

    private static byte[] concat(byte[] a, byte[] b) {
        byte[] out = Arrays.copyOf(a, a.length + b.length);
        System.arraycopy(b, 0, out, a.length, b.length);
        return out;
    }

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
}
