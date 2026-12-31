package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;

import top.weixiansen574.nio.DataByteChannel;

/**
 * PAIR 握手的四张消息表（文档 §5.13.2~§5.13.5）：**只做编解码，不含状态机**。
 *
 * <p>与电脑侧 {@code src/pairing/message.rs} 逐字节对应，任何一端改动都必须同时改另一端。
 *
 * <p>三条硬约束（违反任何一条，另一端都会在「看起来没问题」的地方失败）：
 * <ol>
 *   <li><b>每个 u16 长度先判上界再读</b>（名字 ≤200、签名 ≤80）。文档 §5.13.1 写得很直白：
 *       不许按声明的长度读进来再校验 —— 那个长度由对端（可能是攻击者）决定。
 *       本文件的 {@link #read} 里所有长度都在 {@code readFully} *之前*比较，没有例外。</li>
 *   <li><b>转录 T 用上线字节</b>（IS-7）。所以解析结果带着 {@code body}（逐字节原样），
 *       调用方必须拿它去算哈希，<b>不许</b>「用完字段再序列化一遍」。</li>
 *   <li><b>名字 = u16 大端字节长 + 标准 UTF-8</b>，与 {@code DataByteChannel.writeUTF} 一致。
 *       读侧不做 CESU-8 兼容：手机是写标准 UTF-8 的那一端，而电脑侧（Rust）已经
 *       对两种编码都收，所以这里是唯一不需要兼容的地方 —— 不是漏了。</li>
 * </ol>
 */
public final class PairWire {
    /** 配对消息自身的格式版本（§5.13.2 字段 2）。与 {@code HFXService.VERSION_CODE} 无关。 */
    public static final int PAIR_PROTO = 1;

    public static final int TAG_HELLO = 0x01;
    public static final int TAG_REPLY = 0x02;
    public static final int TAG_CONFIRM = 0x03;
    public static final int TAG_ABORT = 0x04;

    /** 名字（电脑显示名 / 手机型号）的字节上限，同时也是单条消息最大字节数的依据。 */
    public static final int NAME_MAX = 200;
    /** ECDSA 签名（DER）上限：正常 70~72，给 80 留余量，但必须有上界。 */
    public static final int SIG_MAX = 80;
    public static final int NONCE_LEN = 32;
    /** P-256 未压缩点长度：0x04 + X(32) + Y(32)。 */
    public static final int PUBKEY_LEN = 65;

    /** flags 的 bit0：请求配对（用户在场，可以弹窗）。0 = 仅重连，陌生设备直接拒。 */
    public static final int FLAG_REQUEST_PAIRING = 0x0001;
    /**
     * flags 的 bit1：**这次连接是扫码配对**（凭二维码里带的那 32 字节密钥认证）。
     *
     * <p>与 bit0 是**两个正交的位**，不是它的"另一个取值"：bit0 说的是「能不能等用户核对
     * 六位码」，bit1 说的是「这次信任的依据是一把只存在于二维码里的密钥」。所以扫码这条路
     * 既不需要、也不允许把 bit0 当替代品 —— 六位码在扫码流程里根本不会出现
     * （见 {@link PairHandshake.Confirmer}），也就没有可核对的东西。
     *
     * <p><b>线上是"精确等于"而不是"包含"</b>：两端都要求 HELLO/REPLY 的 flags 恰好等于
     * 这一个值。用 {@code & != 0} 判定的话，一个把 bit0 和 bit1 都置上的实现对端也会放行，
     * 而那种实现的语义是模糊的（既说"可以弹窗"又说"凭密钥"）—— 模糊的线上状态正是
     * 中间人能利用的那一类东西，所以宁可判死。
     */
    public static final int FLAG_QR_PAIRING = 0x0002;
    /** 扫码配对时 HELLO/REPLY 的 flags 必须**恰好**等于它。 */
    public static final int QR_PAIR_FLAGS = FLAG_QR_PAIRING;
    /** err 字段的「继续」值。 */
    public static final int ERR_NONE = 0;

    // ---- 错误码：与电脑侧 PairError::code() 一一对应，线上就是一个字节 ----
    public static final int PE_IO = 0;
    public static final int PE_TIMEOUT = 1;
    public static final int PE_USER_DECLINED = 2;
    public static final int PE_BAD_SIGNATURE = 3;
    public static final int PE_UNKNOWN_DEVICE = 4;
    public static final int PE_SAS_MISMATCH = 5;
    public static final int PE_REVOKED = 6;
    public static final int PE_TOO_MANY_ATTEMPTS = 7;
    public static final int PE_BAD_RECORD = 8;
    public static final int PE_VERSION = 9;
    /**
     * 忙线：同一时刻只允许一条配对（否则一台机器能被刷出一排对话框）。
     *
     * <p><b>为什么复用 7 而不是新开一个码</b>：§5.8 的表 1~9 已经用满，新增 10 必须两端同时
     * 发布才认；而 7 在电脑侧的含义是「尝试次数过多，请 1 分钟后重试」—— 对用户来说要做的
     * 事完全一样（等一下重试）。所以线上发 7，手机侧日志里记成「忙线」，不改线协议。
     */
    public static final int PE_BUSY = PE_TOO_MANY_ATTEMPTS;

    private PairWire() {
    }

    /**
     * 一条解析出来的消息。
     *
     * <p>字段按 tag 有效，不用到的保持默认值；{@code body} 是 HELLO/REPLY/CONFIRM 的**上线字节**
     * （不含 tag），ABORT 时为 null（它没有 body）。
     */
    public static final class Message {
        public int tag;
        /** HELLO/REPLY：配对消息格式版本（≠1 直接 PE_VERSION）。 */
        public int proto;
        /** HELLO/REPLY：bit0 = 请求配对。 */
        public int flags;
        public byte[] ephPub;
        public byte[] statPub;
        public byte[] nonce;
        public String name;
        /** CONFIRM：DER 签名。 */
        public byte[] sig;
        /** REPLY/CONFIRM/ABORT：错误码（0 = 继续）。 */
        public int err;
        /** 上线 body 字节（算转录 T 用，IS-7）。 */
        public byte[] body;

        public boolean isAbort() {
            return tag == TAG_ABORT;
        }

        public String kind() {
            switch (tag) {
                case TAG_HELLO:
                    return "PAIR_HELLO";
                case TAG_REPLY:
                    return "PAIR_REPLY";
                case TAG_CONFIRM:
                    return "PAIR_CONFIRM";
                case TAG_ABORT:
                    return "PAIR_ABORT";
                default:
                    return "PAIR_UNKNOWN(" + tag + ")";
            }
        }
    }

    /**
     * 从控制通道读**一条**消息（含 tag）。
     *
     * <p>未知 tag 一律当协议错误：握手阶段不做「忽略未知消息」，那会给
     * 「两边版本不一致但都不报错」留后门。
     */
    public static Message read(DataByteChannel in) throws IOException {
        Message m = new Message();
        m.tag = in.readUnsignedByte();
        Tee tee = new Tee(in);
        switch (m.tag) {
            case TAG_HELLO: {
                readBodyHead(tee, m);
                m.name = readName(tee);
                m.body = tee.recorded();
                break;
            }
            case TAG_REPLY: {
                readBodyHead(tee, m);
                m.name = readName(tee);
                m.err = tee.u8();
                m.body = tee.recorded();
                break;
            }
            case TAG_CONFIRM: {
                int declared = tee.u16();
                // 空签名只可能是构造出来的（DER 至少 8 字节），照样判错。
                if (declared == 0 || declared > SIG_MAX) {
                    throw PairException.badRecord("签名长度 " + declared + " 超出 1~" + SIG_MAX);
                }
                m.sig = new byte[declared];
                tee.fully(m.sig);
                m.err = tee.u8();
                m.body = tee.recorded();
                break;
            }
            case TAG_ABORT: {
                // 只读 1 字节；多出来的字节留给调用方关连接丢弃（abort 的语义是「就此结束」）。
                m.err = tee.u8();
                m.body = null;
                break;
            }
            default:
                throw PairException.badRecord("未知的配对消息 tag=" + m.tag);
        }
        return m;
    }

    /** HELLO/REPLY 共有的前半段：proto、flags、两把公钥、nonce。 */
    private static void readBodyHead(Tee tee, Message m) throws IOException {
        m.proto = tee.u16();
        if (m.proto != PAIR_PROTO) {
            // 用 PE_VERSION 而不是 BAD_RECORD：这条要能让界面说「两端都要升级」，
            // 而不是「有人篡改」。两种结论对用户的意义完全不同。
            throw PairException.version(m.proto);
        }
        m.flags = tee.u16();
        m.ephPub = readPubKey(tee);
        m.statPub = readPubKey(tee);
        m.nonce = new byte[NONCE_LEN];
        tee.fully(m.nonce);
    }

    private static byte[] readPubKey(Tee tee) throws IOException {
        byte[] key = new byte[PUBKEY_LEN];
        tee.fully(key);
        if (key[0] != 0x04) {
            // 未压缩点的首字节必须是 0x04。早一点拒绝，后面的曲线运算就不必防这个。
            throw PairException.badRecord("公钥不是未压缩点（首字节 " + (key[0] & 0xff) + "）");
        }
        return key;
    }

    private static String readName(Tee tee) throws IOException {
        int declared = tee.u16();
        // ⚠ 这一行是 §5.13.1 那条硬性检查的落点：先比较，再决定读多少。
        if (declared > NAME_MAX) {
            throw PairException.badRecord("名字长度 " + declared + " 超过上限 " + NAME_MAX);
        }
        byte[] bytes = new byte[declared];
        tee.fully(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    /** PAIR_HELLO 的完整字节（tag + body）。 */
    public static byte[] encodeHello(int flags, byte[] ephPub, byte[] statPub, byte[] nonce,
                                     String name) throws IOException {
        Buf body = new Buf(168 + 16);
        body.u16(PAIR_PROTO);
        body.u16(flags);
        body.pubKey(ephPub);
        body.pubKey(statPub);
        body.arr(nonce, NONCE_LEN);
        body.name(name);
        return body.framed(TAG_HELLO);
    }

    /** PAIR_REPLY 的完整字节。err != 0 时电脑会直接关连接。 */
    public static byte[] encodeReply(int flags, byte[] ephPub, byte[] statPub, byte[] nonce,
                                    String name, int err) throws IOException {
        Buf body = new Buf(169 + 16);
        body.u16(PAIR_PROTO);
        body.u16(flags);
        body.pubKey(ephPub);
        body.pubKey(statPub);
        body.arr(nonce, NONCE_LEN);
        body.name(name);
        body.u8(err);
        return body.framed(TAG_REPLY);
    }

    /** PAIR_CONFIRM 的完整字节。 */
    public static byte[] encodeConfirm(byte[] sig, int err) throws IOException {
        if (sig == null || sig.length == 0 || sig.length > SIG_MAX) {
            // 写端也要判：放行一个超长签名，对端会按 SIG_MAX 拒掉，症状变成「配对失败」，
            // 而不是本机日志里一行明确的错。
            throw PairException.badRecord("签名长度不合法（" + (sig == null ? "null" : sig.length) + "）");
        }
        Buf body = new Buf(3 + sig.length);
        body.u16(sig.length);
        body.bytes(sig, sig.length);
        body.u8(err);
        return body.framed(TAG_CONFIRM);
    }

    /** PAIR_ABORT 的完整字节：恒定 2 字节（定长就是它的价值）。 */
    public static byte[] encodeAbort(int code) {
        return new byte[]{(byte) TAG_ABORT, (byte) (code & 0xff)};
    }

    /** 读字节的同时把吃进去的字节原样记下来（IS-7 的落点）。 */
    private static final class Tee {
        private final DataByteChannel in;
        private final ByteArrayOutputStream rec = new ByteArrayOutputStream(256);

        Tee(DataByteChannel in) {
            this.in = in;
        }

        int u8() throws IOException {
            int v = in.readUnsignedByte();
            rec.write(v);
            return v;
        }

        int u16() throws IOException {
            int hi = u8();
            int lo = u8();
            return (hi << 8) | lo;
        }

        void fully(byte[] dst) throws IOException {
            in.readFully(dst);
            rec.write(dst, 0, dst.length);
        }

        byte[] recorded() {
            return rec.toByteArray();
        }
    }

    /** 写侧的拼装缓冲。 */
    private static final class Buf {
        private final ByteArrayOutputStream out;

        Buf(int capacity) {
            out = new ByteArrayOutputStream(capacity);
        }

        void u8(int v) {
            out.write(v & 0xff);
        }

        void u16(int v) {
            out.write((v >>> 8) & 0xff);
            out.write(v & 0xff);
        }

        void bytes(byte[] b, int len) {
            out.write(b, 0, len);
        }

        void arr(byte[] b, int expected) throws IOException {
            if (b == null || b.length != expected) {
                throw PairException.badRecord("字段长度应为 " + expected + "，实际 " + (b == null ? -1 : b.length));
            }
            out.write(b, 0, b.length);
        }

        void pubKey(byte[] key) throws IOException {
            arr(key, PUBKEY_LEN);
            if (key[0] != 0x04) {
                throw PairException.badRecord("本机要发的公钥不是未压缩点");
            }
        }

        void name(String name) throws IOException {
            byte[] bytes = (name == null ? "" : name).getBytes(StandardCharsets.UTF_8);
            // 写端也必须有上界：超了判错，不许截断成 200 字节照样发 ——
            // 截断会切在多字节序列中间，对端读到半个字符，症状是两边名字不同而没人报错。
            if (bytes.length > NAME_MAX) {
                throw PairException.badRecord("名字 " + bytes.length + " 字节，超过上限 " + NAME_MAX);
            }
            u16(bytes.length);
            out.write(bytes, 0, bytes.length);
        }

        byte[] framed(int tag) {
            byte[] body = out.toByteArray();
            byte[] msg = new byte[body.length + 1];
            msg[0] = (byte) tag;
            System.arraycopy(body, 0, msg, 1, body.length);
            return msg;
        }
    }
}
