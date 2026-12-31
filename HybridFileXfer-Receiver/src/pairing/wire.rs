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
//! 2. **认证压在 S1 内（2s 级），配对走旁路（pair_pending）**：认证是自动重连的必经之路，
//!    预算一旦错用成 pair_pending，现在"连不上"就会变成"卡一分多钟才报错"。
//!    这里显式把两种 Mode 的预算分开传入，测试里也各钉了一条。
//! 3. **每条失败路径都要 ABORT + 礼让**（LESSONS L21）：新加的错误路径最容易漏
//!    `drain_before_close`，而漏了就会让"我拒绝了你"变成"连接被重置"，
//!    手机会按断线 3 秒重连、两台设备反复连反复断。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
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
/// 为什么是"推"而不是"拉"：配对码只在首次配对的那 65 秒里有用（见
/// `handshake::SasObserver`），而 CLI/GUI 在这段时间里正好**在等** `connect` 返回。
/// 它们没法"轮询一个还没返回的结果"，所以必须由握手路径主动交出去。
/// 回调的第二个参数是**设备名**：界面上只有一颗「取消」，它必须知道这串码是哪台设备的，
/// 否则用户在 A 上点取消会连 B 一起取消（2026-12-03 的跨设备误伤就是这么来的）。
static SAS_REPORTER: Mutex<Option<Arc<dyn Fn(&str, &str) + Send + Sync>>> = Mutex::new(None);

/// 注册配对码出口（`None` = 注销）。可以不注册：不注册时配对码只进日志。
pub fn set_sas_reporter(reporter: Option<Arc<dyn Fn(&str, &str) + Send + Sync>>) {
    match SAS_REPORTER.lock() {
        Ok(mut slot) => *slot = reporter,
        // 锁中毒 = 别的线程在上报时 panic 了。配对码不能因为这件事丢掉，
        // 所以直接换掉内容继续用（这里没有"半个写入"的风险）。
        Err(poisoned) => *poisoned.into_inner() = reporter,
    }
}

fn report_sas(device: &str, code: &str) {
    let reporter = match SAS_REPORTER.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if let Some(reporter) = reporter {
        // 回调里出 panic 不该把整条配对搞死：撞坏了就只丢这一次显示，日志里还有一份。
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reporter(device, code)));
    }
}

/// 用户在本机点了「取消」——**按设备记账**，不是一个进程级开关。
///
/// 只在**首次配对等待那 65 秒**里有意义：置位之后握手那边（pc_handshake 的
/// CONFIRM 轮询）会在 200ms 内看到，主动放弃并按既有失败路径发 PAIR_ABORT 给手机 ——
/// 手机端因此不会留下"一直停在等待确认"的僵尸会话。协议里本来就有 ABORT（码 3 = 用户拒绝），
/// 所以这条取消走的是**现成的**协议路径，没有新帧。
///
/// **为什么必须按设备分开**（2026-12-03 修）：进程级单值有两个方向的错 ——
/// 设备 B 开始连接时 `run()` 开头的清理会把用户在 A 上刚点的取消擦掉（取消丢失，A 继续等）；
/// 反过来 A 的取消也会打断 B 正在等的确认。两种失败形态都是「用户点了取消，系统当没听见」。
///
/// 取消谁，由界面决定：配对框上那 6 位码是**哪台设备**的，SAS 回调会把设备名一起带上来，
/// 界面据此只取消这一台 —— 不搞"取消全部正在配对的"，那等于替用户把另一台也取消了。
static ABORT_REQUEST: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn abort_set() -> std::sync::MutexGuard<'static, HashSet<String>> {
    // 锁中毒 = 持有期间 panic 过。取消这件事不能因此失效，直接取回内容继续用。
    ABORT_REQUEST.lock().unwrap_or_else(|e| e.into_inner())
}

/// 界面上的「取消」：请求放弃**这台设备**的本次配对。
pub fn request_abort_for(device: &str) {
    abort_set().insert(device.to_string());
}

/// 取走这台设备的一次取消请求（取一次就清，避免影响下一次连接）。
pub(crate) fn take_abort_request(device: &str) -> bool {
    abort_set().remove(device)
}

/// 清掉**这台设备**残留的取消请求（每次握手开始时调，别让上一次的取消把这一次打死）。
///
/// 只清自己：别的设备的取消是用户对那台设备的决定，没有替它撤回的道理。
pub(crate) fn clear_abort_request(device: &str) {
    abort_set().remove(device);
}

/// 「这台设备已经停过」的闩（key = 设备标识，见 `intercept_at` 的 `device`）。
/// 配对类失败（PE 1 / 2 / 4 / 7）或用户主动取消之后，**这台设备的**后续自动重连
/// 不再发起新的配对。
///
/// 为什么必须这么狠：对端说"不行"的时候，重试不是努力，是自杀 ——
/// 每试一次就换一个新码、把对方的限流器再推一格，用户看到的是一个永远好不了、
/// 还会自己冒码的配对（真机 2026-11-29 15:50 就是这样：15 秒内 8 个码，全部 PE 7）。
/// 而"用户点取消"根本不是失败，是**决定**：失败可以重试，决定不能重试。
/// 所以这里存住那句话，后续连接**直接照原样返回**，一个字节都不发（不会产生新码）。
/// 只有用户的下一次主动发起（点「配对手机…」/ `--pair`）或重开进程才解开。
///
/// **必须是进程级**，不能是 thread-local：真机 2026-11-29 16:17 证明自动重连是
/// **另起一个连接线程**，线程内那张"已停"的票在新线程里根本不存在 —— 于是用户点了取消，
/// 0.9 秒后又冒出一个新码 971085，平板屏幕又弹一个"还剩 45 秒"的新框。
/// 当初按"别误伤并行测试"选了 thread-local，是把测试的方便当成了正确性。
///
/// **必须按设备区分**，不能只有一个值：同一个真机现场，用户在平板上点了取消，
/// 手机 B 也就再也配不上了。用户对 A 做的决定，不许替 B 也做一遍。
///
/// 生命周期只由**用户主动发起**结束（见 `clear_pairing_stopped`），
/// 绝不按"重连次数/过了多久"自动解除 —— 那又是替用户做决定。
static PAIRING_STOPPED: LazyLock<Mutex<HashMap<String, StopInfo>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 一台设备被叫停时的存档。
#[derive(Clone, Debug)]
pub struct StopInfo {
    /// 当时给用户看的那句话。后续连接**原样**返回它：用户第一次就看到过这句话，
    /// 也已经在里面被告知该点哪儿，重新措辞只会让他以为出了新问题。
    pub message: String,
    /// 停下来的时刻。**只给日志/排障用**，绝不用来算 TTL（见上面那段"不许自动解开"）。
    pub stopped_at: SystemTime,
}

fn stopped_map() -> std::sync::MutexGuard<'static, HashMap<String, StopInfo>> {
    // 锁中毒 = 别的线程在持有期间 panic 了。叫停这件事不能因此失效
    // （失效 = 用户点了取消，自动重连却还在发新码），直接取回内容继续用。
    PAIRING_STOPPED.lock().unwrap_or_else(|e| e.into_inner())
}

/// 这台设备是不是已经被叫停（配对类失败或用户取消）。返回当时那句给人看的话。
pub fn pairing_stopped_message(device: &str) -> Option<String> {
    stopped_map().get(device).map(|info| info.message.clone())
}

fn note_pairing_stopped(device: &str, text: &str) {
    stopped_map().insert(
        device.to_string(),
        StopInfo {
            message: text.to_string(),
            stopped_at: SystemTime::now(),
        },
    );
}

/// 用户主动发起配对时解开（点「配对手机…」或 `--pair`）。
///
/// 解开**全部**设备：用户按这个按钮时还没挑设备（GUI 是先点「配对手机…」再等手机连上来），
/// 命令行 `--pair` 更是"这次运行就是要配对"。要只解开一台，得先知道是哪台，
/// 而那时连接还没建立 —— 满足不了"解除只能靠用户主动发起"这条，就没有别的入口。
pub fn clear_pairing_stopped() {
    stopped_map().clear();
    // 能走到这里的只有用户（界面「配对手机…」/ CLI `--pair`，见上面的文档）：
    // 顺手把序号推进一格，让引擎那边"这台别自己再连"的台账一起解开（见 `pairing_epoch`）。
    PAIRING_EPOCH.fetch_add(1, Ordering::SeqCst);
}

/// 用户**主动发起配对**的次数（单调递增，只加不减）。
///
/// 为什么需要它：引擎那边有一本"这台设备被拒过，就别再自己连"的台账
/// （`engine::BlockedDevices`），它必须知道"用户又发起了一次"。这本台账既不许自己解开
/// （那就变成替用户做主，和叫停闩同一条纪律），也不许永远不解（用户点了按钮就该再试）。
/// 一个只增计数是最小契约：引擎记下"我停手时的序号"，序号变了就是用户动过手。
static PAIRING_EPOCH: AtomicU64 = AtomicU64::new(0);

/// 用户主动发起过几次配对（见上面的 `PAIRING_EPOCH`）。
pub fn pairing_epoch() -> u64 {
    PAIRING_EPOCH.load(Ordering::SeqCst)
}

/// 版本交换**之前**的那道闸门：只判一件事 —— 这台设备是不是已经被叫停。
///
/// 为什么不能只靠 `intercept_at` 里那道（同一张表、同一句话）：那道在 S1 缝隙里，
/// 而 S1 **之前**还有两帧（HFXC + 版本）已经写出去了。真机 2026-11-29 09:01 的数：
/// 用户点了取消之后 10 秒里 `配对码` 是 0 条（要求达成），但每次重连仍然先发出那两个
/// 版本帧，对端每次都要走一遍"来了连接"的流程。要求是"一个字节都不发"，那就得在
/// **建连之后、写第一个字节之前**判掉 —— 对端地址那时就已经知道，不需要握手信息。
///
/// 开关关着时什么都不做：那时本来就没有配对，谈不上"别再发 PAIR"；
/// 老版本对端（319 之前）也是同样的道理，照常走明文。
///
/// # 这里只有「对端地址」，这是已知边界
///
/// 叫停表（`PAIRING_STOPPED`）与引擎那张 `engine::BlockedDevices` **故意不用同一个 key**：
/// 这道闸门跑在握手之前，手里除了 socket 对端地址什么都没有（没设备名、没指纹），
/// 按地址是唯一可选项；引擎那张跑在 `adb.forward` 之前，那时 adb 已经报出串号，按串号更稳。
/// 硬统一必然有一边要编一个假 key。
///
/// 代价说清楚：**DHCP 换 IP、或者 adb 转发端口变化，这把闩会落空** —— 那台设备会被当成
/// 新设备再敲一次门（第一次尝试就会重新登记，行为收敛，但"零字节"这一次不成立）。
/// 要堵这个口子得在协议里报设备身份，那是改协议，不在 319 的范围内。
pub fn preflight(device: &str) -> io::Result<()> {
    if !crate::pairing::enabled() {
        return Ok(());
    }
    match pairing_stopped_message(device) {
        Some(text) => {
            crate::log::debug(&format!(
                "配对门禁（版本交换前）：设备 {} 已叫停（{}），本次一个字节都不发",
                device, text
            ));
            Err(io::Error::new(io::ErrorKind::PermissionDenied, text))
        }
        None => Ok(()),
    }
}

/// 只给测试用：直接登记"这台设备已叫停"。
///
/// 为什么要这个口子：真实的叫停要么来自一次真握手失败（要跑完整个 PAIR 流程、还带限流），
/// 要么来自用户点取消。想断言"叫停之后对端一个字节都收不到"，测试得先把那台设备写进表 ——
/// 而键是**对端地址**，测试可以先把手机侧 listener bind 好、拿到端口再写。
#[cfg(test)]
pub(crate) fn note_pairing_stopped_for_test(device: &str, text: &str) {
    note_pairing_stopped(device, text);
}

/// 登记"下一条控制连接允许人工配对（pair_pending）"。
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
    /// 认证还是配对（决定 2s / pair_pending）。
    pub mode: Mode,
}

impl Gate {
    /// 关着（3.7.1 的老行为）。
    pub const OFF: Gate = Gate {
        enabled: false,
        mode: Mode::ConnectOnly,
    };

    /// 从配置映射；默认只做认证（自动重连最常见，也最不该等人工确认）。
    /// **纯函数**：不改进程里任何全局标志。
    ///
    /// 以前这里在"配置开着配对"时会顺手调 `request_user_pairing()` —— 一个 getter 改进程级状态，
    /// 后果有两个：① 那个标志只影响 `--pair` 的**强制**分支（配置模式下 `enabled()` 本来就是 false），
    /// 于是它只留下谁也不看的脏状态；② 并行跑的单测里任何一次 `gate()` 都会把全局标志打开，
    /// 别的用例就莫名其妙带上"用户要配对"，红得跟它测的东西毫无关系（`TEST_SERIAL` 也挡不住，
    /// 因为它是在别的用例里被改的）。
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

/// 这次运行里，**用户自己**要不要配对（`--pair` / 界面「配对手机…」/ 配置 `secure_pairing=1`）。
///
/// 和 `pairing::enabled()` 的区别：后者是协议层总开关，`--pair` 配完一台之后仍然粘着；
/// 前者只认用户的意图。2026-12-05 真机现场：点了「配对手机…」配好 Redmi K70 Ultra 之后，
/// 小米平板（App 里根本没接配对协议）被 `enabled()` 判成"对端没开配对开关"直接拒掉，
/// 只能重启电脑端才恢复 —— 一句话总结：**配完一台不该把别的设备一起拉黑**。
static PAIRING_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 用户显式要求配对（`--pair` / 界面按钮）：粘住，直到进程退出。
pub fn request_user_pairing() {
    PAIRING_REQUESTED.store(true, Ordering::SeqCst);
}

/// 用户这次运行有没有显式要求过配对。
pub fn user_requested_pairing() -> bool {
    PAIRING_REQUESTED.load(Ordering::SeqCst)
}

/// 只给测试用：把"用户要配对"的标志清掉（用例之间互不污染）。
#[doc(hidden)]
pub fn reset_user_pairing_for_test() {
    PAIRING_REQUESTED.store(false, Ordering::SeqCst);
}

/// 用户是不是要求「长期加密」（`config.secure_pairing = 1`）。
///
/// 和"配对窗口"是两件事：窗口是"这次要配一台新手机"，这个是"以后每次连接都要加密"。
/// **长期模式下一律不许降级成明文** —— 那会让用户以为加密生效了
/// （PAIRING-PLAN §3.1.1.1 "没有降级"）。所以明文重试只在"自动重连 + 配置没开长期加密"时发生。
fn long_term_pairing() -> bool {
    crate::config::Config::load(&config_path()).secure_pairing
}

/// 这次配对失败该不该**改明文重连一次**（而不是报错 + 把这台设备拉黑）。
///
/// 三个条件缺一不可：
///   1. 失败原因是「对端没进配对」（`PeerClosed`：老固件把 `PAIR_HELLO` 的头 4 字节当限速值读、
///      抛异常关连接；新固件回 `REPLY { err: 4 }`）。别的失败（未配对 `UnknownDevice`、
///      用户取消、超时、码不一致、被吊销、次数过多）各有各的话要说、各有各的手要停 ——
///      一律不重试明文；
///   2. 这是一次**自动重连**（`Mode::ConnectOnly`）。用户正在配对（`RequestPairing`）时绝不
///      降级：他要的是配对，退回明文会变成"界面说成功了，其实一个字节都没加密"；
///   3. 配置没开长期加密（见 `long_term_pairing`）。
pub(crate) fn should_fall_back_to_plaintext(err: PairError, mode: Mode, long_term: bool) -> bool {
    err == PairError::PeerClosed && mode == Mode::ConnectOnly && !long_term
}

/// 「对端不认配对，改明文重连一次」——**内部信号**，不给用户看。
///
/// 为什么不能就地返回 `Ok(None)` 直接走明文：这个判断在 S1 缝隙里，`PAIR_HELLO` **已经写出去**，
/// 对端也正是据此关的连接 —— 同一根 socket 的字节流已经错位（它把 HELLO 的头 4 字节当限速值
/// 读了），没法在半截连接上退回明文。所以"改明文"只能是**下一条连接**的事，由
/// `session::connect_with_local_port` 看到这个信号后重开一条。
///
/// 判据用 `ConnectionAborted` + 那句话两重，而且**故意不是** `PermissionDenied`：
/// `PermissionDenied` 是"对端拒绝了你"的终局态，engine 会据此把这台设备记进
/// `BlockedDevices`（"只能重启"就是这么来的）。这一次失败不是对端的决定，是"它压根不会"。
fn plaintext_fallback_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, pairing_off_message())
}

/// 刚才那条失败是不是上面那个内部信号（`session` 据此立刻重连一次）。
pub fn is_plaintext_fallback(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ConnectionAborted && err.to_string() == pairing_off_message()
}

/// 「这台设备现在没有开配对」：**本次连不上**，但绝不是终局。
///
/// 和 `plaintext_fallback_error()` 是同一个事实（对端 `PeerClosed`）的两个出口，
/// 区别只在"这一次能不能降级成明文"：
///   * 自动重连 + 没开长期加密 → 退明文（`plaintext_fallback_error`）；
///   * 配对窗口（`RequestPairing`）/ 长期加密 → 就是这条：本次连不上，回一句可操作的话。
///
/// 为什么单列一条，而不是复用另外两种现成的写法定：
///   * 复用退明文的内部信号 → 配对窗口里静默降级成明文（安全死线，禁止）；
///   * `PermissionDenied` → 引擎 `Attempt::Blocked` + `BlockedDevices` 按串号拉黑，
///     只有用户再点一次配对才解开。而平板根本没有这个开关，点了也没用 ——
///     2026-12-05 真机 B1 就是这么"只能重启电脑端"的。
///
/// 现在的形状：`ConnectionAborted` + 一句中文。引擎把它当"稍后重试"（退避 1s→15s，
/// 不会 250ms 敲门）；配对窗口关掉之后，同一台设备会走明文重连并连上。
pub(crate) fn pairing_unavailable_error(mode: Mode, long_term: bool) -> io::Error {
    let text = if long_term && mode == Mode::ConnectOnly {
        "这台设备没有开启「配对与加密」，而本机要求长期加密（secure_pairing=1）：这次连不上。\
         请要么在手机上打开这个开关，要么关掉配置里的「安全配对」"
            .to_string()
    } else {
        "这台设备没有开启「配对与加密」：本次配对窗口里配不上它。\
         关掉配对窗口（或结束 --pair）之后，它会照旧按明文老协议连上，不用重启电脑端"
            .to_string()
    };
    io::Error::new(io::ErrorKind::ConnectionAborted, text)
}

/// 这条失败是不是上面那句「这台设备现在没开配对」。
///
/// 引擎用它把这种情况从"永久停手"里摘出来（见 `engine::is_permanent_refusal`、
/// `engine::gives_up_after_handshake_fails`）。判据认 kind + 开头那句话，两者缺一不可：
/// 光看文案会被 `pairing_off_message()` 那句（"手机没有开启…"）误伤。
pub fn is_peer_pairing_unavailable(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ConnectionAborted
        && err.to_string().starts_with("这台设备没有开启「配对与加密」")
}

/// 读一次配置决定这次连接要不要配对。
///
/// 不缓存：用户可能在界面上刚打开开关，下一次连接就该生效。配置文件很小，
/// 而控制连接是"用户点一下才发生一次"的动作，读盘的代价可以忽略。
pub fn gate() -> Gate {
    // 进程内强制开关（测试、以及将来 CLI 的 --pair）优先于配置文件。
    let forced = super::enabled();
    let mut gate = if forced {
        // **只有用户显式开过配对（--pair / 界面「配对手机…」/ 配置 secure_pairing=1）
        // 才算"本端开着配对"。** 配完一台之后 set_enabled(true) 仍然粘着，
        // 若把它当成"用户要求的加密"，那台没接配对协议的老手机（实测：小米平板 7 Pro）
        // 就会永远被拒在门外，用户还得重启电脑端才能恢复。见 pairing_requested()。
        Gate {
            enabled: user_requested_pairing(),
            mode: Mode::ConnectOnly,
        }
    } else {
        Gate::from_config(&crate::config::Config::load(&config_path()))
    };
    // 先看粘住的模式，再消费一次性请求：短路的顺序不能反 —— 开关关着的时候
    // 一次性的 `--pair` 请求不该被悄悄吃掉（下次开开关才发现「请求不见了」）。
    // 开关关着的时候，一次性的 `--pair` 请求不许被悄悄吃掉（下次开开关才发现「请求不见了」），
    // 所以取请求这一步压在 `gate.enabled` 里面。
    if gate.enabled {
        // **两个条件都要判、而且都要消费**。以前写成 `pairing_mode() || take_pairing_request()`：
        // 短路会让那条一次性请求活到配对模式关掉之后 —— 于是**配对成功后的下一条连接**
        // （2026-12-05 真机上正是那台没接配对协议的老设备）被当成一次配对轮：
        // pair_pending 那一档预算 + "手机没有进入配对"，用户看到的是"配完一台，另一台
        // 只能重启电脑端才连得上"。一次请求被"这一次连接"用掉了，就不该再留给下一次。
        let one_shot = take_pairing_request();
        if pairing_mode() || one_shot {
            gate.mode = Mode::RequestPairing;
        }
    }
    gate
}
/// session.rs 里要插的那一句（S1 缝隙）。
///
/// `restore` 是 session 自己的握手预算（HANDSHAKE_TIMEOUT，15s）：握手成功之后必须还给它，
/// 否则后面读限速帧/网卡清单就会用 2s 甚至 pair_pending 的预算 —— 一个"看起来偶尔超时"的怪毛病。
///
/// **返回值是「这次连接要不要加密」的唯一依据**：
///   * `Some(keys)` = 握手成功。调用方必须把 reader/writer 换成 `CtlReader`/`CtlWriter`，
///     并把 keys 存进会话（传输通道的 HFXT 绑定也要用它）；
///   * `None` = 开关关着，或对端版本不支持 PAIR。这时**一个字节都不许多**，调用方保持
///     明文，整条会话与 3.7.1 逐字节一致。
///
/// 为什么把 keys 从这里返回、而不是让 session 自己再算一遍：密钥树只该有**一个**来源。
/// 让调用方另走一道路由，等于把「同一次握手算出两棵树」的机会摆在代码里。
///
/// `device` 是**设备标识**（叫停按设备保存，见 `PAIRING_STOPPED`）。必须是调用方给的：
/// 判"这台停过没有"要在**发第一个字节之前**做完，而那时还没握手、拿不到对端指纹，
/// 所以可用且稳定的标识只有对端地址（同一台手机重连时它不变）。
pub fn intercept_control_handshake<H: Handshaker>(
    io: &mut H,
    device: &str,
    peer_version: i32,
    restore: Duration,
) -> io::Result<Option<DerivedKeys>> {
    intercept_at(io, device, gate(), peer_version, restore, &pairing_dir())
}

/// 扫码连接有自己的授权，不读取全局开关，也绝不走明文回退。
pub(crate) fn intercept_qr_handshake<H: Handshaker>(
    io: &mut H, device: &str, restore: Duration, secret: &[u8; 32],
) -> io::Result<DerivedKeys> {
    let (identity, mut trust) = load_state(&pairing_dir()).map_err(to_io_error)?;
    let done = handshake::pc_qr_handshake(
        io, device, &identity, &trust, &Timeouts::default(), &SystemRandom::new(), secret,
    ).map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied,
        format!("扫码认证未通过，请重新出码扫码：{}", e.msg_zh())))?;
    io.set_rw_timeout(restore)?;
    persist(io, &mut trust, &done).map_err(to_io_error)?;
    crate::log::info(&format!("扫码安全配对：{}", done.summary()));
    Ok(done.keys)
}

/// 这一次连接**跳过配对、直接明文**（配对开关开着也照样跳过）。
///
/// 只给一个场景用：`session::connect_with_local_port` 在上一条连接判定「对端没进配对」
/// （`should_fall_back_to_plaintext`）之后**立刻重开的那一条**。它不是"这台设备以后都明文"，
/// 只是"这一次明文" —— 这里没有、也不许有任何跨连接记忆（记忆只能按 socket 对端地址存，
/// 而 ADB 转发的 `127.0.0.1:{local_port}` 会复用，那会把"这台不认配对"错套到另一台、
/// 可能是已配对的设备上，变成静默明文）。
///
/// 用 `Gate::OFF` 实现而不是另写一条路：`Gate::OFF` 就是**纪律 1**（一个字节都不发、
/// 不建目录、不读身份/信任表），与"开关关着"的明文老协议逐字节一致，不用再维护第二份。
///
/// 代价（写在这里免得以后当成 bug）：对端不认配对时，**每个连接周期**都会先白撞一次
/// `PAIR_HELLO`（那一次连接作废）；能主动切断首条连接的一方，也可以把连接逼成这一次
/// 明文重试 —— **这不是"无降级"方案**，要长期加密请用 `secure_pairing=1`。
pub(crate) fn intercept_control_handshake_skipping_pairing<H: Handshaker>(
    io: &mut H,
    device: &str,
    peer_version: i32,
    restore: Duration,
) -> io::Result<Option<DerivedKeys>> {
    intercept_at(io, device, Gate::OFF, peer_version, restore, &pairing_dir())
}

fn intercept_at<H: Handshaker>(
    io: &mut H,
    device: &str,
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
    // ---- 纪律 2：这台设备已经叫停，就不再发第二个字节 ----
    // 必须在读身份/信任表之前、更要在算码之前返回：用户点了取消（或对端刚说过"不行"）之后
    // 自动重连还会来敲门，这里直接原样回那句话 —— 不发帧、不算码、不惊动对端。
    // 按**设备**查：别的设备被叫停不该连坐这一台（真机 16:2x：取消了平板，手机也配不上了）。
    if let Some(text) = pairing_stopped_message(device) {
        crate::log::debug(&format!(
            "配对门禁：设备 {} 本轮已叫停（{}），本次一个字节都不发",
            device, text
        ));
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
    match run(io, device, gate, restore, dir) {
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
            // ---- 「对端没进配对」：这是**能力事实**，永远不是终局（2026-12-05 真机 B1）----
            //
            // 两种现象都归到 `PeerClosed`（见 `handshake::run`）：老固件把 `PAIR_HELLO` 当垃圾
            // 直接关连接；319 手机回 `REPLY { err: 4, name: "未开启配对" }`。共同含义只是
            // 「这台设备现在没有开配对」—— 不是用户取消，也不是对端拒绝了这套协议。
            // 所以两条老玩法都必须收手：
            //   * **不写叫停表**（`PAIRING_STOPPED`）：写了之后 `preflight` 会在版本交换前就
            //     零字节拦死这台设备，只能重启电脑端（真机 run2 的 09:10:20 就是这一条）；
            //   * **不折成 `PermissionDenied`**：引擎据此 `Attempt::Blocked` → `BlockedDevices`
            //     按串号拉黑，而配对成功不会解开它（只认"用户又点了一次配对"）。
            //
            // 之后怎么走只看"这一次能不能降级"：
            //   * 自动重连 + 没开长期加密 → 让 session 立刻改明文重连一次；
            //   * 配对窗口 / 长期加密 → 本次就是连不上，回一句可操作的话；窗口关掉之后
            //     同一台设备的下一次连接会自动走上一条（真机上即"不用重启"）。
            if err == PairError::PeerClosed {
                let long_term = long_term_pairing();
                if should_fall_back_to_plaintext(err, gate.mode, long_term) {
                    crate::log::info(&format!(
                        "配对门禁：{} 没有进入配对（它不认 PAIR 帧），本条连接作废，改明文重连一次（不加密）",
                        device
                    ));
                    return Err(plaintext_fallback_error());
                }
                crate::log::warn(&format!(
                    "配对门禁：{} 没有开启配对（{}）—— 本次配不上它；不叫停、不拉黑，窗口关掉后它会照旧按明文连上",
                    device,
                    if long_term {
                        "本机要求长期加密"
                    } else {
                        "配对窗口还开着"
                    }
                ));
                return Err(pairing_unavailable_error(gate.mode, long_term));
            }
            let io_err = to_io_error(err);
            // 配对类失败 / 用户取消：存住这句话（**按设备**），让这台设备后续的自动重连
            // 不再发起新的配对。PE 1（配对超时）同样叫停：真机上"对端在等用户点、
            // 本端预算先到"会退化成 2 秒一拍的重试，用户还在看那 6 位数，码就已经换了。
            if stops_retrying(err) {
                note_pairing_stopped(device, &io_err.to_string());
            }
            Err(io_err)
        }
    }
}

fn run<H: Handshaker>(
    io: &mut H,
    device: &str,
    gate: Gate,
    restore: Duration,
    dir: &Path,
) -> PairResult<DerivedKeys> {
    let (identity, mut trust) = load_state(dir)?;
    let rng = SystemRandom::new();
    // 生产值：auth_reply/auth_confirm 2s、pair_pending 65s、abort_drain 500ms。
    // 两种 Mode 用的是同一份 Timeouts，区别在握手内部走哪一档（见 handshake::run）。
    let timeouts = Timeouts::default();
    // 首次配对时 pc_handshake 会回调这里（在第一对 CONFIRM 之前、进 pair_pending 等待之前）：
    // 日志留一份，再交给 CLI/GUI 显示。
    let on_sas = |device: &str, code: &str| {
        report_sas(device, code);
    };
    let done = handshake::pc_handshake(
        io,
        device,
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
        note_same_name_others(trust, &done.peer_name, &done.peer_fingerprint, now);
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

/// 配对成功时看一眼「同名但指纹不同」：**只记一行日志**，一条记录都不动。
///
/// 为什么要做这件事：真机 2026-12-01 现场里，用户的「已信任设备」出现了两条同名
/// `2407FRK8EC`、指纹不同（11-28 15:14 那条 15:19 之后就再没被用过）。用户的第一个
/// 反应是「写入没去重」——不是，指纹是主键，去重是好的；真相是**同一台设备换过身份**
/// （平板那边实测过两次：重装 App 之后重新生成了 `identity.pk8`；另一个 agent 还查到
/// 手机侧 loadOrCreate 没有锁，两条控制连接同时进来会各生成一把）。无论哪种，用户看到
/// 的都只是「多了一条同名记录」，日志和界面得替他把这件事说清楚。
///
/// 为什么**不自动删**：名字是机型默认名，「同一台换了身份」和「同事的另一台同型号手机」
/// 在协议里长得一模一样（PAIR_HELLO 只有 flags/eph_pub/stat_pub/nonce/name，没有串号），
/// 自动删错一次就是替用户丢掉另一台真设备。清理只做用户手动点的那一档，
/// 见 `TrustStore::same_name_stale`。
fn note_same_name_others(
    trust: &TrustStore,
    name: &str,
    fingerprint: &[u8; super::identity::FINGERPRINT_LEN],
    now: u64,
) {
    let others = trust.same_name_others(name, fingerprint);
    if others.is_empty() {
        return;
    }
    let old: Vec<String> = others
        .iter()
        .map(|d| {
            format!(
                "{}（配于 {}，上次见到 {}）",
                identity::fingerprint_text(&d.fingerprint),
                crate::util::format_local_datetime(d.paired_at),
                crate::util::format_local_datetime(d.last_seen)
            )
        })
        .collect();
    // warn 而不是 info：这是用户需要知道、但**不该由程序替他决定**的一件事。
    // 措辞按 lead 定的「同名设备换了身份：…」，但后半句必须保留"也可能是另一台"——
    // 只写"换了身份"就是在诱导用户去删一条真设备的记录。
    crate::log::warn(&format!(
        "同名设备换了身份：「{}」这次是 {}（配于 {}），本机已有 {} 条同名记录：{} —— 多半是同一台设备换过身份（重装/清数据/手机端身份密钥重建），也可能真是另一台同型号设备；两条都留着，要清理请到主窗口「设备」页点「清理同名旧记录」",
        name,
        identity::fingerprint_text(fingerprint),
        crate::util::format_local_datetime(now),
        others.len(),
        old.join("、")
    ));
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
        | PairError::SasMismatch
        // 手机没进配对：**现在由 `intercept_at` 提前分流**（自动重连 → 退明文；配对窗口 →
        // `pairing_unavailable_error`，都不是 PermissionDenied，见那里的注释）。
        // 这里保留旧的映射只作兜底，防止将来有人绕开那条分流直接 map 一把 ——
        // 但请注意：一旦走到这里，引擎会把它当永久拒绝（BlockedDevices）。
        | PairError::PeerClosed => io::ErrorKind::PermissionDenied,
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
        // 这里**不能**再加「已取消配对：」这层前缀：msg_zh() 自己就是「已取消配对」，
        // 加一遍就成了用户截图里那句「已取消配对：已取消配对（已通知手机端，PE 2）」。
        // 前缀只留一处，其余靠括号补上下文。
        PairError::UserDeclined => {
            format!("{}（已通知手机端，PE {}）", err.msg_zh(), err.code())
        }
        // 这条已经是给用户看的人话（含该点哪儿），不套「安全配对未通过」那层模板。
        PairError::PeerClosed => pairing_off_message(),
        _ => format!("安全配对未通过：{}（PE {}）", err.msg_zh(), err.code()),
    };
    io::Error::new(kind, text)
}

/// 这类失败要不要**叫停这台设备**（后续自动重连不再发起新的配对）。
///
/// 判据沿用原来的口径（`PermissionDenied` = 重试一万次也不会变），再补上 PE 1（配对超时）：
/// 真机 2026-11-29 16:1x 的现场是「对端在等用户点头、本端预算先到」，退化成
/// **2 秒一拍**的 Timeout（错误码 1）—— 用户还没来得及看清那 6 位数，码就换了一个。
/// 所以超时也不再自动重试，和 PE 2/4/7 一样：配对类失败**一律**不重试。
///
/// 单独一个函数（而不是塞进 `to_io_error` 里）是为了让翻译保持**纯**：
/// 错误文案与「要不要停」是两件事，混在一起之后，任何只想拿一句文案的地方
/// 都会顺手把「叫停」打开。
fn stops_retrying(err: PairError) -> bool {
    to_io_error(err).kind() == io::ErrorKind::PermissionDenied || err == PairError::Timeout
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
    is_pairing_required(err)
        || is_unpaired_device(err)
        || is_user_cancelled(err)
        || is_peer_not_in_pairing(err)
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
///
/// **一条重要的例外（2026-12-05 真机踩到）**：`--pair` / 界面「配对手机…」配完一台之后，
/// 粘住的配对模式会被关掉（见 gui_slint 的 `set_pairing_mode(false)`），
/// **但这一次运行里协议层其实还是开着的**（`set_enabled(true)` 是进程级的）。
/// 此时已经配好的手机回来认证被拒，会被说成「手机开了配对、电脑没开」——
/// 指向反了，用户照做（关掉手机开关）之后连加密也一起没了。
/// 所以有信任记录时给另一句话：教用户直接在电脑端点「配对手机…」，一次装进信任表。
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

/// 「手机没开「配对与加密」」这条死路给用户看的话（和 `pairing_required_message` 是镜像关系）。
///
/// 镜像是哪张：那张说的是「手机开着配对、电脑没开」；这张说的是「电脑在配对模式、
/// 手机没开」—— 两端开关不一致时永远配不上。
///
/// **这句话是两端约定好的**（2026-12-01 与 android-pair 对齐），手机侧新固件会在
/// 认出 `PAIR_HELLO` 之后回一条 `REPLY { err: 4, name: "未开启配对" }`；
/// 老固件不会回这条（它把 `PAIR_HELLO` 当前 4 个字节读成限速值，抛异常直接关连接），
/// 所以电脑侧同时保留「对端一个字节都没回就关了连接」这条判据（见
/// `handshake::peer_gone_after_hello`），两种现象都归到同一句话上。
///
/// 为什么必须给出**开关**这条线索：真机上用户看到的是「配对失败」（码 0），
/// 而他能做的两件事（打开手机开关 / 关掉电脑的 secure_pairing）一个字都没被提示过。
pub fn pairing_off_message() -> String {
    "手机没有开启「配对与加密」，请先在手机上打开这个开关再配对".to_string()
}

/// 这条 io 错误是不是上面那句「手机没开配对」。
///
/// 引擎用它把「对端的明确决定」和普通的未配对被拒分开：前者要原样显示那句话，
/// 因为里面写了该去手机上点哪个开关。判据只认开头那几个字（两端约定的句子），
/// 别的 `PermissionDenied`（真·未配对 / 被吊销 / 用户取消）不受影响。
pub fn is_peer_not_in_pairing(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        && err.to_string().starts_with("手机没有开启「配对与加密」")
}

/// 这条 io 错误是不是上面那句「对端要求配对」。
///
/// 引擎用它区分两种 `PermissionDenied`：**对端要求配对**（文案已经是给用户看的了，
/// 直接原样显示）和 **PE 拒绝**（技术文案，界面要换成更好懂的一句）。
pub fn is_pairing_required(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        && err.to_string().starts_with("该设备已开启「配对与加密」")
}

/// 「两端的协议版本号不一致」这条错误、以及它在界面上那句话的抬头。
///
/// 为什么必须单列一条：版本不符与「手机没开配对」是两件毫无关系的事，但**现场表现
/// 一模一样** —— 都是"连上了、说了几句、被关掉"。守在「连撞三次就停手」那条兜底上的
/// 代码分不出这两者，于是版本不符也会被报成「手机没有开启「配对与加密」」，并记进
/// `BlockedDevices`（只有"用户再发起一次配对"才解开）。
///
/// 真机现场 2026-12-06：3.9.1 的安卓包协议仍是 309，而电脑接收器是 319。用户看到
/// 那句"去手机上打开配对开关"，照做一万次也不会变好 —— 真正能修好它的动作只有一个：
/// 把其中一端换成协议版本相同的另一批发布。所以这里必须**原样**把两个数字报出来。
pub const PROTOCOL_MISMATCH_HEAD: &str = "协议版本不一致";

/// 版本不符给用户看的话：两个数字都要在场，谁高谁低用户自己就能判断该换哪一端。
pub fn protocol_version_mismatch_message(local: i32, remote: i32) -> String {
    format!(
        "{}：电脑 {} / 手机 {}。两端必须使用同一协议版本 —— 请把手机 App 与电脑接收器 \
         换成同一批发布的版本（3.9.1 及更早的安卓包是协议 309，与协议 319 的电脑接收器 \
         不互通；自 3.9.2 起两端同为 319）",
        PROTOCOL_MISMATCH_HEAD, local, remote
    )
}

/// 这条 io 错误是不是「两端协议版本不一致」。
///
/// 判据认 kind + 抬头那句话（和 `is_peer_pairing_unavailable` 同一套写法）。kind 必须是
/// `InvalidData`：版本帧是**读成功**了、值不对，不是网络断了 —— 这条区别正是它不能
/// 被当成"配对问题"或"抖动"的原因。
pub fn is_protocol_version_mismatch(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::InvalidData && err.to_string().starts_with(PROTOCOL_MISMATCH_HEAD)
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

    /// 用户自己点了取消，文案里不能出现两遍「已取消配对」。
    ///
    /// 现场（2026-12-01 用户截图）：「已取消配对：已取消配对（已通知手机端，PE 2）」——
    /// 模板加了一次前缀，`msg_zh()` 自己又带一次。文案重复不只是难看：
    /// 界面上那行只有一行宽，重复的部分会把真正有用的后半句（PE 2 / 已通知手机端）挤掉。
    #[test]
    fn user_declined_message_says_cancelled_once() {
        let text = to_io_error(PairError::UserDeclined).to_string();
        assert_eq!(text.matches("已取消配对").count(), 1, "实际文案：{text}");
        // 后半句得留着：它告诉用户电脑这边已经给手机发了 PAIR_ABORT。
        assert!(text.contains("已通知手机端"), "实际文案：{text}");
        assert!(text.contains("PE 2"), "实际文案：{text}");
        // 还有别处靠前缀认这条错误（stops_retrying / 界面不把它当"失败"），别改头。
        assert!(text.starts_with("已取消配对"), "实际文案：{text}");
    }

    /// 其余几条拼了前缀的模板也不能重复（同一次事故顺手钉住）。
    #[test]
    fn error_templates_do_not_double_their_prefix() {
        for err in [
            PairError::Revoked,
            PairError::BadRecord,
            PairError::SasMismatch,
            PairError::Timeout,
        ] {
            let text = to_io_error(err).to_string();
            let head = "安全配对未通过";
            // 前缀只许出现一次：模板套一层、msg_zh() 自带一层，就是用户看到的那句
            // 「已取消配对：已取消配对（…）」的同类。
            assert_eq!(text.matches(head).count(), 1, "{text}");
            assert!(text.starts_with("安全配对未通过："), "{text}");
            // 原因本身一定要在（否则用户只看到一句"未通过"，不知道该干什么）。
            assert!(text.contains(err.msg_zh()), "{text}");
        }
    }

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
        intercept_at(
            &mut io,
            "192.168.3.100:5740",
            Gate::OFF,
            PAIR_MIN_VERSION,
            Duration::from_secs(15),
            &temp_dir("off"),
        )
        .unwrap();
        assert!(io.written.is_empty(), "开关关时写了字节：{:?}", io.written);
        assert!(io.timeouts.is_empty(), "开关关时改了超时：{:?}", io.timeouts);
        assert!(!io.drained, "开关关时不该有关连接的动作");
    }

    /// 配置映射：默认关；开了才开；默认模式是"只认证"（自动重连不该等人工确认）。
    #[test]
    fn gate_follows_config_and_defaults_to_auth() {
        let mut cfg = crate::config::Config::default();
        cfg.secure_pairing = false;
        assert_eq!(Gate::from_config(&cfg), Gate::OFF);
        cfg.secure_pairing = true;
        let gate = Gate::from_config(&cfg);
        assert!(gate.enabled);
        assert_eq!(gate.mode, Mode::ConnectOnly, "默认必须是认证，不是要人工确认的配对");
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
    /// 握手成功后把预算还给 session（不是留着 2s，更不是 pair_pending）。
    #[test]
    fn on_switch_inserts_two_frames_and_restores_budget() {
        let _serial = pair_serial();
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
        intercept_at(
            &mut sock,
            "192.168.3.101:5740",
            gate,
            PAIR_MIN_VERSION,
            Duration::from_millis(50),
            &dir,
        )
        .unwrap();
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
        let _serial = pair_serial();
        let dir = temp_dir("unknown");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_auth(listener, phone, None);

        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut sock,
            "192.168.3.102:5740",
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
            "192.168.3.103:5740",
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
                reset_user_pairing_for_test();
            }
        }
        let _restore = Restore;
        // 这个用例改的是**进程级**的开关，必须和别人串行：并行跑的会话用例里有一条
        // 专门验证「陌生设备被拒」，要是这边正好把粘住的配对模式打开，那边就会红。
        let _serial = crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 用户显式要求配对：一次性请求要被消费，前提正是本端"开着配对"。
        request_user_pairing();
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

    /// 配完一台之后，**没接过配对协议的老设备不能被一起拉黑**（2026-12-05 真机）。
    ///
    /// 现场：点「配对手机…」配好 Redmi K70 Ultra 之后，小米平板（App 里压根没接配对协议）
    /// 立刻被拒，界面「手机没有进入配对（它的「配对与加密」开关多半是关的）」——
    /// 可平板上根本没有这个开关。根因是 `set_enabled(true)` 是进程级的、配完不收，
    /// 而 `gate()` 把它当成"本端开着配对"，于是对端没开配对就判成两端开关不一致。
    ///
    /// 改法：`gate()` 只认**用户显式要求过配对**（`--pair` / 界面按钮 / 配置开关）。
    /// 只把协议层打开（没经过用户意图）时，退回 3.7.x 的老行为（不加密、也不拒绝）。
    #[test]
    fn enabled_without_user_intent_does_not_gate_old_phones() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_pairing_mode(false);
                take_pairing_request();
                crate::pairing::set_enabled_for_test(false);
                reset_user_pairing_for_test();
            }
        }
        let _restore = Restore;
        let _serial = crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // 只打开协议层（模拟"刚配完一台、配完的收尾把配对模式关了"）
        crate::pairing::set_enabled_for_test(true);
        reset_user_pairing_for_test();
        set_pairing_mode(false);
        let g = gate();
        assert!(
            !g.enabled,
            "用户没要求过配对时，协议层开着也不能拿它去拒老设备"
        );
        assert_eq!(g.mode, Mode::ConnectOnly);

        // 用户真点了「配对手机…」：这时才该拦
        request_user_pairing();
        assert!(gate().enabled, "用户显式要求配对之后必须拦住没配对的设备");
    }

    /// `from_config` 必须是个**纯函数**：不能改进程里的全局标志。
    ///
    /// 以前它在"配置开着配对"时顺手 `request_user_pairing()`，于是一个 getter 改全局状态：
    /// 谁在某处读一次配置，整个进程就永久带上"用户要配对"。并行跑的单测因此互相污染
    /// （`TEST_SERIAL` 也挡不住：动手的是**别的**用例）。
    #[test]
    fn config_gate_does_not_touch_global_pairing_intent() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                reset_user_pairing_for_test();
            }
        }
        let _restore = Restore;
        let _serial = pair_serial();
        reset_user_pairing_for_test();

        let cfg = crate::config::Config {
            secure_pairing: true,
            ..crate::config::Config::default()
        };
        let g = Gate::from_config(&cfg);
        assert!(g.enabled, "配置开着配对，门禁必须是开的");
        assert_eq!(g.mode, Mode::ConnectOnly, "配置模式只认证，不弹确认");
        assert!(
            !user_requested_pairing(),
            "from_config 不该把「用户要配对」写进全局状态"
        );
        // 关掉的配置同理：什么也不该留下。
        let off = crate::config::Config::default();
        assert!(!Gate::from_config(&off).enabled);
        assert!(!user_requested_pairing());
    }

    /// 「改明文重连一次」的判定表：只有【自动重连 + 对端明确没进配对 + 没开长期加密】这一格。
    ///
    /// 每一行都对应一条安全约束，改判据之前先看这张表：
    ///   * 配对轮（`RequestPairing`）里降级 = 「界面说配对成功，其实一个字节都没加密」；
    ///   * 长期加密（`secure_pairing=1`）下降级 = 用户以为加密了、实际明文
    ///     （PAIRING-PLAN §3.1.1.1「没有降级」）；
    ///   * 其它失败（未配对 / 用户取消 / 超时 / 码不一致 / 被吊销 / 次数过多）各有各的话要说、
    ///     各有各的手要停，一条都不许重试明文。
    #[test]
    fn plaintext_fallback_is_only_for_auth_rounds_without_long_term_encryption() {
        assert!(should_fall_back_to_plaintext(
            PairError::PeerClosed,
            Mode::ConnectOnly,
            false
        ));
        assert!(!should_fall_back_to_plaintext(
            PairError::PeerClosed,
            Mode::RequestPairing,
            false
        ));
        assert!(!should_fall_back_to_plaintext(
            PairError::PeerClosed,
            Mode::ConnectOnly,
            true
        ));
        for other in [
            PairError::UnknownDevice,
            PairError::UserDeclined,
            PairError::Timeout,
            PairError::SasMismatch,
            PairError::BadSignature,
            PairError::Revoked,
            PairError::TooManyAttempts,
            PairError::Version,
            PairError::BadRecord,
            PairError::Io,
        ] {
            assert!(
                !should_fall_back_to_plaintext(other, Mode::ConnectOnly, false),
                "{:?} 不许改明文重试",
                other
            );
        }

        // 这个信号的两条硬性要求：
        let signal = plaintext_fallback_error();
        assert!(is_plaintext_fallback(&signal), "信号必须能被识别出来");
        assert_ne!(
            signal.kind(),
            io::ErrorKind::PermissionDenied,
            "不许被当成「对端拒绝」：engine 据此把这台设备记进 BlockedDevices（只能重启）"
        );
        assert!(
            !is_peer_not_in_pairing(&signal),
            "内部信号不该被界面当成给用户看的终局结论"
        );
    }

    /// `intercept_control_handshake_skipping_pairing`：配对窗口正开着也**一个字节都不发**。
    ///
    /// 这个入口只给"上一次已判定对端不认配对"的那一次重连用；它读的是 `Gate::OFF`，
    /// 与开关关着时的明文老协议完全一样。
    #[test]
    fn skipping_pairing_writes_nothing_even_inside_a_pairing_window() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_pairing_mode(false);
                take_pairing_request();
                crate::pairing::set_enabled_for_test(false);
                reset_user_pairing_for_test();
            }
        }
        let _restore = Restore;
        let _serial = pair_serial();
        // 最"想配对"的状态：--pair 粘着 + 窗口开着
        crate::pairing::set_enabled_for_test(true);
        request_user_pairing();
        set_pairing_mode(true);
        assert!(gate().enabled, "前提：这时候普通连接会走进配对");

        let mut io = Recorder::default();
        let keys = intercept_control_handshake_skipping_pairing(
            &mut io,
            "192.168.3.131:5740",
            PAIR_MIN_VERSION,
            Duration::from_secs(15),
        )
        .unwrap();
        assert!(keys.is_none(), "跳过的连接不该有密钥");
        assert!(io.written.is_empty(), "跳过的连接发了字节：{:?}", io.written);
        assert!(io.timeouts.is_empty(), "跳过的连接改了预算：{:?}", io.timeouts);
        assert!(!io.drained, "跳过的连接不该有关连接的动作");
    }

    /// **配对窗口关掉之后，已配对的设备仍然走 PAIR 认证 + 加密**。
    ///
    /// 安全死线（改 gate 之前先看这条）：GUI 在配对成功那一刻只调 `set_pairing_mode(false)`
    /// （窗口关了），而协议层开关和"用户要过配对"都是进程级的、不还原。此时已配对的手机
    /// 回来连，必须还是 PAIR 认证（HELLO 不带 `FLAG_REQUEST_PAIRING`）+ 记录层密钥。
    /// **绝不**能因为"窗口关了"就悄悄退回明文：那会让这次配对白配，也让「移除信任设备」失效
    /// （手机端还在等 PAIR_HELLO，电脑这边已经明文了）。
    #[test]
    fn trusted_phone_still_gets_pairing_and_keys_after_the_window_closed() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_pairing_mode(false);
                take_pairing_request();
                crate::pairing::set_enabled_for_test(false);
                reset_user_pairing_for_test();
            }
        }
        let _restore = Restore;
        let _serial = pair_serial();

        // 窗口刚关掉的样子：协议层开着、用户意图粘着、配对模式已关、一次性请求已用掉。
        crate::pairing::set_enabled_for_test(true);
        request_user_pairing();
        set_pairing_mode(false);
        take_pairing_request();

        let dir = pairing_dir();
        fs::create_dir_all(&dir).unwrap();
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let mut trust = TrustStore::empty().with_path(dir.join(TRUST_FILE));
        trust.add(*phone.fingerprint(), "Pixel-319", 1);
        trust.save().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let device = listener.local_addr().unwrap().to_string();
        let handle = phone_auth(listener, phone, None);

        let mut sock = TcpStream::connect(device.as_str()).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // 走**生产入口**（配置 + 全局开关 + 门禁都在里面）
        let keys =
            intercept_control_handshake(&mut sock, &device, PAIR_MIN_VERSION, Duration::from_secs(5))
                .expect("窗口关掉之后，已配对设备不该被拒");
        assert!(
            keys.is_some(),
            "窗口关掉之后已配对设备必须仍然走 PAIR（否则就是静默明文）"
        );

        let (received, abort) = handle.join().unwrap();
        assert!(abort.is_none(), "手机侧收到了 ABORT：{:?}", abort);
        let mut cursor = io::Cursor::new(received.as_slice());
        match message::read_message(&mut cursor).unwrap() {
            super::super::message::Incoming::Hello(raw) => assert_eq!(
                raw.value.flags, 0,
                "认证路径的 HELLO 不许带 FLAG_REQUEST_PAIRING（那是配对轮才有的）"
            ),
            other => panic!("手机侧收到的第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
        }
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
        let _serial = pair_serial();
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
            "192.168.3.104:5740",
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
    ///   ① 秒级生效（不等到 pair_pending 预算用完）；② 真的给手机发 PAIR_ABORT（码 3），
    /// 否则手机端会一直停在"等待确认"，留下僵尸会话。
    #[test]
    fn cancelling_a_pending_pair_sends_abort_and_returns_at_once() {
        let _serial = pair_serial();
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
            // 界面上点的是「这一台」的取消（配对框上显示的就是它的码）
            request_abort_for("192.168.3.105:5740");
        });
        let started = std::time::Instant::now();
        let err = intercept_at(
            &mut io,
            "192.168.3.105:5740",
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

    // ---- 按设备保存的叫停：真机 2026-11-29 16:2x（取消 A，B 也连不上） ----

    /// 开关关着时 `preflight` 什么都不做：没开配对就没有"别再发 PAIR"这回事，
    /// 未配对的明文连接必须照常走（老版本对端同理）。开关一开才拦，且必须原样带出那句话。
    #[test]
    fn preflight_is_inert_until_pairing_is_enabled() {
        let _serial = pair_serial();
        crate::pairing::set_enabled_for_test(false);
        note_pairing_stopped_for_test("10.0.0.9:5740", "已取消配对：这台设备等用户点「配对手机…」");
        assert!(
            preflight("10.0.0.9:5740").is_ok(),
            "开关关着时不许拦连接（那时本来就不发 PAIR）"
        );

        crate::pairing::set_enabled_for_test(true);
        let err = preflight("10.0.0.9:5740").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains("已取消配对"),
            "必须原样回用户当时看到的那句话：{:?}",
            err
        );
        // 别的设备不受牵连
        assert!(preflight("10.0.0.10:5740").is_ok(), "叫停要按设备分开");

        clear_pairing_stopped();
        crate::pairing::set_enabled_for_test(false);
    }

    /// 跑**真握手**的用例要串行（和会话那边用同一把）。
    ///
    /// 为什么：叫停表、取消请求、配对码出口都是**进程级**的，而 `cargo test` 是并行的。
    /// 具体会怎么坏：一条用例的 `run()` 开头会 `clear_abort_request()`，它会正好把
    /// 另一条用例刚点下的「取消」擦掉 —— 那条用例于是等满 pair_pending（真发生过：整轮
    /// 测试卡在 `cancelling_a_pending_pair_sends_abort_and_returns_at_once` 上不动）。
    // ---- 取消请求必须按设备记账（task-14）----
    //
    // 这两条盯的是同一件事的两面：用户在 A 上点的取消，不许因为 B 也在配对就丢掉或跑偏。
    // 旧实现是一个进程级 bool，这两条都会红。

    /// ① 取消 A，不许让 B 的等待提前结束。
    #[test]
    fn cancelling_one_device_does_not_abort_another() {
        let a = "192.168.3.201:5740";
        let b = "192.168.3.202:5740";
        clear_abort_request(a);
        clear_abort_request(b);

        request_abort_for(a);

        // 先让 B（另一台正在等确认的设备）来看一眼：它**不许**把 A 的取消当成自己的。
        // 顺序很重要 —— 旧实现里谁先看到这个进程级开关谁就被取消，先问 B 才抓得住。
        assert!(
            !take_abort_request(b),
            "取消 A 不该让 B 的 CONFIRM 等待被打断：那是替用户取消了另一台设备"
        );
        assert!(take_abort_request(a), "A 自己的取消必须还在（用户点的是它）");
    }

    /// ② B 开始连接，不许把 A 的取消擦掉。
    #[test]
    fn another_device_starting_keeps_the_pending_cancel() {
        let a = "192.168.3.203:5740";
        let b = "192.168.3.204:5740";
        clear_abort_request(a);
        clear_abort_request(b);

        request_abort_for(a);
        // 这就是握手开头那句 clear：只许清自己
        clear_abort_request(b);

        assert!(
            take_abort_request(a),
            "用户对 A 点的取消被 B 的开始连接擦掉了 —— 现象是「点了取消，系统当没听见」"
        );
    }

    /// 只锁**真的走握手**的用例；开关关着 / 版本门禁挡住的那些提前返回，不占锁。
    fn pair_serial() -> std::sync::MutexGuard<'static, ()> {
        crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 再连一次同一台设备：对端必须**一个字节都收不到**，而错误原样还回来。
    fn reconnect_and_expect_silence(device: &str, dir: &Path) -> io::Error {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let watcher = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
            let mut buf = [0u8; 64];
            sock.read(&mut buf).unwrap_or(0)
        });
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut io,
            device,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(5),
            dir,
        )
        .unwrap_err();
        assert_eq!(
            watcher.join().unwrap(),
            0,
            "叫停之后又给对端发了字节 —— 真机上这就是它 0.9 秒后冒出第二个码的原因"
        );
        err
    }

    /// 真机 2026-11-29 15:50 / 16:1x 的复现：对端说"不行"（PE 7）或者干脆不说话（PE 1 超时）时，
    /// 引擎会**每 2 秒一拍**地重连、每拍换一个新码，平板限流器永远等不到复位，
    /// 用户看到一个永远好不了、还会自己冒码的配对。
    ///
    /// 这条用例钉住三件事：① 配对类失败之后**不再发第二次**（手机侧一个字节都收不到）；
    /// ② 第二次返回的是**当时那句话**，不是新造一句；③ PE 1（超时）也在叫停名单里。
    #[test]
    fn pairing_failures_never_retry_on_their_own() {
        let _serial = pair_serial();
        clear_pairing_stopped();

        // ---- ① PE 1：对端连 PAIR_REPLY 都不发（auth_reply 2 秒到点） ----
        let dir = temp_dir("stop-pe1");
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let silent_phone = thread::spawn(move || {
            let (mut sock, _) = silent.accept().unwrap();
            // 一个字节都不发，一直读到对端放弃（= 电脑超时后关连接），线程才不会挂着。
            let mut buf = [0u8; 256];
            while let Ok(n) = sock.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        });
        let device_pe1 = "192.168.3.106:5740";
        let mut io = TcpStream::connect(("127.0.0.1", silent_port)).unwrap();
        let first = intercept_at(
            &mut io,
            device_pe1,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(5),
            &dir,
        )
        .unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::TimedOut, "PE 1 应当是 TimedOut：{:?}", first);
        silent_phone.join().unwrap();
        let stopped = pairing_stopped_message(device_pe1).expect("PE 1（配对超时）也必须叫停这台设备");
        assert_eq!(stopped, first.to_string(), "存住的必须是当时那句话");
        let again = reconnect_and_expect_silence(device_pe1, &dir);
        assert_eq!(again.kind(), io::ErrorKind::PermissionDenied, "{:?}", again);
        assert_eq!(again.to_string(), stopped, "第二次数落要把原话还回去");
        let _ = fs::remove_dir_all(&dir);

        // ---- ② PE 7：对端直接回 ABORT（码 7 = 试太多次） ----
        let dir = temp_dir("stop-pe7");
        let aborter = TcpListener::bind("127.0.0.1:0").unwrap();
        let aborter_port = aborter.local_addr().unwrap().port();
        let phone = thread::spawn(move || {
            let (mut sock, _) = aborter.accept().unwrap();
            // 先读完 HELLO，再回 ABORT —— 顺序反了电脑那边看到的是"协议错位"。
            let _ = message::read_message(&mut sock);
            let _ = sock.write_all(&message::encode_abort(PairError::TooManyAttempts));
            let _ = sock.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let device_pe7 = "192.168.3.107:5740";
        let mut io = TcpStream::connect(("127.0.0.1", aborter_port)).unwrap();
        let first = intercept_at(
            &mut io,
            device_pe7,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(5),
            &dir,
        )
        .unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::PermissionDenied, "{:?}", first);
        phone.join().unwrap();
        let stopped = pairing_stopped_message(device_pe7).expect("PE 7 必须叫停这台设备");
        let again = reconnect_and_expect_silence(device_pe7, &dir);
        assert_eq!(again.to_string(), stopped, "第二次数落要把原话还回去");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 真机缺陷的复现（2026-11-29 16:17）：用户点了取消，0.9 秒后又冒出一个新配对码 971085，
    /// 平板屏幕又弹一个"还剩 45 秒"的新框。
    ///
    /// 为什么重连**必须在新线程里做**：自动重连是另起一个连接线程（真机日志就是这么走的）。
    /// 用 thread_local 存"已停"那张票时，同线程的用例是绿的、真机是坏的 —— 所以这一条
    /// 一旦退回 thread-local，只有"新线程重连"能把它测红。
    #[test]
    fn cancelled_device_gets_zero_bytes_when_another_thread_reconnects() {
        let _serial = pair_serial();
        clear_pairing_stopped();
        let dir = temp_dir("stop-x-thread");
        let device = "192.168.3.117:5740";
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();

        // 电脑交出去的所有配对码：重连时"不许产生新码"就靠它数（码只从握手内部出来）。
        let codes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let reporter: Arc<dyn Fn(&str, &str) + Send + Sync> = {
            let codes = Arc::clone(&codes);
            Arc::new(move |_device: &str, code: &str| {
                codes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(code.to_string())
            })
        };
        /// 用例结束（含 panic）就注销出口，别把回调留给同进程的其它用例。
        struct SasHook;
        impl Drop for SasHook {
            fn drop(&mut self) {
                set_sas_reporter(None);
            }
        }
        let _hook = SasHook;
        set_sas_reporter(Some(reporter));

        // ---- ① 线程 A：配对等待中，用户在界面上点了「取消」 ----
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone_thread = phone_waiting_for_user(listener, phone);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let clicker = thread::spawn(|| {
            thread::sleep(Duration::from_millis(600));
            request_abort_for(device);
        });
        let first = intercept_at(
            &mut io,
            device,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        clicker.join().unwrap();
        assert!(
            first.to_string().starts_with("已取消配对"),
            "用户自己点的取消不该被报成失败：{}",
            first
        );
        assert_eq!(
            phone_thread.join().unwrap(),
            Some(PairError::UserDeclined),
            "手机端必须收到 ABORT（码 3 用户拒绝）"
        );
        let stopped = pairing_stopped_message(device).expect("用户取消之后必须叫停这台设备");
        assert_eq!(stopped, first.to_string(), "存住的必须是当时那句话");
        let first_codes = codes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(first_codes.len(), 1, "第一次配对应当正好交出一个码：{:?}", first_codes);

        // ---- ② **真正新起一个线程**重连同一台设备（自动重连的形状） ----
        let watcher_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let watcher_port = watcher_listener.local_addr().unwrap().port();
        let watcher = thread::spawn(move || {
            let (mut sock, _) = watcher_listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
            let mut buf = [0u8; 64];
            sock.read(&mut buf).unwrap_or(0)
        });
        let dir_for_thread = temp_dir("stop-x-thread");
        // 新线程里重连：thread_local 的票在这里**不存在**，只有进程级按设备保存的那张能用。
        let reconnect = thread::spawn(move || {
            let mut io = TcpStream::connect(("127.0.0.1", watcher_port)).unwrap();
            intercept_at(
                &mut io,
                device,
                Gate {
                    enabled: true,
                    mode: Mode::RequestPairing,
                },
                PAIR_MIN_VERSION,
                Duration::from_secs(5),
                &dir_for_thread,
            )
            .map(|_| ())
        });
        let again = reconnect.join().unwrap().unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::PermissionDenied, "{:?}", again);
        assert_eq!(again.to_string(), stopped, "重连必须原样把当时那句话还回去");
        assert_eq!(
            watcher.join().unwrap(),
            0,
            "叫停之后又给对端发了字节 —— 这就是它 0.9 秒后冒出第二个码的原因"
        );
        let after = codes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(after, first_codes, "叫停之后不许再产生新的配对码");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 按设备隔离：取消 A 之后，B 必须**照常配对**（真机 16:2x：平板点了取消，手机也连不上）。
    #[test]
    fn cancelling_one_device_leaves_the_other_pairing_intact() {
        let _serial = pair_serial();
        clear_pairing_stopped();
        let dir = temp_dir("stop-per-device");
        let rng = SystemRandom::new();
        let device_a = "192.168.3.121:5740";
        let device_b = "192.168.3.122:5740";

        // ---- ① 设备 A 上点了取消 ----
        let (phone_a, _) = Identity::generate(&rng).unwrap();
        let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_a = listener_a.local_addr().unwrap().port();
        let phone_a_thread = phone_waiting_for_user(listener_a, phone_a);
        let mut io_a = TcpStream::connect(("127.0.0.1", port_a)).unwrap();
        let clicker = thread::spawn(|| {
            thread::sleep(Duration::from_millis(600));
            request_abort_for(device_a);
        });
        let _ = intercept_at(
            &mut io_a,
            device_a,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        clicker.join().unwrap();
        let _ = phone_a_thread.join().unwrap();
        assert!(
            pairing_stopped_message(device_a).is_some(),
            "取消 A 之后 A 必须被叫停"
        );
        assert!(
            pairing_stopped_message(device_b).is_none(),
            "取消 A 把 B 也一起停了 —— 真机上就是「取消了平板，手机也连不上」"
        );

        // ---- ② 设备 B 照常配对，而且要**完整走完**（不是"没被挡"就算数） ----
        let (phone_b, _) = Identity::generate(&rng).unwrap();
        let phone_b_fp = *phone_b.fingerprint();
        let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_b = listener_b.local_addr().unwrap().port();
        let phone_b_thread = phone_auth(listener_b, phone_b, None);
        let mut io_b = TcpStream::connect(("127.0.0.1", port_b)).unwrap();
        let keys = intercept_at(
            &mut io_b,
            device_b,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap();
        assert!(keys.is_some(), "B 必须拿到密钥（照常配对）");
        let (received, abort) = phone_b_thread.join().unwrap();
        assert!(abort.is_none(), "B 的手机侧收到了 ABORT：{:?}", abort);
        assert!(!received.is_empty(), "B 的手机侧一个字节都没收到");
        // B 的配对必须真的落盘：A 的取消不许影响 B 的信任记录。
        let saved = TrustStore::load(&dir.join(TRUST_FILE));
        assert!(saved.is_trusted(&phone_b_fp), "B 配对成功却没写进信任表");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 可解开：取消之后，用户再主动发起一次配对（GUI 点「配对手机…」/ CLI `--pair`）
    /// 必须能正常开始并完成。否则"点一次取消，这台设备就再也配不上"，用户只能重启程序。
    ///
    /// 这里走 `request_pairing()`（GUI 那个按钮）：它和 CLI 的 `set_pairing_mode(true)`
    /// 最终都调 `clear_pairing_stopped()`，而 CLI 那个是**进程级粘住**的开关，
    /// 在这个用例里掀起来会污染并行用例（那要再借一把全局锁），所以只钉 GUI 这条。
    #[test]
    fn user_initiated_pairing_reopens_after_a_cancel() {
        let _serial = pair_serial();
        clear_pairing_stopped();
        let dir = temp_dir("stop-reopen");
        let device = "192.168.3.123:5740";
        let rng = SystemRandom::new();

        // ---- ① 先取消一次：这台设备被叫停 ----
        let (phone, pkcs8) = Identity::generate(&rng).unwrap();
        let phone_fp = *phone.fingerprint();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone_thread = phone_waiting_for_user(listener, phone);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let clicker = thread::spawn(|| {
            thread::sleep(Duration::from_millis(600));
            request_abort_for(device);
        });
        let _ = intercept_at(
            &mut io,
            device,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        clicker.join().unwrap();
        let _ = phone_thread.join().unwrap();
        // 对照：叫停真的生效了（重连一个字节都发不出去）。
        let blocked = reconnect_and_expect_silence(device, &dir);
        assert_eq!(blocked.kind(), io::ErrorKind::PermissionDenied, "{:?}", blocked);

        // ---- ② 用户主动发起（GUI 的「配对手机…」） ----
        request_pairing();
        assert!(
            pairing_stopped_message(device).is_none(),
            "用户点了「配对手机…」之后必须能重新开始"
        );
        // 一次性的请求：用完取走，别留给并行用例。
        let _ = take_pairing_request();

        // ---- ③ 同一台设备（同一把身份密钥）重新配对，必须走完整条链路 ----
        let same_phone = Identity::from_pkcs8(&pkcs8, &rng).unwrap();
        assert_eq!(same_phone.fingerprint(), &phone_fp, "重建的必须还是那台设备");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone_thread = phone_auth(listener, same_phone, None);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let keys = intercept_at(
            &mut io,
            device,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap();
        assert!(keys.is_some(), "解开之后必须能正常配对");
        let (received, abort) = phone_thread.join().unwrap();
        assert!(abort.is_none(), "手机侧收到了 ABORT：{:?}", abort);
        assert!(!received.is_empty(), "手机侧一个字节都没收到");
        let saved = TrustStore::load(&dir.join(TRUST_FILE));
        assert!(saved.is_trusted(&phone_fp), "重新配对成功却没写进信任表");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- 「手机没开配对」：今天两次撞到的现场（2026-12-01 13:50 / 22:03） ----

    /// 手机侧：**收到 HELLO 之后一声不吭把连接关掉**。
    ///
    /// 这是今天真机上发生的事（老固件）：配对开关关着时配对段整个不参与，它把
    /// `PAIR_HELLO` 的前 4 个字节当「限速值」读 → implausible → 抛异常 → 关连接，
    /// 一个字节都不回。电脑这边只看到 `failed to fill whole buffer`。
    fn phone_hangs_up_after_hello(listener: TcpListener) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            {
                let mut recorded = RecordingStream {
                    inner: sock.try_clone().unwrap(),
                    received: &mut received,
                };
                let _ = message::read_message(&mut recorded);
            }
            // drop 就是 FIN：电脑那边读到的必须是 UnexpectedEof。
            drop(sock);
            received
        })
    }

    /// 手机侧：回一条 `REPLY { err, name }` 然后关连接（新固件的两端约定走这条）。
    fn phone_replies_then_closes(
        listener: TcpListener,
        phone: Identity,
        err: u8,
        name: &'static str,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let rng = SystemRandom::new();
            if !matches!(
                message::read_message(&mut sock),
                Ok(super::super::message::Incoming::Hello(_))
            ) {
                return;
            }
            let (_, eph_public) = super::super::ecdh::generate(&rng).unwrap();
            let reply = super::super::message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone.public(),
                nonce: [0x5au8; super::super::message::NONCE_LEN],
                name: name.to_string(),
                err,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            sock.flush().unwrap();
            let _ = sock.shutdown(std::net::Shutdown::Both);
        })
    }

    /// 两侧互信 + 电脑点「配对手机…」，而手机没开「配对与加密」—— 老固件只会关连接，
    /// 电脑这边看到 `failed to fill whole buffer`。
    ///
    /// 两条要求同时成立（2026-12-05 修正后的口径，见下）：
    ///   1. **不能**是 `PermissionDenied`：引擎那 250ms 的敲门只在"TCP 阶段"失败时重试
    ///      （`connect_stage`），`ConnectionAborted` 一次就跳出循环，不会刷屏；而
    ///      `PermissionDenied` 会被 `Attempt::Blocked` → `BlockedDevices` 按串号永久拉黑。
    ///   2. **不许写叫停表**：写了之后 `preflight` 会在版本交换前零字节拦死这台设备。
    ///
    /// 为什么口径变了（旧注释说"必须 PermissionDenied + 叫停"）：真机 2026-12-05 B1 ——
    /// 平板（App 里根本没有配对开关）只要在配对窗口期间被扫到一次，就永久出局，
    /// 连后来那次真实配对成功也救不回来，用户只能重启电脑端。现在它只表示"这次配不上"。
    #[test]
    fn peer_hanging_up_on_hello_is_a_conclusion_not_a_retry() {
        let _serial = pair_serial();
        let dir = temp_dir("hangup");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        // 两侧互信：这台手机本来就在电脑的信任表里（现场就是这样，而且它证明这条
        // 判断与「配没配过」无关 —— 触发条件是两端开关不一致，不是没配对）。
        let mut trust = TrustStore::empty().with_path(dir.join(TRUST_FILE));
        trust.add(*phone.fingerprint(), "Pixel-Wire", 1);
        trust.save().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_hangs_up_after_hello(listener);
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let device = "192.168.3.106:5740";
        let err = intercept_at(
            &mut io,
            device,
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        let _ = handle.join().unwrap();

        assert_eq!(
            err.kind(),
            io::ErrorKind::ConnectionAborted,
            "必须是「这次连不上」那一类（不是 PermissionDenied）：{}",
            err
        );
        assert!(
            is_peer_pairing_unavailable(&err),
            "引擎要能把这条认成「对端现在没开配对」：{}",
            err
        );
        assert!(
            err.to_string().contains("这台设备没有开启「配对与加密」"),
            "文案要指向「它没开开关」这件事，而不是「你操作错了」：{}",
            err
        );
        assert!(
            err.to_string().contains("明文"),
            "要告诉用户（和后来接手的人）它之后会按明文连上：{}",
            err
        );
        // **不许**叫停（旧行为在这里写表 → 之后 preflight 零字节拦死，只能重启）。
        assert!(
            pairing_stopped_message(device).is_none(),
            "对端没开配对不是用户的决定，不许写进叫停表"
        );
        assert!(pairing_stopped_message("192.168.3.107:5740").is_none());
        clear_pairing_stopped();
        let _ = fs::remove_dir_all(&dir);
    }

    /// 新固件按约定回 `err=4` + name=「未开启配对」：同一个事实（对端现在没开配对），
    /// 但**同样不许停手**（真机 2026-12-05 B1：平板回的就是这一条）。
    #[test]
    fn peer_reply_pairing_off_is_the_agreed_conclusion() {
        let _serial = pair_serial();
        let dir = temp_dir("reply-off");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_replies_then_closes(listener, phone, 4, "未开启配对");
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut io,
            "192.168.3.108:5740",
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        let _ = handle.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(is_peer_pairing_unavailable(&err), "{}", err);
        assert_ne!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "不能是 PermissionDenied：引擎据此 Attempt::Blocked → BlockedDevices 永久拉黑"
        );
        assert!(
            pairing_stopped_message("192.168.3.108:5740").is_none(),
            "err=4 是「它现在不开」，不是「用户叫停」"
        );
        clear_pairing_stopped();
        let _ = fs::remove_dir_all(&dir);
    }

    /// 真·未知设备回的也是 `err=4`：**不能被上面的新判断吃掉**。
    ///
    /// 两种处置完全不同：这一条要用户「在电脑上点『配对手机…』」，而上一条要用户
    /// 「去手机上打开开关」。混了就是把用户引到错的一侧去操作。
    #[test]
    fn plain_unknown_device_reply_keeps_its_meaning() {
        let _serial = pair_serial();
        let dir = temp_dir("reply-unknown");
        let rng = SystemRandom::new();
        let (phone, _) = Identity::generate(&rng).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = phone_replies_then_closes(listener, phone, 4, "Pixel-Wire");
        let mut io = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let err = intercept_at(
            &mut io,
            "192.168.3.109:5740",
            Gate {
                enabled: true,
                mode: Mode::RequestPairing,
            },
            PAIR_MIN_VERSION,
            Duration::from_secs(10),
            &dir,
        )
        .unwrap_err();
        let _ = handle.join().unwrap();
        assert!(!is_peer_not_in_pairing(&err), "真·未配对不许被说成手机没开开关：{}", err);
        assert!(
            is_unpaired_device(&err),
            "真·未配对要继续按老语义处理（教用户点电脑上的『配对手机…』）：{}",
            err
        );
        assert!(err.kind() == io::ErrorKind::PermissionDenied);
        clear_pairing_stopped();
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- 版本不符：不许被当成配对问题（2026-12-06 现场） ----

    /// 那句话里两个数字都必须在场：用户看到「电脑 319 / 手机 309」才知道该换哪一端。
    #[test]
    fn version_mismatch_message_carries_both_numbers() {
        let text = protocol_version_mismatch_message(319, 309);
        assert!(text.starts_with(PROTOCOL_MISMATCH_HEAD), "{}", text);
        assert!(text.contains("电脑 319"), "{}", text);
        assert!(text.contains("手机 309"), "{}", text);
        assert!(text.contains("同一协议版本"), "{}", text);
    }

    /// 判据只认「InvalidData + 那句话」：别的错误一条都不许被它吃掉。
    #[test]
    fn version_mismatch_predicate_is_specific() {
        let mismatch = io::Error::new(
            io::ErrorKind::InvalidData,
            protocol_version_mismatch_message(319, 309),
        );
        assert!(is_protocol_version_mismatch(&mismatch));
        // 配对那两句是另外两件事，绝不能被当成版本不符。
        assert!(!is_protocol_version_mismatch(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            pairing_off_message()
        )));
        assert!(!is_protocol_version_mismatch(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            pairing_required_message(319)
        )));
        assert!(!is_protocol_version_mismatch(&pairing_unavailable_error(
            Mode::ConnectOnly,
            false
        )));
        // 同样是 InvalidData、但说的不是版本：不许误伤。
        assert!(!is_protocol_version_mismatch(&io::Error::new(
            io::ErrorKind::InvalidData,
            "the phone is not offering any network interface"
        )));
    }

    /// 版本不符不许被 map_first_frame_error 折成「对端要求配对」。
    ///
    /// 那条翻译器只认「版本交换后第一帧就断」（EOF/Reset/…）；版本帧是**读成功**、
    /// 值不对，所以它必须原样返回 —— 这正是两个 bug 的分界点。
    #[test]
    fn map_first_frame_error_leaves_version_mismatch_alone() {
        let mismatch = io::Error::new(
            io::ErrorKind::InvalidData,
            protocol_version_mismatch_message(319, 309),
        );
        let mapped = map_first_frame_error(mismatch, true, 319);
        assert_eq!(mapped.kind(), io::ErrorKind::InvalidData, "{:?}", mapped);
        assert!(is_protocol_version_mismatch(&mapped), "{}", mapped);
        assert!(!is_pairing_required(&mapped));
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
