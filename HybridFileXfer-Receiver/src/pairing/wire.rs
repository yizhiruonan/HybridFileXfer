//! 接线层：把 session.rs 的 S1 缝隙接到配对握手上（A-rust.md §5.2 的"候选 A"）。
//!
//! ## 位置为什么是这里
//!
//! S1 = 版本判定那一对帧之后、308 限速帧之前（电脑侧 session.rs 的 connect，
//! 手机侧 HFXServer.java 的 startServer）。选它的理由是**回退代价最小**：
//! 这时手机还没报网卡、电脑还没连任何通道，握手失败只会让"这一次连接"失败，
//! 不留下半截状态，也不需要动传输路径的一个字节 —— 这正是"开关关 = 一字不差"
//! 能成立的前提。
//!
//! ## 三条纪律（都是踩过坑才写下来的）
//!
//! 1. **开关关 = 一字不差**：`secure_pairing=false` 时本函数**立刻返回**，
//!    不读文件、不改超时、不写一个字节。线上字节与**同为 319** 的对端一致
//!    （结构与 3.7.1（309）完全相同，只有版本字段不同，见 `proto::VERSION_CODE`）。
//! 2. **认证压在 S1 内（2s 级），配对走旁路（180s）**：认证是自动重连的必经之路，
//!    预算一旦错用成 180s，现在"连不上"就会变成"卡 3 分钟才报错"。
//!    这里显式把两种 Mode 的预算分开传入，测试里也各钉了一条。
//! 3. **每条失败路径都要 ABORT + 礼让**（LESSONS L21）：新加的错误路径最容易漏
//!    `drain_before_close`，而漏了就会让"我拒绝了你"变成"连接被重置"，
//!    手机会按断线 3 秒重连、两台设备反复连反复断。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::SystemRandom;

use super::handshake::{self, Established, Handshaker, Mode, Timeouts};
use super::identity::{self, Identity};
use super::kdf::DerivedKeys;
use super::message;
use super::trust::TrustStore;
use super::{PairError, PairResult};

/// 配对数据的目录名（放在 exe 旁边，和 config.txt 同级 —— 本项目是可移植绿色包）。
pub const PAIRING_DIR: &str = "pairing";
/// 本机的长期身份私钥（PKCS#8）。
pub const IDENTITY_FILE: &str = "identity.pk8";
/// 信任表。
pub const TRUST_FILE: &str = "trusted.json";

/// 支持 PAIR 帧的**最低对端版本**。
///
/// 为什么必须有这一条（这不是理论风险）：PAIR 帧插在"版本判定之后、限速帧之前"，
/// 而 307/309 的手机在那个位置读的是 **i32 限速值** —— 它会拿 PAIR_HELLO 的头 4 字节
/// 当限速值用，然后整条连接的语义就歪了。所以"能不能发 PAIR"只能由**版本**决定，
/// 不能由开关决定，更不能"先发一个试试对方的反应"（那正是把 4 字节当限速值的原因）。
///
/// 本机版本已经和它对齐（`proto::VERSION_CODE = 319`）。所以 309 的对端**根本走不到
/// 这里**：版本判定是严格相等，它在 S1 之前就报「版本不一致」了 —— 这条门禁因而只是
/// 第二道锁，挡的是「将来某天版本判定被放松」这种改动。
///
/// 副作用要说清：**与 3.7.1 的互通被有意打断**（309 电脑 ↔ 319 手机同样连不上）。
/// 这是 PAIR 帧插在限速帧之前这件事的必然代价，不是缺陷；发版说明必须告知用户。
pub const PAIR_MIN_VERSION: i32 = 319;

/// 对端版本是否支持 PAIR。
///
/// 电脑侧在 S1 里只有两种情形：版本严格相等（= 知道对方就是本机这个版本），
/// 或者版本不等（此时 session 已经报错返回，走不到这里）。所以这里拿到的
/// 就是**对端的真实版本**，不需要另发一个"能力查询"帧。
pub fn peer_supports_pairing(peer_version: i32) -> bool {
    peer_version >= PAIR_MIN_VERSION
}

/// 用户是否显式要求"配对一台新手机"。
///
/// 默认 false：自动重连、无线回退、发现流程拿到的陌生设备一律 PE_UNKNOWN_DEVICE 拒绝。
/// 只有界面「配对手机」或 CLI 参数会把它置上，用完即清（一次一句话，不是常开开关）。
static PAIR_REQUEST: AtomicBool = AtomicBool::new(false);

/// 6 位配对码的去处：CLI 直接打到 stdout，GUI 拿去弹窗/写日志。
///
/// 为什么是"推"而不是"拉"：配对码只在首次配对的那 180 秒里有用（见
/// `handshake::SasObserver`），而 CLI/GUI 在这段时间里正好**在等** `connect` 返回。
/// 它们没法"轮询一个还没返回的结果"，所以必须由握手路径主动交出去。
static SAS_REPORTER: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>> = Mutex::new(None);

/// 注册配对码出口（`None` = 注销）。可以不注册：不注册时配对码只进日志。
pub fn set_sas_reporter(reporter: Option<Arc<dyn Fn(&str) + Send + Sync>>) {
    match SAS_REPORTER.lock() {
        Ok(mut slot) => *slot = reporter,
        // 锁中毒 = 别的线程在上报时 panic 了。配对码不能因为这件事丢掉，
        // 所以直接换掉内容继续用（这里没有"半个写入"的风险）。
        Err(poisoned) => *poisoned.into_inner() = reporter,
    }
}

fn report_sas(code: &str) {
    let reporter = match SAS_REPORTER.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if let Some(reporter) = reporter {
        // 回调里出 panic 不该把整条配对搞死：撞坏了就只丢这一次显示，日志里还有一份。
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reporter(code)));
    }
}

/// 用户在本机点了「取消」。
///
/// 只在**首次配对等待那 180 秒**里有意义：置位之后握手那边（pc_handshake 的
/// CONFIRM 轮询）会在 200ms 内看到，主动放弃并按既有失败路径发 PAIR_ABORT 给手机 ——
/// 手机端因此不会留下"一直停在等待确认"的僵尸会话。协议里本来就有 ABORT（码 3 = 用户拒绝），
/// 所以这条取消走的是**现成的**协议路径，没有新帧。
static ABORT_REQUEST: AtomicBool = AtomicBool::new(false);

/// 界面上的「取消」：请求放弃本次配对。
pub fn request_abort() {
    ABORT_REQUEST.store(true, Ordering::SeqCst);
}

/// 取走一次取消请求（取一次就清，避免影响下一次连接）。
pub(crate) fn take_abort_request() -> bool {
    ABORT_REQUEST.swap(false, Ordering::SeqCst)
}

/// 清掉残留的取消请求（每次握手开始时调，别让上一次的取消把这一次打死）。
pub(crate) fn clear_abort_request() {
    ABORT_REQUEST.store(false, Ordering::SeqCst);
}


/// 「本轮配对已经停过」的闩：配对类失败（PE 1 / 2 / 4 / 7）或用户主动取消之后，
/// **不再自动发起下一次配对**。
///
/// 为什么必须这么狠：对端说"不行"的时候，重试不是努力，是自杀 ——
/// 每试一次就换一个新码、把对方的限流器再推一格，用户看到的是一个永远好不了、
/// 还会自己冒码的配对（真机 2026-11-29 15:50 就是这样：15 秒内 8 个码，全部 PE 7）。
/// 而"用户点取消"根本不是失败，是**决定**：失败可以重试，决定不能重试。
/// 所以这里存住那句话，后续连接**直接照原样返回**，一个字节都不发（不会产生新码）。
/// 只有用户的下一次主动发起（点「配对手机…」/ `--pair`）或重开进程才解开。
///
/// 用 **thread_local** 而不是全局：一条连接/一个引擎线程自己重连才需要它，
/// 跨线程反而会误伤（测试并行跑时，一条用例叫停会让别的用例一起被挡在门外）。
thread_local! {
    static PAIRING_STOPPED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 本轮配对是不是已经被叫停（失败或用户取消）。返回当时那句给人看的话。
pub fn pairing_stopped_message() -> Option<String> {
    PAIRING_STOPPED.with(|g| g.borrow().clone())
}

fn note_pairing_stopped(text: &str) {
    PAIRING_STOPPED.with(|g| *g.borrow_mut() = Some(text.to_string()));
}

/// 用户主动发起配对时解开（点「配对手机…」或 `--pair`）。
pub fn clear_pairing_stopped() {
    PAIRING_STOPPED.with(|g| *g.borrow_mut() = None);
}

/// 登记"下一条控制连接允许人工配对（180s）"。
pub fn request_pairing() {
    // 用户主动发起：解开上一轮的"停"闩（否则点一次失败之后这个按钮就永远失效了）
    clear_pairing_stopped();
    PAIR_REQUEST.store(true, Ordering::SeqCst);
}

fn take_pairing_request() -> bool {
    PAIR_REQUEST.swap(false, Ordering::SeqCst)
}

/// 本次运行是不是「每次连接都当首次配对来走」（CLI `--pair`，将来也是 GUI 的「配对手机」）。
///
/// 为什么必须有这个**粘住**的开关，而不是只用上面那个一次性请求：
/// `gate()` 是「取一次就清」的语义（`swap(false)`），而引擎每 ~20 秒重试一次连接。
/// 一次性的话，第一次尝试失败之后（用户还没来得及在手机上点确认，或者手一抖超时）
/// 就再也回不到配对模式 —— 用户看到的现象是「手机一直在转，电脑这边再也没试过」,
/// 而他能做的只有重启程序。所以「本次运行要不要配对」必须粘到进程结束。
///
/// 与一次性请求的关系：两者都能把 mode 抬到 `RequestPairing`，但
/// `request_pairing()` 给「用户点了一下」用（一次一句话），这个给「这次运行就是要配对」用。
static PAIR_MODE: AtomicBool = AtomicBool::new(false);

/// 打开/关闭「本次运行都按配对模式连接」。CLI `--pair` 用它。
pub fn set_pairing_mode(on: bool) {
    if on {
        clear_pairing_stopped();
    }
    PAIR_MODE.store(on, Ordering::SeqCst);
}

/// 当前是否处于「本次运行都按配对模式连接」。
pub fn pairing_mode() -> bool {
    PAIR_MODE.load(Ordering::SeqCst)
}

/// 本程序所在目录。
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 配置文件路径（和 `crate::config` 用的是同一个）。
pub fn config_path() -> PathBuf {
    crate::config::config_path(&exe_dir())
}

/// 配对数据目录。
pub fn pairing_dir() -> PathBuf {
    exe_dir().join(PAIRING_DIR)
}

/// 这条控制连接该怎么处理配对。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    /// 总开关（`Config::secure_pairing`）。
    pub enabled: bool,
    /// 认证还是配对（决定 2s / 180s）。
    pub mode: Mode,
}

impl Gate {
    /// 关着（3.7.1 的老行为）。
    pub const OFF: Gate = Gate {
        enabled: false,
        mode: Mode::ConnectOnly,
    };

    /// 从配置映射；默认只做认证（自动重连最常见，也最不该等 180s）。
    pub fn from_config(cfg: &crate::config::Config) -> Gate {
        Gate {
            enabled: cfg.secure_pairing,
            mode: Mode::ConnectOnly,
        }
    }
}

/// 「这台设备没配对过」这句话。
///
/// 与 pairing_required_message 是**两种不同的原因**，必须分开说：
///   * 本端闸门关着（默认 = 没开 secure_pairing、也没点「配对手机」）→ 那句教用户
///     "加 --pair 或关掉手机开关"；
///   * 本端闸门开着、但这台设备不在信任表里 → 这句，教用户点界面上的「配对手机…」。
/// 两种情况混成一句，会出现"用户明明开着配对，却被教去关手机的开关"。
pub fn unpaired_device_message() -> String {
    "这台设备还没配对。请在电脑端设置里点「配对手机…」完成一次配对（手机需点确认）".to_string()
}

/// 读一次配置决定这次连接要不要配对。
///
/// 不缓存：用户可能在界面上刚打开开关，下一次连接就该生效。配置文件很小，
/// 而控制连接是"用户点一下才发生一次"的动作，读盘的代价可以忽略。
pub fn gate() -> Gate {
    // 进程内强制开关（测试、以及将来 CLI 的 --pair）优先于配置文件。
    let forced = super::enabled();
    let mut gate = if forced {
        Gate {
            enabled: true,
            mode: Mode::ConnectOnly,
        }
    } else {
        Gate::from_config(&crate::config::Config::load(&config_path()))
    };
    // 先看粘住的模式，再消费一次性请求：短路的顺序不能反 —— 开关关着的时候
    // 一次性的 `--pair` 请求不该被悄悄吃掉（下次开开关才发现「请求不见了」）。
    if gate.enabled && (pairing_mode() || take_pairing_request()) {
        gate.mode = Mode::RequestPairing;
    }
    gate
}
/// session.rs 里要插的那一句（S1 缝隙）。
///
/// `restore` 是 session 自己的握手预算（HANDSHAKE_TIMEOUT，15s）：握手成功之后必须还给它，
/// 否则后面读限速帧/网卡清单就会用 2s 甚至 180s 的预算 —— 一个"看起来偶尔超时"的怪毛病。
///
/// **返回值是「这次连接要不要加密」的唯一依据**：
///   * `Some(keys)` = 握手成功。调用方必须把 reader/writer 换成 `CtlReader`/`CtlWriter`，
///     并把 keys 存进会话（传输通道的 HFXT 绑定也要用它）；
///   * `None` = 开关关着，或对端版本不支持 PAIR。这时**一个字节都不许多**，调用方保持
///     明文，整条会话与 3.7.1 逐字节一致。
///
/// 为什么把 keys 从这里返回、而不是让 session 自己再算一遍：密钥树只该有**一个**来源。
/// 让调用方另走一道路由，等于把「同一次握手算出两棵树」的机会摆在代码里。
pub fn intercept_control_handshake<H: Handshaker>(
    io: &mut H,
    peer_version: i32,
    restore: Duration,
) -> io::Result<Option<DerivedKeys>> {
    intercept_at(io, gate(), peer_version, restore, &pairing_dir())
}

fn intercept_at<H: Handshaker>(
    io: &mut H,
    gate: Gate,
    peer_version: i32,
    restore: Duration,
    dir: &Path,
) -> io::Result<Option<DerivedKeys>> {
    // 每个连接只可能走到这里一次，所以这一行是「这次序号到底有没有走配对」的唯一凭据。
    // 用 debug：开关关着时自动重连每 20 秒一次，info 会把日志刷满。
    crate::log::debug(&format!(
        "配对门禁：enabled={} mode={:?} 对端版本={}（需 ≥{}）",
        gate.enabled, gate.mode, peer_version, PAIR_MIN_VERSION
    ));

    // ---- 纪律 1：开关关 = 一字不差 ----
    // 这里必须**立刻**返回：不 create_dir、不读身份/信任表、不改超时、不写一个字节。
    // 3.7.1 的字节流不允许因为"多了个功能"而多出任何东西。
    if !gate.enabled {
        return Ok(None);
    }
    // ---- 纪律 2：这一轮已经叫停，就不再发第二个字节 ----
    // 必须在读身份/信任表之前、更要在算码之前返回：用户点了取消（或对端刚说过"不行"）之后
    // 自动重连还会来敲门，这里直接原样回那句话 —— 不发帧、不算码、不惊动对端。
    if let Some(text) = pairing_stopped_message() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, text));
    }
    // ---- 能力门禁：版本说了算，开关不算 ----
    //
    // 对端不认识 PAIR 时，"发一帧试试"会直接把它毁掉（它会把这 4 字节当限速值）。
    // 所以这里只看版本，不看开关、也不看是否已配对：老对端一律按明文老协议走。
    if !peer_supports_pairing(peer_version) {
        crate::log::info(&format!(
            "对端协议 {}，不支持配对（需 {} 以上），本次按明文连接",
            peer_version, PAIR_MIN_VERSION
        ));
        return Ok(None);
    }
    match run(io, gate, restore, dir) {
        // 握手成功 = 这次连接从下一条消息起必须走记录层。keys 交给调用方，
        // 这里不持有：本函数返回之后它就不该再有任何"忘记关掉加密"的机会。
        Ok(keys) => Ok(Some(keys)),
        Err(err) => {
            // **必须**把变体打出来。以前这里只把错误折成 io::Error 往上抛，
            // 真机上用户看到的是 "failed to fill whole buffer" —— 那句话等于没说：
            // 分不清是「对方不回」「签名不对」还是「码不一致」。
            crate::log::info(&format!(
                "配对失败：{:?}（错误码 {}）—— {}",
                err,
                err.code(),
                err.msg_zh()
            ));
            Err(to_io_error(err))
        }
    }
}

fn run<H: Handshaker>(
    io: &mut H,
    gate: Gate,
    restore: Duration,
    dir: &Path,
) -> PairResult<DerivedKeys> {
    let (identity, mut trust) = load_state(dir)?;
    let rng = SystemRandom::new();
    // 生产值：auth_reply/auth_confirm 2s、pair_pending 180s、abort_drain 500ms。
    // 两种 Mode 用的是同一份 Timeouts，区别在握手内部走哪一档（见 handshake::run）。
    let timeouts = Timeouts::default();
    // 首次配对时 pc_handshake 会回调这里（在第一对 CONFIRM 之前、进 180s 等待之前）：
    // 日志留一份，再交给 CLI/GUI 显示。
    let on_sas = |code: &str| {
        report_sas(code);
    };
    let done = handshake::pc_handshake(
        io,
        &identity,
        &trust,
        gate.mode,
        &timeouts,
        &rng,
        Some(&on_sas),
    )?;
    // 握手成功 -> 把预算还给 session 后续的字节（纪律 2 的另一半）。
    io.set_rw_timeout(restore).map_err(PairError::from)?;
    persist(io, &mut trust, &done)?;
    crate::log::info(&format!("安全配对：{}", done.summary()));
    // 信任表写成功之后才把密钥交出去：存不下来 = 这次配对作废（persist 里已经 ABORT），
    // 不能出现「手机上记着已配对、电脑却什么都没留下」的半边状态。
    Ok(done.keys)
}

/// 写信任表。**只有首次配对才加设备**，已配对的只更新 last_seen。
fn persist<H: Handshaker>(
    io: &mut H,
    trust: &mut TrustStore,
    done: &Established,
) -> PairResult<()> {
    let now = unix_now();
    if done.newly_paired {
        trust.add(done.peer_fingerprint, &done.peer_name, now);
    } else {
        trust.touch(&done.peer_fingerprint, now);
    }
    if let Err(err) = trust.save() {
        // 握手已经成功、才发现存不下来（目录只读、磁盘满）：必须让手机知道"这次作废"。
        // 否则它记着"已配对"，我们下次照样拒它 —— 用户看到的是"配完又连不上"，
        // 而且会反复重试。这是**新增的错误路径**，按纪律 3 一样 ABORT + 礼让。
        let _ = io.set_rw_timeout(Timeouts::default().abort_drain);
        let _ = io.write_all(&message::encode_abort(PairError::Io));
        let _ = io.flush();
        io.drain_before_close();
        return Err(err);
    }
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_state(dir: &Path) -> PairResult<(Identity, TrustStore)> {
    fs::create_dir_all(dir).map_err(|_| PairError::Io)?;
    let identity_file = dir.join(IDENTITY_FILE);
    let identity = if identity_file.exists() {
        identity::load(&identity_file)?
    } else {
        // 第一次开功能：现生一把身份密钥并落盘。身份丢了 = 手机上那条信任记录全作废，
        // 所以这里存不下来就直接失败，而不是"先用临时的凑合连上"。
        let (generated, pkcs8) = Identity::generate(&SystemRandom::new())?;
        identity::save(&identity_file, &pkcs8)?;
        generated
    };
    let trust = TrustStore::load(&dir.join(TRUST_FILE));
    Ok((identity, trust))
}

/// 把配对错误翻译成 io::Error（session 的调用点只认识 io::Result）。
///
/// 错误种类要**分得开**：上层据此决定"要不要自动重试"。
/// 未配对/被吊销/用户拒绝 = PermissionDenied —— 重试一万次也不会变，
/// 必须让引擎停下来问用户；超时 = TimedOut（可以重试）；其余 = InvalidData（协议层问题）。
fn to_io_error(err: PairError) -> io::Error {
    let kind = match err {
        PairError::Timeout => io::ErrorKind::TimedOut,
        PairError::UnknownDevice
        | PairError::Revoked
        | PairError::UserDeclined
        | PairError::TooManyAttempts
        | PairError::SasMismatch => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::InvalidData,
    };
    // 四种原因的文案必须分得开（用户照着做的动作完全不同）：
    //   * 未配对（UnknownDevice）→ 教他点电脑端的「配对手机…」；
    //   * 用户取消（UserDeclined）→ 说"已取消"，不要说"配对失败"（那是他自己点的）；
    //   * 被移出信任表（Revoked）→ 重新配对；
    //   * 其余 → 保留原来的技术描述，方便查日志。
    let text = match err {
        PairError::UnknownDevice => {
            format!("{}（本机信任表里没有这台设备，PE {}）", unpaired_device_message(), err.code())
        }
        PairError::UserDeclined => format!(
            "已取消配对：{}（已通知手机端，PE {}）",
            err.msg_zh(),
            err.code()
        ),
        _ => format!("安全配对未通过：{}（PE {}）", err.msg_zh(), err.code()),
    };
    // 配对类失败 / 用户取消：存住这句话，让后续自动重连不再发起新的配对
    // （PE 1 未配对、PE 2 用户拒绝、PE 4 未知设备、PE 7 试太多次 —— 都是"再试也一样"）。
    if kind == io::ErrorKind::PermissionDenied {
        note_pairing_stopped(&text);
    }
    io::Error::new(kind, text)
}

/// 这句是不是「本机开着配对、但这台设备没配过」。
pub fn is_unpaired_device(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied && err.to_string().starts_with("这台设备还没配对")
}

/// 这句是不是「用户在本机点了取消」（不是失败，别报成失败）。
pub fn is_user_cancelled(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied && err.to_string().starts_with("已取消配对")
}

/// 这条错误有没有自带的、给用户看的动作句（有就原样显示，别套模板）。
pub fn has_actionable_message(err: &io::Error) -> bool {
    is_pairing_required(err) || is_unpaired_device(err) || is_user_cancelled(err)
}

/// 「对端要求配对、本端没开」这条死路给用户看的话。
///
/// 为什么值得专门写一句：闸门关着时本端**一个字节都不写**（见 `intercept_at` 的纪律 1），
/// 但 319 的手机一旦开了配对开关，就会**等着**电脑发 `PAIR_HELLO`；它把随后收到的普通
/// 控制帧当成配对消息解析（`PairWire.read tag=0` 不识别）→ 判握手失败 → 关连接。
/// 电脑这边只看到「第一帧就断」，以前一路折成 `failed to fill whole buffer` ——
/// 那句话等于没说：用户不知道是自己手机上开了开关。
///
/// 判定依据（三条同时成立，缺一不可）：
///   1. 本端闸门关着（没开 `secure_pairing`、也没传 `--pair`）；
///   2. 对端版本 ≥ `PAIR_MIN_VERSION`（它**有能力**要求配对）；
///   3. 版本交换之后**第一帧**就断（EOF / RST / 写失败）—— 还没进入任何应用层交换。
///
/// 这三条只是「很可能」，不是协议保证（协议里没有"我需要配对"这种帧），所以
/// 文案末尾留了一句兜底：真出现误判，用户把日志发回来我们才知道。
pub fn pairing_required_message(peer_version: i32) -> String {
    format!(
        "该设备已开启「配对与加密」，本端未开启配对，连接被拒绝。\
         请在电脑端加 --pair 完成一次配对（手机需点确认），\
         或关闭手机的「配对与加密（实验）」开关。\
         （判定依据：对端协议 {} 支持配对，但在版本交换后立刻关闭了连接；\
         若手机端其实没开这个开关，请把这条日志发给我们）",
        peer_version
    )
}

/// 这条 io 错误是不是上面那句「对端要求配对」。
///
/// 引擎用它区分两种 `PermissionDenied`：**对端要求配对**（文案已经是给用户看的了，
/// 直接原样显示）和 **PE 拒绝**（技术文案，界面要换成更好懂的一句）。
pub fn is_pairing_required(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        && err.to_string().starts_with("该设备已开启「配对与加密」")
}

/// 把「版本交换后第一帧就断」翻译成 `PermissionDenied`（若三条判据成立）。
///
/// 不成立时**原样返回**：绝不能把普通的网络抖动说成"你手机开了配对"。
pub fn map_first_frame_error(err: io::Error, pairing_off: bool, peer_version: i32) -> io::Error {
    use io::ErrorKind;
    let looks_like_close = matches!(
        err.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
    );
    if !pairing_off || peer_version < PAIR_MIN_VERSION || !looks_like_close {
        return err;
    }
    io::Error::new(
        ErrorKind::PermissionDenied,
        pairing_required_message(peer_version),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    /// 只记录、不连接的假 socket：证明"开关关时一个字节都不写、一个超时都不改"。
    #[derive(Default)]
    struct Recorder {
        written: Vec<u8>,
        timeouts: Vec<Duration>,
        drained: bool,
    }

    impl Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Recorder {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }

    impl Handshaker for Recorder {
        fn set_rw_timeout(&mut self, timeout: Duration) -> io::Result<()> {
            self.timeouts.push(timeout);
            Ok(())
        }
        // 假 socket 永远"没有数据"：用 WouldBlock 而不是 Ok(0)，
        // 否则会被当成对端关闭（这个假 socket 不该走到等 CONFIRM 那一步）。
        fn peek(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::WouldBlock, "recorder"))
        }
        fn drain_before_close(&mut self) {
            self.drained = true;
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hfx-wire-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    // ---- 纪律 1：开关关 = 一字不差 ----

    /// 开关关着时必须"什么都没发生"：0 字节、0 次超时改动、0 次礼让。
    ///
    /// 这条就是"3.7.1 逐字节一致"在**接线层**的钉子：本函数不碰 socket，
    /// session 自己那些帧（HFXC/版本/限速/网卡清单）自然一个字节都不变。
    #[test]
    fn off_switch_touches_nothing() {
        let mut io = Recorder::default();
        intercept_at(&mut io, Gate::OFF, PAIR_MIN_VERSION, Duration::from_secs(15), &temp_dir("off"))
            .unwrap();
        assert!(io.written.is_empty(), "开关关时写了字节：{:?}", io.written);
        assert!(io.timeouts.is_empty(), "开关关时改了超时：{:?}", io.timeouts);
        assert!(!io.drained, "开关关时不该有关连接的动作");
    }

    /// 配置映射：默认关；开了才开；默认模式是"只认证"（自动重连不该等 180s）。
    #[test]
    fn gate_follows_config_and_defaults_to_auth() {
        let mut cfg = crate::config::Config::default();
        cfg.secure_pairing = false;
        assert_eq!(Gate::from_config(&cfg), Gate::OFF);
        cfg.secure_pairing = true;
        let gate = Gate::from_config(&cfg);
        assert!(gate.enabled);
        assert_eq!(gate.mode, Mode::ConnectOnly, "默认必须是认证，不是 180s 的配对");
    }

    /// "配对一次"是一次性口令：置上 -> 下一条连接可配对 -> 再下一条自动回到认证。
    #[test]
    fn pairing_request_is_one_shot() {
        request_pairing();
        assert!(take_pairing_request(), "登记之后第一条连接必须拿到配对模式");
        assert!(!take_pairing_request(), "第二条必须回到认证（否则每次重连都想弹窗）");
    }

    // ---- 纪律 2/3：开关打开时只多出 PAIR 帧，且失败要如实告知 ----

    /// 手机侧：正常的已配对设备（认证路径）。
    /// 返回它收到的**全部字节**，测试用它数"电脑到底插了几帧"。
    fn phone_auth(
        listener: TcpListener,
        phone: Identity,
        tail: Option<Duration>,
    ) -> thread::JoinHandle<(Vec<u8>, Option<PairError>)> {
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut recorded = RecordingStream {
                inner: sock.try_clone().unwrap(),
                received: &mut received,
            };
            let rng = SystemRandom::new();
            let hello = match message::read_message(&mut recorded) {
                Ok(super::super::message::Incoming::Hello(raw)) => raw,
                Ok(super::super::message::Incoming::Abort(code)) => {
                    return (received, Some(PairError::from_code(code)));
                }
                _ => return (received, None),
            };
            let (eph_private, eph_public) = super::super::ecdh::generate(&rng).unwrap();
            let reply = super::super::message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone.public(),
                nonce: [0x5au8; super::super::message::NONCE_LEN],
                name: "Pixel-Wire".to_string(),
                err: super::super::message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = super::super::ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = super::super::kdf::transcript(&hello.body, &reply.body().unwrap());
            let _ = super::super::kdf::derive(&z, &transcript).unwrap();
            let sig = phone.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &super::super::message::Confirm {
                    sig,
                    err: super::super::message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            // 电脑那张 CONFIRM；如果它选择了拒绝，这里读到的就是 ABORT。
            let mut abort = None;
            // 用 recorded 读：电脑那张 CONFIRM 也算"它插进来的帧"，要一起数。
            if let Ok(super::super::message::Incoming::Abort(code)) =
                message::read_message(&mut recorded)
            {
                abort = Some(PairError::from_code(code));
            }
            if let Some(delay) = tail {
                // 模拟"对端握着连接、过一会儿才说话"：用来验证握手没把预算留在 socket 上。
                thread::sleep(delay);
                let _ = sock.write_all(&[0x7fu8]);
                let _ = sock.flush();
                // 等电脑读完再关，否则它读到的是 EOF 而不是那个字节。
                thread::sleep(Duration::from_millis(300));
            }
            (received, abort)
        })
    }

    /// 把读到的字节顺手记下来（数帧用）。
    struct RecordingStream<'a> {
        inner: TcpStream,
        received: &'a mut Vec<u8>,
    }

    impl Read for RecordingStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.received.extend_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    impl Write for RecordingStream<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }
    /// 已配对设备：开关打开后，电脑在 S1 里**只**插入 HELLO + CONFIRM 两帧，
    /// 握手成功后把预算还给 session（不是留着 2s，更不是 180s）。
    #[test]
    fn on_switch_inserts_two_frames_and_restores_budget() {
        let dir = temp_dir("on");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();

        // 先把它"配"上（认证路径，不涉及人工确认）。
        let phone_fp = *phone.fingerprint();
        let mut trust = TrustStore::empty().with_path(dir.join(TRUST_FILE));
        trust.add(phone_fp, "Pixel-Wire", 1);
        trust.save().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_auth(listener, phone, Some(Duration::from_millis(150)));

        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let gate = Gate {
            enabled: true,
            mode: Mode::ConnectOnly,
        };
        // restore 故意给 50ms：下面用"150ms 后才到的字节读不到"来证明它真的生效了。
        intercept_at(&mut sock, gate, PAIR_MIN_VERSION, Duration::from_millis(50), &dir).unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(50))).unwrap();

        // 立刻读：手机还在睡（150ms 后才发），50ms 的预算必须把它读成超时。
        // 如果握手把 2s 的预算留在 socket 上，这一句会等到 150ms 之后**成功**返回 —— 那就红了。
        let mut one = [0u8; 1];
        let err = sock.read_exact(&mut one).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "握手后的读超时不是 session 的预算：{:?}",
            err.kind()
        );

        // 超时之后连接还得是好的：等到手机那一个字节到了，必须能读出来。
        thread::sleep(Duration::from_millis(250));
        sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut late = [0u8; 1];
        sock.read_exact(&mut late).unwrap();
        assert_eq!(late[0], 0x7f, "握手之后连接不通了");

        let (received, abort) = handle.join().unwrap();
        assert!(abort.is_none(), "手机侧收到了 ABORT：{:?}", abort);

        // 数帧：必须正好是 HELLO + CONFIRM，后面没有多余字节（"一字不差"的另一半）。
        let mut cursor = io::Cursor::new(received.as_slice());
        match message::read_message(&mut cursor).unwrap() {
            super::super::message::Incoming::Hello(raw) => {
                assert_eq!(
                    raw.value.flags, 0,
                    "认证路径的 HELLO 不该带 FLAG_REQUEST_PAIRING"
                );
            }
            other => panic!("第一帧不是 HELLO：{:?}", other),
        }
        match message::read_message(&mut cursor).unwrap() {
            super::super::message::Incoming::Confirm(_) => {}
            other => panic!("第二帧不是 CONFIRM：{:?}", other),
        }
        assert_eq!(
            cursor.position() as usize,
            received.len(),
            "握手之后还有多余字节：{} vs {}",
            cursor.position(),
            received.len()
        );

        // 信任表被 touch 过（last_seen，不是新增）。
        let saved = TrustStore::load(&dir.join(TRUST_FILE));
        assert_eq!(saved.len(), 1, "认证路径不该新增设备");
        assert!(saved.is_trusted(&phone_fp));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 未配对设备 + 认证模式（自动重连的样子）：必须拒，且**要让手机知道原因**。
    #[test]
    fn unknown_device_is_refused_with_reason() {
        let dir = temp_dir("unknown");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_auth(listener, phone, None);

        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut sock,
            Gate {
                enabled: true,
                mode: Mode::ConnectOnly,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(15),
            &dir,
        )
        .unwrap_err();
        // 上层据此**停止重试**（重试一万次也不会变），所以必须是 PermissionDenied。
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{}", err);

        let (_received, abort) = handle.join().unwrap();
        assert_eq!(
            abort,
            Some(PairError::UnknownDevice),
            "对端没被告知拒绝原因 —— 它会按断线 3 秒重连（L21）"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 第二次启动：身份和信任表从盘上读回来，不再重新生成（否则手机上的记录全废）。
    #[test]
    fn identity_and_trust_persist_across_restarts() {
        let dir = temp_dir("persist");
        let (identity1, trust1) = load_state(&dir).unwrap();
        assert!(trust1.is_empty());
        let fp1 = *identity1.fingerprint();
        let (identity2, _) = load_state(&dir).unwrap();
        assert_eq!(
            identity2.fingerprint(),
            &fp1,
            "第二次启动换了身份：手机上的配对记录全部作废"
        );
        // 文件权限之外的可见事实：两个文件名都在约定的位置。
        assert!(dir.join(IDENTITY_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }
    // ---- 能力门禁：版本说了算，开关不算 ----

    /// 对端 309（3.7.1）：**即使开关打开、即使已配对**，也必须一个 PAIR 字节都不发。
    ///
    /// 这条钉的是一个"必然发生"的故障，不是理论风险：PAIR 帧插在"版本之后、限速帧之前"，
    /// 而 307/309 的手机在同一个位置读 i32 限速值 —— 它会把 PAIR_HELLO 的头 4 字节当限速值，
    /// 后续整条连接的语义全歪，而且两边都不报错。
    #[test]
    fn old_peer_never_gets_pair_frames() {
        let dir = temp_dir("old-peer");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        // 先把它配进信任表：确保挡住它的是**版本**，不是"设备不认识"。
        let mut trust = TrustStore::empty().with_path(dir.join(TRUST_FILE));
        trust.add(*phone.fingerprint(), "Pixel-309", 1);
        trust.save().unwrap();

        let mut io = Recorder::default();
        intercept_at(
            &mut io,
            Gate {
                enabled: true,
                mode: Mode::ConnectOnly,
            },
            // 这里**必须**是字面量 309（3.7.1 的真实版本），不能用 `VERSION_CODE`：
            // 本版已经是 319，拿它当"老对端"等于自己测自己，门禁根本没被考到。
            309,
            Duration::from_secs(15),
            &dir,
        )
        .unwrap();
        assert!(io.written.is_empty(), "对端 309 收到了 PAIR 字节：{:?}", io.written);
        assert!(io.timeouts.is_empty(), "对端 309 的超时被改了：{:?}", io.timeouts);
        assert!(!io.drained, "对端 309 不该有关连接的动作");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--pair` 必须**粘住**，而一次性的 `request_pairing()` 只能生效一次。
    ///
    /// 这条钉的是今天真机上暴露的那个坑：引擎每 ~20 秒重试一次连接。一次性开关在
    /// 第一次失败之后（用户还没来得及在手机上点确认、或者超时）就没了，于是后面每一次
    /// 重试都是 ConnectOnly —— 陌生设备一律 UnknownDevice，用户看到的是「手机一直在转，
    /// 电脑这边再也没试过」，除了重启程序没有别的出路。
    #[test]
    fn pairing_mode_is_sticky_while_the_request_is_one_shot() {
        /// 用例结束（含 panic）就把两个开关都还原：它们是进程级状态，min 到了会污染
        /// 同一线程上后面的用例。
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_pairing_mode(false);
                take_pairing_request();
                crate::pairing::set_enabled_for_test(false);
            }
        }
        let _restore = Restore;
        // 这个用例改的是**进程级**的开关，必须和别人串行：并行跑的会话用例里有一条
        // 专门验证「陌生设备被拒」，要是这边正好把粘住的配对模式打开，那边就会红。
        let _serial = crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::pairing::set_enabled_for_test(true);

        // ---- ① 一次性：取一次就清 ----
        set_pairing_mode(false);
        request_pairing();
        assert_eq!(gate().mode, Mode::RequestPairing, "刚请求过一次，应当是配对模式");
        assert_eq!(gate().mode, Mode::ConnectOnly, "一次性请求应当被消费掉");

        // ---- ② 粘住：连着问几次都还是配对模式 ----
        set_pairing_mode(true);
        for attempt in 0..3 {
            let g = gate();
            assert!(g.enabled, "第 {} 次：开关必须是开的", attempt + 1);
            assert_eq!(
                g.mode,
                Mode::RequestPairing,
                "第 {} 次：`--pair` 必须粘到进程结束，不能取一次就清",
                attempt + 1
            );
        }
        set_pairing_mode(false);
        assert_eq!(gate().mode, Mode::ConnectOnly, "关掉之后必须立刻回到只认证");

        // ---- ③ 总闸关着时，粘住的配对模式也不许凭空打开加密 ----
        crate::pairing::set_enabled_for_test(false);
        set_pairing_mode(true);
        let g = gate();
        assert!(!g.enabled, "总开关关着，`--pair` 不许绕过它");
        assert_eq!(g.mode, Mode::ConnectOnly);
    }

    /// 手机的"等待用户确认版"：回 REPLY、**不发 CONFIRM**（用户还在手机上比对 6 位数），
    /// 然后一直等电脑那边的消息 —— 应当收到 ABORT（码 3 = 用户拒绝）。
    fn phone_waiting_for_user(
        listener: TcpListener,
        phone: Identity,
    ) -> thread::JoinHandle<Option<PairError>> {
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut recorded = RecordingStream {
                inner: sock.try_clone().unwrap(),
                received: &mut received,
            };
            let rng = SystemRandom::new();
            let hello = match message::read_message(&mut recorded) {
                Ok(super::super::message::Incoming::Hello(raw)) => raw,
                _ => return None,
            };
            let (eph_private, eph_public) = super::super::ecdh::generate(&rng).unwrap();
            let reply = super::super::message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone.public(),
                nonce: [0x5au8; super::super::message::NONCE_LEN],
                name: "Pixel-Wire".to_string(),
                err: super::super::message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = super::super::ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = super::super::kdf::transcript(&hello.body, &reply.body().unwrap());
            let _ = super::super::kdf::derive(&z, &transcript).unwrap();
            // 用户还在看那 6 位数字：这里**不写** CONFIRM
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            match message::read_message(&mut recorded) {
                // 电脑先发它那张 CONFIRM，再等我们；取消之后应当收到 ABORT
                Ok(super::super::message::Incoming::Confirm(_)) => {
                    match message::read_message(&mut recorded) {
                        Ok(super::super::message::Incoming::Abort(code)) => {
                            Some(PairError::from_code(code))
                        }
                        _ => None,
                    }
                }
                Ok(super::super::message::Incoming::Abort(code)) => Some(PairError::from_code(code)),
                _ => None,
            }
        })
    }

    /// 验收（§4.3 第 3 条）：界面上「移除」之后，这台设备再连必须被拒，
    /// 而且说的是**能照着做的那句话**（点「配对手机…」），不是「未知设备（PE 1）」原文；
    /// 也不能是"本端没开配对"那句 —— 用户明明开着配对，不能被教去关手机的开关。
    #[test]
    fn removed_device_is_refused_with_a_pair_button_hint() {
        let dir = temp_dir("removed");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let fp = *phone.fingerprint();
        let mut trust = TrustStore::empty().with_path(dir.join(TRUST_FILE));
        trust.add(fp, "Pixel-Wire", 1);
        trust.save().unwrap();
        assert!(
            TrustStore::load(&dir.join(TRUST_FILE)).is_trusted(&fp),
            "配对成功后这台设备必须在信任表里"
        );

        // 用户在「已信任设备」里点了「移除」
        let mut trust = TrustStore::load(&dir.join(TRUST_FILE));
        assert!(trust.remove(&fp), "移除必须真的删掉这一条");
        trust.save().unwrap();
        assert!(TrustStore::load(&dir.join(TRUST_FILE)).devices().is_empty());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone_thread = phone_auth(listener, phone, None);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut io,
            Gate {
                enabled: true,
                mode: Mode::ConnectOnly,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(5),
            &dir,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{:?}", err);
        let text = err.to_string();
        assert!(!text.contains("未知设备（PE 1）"), "不该把技术原文丢给用户：{}", text);
        assert!(text.starts_with("这台设备还没配对"), "文案要教用户点按钮：{}", text);
        assert!(text.contains("配对手机"), "文案要教用户点按钮：{}", text);
        assert!(!text.starts_with("该设备已开启"), "开着配对却被教去关开关：{}", text);
        let _ = phone_thread.join();
    }

    /// 验收（§4.3 第 2 条）：用户在界面上点「取消」，必须
    ///   ① 秒级生效（不等到 180 秒预算用完）；② 真的给手机发 PAIR_ABORT（码 3），
    /// 否则手机端会一直停在"等待确认"，留下僵尸会话。
    #[test]
    fn cancelling_a_pending_pair_sends_abort_and_returns_at_once() {
        assert!(!pairing_mode());
        let dir = temp_dir("cancel");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone_thread = phone_waiting_for_user(listener, phone);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // 600ms 之后模拟用户点界面上的「取消」
        let clicker = thread::spawn(|| {
            thread::sleep(Duration::from_millis(600));
            request_abort();
        });
        let started = std::time::Instant::now();
        let err = intercept_at(
            &mut io,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        clicker.join().unwrap();
        assert!(
            err.to_string().starts_with("已取消配对"),
            "用户自己点的取消不该被报成失败：{}",
            err.to_string()
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "点了取消必须秒级生效，实际 {:?}",
            elapsed
        );
        assert_eq!(
            phone_thread.join().unwrap(),
            Some(PairError::UserDeclined),
            "手机端必须收到 ABORT（码 3 用户拒绝）"
        );
    }

    /// 真机 2026-11-29 15:50 的复现：对端连续回"不行"时，引擎**每秒**发一次新码，
    /// 平板限流器永远等不到复位，用户看到一个永远好不了、还会自己冒码的配对。
    ///
    /// 这条用例钉住两件事：① 配对类失败之后**不再发第二次**（一个字节都不发、不出第二个码）；
    /// ② 「用户点取消」同样叫停 —— 决定不能重试。
    #[test]
    fn pairing_failures_and_user_cancel_never_retry_on_their_own() {
        clear_pairing_stopped();
        let dir = temp_dir("stop-latch");

        // ---- ① 对端回「试太多次」（PE 7）/「没配过」（PE 4）：都算配对类失败 ----
        for err in [PairError::TooManyAttempts, PairError::UnknownDevice] {
            clear_pairing_stopped();
            let e = super::to_io_error(err);
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{:?}", e);
            let stopped = pairing_stopped_message().expect("配对类失败必须叫停本轮");
            assert_eq!(stopped, e.to_string());

            // 再连一次：应在算码之前就被挡回去（手机侧一个字节都收不到）
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let watcher = thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
                let mut buf = [0u8; 64];
                let n = sock.read(&mut buf).unwrap_or(0);
                n
            });
            let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let again = intercept_at(
                &mut io,
                Gate {
                    enabled: true,
                    mode: Mode::RequestPairing,
                },
                PAIR_MIN_VERSION,
                Duration::from_secs(5),
                &dir,
            )
            .unwrap_err();
            assert_eq!(again.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(again.to_string(), stopped, "第二次数落要把原话还回去");
            assert_eq!(watcher.join().unwrap(), 0, "叫停之后不许再发一个字节（不许产生第二个码）");
        }

        // ---- ② 用户点取消：同样是叫停，不是"失败重试" ----
        clear_pairing_stopped();
        let e = super::to_io_error(PairError::UserDeclined);
        assert!(e.to_string().starts_with("已取消配对"), "{}", e);
        assert!(
            pairing_stopped_message().unwrap().starts_with("已取消配对"),
            "用户取消之后必须安静下来，不许再自动配"
        );

        // ---- ③ 用户下一次主动发起才解开 ----
        request_pairing();
        assert!(pairing_stopped_message().is_none(), "点「配对手机…」之后要能重新开始");
        let _ = take_pairing_request();
        clear_pairing_stopped();
    }

    /// 门禁的边界：318 不算、319 才算。差一位会让"升版本"变成赌运气。
    #[test]
    fn capability_boundary_is_four_nineteen() {
        assert!(!peer_supports_pairing(307));
        assert!(!peer_supports_pairing(309));
        assert!(!peer_supports_pairing(318));
        assert!(peer_supports_pairing(319));
        assert!(peer_supports_pairing(400));
        assert_eq!(PAIR_MIN_VERSION, 319);
    }
}
