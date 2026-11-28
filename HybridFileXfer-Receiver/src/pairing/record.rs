//! 记录层：把裸 TCP 换成"一条记录一次加密"的外壳。
//!
//! 设计要点（文档 §5.6、§5.15，改动前请先读）：
//!
//! 1. **每次 write() 封一条记录，不做缓冲。** 既有代码是直写裸 TcpStream，
//!    大量地方写完不 flush（例如 session.rs:1044-1049 连写 4 个字段都不 flush），
//!    一旦加缓冲就会在"对端等数据"的地方死锁。代价是一个 1 MiB 块被拆成约 9 条记录
//!    （8 个小字段 + 数据），额外开销 0.02%，可以接受。
//! 2. **一条记录一次 send，所以 TCP_NODELAY 必须一直开着。** 关掉的话 Nagle 会扣住
//!    后面 8 个小段等 ACK，配合对端延迟 ACK（Android 约 40ms）每块多等 300ms 量级，
//!    吞吐掉一个数量级，而现象看起来像"配对把速度弄慢了"。
//! 3. **nonce 永不复用**：同一把密钥只服务一条连接，连接一换（包括取消后重建通道）
//!    就换 csalt ⇒ 换密钥 ⇒ 计数器才允许归零。IS-5。
//! 4. **AAD 里钉住通道号和方向**：AEAD 只保证"这串字节没被改"，不保证"它属于这条连接"。
//!    不带 AAD 就能把 A 通道的密文搬到 B 通道，两端都不会报错。

use std::io::{self, Read, Write};

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};

use super::{PairError, PairResult};

/// 记录类型：2 = 应用数据。阶段 1 只定义这一个。
pub const RECORD_TYPE_APP: u8 = 2;
/// AES-GCM 认证标签长度。
pub const TAG_LEN: usize = 16;
/// 记录头长度：1 字节类型 + 4 字节长度。
pub const HEADER_LEN: usize = 5;
/// 单条记录的最大明文字节数。
///
/// 取 1 MiB + 16：合法路径里最大的一次 write 就是一个整块（proto::BLOCK_SIZE），
/// 留 16 字节余量给"块 + 尾部小字段"这种可能的合并写。超了就判错而不是截断 ——
/// 对端送来的长度是攻击者可控的，按它分配内存等于把内存交给对面。
pub const MAX_PLAINTEXT: usize = 1024 * 1024 + 16;

/// 一条连接的一个方向所用的记录密钥。
pub struct RecordKey {
    aead: LessSafeKey,
    /// nonce 前 4 字节，由 HKDF 派生（两端一致）。
    prefix: [u8; 4],
    /// 通道号：控制通道用 0xFF，传输通道用网卡清单下标。
    cid: u8,
    /// 方向：0 = 电脑→手机，1 = 手机→电脑。
    dir: u8,
    /// 这条连接在 HFXT 报头里报的 `conn_seq`（控制通道恒为 0）。
    ///
    /// 它**必须**进 AAD，见 `aad()` 的注释 —— 报头里别的字节改了都会在别处失败，
    /// 只有它改了哪儿都不报错。
    conn_seq: u32,
}

impl RecordKey {
    /// 控制通道用：没有 HFXT 报头，`conn_seq` 记 0。
    pub fn new(key: &[u8; 32], prefix: [u8; 4], cid: u8, dir: u8) -> PairResult<RecordKey> {
        RecordKey::new_bound(key, prefix, cid, dir, 0)
    }

    /// 传输通道用：把这条连接在 HFXT 报头里报过的 `conn_seq` 一起钉进 AAD。
    pub fn new_bound(
        key: &[u8; 32],
        prefix: [u8; 4],
        cid: u8,
        dir: u8,
        conn_seq: u32,
    ) -> PairResult<RecordKey> {
        let unbound = UnboundKey::new(&aead::AES_256_GCM, key).map_err(|_| PairError::BadRecord)?;
        Ok(RecordKey {
            aead: LessSafeKey::new(unbound),
            prefix,
            cid,
            dir,
            conn_seq,
        })
    }

    fn nonce(&self, counter: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.prefix);
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        nonce
    }

    /// AAD = {type, len, cid, conn_seq, dir}，len 是**密文**长度（明文 + 16）。
    ///
    /// **为什么加 `conn_seq`（而且只加它，不把整段 33 字节报头塞进来）：**
    /// 报头里被对面信任的字段逐个看一遍就清楚了 ——
    ///   * `csalt` 参与密钥派生，改了就是解不开，已被派生链认证；
    ///   * `kcommit` 只是「这条连接大概属于哪条通道」的索引，改错了解不开，同样失败；
    ///   * 魔术 `HFXT` 是结构校验，改了就当场拒收；
    ///   * **只有 `conn_seq` 改掉之后哪儿都不报错** —— 它偏偏是重放/重排守卫的唯一依据。
    /// 所以把「改了不会在别处失败」的那个字段钉进 AAD 才是必要的；其余三个是冗余。
    /// 冗余会让 AAD 变长（每条记录 +33 字节参与 MAC），但换不来额外保证。
    fn aad(&self, cipher_len: usize) -> [u8; 11] {
        let mut aad = [0u8; 11];
        aad[0] = RECORD_TYPE_APP;
        aad[1..5].copy_from_slice(&(cipher_len as u32).to_be_bytes());
        aad[5] = self.cid;
        aad[6..10].copy_from_slice(&self.conn_seq.to_be_bytes());
        aad[10] = self.dir;
        aad
    }
}

fn seal_err() -> io::Error {
    io::Error::new(io::ErrorKind::Other, "记录层加密失败（几乎不可能发生）")
}

fn open_err() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "记录层解密失败（被篡改或密钥不对）")
}

/// `00 01 ff` 这种形式：日志里要能一眼看出「是不是明文帧的 opcode」。
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 这把密钥属于哪条通道，写成给人看的一句话（报错日志的第一段就是它）。
pub fn key_label(key: &RecordKey) -> String {
    let channel = if key.cid == super::bind::CONTROL_CID {
        "控制通道"
    } else {
        "传输通道"
    };
    let dir = if key.dir == 1 { "手机→电脑" } else { "电脑→手机" };
    // 控制通道按 0xFF 写（和文档、和 `已加密（cid=0xFF）` 那行一致），
    // 传输通道按下标写（0/1/2/3，和平板日志里的 cid 对得上）。
    let cid = if key.cid == super::bind::CONTROL_CID {
        "0xFF".to_string()
    } else {
        key.cid.to_string()
    };
    format!("{} cid={}，dir={}（{}）", channel, cid, key.dir, dir)
}

/// 加密发送端：实现 Write，可以直接顶替原来的 TcpStream / &mut TcpStream。
pub struct RecordWriter<W: Write> {
    inner: W,
    key: RecordKey,
    /// 从 1 开始（文档 §5.13.9）；计数器溢出理论上到不了，但还是判错而不是回绕。
    counter: u64,
    /// 一条记录用的复用缓冲：**头 + 明文 + 标签拼在同一块里**，只分配一次、只写一次。
    ///
    /// 原来是 `scratch`（拷一份去加密）再新建 `out`（再拷一份拼头）：每条 1 MiB 记录
    /// 两次整块拷贝 + 一次分配，实测 1 GiB 的耗时是裸 socket 的 3.2 倍。加密本身没那么贵，
    /// 贵的是这两次多余的内存搬运。
    out: Vec<u8>,
    /// 已经交给内核的线上字节数（`out.len()` 的累加）。
    bytes_sent: u64,
    /// 上面那个数里有多少是**应用层载荷**（线上 = 载荷 + 每条 21 字节开销）。
    payload_sent: u64,
}

impl<W: Write> RecordWriter<W> {
    pub fn new(inner: W, key: RecordKey) -> RecordWriter<W> {
        RecordWriter {
            inner,
            key,
            counter: 1,
            out: Vec::new(),
            bytes_sent: 0,
            payload_sent: 0,
        }
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    /// 已发出的记录条数（调试/日志用）。
    pub fn records_sent(&self) -> u64 {
        self.counter - 1
    }

    /// 已经交给内核的**线上字节数**（含记录头与标签）。
    ///
    /// 用来回答「日志说写了，对端却没收到」这类问题：这个数只增不减，
    /// 它和对端收到的字节数一比，就知道差在哪一段（写没写 / 传输中丢了）。
    pub fn bytes_sent(&self) -> u64 {
        self.bytes_sent
    }

    /// `bytes_sent` 里属于应用层载荷的那部分（差值是每条 21 字节的开销）。
    pub fn payload_sent(&self) -> u64 {
        self.payload_sent
    }

    /// 一条记录在网线上的开销：`type(1) + 长度(4) + GCM 标签(16)`。
    pub const OVERHEAD: u64 = (HEADER_LEN + TAG_LEN) as u64;
}

impl<W: Write> Write for RecordWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            // 不产出空记录：对端会把 len < TAG_LEN 当成坏帧，等于凭空制造一个错误。
            return Ok(0);
        }
        if buf.len() > MAX_PLAINTEXT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("一次写入 {} 字节超过单条记录上限 {}", buf.len(), MAX_PLAINTEXT),
            ));
        }
        let cipher_len = buf.len() + TAG_LEN;
        let header = {
            let mut h = [0u8; HEADER_LEN];
            h[0] = RECORD_TYPE_APP;
            h[1..].copy_from_slice(&(cipher_len as u32).to_be_bytes());
            h
        };
        let nonce = self.key.nonce(self.counter);
        let aad = self.key.aad(cipher_len);

        // 头 + 明文拼进同一块，然后**就地**加密（从 offset HEADER_LEN 开始），
        // 标签再追加到尾部 —— 一条记录一次拷贝、一次 write_all。
        self.out.clear();
        self.out.reserve(HEADER_LEN + cipher_len);
        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(buf);
        let tag = self
            .key
            .aead
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad[..]),
                &mut self.out[HEADER_LEN..],
            )
            .map_err(|_| seal_err())?;
        self.out.extend_from_slice(tag.as_ref());
        self.inner.write_all(&self.out)?;
        self.bytes_sent += self.out.len() as u64;
        self.payload_sent += buf.len() as u64;

        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "记录计数器溢出"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// 解密接收端：实现 Read，可以顶替原来的 BufReader / &mut TcpStream。
pub struct RecordReader<R: Read> {
    inner: R,
    key: RecordKey,
    counter: u64,
    /// 报错时要写进日志的「这是哪条通道」。空串 = 没设（测试里的内存管道就不设）。
    label: String,
    /// 报错时抓「线上紧随其后的原始字节」用的非阻塞 peek（不消费、不阻塞）。
    /// 真机排查专用：记录层一句「未知记录类型 0」没法判断是明文帧、错位还是零填充。
    peek: Option<Box<dyn Fn(&mut [u8]) -> io::Result<usize> + Send + Sync>>,
    /// 当前记录解密后的明文。
    plain: Vec<u8>,
    /// 已消费到的位置（Read 允许一次只取一部分，剩下的留着下次给）。
    pos: usize,
    /// 是否已经读到 EOF，避免反复对底层做 read_exact 拿 UnexpectedEof。
    eof: bool,
}

impl<R: Read> RecordReader<R> {
    pub fn new(inner: R, key: RecordKey) -> RecordReader<R> {
        RecordReader {
            inner,
            key,
            counter: 1,
            plain: Vec::new(),
            pos: 0,
            eof: false,
            label: String::new(),
            peek: None,
        }
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    pub fn records_read(&self) -> u64 {
        self.counter - 1
    }

    /// 给这条读端起个名字（`控制通道 cid=0xFF，dir=1`），报错时跟着一起打出来。
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// 挂一个「看线上原始字节」的钩子。必须是**非阻塞**peek：报错路径上再卡住就本末倒置了。
    pub fn with_peek(
        mut self,
        peek: impl Fn(&mut [u8]) -> io::Result<usize> + Send + Sync + 'static,
    ) -> Self {
        self.peek = Some(Box::new(peek));
        self
    }

    /// 记录层拒收时，把「哪条通道 + 线上那 16 字节」一次说清楚。
    ///
    /// 真机上出现过 `未知记录类型 0` 只报一个数字：既不知道是哪条通道，也看不到字节，
    /// 于是「对端还在写明文帧」「两个写者把记录流踩串」「对端在写零填充」这三种原因
    /// 只能靠猜，猜了三轮。前 16 字节就是判据：
    ///   * 首字节是 opcode、接着是小整数长度 → 对端写的是**明文帧**（帧头就是 opcode+len）；
    ///   * 首字节 0x01 且长度合理、但 GCM 验不过 → **记录流错位**（多写/少写一个字节）；
    ///   * 全 0 → 对端写了一段零填充。
    /// 已经消费掉的字节不会出现在 peek 里，所以这里补的是**紧随其后**的那几个，够了。
    fn torn(&self, what: String, already: &[u8], declared_len: Option<usize>) -> io::Error {
        let mut raw = [0u8; 16];
        let mut have = already.len().min(16);
        raw[..have].copy_from_slice(&already[..have]);
        if have < 16 {
            if let Some(peek) = &self.peek {
                if let Ok(got) = peek(&mut raw[have..]) {
                    have += got.min(16 - have);
                }
            }
        }
        let label = if self.label.is_empty() {
            "通道未知".to_string()
        } else {
            self.label.clone()
        };
        crate::log::warn(&format!(
            "{}（{}，这条通道的第 {} 条记录）：线上前 {} 字节 = [{}]{}",
            what,
            label,
            self.counter,
            have,
            hex(&raw[..have]),
            match declared_len {
                Some(len) => format!("，记录里的长度字段 = {}", len),
                None => String::new(),
            }
        ));
        io::Error::new(io::ErrorKind::InvalidData, what)
    }

    fn next_record(&mut self) -> io::Result<()> {
        // EOF 在这里如实抛出（read_exact 报 UnexpectedEof），由 read() 统一翻译成 Ok(0)：
        // Read 的约定是"读到结尾返回 0"，返回错误会让 read_to_end 直接失败，
        // 而既有代码大量用 read_exact 读定长字段，把 EOF 变成错误会让"对方正常断开"
        // 表现成"协议错误"，日志再也没法区分。
        let mut header = [0u8; HEADER_LEN];
        self.inner.read_exact(&mut header)?;
        if header[0] != RECORD_TYPE_APP {
            let what = format!("未知记录类型 {}", header[0]);
            return Err(self.torn(what, &header, None));
        }
        let cipher_len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if cipher_len < TAG_LEN || cipher_len - TAG_LEN > MAX_PLAINTEXT {
            let what = format!("记录长度 {} 越界", cipher_len);
            return Err(self.torn(what, &header, Some(cipher_len)));
        }
        let mut cipher = vec![0u8; cipher_len];
        self.inner.read_exact(&mut cipher)?;

        let nonce = self.key.nonce(self.counter);
        let aad = self.key.aad(cipher_len);
        let opened = self.key.aead.open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(&aad[..]),
            &mut cipher,
        );
        let plain = match opened {
            Ok(plain) => plain,
            // 走到这里说明「头看着像记录、GCM 却验不过」：记录流错位、密钥不对，或被篡改。
            // 单看这一句「解密失败」分不出是哪一种，所以把这条通道的身份、计数器、
            // 声明长度和线上那 16 字节一起打出来（见 `torn` 的注释）。
            Err(_) => {
                let what = "记录层解密失败（被篡改或密钥不对）".to_string();
                return Err(self.torn(what, &header, Some(cipher_len)));
            }
        };
        self.plain.clear();
        self.plain.extend_from_slice(plain);
        self.pos = 0;
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "记录计数器溢出"))?;
        Ok(())
    }
}

impl<R: Read> Read for RecordReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.plain.len() {
            if self.eof {
                return Ok(0);
            }
            match self.next_record() {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(0);
                }
                Err(e) => return Err(e),
            }
        }
        let n = std::cmp::min(buf.len(), self.plain.len() - self.pos);
        buf[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::testutil::hex;

    /// 附录 A.5 的通道密钥。
    fn kat_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        key.copy_from_slice(&hex(
            "ff51c5b3a3be350b604b536bc3d3cf3094e2586cc8222c624184a394783e7bc0",
        ));
        key
    }

    /// 传输通道的记录密钥：`conn_seq = 1`（HFXT 报头里那条连接的序号，A.6 向量用的就是它）。
    fn kat_c2s(cid: u8) -> RecordKey {
        RecordKey::new_bound(&kat_key(), hex("f8d52559").try_into().unwrap(), cid, 0, 1).unwrap()
    }

    fn kat_s2c(cid: u8) -> RecordKey {
        RecordKey::new_bound(&kat_key(), hex("7c6ac1ce").try_into().unwrap(), cid, 1, 1).unwrap()
    }

    /// 附录 A.6：一条记录的**完整线上字节**必须逐字节等于文档。
    ///
    /// 这是整条链路里唯一一条"密文可预期"的向量，两端任何一处（AAD 顺序、长度字段含义、
    /// 计数器起点、nonce 拼法）不一致都会在这里当场露出来。
    #[test]
    fn appendix_a6_record_bytes() {
        let mut out: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut out, kat_c2s(5));
            w.write_all(b"HFX-RECORD-KAT").unwrap();
        }
        // 注意读这两行时要看什么：AAD 加上 conn_seq 之后，**密文部分一个字节都没变**，
        // 只有末尾 16 字节认证标签变了 —— 这正是「只动了 AAD」的指纹（GCM 的密钥流只由
        // nonce 决定）。哪天这条向量再变，先看密文有没有变：密文变了说明动的是 nonce 或
        // 密钥，那是比 AAD 严重得多的改动。
        let expected = hex("02             0000001e             66347903c3dbf49e3d2c3b00cdbc78c759fb90216af4138a1f3718deb96a");
        assert_eq!(out, expected, "记录的线上字节与附录 A.6 不一致");
        assert_eq!(out.len(), 5 + 30);
    }

    /// 往返：写进去什么，读出来必须一模一样。
    #[test]
    fn roundtrip_single_record() {
        let mut wire: Vec<u8> = Vec::new();
        // 用 \x 转义写"你好"，别直接粘贴中文：字节串字面量只许 ASCII。
        let payload = b"hello \xe4\xbd\xa0\xe5\xa5\xbd".to_vec();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(&payload).unwrap();
        }
        let mut r = RecordReader::new(&wire[..], kat_c2s(0));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, payload);
    }

    /// 模拟真实发送顺序：一个块 = 9 次 write = 9 条记录，读回来必须严格对应。
    ///
    /// 这条守的是"每次 write 一条记录"这个约定：如果哪天有人给写端加了缓冲，
    /// 这里读到的分片数就变了，而真实协议里两端都按 read_exact 取字段，分片一变就错位。
    #[test]
    fn nine_writes_nine_records() {
        let mut wire: Vec<u8> = Vec::new();
        let data = vec![0xABu8; 4096];
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(3));
            w.write_all(&2i16.to_be_bytes()).unwrap();
            w.write_all(&7i32.to_be_bytes()).unwrap();
            w.write_all(b"wlan0#2").unwrap();
            w.write_all(&1_700_000_000_000i64.to_be_bytes()).unwrap();
            w.write_all(&8192i64.to_be_bytes()).unwrap();
            w.write_all(&0i32.to_be_bytes()).unwrap();
            w.write_all(&(data.len() as i32).to_be_bytes()).unwrap();
            w.write_all(&0x1234_5678i32.to_be_bytes()).unwrap();
            w.write_all(&data).unwrap();
        }
        assert_eq!(count_records(&wire), 9, "9 次 write 应该是 9 条记录");
        let mut r = RecordReader::new(&wire[..], kat_c2s(3));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(&2i16.to_be_bytes());
        expected.extend_from_slice(&7i32.to_be_bytes());
        expected.extend_from_slice(b"wlan0#2");
        expected.extend_from_slice(&1_700_000_000_000i64.to_be_bytes());
        expected.extend_from_slice(&8192i64.to_be_bytes());
        expected.extend_from_slice(&0i32.to_be_bytes());
        expected.extend_from_slice(&(data.len() as i32).to_be_bytes());
        expected.extend_from_slice(&0x1234_5678i32.to_be_bytes());
        expected.extend_from_slice(&data);
        assert_eq!(got, expected);
    }

    /// 统计线上有多少条记录（测试辅助）。
    fn count_records(mut wire: &[u8]) -> usize {
        let mut count = 0;
        while !wire.is_empty() {
            assert!(wire.len() >= HEADER_LEN);
            assert_eq!(wire[0], RECORD_TYPE_APP);
            let len = u32::from_be_bytes([wire[1], wire[2], wire[3], wire[4]]) as usize;
            wire = &wire[HEADER_LEN + len..];
            count += 1;
        }
        count
    }

    /// 只改一个密文字节，读端必须报错而不是交出一段被污染的明文。
    #[test]
    fn tampered_ciphertext_is_rejected() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(b"attack at dawn").unwrap();
        }
        wire[HEADER_LEN + 2] ^= 0x01;
        let mut r = RecordReader::new(&wire[..], kat_c2s(0));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err(), "篡改必须被发现");
    }

    /// 改记录头里的长度字段，必须报错。
    #[test]
    fn tampered_header_is_rejected() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(b"abc").unwrap();
        }
        wire[4] ^= 0x01;
        let mut r = RecordReader::new(&wire[..], kat_c2s(0));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err(), "长度被改必须被发现");
    }

    /// 跨通道搬运：把通道 5 的记录喂给通道 6 的读端，必须失败。
    /// （AAD 里钉了 cid，就是为了这个。）
    #[test]
    fn cross_channel_replay_is_rejected() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(5));
            w.write_all(b"channel five").unwrap();
        }
        let mut r = RecordReader::new(&wire[..], kat_c2s(6));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err(), "跨通道搬运必须被发现");
    }

    /// 跨方向搬运同样必须失败（c2s 的记录喂给 s2c 的读端）。
    #[test]
    fn cross_direction_replay_is_rejected() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(b"pc to phone").unwrap();
        }
        let mut r = RecordReader::new(&wire[..], kat_s2c(0));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err(), "跨方向搬运必须被发现");
    }

    /// 长度越界：声明 4 GiB 的记录必须立刻判错，不许按它分配内存。
    #[test]
    fn oversized_length_is_rejected_without_allocating() {
        let mut wire = Vec::new();
        wire.push(RECORD_TYPE_APP);
        wire.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        let mut r = RecordReader::new(&wire[..], kat_c2s(0));
        let mut got = Vec::new();
        assert!(r.read_to_end(&mut got).is_err());
    }

    /// 钉住 **PAUSE_REPLY 那种「2 字节 + 1 字节」两条记录在线上的确切字节数**。
    ///
    /// 真机上电脑说「写了」，平板说「一个字节都没收到」，唯一能对账的就是这两个数字：
    /// 每条记录的线上长度 = 明文 + 21（头 5 + 标签 16），长度字段 = 明文 + 16（**含标签**）。
    /// 口径只要差一条记录的 16 字节，两头就永远对不上账，而且谁都不报错。
    #[test]
    fn pause_reply_pair_takes_45_wire_bytes() {
        let mut wire = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(&[0x00, 0x18]).unwrap();
            assert_eq!(w.bytes_sent(), 23, "2 字节载荷：5 头 + 2 + 16 标签");
            w.write_all(&[0x00]).unwrap();
            assert_eq!(w.bytes_sent(), 45, "再加 1 字节载荷：5 头 + 1 + 16 标签");
            assert_eq!(w.payload_sent(), 3, "载荷只有 3 字节");
            assert_eq!(w.records_sent(), 2);
        }
        assert_eq!(wire.len(), 45, "两条记录在网线上必须正好 45 字节");
        assert_eq!(wire[0], RECORD_TYPE_APP);
        assert_eq!(
            u32::from_be_bytes([wire[1], wire[2], wire[3], wire[4]]),
            18,
            "长度字段 = 明文 2 + 标签 16（含标签）"
        );
        assert_eq!(wire[23], RECORD_TYPE_APP, "第二条记录正好从第 23 字节开始");
        assert_eq!(
            u32::from_be_bytes([wire[24], wire[25], wire[26], wire[27]]),
            17,
            "长度字段 = 明文 1 + 标签 16"
        );
        println!(
            "PAUSE_REPLY 两条记录，线上 45 字节：{}",
            crate::pairing::record::hex(&wire)
        );
    }
    /// 拒收时那条日志必须一次说清「哪条通道 + 线上前 16 字节是什么」。
    ///
    /// 真机上 `未知记录类型 0` 当时只报了一个数字：既不知道是哪条通道，也看不到字节，
    /// 于是「对端还在写明文帧」「两个写者把记录流踩串」「对端在写零填充」只能靠猜。
    /// 这条用例钉住三件事：错误信息不变、peek 被调用过（字节进日志）、peek 不消费数据。
    #[test]
    fn rejection_logs_channel_and_raw_bytes() {
        // 对端错发了一段明文帧：首字节 0x00（真机上就是这个 0），后面跟着它的长度
        let wire = vec![0x00u8, 0x00, 0x00, 0x00, 0x09, 0x05, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03];
        let key = RecordKey::new(
            &[7u8; 32],
            [1, 2, 3, 4],
            super::super::bind::CONTROL_CID,
            1,
        )
        .unwrap();
        let label = key_label(&key);
        assert!(
            label.contains("控制通道") && label.contains("cid=0xFF"),
            "标签要能认人: {}",
            label
        );

        // peek 用的是「紧随其后」的那几个字节（记录层已经把前 5 个吃掉了）。
        let tail = wire[5..].to_vec();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked_in_peek = asked.clone();
        let mut r = RecordReader::new(&wire[..], key)
            .with_label(label)
            .with_peek(move |dst: &mut [u8]| {
                asked_in_peek.fetch_add(dst.len(), std::sync::atomic::Ordering::Relaxed);
                let n = tail.len().min(dst.len());
                dst[..n].copy_from_slice(&tail[..n]);
                Ok(n)
            });
        let mut got = Vec::new();
        let err = r.read_to_end(&mut got).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("未知记录类型 0"),
            "错误文本必须保持原样（调用方和日志都认得它）: {}",
            err
        );
        assert!(
            asked.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "没去取线上原始字节 —— 那日志就还是只有一个数字"
        );
    }
    /// 空写不产生记录（否则对端会读到 len=16 的空负载，白跑一次 AEAD）。
    #[test]
    fn empty_write_emits_nothing() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            assert_eq!(w.write(b"").unwrap(), 0);
            assert_eq!(w.records_sent(), 0);
        }
        assert!(wire.is_empty());
    }

    /// 计数器递增：两条相同明文的记录，密文必须不同（证明 nonce 在变）。
    /// 若哪天有人把计数器写成常量，GCM 立刻变成"同密钥同 nonce"，这条会先炸。
    #[test]
    fn counter_changes_ciphertext() {
        let mut wire: Vec<u8> = Vec::new();
        {
            let mut w = RecordWriter::new(&mut wire, kat_c2s(0));
            w.write_all(b"same plaintext").unwrap();
            w.write_all(b"same plaintext").unwrap();
        }
        let first = &wire[HEADER_LEN..HEADER_LEN + 14 + TAG_LEN];
        let second_start = HEADER_LEN + 14 + TAG_LEN + HEADER_LEN;
        let second = &wire[second_start..second_start + 14 + TAG_LEN];
        assert_ne!(first, second, "两条相同明文记录密文相同 = nonce 复用了");
    }
}
