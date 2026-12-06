package top.weixiansen574.hybridfilexfer.core.pairing;

import java.math.BigInteger;
import java.security.AlgorithmParameters;
import java.security.GeneralSecurityException;
import java.security.KeyFactory;
import java.security.KeyPair;
import java.security.KeyPairGenerator;
import java.security.MessageDigest;
import java.security.PrivateKey;
import java.security.PublicKey;
import java.security.interfaces.ECPublicKey;
import java.security.spec.ECGenParameterSpec;
import java.security.spec.ECParameterSpec;
import java.security.spec.ECPoint;
import java.security.spec.ECPublicKeySpec;
import java.util.Arrays;

import javax.crypto.KeyAgreement;
import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/**
 * 配对用的密码学原语：P-256 ECDH、手写 HKDF-SHA256、转录 T、6 位配对码。
 *
 * <p>与电脑侧 {@code src/pairing/{ecdh,kdf}.rs} 逐字节对应，附录 A 的向量是唯一裁判：
 * 两边算出来的 T / PRK / 密钥树 / 配对码必须一字不差，否则签名永远验不过。
 *
 * <p><b>为什么 HKDF 自己拼</b>：安卓没有现成 API，而 ring 的 Prk 不暴露原始 PRK 字节，
 * 附录 A.4 又要求逐字节比对；RFC 5869 的伪码只有十行，照抄比找库可靠。
 */
public final class PairCrypto {
    /** 域分隔前缀，两端必须完全一致。 */
    public static final String LABEL = "hfx-pair-v1";

    private static final byte[] INFO_MASTER = ascii("hfx-pair-v1 master");
    private static final byte[] INFO_C2S = ascii("hfx-pair-v1 c2s");
    private static final byte[] INFO_S2C = ascii("hfx-pair-v1 s2c");
    private static final byte[] INFO_SAS = ascii("hfx-pair-v1 sas");
    private static final byte[] INFO_NPREFIX_C2S = ascii("hfx-pair-v1 nprefix c2s");
    private static final byte[] INFO_NPREFIX_S2C = ascii("hfx-pair-v1 nprefix s2c");
    /** 通道索引的 info 前缀（§5.13.7 表的最后两行）。 */
    private static final byte[] INFO_CID = ascii("hfx-cid");
    private static final byte[] INFO_CH = ascii("hfx-ch");

    /** P-256 未压缩点长度，和 PairWire.PUBKEY_LEN 必须是同一个数。 */
    public static final int PUBKEY_LEN = PairWire.PUBKEY_LEN;
    /** 共享秘密 Z 的长度：ECDH 的 X 坐标。 */
    public static final int SECRET_LEN = 32;

    private PairCrypto() {
    }

    private static byte[] ascii(String s) {
        return s.getBytes(java.nio.charset.StandardCharsets.US_ASCII);
    }

    // ---- HKDF-SHA256（RFC 5869） ----

    /** RFC 5869 §2.2：PRK = HMAC-SHA256(salt, IKM)。 */
    public static byte[] extract(byte[] salt, byte[] ikm) throws GeneralSecurityException {
        Mac mac = Mac.getInstance("HmacSHA256");
        // salt 为空是合法调用（RFC 允许），但 HmacSHA256 不接受空密钥：补 32 个零字节。
        mac.init(new SecretKeySpec(salt.length == 0 ? new byte[32] : salt, "HmacSHA256"));
        return mac.doFinal(ikm);
    }

    /**
     * RFC 5869 §2.3：OKM = T(1) ‖ T(2) ‖ …，T(i) = HMAC(PRK, T(i-1) ‖ info ‖ i)。
     *
     * <p>长度上限 255*32 是 RFC 硬规定（计数器就一个字节）；越界判错而不是截断 ——
     * 截断会安静地产出一把「看起来对」的短密钥。
     */
    public static byte[] expand(byte[] prk, byte[] info, int len) throws GeneralSecurityException, PairException {
        if (len <= 0 || len > 255 * 32) {
            throw PairException.badRecord("HKDF 输出长度不合法：" + len);
        }
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(new SecretKeySpec(prk, "HmacSHA256"));
        byte[] out = new byte[len];
        byte[] prev = new byte[0];
        int written = 0;
        int counter = 1;
        while (written < len) {
            mac.update(prev);
            mac.update(info);
            mac.update((byte) counter);
            prev = mac.doFinal();
            int n = Math.min(prev.length, len - written);
            System.arraycopy(prev, 0, out, written, n);
            written += n;
            counter++;
        }
        return out;
    }

    // ---- 转录 T ----

    /**
     * T = SHA-256(LABEL ‖ 0x01 ‖ HELLO.body ‖ 0x02 ‖ REPLY.body)。
     *
     * <p>body 必须是**上线时那串字节**（PairWire 返回的 {@code body}）：解出来再重新序列化
     * 会让两端算出不同的 T，然后签名验不过，看起来像「有人在冒充」（IS-7）。
     */
    public static byte[] transcript(byte[] helloBody, byte[] replyBody) throws GeneralSecurityException {
        MessageDigest digest = MessageDigest.getInstance("SHA-256");
        digest.update(ascii(LABEL));
        digest.update((byte) PairWire.TAG_HELLO);
        digest.update(helloBody);
        digest.update((byte) PairWire.TAG_REPLY);
        digest.update(replyBody);
        return digest.digest();
    }

    /** 一次握手派生出来的整棵密钥树（§5.13.7）。协议字段名与电脑侧一致。 */
    public static final class Keys {
        public byte[] prk;
        public byte[] master;
        /** 控制通道电脑→手机方向。 */
        public byte[] c2s;
        /** 控制通道手机→电脑方向。 */
        public byte[] s2c;
        /** 6 位配对码，已补零成 6 个字符。 */
        public String sasCode;
        public byte[] nprefixC2s;
        public byte[] nprefixS2c;
    }

    /** 由共享秘密 Z 与转录 T 派生全部密钥：prk = HKDF-Extract(salt=T, IKM=Z)。 */
    public static Keys derive(byte[] z, byte[] t) throws GeneralSecurityException, PairException {
        Keys k = new Keys();
        k.prk = extract(t, z);
        k.master = expand(k.prk, INFO_MASTER, 32);
        k.c2s = expand(k.prk, INFO_C2S, 32);
        k.s2c = expand(k.prk, INFO_S2C, 32);
        k.sasCode = sasCode(k.prk);
        k.nprefixC2s = expand(k.prk, INFO_NPREFIX_C2S, 4);
        k.nprefixS2c = expand(k.prk, INFO_NPREFIX_S2C, 4);
        return k;
    }

    /**
     * 6 位配对码（§5.13.8、IS-9）：取 SAS 原始 3 字节的**前 20 位**（高位对齐）再对 10^6 取模。
     *
     * <p>别「优化」成 {@code (r[0]<<16 | r[1]<<8 | r[2]) % 1e6}：那是低 20 位，分布会偏斜；
     * 更要命的是两端只要有一边动了这个算式，码就永远对不上，用户只会说「它让我核对，但两边不一样」。
     */
    public static String sasCode(byte[] prk) throws GeneralSecurityException, PairException {
        byte[] r = expand(prk, INFO_SAS, 3);
        int v20 = ((r[0] & 0xff) << 12) | ((r[1] & 0xff) << 4) | ((r[2] & 0xff) >>> 4);
        int code = v20 % 1_000_000;
        StringBuilder sb = new StringBuilder(6);
        String digits = Integer.toString(code);
        for (int i = digits.length(); i < 6; i++) {
            sb.append('0');
        }
        return sb.append(digits).toString();
    }

    // ---- 通道密钥（记录层用，§5.13.7 表最后两行） ----

    /**
     * 通道密钥：HKDF-Expand(prk, "hfx-ch" ‖ cid ‖ u16 name_len ‖ name ‖ csalt, 32)。
     *
     * <p>{@code csalt} 必须由调用方为**每条连接**现抽（16 字节），不能省成可选参数：
     * 通道会被重建（取消后电脑重连一批），密钥若只由 (prk, cid, 名字) 决定，
     * 重建后就是「同一把密钥 + 计数器归零」= AES-GCM 的 nonce 复用（IS-5）。
     */
    public static byte[] channelKey(byte[] prk, int cid, byte[] name, byte[] csalt)
            throws GeneralSecurityException, PairException {
        if (cid < 0 || cid > 0xFE) {
            throw PairException.badRecord("通道号越界：" + cid);
        }
        if (csalt == null || csalt.length != PairHeader.CSALT_LEN) {
            throw PairException.badRecord("通道盐长度应为 " + PairHeader.CSALT_LEN
                    + "，实际 " + (csalt == null ? -1 : csalt.length));
        }
        byte[] info = channelInfo(INFO_CH, cid, name, csalt);
        return expand(prk, info, 32);
    }

    /**
     * 通道索引 kcommit：HKDF-Expand(prk, "hfx-cid" ‖ cid ‖ u16 name_len ‖ name, 8)。
     *
     * <p>它**不是密钥**（随 HFXT 报头明文传输），只让手机不必等 100ms 就能判断这条连接
     * 属于哪条通道；真正的认证是随后记录层能不能解开。所以这里不含 csalt ——
     * 盐每条连接都变，放进来就再也匹配不上了。
     */
    public static byte[] kcommit(byte[] prk, int cid, byte[] name)
            throws GeneralSecurityException, PairException {
        if (cid < 0 || cid > 0xFE) {
            throw PairException.badRecord("通道号越界：" + cid);
        }
        return expand(prk, channelInfo(INFO_CID, cid, name, null), 8);
    }

    /** info = 前缀 ‖ u8 cid ‖ u16 name_len ‖ name ‖ [csalt]；长度前缀是大端，与电脑侧一致。 */
    private static byte[] channelInfo(byte[] prefix, int cid, byte[] name, byte[] csalt)
            throws PairException {
        byte[] safeName = name == null ? new byte[0] : name;
        if (safeName.length > 0xFFFF) {
            throw PairException.badRecord("通道名过长：" + safeName.length);
        }
        int extra = csalt == null ? 0 : csalt.length;
        byte[] info = new byte[prefix.length + 1 + 2 + safeName.length + extra];
        int at = 0;
        System.arraycopy(prefix, 0, info, at, prefix.length);
        at += prefix.length;
        info[at++] = (byte) cid;
        info[at++] = (byte) ((safeName.length >>> 8) & 0xff);
        info[at++] = (byte) (safeName.length & 0xff);
        System.arraycopy(safeName, 0, info, at, safeName.length);
        at += safeName.length;
        if (extra > 0) {
            System.arraycopy(csalt, 0, info, at, extra);
        }
        return info;
    }

    // ---- P-256 ECDH ----

    private static volatile ECParameterSpec p256;

    /** secp256r1 的曲线参数（缓存：AlgorithmParameters 每次初始化有开销）。 */
    public static ECParameterSpec p256() throws GeneralSecurityException {
        ECParameterSpec cached = p256;
        if (cached != null) {
            return cached;
        }
        synchronized (PairCrypto.class) {
            if (p256 == null) {
                AlgorithmParameters params = AlgorithmParameters.getInstance("EC");
                params.init(new ECGenParameterSpec("secp256r1"));
                p256 = params.getParameterSpec(ECParameterSpec.class);
            }
            return p256;
        }
    }

    /** 生成一把临时的 P-256 密钥对（每次握手都新生成，用完即弃）。 */
    public static KeyPair generateEphemeral() throws GeneralSecurityException {
        KeyPairGenerator gen = KeyPairGenerator.getInstance("EC");
        gen.initialize(new ECGenParameterSpec("secp256r1"));
        return gen.generateKeyPair();
    }

    /** 长期身份密钥对（首次启动生成，落盘保存）。 */
    public static KeyPair generateIdentity() throws GeneralSecurityException {
        return generateEphemeral();
    }

    /** 公钥 → 65 字节未压缩点（0x04 ‖ X ‖ Y），与电脑侧 ecdh::to_sec1 一致。 */
    public static byte[] rawPublic(PublicKey key) throws PairException {
        if (!(key instanceof ECPublicKey)) {
            throw PairException.badRecord("不是 EC 公钥");
        }
        ECPoint w = ((ECPublicKey) key).getW();
        byte[] out = new byte[PUBKEY_LEN];
        out[0] = 0x04;
        write32(out, 1, w.getAffineX());
        write32(out, 33, w.getAffineY());
        return out;
    }

    private static void write32(byte[] out, int offset, BigInteger v) throws PairException {
        byte[] raw = v.toByteArray();
        // BigInteger.toByteArray 给正数会补一个 0x00 符号位（长度可能是 33），也可能不足 32；
        // 一律去掉前导零后**右对齐**填进 32 字节，这样 X/Y 的起点才固定。
        int start = 0;
        while (start < raw.length - 1 && raw[start] == 0) {
            start++;
        }
        int len = raw.length - start;
        if (len > SECRET_LEN) {
            throw PairException.badRecord("坐标长度异常：" + len);
        }
        System.arraycopy(raw, start, out, offset + (SECRET_LEN - len), len);
    }

    /** 65 字节未压缩点 → 公钥。首字节不是 0x04 直接拒（协议只约定未压缩点）。 */
    public static PublicKey parsePublic(byte[] raw) throws GeneralSecurityException, PairException {
        if (raw == null || raw.length != PUBKEY_LEN) {
            throw PairException.badRecord("公钥长度应为 " + PUBKEY_LEN + "，实际 " + (raw == null ? -1 : raw.length));
        }
        if (raw[0] != 0x04) {
            throw PairException.badRecord("公钥不是未压缩点（首字节 " + (raw[0] & 0xff) + "）");
        }
        BigInteger x = new BigInteger(1, Arrays.copyOfRange(raw, 1, 33));
        BigInteger y = new BigInteger(1, Arrays.copyOfRange(raw, 33, 65));
        return KeyFactory.getInstance("EC").generatePublic(
                new ECPublicKeySpec(new ECPoint(x, y), p256()));
    }

    /** ECDH：Z = X 坐标（32 字节），与电脑侧 ecdh::agree 的返回一致。 */
    public static byte[] agree(PrivateKey mine, byte[] peerRawPub) throws GeneralSecurityException, PairException {
        PublicKey peer = parsePublic(peerRawPub);
        KeyAgreement ka = KeyAgreement.getInstance("ECDH");
        ka.init(mine);
        ka.doPhase(peer, true);
        byte[] secret = ka.generateSecret();
        if (secret.length != SECRET_LEN) {
            // 理论上不会发生；真发生了说明底层实现给了不带前导零的短结果，
            // 那种情况下两端会派出不同的 PRK，症状是「签名验不过」—— 这里先掐掉。
            throw PairException.badRecord("ECDH 共享秘密长度异常：" + secret.length);
        }
        return secret;
    }
}
