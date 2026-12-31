package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.ByteArrayOutputStream;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.MessageDigest;

import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/**
 * 扫码配对专用的密码学小件：把二维码里的 32 字节密钥与本次握手绑定成 32 字节签名输入。
 *
 * <p>与电脑侧 {@code pairing::handshake::qr_signature_input} 逐字节对应。**改动必须两端同批**：
 * 这个函数的输出直接喂给 ECDSA，一端算错就等于"两边都验不过"，而现象只是"配对失败"。
 *
 * <pre>
 * proof = HMAC-SHA256(key = 二维码里的 32 字节密钥,
 *                    msg = ASCII("HFX QR PAIR v1") ‖ role(1 字节 ASCII) ‖ 转录 T(32 字节))
 * </pre>
 *
 * <p><b>为什么要套一层 HMAC，而不是直接用原来的 T</b>：普通配对的 CONFIRM 签的是
 * "我这把身份私钥对 T 的认可"，T 里没有任何秘密 —— 所以它对任何人都可签。扫码那一步要
 * 证明的恰恰是「我手里有二维码里那把密钥」，这是一个**由秘密决定的**命题。把它做成
 * "以密钥为 key 的 HMAC，再拿身份私钥签这个 HMAC"之后，一道签名同时绑定了：
 * 身份（私钥）、这次握手（T）、以及那把只存在于二维码里的秘密。
 *
 * <p><b>为什么 role 也进消息</b>：不给方向标号的话，电脑的 proof 和手机的 proof 是同一个值
 * （同一把密钥、同一段 T）。中间人可以把一条方向上的签名原样挪到另一个方向 ——「把电脑的
 * CONFIRM 当成手机的 CONFIRM 转发给电脑」就不再需要任何密钥知识。role 让两个方向的签名
 * 输入必然不同。
 *
 * <p>本类不碰 I/O、不碰状态：编解码在 {@link PairWire}，门禁在 {@link PairHandshake}。
 */
public final class PairQrCrypto {
    /** 域分隔前缀。两端必须完全一致（多一个空格、少一个大写都会导致验签全失败）。 */
    public static final String LABEL = "HFX QR PAIR v1";
    /** 二维码密钥长度（桌面端独立生成的 32 字节，64 个小写十六进制字符）。 */
    public static final int SECRET_LEN = 32;
    /** 二维码连接串里承载密钥的参数名（明文 HTTP 里**没有**这个参数，它只在二维码里）。 */
    public static final String QR_PARAM_SECRET = "k";
    /** 二维码连接串里承载令牌的参数名（8 个字符的路由令牌，仍然走 HTTP）。 */
    public static final String QR_PARAM_TOKEN = "t";
    /** proof 的长度：HMAC-SHA256 输出。 */
    public static final int PROOF_LEN = 32;

    /** 电脑（PC）角色字节。 */
    public static final byte ROLE_PC = 'C';
    /** 手机（server / Android）角色字节。 */
    public static final byte ROLE_PHONE = 'S';

    private static final byte[] LABEL_BYTES = LABEL.getBytes(StandardCharsets.US_ASCII);

    private PairQrCrypto() {
    }

    /**
     * proof = HMAC-SHA256(secret, LABEL ‖ role ‖ transcript)。
     *
     * <p>三段拼完再算，而不是分开喂：两种写法结果相同，但拼起来只有一条代码路径 ——
     * 分开喂时很容易在某条分支上少喂一段（尤其是 role），而少喂 role 是两个方向
     * 算出同一个值的那种错，验签会通过，方向绑定就没了。
     *
     * @param secret     32 字节二维码密钥（长度不对直接拒：短一截的密钥意味着「用了个坏码」）
     * @param role       {@link #ROLE_PC} 或 {@link #ROLE_PHONE}
     * @param transcript 普通配对同款转录 T（32 字节，SHA-256 输出）
     */
    public static byte[] proof(byte[] secret, byte role, byte[] transcript)
            throws GeneralSecurityException, PairException {
        if (secret == null || secret.length != SECRET_LEN) {
            throw PairException.badRecord("二维码密钥长度应为 " + SECRET_LEN
                    + "，实际 " + (secret == null ? -1 : secret.length));
        }
        if (transcript == null || transcript.length != PROOF_LEN) {
            throw PairException.badRecord("转录长度应为 " + PROOF_LEN
                    + "，实际 " + (transcript == null ? -1 : transcript.length));
        }
        if (role != ROLE_PC && role != ROLE_PHONE) {
            // 角色写错（比如把 'C' 写成 'c'）的后果是"永远验不过"，而日志里看起来像
            // "签名不对"—— 这里当场拒掉，让错误停在它发生的地方。
            throw PairException.badRecord("未知的 QR 配对角色字节：" + role);
        }
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(new SecretKeySpec(secret, "HmacSHA256"));
        ByteArrayOutputStream msg = new ByteArrayOutputStream(LABEL_BYTES.length + 1 + PROOF_LEN);
        msg.write(LABEL_BYTES, 0, LABEL_BYTES.length);
        msg.write(role);
        msg.write(transcript, 0, PROOF_LEN);
        return mac.doFinal(msg.toByteArray());
    }

    /**
     * 常量时间比较两个 proof。
     *
     * <p>{@link MessageDigest#isEqual} 就是为此存在的：手写 {@code Arrays.equals} 会在第一个
     * 不同字节上返回，理论上能按耗时逐字节猜出对端的 proof。
     */
    public static boolean proofEquals(byte[] a, byte[] b) {
        return a != null && b != null && MessageDigest.isEqual(a, b);
    }

    /**
     * 把二维码里的 64 个十六进制字符解成 32 字节。
     *
     * <p>只认**小写**十六进制（桌面端就是这么写的，见 {@code qr.rs::secure_pair_url}）。
     * 大写也照收的话，"同一枚码"就有了两种写法，两条路径迟早会因为归一化不一致而分叉；
     * 而这里丢掉一个码的代价只是"重新出一次码"，比含糊的兼容划算。
     *
     * @throws IllegalArgumentException 长度或字符不对（调用方据此说「这不是配对码」）
     */
    public static byte[] decodeHexSecret(String hex) {
        if (hex == null || hex.length() != SECRET_LEN * 2) {
            throw new IllegalArgumentException("二维码密钥应为 " + (SECRET_LEN * 2) + " 个十六进制字符");
        }
        byte[] out = new byte[SECRET_LEN];
        for (int i = 0; i < out.length; i++) {
            int hi = lowerHex(hex.charAt(i * 2));
            int lo = lowerHex(hex.charAt(i * 2 + 1));
            if (hi < 0 || lo < 0) {
                throw new IllegalArgumentException("二维码密钥里有非小写十六进制字符");
            }
            out[i] = (byte) ((hi << 4) | lo);
        }
        return out;
    }

    private static int lowerHex(char c) {
        if (c >= '0' && c <= '9') {
            return c - '0';
        }
        if (c >= 'a' && c <= 'f') {
            return c - 'a' + 10;
        }
        return -1;
    }

    /** 本机 secret 的「日志身份」：**永远不打印内容**。 */
    public static String fingerprint(byte[] secret) throws GeneralSecurityException {
        if (secret == null || secret.length != SECRET_LEN) {
            return "<无密钥>";
        }
        byte[] d = MessageDigest.getInstance("SHA-256").digest(secret);
        StringBuilder sb = new StringBuilder(16);
        for (int i = 0; i < 8; i++) {
            sb.append(String.format("%02x", d[i] & 0xff));
        }
        return sb.toString();
    }
}
