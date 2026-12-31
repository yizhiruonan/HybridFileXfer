package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.nio.charset.StandardCharsets;

/**
 * 分类器对扫码控制头（HFXQ）的裁决表（3.9.2）。
 *
 * <p>HFXQ 与 HFXC 只差最后一个字节，但它决定了"这条连接走不走扫码认证"。
 * 判据写错的方向有两个，都很难在真机上发现：
 * <ul>
 *   <li>松一点（没有邀请也认成控制通道）：一个能发 4 字节的程序就能把手机拉进一次
 *       握手里 —— 那是一次没被邀请的认证尝试；</li>
 *   <li>紧一点（有邀请也不认）：扫码永远连不上，现象是"手机端一点反应都没有"。</li>
 * </ul>
 * 所以这张表整张跑一遍，每一格都写明期望。
 */
public class PairHeaderQrTest {

    private static final byte[] HFXC = {'H', 'F', 'X', 'C'};
    private static final byte[] HFXQ = {'H', 'F', 'X', 'Q'};
    private static final byte[] HFXT = {'H', 'F', 'X', 'T'};

    private static byte[] header(byte[] magic) {
        byte[] buf = new byte[PairHeader.LEN];
        System.arraycopy(magic, 0, buf, 0, 4);
        return buf;
    }

    /** 4 个字节就是全部判据；多一个字节少一个字节都不算。 */
    @Test
    public void recognizesQrMagicExactly() {
        assertTrue(PairHeader.isQrControlHeader(header(HFXQ)));
        assertTrue(PairHeader.isControlQr(header(HFXQ), PairHeader.LEN));

        assertFalse("HFXC 不该被认成扫码头", PairHeader.isQrControlHeader(header(HFXC)));
        assertFalse("HFXT 不该被认成扫码头", PairHeader.isQrControlHeader(header(HFXT)));
        assertFalse("小写 q 不该被认成扫码头",
                PairHeader.isQrControlHeader(header(new byte[]{'H', 'F', 'X', 'q'})));
        assertFalse(PairHeader.isQrControlHeader(null));
        assertFalse("长度不够时不该判为扫码头",
                PairHeader.isControlQr(header(HFXQ), 3));
    }

    /** 与 controlQrMagic() 的对外暴露一致（上层要拿它做字节比较/日志）。 */
    @Test
    public void controlQrMagicIsExposed() {
        assertArrayEquals(HFXQ, PairHeader.controlQrMagic());
        assertFalse("对外暴露的是副本", PairHeader.controlQrMagic() == PairHeader.controlQrMagic());
    }

    /** 有有效邀请：HFXQ → 控制通道。 */
    @Test
    public void qrControlWithLiveInviteIsControl() {
        assertEquals(PairHeader.VERDICT_CONTROL_QR,
                PairHeader.classify(header(HFXQ), PairHeader.LEN, true, true));
    }

    /**
     * **没有**邀请时，HFXQ 与乱码同等对待（= 坏连接）。
     *
     * <p>这一格是本次改动的安全落点：没有一枚活着的授权时，谁发 HFXQ 都只能得到
     * "这条连接不成立"，而不是一次握手。
     */
    @Test
    public void qrControlWithoutInviteIsNoise() {
        assertEquals(PairHeader.VERDICT_INVALID,
                PairHeader.classify(header(HFXQ), PairHeader.LEN, true, false));
    }

    /**
     * 没有邀请时，即便**普通配对开着**（boundWanted=true，代表懂配对的会话在跑），
     * HFXQ 也不能偷偷降级成 HFXC 的控制通道。
     *
     * <p>这正是"HFXQ 必须被保留下来、并且在没有邀请时被拒"的那条要求：分类器按
     * magic 分开判，两者永不互相顶替。
     */
    @Test
    public void qrControlNeverFallsBackToPlainControl() {
        int plain = PairHeader.classify(header(HFXC), PairHeader.LEN, true, false);
        int qrNoInvite = PairHeader.classify(header(HFXQ), PairHeader.LEN, true, false);
        assertTrue("前提：普通控制头在有配对时算控制通道", plain == PairHeader.VERDICT_CONTROL);
        assertEquals("扫描头在没有邀请时应判噪声，而不是退回普通控制",
                PairHeader.VERDICT_INVALID, qrNoInvite);
        assertFalse(plain == qrNoInvite);
    }

    /** HFXC 的行为一个字节都没变：有/无 boundWanted 各自维持原判据。 */
    @Test
    public void plainControlVerdictsUnchanged() {
        assertEquals(PairHeader.VERDICT_CONTROL,
                PairHeader.classify(header(HFXC), PairHeader.LEN, true, false));
        assertEquals(PairHeader.VERDICT_CONTROL,
                PairHeader.classify(header(HFXC), PairHeader.LEN, true, true));
        assertEquals(PairHeader.VERDICT_CONTROL,
                PairHeader.classify(header(HFXC), PairHeader.LEN, false, false));
        assertEquals(PairHeader.VERDICT_CONTROL,
                PairHeader.classify(header(HFXC), PairHeader.LEN, false, true));
    }

    /** HFXT 的裁决不受"有没有扫码邀请"影响（扫码邀请只对 HFXQ 有意义）。 */
    @Test
    public void transferHeaderVerdictsIgnoreQrInvite() {
        int withoutInvite = PairHeader.classify(header(HFXT), PairHeader.LEN, false, false);
        int withInvite = PairHeader.classify(header(HFXT), PairHeader.LEN, false, true);
        assertEquals(withoutInvite, withInvite);
        assertFalse("普通传输头不该因为一条扫码邀请变成控制通道",
                withInvite == PairHeader.VERDICT_CONTROL || withInvite == PairHeader.VERDICT_CONTROL_QR);
    }

    /** 四个判据码互不相同（上层 switch 靠它分派）。 */
    @Test
    public void verdictCodesAreDistinct() {
        int[] codes = {
                PairHeader.VERDICT_CONTROL,
                PairHeader.VERDICT_CONTROL_QR,
                PairHeader.VERDICT_HFXT_PARTIAL,
                PairHeader.VERDICT_TRANSFER_BOUND,
                PairHeader.VERDICT_SILENT,
                PairHeader.VERDICT_INVALID,
        };
        for (int i = 0; i < codes.length; i++) {
            for (int j = i + 1; j < codes.length; j++) {
                assertFalse("裁决码重复：" + codes[i], codes[i] == codes[j]);
            }
        }
    }

    /** 做题用的辅助：字符串形式的 magic 与字节形式一致（防手抄错）。 */
    @Test
    public void magicStringsMatchBytes() {
        assertArrayEquals(HFXQ, "HFXQ".getBytes(StandardCharsets.US_ASCII));
        assertArrayEquals(HFXC, "HFXC".getBytes(StandardCharsets.US_ASCII));
        assertEquals(4, PairHeader.LEN - 29);
    }
}
