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

    /**
     * 这一次连接要不要走记录层（加密）。
     *
     * <p>两个条件缺一不可：本机配对开关打开、对端版本 ≥ 319。任何一条不满足，这条连接上
     * **一个字节的记录层都不能出现** —— 必须与 3.7.1（VERSION_CODE 309）逐字节一致。
     * 这么苛刻是因为"半加密"比不加密更糟：一旦报头发出去了却按明文继续写，
     * 两端就会永久错位，而现象只是"连不上"。
     *
     * <p>版本判定用 {@code >=} 而不是等值：等值校验在握手最前面（版本不符就已经断了），
     * 这里只是防御"有人把版本判断挪了位置"。
     */
    public static boolean recordLayerAllowed(int peerVersion, boolean pairingEnabled) {
        return pairingEnabled && supportsPairing(peerVersion);
    }

    /** 各处超时（毫秒）。180s 只给「等用户按下按钮」，认证路径一律 2s 级。 */
    public static final class Timeouts {
        /** 等电脑 CONFIRM 的时间。 */
        public int confirmMs = 2000;
        /** 等用户确认配对的时间。 */
        public int pairPendingMs = 180_000;
        /**
         * 扫码配对时等**电脑** CONFIRM 的时间。
         *
         * <p><b>必须短</b>：这条控制通道是在**串行的 accept 线程**里跑完整个握手的，
         * 等得越久，下一台电脑（以及本机其他连接的分类）就被堵得越久。电脑侧的预算
         * 只有 2 秒（{@code Timeouts::auth_confirm}），5 秒已经是一倍半的余量；
         * 再长只是在"对端已经卡死"的情况下让用户多等。
         *
         * <p>这不是人工确认路径：没有人会在这 5 秒里点按钮，超时就是"重扫一次码"。
         */
        public int qrConfirmMs = 5000;
    }

    /** 用户确认界面的抽象：返回 0 = 同意，2 = 拒绝，5 = 码不一致（见 PairWire.PE_*）。 */
    public interface Confirmer {
        int confirm(String sasCode, String peerName, int timeoutMs);
    }

    /**
     * 一枚**一次性**扫码凭据：二维码里那把 32 字节密钥 + 「用掉它」的原子操作。
     *
     * <p><b>为什么"用掉"必须在这里做，而不是握手成功之后再补一刀</b>：
     * 消费点只有落在「电脑的 CONFIRM 验过了、信任表还没写」这中间，才能同时满足两条：
     * 验证失败绝不消耗（用户还能再试一次）、写信任表之前一定已经消耗（并发/重放的
     * 第二条连接只能失败）。放到握手外面做，就必然出现一个"已经信任但授权还在"的窗口。
     *
     * <p><b>为什么 consume 要返回 boolean 而不是 void</b>：两条连接可能同时走到这一步
     * （同一枚码被两台电脑用、或同一台电脑快速重试）。只有一条能拿到 true，另一条必须
     * 当场中止 —— 这正是"并发/重放握手不能产生信任"的落点。实现必须是原子的
     * （见 {@code QrAuthorizationStore.Grant#consume()}）。
     */
    public interface QrCredential {
        /** 32 字节二维码密钥。 */
        byte[] secret();

        /** 原子消费；true = 这次是唯一一次；false = 已被用掉 / 过期 / 已撤销。 */
        boolean consume();
    }

    /** 握手成功后的结果：prk 交给 {@code PairChannelRegistry} 派生每条通道的记录层密钥。 */
    public static final class Result {
        public byte[] prk;
        public byte[] c2s;
        public byte[] s2c;
        public String sasCode;
        /**
         * 两个方向的 nonce 前缀（§5.13.7）。
         *
         * <p>记录层必须拿到它们：前缀不同是"同一把通道密钥在两个方向上不撞 nonce"的**唯一**依据。
         * 不从这里带出来的话，上层只能自己再派生一遍 —— 而派生的 info 字符串一旦抄错，
         * 症状是"通道偶尔能连、偶尔解不开"，极难定位。
         */
        public byte[] nprefixC2s;
        public byte[] nprefixS2c;
        public byte[] peerStatPub;
        public byte[] peerFingerprint;
        public String peerName;
        /** true = 这次刚刚新增到信任表。 */
        public boolean newlyPaired;
        /**
         * true = 本次是**扫码配对**（凭二维码密钥认证，六位码没参与）。
         *
         * <p>调用方据此决定「要不要在写信任表之前先原子地消费掉那枚授权」：
         * 扫码那条路的授权必须**一次性**，而且只有在这里（电脑 CONFIRM 验过了、
         * 还没有 {code trust.save()}）才允许消费。
         */
        public boolean qr;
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
        return respond(io, identity, trust, confirmer, timeouts, now, null);
    }

    /**
     * 同上，但可以带一把**扫码密钥**（{@code null} = 普通配对，行为逐字节不变）。
     *
     * <p><b>为什么要多传一个 secret，而不是另写一个 respondQr</b>：两条路的前半段
     * （读 HELLO、算 T、派生密钥树、判已知设备）完全一样，只有四处不同：
     * <ol>
     *   <li><b>flags 必须恰好是</b> {@link PairWire#QR_PAIR_FLAGS}（两端都判，没有回退）；</li>
     *   <li>没有六位码、没有确认界面 —— 用户"确认"的动作就是扫码本身；</li>
     *   <li>签名覆盖的是 {@code HMAC(secret, label‖role‖T)} 而不是 T；</li>
     *   <li>**顺序反了**：电脑先发 CONFIRM，手机先验，验过了才回自己的那张。</li>
     * </ol>
     * 把这四条分别落在两份代码里，就等于维护两套会慢慢分叉的握手；做成一个分支之后，
     * "哪条路走的哪个分支"在一个 if 里就能读出来。
     *
     * <p><b>为什么手机必须等到验证过电脑之后才发自己的 CONFIRM</b>：扫码的信任依据是
     * "对面有那把密钥"。如果手机先把它自己的证明发出去（相当于把"我认同这段转录"写在
     * 公屏上），一个拿着过期/被截获会话的中间人只要能让两端各走一次半截握手，就能拿到
     * 两份对**同一段转录**的认可。先验后发，并且验完才允许写信任表（调用方负责），
     * 中间态就永远不存在。
     *
     * @param qrCredential 扫码凭据；{@code null} 时本次就是普通配对（一个字节都不变）
     */
    public static Result respond(DataByteChannel io, PairIdentity identity, PairTrustStore trust,
                                 Confirmer confirmer, Timeouts timeouts, long now,
                                 QrCredential qrCredential)
            throws IOException, GeneralSecurityException, PairException {
        final boolean qr = qrCredential != null;
        final byte[] qrSecret = qr ? qrCredential.secret() : null;
        if (qr && (qrSecret == null || qrSecret.length != PairQrCrypto.SECRET_LEN)) {
            // 长度不对的密钥不可能来自某个正常的二维码解析：多半是上层把半截数据漏下来了。
            throw PairException.badRecord("二维码密钥长度应为 " + PairQrCrypto.SECRET_LEN
                    + "，实际 " + (qrSecret == null ? -1 : qrSecret.length));
        }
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
        if (qr) {
            // ---- 扫码轮：flags 精确等于 0x0002，且**不**受"已知设备"影响 ----
            //
            // 为什么这里要判 flags：一个把 bit1 置上的电脑等于在说"我这次凭二维码密钥
            // 认证，别等我核对六位码"。手机要是照普通轮处理（去弹六位码确认框），
            // 用户看到的码在电脑上根本不存在可比的那一份 —— SAS 就变成了纯装饰。
            // 反过来，flags 里多出任何别的位（尤其 bit0）也判死：那条路线的语义是模糊的，
            // 而模糊的线上状态正是可以拿来做降级攻击的那一类。
            if (hello.flags != PairWire.QR_PAIR_FLAGS) {
                PairException e = PairException.badRecord("扫码配对的 PAIR_HELLO flags 必须恰好是 0x"
                        + Integer.toHexString(PairWire.QR_PAIR_FLAGS) + "，实际 0x"
                        + Integer.toHexString(hello.flags) + "（这是协议版本一致性的硬要求）");
                abort(io, e.code());
                throw e;
            }
        } else if ((hello.flags & PairWire.FLAG_QR_PAIRING) != 0) {
            // ---- 反向隔离：**没有**扫码凭据时，bit1 一律判死 ----
            //
            // 这条是上一个分支的镜像，缺了它就会出现"半隔离"：电脑在 HFXC 上置上 bit1
            // （比如 0x0003），手机这边会把 bit0 当"请求配对"，于是走普通轮的六位码流程。
            // 那不是信任绕过（用户仍然要核对六位码），但它**违背了隔离**：扫码轮专属的
            // 标志位在普通轮里被接受，意味着「这条会话到底是不是扫码轮」变成了一件靠猜的事 ——
            // 而一旦某个实现开始按 bit1 决定"跳过确认"，这条混淆就成了绕过。
            //
            // 判据只看 bit1，取 != 0 而不是 == FLAG_QR_PAIRING：0x0003 这种"混合"同样要拒
            // （bit0 在扫码轮里本来就没有意义，混着来只说明对端实现不是这一版）。
            PairException e = PairException.badRecord(
                    "没有扫码凭据的连接不该出现 QR 配对标志（PAIR_HELLO flags 0x"
                            + Integer.toHexString(hello.flags) + "），这是协议版本一致性的硬要求");
            abort(io, e.code());
            throw e;
        } else if (!known && !wantsPairing) {
            // 普通轮，bit0=0 表示「仅重连」：用户不在场，不许弹配对框。
            //
            // 注意这条**只在没有扫码密钥时**成立。扫码轮的用户确实在场（他刚扫了码），
            // 他的"在场"是用那把密钥证明的，不是用 bit0 声明的 —— 所以扫码轮不走到这里。
            err = PairWire.PE_UNKNOWN_DEVICE;
        }

        // REPLY 的 flags：
        //   * 扫码轮 → 精确 0x0002（与电脑同一条规矩，没有回退）；
        //   * 普通轮 → 0（与 319 的历史字节流逐字节一致：手机从不在 REPLY 里要求配对）。
        byte[] replyBytes = PairWire.encodeReply(qr ? PairWire.QR_PAIR_FLAGS : 0,
                ephPub, identity.publicRaw(), myNonce, deviceName(), err);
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

        if (qr) {
            // ==== 扫码轮：整个 CONFIRM 互换的顺序和普通轮相反 ====
            //
            // 普通轮：手机先发自己的签名，再读电脑的（"先写后读"，两端对称）。
            // 扫码轮：**电脑先发**，手机验过之后才发自己的。理由见 respond 的 @param qrSecret。
            //
            // 这里没有任何"用户确认"的步骤：扫码本身就是用户的确认动作，且电脑那边
            // 没有任何东西可以拿给用户核对（六位码只在普通轮里生成并显示）。
            return respondQrTail(io, hello, keys, t, identity, trust, peerFingerprint,
                    qrSecret, qrCredential, timeouts, now);
        }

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
        result.nprefixC2s = keys.nprefixC2s;
        result.nprefixS2c = keys.nprefixS2c;
        result.peerStatPub = hello.statPub;
        result.peerFingerprint = peerFingerprint;
        result.peerName = hello.name;
        result.newlyPaired = newlyPaired;
        return result;
    }

    /**
     * 扫码轮的 CONFIRM 互换：**先验电脑，再用掉授权，最后才回自己的签名**。
     *
     * <p>顺序是这个方法存在的全部理由，所以逐条写清楚（改动任何一步都要重读一遍）：
     * <ol>
     *   <li>读电脑的 CONFIRM（电脑先发），ERROR 码非 0 直接按它收尾；</li>
     *   <li>用**电脑的长期公钥**验证它对 {@code HMAC(secret, "C"‖T)} 的签名 ——
     *       这一步同时证明了"对面是那把长期身份"和"对面有二维码里那把密钥"；</li>
     *   <li>验证通过之后**才**原子消费这枚一次性授权：失败说明它已经被另一条连接用掉
     *       （并发 / 重放），当场中止 —— 于是"两条连接都能拿到信任"这件事在物理上不可能；</li>
     *   <li>回自己的 CONFIRM，签的是 {@code HMAC(secret, "S"‖T)}；</li>
     *   <li>只有到这一步才写信任表。前面任何一步失败，磁盘上都不会留下"半个已配对"。</li>
     * </ol>
     *
     * <p><b>为什么第 2 步和第 4 步的签名输入不能一样</b>：见 {@link PairQrCrypto} 的类注释。
     * 同一个值就给了中间人一条"把电脑的签名原样当成手机的签名转发回去"的路。
     */
    private static Result respondQrTail(DataByteChannel io, PairWire.Message hello,
                                        PairCrypto.Keys keys, byte[] t, PairIdentity identity,
                                        PairTrustStore trust, byte[] peerFingerprint,
                                        byte[] secret, QrCredential credential,
                                        Timeouts timeouts, long now)
            throws IOException, GeneralSecurityException, PairException {
        // ---- 1. 读电脑的 CONFIRM（扫码轮里电脑先发） ----
        io.setReadTimeout(timeouts.qrConfirmMs);
        PairWire.Message peerConfirm;
        try {
            peerConfirm = PairWire.read(io);
        } catch (PairException e) {
            abort(io, e.code());
            throw e;
        }
        if (peerConfirm.isAbort()) {
            throw new PairException(peerConfirm.err, "电脑放弃了扫码配对（" + peerConfirm.err + "）");
        }
        if (peerConfirm.tag != PairWire.TAG_CONFIRM) {
            PairException e = PairException.badRecord("期望 PAIR_CONFIRM（扫码轮电脑先发），实际 "
                    + peerConfirm.kind());
            abort(io, e.code());
            throw e;
        }
        if (peerConfirm.err != PairWire.ERR_NONE) {
            throw new PairException(peerConfirm.err, "电脑报告失败（" + peerConfirm.err + "）");
        }

        // ---- 2. 验电脑的 proof（身份 + 二维码密钥，一次验完） ----
        byte[] peerProof = PairQrCrypto.proof(secret, PairQrCrypto.ROLE_PC, t);
        if (!PairIdentity.verify(hello.statPub, peerProof, peerConfirm.sig)) {
            // 验不过只有三种可能：对面没有那把二维码密钥、对面不是它自称的那台身份、
            // 或者两端算出的 T 不同（有人改了 HELLO/REPLY 的字节）。
            // 三种都不许继续，**更不许先记下来再说** —— 那就是把未验证的身份落进信任表。
            PairException e = new PairException(PairWire.PE_BAD_SIGNATURE,
                    "电脑的扫码证明验证失败（二维码密钥或身份签名对不上）");
            abort(io, e.code());
            throw e;
        }

        // ---- 3. 原子消费一次性授权（在写信任表之前，且只在验证通过之后） ----
        if (!credential.consume()) {
            // 到这说明同一枚码已经有一条连接走完了验证。可能是用户在电脑上点了两次、
            // 也可能是有人在重放同一段握手。两种都不该产生第二次信任。
            PairException e = new PairException(PairWire.PE_REVOKED,
                    "这枚扫码授权已经被用掉了（或已过期），请重新出码扫码");
            abort(io, e.code());
            throw e;
        }

        // ---- 4. 回自己的 CONFIRM（角色字节必须与电脑那份不同） ----
        byte[] myProof = PairQrCrypto.proof(secret, PairQrCrypto.ROLE_PHONE, t);
        try {
            io.writeFully(PairWire.encodeConfirm(identity.sign(myProof), PairWire.ERR_NONE));
        } catch (GeneralSecurityException e) {
            PairException pe = new PairException(PairWire.PE_IO, "本机签名失败", e);
            abort(io, pe.code());
            throw pe;
        }

        // ---- 5. 到这里才算配对成功，信任表才允许落盘 ----
        boolean newlyPaired = trust.add(peerFingerprint, hello.name, now);
        try {
            trust.save();
        } catch (IOException e) {
            // 授权已经消费掉了，但信任表没写进去：这一次连接必须失败（否则上层会以为
            // 下次还能连），用户重新扫码即可 —— 磁盘问题不会因为"先放行"而变好。
            throw new IOException("扫码配对成功但信任表写入失败：" + e.getMessage(), e);
        }

        Result result = new Result();
        result.prk = keys.prk;
        result.c2s = keys.c2s;
        result.s2c = keys.s2c;
        result.sasCode = keys.sasCode;
        result.nprefixC2s = keys.nprefixC2s;
        result.nprefixS2c = keys.nprefixS2c;
        result.peerStatPub = hello.statPub;
        result.peerFingerprint = peerFingerprint;
        result.peerName = hello.name;
        result.newlyPaired = newlyPaired;
        result.qr = true;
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
