//! 连接与接收的主循环，供 GUI / 命令行共用。
//!
//! 自适应连接顺序：
//! 1. 有 adb 设备（数据线）→ adb 端口转发 + 拉起手机服务，控制通道走 127.0.0.1；
//!    手机端会把所有网卡都报上来，电脑能连上的通道（USB + WIFI）会同时使用；
//! 2. 没有 adb 设备 → 用局域网广播发现手机，直接连它的 IP（只要同一 WIFI）；
//! 3. 也可以手动指定 IP。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::adb::{self, Adb};
use crate::discovery::{Discovery, DISCOVERY_PORT};
use crate::i18n::tr;
use crate::log;
use crate::receiver::Receiver;
use crate::session::{Session, SessionEnd};
use crate::util;

#[derive(Clone, Debug, PartialEq)]
pub enum EngineState {
    Stopped,
    /// 正在扫描设备 / 等待连接，附带一句说明
    Waiting(String),
    /// 已连上，附带通道名
    Connected(Vec<String>),
    /// 出错了，仍在重试
    Retrying(String),
    /// 手机明确拒了（没配对 / 被吊销 / 用户拒绝 / SAS 不符）：**这一轮不再自动重试**。
    ///
    /// 为什么必须和 Retrying 分开：这两种失败对用户的含义完全相反 ——
    /// Retrying 是「等它自己好」（网络暂时不通、手机还没起服务），界面上转个圈等着就行；
    /// Blocked 是「等一万年也不会好」，得人去手机上配对。混在 Retrying 里的后果是
    /// 每 3 秒被拒一次、日志刷屏、界面一直转，用户看不出该做什么。
    /// 判定依据只有 io::ErrorKind::PermissionDenied（见 pairing::wire::to_io_error），
    /// 超时/连接被拒/网络不可达都**不**属于这一类，照旧重试。
    Blocked(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConnectMode {
    /// 自动：adb 优先，其次局域网发现
    Auto,
    /// 只走局域网发现（测试 / 不想开 USB 调试时）
    Discovery,
    /// 直接连指定 IP
    Ip(IpAddr),
}

#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub mode: ConnectMode,
    pub port: u16,
    pub receive_dir: PathBuf,
    pub device: Option<String>,
    pub component: String,
    pub adb_path: Option<PathBuf>,
    /// 用来查找旁边目录里的 adb.exe
    pub adb_search_dir: PathBuf,
    /// 本机 adb 转发用的端口（多设备时每台不同，避免互相覆盖）
    pub local_port: u16,
    /// 已绑定具体设备（多设备会话）：不要再走"谁最近就联谁"的局域网发现回退，
    /// 否则两条会话可能抢同一台手机，互相把对方踢掉。
    pub pinned: bool,
}

pub type StateSink = Arc<dyn Fn(EngineState) + Send + Sync>;
/// 多设备：状态回调带上设备串号
pub type MultiStateSink = Arc<dyn Fn(&str, EngineState) + Send + Sync>;

/// 「这台设备被对端明确拒过（或被用户叫停过）」的台账：**不再自动重连**。
///
/// 为什么必须有它（真机 2026-11-29 09:01，用户点「取消配对」之后的 10 秒）：
/// `run_multi` 是"谁在 adb 列表里没线程就给谁起一个"的监督者，而 `run_auto` 在
/// `Attempt::Blocked` 之后只是**退出线程**。于是 800ms 后监督者又看到这台设备，再起一个
/// 线程、再连一次、再被拒一次 —— 那 10 秒里 `检测到手机` 10 行、建连 74 次。
/// 代价不只是日志：手机端每收到一次连接都要走一遍配对流程，**它那边的限流计数在涨**，
/// 用户看着是"点了取消，电脑还在敲门"。
///
/// 解开只有一个入口：用户主动发起配对（`pairing::wire::pairing_epoch()` 变了）。
/// 与 wire 里那张叫停表是同一条纪律 —— 不许按次数/时间自动解除。
///
/// # 为什么这里按串号，而 wire 那边按对端地址（两个 key 不许硬统一）
///
/// 这张表跑在 `adb.forward` 之前，那时 adb 已经报出了串号 —— **按串号比按地址稳**：
/// 同一台手机换 IP、换转发端口仍然算同一台，闩不会掉。wire 那张表跑在握手之前，
/// 手里只有 socket 对端地址（见 `pairing::wire::preflight` 的文档），按地址是唯一选择。
/// 两处能拿到的信息量本来就不同，合并必然有一边要编一个假 key（比如握手前拿地址冒充串号）。
#[derive(Debug, Default)]
struct BlockedDevices {
    /// 串号 → 停手时的"用户发起配对次数"
    seen: std::collections::HashMap<String, u64>,
}

impl BlockedDevices {
    /// 记下"这台在第 `epoch` 次用户发起配对之后被拒了"。
    fn note(&mut self, serial: &str, epoch: u64) {
        self.seen.insert(serial.to_string(), epoch);
    }

    /// 现在能不能给这台起会话线程。用户在此期间又发起过配对（序号变了）→ 解开并放行。
    fn may_spawn(&mut self, serial: &str, epoch: u64) -> bool {
        match self.seen.get(serial) {
            // 叫停之后用户没动过手：一次 TCP 都不许建
            Some(&blocked_at) if blocked_at == epoch => false,
            Some(_) => {
                self.seen.remove(serial);
                true
            }
            None => true,
        }
    }
}

/// 多设备监督者：为每台就绪设备各起一条独立会话线程（最多 max_devices 台）。
/// 单台设备的逻辑完全复用 run_auto，避免重写已验证的路径。
pub fn run_multi(
    options: EngineOptions,
    stop: Arc<AtomicBool>,
    max_devices: usize,
    on_state: MultiStateSink,
) {
    crate::webserve::init(&util::normalize_dir(&options.receive_dir));
    let limit = max_devices.clamp(1, 8);
    // 句柄旁边存"起它时的用户配对序号"：线程结束时才知道"它是不是在用户最近一次
    // 主动发起之后才被拒的"，从而决定要不要记进台账（见 BlockedDevices）
    let mut running: std::collections::HashMap<String, (thread::JoinHandle<bool>, u64)> =
        std::collections::HashMap::new();
    // 这一轮里已经起过会话线程的设备：再起就只是重连，不再打 info（见下）
    let mut spawned: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 网络会话被拒过一次之后就别反复重开，等新的扫码报到/配对发起
    let mut lan_gave_up = false;
    // 被拒过的设备：不再自动重连，直到用户主动发起配对
    let mut blocked = BlockedDevices::default();

    while !stop.load(Ordering::Relaxed) {
        // 收掉已经结束的会话，并**看它是怎么结束的**：
        // 被对端明确拒绝（PE 2/1/4/7、被吊销、没配对）→ 记进台账，别再起线程。
        let finished: Vec<String> = running
            .iter()
            .filter(|(_, (handle, _))| handle.is_finished())
            .map(|(serial, _)| serial.clone())
            .collect();
        for serial in finished {
            if let Some((handle, epoch)) = running.remove(&serial) {
                if serial == LAN_SESSION {
                    // 网络会话被对端明确拒绝时别每 800ms 重开一条线程：
                    // 等下一次扫码报到（或用户重新发起配对）再来。
                    lan_gave_up = handle.join().unwrap_or(false);
                    continue;
                }
                if handle.join().unwrap_or(false) {
                    log::debug(&format!(
                        "{} {}：等用户主动发起配对后才会再连",
                        tr("这台设备已停止重连", "stopped reconnecting to"),
                        serial
                    ));
                    blocked.note(&serial, epoch);
                }
            }
        }
        let epoch = crate::pairing::wire::pairing_epoch();

        let adb_now = Adb::detect(&options.adb_search_dir, options.adb_path.as_deref());
        if let Some(adb) = &adb_now {
            if let Ok(devices) = adb.list_devices() {
                let ready = adb::pick_devices(&devices, options.device.as_deref(), limit);
                for device in ready {
                    let serial = device.serial.clone();
                    if running.contains_key(&serial) {
                        continue;
                    }
                    // 被拒过、且用户之后没再主动发起配对：这台先别连。
                    // 注意这一步放在 adb.forward **之前** —— 端口转发本身也会惊动手机端。
                    if !blocked.may_spawn(&serial, epoch) {
                        continue;
                    }
                    let mut per_device = options.clone();
                    per_device.device = Some(serial.clone());
                    // 每台手机一个独立的本机转发端口（从 5750 起），否则互相覆盖
                    per_device.local_port = 5750 + running.len() as u16;
                    per_device.pinned = true;
                    let stop_for_device = Arc::clone(&stop);
                    let sink = {
                        let on_state = Arc::clone(&on_state);
                        let serial = serial.clone();
                        Arc::new(move |state: EngineState| on_state(&serial, state))
                            as StateSink
                    };
                    if spawned.contains(&serial) {
                        // 线程掉了又起来（设备在 adb 列表里闪、上一次 pick 失败等）：
                        // 原来每次都是 info，真机上见过 20 秒里刷 21 行，日志全被它占了。
                        log::debug(&format!(
                            "{} {}",
                            tr("重新连接设备", "reconnecting device"),
                            serial
                        ));
                    } else {
                        spawned.insert(serial.clone());
                        log::info(&format!("{} {}", tr("开始连接设备", "connecting device"), serial));
                    }
                    running.insert(
                        serial,
                        (
                            thread::spawn(move || {
                                let stop = stop_for_device;
                                let on_state = sink;
                                run_auto(&per_device, &stop, &on_state)
                            }),
                            epoch,
                        ),
                    );
                }
            }
        }

        // 网络会话：adb 这条路完全用不上的时候，得有人消费「局域网发现」和
        // 「扫码报到」进来的直连地址 —— 否则广播被掐的网络里扫码报到成功，电脑却不动。
        // 只在**一条设备会话都没有**时起，避免和正常的 USB 会话重复连同一台手机。
        let manual_pending = manual_peers_pending();
        if manual_pending {
            lan_gave_up = false;
        }
        if running.is_empty() && (adb_now.is_none() || manual_pending) && !lan_gave_up {
            if !spawned.contains(LAN_SESSION) {
                spawned.insert(LAN_SESSION.to_string());
                log::info(tr(
                    "没有可用的 adb 设备，改用局域网（广播 + 扫码报到）",
                    "no adb device, using LAN (discovery + QR report)",
                ));
            }
            let mut lan_options = options.clone();
            lan_options.device = None;
            let stop_for_lan = Arc::clone(&stop);
            // run_auto 要的是单设备 sink：把多设备那份包一层，设备名用 LAN_SESSION
            let sink = {
                let on_state = Arc::clone(&on_state);
                Arc::new(move |state: EngineState| on_state(LAN_SESSION, state)) as StateSink
            };
            running.insert(
                LAN_SESSION.to_string(),
                (
                    thread::spawn(move || run_auto(&lan_options, &stop_for_lan, &sink)),
                    epoch,
                ),
            );
        }

        // 800ms 扫一次 adb：拔插后能更快发现设备（原来 2 秒，插上要等一下才连）
        if !sleep_unless_stopped(&stop, Duration::from_millis(800)) {
            break;
        }
    }

    for (_, (handle, _)) in running {
        let _ = handle.join();
    }
    on_state("", EngineState::Stopped);
}

/// 阻塞运行接收循环，直到 stop 被置为 true。
pub fn run(options: EngineOptions, stop: Arc<AtomicBool>, on_state: StateSink) {
    crate::webserve::init(&util::normalize_dir(&options.receive_dir));
    // 单设备入口不需要那份"别再连"的台账：它本来就是一条线程跑到底，
    // 由 run_auto 自己在 Blocked 之后退出（多设备才需要 run_multi 记住这件事）。
    let _blocked = match options.mode {
        ConnectMode::Auto => run_auto(&options, &stop, &on_state),
        ConnectMode::Discovery => {
            run_discovery(&options, &stop, &on_state);
            false
        }
        ConnectMode::Ip(ip) => {
            run_ip(ip, &options, &stop, &on_state);
            false
        }
    };
    on_state(EngineState::Stopped);
}

fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    !stop.load(Ordering::Relaxed)
}

/// 重试退避：**1s → 2s → 4s → 8s → 15s 封顶**。
///
/// 以前是固定 1s 一次、无休止重试：日志被同一句话刷满，界面一直在转，用户以为程序在忙 ——
/// 实际上对端根本没起来。退避让「等它自己好」这类失败越来越安静，同时**不放弃**重试
/// （放弃重试是 `Attempt::Blocked` 的事，两者语义不同，见下面的注释）。
///
/// 纯计数实现、不读时钟：测试直接断言返回值序列，不用真等。
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub fn new() -> Self {
        Self { attempt: 0 }
    }

    /// 取下一档延迟并推进。序列：1s, 2s, 4s, 8s, 15s, 15s, …
    pub fn next_delay(&mut self) -> Duration {
        let shift = self.attempt.min(4);
        self.attempt = self.attempt.saturating_add(1);
        let ms = 1000u64.saturating_mul(1u64 << shift).min(15_000);
        Duration::from_millis(ms)
    }

    /// 成功了：下次失败从 1s 重新开始。
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }
}

/// 被手机明确拒绝时，日志抬头的第一句。
///
/// 两种 `PermissionDenied` 的含义完全不同，不能共用一句话：
///   * **对端要求配对**（3.8.0 之前是「静默断开 1 Hz 重试」，见 PAIRING-PLAN §3.1.1）；
///   * **PE 拒绝**（没配对/被吊销/用户拒绝/SAS 不符）。
fn refused_headline(err: &std::io::Error) -> &'static str {
    if crate::pairing::wire::is_pairing_required(err) {
        tr(
            "对端要求配对，本端未开启配对",
            "the peer requires pairing but pairing is off here",
        )
    } else if crate::pairing::wire::is_unpaired_device(err) {
        tr("本机开着配对，这台设备没配过", "pairing is on but this device is not paired")
    } else if crate::pairing::wire::is_user_cancelled(err) {
        tr("已取消配对", "pairing was cancelled")
    } else if crate::pairing::wire::is_peer_not_in_pairing(err) {
        // 电脑在配对模式、手机没进配对（开关关着是常见情况）：这不是「未配对」，
        // 那句日志抬头会把人引到错误的方向（去点「配对手机…」，可他已经点了）。
        tr(
            "手机没有进入配对（它的「配对与加密」开关多半是关的）",
            "the phone did not enter pairing (its pairing switch is probably off)",
        )
    } else {
        tr(
            "无线连接被手机拒绝（未配对）",
            "phone refused the wireless link (not paired)",
        )
    }
}

/// 界面上「不会自动重试」那句话。
///
/// 「对端要求配对」这条的文案由 session 侧写好（含 `--pair` 与「配对与加密」两个关键词），
/// **原样显示**：那句话本身就是给用户看的，再套一层反而把可操作信息丢了。
fn blocked_message(err: &std::io::Error) -> String {
    // 三种带动作句的错误原样显示：对端要求配对（教他加 --pair）、
    // 本机开着配对但这台没配过（教他点「配对手机…」）、用户自己点了取消。
    // 套模板会把"该点哪儿"这层信息丢掉。
    if crate::pairing::wire::has_actionable_message(err) {
        err.to_string()
    } else {
        tr(
            "这台手机还没有和本机配对，已拒绝无线连接，不会自动重试",
            "this phone is not paired with this computer; the wireless link was refused and will not be retried",
        )
        .to_string()
    }
}

enum Attempt {
    /// 没有可用的 adb 设备（没插线 / 没授权）
    NoDevice,
    /// 跑完了一次会话
    Ran,
    /// 尝试失败，稍后重试
    Retry,
    /// 绑定过的设备已经从 adb 列表里消失（拔线/换机）→ 结束这台设备的会话
    Gone,
    /// 手机拒绝连接（没配对）：这一轮到此为止，别再按节拍重连
    Blocked,
}

/// 连续几次「连上后立刻断开」就停手给结论（见 `AdbCycle::handshake_fails`）。
///
/// 三次配合外面的退避（1s→2s→4s）大约是 7 秒：足够排除一次网络抖动，
/// 又不会让用户在「配对手机…」窗口前干等。
const HANDSHAKE_FAIL_LIMIT: u32 = 3;

struct AdbCycle {
    fresh_sent_for: Option<String>,
    last_ensure: Instant,
    last_notice: Option<String>,
    /// 这台设备之前成功出现过；之后再从 adb 列表里消失就结束会话
    seen: bool,
    /// 上一次启动手机端服务是否成功：失败了就 2 秒重试一次，别等 10 秒
    last_start_ok: bool,
    /// 上一次打印「adb 连接没成功」的时间，避免每秒刷一行
    last_fail_log: Instant,
    /// 上一次「连不上」的原因。**同一个原因只打一次**（换了原因立刻打）——
    /// 1 Hz 重试时同一句话会把日志刷满，用户看不出「到底有没有变化」。
    last_fail_reason: Option<String>,
    /// 这一轮「开始接收」里已经连上过手机了。连上过之后再断开（用户在手机上点「停止服务」
    /// 是最常见的情况）就不再自动拉起手机端服务 —— 否则手机上刚变「启动服务并等待连接」，
    /// 两三秒后又被电脑拉回来，用户看到的是「点了停止却停不下来」。
    /// 只在「还没连上过」时自动拉起（刚点开始接收 / 刚插上线，方便用户不用去碰手机）。
    connected_once: bool,
    /// 「手机端已停止服务」这条提示已经发给界面了吗（避免每个轮次重复刷）
    stop_notice_shown: bool,
    /// 手机端接收服务连续启动失败的次数（一旦连上就清零）。
    /// 攒到三次还不行就不干等了 —— 退到「直接把 App 拉起来」，见 ensure_service。
    start_fails: u32,
    /// 上一次在手机上拉起 App 的时间。有冷却，别每轮（2~3 秒）都在用户手机上弹一次窗口。
    last_app_launch: Option<Instant>,
    /// 拉起 App 也失败了几次。到 3 次就不再弹了，改成在界面上告诉用户自己去点一下。
    app_launch_fails: u32,
    /// 「请在手机上打开 App」这句提示已经发给界面了吗（避免每 10 秒重刷一遍）
    app_hint_shown: bool,
    /// 连续几次「TCP 连上了、但交换没说几句就断」。
    ///
    /// 为什么要单独数：`ConnectionRefused`（手机端服务还没 listen）是**建连阶段**的事，
    /// 值得在 3 秒窗口里每 250ms 再敲一次门；而「连上了又断」敲多少次都是同一句话。
    /// 真机 2026-12-01 22:03（电脑在配对模式、手机「配对与加密」关着）就是后者：
    /// 21 秒建了 40 次连、一个配对码都没出，用户什么都没看到。攒到 3 次就给结论并停手。
    handshake_fails: u32,
}

impl AdbCycle {
    fn new() -> Self {
        AdbCycle {
            fresh_sent_for: None,
            last_ensure: Instant::now(),
            last_notice: None,
            seen: false,
            last_start_ok: true,
            last_fail_log: Instant::now() - Duration::from_secs(60),
            last_fail_reason: None,
            connected_once: false,
            stop_notice_shown: false,
            start_fails: 0,
            last_app_launch: None,
            app_launch_fails: 0,
            app_hint_shown: false,
            handshake_fails: 0,
        }
    }

    /// 把手机端接收服务拉起来。拉不起来就退一步把 App 自己拉起来。
    ///
    /// 真机上遇到过：`am start-foreground-service` 回
    /// `Error: Not found; no service started.`（App 被系统收掉之后），之后每 2~3 秒
    /// 重试一次全是同一个失败，界面永远停在「等待手机连接」。用户手动点一下图标就正常，
    /// 所以这里替用户点那一下：第二次失败开始尝试 `am start`，15 秒冷却，最多 3 次。
    ///
    /// 返回 true 表示这次 am 明确说服务起来了。
    fn ensure_service(&mut self, adb: &Adb, serial: &str, component: &str, fresh: bool) -> bool {
        let (ok, text) = adb
            .start_service(serial, component, fresh)
            .unwrap_or_else(|e| (false, e.to_string()));
        if ok {
            self.start_fails = 0;
            self.app_launch_fails = 0;
            return true;
        }
        self.start_fails += 1;
        if self.start_fails == 1 {
            log::warn(&format!(
                "{} {} {}",
                tr("无法启动手机端接收服务：", "cannot start the phone service:"),
                component,
                text.lines().next().unwrap_or("")
            ));
        }
        let cooled = self
            .last_app_launch
            .map(|t| t.elapsed() >= Duration::from_secs(15))
            .unwrap_or(true);
        // 连续三次（≈6~9 秒）都拉不起来才动手：这条 am 偶发失败一两次、下一轮自己就好了，
        // 没必要为了一次抖动就在用户手机上弹窗口。
        if self.start_fails >= 3 && cooled && self.app_launch_fails < 3 {
            let package = component.split('/').next().unwrap_or(component);
            match adb.launch_app(serial, package) {
                Ok((true, _)) => {
                    log::info(tr(
                        "手机端接收服务起不来，改为在手机上打开 App",
                        "cannot start the phone service, opening the app on the phone instead",
                    ));
                    self.start_fails = 0;
                }
                other => {
                    let reason = match other {
                        Ok((_, text)) => text.lines().next().unwrap_or("").to_string(),
                        Err(e) => e.to_string(),
                    };
                    self.app_launch_fails += 1;
                    log::warn(&format!(
                        "{} {}",
                        tr("在手机上打开 App 也失败了：", "cannot open the app on the phone:"),
                        reason
                    ));
                }
            }
            self.last_app_launch = Some(Instant::now());
        }
        false
    }

    fn attempt(
        &mut self,
        options: &EngineOptions,
        adb: &Adb,
        stop: &Arc<AtomicBool>,
        on_state: &StateSink,
    ) -> Attempt {
        let devices = match adb.list_devices() {
            Ok(devices) => devices,
            Err(e) => {
                log::warn(&format!("adb devices: {}", e));
                return Attempt::Retry;
            }
        };
        let device = match adb::pick_device(&devices, options.device.as_deref()) {
            Ok(device) => device.clone(),
            Err(reason) => {
                // 不要清空 fresh_sent_for：设备短暂不可见时若清空，
                // 下次连上又会带 fresh=true 去重启手机端服务，
                // 两台设备同时在线时会互相把对方的服务顶掉，形成连接抖动。
                if self.last_notice.as_deref() != Some(reason.as_str()) {
                    let message = format!("{}（{}）", tr("等待手机连接", "waiting for a phone"), reason);
                    log::info(&message);
                    on_state(EngineState::Waiting(message));
                    self.last_notice = Some(reason);
                }
                // 绑定过的设备彻底从 adb 消失（拔线/换机）：结束这台设备的线程，
                // 让电脑端把它从设备列表里移除，而不是一直挂着等它回来
                if options.pinned && self.seen {
                    log::info(tr(
                        "设备已断开，移除这台设备的会话",
                        "device disappeared, removing its session",
                    ));
                    return Attempt::Gone;
                }
                return Attempt::NoDevice;
            }
        };
        self.last_notice = None;
        self.seen = true;

        if !adb.forward(&device.serial, options.local_port, options.port).unwrap_or(false) {
            let message = format!(
                "{} {}",
                tr("adb 端口转发失败", "adb port forward failed:"),
                device.serial
            );
            log::warn(&message);
            on_state(EngineState::Retrying(message));
            return Attempt::Retry;
        }

        let new_device = self.fresh_sent_for.as_deref() != Some(device.serial.as_str());
        if new_device {
            self.app_hint_shown = false;
            log::info(&format!("{} {}", tr("检测到手机", "detected phone"), device.serial));
            on_state(EngineState::Waiting(format!(
                "{} {}",
                tr("检测到手机", "detected phone"),
                device.serial
            )));
            self.last_start_ok = self.ensure_service(adb, &device.serial, &options.component, true);
            self.fresh_sent_for = Some(device.serial.clone());
            self.last_ensure = Instant::now();
            // 手机端从「服务被拉起」到「开始监听」还有一两百毫秒，刚插上线时更长。
            // 以前先睡 500ms，失败一次就退到局域网发现（那要等广播），用户看到的就是
            // 「插上好几秒才连上」。下面连 3 秒内每 250ms 重试一次 adb 通道。
            if !sleep_unless_stopped(stop, Duration::from_millis(200)) {
                return Attempt::Retry;
            }
        } else if self.connected_once {
            // 连上过又断了：不自动拉起手机端服务（用户点「停止服务」是明确意图），
            // 只被动重连 —— 手机上一点「启动服务」，下面这个循环一秒内就接上。
            if !self.stop_notice_shown {
                self.stop_notice_shown = true;
                on_state(EngineState::Waiting(tr(
                    "手机已断开，在手机上点「启动服务」后会自动连上",
                    "the phone disconnected; tap Start on the phone to reconnect",
                ).to_string()));
            }
        } else {
            // 这一轮还没连上过（刚点「开始接收」/ 刚插上线）：定期把手机端服务拉起来，
            // 用户不用去碰手机。间隔 3 秒（以前成功拉过一次之后就隔 10 秒，插上要等十几秒）。
            // 服务本来就活着时 am start-foreground-service 是个很快的空操作。
            // 注意：连上过、后来断开的情况走上面那一支，不在这里拉。
            let interval = if self.last_start_ok {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(2)
            };
            if self.last_ensure.elapsed() >= interval {
                self.last_start_ok =
                    self.ensure_service(adb, &device.serial, &options.component, false);
                self.last_ensure = Instant::now();
            }
        }

        // 插上就连接：3 秒内每 250ms 重试一次，别一次失败就退到局域网发现
        let deadline = Instant::now() + Duration::from_millis(3000);
        let mut last_error: Option<String> = None;
        loop {
            match Session::connect_with_local_port(
                IpAddr::from([127, 0, 0, 1]),
                options.port,
                options.local_port,
                &home_dir(options),
                0,
            ) {
                Ok(mut session) => {
                    session.device = device.serial.clone();
                    // 通道数必须跟着真连上的那几条走（见 attach_channel_sink）
                    attach_channel_sink(&mut session, on_state);
                    self.connected_once = true;
                    self.stop_notice_shown = false;
                    self.start_fails = 0;
                    self.handshake_fails = 0;
                    self.app_launch_fails = 0;
                    self.app_hint_shown = false;
                    report_connected(&session, on_state);
                    let end = run_session(&mut session, options, stop);
                    // 断开后立刻把界面切成「等手机点启动服务」：不能一直显示「已连接」，
                    // 那正是用户报的「手机点停止、电脑端毫无变化」。
                    let notice = match end {
                        SessionEnd::Shutdown => Some(tr(
                            "手机端已停止服务，在手机上点「启动服务」后会自动连上",
                            "the phone stopped the server; tap Start on the phone to reconnect",
                        )),
                        SessionEnd::Disconnected(_) => Some(tr(
                            "手机已断开，在手机上点「启动服务」后会自动连上",
                            "the phone disconnected; tap Start on the phone to reconnect",
                        )),
                        SessionEnd::Stopped => None,
                    };
                    if let Some(notice) = notice {
                        self.stop_notice_shown = true;
                        on_state(EngineState::Waiting(notice.to_string()));
                    }
                    return Attempt::Ran;
                }
                Err(e) => {
                    // 被手机明确拒了（没配对/被吊销）：再试一万次也是同一句话，
                    // 3000ms 那圈重试立刻退出，把话留给界面（日志留技术版，含 PE 码）。
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        log::warn(&format!(
                            "{} {}: {}",
                            refused_headline(&e),
                            device.serial,
                            e
                        ));
                        on_state(EngineState::Blocked(blocked_message(&e)));
                        return Attempt::Blocked;
                    }
                    last_error = Some(e.to_string());
                    // 「连不上」和「连上了、没说几句就断」是两件事，重试节奏必须分开：
                    //   * 前者（ConnectionRefused）多半是刚插上线、手机端服务还要一两百
                    //     毫秒才 listen，值得在这个 3 秒窗口里每 250ms 再敲一次门；
                    //   * 后者每 250ms 重敲一次不会变好，只会把日志刷成瀑布，而且每敲一次
                    //     手机端都要从头走一遍连接流程。真机 2026-12-01 22:03：电脑在配对
                    //     模式、手机没开「配对与加密」，21 秒 40 条建连、0 个配对码。
                    let connect_stage = e.kind() == std::io::ErrorKind::ConnectionRefused;
                    if !connect_stage {
                        self.handshake_fails += 1;
                        // 连续三次「连上了又断」：这已经不是抖动，是有东西一直在拒绝
                        // （最常见的就是两端配对开关不一致）。给一句人话然后停手 ——
                        // 和 PermissionDenied 同等处置，别再靠退避无限试探。
                        if self.handshake_fails >= HANDSHAKE_FAIL_LIMIT && crate::pairing::enabled()
                        {
                            let message = crate::pairing::wire::pairing_off_message();
                            log::warn(&format!(
                                "{}（连续 {} 次连上后立刻断开，最后一次：{}）",
                                message, self.handshake_fails, e
                            ));
                            on_state(EngineState::Blocked(message));
                            return Attempt::Blocked;
                        }
                    }
                    if !connect_stage
                        || Instant::now() >= deadline
                        || !sleep_unless_stopped(stop, Duration::from_millis(250))
                    {
                        break;
                    }
                }
            }
        }
        // 同一个原因只打一次（换了原因立刻打），另外仍然保留 10 秒节流：
        // 退避把重试间隔拉到 15 秒之后，这一行本来也不会再刷屏。
        let reason = last_error.unwrap_or_else(|| "timeout".to_string());
        let changed = self.last_fail_reason.as_deref() != Some(reason.as_str());
        if changed || self.last_fail_log.elapsed() >= Duration::from_secs(10) {
            log::info(&format!("adb 连接没成功（稍后重试）：{}", reason));
            self.last_fail_log = Instant::now();
            self.last_fail_reason = Some(reason);
        }
        // 一直连不上、手机上 App 也打不开：把真实原因说到界面上去。
        // 原来这里只有每 10 秒一行的日志，用户看到的是「检测到手机 … 等待中」一动不动，
        // 内容还是「adb 连接没成功」，既看不懂也不知道该做什么。
        if !self.connected_once && self.app_launch_fails >= 1 && !self.app_hint_shown {
            self.app_hint_shown = true;
            // 不写串号：界面上副标题是「手机名：<这句>」，一行放不下就被截成
            // 「请在手机…」，正好把该做的事截掉。手机名本来就已经显示了。
            let message = tr(
                "手机端没在运行，请在手机上打开「多轨快传」",
                "the phone app is not running, open it on the phone",
            )
            .to_string();
            log::info(&message);
            on_state(EngineState::Waiting(message));
        }
        Attempt::Retry
    }
}

/// 「网络会话」在多设备表里的键名：不来自 adb 的那条会话（局域网发现 / 扫码报到）。
const LAN_SESSION: &str = "__lan__";

/// 返回 `true` = 对端**明确拒绝**了这台设备（PE 2/1/4/7、被吊销、没配对），
/// 调用方（多设备监督者）据此**不再自动重连**它 —— 见 `BlockedDevices`。
fn run_auto(options: &EngineOptions, stop: &Arc<AtomicBool>, on_state: &StateSink) -> bool {
    let discovery = Discovery::shared(DISCOVERY_PORT);
    let adb = Adb::detect(&options.adb_search_dir, options.adb_path.as_deref());
    if let Some(adb) = &adb {
        log::debug(&format!("adb: {}", adb.path.display()));
        if let Err(e) = adb.start_server() {
            log::warn(&format!("adb start-server: {}", e));
        }
    } else {
        log::info(tr(
            "没有找到 adb，改用局域网发现",
            "adb not found, using LAN discovery",
        ));
    }
    let mut cycle = AdbCycle::new();
    // 失败退避：1s → 2s → 4s → 8s → 15s（连上就归零）。以前固定 1s，日志刷满还看不出变化。
    let mut backoff = Backoff::new();
    // 本轮是不是"被对端明确拒绝"了（不是"这次没连上"）：是的话这个函数返回 true，
    // 多设备监督者会把这台记进 BlockedDevices，不再自己重连。
    let mut blocked = false;

    while !stop.load(Ordering::Relaxed) {
        if let Some(adb) = &adb {
            match cycle.attempt(options, adb, stop, on_state) {
                Attempt::Ran => {
                    backoff.reset();
                    if !sleep_unless_stopped(stop, Duration::from_millis(500)) {
                        break;
                    }
                    continue;
                }
                Attempt::Retry => {
                    if !sleep_unless_stopped(stop, backoff.next_delay()) {
                        break;
                    }
                    // adb 不通时也给局域网发现一次机会
                }
                Attempt::NoDevice => {}
                Attempt::Gone => {
                    on_state(EngineState::Stopped);
                    break;
                }
                Attempt::Blocked => {
                    // 手机明确拒绝（没配对）：**结束这一轮**，别再 3 秒一次重连。
                    // 注意不发 Stopped：那会把界面上那句「还没配对」顶掉，用户又只剩
                    // 一个「已停止」看不懂。界面这句话由 AdbCycle::attempt 里发过。
                    blocked = true;
                    break;
                }
            }
        }

        match try_discovery(&discovery, options, stop, on_state, &mut backoff) {
            DiscoveryAttempt::Ran => {
                backoff.reset();
                continue;
            }
            // 局域网那边同样可能被拒：一样不再重试，别把 800ms 的节拍当心跳
            DiscoveryAttempt::Blocked => {
                blocked = true;
                break;
            }
            DiscoveryAttempt::NoPeer => {}
        }
        if !sleep_unless_stopped(stop, Duration::from_millis(800)) {
            break;
        }
    }
    blocked
}

fn run_discovery(options: &EngineOptions, stop: &Arc<AtomicBool>, on_state: &StateSink) {
    log::info(tr(
        "只使用局域网发现（UDP 广播）",
        "using LAN discovery only (UDP broadcast)",
    ));
    let discovery = Discovery::shared(DISCOVERY_PORT);
    let mut backoff = Backoff::new();
    while !stop.load(Ordering::Relaxed) {
        match try_discovery(&discovery, options, stop, on_state, &mut backoff) {
            DiscoveryAttempt::Ran => {
                backoff.reset();
                continue;
            }
            // 被手机拒了（没配对）：广播再发现同一台也只是再被拒一次
            DiscoveryAttempt::Blocked => break,
            DiscoveryAttempt::NoPeer => {}
        }
        if !sleep_unless_stopped(stop, Duration::from_millis(800)) {
            break;
        }
    }
}

/// 用发现的手机连一次的结果。
///
/// 为什么要三种而不是 bool：被手机拒绝（没配对）和「这次没连上」对调用方的要求
/// 完全不同 —— 前者必须停掉发现循环（再发现同一台也只会被再拒一次），
/// 后者照旧按 800ms 节拍继续找。
enum DiscoveryAttempt {
    NoPeer,
    Ran,
    Blocked,
}

/// 扫码报到之后要直连的对端：(IP, 手机监听端口)。
///
/// 为什么要有这条通道：平时靠 UDP 广播发现手机，可公司/学校的无线网常常把广播
/// 或组播掐掉（AP 隔离、多 VLAN），于是电脑永远「没发现手机」。扫码等于用户亲手
/// 把地址递给电脑，最准；引擎每一轮先看这里，再走广播发现。
static MANUAL_PEERS: OnceLock<Mutex<Vec<(IpAddr, u16)>>> = OnceLock::new();

fn manual_peers() -> &'static Mutex<Vec<(IpAddr, u16)>> {
    MANUAL_PEERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// GUI 在扫码报到成功时调用（webserve 的 /qr 回调里）。
pub fn push_manual_peer(ip: IpAddr, port: u16) {
    if let Ok(mut queue) = manual_peers().lock() {
        if !queue.iter().any(|(qip, qport)| *qip == ip && *qport == port) {
            // 注意这里写的是"加入队列"，不是"插到最前面"：实现是 push（FIFO）。
            // 以前那句日志说"最前面"，和代码不一致，排查时会误以为它跳过了队首。
            log::info(&format!("扫码配对：{}:{} 加入直连队列", ip, port));
            queue.push((ip, port));
        }
    }
}

/// 队列里还有没被消费的直连地址吗。
///
/// 给多设备监督者用：扫码报到塞进来的地址只有"某个会话线程在跑"时才会被取走，
/// 而监督者原本只在 adb 看得见设备时才起会话 —— 于是"adb 不可用 / 手机只走 Wi-Fi"
/// 的时候，报到成功了却没人去连（实测：2026-12-05 04:17，电脑日志停在
/// 「插到直连队列最前面」，之后再无下文）。
pub fn manual_peers_pending() -> bool {
    manual_peers().lock().map(|q| !q.is_empty()).unwrap_or(false)
}

fn take_manual_peer() -> Option<(IpAddr, u16)> {
    manual_peers().lock().ok().and_then(|mut q| {
        if q.is_empty() {
            None
        } else {
            Some(q.remove(0))
        }
    })
}

fn try_discovery(
    discovery: &Discovery,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
    backoff: &mut Backoff,
) -> DiscoveryAttempt {
    // 扫码报到过的先连：它比广播更可信，也免得广播被掐时一直「没发现手机」
    if let Some((ip, port)) = take_manual_peer() {
        log::info(&format!("{} {}:{}（扫码）", tr("直接连接", "connecting to"), ip, port));
        return try_connect(ip, port, options, stop, on_state, backoff);
    }
    let Some(peer) = discovery.best() else {
        return DiscoveryAttempt::NoPeer;
    };
    let message = format!(
        "{} {}:{}（{}）",
        tr("局域网发现手机", "found phone on LAN"),
        peer.ip,
        peer.port,
        peer.name
    );
    log::debug(&message);
    on_state(EngineState::Waiting(message));
    try_connect(peer.ip, peer.port, options, stop, on_state, backoff)
}

/// 连一台已知地址的手机，连上就一直跑到会话结束（和广播发现那条路完全同一套）。
fn try_connect(
    ip: IpAddr,
    port: u16,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
    backoff: &mut Backoff,
) -> DiscoveryAttempt {
    match Session::connect(ip, port, &home_dir(options), 0) {
        Ok(mut session) => {
            attach_channel_sink(&mut session, on_state);
            report_connected(&session, on_state);
            let end = run_session(&mut session, options, stop);
            if matches!(end, SessionEnd::Shutdown) {
                on_state(EngineState::Waiting(tr(
                    "手机端已停止服务，在手机上点「启动服务」后会自动连上",
                    "the phone stopped the server; tap Start on the phone to reconnect",
                ).to_string()));
            }
            DiscoveryAttempt::Ran
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                log::warn(&format!("{} {}: {}", refused_headline(&e), ip, e));
                on_state(EngineState::Blocked(blocked_message(&e)));
                return DiscoveryAttempt::Blocked;
            }
            // 连不上：按退避等（1s → 2s → … → 15s），别 1 Hz 刷同一句话
            log::debug(&format!("connect to discovered peer: {}", e));
            sleep_unless_stopped(stop, backoff.next_delay());
            DiscoveryAttempt::NoPeer
        }
    }
}

fn run_ip(ip: IpAddr, options: &EngineOptions, stop: &Arc<AtomicBool>, on_state: &StateSink) {
    log::info(&format!(
        "{} {}:{}",
        tr("直接连接", "connecting to"),
        ip,
        options.port
    ));
    on_state(EngineState::Waiting(format!("{} {}:{}", tr("连接", "connecting"), ip, options.port)));
    let mut last_warn = Instant::now() - Duration::from_secs(60);
    while !stop.load(Ordering::Relaxed) {
        match Session::connect(ip, options.port, &home_dir(options), 0) {
            Ok(mut session) => {
                attach_channel_sink(&mut session, on_state);
                report_connected(&session, on_state);
                if matches!(run_session(&mut session, options, stop), SessionEnd::Stopped) {
                    break;
                }
                if !sleep_unless_stopped(stop, Duration::from_millis(500)) {
                    break;
                }
            }
            Err(e) => {
                // 手机明确拒绝（没配对/被吊销）：3 秒一拍的自动重连到此为止。
                // 日志留技术版（io::Error 里带着 PE 码），界面只给人话。
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    log::warn(&format!("{} {}: {}", refused_headline(&e), ip, e));
                    on_state(EngineState::Blocked(blocked_message(&e)));
                    break;
                }
                if last_warn.elapsed() >= Duration::from_secs(10) {
                    let message = format!(
                        "{} {}: {}",
                        tr("连接失败，稍后重试", "connection failed, retrying"),
                        ip,
                        e
                    );
                    log::warn(&message);
                    on_state(EngineState::Retrying(message));
                    last_warn = Instant::now();
                }
                if !sleep_unless_stopped(stop, Duration::from_secs(3)) {
                    break;
                }
            }
        }
    }
}

/// 把「通道集合变了」接到界面上。
///
/// 为什么必须有这条回调：界面上那个「N 条通道」是用户判断「多轨有没有生效」的唯一依据。
/// 手机切换网卡（svc wifi disable/enable、开关蓝牙、USB 网络共享）之后，原来那几条
/// TCP 已经死了，只有当场把通道数改小，用户才不会看到「6 条通道、速度只有 2 条的
/// 水平」。
fn attach_channel_sink(session: &mut Session, on_state: &StateSink) {
    let on_state = Arc::clone(on_state);
    session.set_channels_sink(Arc::new(move |names: &[String]| {
        let names: Vec<String> = names.to_vec();
        if names.is_empty() {
            return;
        }
        log::warn(&format!(
            "{} {}",
            tr("通道数已更新：", "channels updated:"),
            names.join(", ")
        ));
        on_state(EngineState::Connected(names));
    }));
}

/// 连上了：报**真连上的通道**，不是手机报的网卡计划。
///
/// session.interfaces 是手机在握手时报的「我有哪些网卡」，电脑连不上的那些（不在同一
/// 网段、被防火墙挡掉、网卡刚刚已经死了）会走 skip 分支，压根没有 socket。以前这里
/// 取的是 interfaces，于是日志和界面都是 6 条，实际只有 2 条在跑 —— 用户报的
/// 「显示 6 条通道、速度只有 2 条的水平」就是这么来的。
fn report_connected(session: &Session, on_state: &StateSink) {
    let names = session.channel_names();
    let planned: Vec<String> = session.interfaces.iter().map(|i| i.name.clone()).collect();
    if planned.len() != names.len() {
        // 差额必须写进日志：真机上「网卡切换完只连上 2 条」全靠这一行才能一眼看出来。
        let missing: Vec<String> = planned
            .iter()
            .filter(|name| !names.contains(name))
            .cloned()
            .collect();
        log::warn(&format!(
            "{} {} {} {} {}{}",
            tr("手机报了", "the phone offered"),
            planned.len(),
            tr("张网卡，只连上", "interfaces but only"),
            names.len(),
            tr("条通道；没连上的：", "channel(s); not connected:"),
            missing.join(", ")
        ));
    }
    log::info(&format!(
        "{} {}",
        tr("已连接，通道：", "connected, channels:"),
        names.join(", ")
    ));
    on_state(EngineState::Connected(names));
}

/// 正在进行中的会话线程数。
///
/// PROGRESS 是全局单例（界面上只有一份进度），所以「会话结束要不要把进度清掉」
/// 不能只看自己这一条：多设备（run_multi）时任何一台断开都会走到 run_session
/// 的收尾，无条件 reset 会把**另一台正在传**的进度抹掉 —— 于是明细表整张退回
/// 「通道 1 / 通道 2 …」，进度条也归零。只在最后一个会话退出时才清。
static ACTIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);

fn run_session(session: &mut Session, options: &EngineOptions, stop: &Arc<AtomicBool>) -> SessionEnd {
    ACTIVE_SESSIONS.fetch_add(1, Ordering::SeqCst);
    // 进度按设备分开记：主界面每台设备那一行读的是 progress_for(串号)（gui_slint.rs 设备行），
    // 以前这里一律用 with_shared —— 它的键是固定的 "default"，
    // 于是 progress_for(真串号) 那份从来没人写，设备行永远显示「已接收 0 B · 0 个文件」。
    // 收块时本来就同时写「本设备」和「全局」两份（见 receiver.rs write_block 的进度上报），
    // 所以这里带上串号只是把「本设备」那份接到正确的键上，全局那份和界面大卡片不受影响。
    let receiver = {
        let dir = crate::webserve::current_dir();
        match options.device.as_deref() {
            Some(dev) if !dev.is_empty() => Arc::new(Receiver::with_device(dir, dev)),
            _ => Arc::new(Receiver::with_shared(dir)),
        }
    };
    let end = session.run(&receiver, stop);
    // 309：这台手机的队列快照跟着会话一起作废 —— 断线之后界面不该再挂着一排
    // 「等待中」的块（那些文件是上一次连接时排的，手机那边可能早换了队列）。
    // 键就是会话自己的串号，和 QUEUE_STATE 入库时用的是同一个。
    crate::queue::clear(&session.device);
    // 会话结束（断开/被停止/出错）：把还开着的文件句柄放掉、续传日志落盘，
    // 界面进度也复位，否则卡片上会一直挂着一个停住不动的假进度。
    //
    // 这里要传 true（保留）：掉线/被杀不是用户主动取消，半截文件留着，
    // 下次同一个文件还能续传。真正"删掉"只有两条路，都走 handle_receive 里的
    // finish_with(keep_incomplete = false)：手机端取消时选了「不保留进度」
    // （CANCEL_DISCARD），或电脑端在「当前文件」卡片上点「取消」再选「不保留」。
    if let Ok((kept, _lost)) = receiver.finish_with(true) {
        if kept > 0 {
            log::warn(&format!(
                "{} {}",
                tr(
                    "保留未接收完成的文件（可续传）：",
                    "kept incomplete files (resumable):"
                ),
                kept
            ));
        }
    }
    // 最后一个会话退出才清（见 ACTIVE_SESSIONS 的注释）。
    if ACTIVE_SESSIONS.fetch_sub(1, Ordering::SeqCst) == 1 {
        crate::receiver::PROGRESS.reset();
    }
    crate::session::reset_send_segments();
    match end {
        SessionEnd::Shutdown => {
            log::info(tr(
                "手机端已停止服务，等手机上重新点「启动服务」（不再自动拉起）",
                "the phone stopped the server; waiting for the phone to start it again",
            ));
            SessionEnd::Shutdown
        }
        SessionEnd::Disconnected(reason) => {
            log::warn(&format!("{} {}", tr("连接已断开：", "disconnected:"), reason));
            SessionEnd::Disconnected(reason)
        }
        SessionEnd::Stopped => SessionEnd::Stopped,
    }
}

pub fn home_dir(options: &EngineOptions) -> String {
    util::normalize_dir(&options.receive_dir)
        .to_string_lossy()
        .to_string()
}

/// 从配置构造运行参数。
pub fn options_from_config(
    config: &crate::config::Config,
    mode: ConnectMode,
    adb_search_dir: &Path,
) -> EngineOptions {
    EngineOptions {
        mode,
        port: config.port,
        receive_dir: config.receive_dir.clone(),
        device: config.device.clone(),
        component: config.service_component.clone(),
        adb_path: config.adb_path.clone(),
        adb_search_dir: adb_search_dir.to_path_buf(),
        local_port: config.port,
        pinned: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAIR_V: i32 = crate::pairing::wire::PAIR_MIN_VERSION;

    /// 直连队列：报到进来的地址要能被 `manual_peers_pending` 看见，重复报到不叠加。
    ///
    /// 这条判据被多设备监督者用来决定「要不要起一条网络会话」。之前没有它会出这么个 bug：
    /// 电脑上没有 adb（或手机只走 Wi-Fi、adb 看不见它）时，扫码报到成功了却没人去连 ——
    /// 2026-12-05 04:17 实测，日志停在「加入直连队列」之后再无下文。
    #[test]
    fn manual_peer_queue_reports_pending_until_taken() {
        while take_manual_peer().is_some() {}
        assert!(!manual_peers_pending(), "起手队列应该是空的");

        let ip: IpAddr = "192.168.3.117".parse().unwrap();
        push_manual_peer(ip, 5740);
        assert!(manual_peers_pending());

        // 同一台手机重复报到（用户又扫了一次）不该在队列里堆两条
        push_manual_peer(ip, 5740);
        assert_eq!(
            manual_peers().lock().unwrap().len(),
            1,
            "同一地址只留一条"
        );

        assert_eq!(take_manual_peer(), Some((ip, 5740)));
        assert!(!manual_peers_pending(), "取走之后不该还说有待处理");
    }

    /// 退避序列：1s → 2s → 4s → 8s → 15s 封顶，之后再怎么失败都是 15s。
    ///
    /// 断言的是 `next_delay()` 的返回值序列 —— 这个函数不读系统时钟、也不睡，
    /// 所以「用注入时钟别真等」在这里等于「纯计数」，测试毫秒级跑完。
    #[test]
    fn backoff_grows_then_caps() {
        let mut b = Backoff::new();
        let seq: Vec<u64> = (0..7).map(|_| b.next_delay().as_millis() as u64).collect();
        assert_eq!(seq, vec![1000, 2000, 4000, 8000, 15_000, 15_000, 15_000]);
        assert!(
            seq.windows(2).all(|w| w[0] <= w[1]),
            "重试间隔必须单调不减：{:?}",
            seq
        );
    }

    /// 连上之后重新从 1s 开始 —— 否则一次抖动会让后面每一轮都白等 15 秒。
    #[test]
    fn backoff_resets_after_success() {
        let mut b = Backoff::new();
        assert_eq!(b.next_delay().as_millis(), 1000);
        assert_eq!(b.next_delay().as_millis(), 2000);
        b.reset();
        assert_eq!(b.attempt(), 0);
        assert_eq!(b.next_delay().as_millis(), 1000);
    }

    /// 被对端拒过的设备**不许自动重连**：这是真机 2026-11-29 09:01 那 10 秒的直接结论
    /// （用户点了取消之后，10 秒里 `检测到手机` 10 行、建连 74 次，每次都撞在同一句
    /// 「已取消配对」上；手机端的限流计数一直在涨）。
    /// 解开只有一个入口：用户主动发起配对，也就是"用户配对序号"变了。
    #[test]
    fn blocked_device_is_not_reconnected_until_the_user_pairs_again() {
        const PHONE: &str = "192.168.3.117:37233";
        let mut blocked = BlockedDevices::default();
        blocked.note(PHONE, 7);
        // 监督者每 800ms 扫一次 adb：连着扫 25 轮都不许再给这台起线程
        for round in 0..25 {
            assert!(
                !blocked.may_spawn(PHONE, 7),
                "第 {} 轮扫描又给这台起线程了 —— 真机上就是「取消之后还在敲门」",
                round
            );
        }
        // 别的设备不受牵连（叫停按设备分）
        assert!(blocked.may_spawn("192.168.3.118:37233", 7));
        // 用户点了「配对手机…」→ 序号变了 → 这台重新可连
        assert!(
            blocked.may_spawn(PHONE, 8),
            "用户主动发起配对之后必须能重新连上"
        );
        // 解开之后不许又变回"停手"（台账已经清掉）
        assert!(blocked.may_spawn(PHONE, 8));
        assert!(blocked.may_spawn(PHONE, 9));
    }

    /// 「对端要求配对」这条例外：必须落在「不会自动重试」那一类，且文案里
    /// **同时**带 `--pair` 与「配对与加密」两个可操作关键词。
    #[test]
    fn pairing_required_message_is_actionable() {
        let err = crate::pairing::wire::map_first_frame_error(
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ),
            true,
            PAIR_V,
        );
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "必须是引擎会停下来问用户的那一类（Blocked），不能继续 1 Hz 重试"
        );
        let text = blocked_message(&err);
        assert!(text.contains("--pair"), "文案里要有可操作的入口：{}", text);
        assert!(
            text.contains("配对与加密"),
            "文案里要点名手机上那个开关：{}",
            text
        );
        assert!(crate::pairing::wire::is_pairing_required(&err));
        // 英文语境下也必须带同样的关键词（这条文案故意不走 tr：两句都能照做）
        assert!(text.contains("--pair"));
    }

    /// 判据不成立时**一个字都不改**：普通断线不能被说成「你手机开了配对」。
    #[test]
    fn ordinary_disconnect_is_not_blamed_on_pairing() {
        let eof = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof");
        // 1) 本端开了配对（--pair / 配置里开着）：不归这条判据管
        assert_eq!(
            crate::pairing::wire::map_first_frame_error(eof(), false, PAIR_V).kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        // 2) 对端版本太老：它根本没有配对能力，别冤枉它
        assert_eq!(
            crate::pairing::wire::map_first_frame_error(eof(), true, 309).kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        // 3) 不是断线类错误（超时）：原样返回
        assert_eq!(
            crate::pairing::wire::map_first_frame_error(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"),
                true,
                PAIR_V
            )
            .kind(),
            std::io::ErrorKind::TimedOut
        );
    }
}
