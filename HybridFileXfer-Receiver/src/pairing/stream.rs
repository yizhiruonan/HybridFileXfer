//! 控制通道的「可能加密」包装：`CtlReader` / `CtlWriter`。
//!
//! 为什么需要这一层：PAIR 之后控制通道上的**每一个字节**都要走记录层（文档 IS-4：
//! 不许「加密一半」）。但 `Session` 里有一百多处 `proto::read_*` / `proto::write_*`，
//! 全都直接吃 `TcpStream`；把它们逐个改成分支写法，等于在最该稳定的代码里散一百个 if。
//!
//! 所以包装做在类型上：`Session.reader/writer` 换成这两个类型，开关关着时它们就是
//! 透明的 TcpStream（行为逐字节不变），打开时同一套调用全部自动走加密。
//!
//! 三个不显眼但必须实现的细节：
//!
//! 1. **`peek` 在加密下没有对应物**。TcpStream 的 peek 是「看内核缓冲里现在有几个字节」，
//!    加密之后「字节」是密文，按密文长度判断「整帧到齐没有」是错的。所以这里维护一个
//!    **已解密缓冲**：peek 先把至少一条记录解出来放进缓冲，再按明文回答。调用方看到的
//!    语义（不消费、下一次 read 还能读到）保持不变。
//! 2. **写方向要能 `try_clone`**，因为重建通道时要把写句柄交给别处。记录层的计数器必须
//!    跟着走，否则两条句柄各自从 1 开始数 → 同一把密钥 + 重复 nonce（IS-5 明令禁止）。
//!    所以 writer 内部是 `Arc<Mutex<RecordWriter>>`，克隆共享同一份计数。
//! 3. **超时设在底层 socket 上**，不是设在记录层上：`set_read_timeout` 传下去，
//!    否则加密之后原有的「200ms 探一下」全部失效，会话会卡在阻塞读上。

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::record::{RecordKey, RecordReader, RecordWriter};
use super::PairResult;

/// 控制通道的读端。
pub struct CtlReader {
    inner: ReaderInner,
}

enum ReaderInner {
    /// 开关关着：就是原来的 TcpStream，行为一个字节都不变。
    Plain(TcpStream),
    /// 开关开着：密文进、明文出。
    Secure(SecureReader),
}

struct SecureReader {
    /// 底层 socket 的一份克隆，**只为设超时和取 peer_addr**：记录层吃掉了所有权，
    /// 而超时是设在 socket 上的，不能等到真要读的时候才设。
    sock: TcpStream,
    records: RecordReader<TcpStream>,
    /// 已解密、还没被 read 走的字节。
    buf: Vec<u8>,
    /// buf 里下一个还没读的字节位置。用「起点 + 位置」而不是 Vec::drain，
    /// 是因为 peek 之后要能原样再读出来，drain 会把数据搬来搬去。
    pos: usize,
}

impl CtlReader {
    pub fn plain(sock: TcpStream) -> CtlReader {
        CtlReader { inner: ReaderInner::Plain(sock) }
    }

    /// `sock` 交给记录层读，另克隆一份用于设超时；`key` 必须是手机→电脑方向那把。
    ///
    /// 克隆失败要当**硬错误**处理，不能退回明文：那正好是「说了要加密、实际没加」的窗口。
    pub fn secure(sock: TcpStream, key: RecordKey) -> PairResult<CtlReader> {
        let timeout_sock = sock.try_clone()?;
        // 报错日志要的三样：这条通道是谁（label）、线上紧随其后的字节（peek 句柄）、
        // 只读不消费。读的所有权在记录层手里，所以 peek 用**第三份**克隆。
        let peek_sock = sock.try_clone()?;
        let label = super::record::key_label(&key);
        Ok(CtlReader {
            inner: ReaderInner::Secure(SecureReader {
                sock: timeout_sock,
                records: RecordReader::new(sock, key)
                    .with_label(label)
                    .with_peek(move |dst| nonblocking_peek(&peek_sock, dst)),
                buf: Vec::new(),
                pos: 0,
            }),
        })
    }

    /// 现在是加密的还是明文的（调用方用它决定要不要打「已加密」的日志）。
    pub fn is_secure(&self) -> bool {
        matches!(self.inner, ReaderInner::Secure(_))
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.inner {
            ReaderInner::Plain(sock) => sock.set_read_timeout(timeout),
            ReaderInner::Secure(inner) => inner.sock.set_read_timeout(timeout),
        }
    }

    /// 同一个 socket 也管写方向：原来的代码在 `reader` 上调 `set_write_timeout`
    /// （那个 `TcpStream` 读写共用一份句柄），包装之后必须继续支持，否则调用点要分叉。
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.inner {
            ReaderInner::Plain(sock) => sock.set_write_timeout(timeout),
            ReaderInner::Secure(inner) => inner.sock.set_write_timeout(timeout),
        }
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            ReaderInner::Plain(sock) => sock.peer_addr(),
            ReaderInner::Secure(inner) => inner.sock.peer_addr(),
        }
    }

    /// 这条通道已经解出多少条记录（明文模式恒为 0：压根没有记录层）。
    pub fn records_read(&self) -> u64 {
        match &self.inner {
            ReaderInner::Plain(_) => 0,
            ReaderInner::Secure(inner) => inner.records.records_read(),
        }
    }

    /// 不消费地看一眼「现在能读到几个字节」。
    ///
    /// 明文模式下就是 TcpStream::peek；加密模式下先把一条记录解出来放进缓冲。
    /// 两条路的**返回语义一致**：不消费、超时返回超时错误、对端关闭返回 0。
    pub fn peek(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            ReaderInner::Plain(sock) => sock.peek(dst),
            ReaderInner::Secure(inner) => {
                if inner.pos >= inner.buf.len() {
                    inner.fill()?;
                }
                let available = inner.buf.len() - inner.pos;
                if available == 0 {
                    return Ok(0);
                }
                let n = available.min(dst.len());
                dst[..n].copy_from_slice(&inner.buf[inner.pos..inner.pos + n]);
                Ok(n)
            }
        }
    }
}

impl SecureReader {
    /// 解一条记录进缓冲。读满一条就返回；读不到就按 socket 的超时报错。
    fn fill(&mut self) -> io::Result<()> {
        if self.pos < self.buf.len() {
            return Ok(());
        }
        self.buf.clear();
        self.pos = 0;
        // 一次一条记录：记录层保证 read 返回的是**同一条记录**里的明文，
        // 不会跨记录拼给调用方（跨了的话帧边界就对不上了）。
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            match self.records.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(());
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Read for CtlReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            ReaderInner::Plain(sock) => sock.read(dst),
            ReaderInner::Secure(inner) => {
                if inner.pos >= inner.buf.len() {
                    inner.fill()?;
                }
                let available = inner.buf.len() - inner.pos;
                if available == 0 {
                    return Ok(0);
                }
                let n = available.min(dst.len());
                dst[..n].copy_from_slice(&inner.buf[inner.pos..inner.pos + n]);
                inner.pos += n;
                Ok(n)
            }
        }
    }
}

/// 控制通道的写端。
pub struct CtlWriter {
    inner: WriterInner,
}

enum WriterInner {
    Plain(TcpStream),
    Secure {
        sock: TcpStream,
        /// `Arc<Mutex<_>>`：`try_clone` 出来的句柄必须共享同一个计数器，
        /// 否则两条句柄各自从 1 开始数，同一把密钥 + 重复 nonce = AES-GCM 直接泄明文（IS-5）。
        records: Arc<Mutex<RecordWriter<TcpStream>>>,
    },
}

impl CtlWriter {
    pub fn plain(sock: TcpStream) -> CtlWriter {
        CtlWriter { inner: WriterInner::Plain(sock) }
    }

    /// `sock` 交给记录层写，另克隆一份用于设超时；`key` 必须是电脑→手机方向那把。
    pub fn secure(sock: TcpStream, key: RecordKey) -> PairResult<CtlWriter> {
        let timeout_sock = sock.try_clone()?;
        Ok(CtlWriter {
            inner: WriterInner::Secure {
                sock: timeout_sock,
                records: Arc::new(Mutex::new(RecordWriter::new(sock, key))),
            },
        })
    }

    pub fn is_secure(&self) -> bool {
        matches!(self.inner, WriterInner::Secure { .. })
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.inner {
            WriterInner::Plain(sock) => sock.set_write_timeout(timeout),
            WriterInner::Secure { sock, .. } => sock.set_write_timeout(timeout),
        }
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            WriterInner::Plain(sock) => sock.peer_addr(),
            WriterInner::Secure { sock, .. } => sock.peer_addr(),
        }
    }

    /// 这条通道已经写出多少**线上字节**（含每条 21 字节开销；明文模式恒为 0）。
    ///
    /// 口径写死在这里，因为「累计 45 字节」和对端的「累计读到 45 字节」必须是同一个东西 ——
    /// 差一条记录的开销就够两头对不上账了。
    pub fn bytes_sent(&self) -> u64 {
        match &self.inner {
            WriterInner::Plain(_) => 0,
            WriterInner::Secure { records, .. } => match records.lock() {
                Ok(guard) => guard.bytes_sent(),
                Err(_) => 0,
            },
        }
    }

    /// 上面那个数里属于应用层载荷的部分。
    pub fn payload_sent(&self) -> u64 {
        match &self.inner {
            WriterInner::Plain(_) => 0,
            WriterInner::Secure { records, .. } => match records.lock() {
                Ok(guard) => guard.payload_sent(),
                Err(_) => 0,
            },
        }
    }

    /// socket 自己的说法：`take_error()` + 本地/对端地址，写成一行给日志用。
    ///
    /// 「日志说写了」和「对端收到了」之间要靠这一行来夹：4 元组对得上、`take_error` 没有
    /// 错误、累计字节也在涨，那字节就已经在这个 Established 连接的发送缓冲里了。
    pub fn socket_note(&self) -> String {
        let sock = match &self.inner {
            WriterInner::Plain(sock) => sock,
            WriterInner::Secure { sock, .. } => sock,
        };
        let err = match sock.take_error() {
            Ok(None) => "无错误".to_string(),
            Ok(Some(e)) => format!("{}", e),
            Err(e) => format!("取不到（{}）", e),
        };
        match (sock.local_addr(), sock.peer_addr()) {
            (Ok(l), Ok(p)) => format!("写后 sock {}，本端 {} → 对端 {}", err, l, p),
            _ => format!("写后 sock {}", err),
        }
    }

    /// 这条通道已经写出多少条记录（明文模式恒为 0：压根没有记录层）。
    ///
    /// 用途只有一个：日志里「回了第几帧」能和这条通道的记录序号对上，
    /// 和平板侧「记录层写 序号=N」是同一把尺子。
    pub fn records_sent(&self) -> u64 {
        match &self.inner {
            WriterInner::Plain(_) => 0,
            WriterInner::Secure { records, .. } => match records.lock() {
                Ok(guard) => guard.records_sent(),
                Err(_) => 0,
            },
        }
    }

    /// 另一条指向同一连接的写句柄（重建通道时要把写端交出去）。
    pub fn try_clone(&self) -> io::Result<CtlWriter> {
        Ok(match &self.inner {
            WriterInner::Plain(sock) => CtlWriter {
                inner: WriterInner::Plain(sock.try_clone()?),
            },
            WriterInner::Secure { sock, records } => CtlWriter {
                inner: WriterInner::Secure {
                    sock: sock.try_clone()?,
                    records: Arc::clone(records),
                },
            },
        })
    }
}

impl Write for CtlWriter {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            WriterInner::Plain(sock) => sock.write(src),
            WriterInner::Secure { sock, records } => {
                let (result, index, total, payload) = {
                    let mut guard = records.lock().map_err(|_| {
                        io::Error::new(io::ErrorKind::Other, "record writer poisoned")
                    })?;
                    // 每条记录写完显式 flush 一次：`RecordWriter` 自己没有用户态缓冲
                    // （`write_all` 直接进内核），所以这步在 Windows 上是空操作 ——
                    // 但「写出去了」这件事从此不依赖「我们记得它没有缓冲」这个前提。
                    // 控制通道 250ms 才一轮，这点代价可以忽略。
                    let result = guard
                        .write(src)
                        .and_then(|n| guard.flush().map(|_| n));
                    (
                        result,
                        guard.records_sent(),
                        guard.bytes_sent(),
                        guard.payload_sent(),
                    )
                };
                // 写侧留痕：真机上"前 11 次都回了、第 12 次之后平板不动"当时分不出是
                // "电脑没写"还是"写了但对面没收到"—— 两侧日志各说各话。加密之后一个
                // `proto::write_*` 调用就是**一条记录**，所以这里的 len 就是那一段明文的
                // 字节数，`第 K 条记录` 可以和平板侧的记录序号直接对账。
                if let Ok(n) = &result {
                    // 这一行是**写完之后**打的（`write` 返回 Ok 才走到这里），所以它证明
                    // 的不是「准备写」而是「这些字节已经交给内核」。再把 socket 自己的说法
                    // 一并带上：`take_error` 是 WinSock 攒下的异步错误，`累计字节` 和对端
                    // 收到的字节一比就知道差在哪一段，`本端→对端` 能当场认出「写到了另一条
                    // 连接上」（今天安卓侧那个变量遮蔽 bug 就长这样：日志有、对端没有）。
                    let so_err = match sock.take_error() {
                        Ok(None) => "无错误".to_string(),
                        Ok(Some(e)) => format!("{}", e),
                        Err(e) => format!("取不到（{}）", e),
                    };
                    let who = match (sock.local_addr(), sock.peer_addr()) {
                        (Ok(l), Ok(p)) => format!("，本端 {} → 对端 {}", l, p),
                        _ => String::new(),
                    };
                    crate::log::debug(&format!(
                        "控制通道写：载荷 {} 字节 → 第 {} 条记录（线上 {} 字节 = 头 5 + 密文 {}（含标签 16）；\
                         写后 sock {}，累计线上 {} 字节 = 载荷 {} + 开销 {}×{}{}）",
                        n,
                        index,
                        n + RecordWriter::<TcpStream>::OVERHEAD as usize,
                        n + 16,
                        so_err,
                        total,
                        payload,
                        RecordWriter::<TcpStream>::OVERHEAD,
                        index,
                        who
                    ));
                }
                result
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            WriterInner::Plain(sock) => sock.flush(),
            WriterInner::Secure { records, .. } => {
                let mut guard = records.lock().map_err(|_| {
                    io::Error::new(io::ErrorKind::Other, "record writer poisoned")
                })?;
                guard.flush()
            }
        }
    }
}

#[cfg(test)]
mod overhead {
    //! 记录层在 Rust 侧的开销：同一份 1 GiB 走「裸 socket」与「记录层」各一遍。
    //!
    //! 为什么必须量：加密不能以「速度腰斩」为代价上线。掉超过 5% 先查实现
    //! （最常见的是每块重新建 cipher、或每次 write 都分配缓冲），而不是先去怪算法。
    //! 默认 `#[ignore]`：一次要几秒，不该进每次 CI。
    //!
    //! 用真实回环 socket 而不是 Vec 收集：Vec 会把内存带宽当成下限，
    //! 而线上真实的对照物是「同一条 socket 不加密时多快」。

    use super::*;
    use crate::pairing::record::{RecordKey, RecordWriter, HEADER_LEN, TAG_LEN};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Instant;

    const BLOCK: usize = 1024 * 1024;
    const BLOCKS: usize = 1024; // 1 GiB

    /// 读到 EOF 为止（不是读到「够数」为止）。
    ///
    /// 读够数就停会让密文流少算尾巴上的几十 KB，然后「密文总长 = 明文 + 每条 21 字节」
    /// 这条断言会以「少了 513 字节」的方式失败 —— 差的不是加密，是消费者没读完。
    fn drain(mut sock: TcpStream) -> thread::JoinHandle<usize> {
        thread::spawn(move || {
            let mut buf = vec![0u8; 256 * 1024];
            let mut got = 0usize;
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => break,
                }
            }
            got
        })
    }

    /// 返回 (耗时秒, 对端收到字节数)
    fn run(secure: bool) -> (f64, usize) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = thread::spawn(move || listener.accept().unwrap());
        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_nodelay(true).unwrap();
        let (peer, _) = acceptor.join().unwrap();
        let consumer = drain(peer);

        let payload = vec![0x5au8; BLOCK];
        let started = Instant::now();
        if secure {
            let key = RecordKey::new(&[7u8; 32], [1, 2, 3, 4], 0, 0).unwrap();
            let mut writer = RecordWriter::new(&mut sock, key);
            for _ in 0..BLOCKS {
                writer.write_all(&payload).unwrap();
            }
        } else {
            for _ in 0..BLOCKS {
                sock.write_all(&payload).unwrap();
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        drop(sock);
        let got = consumer.join().unwrap();
        (elapsed, got)
    }

    #[test]
    #[ignore = "手动量：cargo test --lib record_layer_overhead -- --ignored --nocapture"]
    fn record_layer_overhead() {
        let (plain_s, plain_n) = run(false);
        let (secure_s, secure_n) = run(true);
        let plain_mb = (plain_n as f64 / (1024.0 * 1024.0)) / plain_s;
        let secure_mb = (secure_n as f64 / (1024.0 * 1024.0)) / secure_s;
        eprintln!(
            "1 GiB 裸 socket：{:.2}s（{:.0} MB/s，收到 {} 字节）",
            plain_s, plain_mb, plain_n
        );
        eprintln!(
            "1 GiB 记录层：  {:.2}s（{:.0} MB/s，收到 {} 字节）",
            secure_s, secure_mb, secure_n
        );
        eprintln!(
            "差值：{:+.1}%（1 GiB）",
            (secure_s - plain_s) / plain_s * 100.0
        );
        // 密文流比明文多出来的是每条的 5 字节头和 16 字节认证标签 —— 必须**正好**这么多：
        // 少一条就是丢数据，多一条就是记录了意料之外的东西。
        assert_eq!(
            secure_n,
            plain_n + BLOCKS * (HEADER_LEN + TAG_LEN),
            "记录层的额外字节数不对"
        );
        assert_eq!(plain_n, BLOCK * BLOCKS, "裸 socket 就没收全");
    }
}

/// 一条**传输**通道。
///
/// 明文时它就是原来是那个 `TcpStream`；绑定记录层之后，读写各自走一个方向的记录层。
/// 为什么要包一层而不是直接换掉 `transfers` 里的类型：传输通道有四五处会被
/// 「探活 / 中止 / 关掉 / try_clone 出去给 worker 线程」用到，包一层能让这些调用点
/// 少改（`shutdown` / `set_*_timeout` / `try_clone` 的签名与 `TcpStream` 一致），
/// 每一处少改一个字，就少一次「改漏了但编译还是过」的机会。
pub struct DataChannel {
    /// 超时、shutdown、abort、探活都用它（加密时读写用的是另外 dup 出来的两个句柄）。
    sock: TcpStream,
    /// `None` 就是明文通道 —— 开关关闭时走的正是这条路，线上字节一个都不变。
    cipher: Option<Arc<ChannelCipher>>,
}

struct ChannelCipher {
    /// 手机→电脑方向（dir=1），电脑读。
    reader: Mutex<RecordReader<TcpStream>>,
    /// 电脑→手机方向（dir=0），电脑写。
    writer: Mutex<RecordWriter<TcpStream>>,
}

impl DataChannel {
    /// 明文通道。
    ///
    /// 传输通道请走 `pairing::channel_open::open_transfer_channel`：它才持有「开关开不开、
    /// 密钥有没有」这两个事实。绕过它直接调用这里，结果是「配对开着、通道却是明文」——
    /// 而这在线上看起来和正常连接一模一样，只有逐字节看流量才发现。
    ///
    /// 可见性收在 `pairing` 之内（`pub(super)` 而不是 `pub(crate)`）：crate 里另一个
    /// 应该调到这里的地方是 `session.rs`，用 `pub(crate)` 拦不住它 —— 同 crate 内照样能编过，
    /// 于是「写错」依旧安静地成立。收在 pairing 里，session.rs 再想绕过它就是一个编译错误。
    pub(super) fn plain(sock: TcpStream) -> DataChannel {
        DataChannel { sock, cipher: None }
    }

    /// 绑定记录层：`up` 是电脑→手机方向，`down` 是手机→电脑方向。
    ///
    /// 两个方向各 dup 一个句柄：读线程和写线程同时跑，共用一个 fd 也能work，
    /// 但超时设置是**整条连接**的属性，dup 之后各管各的更好推理。
    pub fn secure(sock: TcpStream, up: RecordKey, down: RecordKey) -> io::Result<DataChannel> {
        let r = sock.try_clone()?;
        let w = sock.try_clone()?;
        // 同 CtlReader：读方向出问题时要知道是**哪条通道**、线上那几个字节是什么。
        let peek_sock = sock.try_clone()?;
        let label = super::record::key_label(&down);
        Ok(DataChannel {
            sock,
            cipher: Some(Arc::new(ChannelCipher {
                reader: Mutex::new(
                    RecordReader::new(r, down)
                        .with_label(label)
                        .with_peek(move |dst| nonblocking_peek(&peek_sock, dst)),
                ),
                writer: Mutex::new(RecordWriter::new(w, up)),
            })),
        })
    }


    /// 把一条刚连上的传输通道绑进记录层：**先发 33 字节 HFXT 明文报头，之后每个字节都是记录**。
    ///
    /// 这是 §5.5 的落点。三件事必须一起做，少一件线上就错：
    /// 1. 发报头（`csalt`/`conn_seq` 是这条路唯一的「新」信息，手机靠它配出密钥）；
    /// 2. 用**同一个** csalt/conn_seq 派生本通道的两把方向密钥；
    /// 3. 之后所有读写都走记录层 —— 报头之后哪怕漏一个字节明文出去，两端就会永久错位。
    /// 借 socket 而不是吃掉它：绑定失败时调用方要能退回明文，
    /// 不然「绑不上」就只剩「把这条连接扔掉」一条路。
    pub fn bind(
        sock: &TcpStream,
        prk: &[u8],
        cid: u8,
        name: &[u8],
        csalt: super::channel::Csalt,
        conn_seq: u32,
        prefixes: ([u8; 4], [u8; 4]),
    ) -> super::PairResult<DataChannel> {
        let header = super::bind::BindHeader::new(prk, cid, name, csalt, conn_seq)?;
        let mut head = sock.try_clone().map_err(|_| super::PairError::Io)?;
        head.write_all(&header.encode()).map_err(|_| super::PairError::Io)?;
        let (up, down) =
            super::channel::channel_record_keys(prk, cid, name, &csalt, prefixes.0, prefixes.1, conn_seq)?;
        DataChannel::secure(sock.try_clone().map_err(|_| super::PairError::Io)?, up, down)
            .map_err(|_| super::PairError::Io)
    }

    pub fn is_secure(&self) -> bool {
        self.cipher.is_some()
    }

    pub fn try_clone(&self) -> io::Result<DataChannel> {
        Ok(DataChannel {
            sock: self.sock.try_clone()?,
            cipher: self.cipher.clone(),
        })
    }

    pub fn set_nodelay(&self, on: bool) -> io::Result<()> {
        self.sock.set_nodelay(on)
    }

    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.sock.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.sock.set_write_timeout(timeout)
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)
    }

    pub fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.sock.peer_addr()
    }

    pub fn abort(&self) {
        crate::netif::abort(&self.sock)
    }

    /// 只探不读（暂停期间探活用）。加密时 peek 到的是密文，但调用方只关心「有没有数据 / 断没断」，
    /// 这两个结论对密文同样成立。
    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.sock.peek(buf)
    }

    /// 探活结论（`Probe`）：不只有「关没关」，还带上「凭什么这么判」。
    pub fn peer_state(&self) -> Probe {
        probe(&self.sock)
    }

    /// 探活：口径就是下面的 `probe_closed`，只是作用在本通道的 socket 上。
    ///
    /// 加密通道也走同一个判据：这里只关心「对端 FIN/RST 到了没有」，
    /// 队列里有没有密文不影响结论（有数据一律算活着）。
    pub fn peer_closed(&self) -> bool {
        probe_closed(&self.sock)
    }
}

impl Read for DataChannel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.cipher {
            None => self.sock.read(buf),
            Some(cipher) => {
                let mut guard = cipher
                    .reader
                    .lock()
                    .map_err(|_| io::Error::new(io::ErrorKind::Other, "record reader poisoned"))?;
                guard.read(buf)
            }
        }
    }
}

impl Write for DataChannel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.cipher {
            None => self.sock.write(buf),
            Some(cipher) => {
                let mut guard = cipher
                    .writer
                    .lock()
                    .map_err(|_| io::Error::new(io::ErrorKind::Other, "record writer poisoned"))?;
                guard.write(buf)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &self.cipher {
            None => self.sock.flush(),
            Some(cipher) => {
                let mut guard = cipher
                    .writer
                    .lock()
                    .map_err(|_| io::Error::new(io::ErrorKind::Other, "record writer poisoned"))?;
                guard.flush()
            }
        }
    }
}

/// 探活：对端 FIN/RST 到了没有。
///
/// 判据**只有这一份**：控制循环走 `DataChannel::peer_closed`、传输线程直接用这里。
/// 两处一旦分叉，就会出现「控制循环认为断了、传输线程认为还活着」这种最难查的状态。
///
/// 用「非阻塞 + peek」而不是「1ms 读超时 + peek」：Windows 上 SO_RCVTIMEO 对某些连接
/// 不生效（实测 set_read_timeout(1ms) 返回 Ok，紧接着的 peek 阻塞 30 秒）。
/// 非阻塞 peek：只为「报错时把线上字节看清楚」，不消费、不阻塞。
///
/// 和下面的 `probe_closed` 是同一手法：Windows 上 SO_RCVTIMEO 对某些连接不生效
/// （实测 `set_read_timeout(1ms)` 返回 Ok，紧接着的 peek 照样阻塞 30 秒），
/// 所以只能用 non-blocking 翻一下再翻回来。
pub(crate) fn nonblocking_peek(sock: &TcpStream, dst: &mut [u8]) -> io::Result<usize> {
    sock.set_nonblocking(true)?;
    let got = sock.peek(dst);
    let _ = sock.set_nonblocking(false);
    got
}

pub fn probe_closed(sock: &TcpStream) -> bool {
    probe(sock).is_closed()
}

/// 探活的结论：不只有「关没关」，还有**凭什么这么判**。
///
/// 为什么要把一个 bool 拆成四态：真机上出现过「6 条刚齐，同一毫秒里 5 条被判死」，
/// 当时日志里只有一句「剔除已断开的传输通道」，分不出是
/// **对端真的发了 FIN**（那就该重连，探活没错）还是**探测自己看错了**
/// （非阻塞翻错 / 句柄失效 / RST 半途）—— 这两件事的修法正好相反，
/// 而在原来看不出区别。判据仍然只有这一份，只是结论带上原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// 队列里有字节：对端活着，而且刚发过东西
    Data,
    /// 没数据、连接还在（非阻塞 peek 的 WouldBlock）
    Idle,
    /// peek 返回 0：对端发了 FIN
    Fin,
    /// 出错了：RST、句柄失效、传输层故障…
    Error(io::ErrorKind),
    /// 连非阻塞都切不过去：探不了，**别拿它当「已断」**
    Unavailable,
}

impl Probe {
    /// 「这条连接还能用吗」。只有 Fin 和 Error 算死；
    /// `Unavailable` 是**我们探不了**、不是**它断了** —— 旧实现把它算成断，
    /// 一旦某个 socket 的 FIONBIO 失败（比如句柄被别处关掉），就会凭空少一条通道。
    pub fn is_closed(self) -> bool {
        matches!(self, Probe::Fin | Probe::Error(_))
    }

    /// 日志里的一小段：让「为什么判死」留在现场。
    pub fn short(self) -> &'static str {
        match self {
            Probe::Data => "有数据",
            Probe::Idle => "空闲",
            Probe::Fin => "FIN",
            Probe::Error(io::ErrorKind::ConnectionReset) => "RST",
            Probe::Error(io::ErrorKind::ConnectionAborted) => "RST",
            Probe::Error(_) => "错误",
            Probe::Unavailable => "探不了",
        }
    }
}

/// 探活的**唯一**实现：非阻塞 peek 一眼。
///
/// 判据的关键是「`Ok(0)` 与 `WouldBlock` 必须是两个结论」：
///   * `Ok(0)`           → 对端 FIN（Windows 与 POSIX 同义），死；
///   * `Err(WouldBlock)` → 队列空但连接在，活。**这一条最容易被写成 `Err(_) => 死`**，
///     那样空闲的连接会被成片误判 —— 而空闲正是传输通道的常态。
pub fn probe(sock: &TcpStream) -> Probe {
    if sock.set_nonblocking(true).is_err() {
        return Probe::Unavailable;
    }
    let mut probe = [0u8; 1];
    let result = match sock.peek(&mut probe) {
        Ok(n) if n > 0 => Probe::Data,
        Ok(_) => Probe::Fin,
        Err(ref e) if is_timeout(e) => Probe::Idle,
        Err(ref e) => Probe::Error(e.kind()),
    };
    let _ = sock.set_nonblocking(false);
    result
}

#[cfg(test)]
mod probe_state {
    //! 探活的四态必须分得开：把「空闲」「有数据」「对端 FIN」「探不了」混成一个 bool，
    //! 真机上一次成片「剔除」就没法归因（2026-11-30 那次就是靠这里的区分才查出
    //! 是手机真的发了 FIN，而不是我们自己看错）。

    use super::{probe, probe_closed, Probe};
    use std::io::Write;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    fn eventually(mut f: impl FnMut() -> Probe) -> Probe {
        let mut state = f();
        for _ in 0..100 {
            if state != Probe::Idle {
                return state;
            }
            std::thread::sleep(Duration::from_millis(10));
            state = f();
        }
        state
    }

    #[test]
    fn idle_connection_is_alive_not_closed() {
        let (client, _server) = pair();
        // 刚建立、谁都没发数据：非阻塞 peek 报 WouldBlock，必须判「空闲」
        assert_eq!(probe(&client), Probe::Idle);
        assert!(!probe_closed(&client), "空闲的新连接不能被判成已断");
    }

    #[test]
    fn pending_bytes_are_alive() {
        let (client, mut server) = pair();
        server.write_all(b"x").expect("write");
        assert_eq!(eventually(|| probe(&client)), Probe::Data);
        assert!(!probe_closed(&client));
    }

    #[test]
    fn peer_fin_is_reported_as_fin() {
        let (client, server) = pair();
        // 半关：对端只发 FIN，不发 RST —— 这才是真机上「手机把通道关了」的形状
        server.shutdown(Shutdown::Write).expect("shutdown");
        assert_eq!(eventually(|| probe(&client)), Probe::Fin);
        assert!(probe_closed(&client));
    }

    #[test]
    fn probe_verdicts_map_to_closed_correctly() {
        assert!(Probe::Fin.is_closed(), "FIN 算断");
        assert!(Probe::Error(std::io::ErrorKind::ConnectionReset).is_closed(), "RST 算断");
        assert!(!Probe::Idle.is_closed(), "空闲不算断");
        assert!(!Probe::Data.is_closed(), "有数据当然不算断");
        assert!(
            !Probe::Unavailable.is_closed(),
            "「探不了」不等于「断了」——旧实现把 FIONBIO 失败算成已断，会凭空少一条通道"
        );
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod wire {
    //! 验收二：一条绑好的传输通道，线上到底是什么。
    //!
    //! 两条用例必须**同时**成立，缺一条就只是自我安慰：
    //!   * 只搜明文：可能因为块被切碎、每段都短到搜不出长串而通过；
    //!   * 只做反证：可能因为解析方式不对而「恰好」失败，其实线上还是明文。

    use super::*;
    use crate::pairing::bind::{BindHeader, BIND_LEN};
    use crate::pairing::channel::{channel_record_keys, Csalt};
    use crate::pairing::record::{RecordReader, TAG_LEN, HEADER_LEN};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn prk() -> Vec<u8> {
        let mut out = vec![0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7);
        }
        out
    }

    fn prefixes() -> ([u8; 4], [u8; 4]) {
        ([1, 2, 3, 4], [5, 6, 7, 8])
    }

    /// 明文里塞两种可识别特征：一段固定标记 + 大段重复字节。
    fn plaintext() -> Vec<u8> {
        let marker = b"HFX-PLAINTEXT-MARKER";
        let mut data = vec![0x5au8; 4 * 64 * 1024];
        for chunk in 0..4 {
            let at = chunk * (64 * 1024);
            data[at..at + marker.len()].copy_from_slice(marker);
        }
        data
    }

    /// 把一条绑好的通道写满，返回 (线上字节, 明文)。
    fn capture() -> (Vec<u8>, Vec<u8>, BindHeader) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let salt: Csalt = [9u8; 16];
        let phone = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut all = Vec::new();
            sock.read_to_end(&mut all).unwrap();
            all
        });
        let sock = TcpStream::connect(addr).unwrap();
        sock.set_nodelay(true).unwrap();
        let mut channel = DataChannel::bind(
            &sock,
            &prk(),
            3,
            b"wlan0#2",
            salt,
            1,
            prefixes(),
        )
        .unwrap();
        let data = plaintext();
        // 分 4 次写：记录条数 > 1，长度断言才有意义
        for chunk in data.chunks(64 * 1024) {
            channel.write_all(chunk).unwrap();
        }
        channel.flush().unwrap();
        drop(channel);
        // 这份实体句柄也必须在 join 之前关掉：`bind` 只借用 `&TcpStream`，`try_clone`
        // 出来的只是同一个 socket 的另外几份句柄，只要这里还留着一份，本端就永远发不出 FIN，
        // 对端的 `read_to_end` 等不到 EOF —— 下面那个 join 是**永久阻塞**，不是慢。
        // （这就是「cargo test --lib 永远没有 test result 行」的根因。）
        drop(sock);
        let wire = phone.join().unwrap();
        let header = BindHeader::decode(&wire[..BIND_LEN]).unwrap();
        (wire, data, header)
    }

    /// 线上不得出现任何可识别的明文；且长度必须是「明文 + 每条 21 字节」。
    #[test]
    fn wire_bytes_contain_no_recognizable_plaintext() {
        let (wire, data, _) = capture();
        let body = &wire[BIND_LEN..];

        let marker = b"HFX-PLAINTEXT-MARKER";
        assert!(
            !body.windows(marker.len()).any(|w| w == marker),
            "线上出现了明文的固定标记"
        );
        // 64 字节以上的 0x5a 长串：只在真明文里才有
        let run = body.windows(64).any(|w| w.iter().all(|b| *b == 0x5a));
        assert!(!run, "线上出现了 64 字节的 0x5a 长串 —— 明文没加密");

        // 每条记录 = 5 字节头 + 明文 + 16 字节 tag
        let per_record = HEADER_LEN + TAG_LEN;
        let records = 4;
        assert_eq!(
            body.len(),
            data.len() + records * per_record,
            "线上长度不对：要么有条目没变成记录，要么多记了东西"
        );
    }

    /// 反证：把线上字节当明文解析，得不到原内容。
    #[test]
    fn wire_bytes_are_not_parseable_as_plaintext() {
        let (wire, data, header) = capture();
        let body = &wire[BIND_LEN..];

        // ① 逐字节直接比：不同（这条在「块被切碎」时也成立，因为它比的是全长）
        assert_ne!(body, &data[..], "线上字节就是明文本身");
        // ② 打乱段序/切段后仍不应该找到一个长度 >= 1 KiB 的明文片段
        let probe = &data[1024..1024 + 1024];
        assert!(
            !body.windows(probe.len()).any(|w| w == probe),
            "线上某处能直接找到 1 KiB 明文片段"
        );
        // ③ 用正确的密钥解出来必须等于明文 —— 说明上面找不到不是「写坏了」
        let (up, _down) = channel_record_keys(
            &prk(),
            header.cid,
            b"wlan0#2",
            &header.csalt,
            prefixes().0,
            prefixes().1,
            header.conn_seq,
        )
        .unwrap();
        let mut reader = RecordReader::new(&body[..], up);
        let mut back = Vec::new();
        reader.read_to_end(&mut back).unwrap();
        assert_eq!(back, data, "用正确密钥解回来必须等于原文");
    }
}
