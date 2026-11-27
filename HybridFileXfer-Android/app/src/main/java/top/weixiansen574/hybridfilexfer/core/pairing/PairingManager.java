package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.IOException;
import java.security.GeneralSecurityException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicBoolean;

import top.weixiansen574.nio.DataByteChannel;

/**
 * 配对连接的「交接」：accept 线程把连接交给后台跑，自己立刻回去接下一台电脑。
 *
 * <p>为什么必须有这一层：手机只有**一个** accept 线程（控制通道和传输通道共用一个端口，
 * 靠分类区分）。用户盯着 6 位码思考的那 180 秒里，如果还握着 accept 线程，其他电脑就连不上、
 * 传输也起不来 —— 表现是「一配对，全家断网」。
 *
 * <p>同一时刻只允许**一条**配对（§5.14）：第 2 条请求立刻回 {@link PairWire#PE_BUSY} 并关闭，
 * 否则一台电脑能被刷出一排对话框。
 *
 * <p>这个类不关闭任何 socket：谁打开、谁关闭。配对中的连接由 {@link Pending} 持有，
 * 调用方的关闭路径必须先问 {@link Pending#ownsChannel()}。
 */
public final class PairingManager {
    /**
     * 20 秒握手守卫的「单独续期」口子。
     *
     * <p>注意：**不改全局 20s**。普通连接连不上就该 20 秒报错；把全局改成 180 秒等于拿一个
     * 功能换掉整个产品的失败反馈。只有「已进入配对等待」这一条连接才续期，且只在这里续。
     */
    public interface Guard {
        /** 把这条连接的兜底关闭时刻往后推。 */
        void holdFor(int ms);

        /** 配对结束（成功/失败都算）时恢复原样。 */
        void release();
    }

    /** 一条进行中的配对。 */
    public static final class Pending {
        private final AtomicBoolean done = new AtomicBoolean();
        private volatile Throwable error;
        private volatile PairHandshake.Result result;
        private volatile Future<?> future;

        /** 这条连接现在归配对任务所有：调用方的关闭路径要跳过它。 */
        public boolean ownsChannel() {
            return !done.get();
        }

        public boolean isDone() {
            return done.get();
        }

        public Throwable error() {
            return error;
        }

        public PairHandshake.Result result() {
            return result;
        }

        void attach(Future<?> future) {
            this.future = future;
        }

        void finish(PairHandshake.Result result, Throwable error) {
            this.result = result;
            this.error = error;
            done.set(true);
        }

        /** 只是等一等，不阻塞 accept 线程（只有调试/关停时才会有人这么等）。 */
        public boolean await(int ms) {
            Future<?> f = future;
            if (f == null) {
                return done.get();
            }
            try {
                f.get(ms, java.util.concurrent.TimeUnit.MILLISECONDS);
            } catch (Exception ignored) {
            }
            return done.get();
        }
    }

    private final ExecutorService workers;
    private final Object lock = new Object();
    private Pending pending;

    public PairingManager(ExecutorService workers) {
        this.workers = workers;
    }

    public boolean isBusy() {
        synchronized (lock) {
            return pending != null && !pending.isDone();
        }
    }

    /** 当前那条配对（没有就是 null）；调用方的关闭路径用它判断「这条连接是不是别人的」。 */
    public Pending current() {
        synchronized (lock) {
            return pending;
        }
    }

    /**
     * 交接一条连接给配对任务。**在 accept 线程上调用，立刻返回**。
     *
     * <p>守卫的续期发生在这里，而不是在任务里：任务可能排队，而 20 秒是这几百毫秒里就要
     * 处理掉的事 —— 晚一步，socket 已经被守卫关掉了，配对还没开始就失败。
     */
    public Pending begin(DataByteChannel io, Guard guard, PairIdentity identity,
                         PairTrustStore trust, PairHandshake.Confirmer confirmer,
                         PairHandshake.Timeouts timeouts, long now) {
        Pending created = new Pending();
        synchronized (lock) {
            pending = created;
        }
        if (guard != null) {
            guard.holdFor(timeouts.pairPendingMs + 5_000);
        }
        created.attach(workers.submit(() -> {
            PairHandshake.Result result = null;
            Throwable error = null;
            try {
                result = PairHandshake.respond(io, identity, trust, confirmer, timeouts, now);
            } catch (Throwable e) {
                // 这里吞掉异常是对的：配对失败是常态（用户点拒绝、对方放弃），
                // 结果通过 Pending 交给上层决定怎么记日志，线程池不该因为一次拒绝就炸。
                error = e;
            } finally {
                created.finish(result, error);
                if (guard != null) {
                    guard.release();
                }
                synchronized (lock) {
                    if (pending == created) {
                        pending = null;
                    }
                }
            }
        }));
        return created;
    }

    /**
     * 忙线拒绝：读掉对方的 HELLO，回一条 err=PE_BUSY 的 REPLY。
     *
     * <p>必须**先读 HELLO**：不读就回话再关 socket，接收队列里还有数据，关闭会发 RST，
     * 我们刚写的 REPLY 会被丢掉 —— 对端只看到「连接被重置」，然后每 3 秒重试一次，
     * 伪装成「网络不稳定」（LESSONS L21）。
     *
     * <p>回完不关 socket：调用方负责「半关写方向 → 读尽残余 → 关闭」。
     */
    public void refuse(DataByteChannel io, PairIdentity identity, PairHandshake.Timeouts timeouts)
            throws IOException, GeneralSecurityException, PairException {
        io.setReadTimeout(Math.min(500, timeouts.confirmMs));
        PairWire.Message hello;
        try {
            hello = PairWire.read(io);
        } catch (IOException e) {
            // 对方连 HELLO 都没发全就走人：没有可回应的对象，交给调用方关连接。
            return;
        }
        if (hello.tag != PairWire.TAG_HELLO) {
            return;
        }
        byte[] nonce = new byte[PairWire.NONCE_LEN];
        new java.security.SecureRandom().nextBytes(nonce);
        java.security.KeyPair eph = PairCrypto.generateEphemeral();
        io.writeFully(PairWire.encodeReply(0, PairCrypto.rawPublic(eph.getPublic()),
                identity.publicRaw(), nonce, "busy", PairWire.PE_BUSY));
    }
}
