package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

/**
 * 记录层（AES-256-GCM）的字节级用例：附录 A.5/A.6 的 KAT 是裁判。
 *
 * <p>这里的断言全部落在"线上到底是哪几个字节"上，而不是"能不能加解密"。
 * 理由很实际：加解密两边各写一遍也能自洽，但真机上两端对 AAD 或 nonce 的理解差一个字段时，
 * 表现是"通道建起来了、第一条记录解不开"，从日志完全看不出差在哪。KAT 能让这种偏差当场红。
 */
public class PairRecordTest {

    private static final String PRK = "662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c";
    private static final String CSALT = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
    private static final String CHANNEL_KEY =
            "ff51c5b3a3be350b604b536bc3d3cf3094e2586cc8222c624184a394783e7bc0";
    private static final String NPREFIX_C2S = "f8d52559";
    private static final String NPREFIX_S2C = "7c6ac1ce";
    /** 附录 A.6：一条记录的完整线上字节。 */
    private static final String KAT_RECORD = "02"
            + "0000001e"
            + "66347903c3dbf49e3d2c3b00cdbc78c759fb90216af4138a1f3718deb96a";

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

    @Test
    public void encryptedChannelPreservesPeerAddressWithoutExposingSocket() throws Exception {
        java.net.InetSocketAddress loopback = new java.net.InetSocketAddress("127.0.0.1", 0);
        try (java.nio.channels.ServerSocketChannel listener = java.nio.channels.ServerSocketChannel.open()) {
            listener.bind(loopback);
            try (java.nio.channels.SocketChannel client = java.nio.channels.SocketChannel.open(listener.getLocalAddress());
                 java.nio.channels.SocketChannel server = listener.accept()) {
                PairRecordKey key = PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 5, 1, PairRecordKey.DIR_C2S);
                top.weixiansen574.nio.DataByteChannel encrypted = new top.weixiansen574.nio.DataByteChannel(
                        new PairRecordChannel(server, key, key));
                assertTrue(encrypted.hasRecordLayer());
                assertEquals(client.getLocalAddress(), encrypted.getRemoteAddress());
                assertEquals(null, encrypted.getSocketChannel());
            }
        }
    }

    /** 附录 A.5：通道密钥与 kcommit 必须与电脑侧逐字节相同。 */
    @Test
    public void appendixA5ChannelKeyAndKcommit() throws Exception {
        byte[] prk = hex(PRK);
        byte[] name = "wlan0#2".getBytes("US-ASCII");
        assertEquals("97fef8c0297d8e72", hexOf(PairCrypto.kcommit(prk, 5, name)));
        assertEquals(CHANNEL_KEY, hexOf(PairCrypto.channelKey(prk, 5, name, hex(CSALT))));
    }

    /** 通道密钥必须随 csalt 变：不变就意味着"重建后同密钥 + 计数器归零"= nonce 复用（IS-5）。 */
    @Test
    public void channelKeyChangesWithSalt() throws Exception {
        byte[] prk = hex(PRK);
        byte[] name = "wlan0#2".getBytes("US-ASCII");
        byte[] a = PairCrypto.channelKey(prk, 5, name, hex(CSALT));
        byte[] other = hex(CSALT);
        other[15] ^= 1;
        byte[] b = PairCrypto.channelKey(prk, 5, name, other);
        assertNotEquals(hexOf(a), hexOf(b));
    }

    /** 通道号越界：0xFF 是控制通道，不许当传输通道派生密钥。 */
    @Test
    public void channelKeyRejectsControlCid() {
        try {
            PairCrypto.channelKey(hex(PRK), PairHeader.CID_CONTROL,
                    "x".getBytes(StandardCharsets.US_ASCII), hex(CSALT));
            fail("0xFF 必须被拒");
        } catch (Exception expected) {
            assertTrue(expected instanceof PairException);
        }
    }

    /** 附录 A.6：一条记录（写端）的线上字节必须逐字节等于文档。 */
    @Test
    public void appendixA6RecordBytes() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordWriter writer = new PairRecordWriter(out, c2sKey());
        writer.write("HFX-RECORD-KAT".getBytes(StandardCharsets.US_ASCII));
        assertEquals(KAT_RECORD, hexOf(out.toByteArray()));
        assertEquals(1, writer.recordsSent());
        // 5 字节头 + 14 字节明文 + 16 字节标签
        assertEquals(35, out.size());
    }

    /** AAD 就是那 11 个字节：改动其中任何一个都必须让解密失败（KAT 的另一半）。 */
    @Test
    public void aadIsElevenBytesWithConnSeq() throws Exception {
        PairRecordKey key = c2sKey();
        assertEquals("020000001e050000000100", hexOf(key.aad(30)));
        assertEquals(PairRecordKey.AAD_LEN, key.aad(30).length);
        // conn_seq 在 AAD 里：换一个序号就是换一份 AAD，密文不变、标签必变
        PairRecordKey otherSeq = PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 5, 2,
                PairRecordKey.DIR_C2S);
        assertNotEquals(hexOf(key.aad(30)), hexOf(otherSeq.aad(30)));
        // 方向同理（0=c2s / 1=s2c 是 AAD 的最后一个字节）
        PairRecordKey otherDir = PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 5, 1,
                PairRecordKey.DIR_S2C);
        assertEquals(0x00, key.aad(30)[10]);
        assertEquals(0x01, otherDir.aad(30)[10]);
    }

    /** nonce = 前缀(4) ‖ 计数器(u64 大端)，与 A.6 的 f8d525590000000000000001 一致。 */
    @Test
    public void nonceLayout() throws Exception {
        assertEquals("f8d525590000000000000001", hexOf(c2sKey().nonce(1)));
        assertEquals("f8d5255900000000000000ff", hexOf(c2sKey().nonce(0xff)));
        assertEquals("f8d52559ffffffffffffffff", hexOf(c2sKey().nonce(-1L)));
    }

    /** 往返：一段明文写进去、读回来必须一模一样（含多段写入的拼接）。 */
    @Test
    public void roundTripMultipleWrites() throws Exception {
        byte[] a = "hello 中文 ".getBytes(StandardCharsets.UTF_8);
        byte[] b = new byte[]{0, 1, 2, (byte) 0xff};
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordWriter writer = new PairRecordWriter(out, c2sKey());
        writer.write(a, 0, a.length);
        writer.write(b, 0, b.length);

        assertEquals(2, writer.recordsSent());
        PairRecordReader reader = new PairRecordReader(new ByteArrayInputStream(out.toByteArray()), c2sKey());
        byte[] got = new byte[a.length + b.length];
        reader.readFully(got, 0, got.length);
        assertArrayEquals(concat(a, b), got);
        assertEquals(-1, reader.read());
        assertEquals(2, reader.recordsRead());
    }

    /**
     * 一次 write = 一条记录（不做缓冲）。
     *
     * <p>这条守的是"死锁"的那条约束：既有代码大量地方写完不 flush，靠的就是
     * "每次 write 都立刻把字节推上线"。哪天有人为了省几条记录改成缓冲，
     * 对端会在"等这几个字节才能继续"的地方永久卡住。
     */
    @Test
    public void oneRecordPerWrite() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordWriter writer = new PairRecordWriter(out, c2sKey());
        // 一个 1 MiB 块在发送侧就是 9 次写（8 个小字段 + 数据），即 9 条记录
        for (int i = 0; i < 9; i++) {
            writer.write(new byte[]{(byte) i});
        }
        assertEquals(9, writer.recordsSent());
        assertEquals(9 * (PairRecordKey.HEADER_LEN + 1 + PairRecordKey.TAG_LEN), out.size());
    }

    /** 空写不产出记录：对端会把 len < 16 当坏帧，等于凭空造一个错误。 */
    @Test
    public void emptyWriteEmitsNothing() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordWriter writer = new PairRecordWriter(out, c2sKey());
        writer.write(new byte[0], 0, 0);
        assertEquals(0, writer.recordsSent());
        assertEquals(0, out.size());
    }

    /** 计数器在变：两条相同明文的记录密文必须不同（相同就是 nonce 复用了）。 */
    @Test
    public void counterChangesCiphertext() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PairRecordWriter writer = new PairRecordWriter(out, c2sKey());
        writer.write("same plaintext".getBytes(StandardCharsets.US_ASCII));
        writer.write("same plaintext".getBytes(StandardCharsets.US_ASCII));
        byte[] wire = out.toByteArray();
        int first = PairRecordKey.HEADER_LEN;
        int firstEnd = first + 14 + PairRecordKey.TAG_LEN;
        byte[] a = Arrays.copyOfRange(wire, first, firstEnd);
        byte[] b = Arrays.copyOfRange(wire, firstEnd + PairRecordKey.HEADER_LEN,
                firstEnd + PairRecordKey.HEADER_LEN + 14 + PairRecordKey.TAG_LEN);
        assertNotEquals(hexOf(a), hexOf(b));
    }

    /** 改密文任何一个 bit ⇒ 解密失败（GCM 的本职）。 */
    @Test
    public void tamperedCiphertextIsRejected() throws Exception {
        byte[] wire = katRecord();
        wire[PairRecordKey.HEADER_LEN + 3] ^= 1;
        expectDecryptFailure(wire);
    }

    /** 改标签 ⇒ 解密失败。 */
    @Test
    public void tamperedTagIsRejected() throws Exception {
        byte[] wire = katRecord();
        wire[wire.length - 1] ^= 1;
        expectDecryptFailure(wire);
    }

    /** 改记录头的长度字段 ⇒ 要么解不开，要么读不满；都不能"成功"。 */
    @Test
    public void tamperedLengthIsRejected() throws Exception {
        byte[] wire = katRecord();
        wire[4] = 0x1f; // 30 -> 31
        PairRecordKey key = c2sKey();
        try {
            PairRecordReader reader = new PairRecordReader(new ByteArrayInputStream(wire), key);
            byte[] sink = new byte[64];
            reader.read(sink, 0, sink.length);
            fail("长度被改了居然还能读出来");
        } catch (IOException expected) {
            // EOF（只剩 30 字节可读）或 AEAD 失败，两种都算被拒
        }
    }

    /** 未知记录类型 ⇒ 判坏（本版只定义 2）。 */
    @Test
    public void unknownRecordTypeIsRejected() throws Exception {
        byte[] wire = katRecord();
        wire[0] = 3;
        expectDecryptFailure(wire);
    }

    /** 声明长度超上限 ⇒ 在读之前就判坏（绝不按对端声明的长度分配内存）。 */
    @Test
    public void oversizedLengthIsRejectedBeforeAllocating() throws Exception {
        byte[] wire = katRecord();
        wire[1] = 0x7f;
        wire[2] = (byte) 0xff;
        wire[3] = (byte) 0xff;
        wire[4] = (byte) 0xff;
        try {
            new PairRecordReader(new ByteArrayInputStream(wire), c2sKey()).read();
            fail("超长记录必须被拒");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 长度小于标签长度 ⇒ 判坏（连 tag 都不够）。 */
    @Test
    public void tooShortLengthIsRejected() throws Exception {
        byte[] wire = katRecord();
        wire[4] = 15;
        try {
            new PairRecordReader(new ByteArrayInputStream(wire), c2sKey()).read();
            fail("len=15 必须被拒");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 半条记录 EOF 要报错；干净 EOF 要返回 -1（否则"对方正常断开"会被当成协议错误）。 */
    @Test
    public void truncationVsCleanEof() throws Exception {
        byte[] wire = katRecord();
        PairRecordReader clean = new PairRecordReader(new ByteArrayInputStream(new byte[0]), c2sKey());
        assertEquals(-1, clean.read());

        byte[] half = Arrays.copyOf(wire, wire.length - 5);
        PairRecordReader reader = new PairRecordReader(new ByteArrayInputStream(half), c2sKey());
        try {
            reader.read();
            fail("半条记录必须抛错");
        } catch (EOFException expected) {
            // ok
        }
    }

    /** 拿另一条通道的密钥解这一条的记录 ⇒ 必须失败（cid 也进 AAD，双重挡）。 */
    @Test
    public void crossChannelReplayIsRejected() throws Exception {
        byte[] wire = katRecord();
        PairRecordKey other = PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 6, 1,
                PairRecordKey.DIR_C2S);
        try {
            new PairRecordReader(new ByteArrayInputStream(wire), other).read();
            fail("换了 cid 居然还能解开");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 反方向（dir 1）解同一条记录 ⇒ 必须失败：AAD 的最后一个字节就是方向。 */
    @Test
    public void crossDirectionReplayIsRejected() throws Exception {
        byte[] wire = katRecord();
        PairRecordKey reverse = PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_S2C), 5, 1,
                PairRecordKey.DIR_S2C);
        try {
            new PairRecordReader(new ByteArrayInputStream(wire), reverse).read();
            fail("反方向居然还能解开");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 上界恰好等于 1 MiB + 16 时允许；多 1 字节当场判错（不许截断）。 */
    @Test
    public void maxPlaintextBoundary() throws Exception {
        PairRecordKey key = c2sKey();
        byte[] max = new byte[PairRecordKey.MAX_PLAINTEXT];
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        new PairRecordWriter(out, key).write(max, 0, max.length);
        assertTrue(out.size() > PairRecordKey.MAX_PLAINTEXT);

        byte[] tooBig = new byte[PairRecordKey.MAX_PLAINTEXT + 1];
        try {
            new PairRecordWriter(new ByteArrayOutputStream(), key).write(tooBig, 0, tooBig.length);
            fail("超过上限必须判错");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
    }

    /** 密钥长度不对：构造侧拒绝（不是"跑起来才发现"）。 */
    @Test
    public void wrongKeyOrPrefixLengthIsRejected() {
        try {
            PairRecordKey.of(new byte[31], hex(NPREFIX_C2S), 1, 1, PairRecordKey.DIR_C2S);
            fail("31 字节密钥必须被拒");
        } catch (PairException expected) {
            // ok
        }
        try {
            PairRecordKey.of(hex(CHANNEL_KEY), new byte[3], 1, 1, PairRecordKey.DIR_C2S);
            fail("3 字节前缀必须被拒");
        } catch (PairException expected) {
            // ok
        }
        try {
            PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 1, 1, 2);
            fail("方向 2 必须被拒");
        } catch (PairException expected) {
            // ok
        }
    }

    // ---- 小工具 ----

    private static PairRecordKey c2sKey() throws Exception {
        return PairRecordKey.of(hex(CHANNEL_KEY), hex(NPREFIX_C2S), 5, 1, PairRecordKey.DIR_C2S);
    }

    private static byte[] katRecord() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        new PairRecordWriter(out, c2sKey()).write("HFX-RECORD-KAT".getBytes(StandardCharsets.US_ASCII));
        return out.toByteArray();
    }

    private static void expectDecryptFailure(byte[] wire) {
        PairRecordKey key;
        try {
            key = c2sKey();
        } catch (Exception e) {
            throw new AssertionError(e);
        }
        try {
            PairRecordReader reader = new PairRecordReader(new ByteArrayInputStream(wire), key);
            reader.read();
            fail("被篡改的记录居然还能读出来");
        } catch (IOException expected) {
            assertTrue("应当报 PE_BAD_RECORD/EOF，实际 " + expected, expected instanceof PairException
                    || expected instanceof EOFException);
        }
    }

    private static byte[] concat(byte[] a, byte[] b) {
        byte[] out = Arrays.copyOf(a, a.length + b.length);
        System.arraycopy(b, 0, out, a.length, b.length);
        return out;
    }
}
