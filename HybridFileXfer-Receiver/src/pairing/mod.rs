//! 安全配对（PAIR）：密码学原语、记录层、握手状态机。
//!
//! 设计文档在仓库外（仓库里不放文档）：`_worklog/dev-docs/PAIRING-PLAN.md`，
//! 其中 §5.13~§5.19 是**字节级**规范，§11 附录 A 是 KAT 测试向量。
//!
//! 三条不许破的规矩：
//! 1. 本模块只实现文档写死的算法，不许"顺手改进"：另一端是 Kotlin 手写的实现，
//!    任何一处的差异（多一个字节、换一个 info 字符串、改用 UTF-8 而不是修改版 UTF-8）
//!    都会让两端算出不同的密钥，而现象只是"握手失败"，极难归因。
//! 2. 每个原语都有 KAT（附录 A），**先跑通 KAT 再写协议流程**。
//! 3. 整个功能挂在 `ENABLED` 开关后面（`Config::secure_pairing`，默认关）。
//!    关闭时协议行为与**同为 319** 的对端完全一致：结构与 3.7.1（309）相同，
//!    **只有版本字段从 309 变成 319**（`VERSION_CODE` 那一行有完整说明；
//!    309 与 319 因为严格相等判定而**不互通**，这是有意打断的）。
//!    这样真机上一旦出问题，改配置就能退回，不用回滚代码。

pub mod bind;
pub mod channel;
pub mod channel_open;
pub mod ecdh;
pub mod handshake;
pub mod identity;
pub mod kdf;
pub mod message;
pub mod record;
pub mod stream;
pub mod trust;
pub mod wire;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

/// 总开关：启动时由 `Config::secure_pairing` 写入，默认关闭。
///
/// 用 `AtomicBool` 而不是读 `Config`：这个开关会被握手路径上的多个线程读，
/// 而 `Config` 是克隆着到处传的，读一份可能过期的副本比读一个全局原子量更容易错。
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// 单测里的**线程局部**覆盖（只在 `cfg(test)` 下存在，产物里没有这条路径）。
///
/// 为什么不能直接 `set_enabled(true)`：`cargo test` 是并行的，而 `enabled()` 是全局量。
/// 打开配对的用例一跑，同时进行的其它会话用例就会看到「配对开着」，拿着不演 PAIR 的
/// 假手机去握手 —— 它们会随机变红，而且红的原因跟它们测的东西毫无关系。
/// 线程局部之后，开关只对**发起 `Session::connect` 的那个线程**生效（握手本来就在
/// 这个线程上跑，传输线程不读这个开关）。
#[cfg(test)]
thread_local! {
    static TEST_ENABLED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub fn set_enabled_for_test(on: bool) {
    TEST_ENABLED.with(|cell| cell.set(Some(on)));
}

/// 全局量本身（**不含**单测的线程局部覆盖）。
///
/// 存在的唯一理由：让用例能断言「`set_enabled_for_test` 没有顺手把全局也改了」——
/// 改了全局就等于污染并行用例，而这个错误在单条用例里看不出来。
#[cfg(test)]
pub fn global_enabled_for_test() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

#[inline]
pub fn enabled() -> bool {
    // 单测可以按线程打开（见 `set_enabled_for_test`）；产物里这段不参与编译。
    #[cfg(test)]
    if let Some(on) = TEST_ENABLED.with(|cell| cell.get()) {
        return on;
    }
    ENABLED.load(Ordering::Relaxed)
}

/// 配对/记录层的错误码，与手机端一一对应（文档 §5.8）。
///
/// 编号就是上线字节：两端都按这张表写进 `PAIR_ABORT`，所以**只许追加，不许插队**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairError {
    /// 0：仅用于本机 IO/内部错误，从不上线。
    Io,
    Timeout,
    UserDeclined,
    BadSignature,
    UnknownDevice,
    SasMismatch,
    Revoked,
    TooManyAttempts,
    BadRecord,
    Version,
    /// 本机判定（**不上线**）：配对请求发出去之后，对端一个字节都没回就把连接关了。
    ///
    /// 为什么单列一项：手机配对开关关着时走的是明文老路径，它把 `PAIR_HELLO` 当垃圾，
    /// 直接关连接；电脑这边只看到 `failed to fill whole buffer`，折成 `Io（码 0）` 之后
    /// 引擎把它当"可以再试"，于是每 250ms 重连一次（真机 2026-12-01 22:03：21 秒 40 次）。
    /// 归成这一项之后，`wire::to_io_error` 会把它翻成 `PermissionDenied`，引擎据此
    /// **当次停手**并给用户一句人话（见 `wire::pairing_off_message`）。
    ///
    /// `code()` 仍然是 0（和 `Io` 同一个上线字节）：319 的错误码表只到 9，手机端没有
    /// 这一项，凭空多一个码只会让它把我们的 ABORT 当成 `BadRecord`。
    PeerClosed,
}

impl PairError {
    /// 上线用的错误码（文档 §5.8 的表）。
    pub fn code(self) -> u8 {
        match self {
            PairError::Io | PairError::PeerClosed => 0,
            PairError::Timeout => 1,
            PairError::UserDeclined => 2,
            PairError::BadSignature => 3,
            PairError::UnknownDevice => 4,
            PairError::SasMismatch => 5,
            PairError::Revoked => 6,
            PairError::TooManyAttempts => 7,
            PairError::BadRecord => 8,
            PairError::Version => 9,
        }
    }

    /// 给用户看的一句话（中文；英文文案在 i18n 里）。
    pub fn msg_zh(self) -> &'static str {
        match self {
            PairError::Io => "本机读写错误",
            PairError::PeerClosed => "手机没有开启「配对与加密」（两端开关不一致）",
            PairError::Timeout => "配对超时，请重新连接",
            PairError::UserDeclined => "已取消配对",
            PairError::BadSignature => "对方身份校验失败（可能有人在冒充）",
            PairError::UnknownDevice => "未完成配对",
            PairError::SasMismatch => "两台设备显示的码不一样，可能有人在中间拦截",
            PairError::Revoked => "这台设备已被移出信任列表，请重新配对",
            PairError::TooManyAttempts => "尝试次数过多，请 1 分钟后重试",
            PairError::BadRecord => "通信被篡改，连接已断开",
            PairError::Version => "版本不一致，请把两端都升级到最新版",
        }
    }

    /// 反解上线错误码；未知码一律当 `BadRecord`（宁可断开，也不要"猜一个能继续的语义"）。
    pub fn from_code(code: u8) -> PairError {
        match code {
            1 => PairError::Timeout,
            2 => PairError::UserDeclined,
            3 => PairError::BadSignature,
            4 => PairError::UnknownDevice,
            5 => PairError::SasMismatch,
            6 => PairError::Revoked,
            7 => PairError::TooManyAttempts,
            9 => PairError::Version,
            _ => PairError::BadRecord,
        }
    }
}

impl fmt::Display for PairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.msg_zh())
    }
}

impl std::error::Error for PairError {}

impl From<std::io::Error> for PairError {
    /// 读/写超时必须映射成 [`PairError::Timeout`]，不能一律变成 [`PairError::Io`]。
    ///
    /// 三种失败对用户和对重试策略的意义完全不同：
    /// - 超时（`WouldBlock`/`TimedOut`）= 对端不吭声，可能是用户走开、网络半死 —— 可以报
    ///   "配对超时，请重新连接"，并且**不能**自动重试打对端；
    /// - 对端关闭（`UnexpectedEof` 等）= 对端主动放弃，多半是它那边判定失败；
    /// - 本机 IO 错 = 磁盘/句柄问题。
    ///
    /// 全都塞进 `Io` 的话，日志上只有一句"本机读写错误"，而 §5.14.3 的三种超时
    /// 一条都验证不了。Windows 的超时读通常是 `WouldBlock`，其它平台可能是 `TimedOut`，
    /// 两个都收。
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => PairError::Timeout,
            // 记录层用 InvalidData 表示"这条记录解不开"（被篡改、密钥不对、计数器回退），
            // 那必须报 PE_BAD_RECORD 让手机知道"连接已被判定为被篡改"，
            // 而不是"本机读写错误"——后者会让人去查磁盘，方向完全错。
            std::io::ErrorKind::InvalidData => PairError::BadRecord,
            _ => PairError::Io,
        }
    }
}

pub type PairResult<T> = Result<T, PairError>;

#[cfg(test)]
pub(crate) mod testutil {
    /// 把附录里的十六进制串还原成字节；空格和换行会被忽略，方便直接粘文档里的向量。
    pub fn hex(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(clean.len() % 2 == 0, "十六进制串长度必须是偶数: {}", clean.len());
        let bytes = clean.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        let val = |c: u8| -> u8 {
            match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => panic!("非十六进制字符: {}", c as char),
            }
        };
        for pair in bytes.chunks(2) {
            out.push((val(pair[0]) << 4) | val(pair[1]));
        }
        out
    }
}
