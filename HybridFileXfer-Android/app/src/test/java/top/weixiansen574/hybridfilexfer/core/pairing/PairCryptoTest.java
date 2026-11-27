package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.security.KeyPair;
import java.util.Arrays;

/**
 * B1 的验收用例：全部用**电脑侧附录 A 的向量**当裁判。
 *
 * <p>这些向量不是我们编出来的数字，而是 Rust 侧同一套 KAT 的输入输出 —— 两端算出来必须
 * 一字不差，否则真机上表现为「配对码对得上，但签名验不过」这种最费时间的故障。
 */
public class PairCryptoTest {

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

    /** RFC 5869 附录 A.1（case 1）：HKDF 手写实现必须与 RFC 一致。 */
    @Test
    public void rfc5869Case1() throws Exception {
        byte[] ikm = hex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        byte[] salt = hex("000102030405060708090a0b0c");
        byte[] info = hex("f0f1f2f3f4f5f6f7f8f9");

        byte[] prk = PairCrypto.extract(salt, ikm);
        assertEquals("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5", hexOf(prk));

        byte[] okm = PairCrypto.expand(prk, info, 42);
        assertEquals("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
                + "34007208d5b887185865", hexOf(okm));
    }

    /** 附录 A.4 前半：转录 T（用 A.2 的两条 body）。 */
    @Test
    public void appendixA4Transcript() throws Exception {
        byte[] hello = hex(HELLO_BODY);
        byte[] reply = hex(REPLY_BODY);
        assertEquals("7eb2728b1736789435516a64f91a4833ca341ca0aeb6385164e02a4f6144fb18",
                hexOf(PairCrypto.transcript(hello, reply)));
    }

    /** 附录 A.4 后半：整棵密钥树 + 6 位配对码。 */
    @Test
    public void appendixA4KeyTree() throws Exception {
        byte[] z = hex(Z);
        byte[] t = PairCrypto.transcript(hex(HELLO_BODY), hex(REPLY_BODY));
        PairCrypto.Keys keys = PairCrypto.derive(z, t);

        assertEquals("662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c", hexOf(keys.prk));
        assertEquals("82695b4745cb5e4562aefe4e6c7c5717c3c068ce5d74486cdc42d10c0bdf482c", hexOf(keys.master));
        assertEquals("2285cb3287f57fc2783c008cd5ac1b68d5d3ff8575483b2ff52a80e16af5d56f", hexOf(keys.c2s));
        assertEquals("59a6f10489e0bdca4bb20572ef4a612ce8eb43acb1d557e5efea11d10fbe1e42", hexOf(keys.s2c));
        assertEquals("f8d52559", hexOf(keys.nprefixC2s));
        assertEquals("7c6ac1ce", hexOf(keys.nprefixS2c));
        // 六位码：30201 必须补零成 030201，否则用户在手机上核对时会输错
        assertEquals("030201", keys.sasCode);
    }

    /** SAS 永远 6 个字符（前导零是关键：丢了零用户会照着输错）。 */
    @Test
    public void sasIsAlwaysSixCharacters() throws Exception {
        // 用若干不同的 prk 覆盖不同的模值，检查补零逻辑
        for (int i = 0; i < 40; i++) {
            byte[] prk = new byte[32];
            Arrays.fill(prk, (byte) i);
            String code = PairCrypto.sasCode(prk);
            assertEquals(6, code.length());
            for (int j = 0; j < code.length(); j++) {
                if (code.charAt(j) < '0' || code.charAt(j) > '9') {
                    fail("配对码里出现了非数字：" + code);
                }
            }
        }
    }

    /** ECDH：双方算出同一个 Z（X 坐标，32 字节）。 */
    @Test
    public void ecdhAgreesBothWays() throws Exception {
        KeyPair a = PairCrypto.generateEphemeral();
        KeyPair b = PairCrypto.generateEphemeral();
        byte[] za = PairCrypto.agree(a.getPrivate(), PairCrypto.rawPublic(b.getPublic()));
        byte[] zb = PairCrypto.agree(b.getPrivate(), PairCrypto.rawPublic(a.getPublic()));
        assertEquals(PairCrypto.SECRET_LEN, za.length);
        assertArrayEquals(za, zb);
    }

    /** 65 字节未压缩点往返：导出 → 解析 → 第三方用任一侧都能算出同一个 Z。 */
    @Test
    public void rawPublicRoundTrip() throws Exception {
        KeyPair eph = PairCrypto.generateEphemeral();
        KeyPair peer = PairCrypto.generateEphemeral();
        byte[] raw = PairCrypto.rawPublic(eph.getPublic());
        assertEquals(PairWire.PUBKEY_LEN, raw.length);
        assertEquals(0x04, raw[0] & 0xff);

        byte[] viaRaw = PairCrypto.agree(peer.getPrivate(), raw);
        byte[] viaObj = PairCrypto.agree(peer.getPrivate(), PairCrypto.rawPublic(eph.getPublic()));
        assertArrayEquals(viaRaw, viaObj);
    }

    /** 压缩点标记必须拒：协议只约定未压缩点，混进来会让两边的坐标解析对不上。 */
    @Test
    public void rejectsCompressedPoint() {
        byte[] raw = new byte[PairWire.PUBKEY_LEN];
        raw[0] = 0x02;
        try {
            PairCrypto.parsePublic(raw);
            fail("压缩点公钥被接受了");
        } catch (Exception e) {
            assertEquals("公钥不是未压缩点（首字节 2）", e.getMessage());
        }
    }

    /** HKDF 长度守卫：0 和超过 RFC 上限都必须报错，不许静默截断。 */
    @Test
    public void expandRejectsBadLength() throws Exception {
        byte[] prk = new byte[32];
        try {
            PairCrypto.expand(prk, new byte[]{'x'}, 0);
            fail("长度 0 被接受了");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
        try {
            PairCrypto.expand(prk, new byte[]{'x'}, 255 * 32 + 1);
            fail("超 RFC 上限被接受了");
        } catch (PairException expected) {
            assertEquals(PairWire.PE_BAD_RECORD, expected.code());
        }
        assertEquals(255 * 32, PairCrypto.expand(prk, new byte[]{'x'}, 255 * 32).length);
    }

    // ---- 附录 A.4 的输入（与电脑侧 kdf.rs 同一个向量） ----
    private static final String Z =
            "917c981549c1437dbf0829d995bba52f96b8064157355738ac77e737ebc2a17f";
    private static final String HELLO_BODY =
            "00010001 0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6"
            + " 7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"
            + " 0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6"
            + " 7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"
            + " 000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            + " 000c4445534b544f502d54455354";
    private static final String REPLY_BODY =
            "00010001 045bdde352eaedf5dcdd22590c240d01598cc41349abe432f5932c9ca0b311f3e6"
            + " dc795473b51e84937a465d56d8763e6c5a5d5b334e56cf81db9f46178bb67e54"
            + " 045bdde352eaedf5dcdd22590c240d01598cc41349abe432f5932c9ca0b311f3e6"
            + " dc795473b51e84937a465d56d8763e6c5a5d5b334e56cf81db9f46178bb67e54"
            + " 202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f"
            + " 000a506978656c2d54657374 00";
}
