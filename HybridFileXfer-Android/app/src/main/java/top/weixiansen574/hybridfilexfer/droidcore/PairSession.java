package top.weixiansen574.hybridfilexfer.droidcore;

import android.content.Context;

import java.io.File;
import java.io.IOException;
import java.security.GeneralSecurityException;

import top.weixiansen574.hybridfilexfer.Config;
import top.weixiansen574.hybridfilexfer.core.HFXLog;
import top.weixiansen574.hybridfilexfer.core.pairing.PairChannelRegistry;
import top.weixiansen574.hybridfilexfer.core.pairing.PairException;
import top.weixiansen574.hybridfilexfer.core.pairing.PairHandshake;
import top.weixiansen574.hybridfilexfer.core.pairing.PairIdentity;
import top.weixiansen574.hybridfilexfer.core.pairing.PairTrustStore;
import top.weixiansen574.hybridfilexfer.core.pairing.PairingHub;
import top.weixiansen574.hybridfilexfer.core.pairing.UiPairingConfirmer;
import top.weixiansen574.nio.DataByteChannel;

/**
 * 一次会话的配对上下文：把"开关 + 身份 + 信任表 + 确认界面"装配成一个对象。
 *
 * <p>为什么要有这一层：{@code HFXServer} 在用 Context（它是纯协议层，连 Android 都不该认识），
 * 而配对需要磁盘上的身份密钥和信任表。把装配放在这里，{@code HFXServer} 只收一个
 * {@code PairSession}：**非空 = 本次会话要配对并加密，null = 一次字节都不能变**。
 * 那个 null 就是"309 行为不变"的唯一判定点。
 *
 * <p>开关关着时 {@link #load} 直接返回 null，而且**不建目录、不读文件、不生成密钥** ——
 * 和电脑端 wire.rs 里"纪律 1：开关关 = 一字不差"同一条规矩：关着的时候连磁盘都不该碰。
 */
public class PairSession {

    /** 身份/信任表所在目录（应用私有目录下）。 */
    private static final String DIR_NAME = "pairing";

    /**
     * 等用户点确认的上限。
     *
     * <p>60 秒而不是握手默认的 180 秒：确认框是应用自己的界面，用户就在屏幕前，
     * 一分钟不点基本等于"人不在"。等太久只会占着 {@code PairingHub} 那一个槽，
     * 让后来真正想连的电脑一直被 PE_BUSY 拒掉。
     */
    private static final int UI_CONFIRM_MS = 60_000;
    private static final int BASE_HANDSHAKE_GUARD_MS = 20_000;

    /** 配对需要给用户核对六位码留时间，普通握手保持原有的兜底时限。 */
    public static long handshakeGuardTimeoutMs(boolean pairingEnabled) {
        return BASE_HANDSHAKE_GUARD_MS + (pairingEnabled ? UI_CONFIRM_MS : 0);
    }

    private final PairIdentity identity;
    private final PairTrustStore trust;
    private final PairHandshake.Confirmer confirmer;

    /**
     * 给用例用的构造口：{@code HFXServer} 的接线要不要真的执行，只能在 JVM 上验，
     * 而验的时候不能有 Context（也就没法 {@link #load}）。所以留一个能被子类替换
     * {@link #handshake} 的构造口 —— 用例注入固定的 KAT 密钥，再用同一把密钥解
     * 控制通道上的字节。产品路径永远走 {@link #load}。
     */
    protected PairSession(PairIdentity identity, PairTrustStore trust,
                          PairHandshake.Confirmer confirmer) {
        this.identity = identity;
        this.trust = trust;
        this.confirmer = confirmer;
    }

    /**
     * 按当前设置装配一次会话的配对上下文。
     *
     * @return 开关关着 → {@code null}（调用方必须保持明文老路径，逐字节不变）
     * @throws IOException 开关开着、但身份/信任表读不出来
     */
    public static PairSession load(Context context) throws IOException {
        if (context == null || !Config.getInstance(context).isPairingEnabled()) {
            return null;
        }
        File dir = new File(context.getFilesDir(), DIR_NAME);
        try {
            PairIdentity identity = PairIdentity.loadOrCreate(dir);
            PairTrustStore trust = PairTrustStore.load(dir);
            UiPairingConfirmer confirmer = new UiPairingConfirmer(
                    PairingHub.requests(), PairingHub.foreground(), new UiPairingConfirmer.Logger() {
                @Override
                public void log(String message) {
                    HFXLog.d(message);
                }
            });
            return new PairSession(identity, trust, confirmer);
        } catch (IOException | GeneralSecurityException e) {
            // **绝不在这里退回明文**：开关是用户打开的，身份读不出来就把这条连接判失败。
            // 若这里"降级成 null"，攻击者只要让身份文件读不出来（改坏权限、占满磁盘），
            // 就能把所有连接强制打回明文 —— 那正是 fail closed 要防的降级攻击。
            throw new IOException("配对已开启，但身份/信任表加载失败：" + e.getMessage(), e);
        }
    }

    /** 在控制通道上跑完 PAIR 握手；失败抛 IOException（调用方关连接，不得降级）。 */
    public PairHandshake.Result handshake(DataByteChannel io) throws IOException {
        PairHandshake.Timeouts timeouts = new PairHandshake.Timeouts();
        timeouts.pairPendingMs = UI_CONFIRM_MS;
        try {
            return PairHandshake.respond(io, identity, trust, confirmer, timeouts,
                    System.currentTimeMillis());
        } catch (PairException e) {
            // 协议层拒绝（未知设备 / 码不一致 / 用户取消）：respond 已经写过 ABORT，
            // 这里只把它翻译成本次连接失败，交给调用方关连接
            throw new IOException("配对失败：" + e.getMessage(), e);
        } catch (GeneralSecurityException e) {
            throw new IOException("配对失败（密码学）：" + e.getMessage(), e);
        }
    }

    /** 用握手结果的 prk 建准入表：每条传输通道从这里领自己的密钥。 */
    public PairChannelRegistry newRegistry(PairHandshake.Result result) throws IOException {
        return new PairChannelRegistry(result.prk, result.nprefixC2s, result.nprefixS2c);
    }
}
