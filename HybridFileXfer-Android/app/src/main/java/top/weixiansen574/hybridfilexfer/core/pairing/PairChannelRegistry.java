package top.weixiansen574.hybridfilexfer.core.pairing;

import java.nio.ByteBuffer;
import java.security.GeneralSecurityException;
import java.security.MessageDigest;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;

/**
 * 一次会话里所有传输通道的**唯一**准入点（文档 §5.15 的四条失败用例都在这里落）。
 *
 * <p>要做的五件事，少一件就有一条攻击路：
 * <ol>
 *   <li><b>cid 必须是 0..254</b>（0xFF 是控制通道，传输通道报头里出现它只可能是拼包）；</li>
 *   <li><b>kcommit 必须对得上</b>：它是"这条连接自称是哪条通道"的索引 —— 认不出来就关，
 *       不许"先当成功、等第一条记录失败再说"；</li>
 *   <li><b>csalt 不许重复</b>：盐一重复就是同一把密钥 + 计数器归零 = AES-GCM 的 nonce 复用（IS-5）；</li>
 *   <li><b>conn_seq 必须严格递增</b>：挡"把上一轮（甚至昨天）的通道包重放进来"；</li>
 *   <li><b>同一 cid 不许有两条活跃通道</b>：否则同一把密钥会被两条 socket 各用一遍计数器。</li>
 * </ol>
 *
 * <p><b>全部失败都只抛异常，不回任何字节</b>（提示词与文档都写死了这一条）：一旦手机回一个
 * 错误帧，端口扫描就能靠"回不回"区分"猜对通道名"和"猜错"，报头里的 kcommit 也就白设了。
 *
 * <p>同一个会话对象只允许一条线程同时进入 {@link #open}（accept/会话线程）。
 */
public final class PairChannelRegistry {
    private final byte[] prk;
    private final byte[] nprefixC2s;
    private final byte[] nprefixS2c;
    /** 本会话见过的盐（只用来判重，**不进日志**）。 */
    private final Set<ByteBuffer> seenSalts = new HashSet<>();
    private final Map<Integer, PairChannel> active = new HashMap<>();
    /** 已见过的最大 conn_seq；0 表示还没见过（序号从 1 起，所以 0 天然是下界）。 */
    private long highestConnSeq;

    public PairChannelRegistry(byte[] prk, byte[] nprefixC2s, byte[] nprefixS2c)
            throws PairException {
        if (prk == null || prk.length != 32) {
            throw PairException.badRecord("prk 长度应为 32");
        }
        if (nprefixC2s == null || nprefixC2s.length != 4
                || nprefixS2c == null || nprefixS2c.length != 4) {
            throw PairException.badRecord("nonce 前缀长度应为 4");
        }
        this.prk = java.util.Arrays.copyOf(prk, 32);
        this.nprefixC2s = java.util.Arrays.copyOf(nprefixC2s, 4);
        this.nprefixS2c = java.util.Arrays.copyOf(nprefixS2c, 4);
    }

    /**
     * 认领一条传输通道：报头通过全部校验才返回可用的记录层密钥。
     *
     * @param header 从 socket 上读到的 33 字节报头（已解析）
     * @param name   该 cid 对应的通道名（来自控制通道的网卡清单，电脑侧用同一个名字派生 kcommit）
     */
    public synchronized PairChannel open(PairHeader header, byte[] name) throws PairException {
        if (header == null) {
            throw PairException.badRecord("缺少 HFXT 报头");
        }
        if (header.cid < 0 || header.cid > PairHeader.CID_MAX) {
            throw PairException.badRecord("HFXT 通道号越界：" + header.cid);
        }
        byte[] expectedKcommit;
        byte[] channelKey;
        try {
            expectedKcommit = PairCrypto.kcommit(prk, header.cid, name);
            channelKey = PairCrypto.channelKey(prk, header.cid, name, header.csalt);
        } catch (GeneralSecurityException e) {
            throw new PairException(PairWire.PE_BAD_RECORD, "派生通道密钥失败", e);
        }
        // 常数时间比较：kcommit 不是秘密，但"比较花了多久"会泄漏"前几个字节猜对了"。
        if (!MessageDigest.isEqual(expectedKcommit, header.kcommit)) {
            throw PairException.badRecord("kcommit 与 cid=" + header.cid + " 的通道名不匹配");
        }
        ByteBuffer saltKey = ByteBuffer.wrap(header.csalt);
        if (seenSalts.contains(saltKey)) {
            // 日志只记 cid 和地址，**不打盐**：盐是密钥材料的一部分，而日志会被贴进 issue。
            throw PairException.badRecord("duplicate csalt（cid=" + header.cid + "）");
        }
        if (header.connSeq <= highestConnSeq) {
            throw PairException.badRecord("conn_seq 非严格递增：" + header.connSeq
                    + " ≤ 已见最大值 " + highestConnSeq);
        }
        if (active.containsKey(header.cid)) {
            throw PairException.badRecord("cid=" + header.cid + " 已有活跃通道");
        }
        PairChannel channel = PairChannel.of(channelKey, header.cid, header.connSeq,
                nprefixC2s, nprefixS2c);
        // 到这里才动状态：任何一条校验失败都必须让会话状态原封不动，
        // 否则"被拒的那一次"会悄悄占掉盐或推进序号，下一轮真连接反而被拒。
        seenSalts.add(saltKey);
        highestConnSeq = header.connSeq;
        active.put(header.cid, channel);
        return channel;
    }

    /** 控制通道的记录层密钥（没有 HFXT 报头，cid=0xFF，conn_seq=0）。 */
    public PairChannel openControl(byte[] c2sKey, byte[] s2cKey) throws PairException {
        return PairChannel.control(c2sKey, s2cKey, nprefixC2s, nprefixS2c);
    }

    /** 关掉某条通道（重建前必须先关，否则新连接的 cid 会被"已有活跃通道"挡住）。 */
    public synchronized void close(int cid) {
        active.remove(cid);
    }

    public synchronized void closeAll() {
        active.clear();
    }

    public synchronized boolean isActive(int cid) {
        return active.containsKey(cid);
    }

    public synchronized int activeCount() {
        return active.size();
    }

    /** 本会话已登记过多少条盐（= 多少条连接被认领过，**含已关闭的**）。 */
    public synchronized int seenSaltCount() {
        return seenSalts.size();
    }

    public synchronized long highestConnSeq() {
        return highestConnSeq;
    }
}
