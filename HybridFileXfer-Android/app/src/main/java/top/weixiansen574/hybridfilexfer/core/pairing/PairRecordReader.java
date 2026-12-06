package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;

/**
 * 记录层接收端：把线上字节还原成原样的明文流。
 *
 * <p>三条与"读"有关的约定，都是被既有代码的形状逼出来的：
 * <ol>
 *   <li><b>干净 EOF 返回 -1，半条记录 EOF 抛错。</b>既有代码大量用 readFully 读定长字段，
 *       把 EOF 变成异常会让"对方正常断开"表现成"协议错误"，日志再也分不清；
 *       而半条记录是真的坏，必须报错。</li>
 *   <li><b>一次只解一条记录，不预读。</b>预读会在"对端等你回话"的地方把后面的字节吞掉。</li>
 *   <li><b>解密失败 = 立刻报错，不许跳过继续读。</b>记录层的计数器就是"我读到第几条"，
 *       跳过一条等于把后面的 nonce 全部错位。</li>
 * </ol>
 */
public final class PairRecordReader extends InputStream {
    private final InputStream in;
    private final PairRecordKey key;
    private long counter = 1;
    /** 当前记录解出来的明文。 */
    private byte[] plain = new byte[0];
    /** 已消费到的位置（read 允许一次只取一部分，剩下的留着下次给）。 */
    private int pos;
    private boolean eof;

    public PairRecordReader(InputStream in, PairRecordKey key) {
        this.in = in;
        this.key = key;
    }

    /** 已读到的记录条数（日志/断言用）。 */
    public long recordsRead() {
        return counter - 1;
    }

    @Override
    public int read() throws IOException {
        byte[] one = new byte[1];
        int n = read(one, 0, 1);
        return n < 0 ? -1 : (one[0] & 0xff);
    }

    @Override
    public int read(byte[] b, int off, int len) throws IOException {
        if (len == 0) {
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
        int n = Math.min(len, plain.length - pos);
        System.arraycopy(plain, pos, b, off, n);
        pos += n;
        return n;
    }

    @Override
    public int available() {
        return plain.length - pos;
    }

    /** 读满 len 字节，读不到就抛 EOFException（与 DataInputStream.readFully 同语义）。 */
    public void readFully(byte[] b, int off, int len) throws IOException {
        int done = 0;
        while (done < len) {
            int n = read(b, off + done, len - done);
            if (n < 0) {
                throw new EOFException("记录层：期望 " + len + " 字节，实际只读到 " + done);
            }
            done += n;
        }
    }

    /** 解下一条记录；返回 false 表示"对端正常结束"（第一条记录的头上就 EOF）。 */
    private boolean nextRecord() throws IOException {
        byte[] header = new byte[PairRecordKey.HEADER_LEN];
        int got = 0;
        while (got < header.length) {
            int n = in.read(header, got, header.length - got);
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
            int n = in.read(cipher, done, cipherLen - done);
            if (n < 0) {
                throw new EOFException("记录层：密文只到了 " + done + "/" + cipherLen + " 字节就断了");
            }
            done += n;
        }
        if (counter == Long.MAX_VALUE) {
            throw PairException.badRecord("记录计数器耗尽");
        }
        plain = key.open(cipher, counter);
        pos = 0;
        counter++;
        return true;
    }
}
