package top.weixiansen574.hybridfilexfer.droidcore;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.util.ArrayDeque;

import top.weixiansen574.hybridfilexfer.core.pairing.PairHeader;
import top.weixiansen574.hybridfilexfer.core.pairing.QrAuthorizationStore;

/**
 * 共享监听套接字上的"连接分类器"。
 *
 * <p>手机同时接多台电脑时，所有电脑的控制通道和传输通道都连到同一个端口，而协议里
 * 没有字段能区分「这是另一台电脑的控制通道」还是「当前电脑的传输通道」。唯一可靠的
 * 区分方法是看连接建立后谁先说话：
 *
 * <ul>
 *   <li>控制通道：TCP 连上后立刻写出 "HFXC" 协议头（4 字节）；</li>
 *   <li>传输通道：握手全部完成之前一个字节都不发（参见 session.rs / HFXClient）。</li>
 * </ul>
 *
 * <p>所以每 accept 到一个连接，先观察一小段时间（{@link #CLASSIFY_WINDOW_MS}）：
 * 看到协议头就是控制通道，始终安静就是传输通道。控制通道被暂存起来，等当前会话
 * 握手结束后再处理，绝不会被错当成传输通道。
 *
 * <p>只在监听线程（ServerService 的 accept 循环）里使用，本身不是线程安全的。
 */
public class ServerListener implements AutoCloseable {

    /**
     * 判断"这个连接有没有先说话"的观察窗口。控制通道的协议头是连上后立刻写出的
     * （同一台机器上实测 1ms 内就到），100ms 已经是二十倍余量。
     *
     * <p>这个窗口是**按通道串行付**的：14 条通道 × 400ms = 5.6 秒，全花在"等安静"上，
     * 用户看到的就是"插上线要等好几秒才连上"。压到 100ms 后同样 14 条只要 1.4 秒，
     * 而控制通道几乎不可能超过 100ms 还不说话（真要超了，也只是别的电脑刚接入那种极少数情况，
     * 电脑端会自己重连）。
     */
    private static final int CLASSIFY_WINDOW_MS = 100;
    /**
     * 协议头已经开始到达之后，最多再等多久读齐剩下的字节。
     *
     * <p>协议头一共就 4 个字节（"HFXC"），正常连接是毫秒级到齐的。但「有没有说话」
     * 和「说完了没有」是两件事：电脑端连着写「协议头 + 版本号」两次，中间隔着几个系统
     * 调用；这条 TCP 又可能经 adb forward / 蓝牙 / USB 网络共享中转。系统一忙
     * （Wi-Fi 正在切换、刚断线重连那一两秒），4 字节完全可能拆成两段、隔几十毫秒才到齐。
     */
    private static final int HEADER_COMPLETE_MS = 2000;
    /** 读到一半之后，连续这么久没有新字节，才认定这条连接坏了 */
    private static final int HEADER_STALL_MS = 500;
    private static final int ACCEPT_POLL_MS = 20;
    /** 暂存的控制通道上限：超出说明有人在反复重连，直接关掉避免堆积 */
    private static final int MAX_STASHED = 8;

    private static final int KIND_CONTROL = 1;
    private static final int KIND_TRANSFER = 2;
    private static final int KIND_INVALID = 3;
    private static final int KIND_CLOSED = 4;
    /**
     * 说 {@code HFXT} 的传输通道（319 起的新电脑端）。
     *
     * <p>它与 KIND_TRANSFER 的区别只有一个，但很关键：报头已经把这条连接**绑定到具体 cid**
     * 和一把盐上了，所以它不能当"静默传输通道"用 —— 那种连接的第 5 个字节就应该按
     * 记录层（{u8 type}{u32 len}）解析。混用的后果不是"报错"，而是两端各自按自己的理解
     * 解析同一串字节，然后永远对不上。
     */
    private static final int KIND_TRANSFER_BOUND = 5;

    /** 一条已经报过 HFXT 报头的传输通道：socket + 那 33 字节原文。 */
    public static final class SecureTransfer {
        public final SocketChannel socket;
        /** 33 字节报头原文（交给 {@link PairHeader#parse} 校验，分类器不替它解释语义）。 */
        public final byte[] header;

        SecureTransfer(SocketChannel socket, byte[] header) {
            this.socket = socket;
            this.header = header;
        }
    }

    /** 已经握手完成、等待接入的控制通道（协议头已经被读掉） */
    public static final class PendingControl {
        public final SocketChannel socket;
        public final byte[] header;

        PendingControl(SocketChannel socket, byte[] header) {
            this.socket = socket;
            this.header = header;
        }

        /**
         * 这条控制通道是不是**扫码配对**（HFXQ）。
         *
         * <p>判据只有一处：4 字节头本身。上面 {link #header} 就是它的原文，所以
         * "这条连接走哪条认证路"在分类阶段就已经定死 —— 不存在"先按普通配对试一试"。
         */
        public boolean isQrControl() {
            return PairHeader.isQrControlHeader(header);
        }
    }

    /** 本机现在有没有一枚有效的扫码邀请（HFXQ 只认它，与配对开关无关）。 */
    public interface QrInviteGate {
        boolean isLive();
    }

    private final ServerSocketChannel shared;
    /** 本机现在有没有一枚有效的扫码邀请（决定 HFXQ 算控制通道还是算坏连接）。 */
    private final QrInviteGate qrGate;
    private final ArrayDeque<PendingControl> stashed = new ArrayDeque<>();
    /**
     * 观察第一批字节用的缓冲。
     *
     * <p><b>为什么必须 ≥33 而不是 4</b>：传输通道的 HFXT 报头是 33 字节
     * （{@code b"HFXT" + cid + kcommit(8) + csalt(16) + conn_seq(4)}）。
     * 用 4 字节的缓冲时，magic 恰好能读到，剩下的 29 字节留在 socket 里 ——
     * 上层于是从"报头的第 5 个字节"开始当帧解析，整条连接从此错位。
     * 这种错误最坏的地方在于**两端各自的实现都是"对的"**，只是永远对不上，
     * 日志里只会看到"通道解不开"，看不出是缓冲少读了 29 字节。
     *
     * <p>控制通道（HFXC）仍然只消费前 4 字节，剩下的版本号留在 socket 里给握手套接。
     */
    private final ByteBuffer headerBuffer = ByteBuffer.allocate(PairHeader.LEN);
    /** 已登记的"有人在等加密通道"的条数（见 {@link #wantBoundTransfers(int)}）。 */
    private int boundTransfersWanted = 0;
    private final ArrayDeque<SecureTransfer> spareBoundTransfers = new ArrayDeque<>();

    /**
     * 304：取消后重建时，已经接入但还没被会话领走的传输通道。
     *
     * <p>以前空闲时收到"安静"连接（没先说协议头）一律当成上一轮的残留关掉。
     * 那个假设在重建时不成立：电脑收到 CANCEL 之后会立刻连一批新的传输通道过来，
     * 而这时手机这边还在等 CANCEL 的收尾，accept 线程照旧把它们关掉的话，
     * 重建就永远等不到通道（每一条都要等满超时才放弃）。
     *
     * <p>所以挂上"有人在等传输通道"的号之后，安静连接先留着等人来领；
     * 号撤销时（重建结束/超时）统一关掉。
     */
    private final ArrayDeque<SocketChannel> spareTransfers = new ArrayDeque<>();
    /** 当前有多少条传输通道被等着的会话预定了（>0 时安静连接不再丢弃） */
    private int transfersWanted = 0;
    private static final int MAX_SPARE = 16;

    /**
     * 挂上分类器。
     *
     * <p><b>监听套接字必须是非阻塞的</b>，所以这里显式设一次（已经是非阻塞时是幂等操作，
     * 不改变现有行为）：{@link #accept(long)} 靠 {@code accept()} 立刻返回 null 来轮询，
     * 再用 deadline 收尾。若套接字是阻塞的，一条被拒的连接处理完之后就会**卡死在
     * accept() 上** —— 这种卡不抛异常、不打日志，表现只是"下一条电脑连不进来"，
     * 排查时会一路怀疑网络。以前这是个隐式约定（靠调用方记得设），现在是构造的一部分。
     */
    public ServerListener(ServerSocketChannel shared) throws IOException {
        this(shared, new QrInviteGate() {
            @Override
            public boolean isLive() {
                // 产品路径：进程级的扫码授权表（界面挂、accept 线程查）。
                return QrAuthorizationStore.get().hasLiveGrant(System.currentTimeMillis());
            }
        });
    }

    /**
     * 同上，但由调用方决定"现在有没有扫码邀请"。
     *
     * <p>为什么要留这个口：分类器的判据表（包括"没有邀请时 HFXQ 与乱码同等对待"）是
     * 安全边界上最容易写错的一段，而产品路径那个判据要碰进程级状态。留一个注入点之后，
     * 判据表可以整张在 JVM 用例里跑（见 {@code PairHeaderTest} / {@code ServerListener} 的用例）。
     */
    public ServerListener(ServerSocketChannel shared, QrInviteGate qrGate) throws IOException {
        this.shared = shared;
        this.qrGate = qrGate;
        if (shared.isBlocking()) {
            shared.configureBlocking(false);
        }
    }

    /** 监听套接字是否处于本类要求的非阻塞模式（用例用它守住这条隐式约定）。 */
    public boolean isSharedNonBlocking() {
        return !shared.isBlocking();
    }

    /**
     * 取下一个控制通道；超时返回 null。
     * 空闲时偶发收到的"安静"连接（多半是上一轮会话残留的传输通道）直接关掉。
     */
    public PendingControl nextControl(long timeoutMs) throws IOException {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        while (System.currentTimeMillis() < deadline) {
            PendingControl pending = stashed.pollFirst();
            if (pending != null) {
                return pending;
            }
            SocketChannel socket = accept(deadline);
            if (socket == null) {
                continue;
            }
            int kind = classify(socket);
            if (kind == KIND_CONTROL) {
                return new PendingControl(socket, takeHeader());
            }
            // 304：有会话在等重建的传输通道时，安静连接先存着，别当成残留关掉
            if (kind == KIND_TRANSFER_BOUND && stashBoundTransfer(socket, takeBoundHeader())) {
                continue;
            }
            if (kind == KIND_TRANSFER && stashTransfer(socket)) {
                continue;
            }
            closeQuietly(socket);
        }
        return null;
    }

    // ------------------------------------------------------------------
    // 304：取消后重建传输通道
    // ------------------------------------------------------------------

    /** 会话准备重建：宣布要 count 条传输通道（在通知电脑之前调用） */
    public synchronized void wantTransfers(int count) {
        transfersWanted = Math.max(transfersWanted, Math.max(0, count));
    }

    /** 重建结束：撤销预定，把没人领的连接关掉 */
    public synchronized void endWantTransfers() {
        transfersWanted = 0;
        SocketChannel socket;
        while ((socket = spareTransfers.pollFirst()) != null) {
            closeQuietly(socket);
        }
    }

    /**
     * 会话线程取一条已经接入的传输通道；超时返回 null。
     *
     * <p>只在 accept 线程里 accept/分类，所以这里只能等 accept 线程把连接放进队列。
     * 等待期间不持有 this 的锁 —— 持有的话 accept 线程就进不来，连接永远进不了队列。
     */
    public SocketChannel takeTransferChannel(long timeoutMs) {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        do {
            synchronized (this) {
                SocketChannel socket = spareTransfers.pollFirst();
                if (socket != null) {
                    return socket;
                }
            }
            try {
                Thread.sleep(20);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return null;
            }
        } while (System.currentTimeMillis() < deadline);
        return null;
    }

    /** accept 线程：把一条安静的连接存进待领队列（没有预定或队列满时返回 false） */
    private synchronized boolean stashTransfer(SocketChannel socket) {
        if (transfersWanted <= 0 || spareTransfers.size() >= MAX_SPARE) {
            return false;
        }
        spareTransfers.addLast(socket);
        return true;
    }

    /**
     * 当前会话正在等一条传输通道。期间收到的控制通道（别的电脑刚连进来）先暂存，
     * 不会误当作传输通道；超时返回 null。
     */
    public SocketChannel takeTransfer(long timeoutMs) throws IOException {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        while (System.currentTimeMillis() < deadline) {
            SocketChannel socket = accept(deadline);
            if (socket == null) {
                continue;
            }
            int kind = classify(socket);
            if (kind == KIND_TRANSFER) {
                return socket;
            }
            if (kind == KIND_TRANSFER_BOUND) {
                // 这条老路径（"随便来一条传输通道"）是没有报头概念的调用方在用：
                // 报头已经被读掉了，交出去只会让对端从记录层中间开始解。
                closeQuietly(socket);
                continue;
            }
            if (kind == KIND_CONTROL) {
                PendingControl pending = new PendingControl(socket, takeHeader());
                if (stashed.size() < MAX_STASHED) {
                    stashed.addLast(pending);
                } else {
                    closeQuietly(socket);
                }
                continue;
            }
            closeQuietly(socket);
        }
        return null;
    }

    /**
     * 取一条「来自指定网卡」的传输通道。
     *
     * <p>为什么不能按到达顺序拿：电脑端是**并行**连所有通道的（这样某条连不上只等 1.5 秒，
     * 而不是一条条累加），到达顺序和手机广播的网卡顺序毫无关系。以前 accept 线程按先来后到
     * 交出去，手机再把「电脑报的名字」贴上去 —— 名字和实际链路就对不上了：
     * 用户看到的「bt-pan 18MB/s / wlan0#3 18B/s」，其实是蓝牙那条被贴了无线的名字。
     *
     * <p>现在按**远端地址所在网段**认人：电脑连 192.168.44.1 时源地址一定是 192.168.44.x，
     * 连 192.168.3.117 时源地址一定在 192.168.3.0/24。对不上的先存起来，留给下一轮再取。
     */
    public SocketChannel takeTransferFor(java.net.InetAddress wanted, long timeoutMs) throws IOException {
        SecureTransfer transfer = takeFor(wanted, timeoutMs, false, -1);
        return transfer == null ? null : transfer.socket;
    }

    /**
     * 取一条**已经报过 HFXT 报头**的传输通道（配对开启时的正常路径）。
     *
     * <p>配套 {@link #wantBoundTransfers(int)}：没有挂号时 HFXT 连接按原语义当坏连接关掉，
     * 挂号之后才被读齐 33 字节并留在这里等人来领。
     *
     * <p>返回的报头**还没有被信任**：调用方必须用 {@code PairChannelRegistry.open} 过一遍
     * （kcommit / 盐 / 序号 / cid 冲突），解不开就关连接 —— 报头只是"这条连接自称是谁"。
     */
    public SecureTransfer takeSecureTransferFor(java.net.InetAddress wanted, long timeoutMs)
            throws IOException {
        return takeSecureTransferFor(wanted, -1, timeoutMs);
    }

    public SecureTransfer takeSecureTransferFor(java.net.InetAddress wanted, int cid, long timeoutMs)
            throws IOException {
        return takeFor(wanted, timeoutMs, true, cid);
    }

    /**
     * 取任意一条已经报过报头的传输通道（304 重建用：此时不知道它属于哪张网卡，
     * 电脑端是先连通道、再发 REBUILD_REQ 告诉我们是哪一条）。
     */
    public SecureTransfer takeSecureTransfer(long timeoutMs) throws IOException {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        do {
            SecureTransfer transfer = takeStashedBound(null, -1);
            if (transfer != null) return transfer;
            try {
                Thread.sleep(ACCEPT_POLL_MS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("interrupted while waiting for a secure transfer", e);
            }
        } while (System.currentTimeMillis() < deadline);
        return null;
    }

    private SecureTransfer takeFor(java.net.InetAddress wanted, long timeoutMs, boolean boundWanted, int cid)
            throws IOException {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        while (System.currentTimeMillis() < deadline) {
            if (boundWanted) {
                SecureTransfer cached = takeStashedBound(wanted, cid);
                if (cached != null) return cached;
            }
            SocketChannel stashedSocket = takeStashed(wanted);
            if (stashedSocket != null) {
                if (boundWanted) {
                    // 加密会话不认"静默传输通道"：那种连接没有报头，也就没有密钥。
                    // 关掉而不是留着，否则下次取通道会把它当成本次的（错位）。
                    closeQuietly(stashedSocket);
                    continue;
                }
                return new SecureTransfer(stashedSocket, null);
            }
            SocketChannel socket = accept(deadline);
            if (socket == null) {
                continue;
            }
            int kind = classify(socket);
            if (kind == KIND_TRANSFER) {
                if (boundWanted) {
                    // 加密会话里不该出现"一个字节都不发"的传输通道（319 的电脑端每条都会先报头）。
                    // 出现只可能是另一端的实现退回明文 —— 留着它只会让本轮等满超时，
                    // 于是先把话说明白：关掉，让调用方按"这条通道没连上"处理。
                    closeQuietly(socket);
                    continue;
                }
                if (sameSubnet(socket, wanted)) {
                    return new SecureTransfer(socket, null);
                }
                // 不是这一条网卡的：先存着，等轮到它对应的网卡时再取
                if (!stashTransfer(socket)) {
                    closeQuietly(socket);
                }
                continue;
            }
            if (kind == KIND_TRANSFER_BOUND) {
                byte[] header = takeBoundHeader();
                if (!boundWanted) {
                    // 旧会话（配对关着）拿到一条新电脑端的加密通道：它没有明文可给旧协议，
                    // 只能关掉。电脑端会按"这条通道没连上"处理，剩下的通道照常。
                    closeQuietly(socket);
                    continue;
                }
                SecureTransfer transfer = new SecureTransfer(socket, header);
                if (matchesBound(transfer, wanted, cid)) {
                    return transfer;
                }
                if (!stashBoundTransfer(socket, header)) closeQuietly(socket);
                continue;
            }
            if (kind == KIND_CONTROL) {
                PendingControl pending = new PendingControl(socket, takeHeader());
                if (stashed.size() < MAX_STASHED) {
                    stashed.addLast(pending);
                } else {
                    closeQuietly(socket);
                }
                continue;
            }
            closeQuietly(socket);
        }
        return null;
    }

    private static boolean matchesBound(SecureTransfer transfer, java.net.InetAddress wanted, int cid) {
        return (cid < 0 || (transfer.header[4] & 0xff) == cid) && sameSubnet(transfer.socket, wanted);
    }

    private synchronized SecureTransfer takeStashedBound(java.net.InetAddress wanted, int cid) {
        java.util.Iterator<SecureTransfer> it = spareBoundTransfers.iterator();
        while (it.hasNext()) {
            SecureTransfer transfer = it.next();
            if (matchesBound(transfer, wanted, cid)) {
                it.remove();
                return transfer;
            }
        }
        return null;
    }

    private synchronized boolean stashBoundTransfer(SocketChannel socket, byte[] header) {
        if (boundTransfersWanted <= 0 || spareBoundTransfers.size() >= MAX_SPARE) return false;
        spareBoundTransfers.addLast(new SecureTransfer(socket, header));
        return true;
    }

    /** 从待领队列里挑一条和 wanted 同网段的 */
    private SocketChannel takeStashed(java.net.InetAddress wanted) {
        synchronized (this) {
            if (spareTransfers.isEmpty()) {
                return null;
            }
            java.util.Iterator<SocketChannel> it = spareTransfers.iterator();
            while (it.hasNext()) {
                SocketChannel socket = it.next();
                if (sameSubnet(socket, wanted)) {
                    it.remove();
                    return socket;
                }
            }
        }
        return null;
    }

    /** 这条连接的远端地址是不是和想要的网卡在同一网段（回环按回环比） */
    private static boolean sameSubnet(SocketChannel socket, java.net.InetAddress wanted) {
        if (wanted == null) {
            return true;
        }
        java.net.InetAddress remote;
        try {
            java.net.SocketAddress address = socket.getRemoteAddress();
            if (!(address instanceof java.net.InetSocketAddress)) {
                return false;
            }
            remote = ((java.net.InetSocketAddress) address).getAddress();
        } catch (Exception e) {
            return false;
        }
        if (remote == null) {
            return false;
        }
        if (wanted.isLoopbackAddress() || remote.isLoopbackAddress()) {
            return wanted.isLoopbackAddress() && remote.isLoopbackAddress();
        }
        byte[] a = wanted.getAddress();
        byte[] b = remote.getAddress();
        // 只比 /24：一个 /24 里就是同一张物理网卡（多开几条通道时它们本来就一样）
        return a.length == 4 && b.length == 4
                && a[0] == b[0] && a[1] == b[1] && a[2] == b[2];
    }

    /** 关掉暂存的控制通道；共享监听套接字由 HFXServer 负责关闭。 */
    @Override
    public void close() {
        PendingControl pending;
        while ((pending = stashed.pollFirst()) != null) {
            closeQuietly(pending.socket);
        }
        synchronized (this) {
            endWantBoundTransfers();
            transfersWanted = 0;
            SocketChannel socket;
            while ((socket = spareTransfers.pollFirst()) != null) {
                closeQuietly(socket);
            }
        }
    }

    private byte[] takeHeader() {
        // 控制通道只消费前 4 字节：缓冲已经是 33 字节，但 HFXC 后面的版本号（i32）
        // 必须留在 socket 里给握手套接读 —— 这里多拷一个字节，握手就会读到错位的版本号。
        byte[] header = new byte[4];
        System.arraycopy(headerBuffer.array(), 0, header, 0, 4);
        headerBuffer.clear();
        return header;
    }

    /** 取走整个 33 字节 HFXT 报头（分类器已经读齐）。 */
    private byte[] takeBoundHeader() {
        byte[] header = new byte[PairHeader.LEN];
        System.arraycopy(headerBuffer.array(), 0, header, 0, PairHeader.LEN);
        headerBuffer.clear();
        return header;
    }

    /**
     * 宣布"接下来会有人来领加密通道"，条数与要建的传输通道数一致。
     *
     * <p>为什么要有这道挂号而不是无条件收 HFXT：配对开关关着时（或对端是 3.7.1），
     * 一条说 HFXT 的连接**必须**和以前一样被当成坏连接关掉，否则旧电脑端会看到一条
     * "连上了但没人说话"的通道。挂号只在真正要加密的那一轮里存在，退出去就恢复原语义。
     */
    public synchronized void wantBoundTransfers(int count) {
        boundTransfersWanted = Math.max(boundTransfersWanted, Math.max(0, count));
    }

    /** 本轮结束：撤销挂号，HFXT 连接重新按"坏连接"处理。 */
    public synchronized void endWantBoundTransfers() {
        boundTransfersWanted = 0;
        SecureTransfer transfer;
        while ((transfer = spareBoundTransfers.pollFirst()) != null) closeQuietly(transfer.socket);
    }

    private SocketChannel accept(long deadline) throws IOException {
        while (System.currentTimeMillis() < deadline) {
            SocketChannel socket = shared.accept();
            if (socket != null) {
                socket.configureBlocking(true);
                try {
                    socket.socket().setTcpNoDelay(true);
                } catch (Throwable ignored) {
                }
                return socket;
            }
            try {
                Thread.sleep(ACCEPT_POLL_MS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("interrupted while accepting", e);
            }
        }
        return null;
    }

    /**
     * 观察连接的第一批字节：立刻说话 → 控制通道；窗口内一直安静 → 传输通道。
     * 读到的 4 个协议头字节保存在 headerBuffer 里，控制通道握手套接时不再重复读。
     */
    private int classify(SocketChannel socket) throws IOException {
        headerBuffer.clear();
        long start = System.currentTimeMillis();
        // 「一字节都没来」只有 100ms；「已经来了但没读齐」另给一段。
        // 这两件事必须分开计时 —— 以前共用一个 100ms 的 deadline，于是
        // 「头读到了 1~3 个字节、剩下几个字节晚了几十毫秒」会被判成 KIND_INVALID，
        // 这条明明正常的控制通道被 closeQuietly 掉，电脑端在读「版本是否匹配」那一步
        // 直接读到 EOF，报 failed to fill whole buffer，然后每 10 秒重试一次、
        // 全部失败，用户只能去手机上 force-stop 应用才能连回来（实测日志里连续 4 次）。
        long quietDeadline = start + CLASSIFY_WINDOW_MS;
        long headerDeadline = start + HEADER_COMPLETE_MS;
        long[] lastRead = {start};
        boolean closed = false;
        // 这里要同时拿到两个判据：
        //   * boundWanted   —— 有人在等加密传输通道（HFXT 才认）；
        //   * qrInviteLive  —— 本机有一枚有效的扫码邀请（HFXQ 才认）。
        // 两个都要，而且**都不能少**：只认 boundWanted 的话，扫码（此时没有会话在等
        // 传输通道）的连接会被当成残留关掉；只认 qrInviteLive 的话，HFXT 会在配对
        // 关着的时候被收下 —— 那是 3.7.1 的兼容点，动了就是旧电脑端看到"连上了没人说话"。
        boolean boundWanted = boundTransfersWanted() > 0;
        boolean qrInviteLive = qrGate != null && qrGate.isLive();
        socket.configureBlocking(false);
        try {
            // 阶段 1：先凑齐 4 字节，看清是谁先说话（HFXC / HFXT / 别的）。
            closed = fill(socket, 4, quietDeadline, headerDeadline, lastRead);
            if (!closed && PairHeader.classify(headerBuffer.array(), headerBuffer.position(),
                    boundWanted, qrInviteLive) == PairHeader.VERDICT_HFXT_PARTIAL) {
                // 阶段 2：HFXT 的报头是 33 字节，必须一次读齐再交给会话层。
                // 只读 4 字节就返回，等于把后面 29 字节留在 socket 里，
                // 上层会从"报头的第 5 个字节"开始按记录层解析 —— 整条连接错位。
                //
                // 且这段计时必须沿用上面那套 HEADER_COMPLETE_MS / HEADER_STALL_MS：
                // 报头比 4 字节长得多，退回单一 100ms 就会把"慢一点的正常连接"判成坏连接。
                closed = fill(socket, PairHeader.LEN, quietDeadline, headerDeadline, lastRead);
            }
        } finally {
            try {
                socket.configureBlocking(true);
            } catch (IOException ignored) {
                // 连接已经断了，继续走下面的分支统一关掉
            }
        }
        int got = headerBuffer.position();
        if (got == 0) {
            return closed ? KIND_CLOSED : KIND_TRANSFER;
        }
        switch (PairHeader.classify(headerBuffer.array(), got, boundWanted, qrInviteLive)) {
            case PairHeader.VERDICT_CONTROL:
            case PairHeader.VERDICT_CONTROL_QR:
                // 两个控制头都只消费前 4 字节：版本号（i32）要留在 socket 里给握手套接读。
                // 具体走哪条认证路由 PendingControl.isQrControl() 从这 4 个字节看出来 ——
                // 分类器只负责"它是控制通道"，不替握手层决定信任。
                return KIND_CONTROL;
            case PairHeader.VERDICT_TRANSFER_BOUND:
                return KIND_TRANSFER_BOUND;
            case PairHeader.VERDICT_SILENT:
                return KIND_TRANSFER;
            default:
                // 说了话却没说清（半截 HFXC/HFXT、乱码）：头是定长 ASCII，这么久还半截
                // 只可能是对端有问题，照旧当坏连接关掉。
                return KIND_INVALID;
        }
    }

    /** 读挂号数（加锁读，避免和 wantBoundTransfers 抢出可见性）。 */
    private synchronized int boundTransfersWanted() {
        return boundTransfersWanted;
    }

    /**
     * 非阻塞地把 socket 读到 {@code target} 个字节为止，不消费下一个协议字段。
     *
     * <p>两套 deadline 的语义与原实现一致：一个字节都没来时只看 {@code quietDeadline}；
     * 已经开始来了就只要"还在陆续到达"就一直等，最多 {@code headerDeadline}。
     * 抽出来是因为 HFXT 要分两阶段读（先 4 字节认人、再 29 字节读齐），
     * 而这两段的计时规则必须是同一套 —— 各写一份最容易让第二阶段退回单一 100ms，
     * 那正是上面注释里那次事故的形状。
     *
     * @return true 表示对端先关了连接
     */
    private boolean fill(SocketChannel socket, int target,
                         long quietDeadline, long headerDeadline, long[] lastRead) throws IOException {
        while (headerBuffer.position() < target) {
            long now = System.currentTimeMillis();
            if (headerBuffer.position() == 0) {
                if (now >= quietDeadline) {
                    break;
                }
            } else {
                if (now >= headerDeadline || now - lastRead[0] >= HEADER_STALL_MS) {
                    break;
                }
            }
            int read;
            try {
                // SocketChannel.read 依赖 limit，而不是上面的循环条件。
                // HFXC/版本或 HFXT/首条记录同包到达时，必须留住后续字节。
                headerBuffer.limit(target);
                read = socket.read(headerBuffer);
            } catch (IOException e) {
                read = -1;
            } finally {
                headerBuffer.limit(headerBuffer.capacity());
            }
            if (read == -1) {
                return true;
            }
            if (read == 0) {
                try {
                    Thread.sleep(5);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new IOException("interrupted while classifying", e);
                }
            } else {
                lastRead[0] = System.currentTimeMillis();
            }
        }
        return false;
    }

    private static void closeQuietly(SocketChannel socket) {
        if (socket == null) {
            return;
        }
        try {
            socket.close();
        } catch (IOException ignored) {
        }
    }
}
