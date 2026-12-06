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

    public long recordsRead() {
        return readCounter - 1;
    }

    public long recordsSent() {
        return writeCounter - 1;
    }

    @Override
    public int read(ByteBuffer dst) throws IOException {
        if (!dst.hasRemaining()) {
            return 0;
        }
        while (pos >= plain.length) {
            if (eof) {
                return -1;
            }
            if (!nextRecord()) {
                eof = true;
                return -1;
            }
        }
        int n = Math.min(dst.remaining(), plain.length - pos);
        dst.put(plain, pos, n);
        pos += n;
        return n;
    }

    @Override
    public int write(ByteBuffer src) throws IOException {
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

    /** 解下一条记录；false = 对端正常结束（第一字节就是 EOF）。 */
    private boolean nextRecord() throws IOException {
        byte[] header = new byte[PairRecordKey.HEADER_LEN];
        int got = 0;
        while (got < header.length) {
            int n = inner.read(ByteBuffer.wrap(header, got, header.length - got));
            if (n < 0) {
                if (got == 0) {
                    return false;
                }
                throw new EOFException("记录层：记录头只到了 " + got + " 字节就断了");
            }
            got += n;
        }
        int cipherLen = PairRecordKey.cipherLength(header);
        byte[] cipher = new byte[cipherLen];
        int done = 0;
        while (done < cipherLen) {
            int n = inner.read(ByteBuffer.wrap(cipher, done, cipherLen - done));
            if (n < 0) {
                throw new EOFException("记录层：密文只到了 " + done + "/" + cipherLen + " 字节就断了");
            }
            done += n;
        }
        if (readCounter == Long.MAX_VALUE) {
            throw PairException.badRecord("记录计数器耗尽");
        }
        plain = readKey.open(cipher, readCounter);
        pos = 0;
        readCounter++;
        return true;
    }

    private void writeFully(byte[] b, int off, int len) throws IOException {
        ByteBuffer buf = ByteBuffer.wrap(b, off, len);
        while (buf.hasRemaining()) {
            inner.write(buf);
        }
    }
}
