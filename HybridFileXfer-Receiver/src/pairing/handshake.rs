//! PAIR 状态机（电脑侧）：认证与配对**两条时序分开**（文档 §5.14）。
//!
//! ## 为什么两台设备的形状不一样（这点必须写清，否则实现会互相抄错）
//!
//! 手机侧受"accept 只有一根线程"限制，配对时**必须**把 socket 交给 PendingPairing
//! 立刻回 accept 循环，否则一台电脑来配对，全世界的电脑都进不来 65 秒。
//! 电脑侧没有这个约束：引擎线程本来就是每台设备一条（engine.rs），没有 accept
//! 循环要守。所以**电脑侧不需要 PairWorker** —— 就在引擎线程里阻塞等待，最多 65s，
//! 界面上的"等待手机确认"由既有状态机推给 UI 即可。
//!
//! ## 两条时序的差别只有"预算"与"门禁"
//!
//! - **认证**（已配对重连）：HELLO -> REPLY -> CONFIRM <-> CONFIRM，全程 2s 级，0 次人工交互；
//! - **配对**（首次）：前面完全一样，只是 CONFIRM 那一步要等用户在两块屏幕上比对 6 位数，
//!   预算换成 65s（§5.14.3；= 手机侧 60s 倒计时 + 5s 宽限，见 Timeouts::pair_pending），
//!   并且只有用户显式发起（Mode::RequestPairing）才会走到
//!   这里 —— 自动/无线路径拿到的未配对设备一律 PE_UNKNOWN_DEVICE 拒绝。
//!
//! ## 两个不显眼但致命的细节
//!
//! 1. **双端都"先写后读"**。每条 CONFIRM 只有不超过 83 字节，任何 socket 缓冲都装得下，
//!    所以先写不会阻塞；反过来若某一端"先读后写"，两端就会互等，直到超时。
//! 2. **签名覆盖转录 T，用的是上线字节**（IS-7/IS-8）。所以 Hello::body() 的结果在发出
//!    之前就存好，解析侧则直接用 Raw::body，两边都不重新序列化。

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};

use super::ecdh::{self, PUBKEY_LEN};
use super::identity::{self, Identity, FINGERPRINT_LEN};
use super::kdf::{self, DerivedKeys};
use super::message::{
    self, Confirm, Hello, Incoming, Reply, ERR_NONE, FLAG_REQUEST_PAIRING, NAME_MAX, NONCE_LEN,
};
use super::trust::TrustStore;
use super::{PairError, PairResult};

/// §5.14.3 的五种超时，**全部做成数据**，而不是散落在代码里的常量。
///
/// 为什么参数化：65s 的配对待确认在单元测试里不可能真等，而"代码看起来对"正是这类
/// 状态机最容易骗过评审的地方。做成结构体之后，测试传几十毫秒就能真跑一遍超时路径，
/// 生产值由 Default 给出，两者不会漂移。
///
/// 与文档 §5.14.3 那张表的对应关系（表里 3 行，这里 5 项，多出来的两项是被拆开的两步）：
///
/// | 本字段 | §5.14.3 | 生产值 | 说明 |
/// |---|---|---|---|
/// | version | 版本交换 | 15s | 本层不发版本帧，给调用方用；放在同一个结构体里，避免两处各写一个 15 |
/// | auth_reply | A1（HELLO -> REPLY） | 2s | 局域网实测 <10ms，留 200 倍余量 |
/// | auth_confirm | A2（验签 + CONFIRM） | 2s | 单独一项才能区分"对端不答 HELLO"和"对端不确认" |
/// | pair_pending | P1~P2 配对待确认 | 65s | 手机侧倒计时 60s 是唯一权威；PC 只多给 5s 宽限 |
/// | abort_drain | （无） | 500ms | 放弃时尽力把 ABORT 送出去；不许为"通知对方"再等下去 |
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub version: Duration,
    pub auth_reply: Duration,
    pub auth_confirm: Duration,
    /// **手机侧的倒计时是唯一权威，电脑只比它多 5 秒。**
    ///
    /// 这一条是两台真机把「不一致」的代价摊开之后才定下来的：
    ///   * 2026-11-29 平板那侧是 20s 的等待，本端写 180s → `配对失败：Io` 卡在整 20.0 秒，
    ///     用户看到的是「电脑还在转、手机已经关了」；
    ///   * 2026-11-29 手机那侧是 60s 的框，本端仍写 180s → 实测码出来 60.0 秒整就收到
    ///     对端的 `UserDeclined（PE 2）`，本端还要白等 120 秒。
    ///
    /// 两次都是同一个病：**两端对"这次配对有多久"没有共识**，谁先到点谁关连接。
    /// 所以这里不再自己定一个更大的数，改成跟着手机的 60s 走、多留 5s 让对端的
    /// ABORT/关闭先到（那 5s 用来收尸，不是用来等用户）。协议里没有"报预算"的字段，
    /// 也**不为这个改协议**：真要改可配，得两端同时上线，那是另一张单子。
    pub pair_pending: Duration,
    pub abort_drain: Duration,
}

impl Default for Timeouts {
    fn default() -> Timeouts {
        Timeouts {
            version: Duration::from_secs(15),
            auth_reply: Duration::from_secs(2),
            auth_confirm: Duration::from_secs(2),
            pair_pending: Duration::from_secs(65),
            abort_drain: Duration::from_millis(500),
        }
    }
}

/// 这条连接该怎么对待"不认识的设备"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 只接受已配对设备：对端指纹不在信任表里就直接 PE_UNKNOWN_DEVICE，**不弹窗**。
    /// 自动重试、无线回退、发现流程都走这个（§5.18.2 门禁）。
    ConnectOnly,
    /// 用户显式发起（界面「配对手机」/ CLI --pair）：允许 65s 的人工确认（手机侧 60s + 5s 宽限）。
    RequestPairing,
    QrPairing,
}

impl Mode {
    /// PAIR_HELLO.flags 的 bit0。
    fn flags(self) -> u16 {
        match self {
            Mode::ConnectOnly => 0,
            Mode::RequestPairing => FLAG_REQUEST_PAIRING,
            Mode::QrPairing => QR_PAIR_FLAG,
        }
    }

    fn wants_pairing(self) -> bool {
        self != Mode::ConnectOnly
    }
}

/// 一次成功握手的结果。
pub struct Established {
    /// 整棵密钥树（含 PRK、控制通道双向密钥、nonce 前缀、6 位配对码）。
    pub keys: DerivedKeys,
    /// 对端长期身份公钥（65 字节）。
    pub peer_public: [u8; PUBKEY_LEN],
    /// 对端身份指纹（信任表的键）。
    pub peer_fingerprint: [u8; FINGERPRINT_LEN],
    /// 对端显示名（**只用于展示**：它下次连接时可以变，不能当身份）。
    pub peer_name: String,
    /// 对端本次的 ephemeral 公钥（调试/日志用）。
    pub peer_ephemeral: [u8; PUBKEY_LEN],
    /// 本次是不是"首次配对"（= 对端原本不在信任表里）。
    ///
    /// 调用方只有在这为 true 时才写信任表：握手本身绝不写盘（§5.14.3——
    /// 配对失败/超时不许留下"半配对"）。
    pub newly_paired: bool,
}

impl Established {
    /// 给界面的一句话（配对成功后弹的那条）。
    pub fn summary(&self) -> String {
        if self.newly_paired {
            format!(
                "已与「{}」配对（指纹 {}）",
                self.peer_name,
                identity::fingerprint_text(&self.peer_fingerprint)
            )
        } else {
            format!("已连接「{}」", self.peer_name)
        }
    }
}

/// 手写 Debug，**不 derive**。
///
/// 这个结构体里裹着整棵密钥树（PRK、控制通道双向密钥、nonce 前缀）。derive 之后
/// 任何一个 `{:?}` 打日志的地方都会把会话密钥写进日志文件 —— 而日志是会被
/// 贴进 issue、发到群里的东西。所以只打"可以给人看"的那几项。
impl std::fmt::Debug for Established {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Established")
            .field("peer_name", &self.peer_name)
            .field("peer_fingerprint", &identity::fingerprint_text(&self.peer_fingerprint))
            .field("newly_paired", &self.newly_paired)
            .field("keys", &"<密钥不打印>")
            .finish()
    }
}

/// 握手需要的 socket 能力：既读又写，还要能在中途改超时。
///
/// 单独抽一个 trait 而不是直接写 TcpStream：配对那一步要把读超时从 2s 临时放宽到
/// 65s（§5.14.2 末条），所以状态机必须能在流程中间改超时；测试也要能塞一个假的。
pub trait Handshaker: Read + Write {
    /// 同时设置读/写超时。
    ///
    /// 读和写用同一个值是有意的：握手期每条消息都很小（最大 369 字节），
    /// "写不完"只可能是对端不读，和"读不到"是同一类问题，没必要给两个预算。
    fn set_rw_timeout(&mut self, timeout: Duration) -> io::Result<()>;

    /// 失败之后、关连接之前的"礼让"：半关写方向，再把对端还可能发来的字节读掉。
    ///
    /// 为什么必须做（这是一个真实被抓到的竞态）：本端如果**接收缓冲里还有没读的字节**
    /// 就 close，内核会发 RST；而 RST 会让刚写出去的那条 PAIR_ABORT 在对端那边被丢弃。
    /// 表现出来是"手机只说了连接被重置"，而不是我们想告诉它的"未配对，已拒绝"，
    /// 于是它会按断线处理、3 秒后自动重连 —— 两个设备反复连反复断。
    ///
    /// 默认实现什么都不做：内存里的假 socket 没有这个语义。
    fn drain_before_close(&mut self) {}

    /// 不消费字节地看一眼「对端有没有消息在队里」。
    ///
    /// 只为一件事存在：首次配对要等手机那边 60 秒的人工确认，而界面上的「取消」必须
    /// 能在这一整段（65 秒）里**立刻**生效。做法是拿一个很短的超时反复 peek：队里没有整条消息
    /// 就继续等，队里有了才用剩下的预算去正式读 —— 这样既不会把一条读到一半的消息丢掉
    /// （peek 不消费），也不用把「取消」做成协议里的新帧。
    fn peek(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

impl Handshaker for TcpStream {
    fn set_rw_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(timeout))?;
        self.set_write_timeout(Some(timeout))
    }

    fn peek(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        TcpStream::peek(self, buf)
    }

    fn drain_before_close(&mut self) {
        // 先半关写方向：ABORT 已经 flush 过，这样对端读到的是 ABORT 再 EOF（正常的 FIN），
        // 不会被 RST 打断。
        let _ = self.shutdown(std::net::Shutdown::Write);
        let _ = self.set_read_timeout(Some(Duration::from_millis(60)));
        let deadline = std::time::Instant::now() + Duration::from_millis(60);
        let mut buf = [0u8; 256];
        // 读掉对端已经发出的字节（通常是它那张我们不再需要的 CONFIRM）。
        // 60ms 是上限不是期望值：正常情况一次 read 就返回 0（EOF）立刻退出。
        while std::time::Instant::now() < deadline {
            match self.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }
}

/// 首次配对时把 6 位配对码交给调用方（电脑侧必须让用户看见）。
///
/// 为什么必须在**握手内部**回调，而不是等 `Established` 返回之后再取：
/// 配对码唯一有用的时间窗是「用户比对的那 65 秒」，而那 65 秒发生在握手**进行中**
/// （等手机回 CONFIRM）。等握手返回时窗口已经关了 —— 那时用户早就确认过了。
///
/// 只在首次配对（对端原本不在信任表里）时回调：已配对的重连没有可比对的东西。
/// 回调参数：(设备名, 配对码)。设备名不是给人看的装饰 —— 界面上的「取消」要靠它
/// 只取消这一台，见 `wire::request_abort_for`。
pub type SasObserver<'a> = Option<&'a dyn Fn(&str, &str)>;

/// 等对端 CONFIRM 时的轮询粒度。只决定「用户点了取消之后最多多久生效」，
/// 不影响协议里的任何预算（65 秒还是 65 秒）。
const CONFIRM_POLL: Duration = Duration::from_millis(200);

/// 是不是"没数据"这一类超时（peek 的短超时就属于这种，不是故障）。
fn is_timeoutish(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// 电脑侧握手（认证 + 首次配对同一入口，靠 Mode 区分）。
///
/// 失败时**尽力**把 PAIR_ABORT 送给对端再返回错误：手机需要知道"是它被拒了"而不是
/// "网络断了"——否则它会按断线处理、3 秒后自动重连，用户看到两台设备反复连反复断。
pub fn pc_handshake<H: Handshaker>(
    io: &mut H,
    device: &str,
    identity: &Identity,
    trust: &TrustStore,
    mode: Mode,
    timeouts: &Timeouts,
    rng: &SystemRandom,
    on_sas: SasObserver<'_>,
) -> PairResult<Established> {
    pc_handshake_inner(io, device, identity, trust, mode, timeouts, rng, on_sas, None)
}

pub(crate) fn pc_qr_handshake<H: Handshaker>(
    io: &mut H, device: &str, identity: &Identity, trust: &TrustStore,
    timeouts: &Timeouts, rng: &SystemRandom, secret: &[u8; 32],
) -> PairResult<Established> {
    pc_handshake_inner(io, device, identity, trust, Mode::QrPairing, timeouts, rng, None, Some(secret))
}

fn pc_handshake_inner<H: Handshaker>(
    io: &mut H, device: &str, identity: &Identity, trust: &TrustStore, mode: Mode,
    timeouts: &Timeouts, rng: &SystemRandom, on_sas: SasObserver<'_>, qr_secret: Option<&[u8; 32]>,
) -> PairResult<Established> {
    match run(io, device, identity, trust, mode, timeouts, rng, on_sas, qr_secret) {
        Ok(done) => Ok(done),
        Err(err) => {
            // 顺序不能反：先尽力把 ABORT 送出去，再礼让关连接。反了就是"先 RST 后送信"。
            let _ = send_abort(io, err, timeouts);
            io.drain_before_close();
            Err(err)
        }
    }
}

/// 手机侧约定好的一行字：`REPLY { err: 4, name: "未开启配对" }` 里的 name。
///
/// 只认这四个字（两端照这个对，别各写各的 —— 换措辞就等于这条约定失效，
/// 电脑会把它当成真·未配对，让用户去点一个点了也没用的按钮）。
const PAIRING_OFF_NAME: &str = "未开启配对";

/// 「HELLO 已经发出去、对端的 REPLY 一个字节都没来、连接就没了」——这条要单独归因。
///
/// 真机现场（2026-12-01 22:03，两侧互信、手机「配对与加密」开关关着，电脑点「配对手机…」）：
/// 手机走明文老路径，把 PAIR_HELLO 当成垃圾 -> 立刻关连接。电脑这边的现象是
/// `failed to fill whole buffer` -> `配对失败：Io（错误码 0）` -> 引擎 250ms 后重连，
/// 21 秒建了 40 次连、一个码都没出，用户完全不知道发生了什么。
///
/// 为什么把 Io 折成 PeerClosed 是安全的：走到这一行时 HELLO 已经**写成功**了
/// （上一行的 write_all 通过），所以这里的 IO 错误只可能有两种来源 —— 对端关连接、
/// 或者本机 socket 坏了。两者都是「这一轮到此为止」，都不该再以 250ms 的节奏重连。
/// 真正需要区分「对端拒绝」和「本机超时」的地方在 Timeout（它有自己的错误码 1），
/// 那个分支原样返回，不受影响。
fn peer_gone_after_hello(err: PairError) -> PairError {
    match err {
        PairError::Io => PairError::PeerClosed,
        other => other,
    }
}

fn run<H: Handshaker>(
    io: &mut H,
    device: &str,
    identity: &Identity,
    trust: &TrustStore,
    mode: Mode,
    timeouts: &Timeouts,
    rng: &SystemRandom,
    on_sas: SasObserver<'_>,
    qr_secret: Option<&[u8; 32]>,
) -> PairResult<Established> {
    if (mode == Mode::QrPairing) != qr_secret.is_some() {
        return Err(PairError::BadRecord);
    }
    // 上一次连接里用户点过「取消」的话，那个请求已经没意义了：每次握手开始时清掉，
    // 否则第一个 200ms 轮询就会把这一次也顺手打断（"点一次取消，之后再也配不上"）。
    //
    // **只清本设备**：用户对设备 A 点的取消，不许因为 B 开始连接就被抹掉。
    crate::pairing::wire::clear_abort_request(device);
    // ---- 第一步：HELLO（A1 上半段） ----
    let (eph_private, eph_public) = ecdh::generate(rng)?;
    let hello = Hello {
        flags: mode.flags(),
        eph_pub: eph_public,
        stat_pub: *identity.public(),
        nonce: random_nonce(rng)?,
        name: local_name(),
    };
    // 上线字节先算一次并留着：签名要覆盖它（IS-7），事后重新序列化就有出错的机会。
    let hello_body = hello.body()?;
    io.set_rw_timeout(timeouts.auth_reply)?;
    io.write_all(&hello.encode()?)?;
    io.flush()?;
    // 真机上「配对到底走到哪一步」只能靠这几行日志回答：一个字节都没发出去、
    // 发出去了但对方不回、对方回了但不认 —— 三种故障的现象完全不同，日志必须能分开。
    crate::log::debug(&format!(
        "配对：已发 PAIR_HELLO（flags={}，等 PAIR_REPLY，预算 {:?}）",
        mode.flags(),
        timeouts.auth_reply
    ));

    // ---- 第二步：REPLY（A1 下半段） ----
    let reply = match next_message(io) {
        Ok(Incoming::Reply(raw)) => raw,
        Ok(_) => return Err(PairError::BadRecord),
        Err(err) => return Err(peer_gone_after_hello(err)),
    };
    crate::log::debug(&format!(
        "配对：收到 PAIR_REPLY（对端「{}」，err={}）",
        reply.value.name, reply.value.err
    ));
    if reply.value.err != ERR_NONE {
        // 手机明确说了不继续（例如它已经有一个 PendingPairing，回 PE_BUSY）：
        // 此时它不会再看我们后面发的任何东西，直接按它给的码收尾。
        //
        // 例外：`err=4`（PE_UNKNOWN_DEVICE）+ name=「未开启配对」是两端约定的
        // 「手机没开配对开关」专用应答（2026-12-01 与 android-pair 对齐）。
        // 为什么借用 4：老版本电脑也认识这个码（未配对），所以新手机回给老电脑
        // 不会崩；而新电脑靠 name 这一句把它和真·未配对分开 —— 真·未配对的
        // 处置是「点电脑上的配对手机…」，这条的处置是「去手机上打开开关」，
        // 两句话不能混（混了就是把用户引到错误的一侧去操作）。
        if reply.value.err == PairError::UnknownDevice.code()
            && reply.value.name.contains(PAIRING_OFF_NAME)
        {
            crate::log::info(&format!(
                "配对：手机回「{}」（err=4）—— 它的「配对与加密」开关是关的",
                reply.value.name
            ));
            return Err(PairError::PeerClosed);
        }
        return Err(PairError::from_code(reply.value.err));
    }

    if (qr_secret.is_some() && reply.value.flags != QR_PAIR_FLAG)
        || (qr_secret.is_none() && reply.value.flags & QR_PAIR_FLAG != 0)
    {
        return Err(PairError::BadRecord);
    }

    // ---- 第三步：ECDH + 转录 + 派生（全是本地计算，不占超时预算） ----
    //
    // 先做 ECDH 再做验签：ecdh::agree 会拒掉"不在曲线上的公钥"，这比一次验签便宜，
    // 而且能把"对端给了一个垃圾公钥"和"签名不对"分开——前者说明对面根本不是这套协议。
    let z = ecdh::agree(eph_private, &reply.value.eph_pub)?;
    let transcript = kdf::transcript(&hello_body, &reply.body);
    let keys = kdf::derive(&z, &transcript)?;

    let peer_public = reply.value.stat_pub;
    let peer_fingerprint = identity::fingerprint(&peer_public)?;
    let trusted = trust.is_trusted(&peer_fingerprint);

    // ---- 门禁：不认识的设备，且这次不是用户发起的配对 ----
    //
    // 这一条挡的是"自动重连顺手把一个陌生设备配进来"：无线回退/发现流程里用户不在场，
    // 不能弹窗，所以只能拒。拒完调用方还要停止本轮自动重试（§5.18.2 门禁 2）。
    if !trusted && !mode.wants_pairing() {
        return Err(PairError::UnknownDevice);
    }

    // ---- 判据：这一次是不是「配对轮」（要不要等人工点确认） ----
    //
    // 判据（任一成立就是配对轮）：
    //   * 本端 HELLO 带了 FLAG_REQUEST_PAIRING（= 告诉对端"用户在场，可以弹框"。
    //     对端正是**据此**才去找用户确认的，所以它才是"要不要等人工"的真凭据）；
    //   * 对端自己在 REPLY 的 flags 里要求配对（bit0）。当前手机端恒填 0，
    //     读它不多花一个字节，只是别让对面将来一打开就退化成 2 秒。
    //
    // 反例就在真机上（2026-11-29 16:1x）：本端信任表里已经有这台手机（trusted = true），
    // 但手机那边没有本机 —— 它收到带 FLAG_REQUEST_PAIRING 的 HELLO 之后弹了配对框，
    // 等用户在两块屏上看清 6 位数再点同意（手机侧预算 60s）。本端却按"已信任"选了
    // 2 秒的 auth_confirm，于是**每 2 秒一拍**「配对失败：Timeout（错误码 1）」，
    // 用户根本来不及看清，重试又换一个新码。
    //
    // 已配对设备的重连（两边 bit0 都是 0）仍然走 2 秒 —— 纪律 2 的「认证压在 2s 级」没变。
    //
    // 这个判据提前到配对码之前算：它不只决定等多久，还决定**要不要报码**（见下）。
    let pairing_round = hello.flags & FLAG_REQUEST_PAIRING != 0
        || reply.value.flags & FLAG_REQUEST_PAIRING != 0;

    // ---- 配对码：现在就把 6 位数字交给用户，抢在那 65 秒之前 ----
    //
    // 电脑侧以前只打「已配对（指纹 …）」，而那行是**握手成功之后**才打的 —— 也就是说
    // 用户从头到尾没在电脑上看见过那 6 个数字。手机上显示了、电脑上什么都没有，
    // 「两边对着看」就退化成「只看一边」，SAS 防中间人的意义直接归零。
    //
    // 为什么判据是「不认识它 **或** 这是一轮配对」，而不只是「不认识它」：
    // 真机 2026-12-01 22:38 就是这么漏的 —— 平板重装后本地信任表是空的（它不认识电脑），
    // 电脑这边却还信任它那把（还原回来的）身份公钥，于是 trusted = true、本行被跳过：
    // **平板弹框显示 六位码 000909，电脑上一直是 `------`**，用户没有任何东西可比。
    // 只要进入了配对轮，两块屏就必须出现同一串数字，这是 SAS 唯一能起作用的形式；
    // 与「本端信不信它」无关（本端信任它只说明这一头没有中间人风险，另一头仍然要核对）。
    if qr_secret.is_none() && (!trusted || pairing_round) {
        crate::log::info(&format!(
            "配对码 {}（手机上显示的数字必须与它一致；一致才在手机上确认）",
            keys.sas_code
        ));
        if let Some(cb) = on_sas {
            cb(device, &keys.sas_code);
        }
    }

    // ---- 第四步：CONFIRM 互换（A2 / P2） ----
    let wait = if qr_secret.is_some() || (trusted && !pairing_round) {
        timeouts.auth_confirm
    } else {
        timeouts.pair_pending
    };
    io.set_rw_timeout(wait)?;

    // 自己的签名先发出去，再把读留给对端（双端都"先写后读"，见文件头第 1 条）。
    let my_proof = qr_secret.map(|key| qr_signature_input(key, b'C', &transcript));
    let my_signature = identity.sign(my_proof.as_ref().unwrap_or(&transcript), rng)?;
    io.write_all(&Confirm { sig: my_signature, err: ERR_NONE }.encode()?)?;
    io.flush()?;
    crate::log::debug(&format!(
        "配对：已发 PAIR_CONFIRM（等对端 CONFIRM，预算 {:?}）",
        wait
    ));

    // 等对端的 CONFIRM：**首次配对时这一步最长 65 秒**，界面上的「取消」必须能在这段
    // 时间里立刻生效（GUI 调 wire::request_abort() 置位），否则用户点了取消、手机还停在
    // "等待确认"，两边都以为自己没错。
    //
    // 做法（不改协议）：拿 200ms 的短超时反复 peek，队里没有**整条**消息就继续等；
    // 一旦看到 ≥2 字节，说明这条消息不会再被别的读取者拿走，才用剩下的预算正式读。
    // peek 不消费字节，所以"读到一半超时"那种丢帧情况不会发生。
    let deadline = Instant::now() + wait;
    let confirm = loop {
        if crate::pairing::wire::take_abort_request(device) {
            crate::log::info("配对：用户在本机点了取消，已发 PAIR_ABORT（码 3 用户拒绝）");
            // 这里 return 之后由 pc_handshake 统一发 ABORT + 礼让关连接，
            // 和所有其它失败路径走同一段收尾代码。
            return Err(PairError::UserDeclined);
        }
        let mut probe = [0u8; 2];
        let _ = io.set_rw_timeout(CONFIRM_POLL);
        let ready = match io.peek(&mut probe) {
            // 对端关连接 / 只有半个帧头：交给下面正式读去报错或继续等
            Ok(n) if n < 2 => false,
            Ok(_) => true,
            Err(e) if is_timeoutish(&e) => false,
            // 其它错误（RST 等）：也走正式读，让 read_message 归一到同一个错误上
            Err(_) => true,
        };
        if !ready {
            if Instant::now() >= deadline {
                return Err(PairError::Timeout);
            }
            continue;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = io.set_rw_timeout(left.max(Duration::from_millis(1)));
        match next_message(io)? {
            Incoming::Confirm(raw) => break raw,
            _ => return Err(PairError::BadRecord),
        }
    };
    if confirm.value.err != ERR_NONE {
        // 用户拒绝（2）、码不一致（5）等：这是**对端**的结论，原样上抛。
        return Err(PairError::from_code(confirm.value.err));
    }
    // 关键一步（IS-8）：用对端**长期**公钥验它对 T 的签名。
    // 不验这一步，整个握手就退化成了"对面随便给了个公钥"，配对等于没做。
    let peer_proof = qr_secret.map(|key| qr_signature_input(key, b'S', &transcript));
    identity::verify(&peer_public, peer_proof.as_ref().unwrap_or(&transcript), &confirm.value.sig)?;
    crate::log::debug("配对：对端 CONFIRM 验签通过（身份密钥确属该指纹）");

    Ok(Established {
        keys,
        peer_public,
        peer_fingerprint,
        peer_name: reply.value.name.clone(),
        peer_ephemeral: reply.value.eph_pub,
        newly_paired: !trusted,
    })
}

const QR_PAIR_FLAG: u16 = 0x0002;

fn qr_signature_input(secret: &[u8; 32], role: u8, transcript: &[u8; 32]) -> [u8; 32] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let mut context = ring::hmac::Context::with_key(&key);
    context.update(b"HFX QR PAIR v1");
    context.update(&[role]);
    context.update(transcript);
    context.sign().as_ref().try_into().expect("SHA-256 is 32 bytes")
}

/// 发一条 ABORT（尽力而为）。
fn send_abort<H: Handshaker>(io: &mut H, err: PairError, timeouts: &Timeouts) -> io::Result<()> {
    // 用一个独立的小预算：这里再等下去只会让"已经失败"变成"卡住 2 秒才失败"。
    io.set_rw_timeout(timeouts.abort_drain)?;
    io.write_all(&message::encode_abort(err))?;
    io.flush()
}

/// 读一条消息，并把对端的 PAIR_ABORT 直接翻译成错误。
///
/// 单独一层的价值：后续每一步的 match 都不必再写一遍 Abort 分支 ——
/// 少一个能被忘掉的分支，就少一次"对端已经放弃而我们还在等下一个字段"。
fn next_message<H: Read>(io: &mut H) -> PairResult<Incoming> {
    // 「谁先动的手」（对端关闭 vs 本机预算到点）由 `message::read_message` 在折叠原始
    // io::Error **之前**打日志回答 —— 这里只负责把对端的 PAIR_ABORT 翻成错误。
    let incoming = message::read_message(io)?;
    if let Some(err) = incoming.abort_err() {
        return Err(err);
    }
    Ok(incoming)
}

fn random_nonce(rng: &SystemRandom) -> PairResult<[u8; NONCE_LEN]> {
    let mut nonce = [0u8; NONCE_LEN];
    rng.fill(&mut nonce).map_err(|_| PairError::Io)?;
    Ok(nonce)
}

/// 本机显示名（主机名）。**只用于展示**，所以超长可以截断；
/// 协议字段一律不许截断（那是"两边看起来不一样而没人报错"的来源）。
fn local_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "HybridFileXfer-PC".to_string());
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() + ch.len_utf8() > NAME_MAX {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    /// 跑真握手的用例要串行（和会话、接线层那两边**同一把**锁）。
    ///
    /// 为什么：全局的「取消」请求是进程级的，而 `cargo test` 并行 —— 一条用例点了「取消」
    /// 就会打断另一条用例正在等的 CONFIRM；反过来的现象更难查：`run()` 开头的
    /// `clear_abort_request()` 会把这条用例刚点下的「取消」擦掉，于是它等满 pair_pending
    /// （整轮测试卡死，真发生过）。
    ///
    /// 锁必须在 `Instant::now()` **之前**拿：拿在计时里面的话，等锁的时间会被算进
    /// "握手花了多久"，那两条时间断言就变成了测"前面还有几条用例在排队"。
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 测试用的超时：全在几十~几百毫秒量级，这样"真跑一遍超时路径"是可行的。
    fn fast_timeouts() -> Timeouts {
        Timeouts {
            version: Duration::from_millis(100),
            auth_reply: Duration::from_millis(120),
            auth_confirm: Duration::from_millis(120),
            pair_pending: Duration::from_millis(400),
            abort_drain: Duration::from_millis(200),
        }
    }

    /// 手机侧要扮演成什么样子。
    #[derive(Clone, Copy)]
    enum Behaviour {
        /// 正常：收到 HELLO 后立刻回 REPLY，等指定时长再发 CONFIRM。
        Normal { confirm_after: Duration },
        /// 回了 REPLY 之后再不发 CONFIRM（用户走开 / 手机卡死）。
        NeverConfirm { hold: Duration },
        /// 连 REPLY 都不发，只是占着连接（对端不吭声）。
        Silent { hold: Duration },
        /// CONFIRM 里签的是被改过一个字节的 T。
        BadSignature,
        /// 用 ABORT 代替 REPLY。
        AbortInsteadOfReply(PairError),
        /// REPLY 里带上错误码（例如已经有 PendingPairing 回 PE_BUSY）。
        ReplyErr(u8),
        /// 用 HELLO 代替 REPLY（协议类型错位）。
        HelloInsteadOfReply,
        /// REPLY 的 proto 字段写成 2（版本不一致）。
        BadProto,
    }

    /// 手机侧跑完一轮之后交回的结论，测试用它断言"两边真的谈成了"。
    struct PhoneReport {
        /// 手机侧独立算出的密钥树（与电脑侧比对）。
        keys: Option<DerivedKeys>,
        /// 手机侧验证电脑签名是否通过（None = 没走到这一步）。
        pc_signature: Option<bool>,
        /// 手机侧是否收到了电脑的 ABORT。
        saw_abort: Option<PairError>,
    }

    /// 起一个"手机"：监听回环端口，把端口号交回来，然后把连接交给脚本。
    ///
    /// 用真实 TCP 而不是内存管道，是因为这里要测的正是 set_read_timeout 的行为、
    /// 超时的错误种类、以及"先写后读不会互等"——内存管道测不出这些。
    fn spawn_phone(
        phone_identity: Identity,
        phone_name: &'static str,
        flags: u16,
        behaviour: Behaviour,
    ) -> (u16, thread::JoinHandle<PhoneReport>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => {
                    return PhoneReport { keys: None, pc_signature: None, saw_abort: None };
                }
            };
            phone_script(&mut sock, phone_identity, phone_name, flags, behaviour)
        });
        (port, handle)
    }

    fn phone_script(
        sock: &mut TcpStream,
        identity: Identity,
        name: &'static str,
        flags: u16,
        behaviour: Behaviour,
    ) -> PhoneReport {
        let rng = SystemRandom::new();
        let mut report = PhoneReport { keys: None, pc_signature: None, saw_abort: None };

        // ---- 读 HELLO ----
        let hello = match message::read_message(sock) {
            Ok(Incoming::Hello(raw)) => raw,
            Ok(Incoming::Abort(code)) => {
                report.saw_abort = Some(PairError::from_code(code));
                return report;
            }
            _ => return report,
        };

        if let Behaviour::AbortInsteadOfReply(err) = behaviour {
            let _ = sock.write_all(&message::encode_abort(err));
            return report;
        }
        if let Behaviour::Silent { hold } = behaviour {
            // 占着连接不吭声：电脑应当在 auth_reply 预算内报 Timeout。
            thread::sleep(hold);
            return report;
        }

        // ---- 造 REPLY ----
        let (eph_private, eph_public) = match ecdh::generate(&rng) {
            Ok(v) => v,
            Err(_) => return report,
        };
        let reply = Reply {
            flags,
            eph_pub: eph_public,
            stat_pub: *identity.public(),
            nonce: [0x5au8; NONCE_LEN],
            name: name.to_string(),
            err: match behaviour {
                Behaviour::ReplyErr(code) => code,
                _ => ERR_NONE,
            },
        };
        let mut wire = match reply.encode() {
            Ok(v) => v,
            Err(_) => return report,
        };
        if matches!(behaviour, Behaviour::BadProto) {
            // body 的头两个字节就是 proto：直接改成 2，模拟"两代实现混用"。
            wire[1] = 0x00;
            wire[2] = 0x02;
        }
        if let Behaviour::HelloInsteadOfReply = behaviour {
            // 类型错位：发一条 HELLO 过去，电脑必须报 BadRecord 而不是当成 REPLY 解。
            let wrong = Hello {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *identity.public(),
                nonce: [0x11u8; NONCE_LEN],
                name: "confused".to_string(),
            };
            let _ = sock.write_all(&wrong.encode().unwrap());
            return report;
        }
        if sock.write_all(&wire).is_err() {
            return report;
        }
        if reply.err != ERR_NONE {
            // 已经明确拒绝，后面不会有 CONFIRM。
            return report;
        }

        // ---- 算 Z 与 T（手机侧独立算一遍，用来和电脑侧比对） ----
        let z = match ecdh::agree(eph_private, &hello.value.eph_pub) {
            Ok(z) => z,
            Err(_) => return report,
        };
        let body = match reply.body() {
            Ok(body) => body,
            Err(_) => return report,
        };
        let transcript = kdf::transcript(&hello.body, &body);
        report.keys = kdf::derive(&z, &transcript).ok();

        // ---- 用户确认（配对时才有人等） ----
        match behaviour {
            Behaviour::NeverConfirm { hold } => {
                thread::sleep(hold);
                return report;
            }
            Behaviour::Normal { confirm_after } => thread::sleep(confirm_after),
            _ => {}
        }

        // ---- 发 CONFIRM（可能故意签错） ----
        let signed_message = if matches!(behaviour, Behaviour::BadSignature) {
            let mut bad = transcript.clone();
            bad[0] ^= 0x80;
            bad
        } else {
            transcript.clone()
        };
        let sig = match identity.sign(&signed_message, &rng) {
            Ok(sig) => sig,
            Err(_) => return report,
        };
        // 写失败**不**直接 return：电脑在"拒绝"路径上会先发 ABORT 再关连接，
        // 我们这张 CONFIRM 撞在它的关闭窗口上是很正常的。此时仍然要读一次，
        // 否则这条用例会变成"看两边谁先跑到"的竞态（全量跑真的红过一次）。
        let _ = sock.write_all(&Confirm { sig, err: ERR_NONE }.encode().unwrap());
        // 读之前给一个短超时：对端异常时这线程不许挂到测试超时。
        let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));

        // ---- 读电脑的 CONFIRM 并验签 ----
        match message::read_message(sock) {
            Ok(Incoming::Confirm(raw)) => {
                let ok = identity::verify(&hello.value.stat_pub, &transcript, &raw.value.sig).is_ok();
                report.pc_signature = Some(ok);
            }
            Ok(Incoming::Abort(code)) => {
                report.saw_abort = Some(PairError::from_code(code));
            }
            _ => {}
        }
        report
    }

    /// 电脑侧握手（连回环端口）。
    fn pc_connect_and_handshake(
        port: u16,
        identity: &Identity,
        trust: &TrustStore,
        mode: Mode,
        timeouts: &Timeouts,
    ) -> PairResult<Established> {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let rng = SystemRandom::new();
        pc_handshake(&mut sock, "test-dev", identity, trust, mode, timeouts, &rng, None)
    }

    /// 同上，但把回调给界面的 6 位码收集起来 —— 用来判「这一次到底报没报码」。
    ///
    /// 报码是**给人的**动作，只在回调里发生，`Established` 里看不出「报过没有」，
    /// 所以只能从回调这一侧观察。
    fn pc_connect_collecting_sas(
        port: u16,
        identity: &Identity,
        trust: &TrustStore,
        mode: Mode,
        timeouts: &Timeouts,
    ) -> (PairResult<Established>, Vec<String>) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let rng = SystemRandom::new();
        let codes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = {
            let codes = std::sync::Arc::clone(&codes);
            move |_device: &str, code: &str| {
                codes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(code.to_string())
            }
        };
        let result =
            pc_handshake(&mut sock, "test-dev", identity, trust, mode, timeouts, &rng, Some(&sink));
        let codes = codes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (result, codes)
    }

    /// 两台设备的身份 + 一张（可能空的）信任表。
    fn setup(trusted: bool) -> (Identity, Identity, TrustStore) {
        let rng = SystemRandom::new();
        let (pc, _) = Identity::generate(&rng).unwrap();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let mut trust = TrustStore::empty();
        if trusted {
            trust.add(*phone.fingerprint(), "Pixel-Test", 1_700_000_000);
        }
        (pc, phone, trust)
    }

    #[test]
    fn qr_signature_input_matches_android_vector() {
        let to_hex = |value: [u8; 32]| value.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(to_hex(qr_signature_input(&[7; 32], b'C', &[9; 32])),
            "bbdb56688a997d3643458a3152c84c21feecaf695f4afc2efe555807f68f85b8");
        assert_eq!(to_hex(qr_signature_input(&[7; 32], b'S', &[9; 32])),
            "c1bfccb089a0b2ba82faaf3df5b17932491d61d9208c656e1defb261c16f2a4c");
    }

    #[test]
    fn qr_confirms_only_with_matching_role_and_qr_secret() {
        for (server_secret, server_role, reply_flags, expected) in [
            ([7; 32], b'S', QR_PAIR_FLAG, None),
            ([8; 32], b'S', QR_PAIR_FLAG, Some(PairError::BadSignature)),
            ([7; 32], b'C', QR_PAIR_FLAG, Some(PairError::BadSignature)),
            ([7; 32], b'S', 0, Some(PairError::BadRecord)),
        ] {
            let (pc, phone, trust) = setup(false);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let rng = SystemRandom::new();
                let Incoming::Hello(hello) = next_message(&mut socket).unwrap() else { panic!("expected HELLO") };
                assert_eq!(hello.value.flags, QR_PAIR_FLAG);
                let (_, eph_pub) = ecdh::generate(&rng).unwrap();
                let reply = message::Reply {
                    flags: reply_flags, eph_pub, stat_pub: *phone.public(),
                    nonce: random_nonce(&rng).unwrap(), name: "QR phone".into(), err: ERR_NONE,
                };
                socket.write_all(&reply.encode().unwrap()).unwrap();
                if reply_flags == 0 { return; }
                let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
                let Incoming::Confirm(confirm) = next_message(&mut socket).unwrap() else { panic!("expected CONFIRM") };
                let proof = qr_signature_input(&[7; 32], b'C', &transcript);
                identity::verify(&hello.value.stat_pub, &proof, &confirm.value.sig).unwrap();
                assert!(identity::verify(&hello.value.stat_pub, &transcript, &confirm.value.sig).is_err());
                let proof = qr_signature_input(&server_secret, server_role, &transcript);
                let sig = phone.sign(&proof, &rng).unwrap();
                socket.write_all(&Confirm { sig, err: ERR_NONE }.encode().unwrap()).unwrap();
            });
            let mut socket = TcpStream::connect(address).unwrap();
            let sas = |_: &str, _: &str| panic!("QR must not show SAS");
            let result = pc_handshake_inner(&mut socket, "qr-test", &pc, &trust, Mode::QrPairing,
                &fast_timeouts(), &SystemRandom::new(), Some(&sas), Some(&[7; 32]));
            server.join().unwrap();
            match expected {
                None => assert!(result.unwrap().newly_paired),
                Some(err) => assert_eq!(result.unwrap_err(), err),
            }
            assert!(trust.is_empty());
        }
    }

    /// 认证路径（已配对重连）：0 次交互、2s 级预算，两边密钥一致、签名互验通过。
    #[test]
    fn auth_success_with_trusted_device() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::Normal { confirm_after: Duration::ZERO },
        );
        let started = Instant::now();
        let done =
            pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts()).unwrap();
        let report = handle.join().unwrap();

        assert!(!done.newly_paired, "已配对设备不该被当成首次配对");
        assert_eq!(done.peer_name, "Pixel-Test");
        assert_eq!(done.peer_public[0], 0x04);
        let phone_keys = report.keys.expect("手机侧没算出密钥");
        assert_eq!(done.keys.c2s, phone_keys.c2s, "电脑到手机方向密钥两端不一致");
        assert_eq!(done.keys.s2c, phone_keys.s2c, "手机到电脑方向密钥两端不一致");
        assert_eq!(done.keys.sas_code, phone_keys.sas_code, "6 位配对码两端不一致");
        assert_eq!(report.pc_signature, Some(true), "手机侧验电脑签名失败");
        assert!(started.elapsed() < Duration::from_secs(2), "认证路径不该这么慢");
        assert!(done.summary().contains("Pixel-Test"));
    }

    /// 配对路径（首次）：手机要人工确认，电脑按 pair_pending 的预算等。
    #[test]
    fn pairing_success_waits_for_user() {
        let _serial = serial();
        let (pc, phone, trust) = setup(false);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            FLAG_REQUEST_PAIRING,
            Behaviour::Normal { confirm_after: Duration::from_millis(80) },
        );
        let done =
            pc_connect_and_handshake(port, &pc, &trust, Mode::RequestPairing, &fast_timeouts())
                .unwrap();
        let report = handle.join().unwrap();

        assert!(done.newly_paired, "首次配对必须标成 newly_paired，调用方才会写信任表");
        assert_eq!(done.keys.sas_code.len(), 6);
        assert_eq!(report.keys.unwrap().sas_code, done.keys.sas_code);
        assert_eq!(report.pc_signature, Some(true));
        // 握手本身绝不写盘：信任表还是空的，写与不写由调用方决定。
        assert!(trust.is_empty());
    }

    /// 只重连 + 陌生设备：必须拒，并如实通知对端（这样它不会 3 秒后自动重连）。
    #[test]
    fn connect_only_rejects_unknown_device() {
        let _serial = serial();
        let (pc, phone, trust) = setup(false);
        let (port, handle) = spawn_phone(
            phone,
            "Stranger",
            0,
            Behaviour::Normal { confirm_after: Duration::ZERO },
        );
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::UnknownDevice);
        let report = handle.join().unwrap();
        assert_eq!(report.saw_abort, Some(PairError::UnknownDevice), "对端没被告知拒绝原因");
    }

    /// 超时 1：对端连 REPLY 都不发 → auth_reply 预算内报 Timeout。
    #[test]
    fn silent_phone_times_out() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::Silent { hold: Duration::from_millis(600) },
        );
        let started = Instant::now();
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err, PairError::Timeout);
        assert!(elapsed < Duration::from_millis(600), "没按 auth_reply 预算退出：{:?}", elapsed);
        let _ = handle.join();
    }

    /// 超时 2：回了 REPLY 但从不发 CONFIRM → auth_confirm 预算内报 Timeout。
    #[test]
    fn phone_never_confirms_times_out() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::NeverConfirm { hold: Duration::from_millis(600) },
        );
        let started = Instant::now();
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err, PairError::Timeout);
        assert!(elapsed < Duration::from_millis(600), "没按 auth_confirm 预算退出：{:?}", elapsed);
        let _ = handle.join();
    }

    /// 超时 3：配对时用户一直不点「一致」 → 走的是 pair_pending（65s）那个预算，
    /// 而不是认证的 2s。这条用"耗时明显超过 auth_confirm"来证明 —— 两个预算写反了
    /// 这条才会红。
    #[test]
    fn pairing_uses_pair_pending_budget() {
        let _serial = serial();
        let (pc, phone, trust) = setup(false);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            FLAG_REQUEST_PAIRING,
            Behaviour::NeverConfirm { hold: Duration::from_millis(900) },
        );
        let timeouts = Timeouts { auth_confirm: Duration::from_millis(60), ..fast_timeouts() };
        let started = Instant::now();
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::RequestPairing, &timeouts)
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err, PairError::Timeout);
        assert!(
            elapsed >= Duration::from_millis(300),
            "配对用的是认证预算（{:?}），§5.14.3 的配对预算没生效",
            elapsed
        );
        let _ = handle.join();
    }

    /// 真机 2026-11-29 16:1x：本端信任表里**已经有**这台手机（trusted = true），但手机那边没有本机 ——
    /// 它收到带 FLAG_REQUEST_PAIRING 的 HELLO 之后弹了配对框，等用户在两块屏上看清 6 位数再点同意。
    /// 以前预算按「本端信不信它」选，已信任就只等 auth_confirm（2 秒），于是**每 2 秒一拍**
    /// 「配对失败：Timeout（错误码 1）」，用户根本来不及看清，重试又换一个新码。
    ///
    /// 判据改成「这次连接要不要人工配对」：只要 HELLO 带了 FLAG_REQUEST_PAIRING
    /// （= 本端告诉对端"用户在场，可以弹框"，对端正是据此去找用户确认的），或者对端自己在
    /// REPLY 的 flags 里要求配对，确认预算就用 pair_pending。
    ///
    /// 配对轮**必须**在两块屏上都出现同一串数字，哪怕本端早就认识对方。
    ///
    /// 真机 2026-12-01 22:38 漏的就是这一条：平板重装后本地信任表是空的（它不认识电脑），
    /// 电脑这边还信任它那把（从备份还原回来的）身份公钥，于是 trusted = true，
    /// 旧的 `if !trusted` 把报码整段跳过 —— 平板弹框显示「六位码 000909」，
    /// 电脑屏幕上一直是 `------`，用户没有任何东西可比。那时判据已经按「配对轮」算过一次了
    /// （预算用的是 pair_pending、等了 65 秒），只有报码这一处还挂在 `trusted` 上。
    ///
    /// 反例（后半段）是自动重连的形状：两边都没要求配对 → **不许**报码，
    /// 否则每 20 秒一次的重连会往日志里灌一串没人看的数字。
    #[test]
    fn every_pairing_round_reports_the_code_even_for_a_trusted_peer() {
        let _serial = serial();

        // ---- ① 本端已信任，但用户点了「配对手机…」（HELLO 带 FLAG_REQUEST_PAIRING）----
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::Normal { confirm_after: Duration::from_millis(20) },
        );
        let (result, codes) = pc_connect_collecting_sas(
            port,
            &pc,
            &trust,
            Mode::RequestPairing,
            &fast_timeouts(),
        );
        let done = result.expect("已信任 + 配对轮：握手本身应当成功");
        let _ = handle.join().unwrap();
        assert_eq!(codes.len(), 1, "配对轮必须报且只报一次码，实际 {:?}", codes);
        assert_eq!(codes[0], done.keys.sas_code, "报出去的码必须就是这一轮的 SAS");
        assert_eq!(codes[0].len(), 6);

        // ---- ② 已配对自动重连（两边都没要求配对）：不许报码 ----
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::Normal { confirm_after: Duration::ZERO },
        );
        let (result, codes) = pc_connect_collecting_sas(
            port,
            &pc,
            &trust,
            Mode::ConnectOnly,
            &fast_timeouts(),
        );
        result.expect("已配对自动重连应当成功");
        let _ = handle.join().unwrap();
        assert!(codes.is_empty(), "普通重连不该报码，实际 {:?}", codes);
    }

    /// ③ 是反例：两边都没要求配对（自动重连的形状）时**必须**还是 2 秒级 ——
    /// 否则「认证压在 2s 级」这条纪律就被这次改动悄悄破了（自适应重连会卡 3 分钟）。
    #[test]
    fn trusted_peer_gets_pair_budget_when_pairing_is_requested() {
        let _serial = serial();
        // 用户 250ms 后才点「一致」：比 auth_confirm（120ms）长，比 pair_pending（400ms）短。
        let confirm_after = Duration::from_millis(250);
        let timeouts = Timeouts {
            auth_confirm: Duration::from_millis(120),
            pair_pending: Duration::from_millis(400),
            ..fast_timeouts()
        };

        // ---- ① 本端的 HELLO 带了 FLAG_REQUEST_PAIRING（CLI --pair / GUI「配对手机…」）----
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::Normal { confirm_after });
        let done = pc_connect_and_handshake(port, &pc, &trust, Mode::RequestPairing, &timeouts)
            .expect("本端已信任、这次是配对：不许按 2 秒判超时（PE 1 会每 2 秒一拍）");
        assert!(!done.newly_paired, "已信任的设备不该被当成首次配对");
        let report = handle.join().unwrap();
        assert_eq!(report.pc_signature, Some(true), "手机侧验电脑签名失败");

        // ---- ② 对端在 REPLY 里要求配对（bit0）：本端只做认证也必须等得起 ----
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            FLAG_REQUEST_PAIRING,
            Behaviour::Normal { confirm_after },
        );
        let done = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &timeouts)
            .expect("对端要求配对：确认预算必须是配对预算，不是 2 秒");
        assert!(!done.newly_paired);
        let report = handle.join().unwrap();
        assert_eq!(report.pc_signature, Some(true), "手机侧验电脑签名失败");

        // ---- ③ 反例：两边都没要求配对 —— 仍是 2 秒级（纪律 2 没破）----
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::Normal { confirm_after });
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &timeouts)
            .unwrap_err();
        assert_eq!(
            err,
            PairError::Timeout,
            "自动重连（两边都没要求配对）必须还是 2 秒级，不许把配对预算带进去"
        );
        let _ = handle.join();
    }

    /// 默认值固定在这里（生产值不许在别处再写一遍）。
    ///
    /// 与文档一致：`PAIRING-PLAN.md` 第 21 行已按真机数据把「等用户确认」写成 65s（手机 60s + 5s
    /// 宽限），第 189 行那条「复查 `pair_pending` 180s 是否可降到 60s」也已标记完成 ——
    /// 依据是真机 60.0 秒整的 `UserDeclined（PE 2）`。改这两处要两边一起改，别再各写一个数。
    #[test]
    fn default_timeouts_match_doc() {
        let t = Timeouts::default();
        assert_eq!(t.auth_reply, Duration::from_secs(2));
        assert_eq!(t.auth_confirm, Duration::from_secs(2));
        assert_eq!(t.pair_pending, Duration::from_secs(65));
        assert_eq!(t.version, Duration::from_secs(15));
        assert!(t.abort_drain <= Duration::from_secs(1));
    }

    /// 电脑端的配对预算必须**贴着手机的 60 秒**：不在 60 秒之前判超时（用户还在手机上比对，
    /// 电脑先撤了就白配），也不拖过 70 秒（手机 60 秒一到就关连接，电脑只是白等）。
    ///
    /// 真机依据（2026-11-29）：码 137898 出在 08:58:48.567，本端 08:59:48.591 收到的就是
    /// 对端的 `UserDeclined（错误码 2）` —— 整 60.0 秒，一秒不差。那说明手机侧就是 60 秒
    /// 在倒计时，而本端当时写的是 180 秒：**手机先放弃，电脑白等 120 秒**。
    #[test]
    fn pair_budget_tracks_the_phone_sixty_seconds_plus_grace() {
        let t = Timeouts::default();
        assert!(
            t.pair_pending >= Duration::from_secs(60),
            "不许在手机那 60 秒之前判超时（现在 {:?}）",
            t.pair_pending
        );
        assert!(
            t.pair_pending <= Duration::from_secs(70),
            "手机 60 秒一到就关连接，电脑再等只是白等（现在 {:?}）",
            t.pair_pending
        );
        // 认证（已配对重连）那条路没有人工环节，不许被一起放大。
        assert!(t.pair_pending > t.auth_confirm);
        assert_eq!(t.auth_confirm, Duration::from_secs(2));
    }

    /// IS-8：对端签名没覆盖 T 时必须拒（这里让手机签一个改过一字节的 T）。
    #[test]
    fn bad_signature_is_rejected() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::BadSignature);
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::BadSignature);
        let _ = handle.join();
    }

    /// 对端用 ABORT 报的错要原样上抛（用户点拒绝 = 2）。
    #[test]
    fn peer_abort_user_declined() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::AbortInsteadOfReply(PairError::UserDeclined),
        );
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::UserDeclined);
        let _ = handle.join();
    }

    /// 失败后必须主动发 ABORT，别让对端傻等（§5.14.3 的"如实通知"）。
    #[test]
    fn failure_sends_abort_to_peer() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(
            phone,
            "Pixel-Test",
            0,
            Behaviour::AbortInsteadOfReply(PairError::BadSignature),
        );
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::BadSignature);
        let _ = handle.join();
    }

    /// REPLY 里的 err 要上抛（7 = 尝试次数过多 / 手机那边已经有配对在等）。
    #[test]
    fn reply_error_is_propagated() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::ReplyErr(7));
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::TooManyAttempts);
        let _ = handle.join();
    }

    /// 类型错位（该来 REPLY 却来了 HELLO）必须当协议错误拒掉。
    #[test]
    fn wrong_message_type_is_rejected() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::HelloInsteadOfReply);
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::BadRecord);
        let _ = handle.join();
    }

    /// 配对消息版本不一致 → Version（文案是"两端都要升级"，不是"被篡改"）。
    #[test]
    fn pair_proto_mismatch_is_version_error() {
        let _serial = serial();
        let (pc, phone, trust) = setup(true);
        let (port, handle) = spawn_phone(phone, "Pixel-Test", 0, Behaviour::BadProto);
        let err = pc_connect_and_handshake(port, &pc, &trust, Mode::ConnectOnly, &fast_timeouts())
            .unwrap_err();
        assert_eq!(err, PairError::Version);
        let _ = handle.join();
    }

    /// HELLO 发出去之后对端就没了：只有 `Io` 折成 `PeerClosed`，别的错误原样保留。
    ///
    /// 为什么这条边界值得钉：把 `Timeout` 也折进去，就等于把「本机预算到了」（对端还在
    /// 等用户点头）说成「手机没开配对」—— 用户会去关一个本来就开着的开关，而真正的
    /// 问题是那 65 秒的等待。反过来漏掉 `Io`，就回到今天现场那样：每 250ms 重连一次。
    #[test]
    fn only_io_after_hello_becomes_peer_closed() {
        assert_eq!(peer_gone_after_hello(PairError::Io), PairError::PeerClosed);
        assert_eq!(
            peer_gone_after_hello(PairError::Timeout),
            PairError::Timeout,
            "本机超时不是「手机没开配对」"
        );
        assert_eq!(
            peer_gone_after_hello(PairError::UserDeclined),
            PairError::UserDeclined
        );
        assert_eq!(
            peer_gone_after_hello(PairError::Version),
            PairError::Version, "版本不一致有自己的码 9，不许被吞掉"
        );
    }

    /// flags 的 bit0 必须如实反映模式：门禁靠它区分"用户在场"和"自动重连"。
    #[test]
    fn mode_maps_to_flags() {
        assert_eq!(Mode::ConnectOnly.flags(), 0);
        assert_eq!(Mode::RequestPairing.flags(), FLAG_REQUEST_PAIRING);
        assert!(!Mode::ConnectOnly.wants_pairing());
        assert!(Mode::RequestPairing.wants_pairing());
    }

    /// 主机名截断只截字符边界（不能把一个多字节字符切成两半）。
    #[test]
    fn local_name_is_valid_utf8() {
        let name = local_name();
        assert!(name.len() <= NAME_MAX);
        assert_eq!(String::from_utf8(name.clone().into_bytes()).unwrap(), name);
    }
}
