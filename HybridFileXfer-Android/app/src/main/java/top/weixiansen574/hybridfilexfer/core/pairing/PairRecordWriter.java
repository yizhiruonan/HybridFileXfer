package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.IOException;
import java.io.OutputStream;

/**
 * 记录层发送端：**每次 write() 封一条记录，绝不做延迟缓冲**（文档 §5.6）。
 *
 * <p><b>为什么不缓冲</b>：既有代码是直写裸 socket，大量地方写完不 flush
 * （例如 session.rs 里连写 4 个字段都不 flush）。一旦这里加一层缓冲，
 * 对端"等这几个字节才能继续"的地方就会死锁 —— 现象是"传着传着不动了"，
 * 而两端的日志都停留在"已发送"。
 *
 * <p>代价是一个 1 MiB 块在发送侧被拆成约 9 条记录（8 个小字段 + 数据），
 * 每条多 5 字节头 + 16 字节标签 ≈ 0.024% 开销，可以接受。
 *
 * <p>计数器从 1 起（§5.13.9），只增不减；溢出判错而不是回绕 ——
 * 回绕等于把 nonce 从头用一遍，AES-GCM 在这种情况下会直接泄露明文异或。
 */
public final class PairRecordWriter extends OutputStream {
    private final OutputStream out;
    private final PairRecordKey key;
    private long counter = 1;
    /** 复用的拼装缓冲：头 + 密文 + 标签一次写出（分两次写会多出一个 5 字节的独立 TCP 段）。 */
    private byte[] scratch = new byte[0];

    public PairRecordWriter(OutputStream out, PairRecordKey key) {
        this.out = out;
        this.key = key;
    }

    /** 已发出的记录条数（日志/断言用）。 */
    public long recordsSent() {
        return counter - 1;
    }

    @Override
    public void write(int b) throws IOException {
        write(new byte[]{(byte) b}, 0, 1);
    }

    @Override
    public void write(byte[] b, int off, int len) throws IOException {
        if (len == 0) {
            // 空写不产出记录：对端会把 len < 16 当成坏帧，等于凭空制造一个错误。
            return;
        }
        if (len > PairRecordKey.MAX_PLAINTEXT) {
            throw PairException.badRecord("一次写入 " + len + " 字节超过单条记录上限 "
                    + PairRecordKey.MAX_PLAINTEXT);
        }
        if (counter == Long.MAX_VALUE) {
            // u64 计数器实际耗尽时才判错：宁可断，也不许回绕（回绕 = nonce 复用 = 泄明文）。
            throw PairException.badRecord("记录计数器耗尽");
        }
        int cipherLen = len + PairRecordKey.TAG_LEN;
        byte[] cipher = key.seal(b, off, len, counter);
        if (cipher.length != cipherLen) {
            // 只有实现错才会到这里，但它一旦发生，线上会永久错位 —— 当场判错。
            throw PairException.badRecord("密文长度异常：" + cipher.length + " ≠ " + cipherLen);
        }
        byte[] header = PairRecordKey.header(cipherLen);
        int total = PairRecordKey.HEADER_LEN + cipherLen;
        if (scratch.length != total) {
            scratch = new byte[total];
        }
        System.arraycopy(header, 0, scratch, 0, PairRecordKey.HEADER_LEN);
        System.arraycopy(cipher, 0, scratch, PairRecordKey.HEADER_LEN, cipherLen);
        out.write(scratch, 0, total);
        counter++;
    }

    @Override
    public void flush() throws IOException {
        out.flush();
    }

    @Override
    public void close() throws IOException {
        out.close();
    }
}
