package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

import top.weixiansen574.nio.DataByteChannel;

/**
 * B0 的验收用例：四张表能不能**逐字节**对上电脑侧（src/pairing/message.rs）。
 *
 * <p>全部跑在 JVM 上（不需要真机）：线格式与平台无关，越早钉住越省事。
 */
public class PairWireTest {

    // ---- 测试用的内存通道：DataByteChannel 只依赖 ByteChannel，所以不碰真 socket ----
    private static final class MemChannel implements ByteChannel {
        private final ByteBuffer src;
        private final ByteArrayOutputStream sink = new ByteArrayOutputStream();

        MemChannel(byte[] data) {
            this.src = data == null ? null : ByteBuffer.wrap(data);
        }

        @Override
        public int read(ByteBuffer dst) {
            if (src == null || !src.hasRemaining()) {
                return -1;
            }
            int n = Math.min(dst.remaining(), src.remaining());
            byte[] tmp = new byte[n];
            src.get(tmp);
            dst.put(tmp);
            return n;
        }

        @Override
        public int write(ByteBuffer buf) {
            byte[] tmp = new byte[buf.remaining()];
            buf.get(tmp);
            sink.write(tmp, 0, tmp.length);
            return tmp.length;
        }

        @Override
        public boolean isOpen() {
            return true;
        }

        @Override
        public void close() {
        }

        byte[] written() {
            return sink.toByteArray();
        }
    }

    private static PairWire.Message read(byte[] wire) throws IOException {
        return PairWire.read(new DataByteChannel(new MemChannel(wire)));
    }

    private static byte[] pubKey(int seed) {
        byte[] key = new byte[PairWire.PUBKEY_LEN];
        key[0] = 0x04;
        for (int i = 1; i < key.length; i++) {
            key[i] = (byte) (seed + i);
        }
        return key;
    }

    private static byte[] nonce(int seed) {
        byte[] nonce = new byte[PairWire.NONCE_LEN];
        for (int i = 0; i < nonce.length; i++) {
            nonce[i] = (byte) (seed * 7 + i);
        }
        return nonce;
    }

    private static void patchProto(byte[] wire, int proto) {
        wire[1] = (byte) ((proto >>> 8) & 0xff);
        wire[2] = (byte) (proto & 0xff);
    }

    @Test
    public void helloRoundTripKeepsWireBytes() throws IOException {
        byte[] eph = pubKey(1);
        byte[] stat = pubKey(100);
        byte[] nonce = nonce(3);
        byte[] wire = PairWire.encodeHello(PairWire.FLAG_REQUEST_PAIRING, eph, stat, nonce, "DESKTOP-测试");

        PairWire.Message m = read(wire);
        assertEquals(PairWire.TAG_HELLO, m.tag);
        assertEquals(PairWire.PAIR_PROTO, m.proto);
        assertEquals(PairWire.FLAG_REQUEST_PAIRING, m.flags);
        assertArrayEquals(eph, m.ephPub);
        assertArrayEquals(stat, m.statPub);
        assertArrayEquals(nonce, m.nonce);
        assertEquals("DESKTOP-测试", m.name);
        // IS-7：body 必须是**上线字节**，一个字节都不许差（调用方要拿它算转录 T）。
        assertArrayEquals(Arrays.copyOfRange(wire, 1, wire.length), m.body);
    }

    @Test
    public void helloLayoutOffsetsAreStable() throws IOException {
        byte[] wire = PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(4), "AB");
        assertEquals(1, wire[0]);
        // proto(2) flags(2) eph(65) stat(65) nonce(32) nameLen(2) name(2)
        assertEquals(2 + 2 + 65 + 65 + 32 + 2 + 2, wire.length - 1);
        assertEquals(0x00, wire[1] & 0xff);
        assertEquals(0x01, wire[2] & 0xff);
        // name 的 u16 长度前缀在 body 偏移 4+65+65+32 = 166（wire 偏移 167）
        assertEquals(0x00, wire[167] & 0xff);
        assertEquals(0x02, wire[168] & 0xff);
        assertEquals('A', wire[169]);
        assertEquals('B', wire[170]);
    }

    @Test
    public void replyRoundTripCarriesErr() throws IOException {
        byte[] wire = PairWire.encodeReply(0, pubKey(5), pubKey(6), nonce(7), "Pixel", 0);
        PairWire.Message m = read(wire);
        assertEquals(PairWire.TAG_REPLY, m.tag);
        assertEquals(0, m.err);
        assertEquals("Pixel", m.name);
        assertArrayEquals(Arrays.copyOfRange(wire, 1, wire.length), m.body);

        byte[] busy = PairWire.encodeReply(0, pubKey(5), pubKey(6), nonce(7), "Pixel", PairWire.PE_TOO_MANY_ATTEMPTS);
        assertEquals(PairWire.PE_TOO_MANY_ATTEMPTS, read(busy).err);
    }

    @Test
    public void confirmRoundTrip() throws IOException {
        byte[] sig = new byte[71];
        for (int i = 0; i < sig.length; i++) {
            sig[i] = (byte) (i + 1);
        }
        byte[] wire = PairWire.encodeConfirm(sig, PairWire.ERR_NONE);
        PairWire.Message m = read(wire);
        assertEquals(PairWire.TAG_CONFIRM, m.tag);
        assertArrayEquals(sig, m.sig);
        assertEquals(0, m.err);
        assertArrayEquals(Arrays.copyOfRange(wire, 1, wire.length), m.body);
    }

    @Test
    public void signatureLengthIsBoundedBothWays() throws IOException {
        // 写端：超长签名不许发出去（发出去只会变成对端的「配对失败」）
        try {
            PairWire.encodeConfirm(new byte[PairWire.SIG_MAX + 1], 0);
            fail("写端没有拦住超长签名");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
        // 读端：声明 81 字节必须拒绝，而且是在读之前就拒绝
        byte[] declared = new byte[]{PairWire.TAG_CONFIRM, 0x00, (byte) (PairWire.SIG_MAX + 1)};
        try {
            read(declared);
            fail("读端没有拦住超长签名");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
        // 声明 0 字节同样拒绝（空 DER 签名只可能是构造出来的）
        try {
            read(new byte[]{PairWire.TAG_CONFIRM, 0x00, 0x00});
            fail("读端没有拦住空签名");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
    }

    @Test
    public void nameLengthIsBounded() throws IOException {
        char[] big = new char[PairWire.NAME_MAX + 1];
        Arrays.fill(big, 'a');
        try {
            PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(3), new String(big));
            fail("写端没有拦住超长名字");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
        // 正好 200 字节可以发
        char[] exact = new char[PairWire.NAME_MAX];
        Arrays.fill(exact, 'b');
        byte[] wire = PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(3), new String(exact));
        assertEquals(PairWire.NAME_MAX, read(wire).name.length());
    }

    @Test
    public void oversizedNameIsRejectedBeforeReading() throws IOException {
        // 造一个「名字长度声明 65535，但后面一个字节都没有」的 HELLO。
        // 若实现是「按声明长度读满再检查」，这里会抛 EOFException；
        // 正确的实现先比较上界，所以必须抛 PE_BAD_RECORD —— 这条用例专门区分这两种写法。
        byte[] wire = PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(3), "x");
        byte[] truncated = Arrays.copyOf(wire, wire.length - 1);
        truncated[167] = (byte) 0xff;
        truncated[168] = (byte) 0xff;
        try {
            read(truncated);
            fail("声明 65535 字节的名字没有被拒绝");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
    }

    @Test
    public void unknownTagIsRejected() {
        try {
            read(new byte[]{0x09, 0x00, 0x01});
            fail("未知 tag 被接受了");
        } catch (IOException e) {
            assertTrue(e instanceof PairException);
            assertEquals(PairWire.PE_BAD_RECORD, ((PairException) e).code());
        }
    }

    @Test
    public void protoMismatchIsVersionError() throws IOException {
        byte[] wire = PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(3), "x");
        patchProto(wire, 2);
        try {
            read(wire);
            fail("配对消息版本不一致没有被拒绝");
        } catch (PairException e) {
            // 用 PE_VERSION 而不是 BAD_RECORD：文案是「两端都要升级」，不是「被篡改」。
            assertEquals(PairWire.PE_VERSION, e.code());
        }
    }

    @Test
    public void abortIsExactlyTwoBytes() throws IOException {
        byte[] wire = PairWire.encodeAbort(PairWire.PE_UNKNOWN_DEVICE);
        assertArrayEquals(new byte[]{0x04, 0x04}, wire);
        PairWire.Message m = read(wire);
        assertEquals(PairWire.TAG_ABORT, m.tag);
        assertEquals(PairWire.PE_UNKNOWN_DEVICE, m.err);
        assertNull(m.body);
        assertTrue(m.isAbort());
        assertEquals("PAIR_ABORT", m.kind());
    }

    @Test
    public void pubKeyMustBeUncompressedPoint() throws IOException {
        byte[] wire = PairWire.encodeHello(0, pubKey(1), pubKey(2), nonce(3), "x");
        // 布局：tag(0) proto(1,2) flags(3,4) ephPub(5..69) —— 首字节在 5，不是 4
        wire[5] = 0x03; // 压缩点标记：不是本协议约定的未压缩点
        try {
            read(wire);
            fail("压缩点公钥被接受了");
        } catch (PairException e) {
            assertEquals(PairWire.PE_BAD_RECORD, e.code());
        }
    }

    @Test
    public void truncatedConfirmIsIoErrorNotSilence() throws IOException {
        byte[] wire = new byte[]{PairWire.TAG_CONFIRM, 0x00, 0x46, 0x30, 0x44};
        try {
            read(wire);
            fail("半截签名被当成了完整消息");
        } catch (IOException expected) {
            // 断流就是断流：既不许静默接受，也不许当成协议错误（那会误导排查方向）。
            assertTrue(!(expected instanceof PairException));
        }
    }
}
