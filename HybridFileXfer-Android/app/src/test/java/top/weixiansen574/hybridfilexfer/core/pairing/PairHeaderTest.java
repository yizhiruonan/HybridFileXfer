package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.util.Arrays;

/**
 * HFXT 报头（33 字节）的字节级用例。
 *
 * <p>这根线是"手机能不能认出加密通道"的唯一依据，所以断言全部落在**字节**上：
 * 与电脑侧 {@code src/pairing/bind.rs} 的 KAT 逐字节对齐（同一串 hex），不是"差不多就行"。
 *
 * <p>第二个重点是**该拒的都拒**：cid=0xFF、conn_seq=0、短包、错魔术。这几种里任何一种
 * 被放过，症状都不是"报错"，而是"两端各自按自己的理解解析同一串字节"，然后永远对不上。
 */
public class PairHeaderTest {

    /** 附录 A.4 的 prk、A.5 的 kcommit 输入（cid=5、name="wlan0#2"、固定盐）。 */
    private static final String KAT_PRK = "662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c";
    private static final String KAT_SALT = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
    private static final String KAT_KCOMMIT = "97fef8c0297d8e72";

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

    private static PairHeader katHeader() throws Exception {
        return new PairHeader(5, hex(KAT_KCOMMIT), hex(KAT_SALT), 1);
    }

    /**
     * 33 字节必须逐字节等于电脑侧同一串 hex（bind.rs 的 hfxt_bytes_match_the_spec）。
     *
     * <p>这里还顺带证明了 kcommit 是**派生**出来的而不是随手填的：先用 prk 派生，
     * 再拼报头，再和 hex 比 —— 派生公式（info 的字段顺序、u16 大端名字长度）错一位，
     * 这条立刻红。
     */
    @Test
    public void hfxtBytesMatchTheSpec() throws Exception {
        byte[] kcommit = PairCrypto.kcommit(hex(KAT_PRK), 5, "wlan0#2".getBytes("US-ASCII"));
        PairHeader header = new PairHeader(5, kcommit, hex(KAT_SALT), 1);
        assertEquals("4846585405" + KAT_KCOMMIT + KAT_SALT + "00000001", hexOf(header.encode()));
        assertEquals(PairHeader.LEN, header.encode().length);
        assertEquals("HFXT", PairHeader.magicText(Arrays.copyOf(header.encode(), 4)));
    }

    /** 编解码往返：cid / kcommit / csalt / conn_seq 一个都不能丢。 */
    @Test
    public void encodeDecodeRoundTrip() throws Exception {
        PairHeader header = katHeader();
        PairHeader parsed = PairHeader.parse(header.encode());
        assertEquals(header.cid, parsed.cid);
        assertEquals(header.connSeq, parsed.connSeq);
        assertArrayEquals(header.kcommit, parsed.kcommit);
        assertArrayEquals(header.csalt, parsed.csalt);
    }

    /** 从偏移处解析（分类器给的缓冲里报头不一定从 0 开始）。 */
    @Test
    public void parseAtOffset() throws Exception {
        byte[] raw = katHeader().encode();
        byte[] withPrefix = new byte[raw.length + 3];
        System.arraycopy(raw, 0, withPrefix, 3, raw.length);
        assertEquals(5, PairHeader.parse(withPrefix, 3).cid);
    }

    /** 魔术错一个字节就必须拒：这是"这不是 HFXT"的唯一判据。 */
    @Test
    public void wrongMagicIsRejected() {
        byte[] raw = katHeaderSafe();
        raw[0] = 'X';
        expectBadRecord(raw);
    }

    /** cid = 0xFF 保留给控制通道，传输通道报头里出现它只可能是拼包。 */
    @Test
    public void controlCidIsRejectedInHeader() {
        byte[] raw = katHeaderSafe();
        raw[PairHeader.OFF_CID] = (byte) 0xFF;
        expectBadRecord(raw);
    }

    /** 构造侧也不许产出 0xFF（不能指望对面替我们拦）。 */
    @Test
    public void constructionRejectsControlCid() {
        try {
            new PairHeader(PairHeader.CID_CONTROL, new byte[PairHeader.KCOMMIT_LEN],
                    new byte[PairHeader.CSALT_LEN], 1);
            fail("0xFF 必须被拒");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 254 是最后一个合法通道号（0..254 共 255 条通道）。 */
    @Test
    public void cid254IsAccepted() throws Exception {
        PairHeader header = new PairHeader(PairHeader.CID_MAX, new byte[PairHeader.KCOMMIT_LEN],
                new byte[PairHeader.CSALT_LEN], 7);
        assertEquals(254, PairHeader.parse(header.encode()).cid);
    }

    /** conn_seq = 0 必须拒：序号从 1 起，0 会与"控制通道恒为 0"撞车。 */
    @Test
    public void zeroConnSeqIsRejected() {
        byte[] raw = katHeaderSafe();
        raw[PairHeader.OFF_CONN_SEQ] = 0;
        raw[PairHeader.OFF_CONN_SEQ + 1] = 0;
        raw[PairHeader.OFF_CONN_SEQ + 2] = 0;
        raw[PairHeader.OFF_CONN_SEQ + 3] = 0;
        expectBadRecord(raw);
    }

    /** conn_seq 是 u32 大端：0x01020304 必须原样回来（字节序错了两端永远对不上）。 */
    @Test
    public void connSeqIsBigEndianU32() throws Exception {
        byte[] raw = katHeaderSafe();
        raw[PairHeader.OFF_CONN_SEQ] = 0x01;
        raw[PairHeader.OFF_CONN_SEQ + 1] = 0x02;
        raw[PairHeader.OFF_CONN_SEQ + 2] = 0x03;
        raw[PairHeader.OFF_CONN_SEQ + 3] = 0x04;
        assertEquals(0x01020304L, PairHeader.parse(raw).connSeq);
        // 负数/溢出都不该出现：最大值 0xFFFFFFFF 必须能解析。
        Arrays.fill(raw, PairHeader.OFF_CONN_SEQ, PairHeader.LEN, (byte) 0xFF);
        assertEquals(0xFFFFFFFFL, PairHeader.parse(raw).connSeq);
    }

    /** 33 字节没读满就解析：一律判坏包（绝不做"部分解析"）。 */
    @Test
    public void truncatedHeaderIsRejected() {
        byte[] raw = katHeaderSafe();
        expectBadRecord(Arrays.copyOf(raw, PairHeader.LEN - 1));
        expectBadRecord(new byte[0]);
    }

    /** kcommit / csalt 长度不对：构造侧就拒（少 1 字节会让派生出的密钥整体偏移）。 */
    @Test
    public void wrongFieldLengthsAreRejected() {
        try {
            new PairHeader(1, new byte[7], new byte[16], 1);
            fail("kcommit 长度 7 必须被拒");
        } catch (PairException expected) {
            // ok
        }
        try {
            new PairHeader(1, new byte[8], new byte[15], 1);
            fail("csalt 长度 15 必须被拒");
        } catch (PairException expected) {
            // ok
        }
    }

    /**
     * 分类判据表（accept 线程用的就是它）。
     *
     * <p>这张表是这次改动里最容易回归的地方：HFXT 必须"继续读到 33 字节"，
     * 而不是像以前那样"前 4 字节不是 HFXC 就关"。
     */
    @Test
    public void classifierTable() throws Exception {
        byte[] hfxt = katHeaderSafe();
        byte[] hfxc = PairHeader.controlMagic();
        byte[] junk = {'A', 'B', 'C', 'D'};

        assertEquals(PairHeader.VERDICT_SILENT, PairHeader.classify(new byte[0], 0, true));
        assertEquals(PairHeader.VERDICT_CONTROL, PairHeader.classify(hfxc, 4, true));
        assertEquals(PairHeader.VERDICT_CONTROL, PairHeader.classify(hfxc, 4, false));
        // 半截 HFXC（1~3 字节）：判坏，但要能区分于"没说话"
        assertEquals(PairHeader.VERDICT_INVALID, PairHeader.classify(hfxc, 3, true));
        assertEquals(PairHeader.VERDICT_HFXT_PARTIAL, PairHeader.classify(hfxt, 4, true));
        assertEquals(PairHeader.VERDICT_HFXT_PARTIAL, PairHeader.classify(hfxt, 32, true));
        assertEquals(PairHeader.VERDICT_TRANSFER_BOUND, PairHeader.classify(hfxt, 33, true));
        // 没人等加密通道时（配对关着），HFXT 与乱码同等对待 —— 这就是 3.7.1 的兼容点
        assertEquals(PairHeader.VERDICT_INVALID, PairHeader.classify(hfxt, 33, false));
        assertEquals(PairHeader.VERDICT_INVALID, PairHeader.classify(junk, 4, true));
        // 超过 33 字节的"HFXT"只可能是拼包
        assertEquals(PairHeader.VERDICT_INVALID, PairHeader.classify(Arrays.copyOf(hfxt, 40), 40, true));
    }

    /** 日志里绝不能出现盐（盐是密钥材料的一部分，日志会被贴进 issue）。 */
    @Test
    public void toStringNeverLeaksTheSalt() throws Exception {
        String text = katHeader().toString();
        assertFalse("日志出现了盐：" + text, text.contains(KAT_SALT));
        assertTrue(text.contains("cid=5"));
        assertTrue(text.contains("connSeq=1"));
    }

    /** isHfxt / isControl 只在前 4 字节相等时成立。 */
    @Test
    public void magicPredicates() {
        byte[] hfxt = {'H', 'F', 'X', 'T'};
        byte[] hfxc = {'H', 'F', 'X', 'C'};
        assertTrue(PairHeader.isHfxt(hfxt, 4));
        assertFalse(PairHeader.isHfxt(hfxc, 4));
        assertTrue(PairHeader.isControl(hfxc, 4));
        assertFalse(PairHeader.isControl(hfxt, 4));
        // 字节数不够时一律 false（越界读会直接炸在 accept 线程里）
        assertFalse(PairHeader.isHfxt(hfxt, 3));
        assertFalse(PairHeader.isControl(hfxc, 3));
    }

    private static byte[] katHeaderSafe() {
        try {
            return katHeader().encode();
        } catch (Exception e) {
            throw new AssertionError(e);
        }
    }

    private static void expectBadRecord(byte[] raw) {
        try {
            PairHeader.parse(raw);
            fail("这份报头必须被拒：" + hexOf(raw));
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }
}
