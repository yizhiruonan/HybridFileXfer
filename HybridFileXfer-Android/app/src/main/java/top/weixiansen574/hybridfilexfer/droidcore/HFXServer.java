package top.weixiansen574.hybridfilexfer.droidcore;

import android.os.RemoteException;

import java.io.EOFException;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.LinkedBlockingDeque;

import top.weixiansen574.async.BackstageTask;
import top.weixiansen574.hybridfilexfer.NativeMemory;
import top.weixiansen574.hybridfilexfer.SendTasks;
import top.weixiansen574.hybridfilexfer.ServerService;
import top.weixiansen574.hybridfilexfer.aidl.IIOService;
import top.weixiansen574.hybridfilexfer.core.ControllerIdentifiers;
import top.weixiansen574.hybridfilexfer.core.FileBlock;
import top.weixiansen574.hybridfilexfer.core.HFXLog;
import top.weixiansen574.hybridfilexfer.core.HFXService;
import top.weixiansen574.hybridfilexfer.core.ReadFileCall;
import top.weixiansen574.hybridfilexfer.core.ResumeJournal;
import top.weixiansen574.hybridfilexfer.core.ReceiveFileCall;
import top.weixiansen574.hybridfilexfer.core.SendFileCall;
import top.weixiansen574.hybridfilexfer.core.SpeedLimiter;
import top.weixiansen574.hybridfilexfer.core.SpeedMonitorThread;
import top.weixiansen574.hybridfilexfer.core.TransferConnection;
import top.weixiansen574.hybridfilexfer.core.WriteFileCall;
import top.weixiansen574.hybridfilexfer.core.bean.Directory;
import top.weixiansen574.hybridfilexfer.core.bean.RemoteFile;
import top.weixiansen574.hybridfilexfer.core.bean.ServerNetInterface;
import top.weixiansen574.hybridfilexfer.core.pairing.PairChannel;
import top.weixiansen574.hybridfilexfer.core.pairing.PairChannelRegistry;
import top.weixiansen574.hybridfilexfer.core.pairing.PairException;
import top.weixiansen574.hybridfilexfer.core.pairing.PairHeader;
import top.weixiansen574.hybridfilexfer.core.pairing.PairHandshake;
import top.weixiansen574.hybridfilexfer.droidcore.callback.StartServerCallback;
import top.weixiansen574.hybridfilexfer.core.callback.TransferFileCallback;
import top.weixiansen574.nio.DataByteChannel;

public class HFXServer extends HFXService {
    /**
     * 合理的限速上限（Mbps）：超过它只可能是"读错了东西"，不是真的限速。
     *
     * <p>定 10 万的理由：局域网里最快的家用/企业链路也就 2.5G（2500 Mbps）、
     * 万兆内网 10000 Mbps；限速值是人手填的，没人会填到十万。而对端把 PAIR_HELLO 的
     * 前 4 个字节当 i32 读出来时是十亿量级 —— 两者差了四个数量级，中间留足余量。
     */
    private static final int MAX_PLAUSIBLE_LIMIT_MBPS = 100_000;
    /** 所有会话共用的监听套接字：整个手机只绑定一次端口（B 方案：多台电脑连同一台手机）。 */
    private static ServerSocketChannel sharedSocket;
    /** 每个已连接的电脑一个实例，key 为自增连接号。 */
    private static final java.util.Map<Integer, HFXServer> INSTANCES = new java.util.concurrent.ConcurrentHashMap<>();
    private static final java.util.concurrent.atomic.AtomicInteger NEXT_ID = new java.util.concurrent.atomic.AtomicInteger(1);
    private static final String LABELS = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    /**
     * 309：QUEUE_STATE 的推送线程，全进程一条。
     *
     * <p>为什么单独一条线程：队列变化的通知来自很多地方（任务线程、界面线程、通知栏），
     * 而控制通道的写必须是"一帧一帧"的 —— 两个线程各写半帧，对端读出来的就是假 opcode。
     * 全丢给这一条线程，顺序天然是串的；它只写不读，不会和传输线程抢帧。
     *
     * <p>为什么不让调用方当场写：写 socket 是阻塞的，电脑那边一时读慢了（界面卡一下、
     * 暂停着不读），调用方（很可能是发送线程）就会被堵在这里，整次传输跟着停。
     * 守护线程：进程退出时不用等它。
     */
    private static final java.util.concurrent.ExecutorService QUEUE_STATE_WRITER =
            java.util.concurrent.Executors.newSingleThreadExecutor(r -> {
                Thread thread = new Thread(r, "hfx-queue-state");
                thread.setDaemon(true);
                return thread;
            });
    /**
     * 等一条传输通道的超时。
     *
     * <p>电脑端是先把自己的连接建好、再在控制通道上回「这条连上了」，所以这条连接
     * 正常情况下已经在 accept 队列里，只是等 accept 线程分类（100ms）。12 秒纯粹是浪费：
     * 走蓝牙共享网络时（BNEP 建链慢、经常连上一半就掉），一旦某条通道迟迟到不了，
     * 手机就在这儿干等 12 秒 × 若干条，然后整次握手抛异常、电脑重连 —— 用户看到的就是
     * 「加进蓝牙局域网后要等一分钟才连上」（5 次重试 × 12 秒）。
     *
     * <p>现在只等 3 秒；等了还没有就把这条通道回绝掉，**其余通道照常握手成功**，
     * 迟到的连接由 ServerListener 的 spareTransfers 接住，用不着整盘重来。
     */
    private static final int TRANSFER_WAIT_MS = 3000;
    /**
     * 所有传输通道加起来的等待预算。
     *
     * <p>按条算的 3 秒在最坏情况下会累加（蓝牙 4 条都卡住就是 12 秒），
     * 而正常情况所有连接在 100ms 内就到齐了。整次握手最多为"等通道"花 6 秒，
     * 超过就把剩下的回绝掉，先连上再说话。
     */
    private static final int TRANSFER_WAIT_TOTAL_MS = 6000;
    /**
     * 总预算已经被前面的通道用光之后，剩下每条通道仍然保底拿到的取通道时间。
     *
     * <p>为什么必须有保底：{@link #TRANSFER_WAIT_TOTAL_MS} 是**整次握手共用**的一笔预算，
     * 排到后面几条时算出来的剩余时间可能已经是 0。而"等 0 毫秒"和"真超时"在日志里长得
     * 一模一样（实测：USB_ADB 等满 3008ms，紧接着 8 条 wlan 通道全部"等超时，等了 6ms"），
     * 后果还越过了容错设计 —— 明明每条只回绝自己、其余照常，但**每条都分到 0 秒**时，
     * 就变成"一条都没建起来"，整次握手白做（{@code connections.isEmpty()} → 断开会话 →
     * 分享面板空等 30 秒）。已经到的那条通道其实就躺在 accept 队列里，取一下只要 1ms，
     * 给一条不依赖总预算的保底时间就够。
     */
    private static final int TRANSFER_MIN_GRACE_MS = 300;

    protected final IIOService ioService;
    protected int remoteFileSystem;
    protected String remoteHomeDir;

    /** 传输通道探测锁：探测期间不允许开始新传输，避免把数据读走 */
    private final Object channelProbeLock = new Object();
    private volatile boolean transferring;
    /**
     * True only while the session thread itself is synchronously inside an automatic
     * PC-push receive (pullPendingFiles). That thread is then blocked in receiveFiles
     * and cannot run its normal 250ms pause-sync step, so the receive control pump
     * writes PAUSE_STATE before draining PAUSE_REPLY. Manual receives run on another
     * thread and keep using the ordinary session-loop writer (no duplicate heartbeat).
     */
    private volatile boolean receivePumpDrivesPauseSync;
    /** Monotonic timestamp of the last pause heartbeat written by that pump. */
    private long lastReceivePumpPauseNs;
    private static final long RECEIVE_PUMP_PAUSE_INTERVAL_NS = 250_000_000L;
    /**
     * 本会话的控制通道分类器（accept 线程持有）。
     *
     * <p>304：取消后要重建传输通道，而 accept 只能在 accept 线程做，
     * 所以给它留个引用：重建前先在监听器上"挂个号"，让新连进来的静默连接别被当成
     * 上一轮的残留直接关掉（那是电脑刚为重连发起的传输通道）。
     */
    private volatile ServerListener listener;
    /**
     * 本次会话的通道准入表；**null = 配对关着（老路径，逐字节不变）**。
     *
     * <p>它是"这次会话要不要加密"的唯一开关：取传输通道、包装、重建、收尾全都只看它。
     * 之所以让它是 null 而不是一个"什么都不做"的对象：加密路径和非加密路径的字节必须
     * 完全一样地各走各的，一个假对象迟早会让人以为"已经包过了"。
     */
    private volatile PairChannelRegistry recordRegistry;
    private final java.util.Map<String, Integer> secureChannelIds = new java.util.concurrent.ConcurrentHashMap<>();

    private final int id = NEXT_ID.getAndIncrement();
    private volatile String displayName = "";
    /**
     * 308：上一次把「本机改过的限速」推给这台电脑时，{@link SpeedLimiter#sharedEpoch()} 是多少。
     *
     * <p>每个会话一份而不是静态的：一台手机可能同时连着几台电脑，推给了 A 不代表
     * B 也收到了。握手时把它记成当时的代次 —— 握手里那个值已经对齐过了，
     * 刚连上不该再补发一帧。
     */
    private int lastSentEpoch;
    /** 309：这台电脑已经有一帧 QUEUE_STATE 在排队了（队列连着变几次时只留一帧最新的） */
    private final java.util.concurrent.atomic.AtomicBoolean queueStatePending =
            new java.util.concurrent.atomic.AtomicBoolean();

    public HFXServer(IIOService ioService) {
        this.ioService = ioService;
    }

    public int getId() {
        return id;
    }

    /** 界面显示用的名字："电脑 A"，按连接顺序分配字母。 */
    public String getDisplayName() {
        return displayName.isEmpty() ? "电脑 " + id : displayName;
    }

    /** 控制通道是否还活着（心跳线程据此判断会话是否已失效） */
    public boolean isAlive() {
        DataByteChannel channel = ctChannel;
        return channel != null && channel.isOpen();
    }

    // ------------------------------------------------------------------
    // 共享监听套接字
    // ------------------------------------------------------------------

    /** 只在服务启动时绑定一次；后面的每台电脑都从这个套接字上 accept。 */
    public static synchronized ServerSocketChannel bindShared(int port) throws IOException {
        if (sharedSocket != null && sharedSocket.isOpen()) {
            return sharedSocket;
        }
        ServerSocketChannel channel = ServerSocketChannel.open();
        try {
            channel.bind(new InetSocketAddress(port), 16);
            // 非阻塞：accept 循环要能在没有新连接时定期检查服务是否还在运行
            channel.configureBlocking(false);
        } catch (IOException e) {
            try {
                channel.close();
            } catch (IOException ignored) {
            }
            throw e;
        }
        sharedSocket = channel;
        return channel;
    }

    public static synchronized void closeShared() {
        ServerSocketChannel channel = sharedSocket;
        sharedSocket = null;
        if (channel != null) {
            try {
                channel.close();
            } catch (IOException ignored) {
            }
        }
    }

    public static synchronized boolean isListening() {
        return sharedSocket != null && sharedSocket.isOpen();
    }

    // ------------------------------------------------------------------
    // 多实例注册表（替代原来的 static HFXServer.instance 单例）
    // ------------------------------------------------------------------

    public static synchronized void register(HFXServer server) {
        server.displayName = nextLabel();
        INSTANCES.put(server.id, server);
    }

    private static String nextLabel() {
        java.util.HashSet<Character> used = new java.util.HashSet<>();
        for (HFXServer server : INSTANCES.values()) {
            if (server.displayName.startsWith("电脑 ") && server.displayName.length() > 3) {
                used.add(server.displayName.charAt(3));
            }
        }
        for (int i = 0; i < LABELS.length(); i++) {
            char letter = LABELS.charAt(i);
            if (!used.contains(letter)) {
                return "电脑 " + letter;
            }
        }
        return "电脑 " + (INSTANCES.size() + 1);
    }

    public static void unregister(HFXServer server) {
        if (server != null) {
            INSTANCES.remove(server.id);
        }
    }

    /** 当前所有已握手的连接，按连接顺序排列。 */
    public static List<HFXServer> snapshot() {
        List<HFXServer> list = new ArrayList<>(INSTANCES.values());
        java.util.Collections.sort(list, (a, b) -> Integer.compare(a.id, b.id));
        return list;
    }

    /** 只关心"有没有连接"的地方用这个（单例时代的 getServer()）。 */
    public static HFXServer getAny() {
        List<HFXServer> list = snapshot();
        return list.isEmpty() ? null : list.get(0);
    }

    public static HFXServer getById(int id) {
        return INSTANCES.get(id);
    }

    public static int count() {
        return INSTANCES.size();
    }

    public static void disconnectAll() {
        for (HFXServer server : snapshot()) {
            try {
                server.disconnect();
            } catch (Throwable ignored) {
            }
        }
    }

    // ------------------------------------------------------------------
    // 一次握手
    // ------------------------------------------------------------------

    /**
     * 在共享监听套接字上跑完一次握手：版本 → 网卡列表 → 传输通道 → 缓冲区 → 对方文件系统。
     * 控制通道已经由 {@link ServerListener} 接受并完成协议分类（顺便读掉了 4 字节协议头）。
     * 失败只关闭本次连接，不会动共享的监听套接字，也不影响其它电脑。
     *
     * @return true 表示会话已建立（本实例已注册）
     */
    /** 老入口（经典界面的 StartServerTask 用）：不带配对，行为与 3.7.1 完全一致。 */
    public boolean startServer(ServerListener listener, ServerListener.PendingControl control,
                               List<ServerNetInterface> interfaceList, int localBufferCount,
                               int remoteBufferCount, StartServerCallback callback) throws IOException {
        return startServer(listener, control, interfaceList, localBufferCount, remoteBufferCount,
                callback, null);
    }

    /**
     * @param pairing 非空 = 本次会话要配对并加密（开关开着且版本够）；
     *                **null = 一次字节都不变**（老路径），这个参数就是唯一的判定点
     */
    public boolean startServer(ServerListener listener, ServerListener.PendingControl control,
                               List<ServerNetInterface> interfaceList, int localBufferCount,
                               int remoteBufferCount, StartServerCallback callback, PairSession pairing)
            throws IOException {
        DataByteChannel ctChannel = new DataByteChannel(control.socket);
        // 控制通道上的读必须有个上限：帧一旦对不上（残留的 PAUSE_REPLY 被当成目录列表长度之类），
        // 以前会永久卡在 readUTF 里，而且握着 controlLock，会话线程连心跳都发不出去 ——
        // 电脑端 100 秒后判超时断线（实测一次正常传输收尾后界面刷新目录就触发）。
        ctChannel.setReadTimeout(30000);
        this.ctChannel = ctChannel;
        this.listener = listener;
        List<TransferConnection> connections = null;
        boolean success = false;
        try {
            //协议判断（协议头在分类阶段已经读掉）
            //
            // 两个合法的控制头，语义完全不同：
            //   HFXC —— "按本机配对开关走"（pairing 非空就配对，null 就明文老路径）；
            //   HFXQ —— "凭这次连接自带的二维码密钥认证"，**必须**有扫码凭据，没有就关。
            // 判据只用这 4 个字节，所以不存在"先按 HFXC 试试"这种回退顺序。
            byte[] headerBytes = HFXServer.CLIENT_HEADER.getBytes(StandardCharsets.UTF_8);
            boolean qrControl = PairHeader.isQrControlHeader(control.header);
            if (!qrControl && !Arrays.equals(headerBytes, control.header)) {
                ctChannel.writeBytes("protocol error\n");
                return false;
            }
            if (qrControl) {
                // ---- 扫码控制头：严格凭据 ----
                //
                // 走到这里只可能有三种情形：
                //   1) 正常扫码轮，pairing 是为这次连接现建的扫码会话（isQr() == true）；
                //   2) 分类阶段还挂着邀请、但到这一行时授权已经被别的连接消费/撤销/过期 ——
                //      这条连接不该被接（否则就成了一条"凭一枚已经不存在的授权"的连接）；
                //   3) 有人手工构造了 HFXQ（扫描器看到的端口探测都长这样）。
                // 2 和 3 都必须**关掉连接**，而且绝不能退回普通配对：退回普通配对意味着
                // 一条伪造的 HFXQ 能把手机拉进六位码流程（用户会看到一个他没发起过的配对码）。
                if (pairing == null || !pairing.isQr()) {
                    top.weixiansen574.hybridfilexfer.core.HFXLog.pair(
                            "收到扫码控制头（HFXQ）但本机没有对应的扫码授权：拒绝这次连接");
                    ctChannel.writeBytes("protocol error\n");
                    return false;
                }
            } else if (pairing != null && pairing.isQr()) {
                // 反过来也要挡：扫码会话只能配扫描码控制头。真出现这种组合说明装配错了，
                // 按协议错误关掉，别让它"以扫码的身份"走普通头。
                top.weixiansen574.hybridfilexfer.core.HFXLog.pair(
                        "扫码会话收到了普通控制头（HFXC）：拒绝这次连接");
                ctChannel.writeBytes("protocol error\n");
                return false;
            }
            //版本判断
            int versionCode = ctChannel.readInt();
            if (versionCode != HFXServer.VERSION_CODE) {
                // 这条必须留下能看见的一行：版本不符的现场表现与「配对开关不一致」一模一样
                // （连上了、说了几句、被关掉），而两边能做的事完全不同 —— 版本不符只能换
                // 发布版本。以前这里一声不响，用户在电脑端也只看到一句被折错的提示。
                // HFXLog.pair() 在 release 包里也打（tag HFXPAIR），真机 logcat 就能读到。
                HFXLog.pair("协议版本不一致：手机 " + HFXServer.VERSION_CODE
                        + " / 电脑 " + versionCode
                        + "，两端必须使用同一协议版本（请把 App 与电脑接收器换成同批发布）");
                //返回当前服务端版本信息
                ctChannel.writeBoolean(false);//版本未正确匹配
                ctChannel.writeInt(HFXServer.VERSION_CODE);
                return false;
            }
            ctChannel.writeBoolean(true);//版本正确匹配
            // ---- 安全配对（PAIR）：位置必须在这里 ----
            //
            // 和电脑端 session.rs 的 279-303 行严格对齐：**版本判定之后、限速帧之前**。
            // 选这个位置的理由也和对端一样：此时手机还没报网卡、电脑还没连任何传输通道，
            // 失败只让这一次连接失败，不会留下半截会话；而限速帧、网卡清单、通道确认
            // 全是"配对之后"的流量，少包一帧就是"加密一半"（半加密状态从日志上看不出来）。
            //
            // pairing == null 时这里**一行都不执行**：开关关着，连 PairHandshake 都不认识，
            // 线上字节与 3.7.1 逐字节相同（有 PairRecordGateTest 的对端 309 那组用例守着）。
            if (pairing != null) {
                PairHandshake.Result pairResult = pairing.handshake(ctChannel);
                recordRegistry = pairing.newRegistry(pairResult);
                // 从这一行起，控制通道的每个字节都要走记录层。
                // 读方向：手机读电脑写 → c2s 密钥、dir 0；写方向：s2c、dir 1，conn_seq 恒为 0
                // （控制通道没有 HFXT 报头，也就没有 conn_seq，两端都写死 0）。
                PairChannel ctrlChannel = recordRegistry.openControl(pairResult.c2s, pairResult.s2c);
                ctChannel = new DataByteChannel(ctrlChannel.wrap(control.socket));
                // 换了一条通道就得重设读上限：包装层是新对象，老的 30 秒不会跟过来
                ctChannel.setReadTimeout(30000);
                // 握手后的心跳、暂停同步和重建必须继续使用加密包装，而不是原始 socket。
                this.ctChannel = ctChannel;
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("控制通道已加密（AES-256-GCM，cid=0xFF）");
            }
            // 版本判定之后的那一半握手搬到 finishHandshake：逻辑一字未改，只是位置变了。
            Tail tail = finishHandshake(ctChannel, listener, interfaceList,
                    localBufferCount, remoteBufferCount, callback);
            connections = tail.connections;
            success = tail.ok;
            return tail.ok;
        } finally {
            if (!success) {
                //只清理本次连接的资源，共享监听套接字继续用
                unregister(this);
                releaseBuffers();
                closeConnections(connections);
                this.connections = null;
                try {
                    ctChannel.close();
                } catch (IOException ignored) {
                }
                this.ctChannel = null;
            }
        }
    }

    /** 握手结果：成功与否 + 已建立的传输通道（失败时由调用方清理）。 */
    private static final class Tail {
        final boolean ok;
        final List<TransferConnection> connections;

        Tail(boolean ok, List<TransferConnection> connections) {
            this.ok = ok;
            this.connections = connections;
        }
    }

    /**
     * 版本判定之后的那一半握手：308 限速 → 网卡列表 → 传输通道 → 缓冲区块 → 注册。
     *
     * <p>从 startServer **原样搬出来，没有改一个字符**（含缩进）。下面那对花括号就是为了让
     * 整段保持原来的嵌套深度，别「顺手」删掉 —— 删了 git diff 就再也看不出这是搬家。
     *
     * <p>为什么需要它：配对正好发生在版本判定与限速之间，而配对要把连接交给后台线程；
     * 接手的那条线程必须能继续把这段尾巴跑完，否则 accept 线程会和它抢同一条控制通道。
     *
     * <p><b>调用约束：任何时刻只允许一条线程进入本方法。</b>调用方必须已经完成交接 ——
     * 要么同步直接调用，要么把连接所有权交出去之后**立刻 return**，不许「交完还往下走」。
     */
    private Tail finishHandshake(DataByteChannel ctChannel, ServerListener listener,
                                 List<ServerNetInterface> interfaceList, int localBufferCount,
                                 int remoteBufferCount, StartServerCallback callback)
            throws IOException {
        List<TransferConnection> connections = null;
        try {
        {
            // ---- 308：限速值两端共用 ----
            //
            // 线序和电脑端（session.rs 的 connect）严格对应，位置一字不差：
            //   电脑写 {i32 它那边的值} → 手机读
            //   手机算出共用值 → 手机写 {i32 共用值} → 电脑读并采纳
            // 所以这里读完必须马上写回去，错开一步两边就咬不住。
            //
            // 定值规则和电脑端 ratelimit::shared_value 一模一样：电脑非 0 以电脑为准，
            // 电脑填 0（= 它那端不限速）才用手机的。0 依然只是「不限速」，不是「限到 0」。
            int pcLimitMbps = ctChannel.readInt();
            if (pcLimitMbps > MAX_PLAUSIBLE_LIMIT_MBPS) {
                // 两端配对开关不一致时的典型形状：电脑端开着配对 → 它先写 PAIR_HELLO，
                // 手机端关着 → 这里把那条问候语的前 4 个字节当成限速 i32 读了。
                // 那个值会是 0x5A?????? 这种十亿量级的天文数字。
                //
                // 必须**放弃这次连接**，不能只记日志然后拿它往下跑：共用限速是两端都要采纳的
                // 数，拿一个错误的值算出来的结论会被写回电脑、存进配置并显示在界面上 ——
                // 那比连不上更糟（用户会以为"限速坏了"）。
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：电脑端开着配对，手机端没开"
                        + "（或反之）——请把两端开关设成一致；本次将对端发来的配对问候当成限速读到了 "
                        + pcLimitMbps);
                throw new IOException("implausible speed limit " + pcLimitMbps
                        + "：两端配对开关不一致（手机端 " + (recordRegistry != null ? "开" : "关")
                        + "）");
            }
            int phoneLimitMbps = localLimitMbps();
            int sharedMbps = negotiateLimitMbps(phoneLimitMbps, pcLimitMbps);
            // 采纳：配置值 + 生效值都设成这个数（并 reset 计时窗）→ 持久化 + 广播给界面
            // → 记下代次，别在第一次轮询里又把它推回去（见 onSharedSpeedLimitAdopted）。
            onPeerSpeedLimit(sharedMbps);
            // 手机认下来的共用值写回电脑，电脑读完就采纳它：两端从此同一个数。
            ctChannel.writeInt(sharedMbps);
            // HFXLog 只有 d()（且只在 DEBUG 包生效），没有 i()。
            // 文案和电脑端 session.rs 里那句对齐，两边日志一拼就能看出共用值是怎么定的。
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("限速（两端共用）：电脑 "
                    + limitText(pcLimitMbps) + "，手机 " + limitText(phoneLimitMbps)
                    + " → 共用 " + limitText(sharedMbps));
            ctChannel.writeInt(interfaceList.size());//网卡IP数量
            for (ServerNetInterface netInterface : interfaceList) {
                byte[] address = netInterface.address.getAddress();
                ctChannel.writeUTF(netInterface.name);//网卡名称
                ctChannel.writeByte(address.length);//地址长度（IPv4：4与IPv6：16）
                ctChannel.write(address);//地址
                if (netInterface.clientBindAddress == null) {
                    ctChannel.writeByte(0);//地址长度（null:0）
                } else {
                    byte[] bAddress = netInterface.clientBindAddress.getAddress();
                    ctChannel.writeByte(bAddress.length);//地址长度（IPv4：4与IPv6：16）
                    ctChannel.write(bAddress);//地址
                }
            }
            //连接传输通道
            //允许部分通道失败：对方（电脑）可能连不上某张网卡（比如不在同一个WIFI），
            //此时只要还有一条通道可用就继续，用于"USB + WIFI 同时传输"这种自适应场景。
            // 写时复制：304 取消后重建通道时会在会话线程里往里加，
            // 而 getChannelDetails() / hasDeadChannel() 会在界面线程并发读它
            connections = new CopyOnWriteArrayList<>();
            // 握手期间也要开号：先到、但还不该取的那几条连接要能存住（原来只有"重建"才开号）
            listener.wantTransfers(interfaceList.size());
            if (recordRegistry != null) {
                // 加密会话还要额外挂一个号：HFXT 报头的 33 字节要**读齐**才交给下面。
                // 必须在"电脑开始连传输通道"之前挂上（电脑是在下面每轮回 bool 之后才连的），
                // 否则早到的那条会被当成坏连接关掉，用户看到的是"第一条通道总是等超时"。
                listener.wantBoundTransfers(interfaceList.size());
            }
            long transferBudgetEnd = System.currentTimeMillis() + TRANSFER_WAIT_TOTAL_MS;
            for (int i = 0; i < interfaceList.size(); i++) {
                //对方连接通道是否成功
                boolean succeed = ctChannel.readBoolean();
                //对方所连接通道的名称（由控制器通道发送名称）
                String name = ctChannel.readUTF();
                long nameAt = System.currentTimeMillis();
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：" + name + (succeed ? " 已连" : " 不通"));
                if (succeed) {
                    //从共享套接字上取一条传输通道（别的电脑的控制通道会被暂存，不会认错）
                    //
                    // 预算按「剩余条数」均分，而不是 min(3 秒, 剩余预算)：后者让**先失败的通道
                    // 吃掉别人的配额** —— 实测 USB_ADB 等满 3008ms、第二条又 2914ms，剩下 78ms，
                    // 后面 8 条已连上的 wlan 通道全部 left<=0，于是"每条都能独立容错"的设计失效，
                    // 变成一条都没有。均分的意义是**总时长可控**：每条通道的 3 秒不能各自独立
                    // （8 条一起卡住就是 24 秒，用户会以为程序死机），所以整体仍压在
                    // TRANSFER_WAIT_TOTAL_MS 里，只在快用光时给每条留 TRANSFER_MIN_GRACE_MS。
                    long budgetLeft = transferBudgetEnd - System.currentTimeMillis();
                    int remainingChannels = Math.max(1, interfaceList.size() - i);
                    long left = Math.min(TRANSFER_WAIT_MS,
                            Math.max(budgetLeft / remainingChannels, TRANSFER_MIN_GRACE_MS));
                    // 按网段认人：电脑并行连的，先到的未必就是这一条（否则界面上的名字和速率对不上）
                    // 取通道有两种取法，**看 recordRegistry**：
                    //   有记录层 → takeSecureTransferFor：等的是"读齐 33 字节报头"的连接；
                    //   没有 → 老的 takeTransferFor（一个字节的语义都没变）。
                    // 两条路都不许"取不到就退回明文"：取不到就是这条通道失败。
                    SocketChannel socket = null;
                    byte[] pairHeader = null;
                    if (left > 0) {
                        if (recordRegistry != null) {
                            ServerListener.SecureTransfer transfer =
                                    listener.takeSecureTransferFor(interfaceList.get(i).address, i, left);
                            if (transfer != null) {
                                socket = transfer.socket;
                                pairHeader = transfer.header;
                            }
                        } else {
                            socket = listener.takeTransferFor(interfaceList.get(i).address, left);
                        }
                    }
                    if (socket != null) {
                        java.net.SocketAddress remote = null;
                        try {
                            remote = socket.getRemoteAddress();
                        } catch (Exception ignored) {
                        }
                        top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：" + name + " 传输通道 已到（远端 "
                                + remote + "，等了 " + (System.currentTimeMillis() - nameAt) + "ms）");
                    } else {
                        // 把"为什么没等到"写清楚：这一条是分到了很短的时间（预算被前面的通道吃掉），
                        // 还是真等满了 3 秒（电脑说连上、socket 却始终没落到监听器上）。
                        // 这两种在旧日志里都是同一句"等超时"，只能靠数时间戳去猜。
                        top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：" + name + " 传输通道 等超时，等了 "
                                + (System.currentTimeMillis() - nameAt) + "ms（这一条分到 " + left
                                + "ms，总预算剩 " + Math.max(0, budgetLeft) + "ms）");
                    }
                    if (socket == null) {
                        // 只回绝这一条，别把整次握手带崩：走蓝牙时经常有一条通道卡住，
                        // 以前会让电脑重连，重连又卡在同一条上，一分钟都连不进来
                        ctChannel.writeBoolean(false);
                        callback.onAcceptFailed(name);
                        continue;
                    }
                    DataByteChannel transferChannel = acceptTransferChannel(socket, pairHeader, name);
                    if (transferChannel == null) {
                        // 配对开着、报头/准入不过：这条通道回绝（不是整次握手失败）。
                        // **绝不能**在这里退回明文 —— 那就是把"拒绝"变成了"降级"。
                        ctChannel.writeBoolean(false);
                        callback.onAcceptFailed(name);
                        continue;
                    }
                    connections.add(new TransferConnection(name, transferChannel));
                    ctChannel.writeBoolean(true);
                    callback.onAccepted(name);
                } else {
                    ctChannel.writeBoolean(false);
                    callback.onAcceptFailed(name);
                }
            }
            // 手头的通道收完了，剩下没主的连接（电脑多连了、或网段对不上）全部关掉
            listener.endWantTransfers();
            if (recordRegistry != null) {
                listener.endWantBoundTransfers();
            }
            if (connections.isEmpty()) {
                //一条都没连上，本次握手放弃；监听还在，电脑会重连
                return new Tail(false, connections);
            }

            LinkedBlockingDeque<ByteBuffer> buffers = this.buffers;
            //告知对方创建的缓冲区块数量
            ctChannel.writeInt(remoteBufferCount);
            if (!ctChannel.readBoolean()) {
                callback.onPcOOM();
                return new Tail(false, connections);
            }
            //创建缓冲区块
            for (int i = 0; i < localBufferCount; i++) {
                ByteBuffer buffer = NativeMemory.allocateLargeBuffer(FileBlock.BLOCK_SIZE);
                if (buffer != null) {
                    buffers.add(buffer);
                } else {
                    ctChannel.writeBoolean(false);
                    callback.onMeOOM(i, localBufferCount);
                    return new Tail(false, connections);
                }
            }
            ctChannel.writeBoolean(true);
            //读取对方文件系统信息
            this.remoteFileSystem = ctChannel.readInt();
            //读取对方设定的主目录
            this.remoteHomeDir = ctChannel.readUTF();
            this.connections = connections;
            register(this);
            // 309：握手成功后先推一帧队列快照 —— 电脑那边一连上就能显示「手机上还有几个文件等着」，
            // 不用等到第一次传输开始。
            // 推不动不算握手失败：会话本身已经建立（这一帧只是界面用的），
            // 队列一变化还会再推，别因为一个界面帧把刚连好的会话拆掉。
            try {
                writeQueueState();
            } catch (Throwable e) {
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手后推 QUEUE_STATE 失败", e);
            }
            callback.onConnectSuccess();
            return new Tail(true, connections);
        }
         } catch (IOException | RuntimeException | Error e) {
            // 原实现在 startServer 的 finally 里用同一个局部变量清理传输通道；搬出来之后
            // 那个变量留在本方法里，所以异常路径上等价地补一次 —— 否则握手中途失败会漏关
            // 已经建立的传输通道（closeConnections 可重复调用，与原来的 finally 等价）。
            int left = connections == null ? 0 : connections.size();
            // 这一行是那条「漏关」唯一能被看见的地方：失败本来就少见，漏关几条传输通道的
            // 现象是「下次连接少几条可用通道」，不记数字就只能靠猜。
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手中途失败，关闭 " + left + " 条传输通道");
            closeConnections(connections);
            throw e;
        }
   }
    private static void closeConnections(List<TransferConnection> connections) {
        if (connections == null) {
            return;
        }
        for (TransferConnection connection : connections) {
            try {
                connection.close();
            } catch (IOException ignored) {
            }
        }
    }

    private void releaseBuffers() {
        for (ByteBuffer buffer : buffers) {
            NativeMemory.freeBuffer(buffer);
        }
        buffers.clear();
    }

    public void disconnect(BackstageTask.BaseEventHandler callback) {
        new DisconnectTask(callback, this).execute();
    }

    public int getRemoteFileSystem() {
        return remoteFileSystem;
    }

    /** 电脑的局域网 IP；adb 转发时是 127.0.0.1，会返回 null。 */
    public String getPeerIp() {
        try {
            if (ctChannel != null) {
                java.net.InetSocketAddress addr = ctChannel.getRemoteAddress();
                if (addr != null && addr.getAddress() != null && !addr.getAddress().isLoopbackAddress()) {
                    return addr.getAddress().getHostAddress();
                }
            }
            List<TransferConnection> snapshot = connections;
            if (snapshot != null) {
                for (TransferConnection connection : snapshot) {
                    if (connection == null || connection.channel == null || !connection.channel.isOpen()) {
                        continue;
                    }
                    java.net.InetSocketAddress addr = connection.channel.getRemoteAddress();
                    if (addr != null && addr.getAddress() != null && !addr.getAddress().isLoopbackAddress()) {
                        return addr.getAddress().getHostAddress();
                    }
                }
            }
        } catch (Exception ignored) {
        }
        return null;
    }

    /** 每个已连接通道的实时信息："名称\t对端地址" */
    public java.util.List<String> getChannelDetails() {
        java.util.ArrayList<String> details = new java.util.ArrayList<>();
        List<TransferConnection> snapshot = connections;
        try {
            if (snapshot != null) {
                for (TransferConnection connection : snapshot) {
                    if (connection == null || connection.channel == null || !connection.channel.isOpen()) {
                        continue;
                    }
                    java.net.InetSocketAddress remote = connection.channel.getRemoteAddress();
                    String address = remote == null ? "-" : remote.getAddress().getHostAddress() + ":" + remote.getPort();
                    details.add(connection.iName + "\t" + address);
                }
            }
        } catch (Exception ignored) {
        }
        return details;
    }

    /**
     * 问电脑有没有待推送的文件：回 数量 + (路径, 大小)*
     */
    public List<RemoteFile> checkPending() throws IOException {
        synchronized (controlLock) {
            // 上一轮传输留下的 PAUSE_REPLY 先吃掉，别把它当成"待推送文件数量"
            drainStaleControlFrames();
            ctChannel.writeShort(ControllerIdentifiers.CHECK_PENDING);
            skipStaleFramesBeforeReply();
            int count = ctChannel.readInt();
            List<RemoteFile> files = new ArrayList<>();
            for (int i = 0; i < count; i++) {
                String path = ctChannel.readUTF();
                long size = ctChannel.readLong();
                int cut = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
                String name = cut >= 0 ? path.substring(cut + 1) : path;
                files.add(new RemoteFile(name, path, System.currentTimeMillis(), size, false));
            }
            return files;
        }
    }

    public String getRemoteHomeDir() {
        return remoteHomeDir;
    }

    /**
     * 305：断点续传查询。
     *
     * <p>把这次要发的文件（目标路径 + 大小 + 修改时间）发给电脑，电脑按它自己的
     * {@code <文件名>.hfxpart} 位图回答"已经收到哪些块"。返回 目标路径 → 位图。
     *
     * <p>必须在电脑端进入 handle_receive 之后立刻发（它就是先读这一帧的）。
     */
    private java.util.Map<String, java.util.BitSet> queryResume(List<RemoteFile> files,
                                                               Directory localDir, Directory remoteDir) throws IOException {
        java.util.List<String> targets = new java.util.ArrayList<>();
        java.util.List<RemoteFile> plain = new java.util.ArrayList<>();
        for (RemoteFile file : files) {
            if (file.isDirectory()) {
                continue;
            }
            plain.add(file);
            targets.add(localDir.generateTransferPath(file.getPath(), remoteDir));
        }
        java.util.Map<String, java.util.BitSet> result = new java.util.HashMap<>();
        synchronized (controlLock) {
            // 先把上一轮留下的 PAUSE_REPLY 吃掉，别把它当成位图的长度
            drainStaleControlFrames();
            // 电脑端读完 REQUEST_RECEIVE 就同步读这一帧，所以「一个文件都不查」（只发文件夹）
            // 也必须发出去，只是 count = 0
            ctChannel.writeShort(ControllerIdentifiers.RESUME_QUERY);
            ctChannel.writeInt(plain.size());
            for (int i = 0; i < plain.size(); i++) {
                ctChannel.writeUTF(targets.get(i));
                ctChannel.writeLong(plain.get(i).getSize());
                ctChannel.writeLong(plain.get(i).lastModified());
            }
            // 回复是带 opcode 的帧：{i16 RESUME_REPLY}{i32 count}{...}
            //
            // 304：等这帧回复的这段时间里，电脑可能正好在跑「重建传输通道」——
            // 它对每条通道发 REBUILD_REQ{名字}，然后停在控制通道上等 REBUILD_ACK，
            // 期间不会读我们刚写的 RESUME_QUERY，也就永远不会发 RESUME_REPLY。
            // 以前这里读到 26 直接抛 "expected RESUME_REPLY, got 26"，而且那个 UTF 通道名
            // 还留在流里（下一帧就错位），于是电脑等 ACK、手机等 RESUME_REPLY，两端谁也不动
            // （真机 07:22:47 那单，连电脑的读超时都没触发）。
            //
            // 现在：REBUILD_REQ 就地处理 —— 读掉 UTF 通道名（绝不留在流里）→ 回一帧
            // REBUILD_ACK{true} → 继续等下一条帧，循环最终一定还能等到 RESUME_REPLY。
            // 在这里写 ACK 是安全的：调用方 sendFilesToRemote 已经持有 controlLock，
            // 不会有第二个读者来抢帧（写走同一个 DataByteChannel，帧不会交错）。
            short opcode;
            while (true) {
                // 这一轮现在可能读到**不止一帧**（重建窗口里电脑会夹着发 REBUILD_REQ），
                // 所以这段时间里"一定会到"的帧都得就地处理掉：以前只认 RESUME_REPLY、
                // 别的一律当"帧序错位"抛出去，一次擦肩而过就把这一单打死。
                // 每个分支都必须把载荷读完 —— 留半个帧在流里，后面整条通道都错位。
                opcode = ctChannel.readShort();
                if (opcode == ControllerIdentifiers.RESUME_REPLY) {
                    break;
                }
                if (opcode == ControllerIdentifiers.REBUILD_REQ) {
                    // 电脑取消后重建传输通道：它对每条通道发 REQ，然后停在等 ACK，
                    // 这期间它不读 RESUME_QUERY，所以 RESUME_REPLY 要等它重建完才来。
                    // 就地回 ACK 才不会两端互等（真机 07:22:47 那单）。
                    String rebuildName = ctChannel.readUTF();
                    top.weixiansen574.hybridfilexfer.core.HFXLog.d(
                            "queryResume: REBUILD_REQ " + rebuildName);
                    // 顺序：先挂号再 ACK（和 drainStaleControlFrames 同一个口径）
                    onPeerRebuildRequest();
                    // 「收下了」：名字交给重建握手去领通道，ackAlreadySent 让它别再回第二帧
                    stashAckedRebuildName(rebuildName);
                    // REBUILD_REQ 本身也是「对端取消」的一种形态：这一单已经没意义了
                    // （电脑把旧通道都关了，它收完这条新通道后才会再处理我们的请求），
                    // 和 drain 里保持一致，等通道重建回来再说。它不是「不保留」通知。
                    peerCancelledWithDiscard = false;
                    peerCancelled = true;
                    needsRebuild = true;
                    writeRebuildAckLocked(true);
                    continue;
                }
                // 电脑的暂停回报：传输期间（sendingFiles=true）会话线程每 250ms 只写
                // 不读 PAUSE_STATE，回报就落在这里。1 字节 bool，读掉并应用。
                if (opcode == ControllerIdentifiers.PAUSE_REPLY) {
                    applyPcPause(ctChannel.readBoolean());
                    continue;
                }
                if (opcode == ControllerIdentifiers.PING) {
                    continue;
                }
                // 308：电脑在重建 / 取消窗口里也可能推限速，整帧 6 字节（4 字节载荷必须读掉）
                if (opcode == ControllerIdentifiers.SPEED_LIMIT) {
                    onPeerSpeedLimit(ctChannel.readInt());
                    continue;
                }
                // 上一次传输的收尾结论（变长载荷）：这一单已经作废，读干净丢掉
                if (opcode == ControllerIdentifiers.RESULT) {
                    discardResultPayload(ctChannel);
                    continue;
                }
                // 电脑再点一次取消：置标志 + 关传输通道，但**继续等** RESUME_REPLY
                // （它把这一单的位图发完才轮到重建，等不到就等于把帧留在外面）
                if (opcode == ControllerIdentifiers.CANCEL) {
                    cancelByPeer("queryResume: peer CANCEL");
                    continue;
                }
                if (opcode == ControllerIdentifiers.CANCEL_DISCARD) {
                    cancelByPeerDiscard("queryResume: peer CANCEL_DISCARD");
                    continue;
                }
                throw new IOException("expected RESUME_REPLY, got " + opcode);
            }
            int count = ctChannel.readInt();
            for (int i = 0; i < count; i++) {
                boolean canResume = ctChannel.readBoolean();
                int length = ctChannel.readInt();
                int safe = Math.max(0, Math.min(length, 4 * 1024 * 1024));
                byte[] bits = new byte[safe];
                if (safe > 0) {
                    ctChannel.readFully(bits);
                }
                if (canResume && i < targets.size() && safe > 0) {
                    java.util.BitSet set = java.util.BitSet.valueOf(bits);
                    if (!set.isEmpty()) {
                        result.put(targets.get(i), set);
                    }
                }
            }
        }
        return result;
    }

    public void sendFilesToRemote(List<RemoteFile> files, Directory localDir, Directory remoteDir, TransferFileCallback callback) throws IOException {
        // 进度条的账本从这一刻起归这次传输：界面 50ms 读一次，别让它在等重建的几秒里
        // 先把上一轮的分段/已完成字节画出来（那几秒正是"看着像在传别的东西"的时段）
        sendProgress.reset();
        blockProgress.reset();
        top.weixiansen574.hybridfilexfer.core.HFXService.resetVerifyProgress();
        // 304：刚取消过的话先等电脑把通道重建回来（重建要 1~3 秒），
        // 否则用的还是已经关掉的旧通道，用户"取消完立刻再传"必定失败
        awaitRebuild(10000);
        beginTransfer();
        try {
            // 「请求接收」和「续传查询」必须在<b>同一次</b>控制通道占用里发出去。
            //
            // 电脑端的 handle_receive 读完 REQUEST_RECEIVE 就紧接着同步读 RESUME_QUERY；
            // 以前这两帧分两次拿锁，中间会话线程（每 250ms 一次暂停同步）会插进一帧
            // PAUSE_STATE —— 电脑端读到的第一帧成了 22，直接报
            // "expected RESUME_QUERY, got 22" 并把整条会话断开（实测踩到过）。
            java.util.Map<String, java.util.BitSet> resume;
            synchronized (controlLock) {
                ctChannel.writeShort(ControllerIdentifiers.REQUEST_RECEIVE);//请求对方接收
                // 305：问电脑"这些文件已经收到哪些块了"，能续传的就只补缺的块
                resume = queryResume(files, localDir, remoteDir);
            }
            sendFiles(files, localDir, remoteDir, callback, resume);
        } finally {
            endTransfer();
        }
    }

    /** 306：一个文件的续传信息（目标路径 + 大小 + 修改时间 + 位图） */
    private static final class ResumeEntry {
        final String target;
        final long size;
        final long mtime;
        final java.util.BitSet bits;

        ResumeEntry(String target, long size, long mtime, java.util.BitSet bits) {
            this.target = target;
            this.size = size;
            this.mtime = mtime;
            this.bits = bits;
        }
    }

    /**
     * 306：这次要拉的文件里，手机本地已经收到一部分的（按 <文件名>.hfxpart 日志判断）。
     *
     * <p>只处理"顶层文件"：目录里的子文件的目标路径要靠电脑端遍历才能算出来，
     * 这里不做，所以选文件夹拉取时不会续传（单文件拉取是最常见的场景）。
     */
    private java.util.List<ResumeEntry> buildResumeState(List<RemoteFile> files, Directory localDir) {
        java.util.List<ResumeEntry> result = new java.util.ArrayList<>();
        for (RemoteFile file : files) {
            if (file.isDirectory() || file.getSize() <= 0) {
                continue;
            }
            String target = localDir.path + file.getName();
            ResumeJournal journal = ResumeJournal.load(target, file.getSize(),
                    file.lastModified(), FileBlock.BLOCK_SIZE);
            if (journal == null || journal.blocksDone() == 0) {
                continue;
            }
            result.add(new ResumeEntry(target, file.getSize(), file.lastModified(), journal.bitset()));
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("resume: phone already has "
                    + journal.blocksDone() + " block(s) of " + target);
        }
        return result;
    }

    /** 306：把"我已经有哪些块"发给电脑（即使一条都没有也要发，电脑在等这一帧） */
    private void sendResumeState(java.util.List<ResumeEntry> resume) throws IOException {
        synchronized (controlLock) {
            ctChannel.writeShort(ControllerIdentifiers.RESUME_STATE);
            ctChannel.writeInt(resume.size());
            for (ResumeEntry entry : resume) {
                // 位图按"整字节"发（BitSet.toByteArray 会去掉尾部 0 字节，长度按它算就行）
                byte[] bits = entry.bits.toByteArray();
                long blocks = (entry.size + FileBlock.BLOCK_SIZE - 1) / FileBlock.BLOCK_SIZE;
                int needed = (int) ((blocks + 7) / 8);
                if (bits.length < needed) {
                    byte[] grown = new byte[needed];
                    System.arraycopy(bits, 0, grown, 0, bits.length);
                    bits = grown;
                }
                ctChannel.writeUTF(entry.target);
                ctChannel.writeLong(entry.size);
                ctChannel.writeLong(entry.mtime);
                ctChannel.writeInt(bits.length);
                if (bits.length > 0) {
                    ctChannel.writeFully(bits);
                }
            }
        }
    }

    private static java.util.Map<String, java.util.BitSet> toResumeMap(java.util.List<ResumeEntry> entries) {
        java.util.Map<String, java.util.BitSet> map = new java.util.HashMap<>();
        for (ResumeEntry entry : entries) {
            if (!entry.bits.isEmpty()) {
                map.put(entry.target, entry.bits);
            }
        }
        return map;
    }

    public void sendFilesToShelf(List<RemoteFile> files, Directory localDir, Directory remoteDir, TransferFileCallback callback) throws IOException {
        // 同上：这次传输的进度账本从现在开始
        sendProgress.reset();
        blockProgress.reset();
        top.weixiansen574.hybridfilexfer.core.HFXService.resetVerifyProgress();
        // 304：同上，等重建完成再开始
        awaitRebuild(10000);
        beginTransfer();
        try {
            // 306：这些文件我已经收到哪些块（纯本地 IO，放在控制锁外面算，别拖住会话线程）
            java.util.List<ResumeEntry> resume = buildResumeState(files, localDir);
            // 同 sendFilesToRemote：请求帧和续传状态帧必须一次发完，中间不能插进 PAUSE_STATE，
            // 否则电脑端 handle_send 读到的就是错位的帧。
            synchronized (controlLock) {
                ctChannel.writeShort(ControllerIdentifiers.REQUEST_SEND);
                ctChannel.writeInt(files.size());
                for (RemoteFile file : files) {
                    ctChannel.writeUTF(file.getPath());
                }
                ctChannel.writeUTF(localDir.path);
                ctChannel.writeInt(localDir.fileSystem);
                ctChannel.writeUTF(remoteDir.path);
                // 电脑看完 RESUME_STATE 才开始发，只补缺的块
                sendResumeState(resume);
            }
            receiveFiles(callback, toResumeMap(resume));
        } finally {
            endTransfer();
        }
    }

    /** 当前这条连接是不是正在传输（会话线程据此决定要不要做会阻塞的控制指令） */
    public boolean isTransferring() {
        return transferring;
    }

    /** 当前有多少条传输通道（含已经被取消关掉的，重建时按它算要恢复几条） */
    public int getTransferCount() {
        List<TransferConnection> list = connections;
        return list == null ? 0 : list.size();
    }

    // ------------------------------------------------------------------
    // 304：取消后重建传输通道
    // ------------------------------------------------------------------

    /**
     * 开始重建：记下取消前有几条通道，并把已经关掉的通道从表里摘掉。
     *
     * <p>列表换成写时复制：界面线程（getChannelDetails / getChannelNames）会并发读它。
     *
     * @return 取消前的通道数（重建的目标条数）
     */
    public synchronized int beginRebuild() {
        List<TransferConnection> old = connections;
        CopyOnWriteArrayList<TransferConnection> live = new CopyOnWriteArrayList<>();
        int count = 0;
        if (old != null) {
            for (TransferConnection connection : old) {
                if (connection == null) {
                    continue;
                }
                count++;
                // 只留下"确实还能用"的通道：电脑端取消时我们会在 cancelByPeer 里把
                // 通道 markCancelled + close，这里必须把它们摘掉 —— 以前电脑端取消
                // 没人关通道，重建后这批旧 socket 也留在表里，6 条变 12 条，
                // 下一次发送一半线程一上来就写失败（用户报的"再取消一次手机端报错"）。
                if (connection.channel != null && connection.channel.isOpen()
                        && !connection.isCancelled()) {
                    live.add(connection);
                } else if (recordRegistry != null) {
                    Integer cid = secureChannelIds.remove(connection.iName);
                    if (cid != null) recordRegistry.close(cid);
                }
            }
        }
        connections = live;
        return count;
    }

    /**
     * 把一条刚取到的传输通道变成可直接用的通道：配对关着时原样包一层，
     * 配对开着时必须过报头 + 准入表并包上记录层。
     *
     * @return null = 这条通道不能用（调用方必须回绝并关掉 socket）
     */
    private DataByteChannel acceptTransferChannel(SocketChannel socket, byte[] header, String name)
            throws IOException {
        PairChannelRegistry registry = recordRegistry;
        if (registry == null) {
            return new DataByteChannel(socket);
        }
        if (header == null) {
            // 有记录层却没有报头：这条连接不可能是本次会话的（电脑端每条加密通道都会先报头）。
            // 关掉而不是"将就用明文" —— 那等于给了一个强制降级的入口。
            closeSocketQuietly(socket);
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：" + name
                    + " 这条通道在加密会话里没有报头 → 回绝");
            return null;
        }
        try {
            PairHeader parsed = PairHeader.parse(header);
            PairChannel channel = registry.open(parsed, name.getBytes(StandardCharsets.UTF_8));
            secureChannelIds.put(name, parsed.cid);
            return new DataByteChannel(channel.wrap(socket));
        } catch (PairException e) {
            // kcommit 对不上 / 盐重复 / conn_seq 不递增 / cid 已在用：报头自称的身份不可信。
            // 报头只是"这条连接自称是谁"，准入表说了算。
            closeSocketQuietly(socket);
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("握手：" + name
                    + " 的配对报头被拒：" + e.getMessage());
            return null;
        }
    }

    private static void closeSocketQuietly(SocketChannel socket) {
        try {
            socket.close();
        } catch (IOException ignored) {
        }
    }

    /** 本次会话是否走记录层（配对关着时为 false）。 */
    public boolean isRecordLayerActive() {
        return recordRegistry != null;
    }

    /**
     * 重建时收下一条新的传输通道。
     *
     * @param header 配对开着时必须是那条通道的 33 字节 HFXT 报头；配对关着时传 null
     * @return false = 这条通道不能用（调用方按"没收到"处理，回 ACK false）
     *
     * <p>为什么重建也要走同一套包装：304 取消之后电脑端连过来的是**新的**加密通道
     * （每条都要 HFXT 报头、每条都从自己的 cid/conn_seq 派生密钥）。以前这里直接
     * {@code new DataByteChannel(socket)}，在加密会话里等于把一条记录层连接当明文用 ——
     * 症状是"取消一次之后再传，手机上什么都收到/电脑报解密失败"，而且不取消就永远不出现。
     */
    public synchronized boolean addRebuiltConnection(String name, SocketChannel socket, byte[] header)
            throws IOException {
        DataByteChannel channel = acceptTransferChannel(socket, header, name);
        if (channel == null) {
            return false;
        }
        List<TransferConnection> list = connections;
        if (list == null) {
            list = new CopyOnWriteArrayList<>();
            connections = list;
        }
        list.add(new TransferConnection(name, channel));
        return true;
    }

    /** 回一帧 REBUILD_ACK：这条通道收不收（收不下来时电脑会跳过它） */
    public void writeRebuildAck(boolean accepted) throws IOException {
        synchronized (controlLock) {
            if (ctChannel == null) {
                throw new IOException("control channel is not connected");
            }
            // 帧格式和失败处理都在 HFXService.writeRebuildAckLocked 里：
            // drainStaleControlFrames / queryResume 这两条已经持锁的路径也要写同一帧，
            // 两条路径各拼一份字节，哪天改了判断就只改一处（别长出两种 ACK）。
            if (!writeRebuildAckLocked(accepted)) {
                throw new IOException("write REBUILD_ACK failed");
            }
        }
    }

    /**
     * 304：读到对端 REBUILD_REQ 的回调 —— 先把 accept 线程挂号。
     *
     * <p>电脑收到取消后会立刻连一批新的传输通道过来，随后的 REBUILD_REQ 才告诉我们是哪一条。
     * accept 线程在"没人要传输通道"时会把这种安静连接当成上一轮残留直接关掉；
     * 不先挂号（{@link ServerListener#wantTransfers(int)}），我们回给电脑的
     * ACK{true} 就成了谎话：电脑那边留着那条 socket 一直写，我们这边一条都没有。
     *
     * <p>调用时已经持有 controlLock（见 HFXService.onPeerRebuildRequest 的约定）：
     * wantTransfers 只是给 ServerListener 的一个计数器赋值，不阻塞、不碰控制通道。
     */
    @Override
    protected void onPeerRebuildRequest() {
        ServerListener current = listener;
        if (current == null) {
            return;
        }
        int count = getTransferCount();
        current.wantTransfers(count);
        if (isRecordLayerActive()) current.wantBoundTransfers(count);
    }

    /**
     * 等一帧控制指令的 opcode；超时返回 {@link #CONTROL_TIMEOUT}。
     *
     * <p>只在会话线程、且确认没有别的读者时调用（重建握手期间控制通道归会话线程）。
     * SocketChannel 的阻塞读没有超时，这里临时切成非阻塞自己轮询 —— 否则重建窗口
     * 一到就只能靠关 socket 才能醒过来。
     */
    public short readControlOpcode(int timeoutMs) throws IOException {
        // 整个"读一帧"必须和界面的请求/应答互斥。界面线程在传输/重建期间也会发
        // LIST_FILES / CHECK_PENDING，并且是在 controlLock 里等应答的；
        // 重建循环若不持锁就去读，会把界面的应答帧当成重建帧读走 ——
        // 帧流一错位，两边从此只能读到垃圾（实测 opcode 变成 28513、29299 这种）。
        synchronized (controlLock) {
            return readControlOpcodeLocked(timeoutMs);
        }
    }

    /** 调用方必须已经持有 {@link #controlLock} */
    private short readControlOpcodeLocked(int timeoutMs) throws IOException {
        // 别的读循环提前读到的帧头不能丢
        short pending = pendingOpcode;
        if (pending >= 0) {
            pendingOpcode = -1;
            return pending;
        }
        DataByteChannel channel = ctChannel;
        if (channel == null) {
            throw new IOException("control channel is not connected");
        }
        short opcode = readControlHeaderPolled(timeoutMs, false);
        if (opcode == CONTROL_TIMEOUT) return CONTROL_TIMEOUT;
        // 载荷必须在同一个锁里读掉：松手让界面线程去读，帧流立刻错位
        if (opcode == ControllerIdentifiers.REBUILD_REQ) {
            stashRebuildName(channel.readUTF());
        } else if (opcode == ControllerIdentifiers.PAUSE_REPLY) {
            applyPcPause(channel.readBoolean());
        } else if (opcode == ControllerIdentifiers.SPEED_LIMIT) {
            // 308：重建握手期间电脑也可能推限速。和 RESULT 同理，载荷必须在这把锁里
            // 读掉 —— 只取 2 字节帧头、把 4 字节载荷留在通道里，下一次读就成了假 opcode。
            onPeerSpeedLimit(channel.readInt());
        } else if (opcode == ControllerIdentifiers.RESULT) {
            // 电脑端的收尾结论帧可能在我们取消之前一刻已经写出来了（它那时正在算
            // SHA-256 / 等我们的结论，用户随时可能按取消）。重建握手收到它不能当成
            // "帧序错位" 直接断线（实测 opcode 23 就是这么把会话打掉的），
            // 也不能只读两个字节就把载荷留在通道里 —— 那会和下一个帧头拼成假 opcode。
            // 这次传输已经作废，结论帧没人要了，就地读干净丢掉。
            discardResultPayload(channel);
        }
        if (opcode != ControllerIdentifiers.PAUSE_REPLY
                && opcode != ControllerIdentifiers.REBUILD_REQ
                && opcode != ControllerIdentifiers.REBUILD_ACK
                && opcode != ControllerIdentifiers.PING
                && opcode != ControllerIdentifiers.CANCEL
                && opcode != ControllerIdentifiers.CANCEL_DISCARD
                && opcode != ControllerIdentifiers.SPEED_LIMIT) {
            HFXLog.d("readControlOpcode: unexpected " + opcode);
        }
        return opcode;
    }

    /** 读一帧 PAUSE_REPLY 的载荷（电脑是否暂停）并应用 */
    public void readAndApplyPauseReply() throws IOException {
        applyPcPause(ctChannel.readBoolean());
    }

    /**
     * Enable/disable pause-sync ownership by the synchronous receive poll loop.
     * Called only by ServerService.sessionLoop around pullPendingFiles; other
     * threads never toggle it. Clearing it also resets the heartbeat throttle so
     * the next synchronous receive starts with a fresh beacon.
     */
    public void setReceivePumpDrivesPauseSync(boolean owned) {
        receivePumpDrivesPauseSync = owned;
        lastReceivePumpPauseNs = 0L;
    }

    /**
     * Drain control frames while this phone is receiving a PC-pushed file.
     *
     * <p>While receiving, this thread is the only reader and the session thread
     * only writes PAUSE_STATE. Without this pump the PC's PAUSE_REPLY/SPEED_LIMIT/
     * CANCEL frames stayed queued until RESULT: the PC could freeze the sender
     * while the phone still showed a running transfer and its local pause/resume
     * never reached the PC. readControlOpcode() already owns the controlLock
     * around each complete frame and applies PAUSE_REPLY/SPEED_LIMIT inline, so
     * it is safe to call here between short waits. Only the receive call invokes
     * this hook; it returns as soon as no frame is immediately available.
     */
    @Override
    protected void pollPeerControlWhileReceiving() {
        if (receivePumpDrivesPauseSync) {
            long now = System.nanoTime();
            if (lastReceivePumpPauseNs == 0L
                    || now - lastReceivePumpPauseNs >= RECEIVE_PUMP_PAUSE_INTERVAL_NS) {
                lastReceivePumpPauseNs = now;
                synchronized (controlLock) {
                    if (ctChannel == null) {
                        return;
                    }
                    try {
                        // Phone gate is the only state reported; PC decides whether to
                        // broadcast its own pause and replies on this same control channel.
                        writePauseStateLocked(isTransferPaused());
                    } catch (Throwable e) {
                        HFXLog.d("receive control pump: pause beacon failed: " + e);
                        return;
                    }
                }
            }
        }
        for (int drained = 0; drained < 16; drained++) {
            final short opcode;
            try {
                opcode = readControlOpcode(drained == 0 ? 20 : 1);
            } catch (Throwable e) {
                // The data threads will surface a broken link; never let the
                // observer abort the receive wait ahead of their own error path.
                HFXLog.d("receive control pump: read stopped: " + e);
                return;
            }
            if (opcode == CONTROL_TIMEOUT) {
                return;
            }
            switch (opcode) {
                case ControllerIdentifiers.PING:
                case ControllerIdentifiers.PAUSE_REPLY:
                case ControllerIdentifiers.SPEED_LIMIT:
                case ControllerIdentifiers.RESULT:
                    // Payloads were consumed and PAUSE_REPLY/SPEED_LIMIT applied
                    // inside readControlOpcode. Keep draining back-to-back frames.
                    continue;
                case ControllerIdentifiers.CANCEL:
                    HFXLog.d("receive control pump: peer CANCEL");
                    cancelByPeer("receive control pump: peer CANCEL");
                    return;
                case ControllerIdentifiers.CANCEL_DISCARD:
                    HFXLog.d("receive control pump: peer CANCEL_DISCARD");
                    cancelByPeerDiscard("receive control pump: peer CANCEL_DISCARD");
                    return;
                case ControllerIdentifiers.REBUILD_REQ:
                    // readControlOpcode has already stashed the channel name.
                    HFXLog.d("receive control pump: peer REBUILD_REQ");
                    cancelByPeer("receive control pump: peer REBUILD_REQ");
                    return;
                default:
                    HFXLog.d("receive control pump: unexpected opcode " + opcode);
                    return;
            }
        }
    }

    /** 读一帧 REBUILD_REQ 的通道名 */
    public String readRebuildName() throws IOException {
        return ctChannel.readUTF();
    }

    /**
     * 取消后等电脑把通道重建回来再开始新的传输。
     * 重建一批通道要 1~3 秒（每条都要过 400ms 的连接分类窗口），
     * 不等的话用户"取消完立刻再传"会撞上已经关掉的旧通道，直接失败。
     */
    private void awaitRebuild(long timeoutMs) {
        long deadline = System.currentTimeMillis() + Math.max(0, timeoutMs);
        while (needsRebuild && System.currentTimeMillis() < deadline) {
            try {
                Thread.sleep(50);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return;
            }
        }
    }


    /**
     * 取消正在进行的传输：**只关传输通道，控制通道留着**（304 取消不断连）。
     *
     * <p>以前这里连控制通道一起关，于是取消 = 整条会话拆除：手机端回主页、
     * 电脑端报「连接已断开」再重连，取消完还得等一个来回才能再传。
     * 现在：发一帧 CANCEL（让电脑知道这是取消不是断线）→ 只关传输通道 →
     * 置 needsRebuild，会话线程等电脑把通道重建回来，会话本身不断。
     *
     * <p>传输线程还在用缓冲区块，所以这里**不能**像 {@link #disconnect()} 那样释放缓冲：
     * 会把正在读写的 native 内存 free 掉（崩溃）。关掉通道后传输线程会抛
     * AsynchronousCloseException，等会话线程收尾时再统一释放。
     */
    public void abortTransfer() {
        abortTransfer(false);
    }

    /**
     * 取消正在进行的传输，并告诉电脑端「已传的部分要不要保留」。
     *
     * @param discardPartial true = 用户选了「不保留进度」：多发一帧
     *        {@link ControllerIdentifiers#CANCEL_DISCARD} 代替 {@code CANCEL}，电脑端收尾时
     *        把这次写到一半的文件和 {@code .hfxpart} 续传记录一起删掉（下次从头传）；
     *        false = 保留（现在的行为，下次同一个文件续传）。
     */
    public void abortTransfer(boolean discardPartial) {
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("abortTransfer: close transfer channels only, discard="
                + discardPartial, new Exception("abortTransfer caller"));
        transferCancelled = true;
        needsRebuild = true;
        // 这一批作废了：字节账本立刻清空（和 shutdownTransferChannels 对称）。
        // 不清的话，用户取消后马上重传，面板会先画着上一批的「已传」，
        // 而面板的补间只增不减，那串数字就被钉在新任务上了。
        progressLedger.reset();
        // 取消时把暂停闸门也放开：不放开的话 isTransferPaused() 一直是 true，
        // 会话线程会一直向电脑端上报"手机暂停了"，电脑端就停在暂停里（界面也停在
        // 已暂停）。下一次传输虽然会换新的闸门，但在这之前两边状态是不一致的。
        resumeTransfer();
        // 先给监听器"挂个号"再去通知电脑：电脑收到 CANCEL 会立刻连一批新通道过来，
        // 这期间 accept 线程要是还没被告知"有人在等传输通道"，那批连接会被当成
        // 上一轮的残留直接关掉，重建就永远等不到通道了。
        ServerListener current = listener;
        if (current != null) {
            current.wantTransfers(getTransferCount());
        }
        // 读写 socket 放到工作线程：本方法由界面线程调用（TransferScreen 的取消按钮），
        // 主线程碰网络会直接被 StrictMode 拦下抛 NetworkOnMainThreadException ——
        // 表现就是 CANCEL 一帧都没发出去，电脑端只能靠"通道被关"去猜，取消照样断连。
        List<TransferConnection> list = connections;
        Thread worker = new Thread(() -> {
            DataByteChannel notify = ctChannel;
            if (notify != null && notify.isOpen()) {
                try {
                    // 用户选了「不保留进度」就发 CANCEL_DISCARD：电脑端除了当取消处理，
                    // 收尾时还会把这次的不完整文件和 .hfxpart 续传记录一起删掉。
                    // 两帧都是"不带载荷"，电脑端的帧流不会因此错位。
                    short opcode = discardPartial
                            ? top.weixiansen574.hybridfilexfer.core.ControllerIdentifiers.CANCEL_DISCARD
                            : top.weixiansen574.hybridfilexfer.core.ControllerIdentifiers.CANCEL;
                    synchronized (controlLock) {
                        // DataByteChannel 直接写 socket，没有缓冲，不需要 flush
                        notify.writeShort(opcode);
                    }
                    top.weixiansen574.hybridfilexfer.core.HFXLog.d("abortTransfer: CANCEL written, discard="
                            + discardPartial);
                } catch (Throwable e) {
                    // 电脑可能已经不在了，发失败无所谓；下面照样关传输通道
                    top.weixiansen574.hybridfilexfer.core.HFXLog.d("abortTransfer: CANCEL write failed", e);
                }
            } else {
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("abortTransfer: control channel already closed, skip CANCEL");
            }
            int closedChannels = 0;
            if (list != null) {
                for (TransferConnection connection : list) {
                    try {
                        // 先打标再关：SendFileCall / ReceiveFileCall 的 catch 据此
                        // 把这次的异常当"取消"而不是"通道错误"
                        connection.markCancelled();
                        connection.close();
                        closedChannels++;
                    } catch (IOException ignored) {
                    }
                }
            }
            top.weixiansen574.hybridfilexfer.core.HFXLog.d("abortTransfer: closed " + closedChannels
                    + " transfer channels, wantTransfers pending");
        }, "hfx-cancel");
        worker.start();
        try {
            // 只等一小会儿：关通道本身很快，等不到也不影响后面（会话线程会等 needsRebuild）
            worker.join(1500);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    /** 暂停当前传输（传输线程每块检查一次，期间不读不写） */
    public void pauseTransfer() {
        pauseGate.pause();
    }

    /** 继续当前传输 */
    public void resumeTransfer() {
        pauseGate.resume();
    }

    public boolean isTransferPaused() {
        return pauseGate.isPaused();
    }

    private void beginTransfer() {
        synchronized (channelProbeLock) {
            // 关键：先把可能正在飞的 exchangePause 收干净。exchangePause 全程持有 controlLock，
            // 拿到它就说明控制通道此刻没有别的读者；否则会话线程会卡在 readShort 里，
            // 和传输线程抢控制帧——两边各吃半帧，帧流整体错位
            // （表现就是电脑端读到 opcode 0、传输通道莫名 EOF）。
            synchronized (controlLock) {
                transferring = true;
                // 传输线程马上要读控制通道（RESULT / PAUSE_REPLY），会话线程从现在起只能写。
                sendingFiles = true;
                // 上一次的"已取消"不能留到这一次，否则真出错时会被当成取消吞掉。
                // peerCancelled 必须一起清：上一轮是电脑端点「取消→保留进度」的话，
                // 这一轮要是真出错，会被这个残留的旗吞成「已取消」，用户永远看不到原因。
                transferCancelled = false;
                peerCancelled = false;
                // 对端「未保留已收到的部分」通知也必须逐轮清零：上一轮发件端
                // 收到过 CANCEL_DISCARD，本轮普通取消时不能继续显示不保留文案。
                resetPeerDiscardNoticeForNewRound();
            }
        }
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("beginTransfer: transferring=true, sendingFiles=" + sendingFiles);
    }

    private void endTransfer() {
        synchronized (channelProbeLock) {
            synchronized (controlLock) {
                transferring = false;
                sendingFiles = false;
            }
        }
    }

    /**
     * 有没有已经断掉的传输通道（拔数据线 / 掉 WiFi）。
     *
     * <p>空闲时用非阻塞读探一下：读到 EOF 说明对端已经没了。
     * 真正传输期间不探测（会把数据读走），由传输线程的异常去发现。
     */
    public boolean hasDeadChannel() {
        synchronized (channelProbeLock) {
            if (transferring) {
                return false;
            }
            List<TransferConnection> list = connections;
            if (list == null || list.isEmpty()) {
                return false;
            }
            for (TransferConnection connection : list) {
                if (connection == null || connection.channel == null || !connection.channel.isOpen()) {
                    return true;
                }
                if (isPeerClosed(connection.channel)) {
                    return true;
                }
            }
            return false;
        }
    }

    private boolean isPeerClosed(DataByteChannel channel) {
        SocketChannel socketChannel = channel.getSocketChannel();
        if (socketChannel == null) {
            return false;
        }
        try {
            // 有数据在排队说明通道活着，而且这时候去 read 会把数据吃掉（块头被偷 1 字节，
            // 传输直接错位）。所以先看 available()，只有确实没数据时才用非阻塞读探 EOF。
            if (socketChannel.socket().getInputStream().available() > 0) {
                return false;
            }
            socketChannel.configureBlocking(false);
            try {
                int read = socketChannel.read(ByteBuffer.allocate(1));
                return read == -1;
            } finally {
                socketChannel.configureBlocking(true);
            }
        } catch (Throwable e) {
            // 探测本身出错，当成已经断开
            return true;
        }
    }

    /**
     * 发送一个心跳包。连接断开时这里会抛出异常，调用方据此重新开始监听。
     */
    public void writePing() throws IOException {
        synchronized (controlLock) {
            if (ctChannel == null) {
                throw new IOException("control channel is not connected");
            }
            ctChannel.writeShort(ControllerIdentifiers.PING);
        }
    }

    /**
     * 暂停状态同步（空闲时用）：把手机端当前的暂停状态告诉电脑，并读回电脑端的暂停状态。
     * 电脑端点了暂停/继续，这里就跟着改本地闸门，弹窗也就显示"已暂停"。
     *
     * <p>只在**手机不发送文件**时调用：发送期间控制通道的读取权归发送线程
     * （{@link #writePauseStateOnly} 只写不读，由发送线程读回 PAUSE_REPLY）。
     *
     * @return 电脑端是否暂停
     */
    public boolean exchangePause(boolean phonePaused) throws IOException {
        synchronized (controlLock) {
            if (ctChannel == null) {
                throw new IOException("control channel is not connected");
            }
            if (sendingFiles) {
                // 传输线程已经接管控制通道的读权（beginTransfer 在 controlLock 里置位）。
                // 这里必须重新确认：只看调用方的判断会有窗口——它判完"没传输"的下一纳秒
                // 传输线程就把读权拿走了，两个读者各吃半帧，帧流整体错位。
                writePauseStateLocked(phonePaused);
                return lastPcPaused;
            }
            // 308：本机改了限速就在这里补发（空闲 250ms 一轮，最迟一轮就同步过去）
            flushSpeedLimitLocked();
            ctChannel.writeShort(ControllerIdentifiers.PAUSE_STATE);
            ctChannel.writeBoolean(phonePaused);
            // 302：回报带 opcode（以前是裸 bool，传输期间会被结论帧读串）
            short opcode = ctChannel.readShort();
            if (opcode != ControllerIdentifiers.PAUSE_REPLY) {
                // 304：取消 / 重建期间读到"不是暂停回报"的帧是正常的 ——
                // 用户可能刚好在这一刻点了取消（电脑回的是 CANCEL），也可能电脑
                // 已经收尾完、开始发 REBUILD_REQ。这两种都要就地收下，
                // 不能抛异常，否则一次擦肩而过的帧就把整条会话打掉了。
                if (handleUnexpectedControlFrame(opcode)) {
                    return lastPcPaused;
                }
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("exchangePause: BAD opcode=" + opcode + " sendingFiles=" + sendingFiles);
                throw new IOException("unexpected pause reply opcode " + opcode);
            }
            boolean pcPaused = ctChannel.readBoolean();
            applyPcPause(pcPaused);
            return pcPaused;
        }
    }

    /**
     * 302：发送期间只把暂停状态**写**出去（不读回报）。
     *
     * <p>手机发送文件时，{@code HFXService.sendFiles} 的那个线程是控制通道唯一的读者，
     * 会话线程再去读就会把对方的 RESULT 吃掉。这里只写，电脑的回报由发送线程的读循环应用。
     */
    public void writePauseStateOnly(boolean phonePaused) throws IOException {
        synchronized (controlLock) {
            if (ctChannel == null) {
                throw new IOException("control channel is not connected");
            }
            writePauseStateLocked(phonePaused);
        }
    }

    /**
     * 309：把本机「分享发送」队列的快照推给电脑（{@link ControllerIdentifiers#QUEUE_STATE}）。
     *
     * <p><b>只写不读</b>：传输期间控制通道的读权在传输线程手里（见 {@link #writePauseStateOnly}
     * 上面那段注释），这条推送不论从哪条线程进来都只往通道里写，绝不读 —— 去读就会把
     * 传输线程的结论帧（RESULT）或暂停回报（PAUSE_REPLY）吃掉，两边一起卡死。
     *
     * <p>整帧<b>先在内存里拼好再一次性写出去</b>：这条通道的写者有会话线程（暂停同步、心跳）、
     * 传输线程（结论帧）和本线程三方，虽然都握着 {@link #controlLock}，但一帧要是分成
     * 十几次 writeShort/writeUTF 写，中间的等待窗口越多越容易出事。整帧一次 writeFully，
     * 对端要么收到整帧，要么连接已经断了。
     *
     * <p>快照在锁<b>外</b>取：{@code SendTasks} 那边有自己的锁，且它要遍历整张任务表；
     * 在控制通道的锁里做这件事，会让传输收尾时的结论帧多等一会儿 —— 而收尾那一刻
     * 电脑端正在等这帧结论，谁也不该被队列统计拖住。
     */
    public void writeQueueState() throws IOException {
        List<SendTasks.QueueStateEntry> entries = SendTasks.queueStateFor(id);
        java.io.ByteArrayOutputStream buffer = new java.io.ByteArrayOutputStream(16 + entries.size() * 32);
        java.io.DataOutputStream out = new java.io.DataOutputStream(buffer);
        // 线格式（和电脑端约定死的，顺序与类型都不能动）：
        //   {i16 opcode}{i32 count}{ (UTF 文件名, i64 字节数, u8 状态) * count }
        // UTF 走 DataOutputStream.writeUTF（u16 长度 + 修改版 UTF-8），和 RESUME_QUERY / REBUILD_REQ 同一种写法：
        // 电脑端 queue::read_items 用的 proto::read_utf 认的就是这一套（代理对按两个三字节段）
        out.writeShort(ControllerIdentifiers.QUEUE_STATE);
        out.writeInt(entries.size());
        for (SendTasks.QueueStateEntry entry : entries) {
            out.writeUTF(entry.fileName);
            out.writeLong(entry.bytes);
            out.writeByte(entry.state);
        }
        out.flush();
        byte[] frame = buffer.toByteArray();
        synchronized (controlLock) {
            if (ctChannel == null) {
                throw new IOException("control channel is not connected");
            }
            ctChannel.writeFully(frame);
        }
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("QUEUE_STATE → " + getDisplayName()
                + "：" + entries.size() + " 个任务，" + frame.length + " 字节");
    }

    /**
     * 309：队列变了，把新快照推给这台电脑（丢给后台那条写线程，不当场写）。
     *
     * <p>为什么不在调用方线程里直接写：调用方多半是发送线程 / 界面线程，
     * 而控制通道的写是阻塞的。电脑那边一时读得慢，写就会卡住调用方几百毫秒甚至更久，
     * 用户看到的就是"点了暂停/取消，界面僵一下"。
     *
     * <p><b>合并</b>：多选分享一次建好几个任务，队列会连着变好几次。这里只保留一帧 ——
     * 后一帧读到的是那时的最新快照，前面那些中间态没有必要挨个发。
     * 先清标志再写，是为了让"写的过程中又变了"也能排上下一帧（宁可多发，不可漏发）。
     */
    public void postQueueState() {
        if (!queueStatePending.compareAndSet(false, true)) {
            return;
        }
        QUEUE_STATE_WRITER.execute(() -> {
            queueStatePending.set(false);
            try {
                writeQueueState();
            } catch (Throwable e) {
                // 推不出去不算错误：会话真断了的话心跳 / 暂停同步会先发现并断开这条连接，
                // 队列下一次变化还会再推一帧
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("QUEUE_STATE 推送失败（"
                        + getDisplayName() + "）", e);
            }
        });
    }

    /**
     * 304：暂停回报之外的控制帧，在"取消 / 重建"窗口里是正常现象，就地处理掉。
     *
     * @return true 表示这一帧已经处理完（调用方继续正常返回，别抛异常）
     */
    private boolean handleUnexpectedControlFrame(short opcode) throws IOException {
        switch (opcode) {
            case ControllerIdentifiers.CANCEL:
                // 电脑端点的是「中断发送」：这次传输作废，等它重建通道
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("exchangePause: peer CANCEL");
                // 3.0.0：和 readResultFrameOrNull 一样，除了置标志还要关传输通道
                // （关 socket 才能让阻塞在 write 里的发块线程立刻退出）。
                // controlLock 在这条路径上是**已经持有**的，cancelByPeer 不碰它。
                cancelByPeer("exchangePause: peer CANCEL");
                return true;
            case ControllerIdentifiers.CANCEL_DISCARD:
                // 电脑当发件方、取消时选了「不保留」发来的就是这一帧。接收期间本线程
                // 每 250ms 都会跑一次暂停同步，很容易抢在收尾的 probePeerCancel 前面
                // 把它读走 —— 不在这里认出来，上面那句 IOException 会把整条会话打掉。
                // cancelByPeerDiscard 顺手记下「这轮收到的半截要删」，
                // 删除由 receiveFiles 收尾的 settleCancelledReceive 执行。
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("exchangePause: peer CANCEL_DISCARD");
                cancelByPeerDiscard("exchangePause: peer CANCEL_DISCARD");
                return true;
            case ControllerIdentifiers.REBUILD_REQ: {
                // 电脑已经开始重建了：通道名先收好，交给 rebuildTransfers 用
                String name = ctChannel.readUTF();
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("exchangePause: REBUILD_REQ " + name);
                stashRebuildName(name);
                cancelByPeer("exchangePause: REBUILD_REQ");
                return true;
            }
            case ControllerIdentifiers.SPEED_LIMIT:
                // 308：电脑改了限速推过来 {i32 MB/s}。空闲时这条每 250ms 的暂停同步
                // 就是控制通道唯一的读者，不在这里认出来，上面那句 IOException
                // 会把整条会话打掉（载荷是固定 4 字节，必须在这里读干净）。
                onPeerSpeedLimit(ctChannel.readInt());
                return true;
            default:
                return false;
        }
    }

    /** 只写一帧 PAUSE_STATE（调用方必须已持有 controlLock） */
    private void writePauseStateLocked(boolean phonePaused) throws IOException {
        // 308：传输期间会话线程只写不读，但「本机改了限速要推给电脑」照样得走这里 ——
        // 否则传输中改的设置要等这一轮传完才同步。
        flushSpeedLimitLocked();
        byte[] frame = new byte[3];
        frame[0] = (byte) (ControllerIdentifiers.PAUSE_STATE >> 8);
        frame[1] = (byte) ControllerIdentifiers.PAUSE_STATE;
        frame[2] = (byte) (phonePaused ? 1 : 0);
        ctChannel.writeFully(frame);
    }

    /**
     * 308：本机改过限速就把新值推给电脑（调用方必须已持有 {@link #controlLock}）。
     *
     * <p>为什么不由界面线程直接写控制通道：控制通道有且只有一个写者（会话线程），
     * 两个线程同时写会把帧切开。所以界面只改值 + 提升代次，这里在每 250ms 的轮询里
     * 比对一次代次，变了就补发一帧 {@code {i16 SPEED_LIMIT}{i32 MB/s}} ——
     * 和电脑端 session.rs 的 flush_speed_limit 是同一套做法。
     *
     * <p>整帧固定 6 字节，用 writeFully 一次写完：分两次写会有半个帧被别人插进来的空隙。
     */
    private void flushSpeedLimitLocked() throws IOException {
        int epoch = SpeedLimiter.sharedEpoch();
        if (epoch == lastSentEpoch) {
            return;
        }
        // 先记代次再写：写失败会抛上去把会话拆掉，不需要"下次重试"这种状态
        lastSentEpoch = epoch;
        int mbps = localLimitMbps();
        byte[] frame = new byte[6];
        frame[0] = (byte) (ControllerIdentifiers.SPEED_LIMIT >> 8);
        frame[1] = (byte) ControllerIdentifiers.SPEED_LIMIT;
        frame[2] = (byte) (mbps >>> 24);
        frame[3] = (byte) (mbps >>> 16);
        frame[4] = (byte) (mbps >>> 8);
        frame[5] = (byte) mbps;
        ctChannel.writeFully(frame);
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("限速已同步给电脑：" + limitText(mbps));
    }

    /**
     * 308：共用限速值变了（握手定下来的 / 电脑推来的）——落盘 + 通知界面，并记下代次。
     *
     * <p>写持久化配置是为了下次启动时还用这个数（SpeedLimiter 是进程内的静态字段，
     * 服务重启就没了）；广播给界面则是让「连接」页那一栏显示同一个数 ——
     * 界面进程有它自己的 Config 单例，服务这边改了它看不见。
     *
     * <p>记代次的理由：这个值是电脑定的，本机没有"改过"，下一轮轮询不该再推回去。
     */
    @Override
    protected void onSharedSpeedLimitAdopted(int mbps) {
        ServerService.onSyncedSpeedLimit(mbps);
        lastSentEpoch = SpeedLimiter.sharedEpoch();
    }

    public List<RemoteFile> listLocalFiles(String path) throws RemoteException {
        return listLocalFiles(ioService, path);
    }

    public boolean deleteLocalFile(String file) throws RemoteException {
        return ioService.deleteFile(file);
    }

    public boolean createLocalDir(String parent, String child) throws RemoteException {
        return ioService.appendAndMkdirs(parent, child);
    }

    public List<RemoteFile> listClientFiles(String path) throws IOException {
        synchronized (controlLock) {
            // 传输刚结束就刷新目录时，通道里还排着电脑回的 PAUSE_REPLY；
            // 不先吃掉的话会被当成"列表长度"，读线程卡死在 readUTF（真机实测）。
            drainStaleControlFrames();
            return doListClientFiles(path);
        }
    }

    private List<RemoteFile> doListClientFiles(String path) throws IOException {
        ctChannel.writeShort(ControllerIdentifiers.LIST_FILES);
        ctChannel.writeUTF(path);
        // 应答不带 opcode：先把可能混在前面的 PAUSE_REPLY 之类吃掉，别把它当成列表长度
        skipStaleFramesBeforeReply();
        int listSize = ctChannel.readInt();
        if (listSize == -1) {
            return null;
        }
        ArrayList<RemoteFile> remoteFiles = new ArrayList<>(listSize);
        //| name       | path       | lastModified | size    | isDirectory |
        //| ---------- | ---------- | ------------ | ------- | ----------- |
        //| String:UTF | String:UTF | long:8b      | long:8b | boolean     |
        for (int i = 0; i < listSize; i++) {
            RemoteFile remoteFile = new RemoteFile(
                    ctChannel.readUTF(),//name
                    ctChannel.readUTF(),//path
                    ctChannel.readLong(),//lastModified
                    ctChannel.readLong(),//size
                    ctChannel.readBoolean()//isDirectory
            );
            remoteFiles.add(remoteFile);
        }
        return remoteFiles;
    }

    public boolean deleteRemoteFile(String file) throws IOException {
        synchronized (controlLock) {
            drainStaleControlFrames();
            ctChannel.writeShort(ControllerIdentifiers.DELETE_FILE);
            ctChannel.writeUTF(file);
            skipStaleFramesBeforeReply();
            return ctChannel.readBoolean();
        }
    }

    public boolean createRemoteDir(String parent, String child) throws IOException {
        synchronized (controlLock) {
            drainStaleControlFrames();
            ctChannel.writeShort(ControllerIdentifiers.MKDIR);
            ctChannel.writeUTF(parent);
            ctChannel.writeUTF(child);
            skipStaleFramesBeforeReply();
            return ctChannel.readBoolean();
        }
    }

    public static List<RemoteFile> listLocalFiles(IIOService ioService, String path) throws RemoteException {
        int[] chunkIds = ioService.listFiles(path);
        if (chunkIds == null) {
            return null;
        }
        ArrayList<RemoteFile> remoteFiles = new ArrayList<>();
        for (int chunkId : chunkIds) {
            remoteFiles.addAll(ioService.getAndRemoveFileListSlice(chunkId));
        }
        return remoteFiles;
    }

    public List<String> getConnectionListINames() {
        List<TransferConnection> snapshot = connections;
        if (snapshot == null) {
            return new ArrayList<>();
        }
        List<String> names = new ArrayList<>(snapshot.size());
        for (TransferConnection connection : snapshot) {
            // 已经断开的通道不计入（WiFi 断开/切网后会残留在这里）
            if (connection.channel == null || !connection.channel.isOpen()) {
                continue;
            }
            names.add(connection.iName);
        }
        return names;
    }

    /** 会话结束：通知对端、关闭本连接的所有通道并释放缓冲；共享监听套接字保持打开。 */
    public synchronized void disconnect() {
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("disconnect: called",
                new Exception("disconnect caller"));
        // 可能还有线程停在暂停闸门里，先叫醒再关
        pauseGate.resume();
        unregister(this);
        releaseBuffers();
        DataByteChannel channel = ctChannel;
        ctChannel = null;
        top.weixiansen574.hybridfilexfer.core.HFXLog.d("disconnect: 控制通道="
                + (channel == null ? "null" : String.valueOf(channel.getRemoteAddress()))
                + " 传输通道=" + (connections == null ? "null" : String.valueOf(connections.size())), null);
        if (channel != null) {
            // 收尾每一步都用 Throwable 兜住，别让某一步的异常把后面的步骤全跳过：
            // 以前 writeShort(SHUTDOWN) 抛的不是 IOException（运行时异常）时，这个方法直接跳出，
            // 控制通道既不发 FIN 也不关 —— 手机端 /proc/net/tcp 里这条连接一直挂着，
            // 电脑端只能等心跳超时（原本 100 秒，压到 12 秒）才发现手机停了服务。
            // 兜住之后电脑端 0.4 秒就收到「手机端已停止服务」。
            try {
                //通知断开连接
                channel.writeShort(ControllerIdentifiers.SHUTDOWN);
            } catch (Throwable ignored) {
            }
            // 再把 FIN 打出去：直接 close() 不一定让对端看到 EOF（adb 转发这条通道实测如此）
            try {
                java.nio.channels.SocketChannel rawChannel = channel.getSocketChannel();
                if (rawChannel != null) {
                    rawChannel.shutdownOutput();
                }
            } catch (Throwable ignored) {
            }
            //释放控制通道，避免反复重连时残留socket
            try {
                channel.close();
            } catch (Throwable ignored) {
            }
        }
        closeConnections(connections);
        connections = null;
    }

    /**
     * 307：持久化配置里的限速（MB/s），用于 SpeedLimiter 还没初始化的那几秒。
     * <p>
     * 由 ServerService 在 onCreate 里带 Context 读出来写一次 —— 那时离握手还早。
     * 0 是合法值（不限速），所以不需要额外的「已知」标志：这里永远反映配置文件。
     */
    private static volatile int configuredLimitFallbackMbps;

    public static void setConfiguredLimitFallback(int mbps) {
        configuredLimitFallbackMbps = Math.max(0, mbps);
    }

    /** 旧接口：等价于断开本连接（监听套接字由 ServerService 统一管理）。 */
    public void close() {
        disconnect();
    }

    @Override
    protected WriteFileCall createWriteFileCall(LinkedBlockingDeque<ByteBuffer> buffers, int dequeCount, java.util.Map<String, java.util.BitSet> resumeBits) {
        return new DroidWriteFileCall(buffers, dequeCount, ioService, resumeBits);
    }

    @Override
    protected ReadFileCall createReadFileCall(LinkedBlockingDeque<ByteBuffer> buffers, List<RemoteFile> files, Directory localDir, Directory remoteDir, int operateThreadCount, String[] channelNames, java.util.Map<String, java.util.BitSet> resumeBits) {
        return new DroidReadFileCall(ioService,buffers,files,localDir,remoteDir,operateThreadCount, channelNames, resumeBits);
    }

    /**
     * 本机这一端该报出去的限速（MB/s）。
     *
     * <p>SpeedLimiter 的值只有服务进程从配置文件读出来之后才算数。读之前
     * configuredBytesPerSecond 是 0，照报就会把用户设的值**静默抹掉**
     * （电脑那边看到的是「这台手机不限速」，于是它也不再限制自己）。
     * 实测里服务刚重启的那几秒握手确实报过「不限速」，就是这条路径。
     * 所以配置没就绪时改用持久化配置兜底（ServerService 带 Context 提前灌进来）。
     */
    private static int localLimitMbps() {
        return SpeedLimiter.isConfiguredKnown()
                ? SpeedLimiter.bytesPerSecondToMbps(SpeedLimiter.getConfiguredBytesPerSecond())
                : configuredLimitFallbackMbps;
    }

    /** 限速值的说法（日志用）：0 写「不限速」，别写成「0 MB/s」—— 那读起来像堵死。 */
    private static String limitText(int mbps) {
        return mbps <= 0 ? "不限速" : mbps + " MB/s";
    }

    /**
     * 308：电脑的值 + 手机的值 → 两端共用的那个值（MB/s）。
     *
     * <p>规则：<b>电脑填了非 0 就以电脑为准；电脑填 0（= 它那端不限速）才用手机的。</b>
     * 电脑端 ratelimit::shared_value（session.rs 握手时用的就是它）是同一套规则，
     * 两边必须一模一样，否则同一个握手会算出两个不同的"共用值"。
     *
     * <p>0 仍然只是「不限速」，不是「限到 0 字节」；这里也永远不会做除法，
     * 所以不存在除零。
     */
    private static int negotiateLimitMbps(int phoneMbps, int pcMbps) {
        return pcMbps > 0 ? pcMbps : Math.max(0, phoneMbps);
    }
}
