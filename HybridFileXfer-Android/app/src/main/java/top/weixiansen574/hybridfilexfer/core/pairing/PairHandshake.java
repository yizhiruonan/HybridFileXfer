package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.IOException;
import java.security.GeneralSecurityException;
import java.security.KeyPair;
import java.util.Arrays;

import top.weixiansen574.nio.DataByteChannel;

/**
 * 手机侧的 PAIR 握手状态机（文档 §5.13~§5.15）。电脑是发起方，先发 HELLO。
 *
 * <p>这个类**不碰线程、不碰 accept 循环**：用户确认那一步由 {@link Confirmer} 决定，
 * 真机上 B4 的 PairWorker 用它实现「把连接交出去、accept 线程立刻回去接别人」。
 * 这样拆的理由很实际：状态机是最需要单测的部分，而线程交接是最难单测的部分，
 * 混在一起就变成两块都只能真机验。
 *
 * <p>两条容易写错的约定：
 * <ul>
 *   <li>六位码给用户看的时机是**发 CONFIRM 之前**（用户确认的必须是「屏幕上那个码」，
 *       而不是「一个已经签好的结论」）；</li>
 *   <li>转录 T 只用上线 body 算（IS-7），所以先定下 REPLY 的字节，再算 T，再签名。</li>
 * </ul>
 */
public final class PairHandshake {
    /** 只有两端协议版本都 ≥ 这个值，才允许出现 PAIR 帧（与电脑侧 wire.rs 的 PAIR_MIN_VERSION 一致）。 */
    public static final int PAIR_MIN_VERSION = 319;

    public static boolean supportsPairing(int peerVersion) {
        return peerVersion >= PAIR_MIN_VERSION;
    }

    /** 各处超时（毫秒）。180s 只给「等用户按下按钮」，认证路径一律 2s 级。 */
    public static final class Timeouts {
        /** 等电脑 CONFIRM 的时间。 */
        public int confirmMs = 2000;
        /** 等用户确认配对的时间。 */
        public int pairPendingMs = 180_000;
    }

    /** 用户确认界面的抽象：返回 0 = 同意，2 = 拒绝，5 = 码不一致（见 PairWire.PE_*）。 */
    public interface Confirmer {
        int confirm(String sasCode, String peerName, int timeoutMs);
    }

    /** 握手成功后的结果。密钥就地弃用（本版只做认证，通道加密是下一里程碑）。 */
    public static final class Result {
        public byte[] prk;
        public byte[] c2s;
        public byte[] s2c;
        public String sasCode;
        public byte[] peerStatPub;
        public byte[] peerFingerprint;
        public String peerName;
        /** true = 这次刚刚新增到信任表。 */
        public boolean newlyPaired;
    }

    private PairHandshake() {
    }

    /**
     * 跑完一次握手。失败时尽量先发 PAIR_ABORT 再抛（对端要知道原因，而不是干等）。
     *
     * @param io       已建立的控制通道（读到版本之后的位置，调用方保证）
     * @param trust    已配对设备表（成功时由本方法写入并落盘）
     * @param now      当前时间（注入是为了用例可断言，也避免用墙钟做逻辑）
     */
    public static Result respond(DataByteChannel io, PairIdentity identity, PairTrustStore trust,
                                 Confirmer confirmer, Timeouts timeouts, long now)
            throws IOException, GeneralSecurityException, PairException {
        PairWire.Message hello;
        try {
            hello = PairWire.read(io);
        } catch (PairException e) {
            abort(io, e.code());
            throw e;
        }
        if (hello.tag != PairWire.TAG_HELLO) {
            // 电脑必须先说话；收到别的一律当协议错误（不「猜测」对端意图）。
            PairException e = PairException.badRecord("握手第一条应为 PAIR_HELLO，实际 " + hello.kind());
            abort(io, e.code());
            throw e;
        }

        KeyPair eph = PairCrypto.generateEphemeral();
        byte[] ephPub = PairCrypto.rawPublic(eph.getPublic());
        byte[] myNonce = randomNonce();

        // 先决定 err：它进 REPLY 的字节，而 REPLY 的字节又要参与算 T，顺序不能颠倒。
        byte[] peerFingerprint = PairIdentity.fingerprintOf(hello.statPub);
        boolean known = trust.isTrusted(peerFingerprint);
        boolean wantsPairing = (hello.flags & PairWire.FLAG_REQUEST_PAIRING) != 0;
        int err = PairWire.ERR_NONE;
        if (!known && !wantsPairing) {
            // bit0=0 表示「仅重连」：用户不在场，不许弹配对框。
            err = PairWire.PE_UNKNOWN_DEVICE;
        }

        byte[] replyBytes = PairWire.encodeReply(0, ephPub, identity.publicRaw(), myNonce,
                deviceName(), err);
        io.writeFully(replyBytes);
        if (err != PairWire.ERR_NONE) {
            // 回完 REPLY 就走人：不带 abort（REPLY.err 已经把原因说清楚了）。
            throw new PairException(err, "拒绝连接：设备未配对（" + hello.name + "）");
        }

        // REPLY 的 body 必须**正好**是刚写出去的那串字节里除 tag 以外的部分。
        byte[] replyBody = Arrays.copyOfRange(replyBytes, 1, replyBytes.length);
        byte[] z = PairCrypto.agree(eph.getPrivate(), hello.ephPub);
        byte[] t = PairCrypto.transcript(hello.body, replyBody);
        PairCrypto.Keys keys = PairCrypto.derive(z, t);

        boolean newlyPaired = false;
        if (!known) {
            newlyPaired = true;
            if (confirmer == null) {
                PairException e = new PairException(PairWire.PE_USER_DECLINED, "没有可用的确认界面");
                abort(io, e.code());
                throw e;
            }
            int decision = confirmer.confirm(keys.sasCode, hello.name, timeouts.pairPendingMs);
            if (decision != PairWire.ERR_NONE) {
                PairException e = new PairException(decision, "用户没有确认配对（" + decision + "）");
                abort(io, decision);
                throw e;
            }
        }

        // 双向各发一次签名：签名覆盖 T，不覆盖对方公钥（IS-8）。
        try {
            io.writeFully(PairWire.encodeConfirm(identity.sign(t), PairWire.ERR_NONE));
        } catch (GeneralSecurityException e) {
            PairException pe = new PairException(PairWire.PE_IO, "本机签名失败", e);
            abort(io, pe.code());
            throw pe;
        }

        io.setReadTimeout(timeouts.confirmMs);
        PairWire.Message peerConfirm;
        try {
            peerConfirm = PairWire.read(io);
        } catch (PairException e) {
            abort(io, e.code());
            throw e;
        }
        if (peerConfirm.isAbort()) {
            throw new PairException(peerConfirm.err, "电脑放弃了配对（" + peerConfirm.err + "）");
        }
        if (peerConfirm.tag != PairWire.TAG_CONFIRM) {
            PairException e = PairException.badRecord("期望 PAIR_CONFIRM，实际 " + peerConfirm.kind());
            abort(io, e.code());
            throw e;
        }
        if (peerConfirm.err != PairWire.ERR_NONE) {
            throw new PairException(peerConfirm.err, "电脑报告失败（" + peerConfirm.err + "）");
        }
        if (!PairIdentity.verify(hello.statPub, t, peerConfirm.sig)) {
            // 验不过只有三种可能：对面不是它自称的那台、中间有人在改字节、或者两端算出的 T 不同。
            // 三种都不许继续，也不许「先记下再说」。
            PairException e = new PairException(PairWire.PE_BAD_SIGNATURE, "电脑签名验证失败");
            abort(io, e.code());
            throw e;
        }

        if (newlyPaired) {
            trust.add(peerFingerprint, hello.name, now);
        } else {
            trust.touch(peerFingerprint, now);
        }
        trust.save();

        Result result = new Result();
        result.prk = keys.prk;
        result.c2s = keys.c2s;
        result.s2c = keys.s2c;
        result.sasCode = keys.sasCode;
        result.peerStatPub = hello.statPub;
        result.peerFingerprint = peerFingerprint;
        result.peerName = hello.name;
        result.newlyPaired = newlyPaired;
        return result;
    }

    /** 尽力把 ABORT 送出去；送不出去也不能让原始错误被覆盖。 */
    private static void abort(DataByteChannel io, int code) {
        try {
            io.writeFully(PairWire.encodeAbort(code));
        } catch (IOException ignored) {
        }
    }

    private static byte[] randomNonce() {
        byte[] nonce = new byte[PairWire.NONCE_LEN];
        new java.security.SecureRandom().nextBytes(nonce);
        return nonce;
    }

    /** 手机型号（进信任表给用户看）。取不到就用一个固定串，绝不让它为空。 */
    private static String deviceName() {
        String model = android.os.Build.MODEL;
        if (model == null || model.isEmpty()) {
            return "Android";
        }
        return model.length() > PairWire.NAME_MAX ? model.substring(0, PairWire.NAME_MAX) : model;
    }
}
