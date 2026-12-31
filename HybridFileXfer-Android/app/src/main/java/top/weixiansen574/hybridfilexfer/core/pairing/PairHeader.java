package top.weixiansen574.hybridfilexfer.core.pairing;

import java.nio.charset.StandardCharsets;
import java.util.Arrays;

/**
 * 传输通道的一次性明文报头 {@code HFXT}（文档 §5.5，33 字节）。
 *
 * <pre>
 * 偏移 长度 字段
 * 0    4    魔术 "HFXT"（48 46 58 54）
 * 4    1    cid        通道号 0..254；0xFF 保留给控制通道，这里必须拒
 * 5    8    kcommit    通道索引（不是密钥，随报头明文走）
 * 13   16   csalt      本次连接新抽的 16 字节盐
 * 29   4    conn_seq   u32 大端，会话内严格递增
 * </pre>
 *
 * <p><b>为什么这 33 字节必须是明文</b>：手机要在拿到密钥**之前**就能判断「这条连接属于哪条
 * 通道、用哪把盐」，否则每条通道都得先建立一个认证握手（多一个 RTT，或要写通道绑定挑战帧）。
 * 报头本身不含秘密 —— kcommit 只是索引，真正的认证是"随后第一条记录能不能解开"；
 * 解不开就静默关连接（本类不做任何应答，{@link PairChannelRegistry} 负责判定）。
 *
 * <p><b>为什么 csalt 要放这里而不是留在电脑侧</b>：通道会被重建（用户取消后电脑重连一批），
 * 密钥 = HKDF(cid, 名字, csalt)。盐一旦复用，重建后就是同一把密钥 + 计数器归零 = AES-GCM
 * 的 nonce 复用（IS-5），会直接泄露明文异或并毁掉认证。所以盐必须每条连接一换、且
 * 手机侧要能看见并去重。
 *
 * <p>本类只做**字节级**的编解码与字段合法性判定；"这条通道是不是已知的""盐重没重复"
 * 这类需要会话状态的问题留给 {@link PairChannelRegistry}。
 */
public final class PairHeader {
    /** 报头总长：4 + 1 + 8 + 16 + 4。 */
    public static final int LEN = 33;
    /** 魔术 "HFXT"（传输通道报头）。 */
    public static final byte[] MAGIC = {'H', 'F', 'X', 'T'};
    /** 控制通道的协议头 "HFXC"；与控制通道无关，但分类器要能把它和 HFXT 分开。 */
    public static final byte[] MAGIC_CONTROL = {'H', 'F', 'X', 'C'};
    /**
     * 扫码配对的协议头 {@code "HFXQ"}：**仍然是控制通道**（4 字节 + 同一个 i32 版本号 319），
     * 只多说明一件事 —— 这条控制连接要凭「扫到的二维码」里那 32 字节密钥走 PAIR。
     *
     * <p><b>为什么另开一个头而不是复用 HFXC</b>：HFXC 的语义是「按本机配对开关走」。
     * 扫码这条路的前提恰恰是「手机可能压根没打开配对开关」（用户就扫个码，不该先被要求
     * 去设置里开开关）。如果复用 HFXC，手机只能靠"HELLO 里有没有 bit1"反推，而那时
     * 它**已经**按开关选好了 PairSession —— 要么白进一次配对（开关关着时是明文路径，
     * 收到 PAIR 帧会把 HELLO 当前缀帧读错位），要么降级成明文。分开之后，
     * 「这次连接要什么凭据」在**读第一个字段之前**就已经确定，没有反推、没有回退。
     *
     * <p>旧电脑端不认识 HFXQ（也永远不会发），所以这条头只可能来自新版电脑 —— 单纯是
     * 加法，旧路径一个字节都不变。
     */
    public static final byte[] MAGIC_CONTROL_QR = {'H', 'F', 'X', 'Q'};

    public static final int CSALT_LEN = 16;
    public static final int KCOMMIT_LEN = 8;
    /** 控制通道在记录层 AAD 里的 cid，**不许**出现在 HFXT 报头里。 */
    public static final int CID_CONTROL = 0xFF;
    /** 通道号上限（255 被控制通道占掉）。 */
    public static final int CID_MAX = 0xFE;

    public static final int OFF_CID = 4;
    public static final int OFF_KCOMMIT = 5;
    public static final int OFF_CSALT = 13;
    public static final int OFF_CONN_SEQ = 29;

    /** 通道号（0..254）。 */
    public final int cid;
    /** 8 字节通道索引（不透明）。 */
    public final byte[] kcommit;
    /** 16 字节连接盐。**不进日志**（密钥材料的一部分）。 */
    public final byte[] csalt;
    /** 会话内严格递增的序号（u32，取 1..0xFFFFFFFF）。 */
    public final long connSeq;

    public PairHeader(int cid, byte[] kcommit, byte[] csalt, long connSeq) throws PairException {
        if (cid < 0 || cid > CID_MAX) {
            throw PairException.badRecord("HFXT 通道号越界：" + cid
                    + "（0xFF 保留给控制通道，传输通道只能 0..254）");
        }
        if (kcommit == null || kcommit.length != KCOMMIT_LEN) {
            throw PairException.badRecord("kcommit 长度应为 " + KCOMMIT_LEN);
        }
        if (csalt == null || csalt.length != CSALT_LEN) {
            throw PairException.badRecord("csalt 长度应为 " + CSALT_LEN);
        }
        if (connSeq <= 0 || connSeq > 0xFFFFFFFFL) {
            // 序号「从 1 起」：0 既不是合法的第一轮，也和"控制通道恒为 0"这个约定撞车。
            // 电脑侧 BindHeader::decode 同样拒 0 —— 两端在这里必须一样，否则 0 号报头
            // 在一端是"合法但奇怪"、在另一端是"坏包"，排查时只看得到"有时连不上"。
            throw PairException.badRecord("conn_seq 必须是 1..2^32-1，实际 " + connSeq);
        }
        this.cid = cid;
        this.kcommit = Arrays.copyOf(kcommit, KCOMMIT_LEN);
        this.csalt = Arrays.copyOf(csalt, CSALT_LEN);
        this.connSeq = connSeq;
    }

    /** 拼出 33 字节线上报头。 */
    public byte[] encode() {
        byte[] out = new byte[LEN];
        System.arraycopy(MAGIC, 0, out, 0, 4);
        out[OFF_CID] = (byte) cid;
        System.arraycopy(kcommit, 0, out, OFF_KCOMMIT, KCOMMIT_LEN);
        System.arraycopy(csalt, 0, out, OFF_CSALT, CSALT_LEN);
        int at = OFF_CONN_SEQ;
        out[at] = (byte) ((connSeq >>> 24) & 0xff);
        out[at + 1] = (byte) ((connSeq >>> 16) & 0xff);
        out[at + 2] = (byte) ((connSeq >>> 8) & 0xff);
        out[at + 3] = (byte) (connSeq & 0xff);
        return out;
    }

    /**
     * 解析 33 字节报头。
     *
     * <p>这里**只**判"这串字节本身是否合法"：魔术、通道号。剩下的（kcommit 认不认识、
     * 盐重没重复、序号有没有倒退、这条 cid 是不是已经有活跃通道）必须看会话状态，
     * 由 {@link PairChannelRegistry#open} 一次判完 —— 分两处判会让失败原因对不上。
     */
    public static PairHeader parse(byte[] buf, int off) throws PairException {
        if (buf == null || buf.length - off < LEN) {
            // 33 字节没读满就超时/EOF：送进来的只能是坏数据，不许"部分解析"。
            throw PairException.badRecord("HFXT 报头不完整：需要 " + LEN + " 字节，只有 "
                    + (buf == null ? 0 : Math.max(0, buf.length - off)));
        }
        for (int i = 0; i < 4; i++) {
            if (buf[off + i] != MAGIC[i]) {
                throw PairException.badRecord("HFXT 魔术不匹配");
            }
        }
        int cid = buf[off + OFF_CID] & 0xff;
        byte[] kcommit = Arrays.copyOfRange(buf, off + OFF_KCOMMIT, off + OFF_KCOMMIT + KCOMMIT_LEN);
        byte[] csalt = Arrays.copyOfRange(buf, off + OFF_CSALT, off + OFF_CSALT + CSALT_LEN);
        int at = off + OFF_CONN_SEQ;
        long connSeq = ((long) (buf[at] & 0xff) << 24)
                | ((long) (buf[at + 1] & 0xff) << 16)
                | ((long) (buf[at + 2] & 0xff) << 8)
                | (buf[at + 3] & 0xff);
        return new PairHeader(cid, kcommit, csalt, connSeq);
    }

    public static PairHeader parse(byte[] buf) throws PairException {
        return parse(buf, 0);
    }

    /** 前 4 个字节是不是 HFXT。 */
    public static boolean isHfxt(byte[] buf, int len) {
        return len >= 4 && buf[0] == MAGIC[0] && buf[1] == MAGIC[1]
                && buf[2] == MAGIC[2] && buf[3] == MAGIC[3];
    }

    /** 前 4 个字节是不是控制通道的 HFXC。 */
    public static boolean isControl(byte[] buf, int len) {
        return len >= 4 && buf[0] == MAGIC_CONTROL[0] && buf[1] == MAGIC_CONTROL[1]
                && buf[2] == MAGIC_CONTROL[2] && buf[3] == MAGIC_CONTROL[3];
    }

    /**
     * 前 4 个字节是不是**扫码配对**的控制头 HFXQ。
     *
     * <p>和 {@link #isControl} 一样只做 4 字节比较：它同样是控制通道，后面的版本号（i32）
     * 必须留在 socket 里给握手套接读 —— 这里多消费一个字节，握手就会读到错位的版本号。
     */
    public static boolean isControlQr(byte[] buf, int len) {
        return len >= 4 && buf[0] == MAGIC_CONTROL_QR[0] && buf[1] == MAGIC_CONTROL_QR[1]
                && buf[2] == MAGIC_CONTROL_QR[2] && buf[3] == MAGIC_CONTROL_QR[3];
    }

    // ---- 分类器的一份"纯函数"版本（accept 线程的判断表就这一张） ----

    /** 说完了前 4 个字节：控制通道（HFXC）。 */
    public static final int VERDICT_CONTROL = 1;
    /** 前 4 个字节是 HFXT，**还没读齐 33 字节**：分类器要继续读。 */
    public static final int VERDICT_HFXT_PARTIAL = 2;
    /** 33 字节 HFXT 已读齐：这是一条绑定到 cid 的加密通道。 */
    public static final int VERDICT_TRANSFER_BOUND = 3;
    /** 一个字节都没来：旧语义的"静默传输通道"（3.7.1 的电脑端）。 */
    public static final int VERDICT_SILENT = 4;
    /** 说话但说的不是这两种头，或者半截头。 */
    public static final int VERDICT_INVALID = 5;
    /**
     * 说完了前 4 个字节：**扫码配对的**控制通道（HFXQ）。
     *
     * <p>它单独有一个判据值（而不是和 HFXC 合并成"都是控制通道"），因为 accept 线程
     * 要拿它来决定「这条控制通道该不该交出去」：没有有效邀请时，HFXQ 必须和乱码一样
     * 被关掉（见 {@link #classify(byte[], int, boolean, boolean)}）。合并成一个值的话，
     * 那段判定就只能落在调用方 —— 而调用方正是最难单测的那层。
     */
    public static final int VERDICT_CONTROL_QR = 6;

    /**
     * 拿"已经读到的字节"判下一步。
     *
     * <p>做成纯函数是刻意的：这段判断（尤其是"HFXT 要读满 33 字节"）是这次改动里唯一
     * 既有回归风险的地方，而 accept 循环本身在 JVM 上测不了（要 android 类路径）。
     * 把判据抽出来，用例就能逐个覆盖：HFXC / HFXT 半截 / HFXT 读齐 / 静默 / 乱码 / 半截乱码。
     *
     * @param boundWanted 本轮是否有人等加密通道。false 时 HFXT 与"乱码"同等对待 ——
     *                    这正是"配对开关关着时行为与 3.7.1 逐字节一致"的落点。
     */
    public static int classify(byte[] buf, int len, boolean boundWanted) {
        return classify(buf, len, boundWanted, true);
    }

    /**
     * 同上，并额外说明「本机现在有没有一枚有效的扫码邀请」。
     *
     * <p><b>为什么 HFXQ 要受邀请约束</b>：HFXQ 的含义是「我要凭二维码里那把密钥认证」。
     * 本机没有邀请时，这条连接无论握手成不成功都不该被接：接了也无从验证（没有密钥），
     * 而不验证就接 = 把「扫码」变成「谁都能连」。所以没有邀请时它**与乱码同等对待**，
     * 直接关掉（调用方看到的就是 {@link #VERDICT_INVALID}）。这与普通配对开关无关：
     * 开关开着、PairSession 也在，也不改变这条 —— HFXQ 只认邀请。
     *
     * @param qrInviteLive 本机是否有一枚已挂上、未过期、未被用掉的扫码邀请
     */
    public static int classify(byte[] buf, int len, boolean boundWanted, boolean qrInviteLive) {
        if (len <= 0) {
            return VERDICT_SILENT;
        }
        if (len < 4) {
            return VERDICT_INVALID;
        }
        if (isControlQr(buf, len)) {
            // 顺序要紧：先判 HFXQ 再判 HFXC。两者首字节不同，顺序其实无所谓，
            // 但反过来写成"先 HFXC"会让后来读代码的人以为 HFXQ 是 HFXC 的一个子情况。
            return qrInviteLive ? VERDICT_CONTROL_QR : VERDICT_INVALID;
        }
        if (isControl(buf, len)) {
            return VERDICT_CONTROL;
        }
        if (isHfxt(buf, len)) {
            if (!boundWanted) {
                return VERDICT_INVALID;
            }
            if (len < LEN) {
                return VERDICT_HFXT_PARTIAL;
            }
            return len == LEN ? VERDICT_TRANSFER_BOUND : VERDICT_INVALID;
        }
        return VERDICT_INVALID;
    }

    /** "HFXC" 的 ASCII 字节（控制通道协议头，分类器用）。 */
    public static byte[] controlMagic() {
        return Arrays.copyOf(MAGIC_CONTROL, MAGIC_CONTROL.length);
    }

    /** "HFXQ" 的 ASCII 字节（扫码配对控制头）。 */
    public static byte[] controlQrMagic() {
        return Arrays.copyOf(MAGIC_CONTROL_QR, MAGIC_CONTROL_QR.length);
    }

    /**
     * 这份 4 字节头是不是「凭二维码密钥走 PAIR」的那一种。
     *
     * <p>握手层用它代替「== HFXC」那条硬比较：两个头都合法，但语义不同 ——
     * HFXC 走本机配对开关，HFXQ 走这次连接自己带的密钥（见
     * {@code PairHandshake.respond} 的 qrSecret 参数）。
     */
    public static boolean isQrControlHeader(byte[] header) {
        return header != null && header.length >= 4 && isControlQr(header, 4);
    }

    /** 魔术的 ASCII 形式（日志用）。 */
    public static String magicText(byte[] magic) {
        return new String(magic, StandardCharsets.US_ASCII);
    }

    /**
     * 日志身份：**不打印盐本身**。
     *
     * <p>盐是密钥材料的一部分，而日志会被贴进 issue、被日志猫抓走。要排查"哪条通道坏了"
     * 有 cid 和序号就够了；要排查"盐是不是复用"应该比对盐集合的大小，而不是把盐印出来。
     */
    @Override
    public String toString() {
        return "HFXT{cid=" + cid + ", connSeq=" + connSeq + ", kcommit="
                + hex(kcommit) + ", csalt=<16B 已隐藏>}";
    }

    private static String hex(byte[] b) {
        StringBuilder sb = new StringBuilder(b.length * 2);
        for (byte v : b) {
            sb.append(Character.forDigit((v >>> 4) & 0xf, 16));
            sb.append(Character.forDigit(v & 0xf, 16));
        }
        return sb.toString();
    }
}
