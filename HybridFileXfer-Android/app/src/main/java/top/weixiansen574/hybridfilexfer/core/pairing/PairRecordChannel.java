package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.EOFException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.ByteChannel;

/**
 * 一条传输通道（或控制通道）的记录层外壳，实现 {@link ByteChannel}。
 *
 * <p>之所以做成 ByteChannel 而不是流：既有代码把 socket 包成 {@code DataByteChannel}
 * （它自己就要一个 ByteChannel），所以 {@code new DataByteChannel(new PairRecordChannel(...))}
 * 就能让上层一个字节都不用改 —— 帧语义、readFully 语义、NODELAY 全都不动。
 *
 * <p>读侧与写侧各有一套计数器（都从 1 起）：同一把密钥下 nonce = 前缀 ‖ 计数器，
 * 两端的"第 n 条"必须一致。这也是为什么读写出错时**不能**"跳一条继续"——
 * 跳过一条会让后面的 nonce 全部错位，于是从那一刻起所有记录都解不开。
 */
public final class PairRecordChannel implements ByteChannel {
    private final ByteChannel inner;
    private final Object writeModeLock = new Object();
    private final PairRecordKey readKey;
    private final PairRecordKey writeKey;

    private long readCounter = 1;
    private long writeCounter = 1;
    /** 当前记录解出来的明文。 */
    private byte[] plain = new byte[0];
    private int pos;
    private boolean eof;

    public PairRecordChannel(ByteChannel inner, PairRecordKey readKey, PairRecordKey writeKey) {
        this.inner = inner;
        this.readKey = readKey;
        this.writeKey = writeKey;
    }

    /** Read socket metadata without exposing the raw socket or bypassing the record layer. */
    public java.net.InetSocketAddress getRemoteAddress() throws IOException {
        if (inner instanceof java.nio.channels.SocketChannel) {
            java.net.SocketAddress address = ((java.nio.channels.SocketChannel) inner).getRemoteAddress();
            if (address instanceof java.net.InetSocketAddress) return (java.net.InetSocketAddress) address;
        }
        return null;
    }

    public long recordsRead() {
        return readCounter - 1;
    }

    public long recordsSent() {
        return writeCounter - 1;
    }

    @Override
    public int read(ByteBuffer dst) throws IOException {
        if (!dst.hasRemaining()) return 0;
        int n;
        do { n = readOnce(dst); } while (n == 0);
        return n;
    }

    private int readOnce(ByteBuffer dst) throws IOException {
        if (!dst.hasRemaining()) return 0;
        if (pos >= plain.length) {
            if (eof) return -1;
            int progress = nextRecord();
            if (progress < 0) eof = true;
            if (progress <= 0) return progress;
        }
        int n = Math.min(dst.remaining(), plain.length - pos);
        dst.put(plain, pos, n);
        pos += n;
        return n;
    }

    @Override
    public int write(ByteBuffer src) throws IOException {
        synchronized (writeModeLock) {
            return writeRecord(src);
        }
    }

    private int writeRecord(ByteBuffer src) throws IOException {
        int len = src.remaining();
        if (len == 0) {
            // 空写不封记录（对端会把 len < 16 当坏帧）。
            return 0;
        }
        if (len > PairRecordKey.MAX_PLAINTEXT) {
            throw PairException.badRecord("一次写入 " + len + " 字节超过单条记录上限 "
                    + PairRecordKey.MAX_PLAINTEXT);
        }
        if (writeCounter == Long.MAX_VALUE) {
            // 与 PairRecordWriter 同一条理由：宁可断，也不许回绕（回绕 = nonce 复用）。
            throw PairException.badRecord("记录计数器耗尽");
        }
        byte[] plainBytes = new byte[len];
        src.get(plainBytes);
        byte[] cipher = writeKey.seal(plainBytes, 0, len, writeCounter);
        byte[] header = PairRecordKey.header(cipher.length);
        writeFully(header, 0, header.length);
        writeFully(cipher, 0, cipher.length);
        writeCounter++;
        return len;
    }

    @Override
    public boolean isOpen() {
        return inner.isOpen();
    }

    @Override
    public void close() throws IOException {
        inner.close();
    }

    private final ByteBuffer recordHeader = ByteBuffer.allocate(PairRecordKey.HEADER_LEN);
    private ByteBuffer ciphertext;

    /** 单次推进；非阻塞底层暂无数据时保留半条记录，不会丢掉密文。 */
    private int nextRecord() throws IOException {
        if (ciphertext == null) {
            int n = inner.read(recordHeader);
            if (n < 0) {
                if (recordHeader.position() == 0) return -1;
                throw new EOFException("记录层：记录头未读完");
            }
            if (recordHeader.hasRemaining()) return 0;
            ciphertext = ByteBuffer.allocate(PairRecordKey.cipherLength(recordHeader.array()));
        }
        if (inner.read(ciphertext) < 0) throw new EOFException("记录层：密文未读完");
        if (ciphertext.hasRemaining()) return 0;
        if (readCounter == Long.MAX_VALUE) throw PairException.badRecord("记录计数器耗尽");
        plain = readKey.open(ciphertext.array(), readCounter++);
        pos = 0;
        recordHeader.clear();
        ciphertext = null;
        return 1;
    }

    /** 只改变读取模式；调用方仍从记录层取明文，不直接读 socket。 */
    public int readNonBlocking(ByteBuffer dst) throws IOException {
        if (!(inner instanceof java.nio.channels.SocketChannel)) return read(dst);
        java.nio.channels.SocketChannel socket = (java.nio.channels.SocketChannel) inner;
        synchronized (writeModeLock) {
            boolean blocking = socket.isBlocking();
            if (blocking) socket.configureBlocking(false);
            try {
                return readOnce(dst);
            } finally {
                if (blocking && socket.isOpen()) socket.configureBlocking(true);
            }
        }
    }

    private void writeFully(byte[] b, int off, int len) throws IOException {
        ByteBuffer buf = ByteBuffer.wrap(b, off, len);
        while (buf.hasRemaining()) {
            inner.write(buf);
        }
    }
}
