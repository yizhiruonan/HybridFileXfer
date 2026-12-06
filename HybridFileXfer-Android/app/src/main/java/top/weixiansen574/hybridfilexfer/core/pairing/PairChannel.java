package top.weixiansen574.hybridfilexfer.core.pairing;

import java.nio.channels.ByteChannel;

/**
 * 一条已绑定的通道：cid、conn_seq 和一对方向密钥。
 *
 * <p>它是 {@link PairChannelRegistry#open} 的产物，也就是说**能拿到这个对象就说明
 * 报头已经通过了全部校验**（cid 合法、kcommit 认识、盐没重复、序号在涨、cid 不冲突）。
 * 把这些校验全塞进构造器会逼调用方先猜一个 cid 再来问，容易写出"先建通道再验报头"
 * 这种顺序错误的代码。
 */
public final class PairChannel {
    /** 通道号（控制通道 0xFF）。 */
    public final int cid;
    /** 该连接在 HFXT 报头里报的序号（控制通道恒为 0）。 */
    public final long connSeq;
    private final PairRecordKey readKey;
    private final PairRecordKey writeKey;

    PairChannel(int cid, long connSeq, PairRecordKey readKey, PairRecordKey writeKey) {
        this.cid = cid;
        this.connSeq = connSeq;
        this.readKey = readKey;
        this.writeKey = writeKey;
    }

    /**
     * 由电脑侧派生的通道密钥 + 两个方向的 nonce 前缀造一对记录密钥。
     *
     * <p>方向是固定的：手机**读** c2s（电脑→手机），**写** s2c。写反了不会报错，
     * 只会"两边都解不开对端的记录" —— 所以这里由 cid/方向自己决定，不给调用方选择权。
     */
    static PairChannel of(byte[] channelKey, int cid, long connSeq,
                          byte[] nprefixC2s, byte[] nprefixS2c) throws PairException {
        PairRecordKey read = PairRecordKey.of(channelKey, nprefixC2s, cid, connSeq, PairRecordKey.DIR_C2S);
        PairRecordKey write = PairRecordKey.of(channelKey, nprefixS2c, cid, connSeq, PairRecordKey.DIR_S2C);
        return new PairChannel(cid, connSeq, read, write);
    }

    /**
     * 控制通道：没有 HFXT 报头，所以 conn_seq 记 0（与电脑侧 record.rs 同一处注释）。
     *
     * <p>密钥直接用握手树里的 c2s / s2c，**不**经过 {@code hfx-ch} 通道派生：控制通道没有
     * 通道名可以当 info，而 c2s/s2c 本来定义就是"控制通道两个方向"的密钥（§5.13.7）。
     * 通道号用 0xFF —— 报头里禁止出现它，记录层里正是它。
     */
    static PairChannel control(byte[] c2sKey, byte[] s2cKey, byte[] nprefixC2s, byte[] nprefixS2c)
            throws PairException {
        PairRecordKey read = PairRecordKey.of(c2sKey, nprefixC2s, PairHeader.CID_CONTROL, 0,
                PairRecordKey.DIR_C2S);
        PairRecordKey write = PairRecordKey.of(s2cKey, nprefixS2c, PairHeader.CID_CONTROL, 0,
                PairRecordKey.DIR_S2C);
        return new PairChannel(PairHeader.CID_CONTROL, 0, read, write);
    }

    /** 把一条底层通道包成记录层通道（之后每个字节都是记录）。 */
    public PairRecordChannel wrap(ByteChannel raw) {
        return new PairRecordChannel(raw, readKey, writeKey);
    }

    /** 日志身份：不打密钥。 */
    @Override
    public String toString() {
        return "PairChannel{cid=" + cid + ", connSeq=" + connSeq + "}";
    }
}
