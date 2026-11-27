package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.IOException;

/**
 * 配对失败：带一个**线上错误码**（一个字节，与电脑侧 PairError::code 一一对应）。
 *
 * <p>为什么不直接用 IOException：失败时要做的第一件事是把它回给电脑（PAIR_ABORT 只有
 * 2 个字节），如果错误在层层抛出时被包成普通 IOException，那个字节就丢了，
 * 电脑只能看到「连接被重置」—— 用户看到的是「网络不稳定」，而不是「这台手机还没配对」。
 */
public class PairException extends IOException {
    private final int code;

    public PairException(int code, String message) {
        super(message);
        this.code = code;
    }

    public PairException(int code, String message, Throwable cause) {
        super(message, cause);
        this.code = code;
    }

    /** 线上错误码（0~9，见 PairWire.PE_*）。 */
    public int code() {
        return code;
    }

    /** 收到一条不符合线格式的消息：一定是协议层问题，不是网络问题。 */
    public static PairException badRecord(String why) {
        return new PairException(PairWire.PE_BAD_RECORD, why);
    }

    /** 两端配对消息格式版本不一致：文案要让用户去升级，而不是怀疑被攻击。 */
    public static PairException version(int proto) {
        return new PairException(PairWire.PE_VERSION,
                "两端配对消息版本不一致（对方 " + proto + "，本机 " + PairWire.PAIR_PROTO + "），请把两端都升级");
    }
}
