package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

import top.weixiansen574.hybridfilexfer.droidcore.ServerListener;
import top.weixiansen574.nio.DataByteChannel;

/**
 * 会话级整链用例：**挂号 → 取到 33 字节报头 → 包成记录层 → 收发**，跑在真回环 socket 上。
 *
 * <p>为什么要有这一层：下面每个零件都已经有单测（报头、记录、准入），但把它们串起来的那段
 * 才是今天反复出问题的地方 —— 「零件都对，就是没接上」。这条用例走的是 HFXServer 将来
 * 真正会走的那条路（{@link ServerListener} 的分类器 + {@code PairChannelRegistry} +
 * {@link PairChannel#wrap}），所以接线写错了它会红，而不是等真机。
 *
 * <p>另外两条负向用例同样是本层的关键：**没挂号 → 关连接**、**准入不过 → 关连接**。
 * 这两条任一被改成"退回明文"，攻击者只要让挂号或准入失败就能降级。
 */
public class PairSecureBindingTest {

    private static final String PRK = "662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c";
    private static final String NPREFIX_C2S = "f8d52559";
    private static final String NPREFIX_S2C = "7c6ac1ce";
    private static final byte[] NAME = ascii("wlan0#2");
    private static final int CID = 3;
    private static final long CONN_SEQ = 1;

    private static byte[] hex(String s) {
        String clean = s.replaceAll("[^0-9a-fA-F]", "");
        byte[] out = new byte[clean.length() / 2];
        for (int i = 0; i < out.length; i++) {
            out[i] = (byte) Integer.parseInt(clean.substring(i * 2, i * 2 + 2), 16);
        }
        return out;
    }

    private static byte[] ascii(String s) {
        return s.getBytes(StandardCharsets.US_ASCII);
    }

    private static byte[] salt(byte fill) {
        byte[] s = new byte[PairHeader.CSALT_LEN];
        Arrays.fill(s, fill);
        return s;
    }

    /**
     * 整链：电脑报头 + 第一条记录 → 手机取到通道 → 准入 → 读回明文 → 反向写回 → 电脑能解开。
     *
     * <p>反向那一步不能省：只验"手机能读"会漏掉方向弄反（手机用 c2s 当写方向）——
     * 那种错在两端都表现为"对端解不开"，日志里看不出是谁反了。
     */
    @Test(timeout = 20000)
    public void registrationTakeWrapAndBothDirections() throws Exception {
        ServerSocketChannel server = ServerSocketChannel.open();
        server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
        int port = ((InetSocketAddress) server.getLocalAddress()).getPort();
        ServerListener listener = new ServerListener(server);
        SocketChannel client = null;
        try {
            // 挂号必须早于第一条连接被受理（HFXServer 里与 wantTransfers 同一行）
            listener.wantBoundTransfers(1);

            PairHeader header = header(CID, (byte) 0xA0, CONN_SEQ,
                    PairCrypto.kcommit(hex(PRK), CID, NAME));
            byte[] channelKey = PairCrypto.channelKey(hex(PRK), CID, NAME, header.csalt);

            client = SocketChannel.open(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
            client.write(ByteBuffer.wrap(header.encode()));
            // 电脑 → 手机：dir=0（c2s），nprefix_c2s
            new PairRecordWriter(new ChannelOutputStream(client),
                    PairRecordKey.of(channelKey, hex(NPREFIX_C2S), CID, CONN_SEQ,
                            PairRecordKey.DIR_C2S))
                    .write(ascii("hello"));

            ServerListener.SecureTransfer transfer =
                    listener.takeSecureTransferFor(InetAddress.getLoopbackAddress(), 4000);
            assertNotNull("挂号之后应当能取到加密通道", transfer);
            assertArrayEquals("33 字节报头必须原样交上来", header.encode(), transfer.header);
            assertEquals(PairHeader.LEN, transfer.header.length);

            // 准入：报头过了 kcommit / 盐 / 序号 / cid 四道关才拿到通道对象
            PairChannelRegistry registry = new PairChannelRegistry(hex(PRK), hex(NPREFIX_C2S),
                    hex(NPREFIX_S2C));
            PairChannel channel = registry.open(PairHeader.parse(transfer.header), NAME);
            assertEquals(CID, channel.cid);
            assertEquals(CONN_SEQ, channel.connSeq);

            // 上线形态：DataByteChannel(记录层(socket)) —— 上层代码看到的还是 DataByteChannel
            DataByteChannel io = new DataByteChannel(channel.wrap(transfer.socket));
            byte[] got = new byte[5];
            io.readFully(got);
            assertEquals("hello", new String(got, StandardCharsets.US_ASCII));

            // 手机 → 电脑：dir=1（s2c），nprefix_s2c
            io.writeFully(ascii("pong"));

            byte[] wire = new byte[PairRecordKey.HEADER_LEN + 4 + PairRecordKey.TAG_LEN];
            readFully(client, wire);
            PairRecordReader reader = new PairRecordReader(new ByteArrayInputStream(wire),
                    PairRecordKey.of(channelKey, hex(NPREFIX_S2C), CID, CONN_SEQ,
                            PairRecordKey.DIR_S2C));
            byte[] back = new byte[4];
            reader.readFully(back, 0, 4);
            assertEquals("pong", new String(back, StandardCharsets.US_ASCII));
        } finally {
            closeQuietly(client);
            listener.endWantBoundTransfers();
            listener.close();
            server.close();
        }
    }

    /**
     * **没挂号 → 关连接**（不是"当明文通道用"）。
     *
     * <p>这条守的是"配对开关关着 / 旧电脑端"的语义：那种情况下 HFXT 连接必须和 3.7.1
     * 一样被当成坏连接关掉，否则旧电脑端会看到一条「连上了但没人说话」的通道。
     */
    @Test(timeout = 20000)
    public void withoutRegistrationTheConnectionIsClosed() throws Exception {
        ServerSocketChannel server = ServerSocketChannel.open();
        server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
        int port = ((InetSocketAddress) server.getLocalAddress()).getPort();
        ServerListener listener = new ServerListener(server);
        SocketChannel client = null;
        try {
            client = SocketChannel.open(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
            client.write(ByteBuffer.wrap(header(CID, (byte) 0xA1, CONN_SEQ,
                    PairCrypto.kcommit(hex(PRK), CID, NAME)).encode()));

            assertNull("没挂号就不许把这条连接交出去",
                    listener.takeSecureTransferFor(InetAddress.getLoopbackAddress(), 600));
            assertEquals("没挂号时这条连接必须被关掉", -1, client.read(ByteBuffer.allocate(1)));
        } finally {
            closeQuietly(client);
            listener.close();
            server.close();
        }
    }

    /**
     * **准入不过 → 关连接**，绝不退回明文。
     *
     * <p>kcommit 对不上（= 报头自称的通道名与 cid 不匹配）时，如果实现"贴个明文通道继续"，
     * 攻击者只要构造一个坏 kcommit 就能让这条通道降级成明文 —— 这就是 fail closed 的意义。
     */
    @Test(timeout = 20000)
    public void rejectedHeaderIsClosedNotDowngraded() throws Exception {
        ServerSocketChannel server = ServerSocketChannel.open();
        server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
        int port = ((InetSocketAddress) server.getLocalAddress()).getPort();
        ServerListener listener = new ServerListener(server);
        SocketChannel client = null;
        try {
            listener.wantBoundTransfers(1);
            byte[] bad = PairCrypto.kcommit(hex(PRK), CID, NAME);
            bad[7] ^= 1;
            PairHeader header = header(CID, (byte) 0xA2, CONN_SEQ, bad);

            client = SocketChannel.open(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
            client.write(ByteBuffer.wrap(header.encode()));

            ServerListener.SecureTransfer transfer =
                    listener.takeSecureTransferFor(InetAddress.getLoopbackAddress(), 4000);
            assertNotNull(transfer);
            PairChannelRegistry registry = new PairChannelRegistry(hex(PRK), hex(NPREFIX_C2S),
                    hex(NPREFIX_S2C));
            try {
                registry.open(PairHeader.parse(transfer.header), NAME);
                fail("kcommit 不对的报头必须被拒");
            } catch (PairException expected) {
                assertEquals(PairWire.PE_BAD_RECORD, expected.code());
            }
            // 调用方（将来的 HFXServer）在这里关连接：对端应当看到 EOF，而不是收到明文
            closeQuietly(transfer.socket);
            assertEquals(-1, client.read(ByteBuffer.allocate(1)));
            assertEquals(0, registry.activeCount());
        } finally {
            closeQuietly(client);
            listener.close();
            server.close();
        }
    }

    /** 挂号着，但对面一个字节都不发（旧电脑端）⇒ 不许当成加密通道交出去。 */
    @Test(timeout = 20000)
    public void silentLegacyChannelIsNotHandedOutAsSecure() throws Exception {
        ServerSocketChannel server = ServerSocketChannel.open();
        server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
        int port = ((InetSocketAddress) server.getLocalAddress()).getPort();
        ServerListener listener = new ServerListener(server);
        SocketChannel client = null;
        try {
            listener.wantBoundTransfers(1);
            client = SocketChannel.open(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
            assertNull("安静的连接没有报头，不能当加密通道交出去",
                    listener.takeSecureTransferFor(InetAddress.getLoopbackAddress(), 600));
            assertEquals(-1, client.read(ByteBuffer.allocate(1)));
        } finally {
            closeQuietly(client);
            listener.close();
            server.close();
        }
    }

    /**
     * 构造之后监听套接字必须是非阻塞的。
     *
     * <p>这是条**隐式约定**，以前靠调用方记得设：忘了设的症状不是报错，而是"关掉一条被拒的
     * 连接之后，下一条电脑再也连不进来"（卡死在 accept() 上）。现在由构造负责，
     * 这条用例守住"以后谁把它改回阻塞"。
     */
    @Test
    public void constructorForcesNonBlockingSharedSocket() throws Exception {
        ServerSocketChannel server = ServerSocketChannel.open();
        server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
        server.configureBlocking(true); // 故意先设成阻塞
        ServerListener listener = new ServerListener(server);
        try {
            assertTrue("构造之后必须是非阻塞的", listener.isSharedNonBlocking());
            assertTrue(!server.isBlocking());
        } finally {
            listener.close();
            server.close();
        }
    }

    @Test(timeout = 5000)
    public void classifierLeavesCoalescedControlVersionUnread() throws Exception {
        InetAddress loopback = InetAddress.getLoopbackAddress();
        try (ServerSocketChannel server = ServerSocketChannel.open()) {
            server.bind(new InetSocketAddress(loopback, 0));
            try (ServerListener listener = new ServerListener(server);
                 SocketChannel client = SocketChannel.open(server.getLocalAddress())) {
                byte[] header = ascii("HFXC");
                byte[] version = ByteBuffer.allocate(4).putInt(319).array();
                new ChannelOutputStream(client).write(ByteBuffer.allocate(8)
                        .put(header).put(version).array());
                client.shutdownOutput();

                ServerListener.PendingControl control = listener.nextControl(1500);
                assertNotNull(control);
                try (SocketChannel accepted = control.socket) {
                    assertArrayEquals(header, control.header);
                    byte[] unread = new byte[4];
                    readFully(accepted, unread);
                    assertArrayEquals("分类器不能消费与 HFXC 一起到达的版本字段", version, unread);
                }
            }
        }
    }

    @Test(timeout = 5000)
    public void secureChannelsOnSameSubnetAreMatchedByCidNotArrivalOrder() throws Exception {
        InetAddress loopback = InetAddress.getLoopbackAddress();
        try (ServerSocketChannel server = ServerSocketChannel.open()) {
            server.bind(new InetSocketAddress(loopback, 0));
            try (ServerListener listener = new ServerListener(server);
                 SocketChannel first = SocketChannel.open(server.getLocalAddress());
                 SocketChannel second = SocketChannel.open(server.getLocalAddress())) {
                listener.wantBoundTransfers(2);
                PairHeader cid1 = header(1, (byte) 1, 2, PairCrypto.kcommit(hex(PRK), 1, NAME));
                PairHeader cid0 = header(0, (byte) 2, 1, PairCrypto.kcommit(hex(PRK), 0, NAME));
                new ChannelOutputStream(first).write(cid1.encode());
                new ChannelOutputStream(second).write(cid0.encode());
                ServerListener.SecureTransfer zero = listener.takeSecureTransferFor(loopback, 0, 1000);
                assertNotNull(zero);
                try (SocketChannel zeroSocket = zero.socket) {
                    assertArrayEquals(cid0.encode(), zero.header);
                    ServerListener.SecureTransfer one = listener.takeSecureTransferFor(loopback, 1, 1000);
                    assertNotNull(one);
                    try (SocketChannel oneSocket = one.socket) {
                        assertArrayEquals(cid1.encode(), one.header);
                    }
                }
            }
        }
    }

    @Test(timeout = 5000)
    public void recordPollDoesNotBlockOrLosePartialCiphertext() throws Exception {
        InetAddress loopback = InetAddress.getLoopbackAddress();
        try (ServerSocketChannel server = ServerSocketChannel.open()) {
            server.bind(new InetSocketAddress(loopback, 0));
            try (SocketChannel client = SocketChannel.open(server.getLocalAddress());
                 SocketChannel accepted = server.accept()) {
                PairRecordKey key = PairRecordKey.of(hex(PRK), hex(NPREFIX_C2S), CID,
                        CONN_SEQ, PairRecordKey.DIR_C2S);
                PairRecordChannel record = new PairRecordChannel(accepted, key, key);
                ByteBuffer plain = ByteBuffer.allocate(2);
                assertEquals(0, record.readNonBlocking(plain));
                ByteArrayOutputStream encoded = new ByteArrayOutputStream();
                byte[] payload = {0, 24};
                new PairRecordWriter(encoded, key).write(payload);
                byte[] bytes = encoded.toByteArray();
                ChannelOutputStream wire = new ChannelOutputStream(client);
                wire.write(bytes, 0, 2);
                assertEquals(0, record.readNonBlocking(plain));
                wire.write(bytes, 2, bytes.length - 2);
                while (plain.hasRemaining()) record.readNonBlocking(plain);
                assertArrayEquals(payload, plain.array());
                assertTrue(accepted.isBlocking());
            }
        }
    }

    // ---- 小工具 ----

    private static PairHeader header(int cid, byte fillSalt, long connSeq, byte[] kcommit)
            throws Exception {
        return new PairHeader(cid, kcommit, salt(fillSalt), connSeq);
    }

    private static void readFully(SocketChannel channel, byte[] dst) throws IOException {
        ByteBuffer buf = ByteBuffer.wrap(dst);
        while (buf.hasRemaining()) {
            int n = channel.read(buf);
            if (n < 0) {
                throw new IOException("EOF：期望 " + dst.length + " 字节，只读到 " + buf.position());
            }
        }
    }

    private static void closeQuietly(SocketChannel channel) {
        if (channel == null) {
            return;
        }
        try {
            channel.close();
        } catch (IOException ignored) {
            // 已经断了
        }
    }

    /** 把 SocketChannel 包成 OutputStream（PairRecordWriter 要的是流）。 */
    private static final class ChannelOutputStream extends java.io.OutputStream {
        private final SocketChannel channel;

        ChannelOutputStream(SocketChannel channel) {
            this.channel = channel;
        }

        @Override
        public void write(int b) throws IOException {
            write(new byte[]{(byte) b}, 0, 1);
        }

        @Override
        public void write(byte[] b, int off, int len) throws IOException {
            ByteBuffer buf = ByteBuffer.wrap(b, off, len);
            while (buf.hasRemaining()) {
                if (channel.write(buf) < 0) {
                    throw new IOException("EOF while writing");
                }
            }
        }
    }
}
