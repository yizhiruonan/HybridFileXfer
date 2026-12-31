package top.weixiansen574.hybridfilexfer.core.pairing;

import java.net.InetAddress;

/**
 * 手机侧的一次性扫码授权表：**先挂授权，再向电脑报到**。
 *
 * <p>时序（顺序是这条路的关键，反了就有窗口）：
 * <pre>
 * 1. 解析二维码 → (电脑地址, 端口, 令牌, 32 字节密钥)
 * 2. stage(...)      ← 先把授权挂上，有效期很短
 * 3. HTTP GET /qr-v2?t=…&pp=…      ← **不带**密钥
 * 4. 电脑按报到的来源 IP 反向连手机的 5740，发 HFXQ + 版本 + PAIR_HELLO
 * 5. 手机上找到这枚授权 → 走扫码握手 → 验证电脑 proof → **原子消费** → 写信任表
 * 6. 失败（HTTP 没成、电脑没来、握手没过）→ revoke(...) 只撤销**自己那一枚**
 * </pre>
 *
 * <p><b>为什么必须先挂再报到</b>：电脑收到 HTTP 200 之后会**立刻**发起连接，两个动作之间
 * 只有几毫秒。如果等 HTTP 返回再挂授权，那条连接就有很大概率在授权还没挂上时到达 ——
 * 它会被判成"没有授权"，用户看到的是"扫了码没反应"。先挂的话，唯一可能的顺序就是
 * 「电脑连过来时授权一定已经在表里」。
 *
 * <p><b>为什么授权是按电脑地址限定范围的</b>：这枚密钥只能给"二维码里写的那台电脑"用。
 * 同一台手机上如果还有别的电脑连着（同一局域网里另一台接收器），它发的 HFXQ 不该能
 * 走到扫码握手上去 —— 拿到密钥的只有出码的那台。这就是"scoped to reported computer
 * address"的落点。今天在局域网里这个地址是可靠的；走 adb 转发（127.0.0.1）或 NAT 时
 * 两端看到的地址会不同，所以那两种情况按"地址不可比"处理（见 {@link #addressMatches}）：
 * 宁可让"不可比"退回"唯一一条授权"，也不能因为一条不成立的前提把正常路径挡死。
 *
 * <p><b>不落盘</b>：授权只在内存里、只在这一次扫码的窗口内存活。落盘意味着"可能被下一次
 * 开机读到"，那枚密钥的寿命就从"一次连接"变成"直到卸载"，而它本来就是二维码里那份
 * 一次性凭据。
 *
 * <p>所有涉及状态的读写都在同一把锁上：UI 线程挂/撤、accept 线程查、握手线程消费，
 * 三个线程同时碰这一张表是常态。
 */
public final class QrAuthorizationStore {

    /**
     * 授权的存活时间。
     *
     * <p>短是刻意的：这枚授权唯一有用的窗口是「报到 + 电脑连过来」，那是秒级的事。
     * 给 120 秒只是为了容下用户手忙脚乱（扫码后切了下后台、电脑那边刚启动）。电脑侧的
     * 二维码窗口是 5 分钟（它要留给用户对屏幕的时间），两者不必相等 —— 手机这边只需
     * 覆盖"报到之后那一下"。
     */
    public static final long DEFAULT_TTL_MS = 120_000L;

    /**
     * 一枚已挂上的授权。
     *
     * <p>同一时刻只允许**一枚**：二维码一次只显示一个，"两枚同时有效"只会制造"该用哪一枚"
     * 的歧义，而歧义在这条路上就等于回退路径（猜一枚、验不过、再猜一枚）。所以
     * {@link #stage} 会顶掉上一枚：旧那枚从此既不能被消费也不能被撤销（身份对不上），
     * 用户重扫一次码就等于作废上一枚 —— 这正是"旧码立刻失效"该有的样子。
     */
    public static final class Grant implements PairHandshake.QrCredential {
        private final byte[] secret;
        private final InetAddress host;
        private final int phonePort;
        private final long expiresAt;
        private final long serial;
        /** 一旦为 true 就再也不能被消费（单次生效）。 */
        private boolean consumed;
        /** 一旦为 true 说明这一枚已经被撤销（HTTP 失败 / 用户退出）。 */
        private boolean revoked;

        Grant(long serial, byte[] secret, InetAddress host, int phonePort, long expiresAt) {
            this.serial = serial;
            this.secret = java.util.Arrays.copyOf(secret, secret.length);
            this.host = host;
            this.phonePort = phonePort;
            this.expiresAt = expiresAt;
        }

        /** 内部序号：用来判"还是不是当初那一枚"（不打印，只比较）。 */
        public long serial() {
            return serial;
        }

        @Override
        public byte[] secret() {
            return java.util.Arrays.copyOf(secret, secret.length);
        }

        /** 二维码里写的电脑地址（可能为空 = 地址不可定）。 */
        public InetAddress host() {
            return host;
        }

        /** 报到时告诉电脑的手机监听端口。 */
        public int phonePort() {
            return phonePort;
        }

        public long expiresAt() {
            return expiresAt;
        }

        Grant copyState() {
            Grant g = new Grant(serial, secret, host, phonePort, expiresAt);
            g.consumed = consumed;
            g.revoked = revoked;
            return g;
        }

        /**
         * 原子消费：只有"还在表里、没被撤、没过期、没被用过"的那一次会拿到 true。
         *
         * <p>这里**自己**判过期，而不是指望"查表时刚好过了期"。理由：查（find）和消费
         * （consume）之间隔着整个握手（含一次 ECDH 和两次签名），可能几秒。若只在 find
         * 处判过期，一枚在握手开始时还有 1ms 寿命的授权就能在过期之后完成配对。
         */
        @Override
        public boolean consume() {
            return QrAuthorizationStore.consume(this);
        }
    }

    private static final QrAuthorizationStore INSTANCE = new QrAuthorizationStore();

    /** 进程级单例：界面（主进程）挂授权，监听线程（也在主进程）查授权。 */
    public static QrAuthorizationStore get() {
        return INSTANCE;
    }

    private final Object lock = new Object();
    private Grant current;
    private long nextSerial = 1;

    QrAuthorizationStore() {
    }

    /**
     * 挂上一枚授权（顶掉上一枚），返回**新的这一枚**。
     *
     * <p><b>返回值必须是新挂上的那一枚</b>：调用方拿它去 {@link #revoke(Grant)}（报到失败时
     * 撤掉自己挂的），也拿它当"这一次"的身份。返回被顶掉的那一枚的话，撤销就落在一枚
     * 已经不在表里的旧凭据上（空操作），**新挂上的那枚反而留在表里等人来用** —— 报到失败
     * 之后还能被连，正是这条路上最不该出现的窗口。被顶掉的旧凭据不需要显式处理：它已经不
     * 是 current，于是 {@link Grant#consume()} 与 {@link #revoke(Grant)} 都会按身份判它无效。
     *
     * @param secret    32 字节二维码密钥
     * @param host      二维码里写的电脑地址
     * @param phonePort 本机监听端口（进了授权是为了将来能按端口再收窄）
     * @param now       当前时间（注入便于用例断言）
     * @return 新挂上的这一枚（永远非 null）
     */
    public Grant stage(byte[] secret, InetAddress host, int phonePort, long now, long ttlMs) {
        if (secret == null || secret.length != PairQrCrypto.SECRET_LEN) {
            throw new IllegalArgumentException("二维码密钥长度应为 " + PairQrCrypto.SECRET_LEN);
        }
        long ttl = ttlMs > 0 ? ttlMs : DEFAULT_TTL_MS;
        synchronized (lock) {
            Grant fresh = new Grant(nextSerial++, secret, host, phonePort, now + ttl);
            current = fresh;
            return fresh;
        }
    }

    /** 用默认 TTL 挂上（产品路径）。返回值同样是**新的这一枚**。 */
    public Grant stage(byte[] secret, InetAddress host, int phonePort, long now) {
        return stage(secret, host, phonePort, now, DEFAULT_TTL_MS);
    }

    /**
     * 为一条刚连进来的连接找授权。
     *
     * @param remote 这条控制连接的来源地址（null = 取不到，此时不限地址）
     * @return 可用的一枚；没有则 null
     */
    public Grant findFor(InetAddress remote, long now) {
        synchronized (lock) {
            Grant g = current;
            if (g == null || g.consumed || g.revoked || now >= g.expiresAt) {
                return null;
            }
            if (!addressMatches(g.host, remote)) {
                return null;
            }
            return g;
        }
    }

    /**
     * 原子消费：必须是**表里现在这一枚**，且没过期、没被撤、没用过。
     *
     * <p>三个条件一起判、在同一把锁里判、判完立刻置位 —— 这是"并发/重放握手不能产生
     * 第二份信任"的全部实现。只要有一条连接先跑到这里，另一条就必然拿到 false。
     */
    static boolean consume(Grant grant) {
        return consumeAt(grant, System.currentTimeMillis());
    }

    /** 同上，但时间由调用方给（用例要断言"过期之后不许消费"）。 */
    static boolean consumeAt(Grant grant, long now) {
        if (grant == null) {
            return false;
        }
        QrAuthorizationStore store = INSTANCE;
        synchronized (store.lock) {
            Grant g = store.current;
            if (g == null || g != grant) {
                // 已经被新的一枚顶掉了：旧的那枚此刻起一律无效（用户又扫了一次码）
                return false;
            }
            if (g.consumed || g.revoked || now >= g.expiresAt) {
                return false;
            }
            g.consumed = true;
            return true;
        }
    }

    /**
     * 撤销**指定**那一枚 —— 只有当它仍然是表里这一枚时才真的撤。
     *
     * <p>为什么必须判身份：报到失败时用户可能已经重新扫了一次码（新的一枚已挂上）。
     * 那时旧那枚的失败回调如果无条件清表，就会把**新的**那枚一起撤掉 —— 用户看到的是
     * "扫码成功了，但电脑连不上"，而原因在上一枚的回调里。
     */
    public boolean revoke(Grant grant) {
        if (grant == null) {
            return false;
        }
        synchronized (lock) {
            if (current == null || current != grant) {
                return false;
            }
            current.revoked = true;
            current = null;
            return true;
        }
    }

    /** 撤掉表里现在这一枚（用户退出扫码流程时用）。返回被撤掉的那一枚。 */
    public Grant revokeCurrent() {
        synchronized (lock) {
            Grant g = current;
            current = null;
            return g;
        }
    }

    /** 现在有没有一枚"能用"的授权（分类器用它决定要不要认 HFXQ）。 */
    public boolean hasLiveGrant(long now) {
        synchronized (lock) {
            Grant g = current;
            return g != null && !g.consumed && !g.revoked && now < g.expiresAt;
        }
    }

    /** 当前这一枚（含已消费/已撤的，仅供诊断与用例）。 */
    public Grant peek() {
        synchronized (lock) {
            return current == null ? null : current.copyState();
        }
    }

    /** 把过期 / 已消费 / 已撤的条目清掉（不是必须，但省得长期占着内存）。 */
    public void sweep(long now) {
        synchronized (lock) {
            Grant g = current;
            if (g != null && (g.consumed || g.revoked || now >= g.expiresAt)) {
                current = null;
            }
        }
    }

    /**
     * 地址限定：授权只给二维码里写的那台电脑用 —— **地址必须严格相等**。
     *
     * <p><b>为什么不留回环/Host 通配</b>：扫码是"电脑按报到的来源 IP 直连局域网"，
     * 没有 adb 转发那种"两端看到不同地址"的情形。留一个回环通配，等于给本机任何进程
     * （包括一条被转发进来的连接）开了一条"地址对不上也算对"的口子；而这条判据的全部
     * 价值就在于"这台电脑"这四个字。
     *
     * <p>地址取不到（授权没记地址 / 连接对端地址不可用）时**判失败**：这两种情况都不该
     * 出现在扫码路径上，出现了说明哪一层出了问题 —— 宁可让用户重扫一次，也不要让它
     * 悄悄退化成"不做地址限定"。
     */
    static boolean addressMatches(InetAddress granted, InetAddress remote) {
        if (granted == null || remote == null) {
            return false;
        }
        return granted.equals(remote);
    }

    /** 诊断用：表里有没有东西、还有多久过期（**不打印密钥**）。 */
    public String describe(long now) {
        synchronized (lock) {
            Grant g = current;
            if (g == null) {
                return "无扫码授权";
            }
            long left = Math.max(0, g.expiresAt - now) / 1000;
            return "扫码授权：host=" + (g.host == null ? "?" : g.host.getHostAddress())
                    + "，剩余 " + left + "s，consumed=" + g.consumed + "，revoked=" + g.revoked;
        }
    }

    /** 用例用：把表清空（产品路径不需要它——撤销/过期/消费已经覆盖了所有出口）。 */
    public void resetForTest() {
        synchronized (lock) {
            current = null;
        }
    }
}
