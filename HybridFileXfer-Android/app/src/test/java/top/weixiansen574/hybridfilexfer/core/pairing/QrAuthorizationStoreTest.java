package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNotSame;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertSame;
import static org.junit.Assert.assertTrue;

import org.junit.After;
import org.junit.Before;
import org.junit.Test;

import java.net.InetAddress;
import java.util.Arrays;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * 扫码授权表的状态机用例（3.9.2）。
 *
 * <p>这张表是"扫码凭据只值一次"的全部实现，所以每个出口都单独守一次：
 * 挂上、查到、消费（恰好一次）、撤销（只撤自己那一枚）、过期、被顶掉。
 *
 * <p>进程级单例是产品路径本身（界面挂、accept 线程查），用例直接测它，
 * 每个用例前后 {@link QrAuthorizationStore#resetForTest()} 清干净。
 */
public class QrAuthorizationStoreTest {

    private static final byte[] SECRET_A = filled((byte) 0xa1);
    private static final byte[] SECRET_B = filled((byte) 0xb2);
    private static final long T0 = 1_000_000L;

    private QrAuthorizationStore store;

    private static byte[] filled(byte v) {
        byte[] out = new byte[PairQrCrypto.SECRET_LEN];
        Arrays.fill(out, v);
        return out;
    }

    private static InetAddress addr(String literal) throws Exception {
        return InetAddress.getByName(literal);
    }

    @Before
    public void setUp() {
        store = QrAuthorizationStore.get();
        store.resetForTest();
    }

    @After
    public void tearDown() {
        store.resetForTest();
    }

    // ------------------------------------------------------------------
    // stage / findFor
    // ------------------------------------------------------------------

    /** 挂上之后立刻能查到，密钥原样、地址原样。 */
    @Test
    public void stagedGrantIsFoundAndKeepsSecretCopy() throws Exception {
        InetAddress pc = addr("192.168.3.20");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0);

        assertNotNull(grant);
        assertEquals(pc, grant.host());
        assertEquals(5740, grant.phonePort());
        assertTrue(Arrays.equals(SECRET_A, grant.secret()));
        assertEquals(T0 + QrAuthorizationStore.DEFAULT_TTL_MS, grant.expiresAt());
        assertTrue(store.hasLiveGrant(T0));
        assertSame(grant, store.findFor(pc, T0));
    }

    /**
     * {@code stage} 返回的必须是**新挂上的那一枚**。
     *
     * <p>这是撤销语义的地基：调用方拿返回值去 {@link QrAuthorizationStore#revoke}。
     * 若返回被顶掉的那枚，报到失败时撤销会落在旧凭据上（空操作），新挂上的那枚反而
     * 留在表里等人来连 —— "报到失败了，却还能被连上"。
     */
    @Test
    public void stageReturnsTheNewGrantNotTheDisplacedOne() throws Exception {
        InetAddress pc = addr("192.168.3.21");
        QrAuthorizationStore.Grant first = store.stage(SECRET_A, pc, 5740, T0);
        QrAuthorizationStore.Grant second = store.stage(SECRET_B, pc, 5740, T0 + 1);

        assertNotSame("stage 返回了被顶掉的那一枚", first, second);
        assertTrue(second.serial() > first.serial());
        assertTrue(Arrays.equals(SECRET_B, second.secret()));
        assertSame("查到的应该正是 stage 刚返回的那一枚", second, store.findFor(pc, T0 + 1));
    }

    /** 旧的（被顶掉的）那枚从此一律无效：既不能查、也不能消费、也不能撤销。 */
    @Test
    public void displacedGrantIsDeadInEveryDirection() throws Exception {
        InetAddress pc = addr("192.168.3.22");
        QrAuthorizationStore.Grant first = store.stage(SECRET_A, pc, 5740, T0);
        QrAuthorizationStore.Grant second = store.stage(SECRET_B, pc, 5740, T0 + 1);

        assertFalse(store.consume(first));
        assertFalse("撤销旧那枚不该成功（它已经不在表里）", store.revoke(first));
        assertSame("撤销旧那枚不该把新的那枚一起撤掉", second, store.findFor(pc, T0 + 1));
        // 消费用**同一时刻**判：T0 + 2 相对 T0 起算的默认 TTL 仍是有效期内。
        // （stage 的 now 是"挂上的时刻"，expiresAt = now + TTL，别拿它当 TTL 的起点换算。）
        assertTrue(store.consumeAt(second, T0 + 2));
    }

    /** 地址严格相等：别的电脑、回环、取不到地址，一律查不到。 */
    @Test
    public void findForRequiresExactAddressMatch() throws Exception {
        InetAddress pc = addr("192.168.3.30");
        store.stage(SECRET_A, pc, 5740, T0);

        assertNotNull(store.findFor(addr("192.168.3.30"), T0));
        assertNull("同一网段的另一台电脑竟然查到了授权",
                store.findFor(addr("192.168.3.31"), T0));
        assertNull("回环地址不该被当成通配", store.findFor(addr("127.0.0.1"), T0));
        assertNull("取不到对端地址时不该放行", store.findFor(null, T0));
    }

    /** 授权没记地址（host=null）时也判失败：地址限定不因"记不下"而降级。 */
    @Test
    public void grantWithoutHostNeverMatches() throws Exception {
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, null, 5740, T0);
        assertNull(store.findFor(addr("192.168.3.30"), T0));
        assertNotNull(grant);
        // 表里仍然"有"这一枚（hasLiveGrant 只看时间与状态），但谁都匹配不上 —— 也就是没人能用
        assertTrue(store.hasLiveGrant(T0));
    }

    // ------------------------------------------------------------------
    // consume
    // ------------------------------------------------------------------

    /** 消费恰好一次：第二次拿到 false。 */
    @Test
    public void consumeSucceedsExactlyOnce() throws Exception {
        InetAddress pc = addr("192.168.3.40");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0);

        assertTrue(store.consumeAt(grant, T0));
        assertFalse(store.consumeAt(grant, T0));
        assertFalse("已消费的授权不该还能被查到", store.hasLiveGrant(T0));
        assertNull(store.findFor(pc, T0));
    }

    /** 过期之后不许消费：这条判断必须在 consume 里自己做（查与消费之间隔着整个握手）。 */
    @Test
    public void expiredGrantCannotBeConsumed() throws Exception {
        InetAddress pc = addr("192.168.3.41");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0, 1000);

        assertNotNull("还没过期时应该能查到", store.findFor(pc, T0 + 999));
        assertFalse("过期之后竟然还能消费", store.consumeAt(grant, T0 + 1000));
        assertFalse(store.consumeAt(grant, T0 + 5000));
        assertNull(store.findFor(pc, T0 + 1000));
    }

    /** 撤销之后不许消费。 */
    @Test
    public void revokedGrantCannotBeConsumed() throws Exception {
        InetAddress pc = addr("192.168.3.42");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0);

        assertTrue(store.revoke(grant));
        assertFalse(store.consumeAt(grant, T0));
        assertNull(store.findFor(pc, T0));
        assertFalse(store.hasLiveGrant(T0));
    }

    /**
     * 并发消费只有一条能赢。
     *
     * <p>这就是"同一枚码被两台电脑同时用 / 同一台快速重试不得产生第二份信任"的实测版：
     * 16 条线程同时抢，恰好 1 条 true。
     */
    @Test
    public void concurrentConsumeHasExactlyOneWinner() throws Exception {
        InetAddress pc = addr("192.168.3.43");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0);

        final int threads = 16;
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        CountDownLatch start = new CountDownLatch(1);
        CountDownLatch done = new CountDownLatch(threads);
        AtomicInteger wins = new AtomicInteger();
        for (int i = 0; i < threads; i++) {
            pool.submit(() -> {
                try {
                    start.await(5, TimeUnit.SECONDS);
                    if (store.consumeAt(grant, T0)) {
                        wins.incrementAndGet();
                    }
                } catch (InterruptedException ignored) {
                    Thread.currentThread().interrupt();
                } finally {
                    done.countDown();
                }
            });
        }
        start.countDown();
        assertTrue("并发消费没在 10 秒内跑完", done.await(10, TimeUnit.SECONDS));
        pool.shutdownNow();

        assertEquals("并发消费出现了不止一个赢家", 1, wins.get());
    }

    // ------------------------------------------------------------------
    // revoke / sweep
    // ------------------------------------------------------------------

    /**
     * 撤销只撤**自己那一枚**：用户已经重扫（新的一枚已挂上）时，旧那枚的失败回调
     * 不能把新的那枚一起撤掉。
     */
    @Test
    public void revokeOnlyTouchesItsOwnGrant() throws Exception {
        InetAddress pc = addr("192.168.3.50");
        QrAuthorizationStore.Grant stale = store.stage(SECRET_A, pc, 5740, T0);
        QrAuthorizationStore.Grant fresh = store.stage(SECRET_B, pc, 5740, T0 + 1);

        assertFalse("旧那枚的撤销竟然成功了", store.revoke(stale));
        assertSame("新那枚被旧那枚的回调撤掉了", fresh, store.findFor(pc, T0 + 1));
        assertTrue(store.revoke(fresh));
        assertNull(store.findFor(pc, T0 + 1));
    }

    /** revokeCurrent 清表并返回被撤掉的那一枚（用户退出扫码流程）。 */
    @Test
    public void revokeCurrentClearsAndReturnsIt() throws Exception {
        InetAddress pc = addr("192.168.3.51");
        QrAuthorizationStore.Grant grant = store.stage(SECRET_A, pc, 5740, T0);
        QrAuthorizationStore.Grant removed = store.revokeCurrent();
        assertSame(grant, removed);
        assertNull(store.findFor(pc, T0));
        assertNull(store.revokeCurrent());
    }

    /** sweep 只清掉已经没用的条目。 */
    @Test
    public void sweepDropsDeadGrantsOnly() throws Exception {
        InetAddress pc = addr("192.168.3.52");
        QrAuthorizationStore.Grant live = store.stage(SECRET_A, pc, 5740, T0);
        store.sweep(T0);
        assertSame(live, store.findFor(pc, T0));

        store.sweep(T0 + QrAuthorizationStore.DEFAULT_TTL_MS);
        assertNull(store.peek());
        assertFalse(store.hasLiveGrant(T0 + QrAuthorizationStore.DEFAULT_TTL_MS));
    }

    /** 密钥快照隔离：改外面的数组、改拿到的副本，都不能影响表里的那一枚。 */
    @Test
    public void secretIsDefensivelyCopiedBothWays() throws Exception {
        InetAddress pc = addr("192.168.3.53");
        byte[] mutable = filled((byte) 0xc3);
        QrAuthorizationStore.Grant grant = store.stage(mutable, pc, 5740, T0);
        Arrays.fill(mutable, (byte) 0x00);
        assertTrue(Arrays.equals(filled((byte) 0xc3), grant.secret()));

        byte[] fromGrant = grant.secret();
        Arrays.fill(fromGrant, (byte) 0x00);
        assertTrue(Arrays.equals(filled((byte) 0xc3), grant.secret()));
        assertTrue(Arrays.equals(filled((byte) 0xc3), store.findFor(pc, T0).secret()));
    }

    /** 坏密钥（长度不对）在 stage 时就该炸，而不是留一枚"永远验不过"的授权在表里。 */
    @Test
    public void stageRejectsWrongSecretLength() throws Exception {
        InetAddress pc = addr("192.168.3.54");
        for (int len : new int[]{0, 16, 31, 33, 64}) {
            try {
                store.stage(new byte[len], pc, 5740, T0);
                org.junit.Assert.fail(len + " 字节的密钥竟然挂上了");
            } catch (IllegalArgumentException expected) {
                // 期望
            }
        }
        assertNull("失败的 stage 不该在表里留下东西", store.peek());
    }

    /** describe 不打印密钥（只打印地址/剩余时间/状态）。 */
    @Test
    public void describeNeverLeaksSecret() throws Exception {
        InetAddress pc = addr("192.168.3.55");
        store.stage(SECRET_A, pc, 5740, T0);
        String text = store.describe(T0);
        assertTrue(text.contains("192.168.3.55"));
        assertFalse("诊断文案里出现了密钥内容的影子", text.contains("a1a1a1"));
    }
}
