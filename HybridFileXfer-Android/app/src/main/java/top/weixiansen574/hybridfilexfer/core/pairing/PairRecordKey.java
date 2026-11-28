package top.weixiansen574.hybridfilexfer.core.pairing;

import java.security.GeneralSecurityException;
import java.util.Arrays;

import javax.crypto.Cipher;
import javax.crypto.spec.GCMParameterSpec;
import javax.crypto.spec.SecretKeySpec;

/**
 * 一条连接的一个方向所用的记录层密钥（文档 §5.6、§5.13.9）。
 *
 * <p>四件东西合起来才算"一条记录"的身份，缺一件就有一种搬移攻击成立：
 * <ul>
 *   <li><b>key</b>：HKDF 派生的通道密钥（32 字节，AES-256）；</li>
 *   <li><b>nonce 前缀</b>：c2s 与 s2c 各 4 字节、由 prk 分开派生，所以同一把通道密钥
 *       在两个方向上也不会撞 nonce；</li>
 *   <li><b>cid</b>：通道号（控制通道 0xFF）；</li>
 *   <li><b>conn_seq</b>：该连接在 HFXT 报头里的序号（控制通道没有报头，填 0）。</li>
 * </ul>
 *
 * <p><b>AAD 里为什么必须有 cid + conn_seq + dir</b>：AEAD 只保证"这串字节没被改"，
 * 不保证"它属于这条连接"。不带 AAD，攻击者可以把 A 通道的整条记录原样搬进 B 通道，
 * 两端都不会报错；把昨天那条连接的记录搬回来也一样。这三个字段就是把记录**钉死**
 * 在"哪条通道、哪次连接、哪个方向"上。
 *
 * <p>AAD 逐字节（11 字节，与文档附录 A.6 的向量一致）：
 * {@code 02 ‖ u32(cipher_len) ‖ cid ‖ u32(conn_seq) ‖ dir}，其中 {@code cipher_len = 明文长 + 16}。
 */
public final class PairRecordKey {
    /** 记录类型：2 = 应用数据（本版只定义这一个）。 */
    public static final int TYPE_APP = 2;
    /** AES-GCM 认证标签长度。 */
    public static final int TAG_LEN = 16;
    /** 记录头：{u8 type}{u32 len}。 */
    public static final int HEADER_LEN = 5;
    /**
     * 单条记录的最大明文。
     *
     * <p>1 MiB + 16：合法路径里最大的一次写就是一个整块（FileBlock.BLOCK_SIZE），
     * 留 16 字节余量给"块 + 尾部小字段"这种可能的合并写。超了判错而不是截断 ——
     * 对端送来的长度是攻击者可控的，按它分配内存等于把内存交给对面。
     */
    public static final int MAX_PLAINTEXT = 1024 * 1024 + 16;
    /** 方向：0 = 电脑→手机。 */
    public static final int DIR_C2S = 0;
    /** 方向：1 = 手机→电脑。 */
    public static final int DIR_S2C = 1;
    /** AAD 长度：1 + 4 + 1 + 4 + 1。 */
    public static final int AAD_LEN = 11;

    private final byte[] key;
    private final byte[] prefix;
    private final int cid;
    private final long connSeq;
    private final int dir;

    private PairRecordKey(byte[] key, byte[] prefix, int cid, long connSeq, int dir)
            throws PairException {
        if (key == null || key.length != 32) {
            throw PairException.badRecord("记录层密钥长度应为 32，实际 " + (key == null ? -1 : key.length));
        }
        if (prefix == null || prefix.length != 4) {
            // 4 字节前缀 + 8 字节计数器 = 12 字节 nonce。前缀短了就等于把计数器的一部分
            // 固定成常量，同一把密钥下可用的 nonce 空间会成倍缩水。
            throw PairException.badRecord("nonce 前缀长度应为 4，实际 " + (prefix == null ? -1 : prefix.length));
        }
        if (dir != DIR_C2S && dir != DIR_S2C) {
            throw PairException.badRecord("方向只能是 0 或 1，实际 " + dir);
        }
        if (connSeq < 0 || connSeq > 0xFFFFFFFFL) {
            throw PairException.badRecord("conn_seq 越界（u32）：" + connSeq);
        }
        this.key = Arrays.copyOf(key, 32);
        this.prefix = Arrays.copyOf(prefix, 4);
        this.cid = cid;
        this.connSeq = connSeq;
        this.dir = dir;
    }

    /**
     * 造一把记录密钥。通道号允许 0xFF（控制通道），但**传输通道**的 HFXT 报头里不许出现 0xFF。
     */
    public static PairRecordKey of(byte[] key, byte[] nprefix, int cid, long connSeq, int dir)
            throws PairException {
        if (cid < 0 || cid > 0xFF) {
            throw PairException.badRecord("cid 越界：" + cid);
        }
        return new PairRecordKey(key, nprefix, cid, connSeq, dir);
    }

    public int cid() {
        return cid;
    }

    public int dir() {
        return dir;
    }

    public long connSeq() {
        return connSeq;
    }

    /** nonce(12) = 前缀(4) ‖ 计数器(u64 大端)。计数器从 1 起（§5.13.9）。 */
    public byte[] nonce(long counter) {
        byte[] nonce = new byte[12];
        System.arraycopy(prefix, 0, nonce, 0, 4);
        for (int i = 0; i < 8; i++) {
            nonce[4 + i] = (byte) ((counter >>> (56 - 8 * i)) & 0xff);
        }
        return nonce;
    }

    /** AAD(11) = type ‖ u32(cipher_len) ‖ cid ‖ u32(conn_seq) ‖ dir。 */
    public byte[] aad(int cipherLen) {
        byte[] aad = new byte[AAD_LEN];
        aad[0] = (byte) TYPE_APP;
        aad[1] = (byte) ((cipherLen >>> 24) & 0xff);
        aad[2] = (byte) ((cipherLen >>> 16) & 0xff);
        aad[3] = (byte) ((cipherLen >>> 8) & 0xff);
        aad[4] = (byte) (cipherLen & 0xff);
        aad[5] = (byte) cid;
        aad[6] = (byte) ((connSeq >>> 24) & 0xff);
        aad[7] = (byte) ((connSeq >>> 16) & 0xff);
        aad[8] = (byte) ((connSeq >>> 8) & 0xff);
        aad[9] = (byte) (connSeq & 0xff);
        aad[10] = (byte) dir;
        return aad;
    }

    /** 记录头 {02}{u32 cipher_len}。 */
    public static byte[] header(int cipherLen) {
        byte[] header = new byte[HEADER_LEN];
        header[0] = (byte) TYPE_APP;
        header[1] = (byte) ((cipherLen >>> 24) & 0xff);
        header[2] = (byte) ((cipherLen >>> 16) & 0xff);
        header[3] = (byte) ((cipherLen >>> 8) & 0xff);
        header[4] = (byte) (cipherLen & 0xff);
        return header;
    }

    /**
     * 校验记录头并取出密文长度。
     *
     * <p>两个上界都必须在这里判：{@code len < 16} 是"连标签都不够"，{@code len - 16 > 上限}
     * 是"对面让我分配几个 G"。判错而不是截断。
     */
    public static int cipherLength(byte[] header) throws PairException {
        if (header == null || header.length < HEADER_LEN) {
            throw PairException.badRecord("记录头不完整");
        }
        int type = header[0] & 0xff;
        if (type != TYPE_APP) {
            throw PairException.badRecord("未知记录类型 " + type);
        }
        long len = ((long) (header[1] & 0xff) << 24)
                | ((long) (header[2] & 0xff) << 16)
                | ((long) (header[3] & 0xff) << 8)
                | (header[4] & 0xff);
        if (len < TAG_LEN) {
            throw PairException.badRecord("记录长度 " + len + " 小于标签长度 " + TAG_LEN);
        }
        if (len - TAG_LEN > MAX_PLAINTEXT) {
            throw PairException.badRecord("记录长度 " + len + " 超过单条上限 " + (MAX_PLAINTEXT + TAG_LEN));
        }
        return (int) len;
    }

    /** 加密一段明文，返回"密文 ‖ tag"（长度 = 明文长 + 16）。 */
    public byte[] seal(byte[] plain, int off, int len, long counter) throws PairException {
        if (len < 0 || off < 0 || off + len > plain.length) {
            throw PairException.badRecord("加密区间越界：" + off + "+" + len);
        }
        if (len == 0) {
            // 空记录没有意义，还会让对端白跑一次 AEAD。写端在更上层就已经跳过空写。
            throw PairException.badRecord("不允许封空记录");
        }
        if (len > MAX_PLAINTEXT) {
            throw PairException.badRecord("一次写入 " + len + " 字节超过单条记录上限 " + MAX_PLAINTEXT);
        }
        int cipherLen = len + TAG_LEN;
        try {
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.ENCRYPT_MODE, new SecretKeySpec(key, "AES"),
                    new GCMParameterSpec(TAG_LEN * 8, nonce(counter)));
            cipher.updateAAD(aad(cipherLen));
            return cipher.doFinal(plain, off, len);
        } catch (GeneralSecurityException e) {
            // 到不了：密钥长度与 nonce 长度都已在构造器里判过。
            throw new PairException(PairWire.PE_BAD_RECORD, "记录层加密失败", e);
        }
    }

    /**
     * 解开"密文 ‖ tag"。任何一处不符（密钥不对、nonce 不对、AAD 不符、被改过一个 bit）
     * 都只表现为这里失败 —— 调用方唯一的正确反应是关连接，不许"跳过这条继续读"。
     */
    public byte[] open(byte[] cipher, long counter) throws PairException {
        int cipherLen = cipher.length;
        if (cipherLen < TAG_LEN) {
            throw PairException.badRecord("密文长度 " + cipherLen + " 小于标签长度");
        }
        try {
            Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
            c.init(Cipher.DECRYPT_MODE, new SecretKeySpec(key, "AES"),
                    new GCMParameterSpec(TAG_LEN * 8, nonce(counter)));
            c.updateAAD(aad(cipherLen));
            return c.doFinal(cipher);
        } catch (GeneralSecurityException e) {
            throw new PairException(PairWire.PE_BAD_RECORD,
                    "记录层解密失败（被篡改、密钥不对，或两端对 AAD/nonce 的理解不一致）", e);
        }
    }

    /** 日志身份：不打密钥、不打盐。 */
    @Override
    public String toString() {
        return "RecordKey{cid=" + cid + ", connSeq=" + connSeq + ", dir=" + dir + ", key=<32B 已隐藏>}";
    }
}
