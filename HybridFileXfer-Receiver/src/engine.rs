//! 连接与接收的主循环，供 GUI / 命令行共用。
//!
//! 自适应连接顺序：
//! 1. 有 adb 设备（数据线）→ adb 端口转发 + 拉起手机服务，控制通道走 127.0.0.1；
//!    手机端会把所有网卡都报上来，电脑能连上的通道（USB + WIFI）会同时使用；
//! 2. 没有 adb 设备 → 用局域网广播发现手机，直接连它的 IP（只要同一 WIFI）；
//! 3. 也可以手动指定 IP。

use std::net::{IpAddr, SocketAddr};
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

#[derive(Clone)]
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
    /// CPUI 试用专用的进程内权威接收回执发布端。每个引擎代次只有一个
    /// 有界通道；克隆体共享它的 FIFO/序号，显式注入到本代次建立的每个
    /// Session。默认 Slint、CLI 与测试均为 `None`，不改变接收行为。
    #[cfg(feature = "cpui-pilot")]
    pub receive_observer: Option<crate::receive_terminal::Publisher>,
    /// CPUI 试用专用的进程内发送权威终态发布端。与接收回执是完全独立的
    /// 通道（自己的容量、FIFO 与序号）；只由生命周期层为每个真实引擎代次
    /// 创建并注入本代 Session。默认 `None` 时不发布、不改变任何发送行为。
    #[cfg(feature = "cpui-pilot")]
    pub send_observer: Option<crate::send_terminal::Publisher>,
    /// CPUI 试用专用的按轮发送只读遥测发布端（独立于全局 PROGRESS 与接收）。
    /// 仅生命周期层为每个真实代次创建；默认 None 时零发布、零行为变化。
    #[cfg(feature = "cpui-pilot")]
    pub send_progress_observer: Option<crate::send_progress::Publisher>,
}

impl std::fmt::Debug for EngineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("EngineOptions");
        debug
            .field("mode", &self.mode)
            .field("port", &self.port)
            .field("receive_dir", &self.receive_dir)
            .field("device", &self.device)
            .field("component", &self.component)
            .field("adb_path", &self.adb_path)
            .field("adb_search_dir", &self.adb_search_dir)
            .field("local_port", &self.local_port)
            .field("pinned", &self.pinned);
        #[cfg(feature = "cpui-pilot")]
        debug.field(
            "receive_observer",
            &self
                .receive_observer
                .as_ref()
                .map(|_| "<receive-terminal-publisher>"),
        );
        #[cfg(feature = "cpui-pilot")]
        debug.field(
            "send_observer",
            &self
                .send_observer
                .as_ref()
                .map(|_| "<send-terminal-publisher>"),
        );
        #[cfg(feature = "cpui-pilot")]
        debug.field(
            "send_progress_observer",
            &self
                .send_progress_observer
                .as_ref()
                .map(|_| "<send-progress-publisher>"),
        );
        debug.finish()
    }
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

/// 监督者要不要给这台设备再起一条会话线程。
///
/// 两个条件缺一不可：
///   1. **没在停止接收**。「停止接收」是用户的明确意图，任何"线程掉了就补一条"的
///      自动重拉都是错的 —— 用户点了停止，800ms 后电脑又自己连上来，他只会以为按钮坏了；
///   2. 这台没被明确拒过，或者用户之后又发起过配对（BlockedDevices::may_spawn）。
///
/// 单独摘出来是因为这条判断有三个很容易写错的输入（停止 / 台账 / 用户配对序号），
/// 而它每 800ms 就要做一次：真机上「点了取消还在敲门」和「配好一台另一台只能重启」
/// 都是这里判错的后果。回归测试直接断言这张真值表（见下面的测试）。
fn should_spawn(stop: bool, blocked: &mut BlockedDevices, serial: &str, epoch: u64) -> bool {
    !stop && blocked.may_spawn(serial, epoch)
}

/// 本机转发端口的账本：会话键（设备串号 / `LAN_SESSION`）→ 本机转发端口。
///
/// 为什么不能再用 `5750 + running.len()`（和上面那条「线程被别人的会话占住」是同一条
/// 路径上的毛病）：端口必须**唯一**，而 `running.len()` 只知道"有几条会话在跑"
/// 不知道"它们占的是哪几个号"。三台并存是 5750/5751/5752；中间那台掉线、又来一台新的，
/// 长度回到 2 —— 新来的就拿到 **5752，而 5752 还绑在第三台的 adb.forward 上**
/// （`adb forward` 是就地改绑，不报错、也不告诉第三台）。后果是第三台的控制通道被
/// 静默改绑到新设备：界面上看是"这台忽然连到了另一台手机"。
///
/// 所以端口从账本里挑"从 5750 起第一个没被别的会话占着的号"：不跳号、不越占、
/// 线程一收掉就把号还回来（反复插拔同一台不会把端口越推越高）。
#[derive(Debug, Default)]
struct PortLedger {
    used: std::collections::HashMap<String, u16>,
}

impl PortLedger {
    /// 给 `key` 一个本机转发端口：从 `start` 起取**第一个没被别的会话占着**的号。
    ///
    /// 只看"有几条在跑"是不行的（见上）：必须知道它们各自占的是哪个号。
    fn allocate(&mut self, key: &str, start: u16) -> u16 {
        // 同一个键又来一次（上一代线程已收掉、账本却还留着）：先结清，
        // 否则它会既占着旧号又拿新号 —— 旧号从此再也发不出去。
        self.used.remove(key);
        let mut taken: Vec<u16> = self.used.values().copied().collect();
        taken.sort_unstable();
        let mut port = start;
        for used in taken {
            if used == port {
                // 这个号有人占着：往后挪一格（挪到的那格可能也被占，循环里接着判）
                port = port.saturating_add(1);
            } else if used > port {
                // 后面的号只会更大，说明 `port` 这里就是空档
                break;
            }
        }
        self.used.insert(key.to_string(), port);
        port
    }

    /// 会话线程收掉了：把它占的号还回来（复用见测试）。
    fn release(&mut self, key: &str) {
        self.used.remove(key);
    }

    /// 某个键现在占着的端口（测试用）。
    #[cfg(test)]
    fn port_of(&self, key: &str) -> Option<u16> {
        self.used.get(key).copied()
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
    // 本机转发端口的账本（会话键 → 端口），线程收掉时把号还回来
    let mut ports = PortLedger::default();
    // 上一次已经发给界面的「配置里钉的串号没匹配上」那句话：同样的原因不重复发
    let mut pin_notice: Option<String> = None;
    // ADB 设备串号 → (查询时间, 该设备网络接口 IP 列表)。用来识别“同一台手机
    // 既走无线 ADB 又走局域网/扫码”造成的重复会话；5 秒缓存，避免每圈都跑 adb shell。
    let mut adb_ip_cache: std::collections::HashMap<String, (Instant, Vec<IpAddr>)> =
        std::collections::HashMap::new();
    // 已记录过“跳过重复 ADB 会话”的串号，避免每 800ms 刷日志。
    let mut duplicate_adb_logged: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    // 「连接方式 = 指定 IP」在界面上是个可选项，但这里过去只走 adb 枚举：用户填了 IP
    // 也照样只连 adb 列出来的手机 —— 没有 adb 的局域网（公司/学校）等于完全用不了。
    // 指定 IP 时直接连手机自己监听的端口（和 CLI 的 --ip 同一条路），一条会话，不要 adb。
    if let ConnectMode::Ip(ip) = options.mode {
        let key = SocketAddr::new(ip, options.port).to_string();
        let per_device = options.clone();
        let sink: StateSink = {
            let on_state = Arc::clone(&on_state);
            Arc::new(move |state: EngineState| on_state(&key, state))
        };
        log::info(&format!(
            "{} {}:{}",
            tr("直接连接（不经过 adb）", "connecting directly (no adb)"),
            ip,
            options.port
        ));
        run_ip(ip, &per_device, &stop, &sink, Some(&on_state));
        on_state("", EngineState::Stopped);
        return;
    }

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
                // 线程没了，它占的转发端口也就空了：还给账本，下一台/下一次重连可以复用
                ports.release(&serial);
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

        // 明确扫码优先于后台枚举，且不等待另一台设备的会话退出。
        if running.len() < limit {
            if let Some(peer) = take_manual_peer() {
                let key = SocketAddr::new(peer.ip, peer.port).to_string();
                // 同一台手机已经通过 ADB 连着时，扫码报到/局域网直连不能再开第二条
                // 会话——否则手机把同一台电脑算成两台，电脑也多出一台重复设备。
                let already_via_adb = running.keys().any(|key| {
                    if let Ok(addr) = key.parse::<SocketAddr>() {
                        addr.ip() == peer.ip
                    } else {
                        adb_ip_cache
                            .get(key)
                            .is_some_and(|(_, ips)| ips.contains(&peer.ip))
                    }
                });
                if already_via_adb {
                    log::info(&format!(
                        "扫码配对：{} 已通过 ADB 连接，跳过重复的局域网会话",
                        peer.ip
                    ));
                } else if !running.contains_key(&key) {
                    let mut qr_options = options.clone();
                    qr_options.device = Some(key.clone());
                    let qr_stop = Arc::clone(&stop);
                    let qr_state = Arc::clone(&on_state);
                    let session_key = key.clone();
                    running.insert(
                        key,
                        (
                            thread::spawn(move || {
                                let sink: StateSink =
                                    Arc::new(move |state| qr_state(&session_key, state));
                                if !matches!(
                                    run_qr_peer(peer, &qr_options, &qr_stop, &sink),
                                    DiscoveryAttempt::Blocked
                                ) {
                                    sink(EngineState::Stopped);
                                }
                                false
                            }),
                            epoch,
                        ),
                    );
                }
            }
        }

        // 本轮的 adb 设备就绪状态（下面 LAN 回退判定要用）。
        let mut adb_has_ready_device = false;
        let adb_now = Adb::detect(&options.adb_search_dir, options.adb_path.as_deref());
        if let Some(adb) = &adb_now {
            if let Ok(devices) = adb.list_devices() {
                let ready = adb::pick_devices(&devices, options.device.as_deref(), limit);
                // 钉了串号却一台都没匹配上时，过去这里既不记日志也不发状态：界面停在
                // 「未开始接收」，用户只看到「电脑端没连上手机」，不知道真正的原因是配置里
                // 钉着另一台（USB 串号换成无线 IP 串号以后就是这么突然失效的）。
                // 这里把「钉的是谁 / 现在有谁」说出来。**不自动改配置**：配置是用户的，
                // 悄悄改掉比报错更坏 —— 他下次自己查不出来为什么变成这样。
                let mismatch: Option<String> = if ready.is_empty() {
                    options
                        .device
                        .as_deref()
                        .map(str::trim)
                        .filter(|wanted| !wanted.is_empty())
                        .map(|wanted| {
                            let now: Vec<String> = devices
                                .iter()
                                .filter(|d| d.state == "device")
                                .map(|d| d.serial.clone())
                                .collect();
                            if now.is_empty() {
                                format!(
                                    "{} {}{}",
                                    tr("配置里指定的是", "pinned in config:"),
                                    wanted,
                                    tr(
                                        "，当前 adb 里没有任何手机（插线，或用「指定 IP」）",
                                        ", but adb lists no phone (plug in USB, or use \"set IP\")"
                                    )
                                )
                            } else {
                                format!(
                                    "{} {}{} {}",
                                    tr("配置里指定的是", "pinned in config:"),
                                    wanted,
                                    tr("，当前 adb 里是", ", adb currently lists"),
                                    now.join(" / ")
                                )
                            }
                        })
                } else {
                    None
                };
                match mismatch {
                    Some(reason) => {
                        if pin_notice.as_deref() != Some(reason.as_str()) {
                            log::info(&reason);
                            let key = options.device.as_deref().unwrap_or("").trim().to_string();
                            on_state(&key, EngineState::Waiting(reason.clone()));
                            pin_notice = Some(reason);
                        }
                    }
                    None => pin_notice = None,
                }
                // 这一轮 adb 是否真的交出了可用设备（不是“机器上有没有 adb.exe”）。
                // 手机/电脑重启后无线调试断开、adb devices 为空时，adb.exe 仍可能在 PATH 里；
                // 旧条件 `adb_now.is_none()` 会让多设备引擎永远不进入局域网发现。
                adb_has_ready_device = !ready.is_empty();
                for device in ready {
                    if running.len() >= limit {
                        break;
                    }
                    let serial = device.serial.clone();
                    if running.contains_key(&serial) {
                        continue;
                    }
                    // 被拒过、且用户之后没再主动发起配对：这台先别连。
                    // 注意这一步放在 adb.forward **之前** —— 端口转发本身也会惊动手机端。
                    if !should_spawn(stop.load(Ordering::Relaxed), &mut blocked, &serial, epoch) {
                        continue;
                    }
                    // 同一台手机可能同时通过 Wi-Fi 局域网（扫码/广播）和无线 ADB 出现。
                    // 用设备自己的非回环 IP 对照正在运行的 LAN 会话键 `ip:port`；
                    // 命中就跳过 ADB 会话，避免重复通道和“手机显示连了 2 台电脑”。
                    let now = Instant::now();
                    let ips = match adb_ip_cache.get(&serial) {
                        Some((queried_at, ips))
                            if now.duration_since(*queried_at) < Duration::from_secs(5) =>
                        {
                            ips.clone()
                        }
                        _ => {
                            let ips = adb.device_ips(&serial);
                            adb_ip_cache.insert(serial.clone(), (now, ips.clone()));
                            ips
                        }
                    };
                    let already_on_lan = running.keys().any(|key| {
                        key.parse::<SocketAddr>()
                            .ok()
                            .is_some_and(|addr| ips.contains(&addr.ip()))
                    });
                    if already_on_lan {
                        if duplicate_adb_logged.insert(serial.clone()) {
                            log::info(&format!(
                                "同一台手机已通过局域网连接，跳过重复的 ADB 设备 {}",
                                serial
                            ));
                        }
                        continue;
                    }
                    duplicate_adb_logged.remove(&serial);
                    let mut per_device = options.clone();
                    per_device.device = Some(serial.clone());
                    // 每台手机一个独立的本机转发端口（从 5750 起），否则互相覆盖。
                    // 号从账本里挑，不能按 running.len() 算 —— 见 PortLedger 的注释。
                    per_device.local_port = ports.allocate(&serial, 5750);
                    per_device.pinned = true;
                    let stop_for_device = Arc::clone(&stop);
                    let sink = {
                        let on_state = Arc::clone(&on_state);
                        let serial = serial.clone();
                        Arc::new(move |state: EngineState| on_state(&serial, state)) as StateSink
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
                        log::info(&format!(
                            "{} {}",
                            tr("开始连接设备", "connecting device"),
                            serial
                        ));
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

        // 普通 LAN 发现只在没有 adb 会话时回退；扫码队列始终由上面的监督者优先分派。
        // 关键：回退看的是“这一轮有没有就绪的 adb 设备”，不是“adb.exe 是否存在”。
        // 用户重启手机/电脑后无线调试断开，adb.exe 仍在 PATH 里但 adb devices 为空；
        // 旧实现要求 adb_now.is_none()，结果 PC 既不连 adb，也永远不监听局域网广播。
        let manual_pending = manual_peers_pending();
        if manual_pending {
            lan_gave_up = false;
        }
        let adb_present = adb_now.is_some();
        let adb_pinned = options
            .device
            .as_deref()
            .is_some_and(|serial| !serial.trim().is_empty());
        if should_start_lan_discovery(
            running.len(),
            adb_present,
            adb_has_ready_device,
            adb_pinned,
            manual_pending,
            lan_gave_up,
        ) {
            if !spawned.contains(LAN_SESSION) {
                spawned.insert(LAN_SESSION.to_string());
                if adb_present {
                    log::info(tr(
                        "没有可用的 adb 设备，改用局域网广播发现",
                        "no ready adb device, using LAN discovery",
                    ));
                } else {
                    log::info(tr(
                        "没有可用的 adb，改用局域网广播发现",
                        "no adb executable, using LAN discovery",
                    ));
                }
            }
            let lan_options = options.clone();
            let stop_for_lan = Arc::clone(&stop);
            let lan_state = Arc::clone(&on_state);
            running.insert(
                LAN_SESSION.to_string(),
                (
                    thread::spawn(move || run_multi_lan(&lan_options, &stop_for_lan, &lan_state)),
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
            run_ip(ip, &options, &stop, &on_state, None);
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

/// 这条连接失败要不要**永久停手**（`Attempt::Blocked` → 监督者记进 `BlockedDevices`，
/// 按串号拉黑，只有用户再发起一次配对才解开）。
///
/// 只有 `PermissionDenied`（对端明确拒绝，再试一万次还是同一句话）算。特别排除
/// 「这台设备现在没开配对」（`wire::is_peer_pairing_unavailable`）：那不是拒绝，是
/// "它这个功能现在不可用"——配对窗口关掉之后它会照旧用明文连上。拉黑它等于
/// "只能重启电脑端"（2026-12-05 真机 B1：配好 Redmi 之后小米平板被永久拦住）。
fn is_permanent_refusal(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        && !crate::pairing::wire::is_peer_pairing_unavailable(err)
}

/// 连续几次「连上后立刻断开」就该停手（`Attempt::Blocked`）。
///
/// 「这台设备没开配对」不算在内：窗口开着的时候它每轮都会以同一个原因失败一次，
/// 攒到三次就永久停手，用户看到的就是"配好一台，另一台只能重启才连得上"。
fn gives_up_after_handshake_fails(fails: u32, err: &std::io::Error) -> bool {
    fails >= HANDSHAKE_FAIL_LIMIT
        && crate::pairing::enabled()
        && !crate::pairing::wire::is_peer_pairing_unavailable(err)
        // 版本不符与配对开关毫无关系，但它**看起来**一样：都是「连上了、说了几句、被关掉」。
        // 上面 attempt() 已经提前把它分流出去了，这里再挡一道 —— 将来若有别的路径
        // 漏进来，用户也不会看到那句把人引向错方向的「手机没有开启配对」。
        && !crate::pairing::wire::is_protocol_version_mismatch(err)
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
        tr(
            "本机开着配对，这台设备没配过",
            "pairing is on but this device is not paired",
        )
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
                tr(
                    "无法启动手机端接收服务：",
                    "cannot start the phone service:"
                ),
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
                        tr(
                            "在手机上打开 App 也失败了：",
                            "cannot open the app on the phone:"
                        ),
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
                    let message = format!(
                        "{}（{}）",
                        tr("等待手机连接", "waiting for a phone"),
                        reason
                    );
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

        if !adb
            .forward(&device.serial, options.local_port, options.port)
            .unwrap_or(false)
        {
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
            log::info(&format!(
                "{} {}",
                tr("检测到手机", "detected phone"),
                device.serial
            ));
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
                on_state(EngineState::Waiting(
                    tr(
                        "手机已断开，在手机上点「启动服务」后会自动连上",
                        "the phone disconnected; tap Start on the phone to reconnect",
                    )
                    .to_string(),
                ));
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
            match Session::connect_with_local_port_device(
                IpAddr::from([127, 0, 0, 1]),
                options.port,
                options.local_port,
                &home_dir(options),
                0,
                Some(crate::ratelimit::device_limit(&device.serial)),
            ) {
                Ok(mut session) => {
                    session.device = device.serial.clone();
                    #[cfg(feature = "cpui-pilot")]
                    {
                        session.receive_observer = options.receive_observer.clone();
                        session.send_observer = options.send_observer.clone();
                        session.send_progress_observer = options.send_progress_observer.clone();
                    }
                    // 通道数必须跟着真连上的那几条走（见 attach_channel_sink）
                    attach_channel_sink(&mut session, on_state);
                    self.connected_once = true;
                    self.stop_notice_shown = false;
                    self.start_fails = 0;
                    self.handshake_fails = 0;
                    self.app_launch_fails = 0;
                    self.app_hint_shown = false;
                    report_connected(&session, on_state);
                    let end = run_session(&mut session, stop);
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
                    // ---- 版本不符：照实说「电脑 319 / 手机 309」，别折成配对问题 ----
                    //
                    // 这条必须排在 is_permanent_refusal 之前、并且**当场 return**：
                    // 以前它落到下面那本 handshake_fails 台账里，连撞三次就被
                    // gives_up_after_handshake_fails 收走，报成「手机没有开启「配对与加密」」
                    // 并 Attempt::Blocked → BlockedDevices 按串号拉黑。用户照那句话去点手机
                    // 上的配对开关，点一万次也不会变好：真正要做的只有换掉其中一端。
                    //
                    // 处置：原样把两个数字给界面（Retrying = 出错但还在重试），
                    // 不计入 PAIR 叫停台账，也不 Blocked（换 APK 就能连上，不是被拒绝）。
                    if crate::pairing::wire::is_protocol_version_mismatch(&e) {
                        let message = e.to_string();
                        // 同一个原因只打一次日志：这条会按退避一直重试，别把它刷成瀑布。
                        if self.last_fail_reason.as_deref() != Some(message.as_str()) {
                            log::warn(&format!("{}（{}）", message, device.serial));
                            self.last_fail_reason = Some(message.clone());
                            self.last_fail_log = Instant::now();
                        }
                        on_state(EngineState::Retrying(message));
                        return Attempt::Retry;
                    }
                    // 被手机明确拒了（没配对/被吊销）：再试一万次也是同一句话，
                    // 3000ms 那圈重试立刻退出，把话留给界面（日志留技术版，含 PE 码）。
                    if is_permanent_refusal(&e) {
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
                        // 「这台设备现在没开配对」不进这本账：它不是抖动也不是拒绝，
                        // 窗口开着时它每轮失败一次，攒满三次就永久停手（真机 B1 正是如此）。
                        if !crate::pairing::wire::is_peer_pairing_unavailable(&e) {
                            self.handshake_fails += 1;
                        }
                        // 连续三次「连上了又断」：这已经不是抖动，是有东西一直在拒绝
                        // （最常见的就是两端配对开关不一致）。给一句人话然后停手 ——
                        // 和 PermissionDenied 同等处置，别再靠退避无限试探。
                        if gives_up_after_handshake_fails(self.handshake_fails, &e) {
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

/// 一条会话线程在一轮里「局域网回退」允许走到哪一步。
///
/// 为什么必须分档（真机 2026-12-05 run2 09:57:31.745 → 09:57:46.818）：多设备监督者
/// 给每台设备起的线程是 pinned 的，可 run_auto 在 adb 这一轮失败之后仍然无条件
/// 调 try_discovery。于是平板 a6eb08a5 这一轮以 ConnectionAborted（本机
/// secure_pairing=1、它没开「配对与加密」= transient）失败 —— 引擎照规矩退避重试，
/// 15 秒到点后 try_discovery 在广播里发现的是**另一台**手机（Redmi
/// 192.168.3.119:5740），这条线程就连过去、进 run_session 去服务别人的会话了。
/// 此后到日志结束（09:57:46 → 10:00:38，173 秒）它一次都没再试过平板：监督者只收
/// 「线程结束了没有」，线程还活着 → 不重起、不打一句日志 —— 用户看到的就是
/// 「会话线程静默消失、监督者不再重起」，同一段时间里把 secure_pairing 从 1 改回 0
/// 也不会触发重试，只能等另一条路径或重启。
///
/// 所以：**adb 这条路明明通**（设备在列表里、端口转发也建起来了）的时候，已绑定设备的
/// 线程只服务那一台，不按「谁最近就联谁」的广播去接别的手机；只有扫码报到这种
/// 「用户亲手把地址递过来」的直连地址照旧接收。adb 真的用不上（设备不在列表里）时
/// 仍然整档放开 —— 那是局域网回退本来的用途。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LanFallback {
    /// 扫码报到的直连地址 + UDP 广播发现（单设备入口、监督者的网络会话、adb 用不上时）
    Full,
    /// 只取扫码报到进来的直连地址（已绑定设备、且 adb 那条路是通的）
    ManualOnly,
}

/// 这一轮允许走到哪一档（见 LanFallback 的注释）。
///
/// 判据只有两条：**这条线程属于某一台设备**（pinned）吗、**adb 那条路通着**吗。
/// 两条都成立时它只服务那一台 —— 广播里那台"最近的手机"不是它的事；任何一台设备
/// 都不该由别的设备的线程去连。
fn lan_fallback(pinned: bool, adb_device_visible: bool) -> LanFallback {
    if pinned && adb_device_visible {
        LanFallback::ManualOnly
    } else {
        LanFallback::Full
    }
}

/// 多设备监督者这一轮要不要起「局域网广播发现」会话。
///
/// 真机现场（2026-12-31）：手机与电脑重启后无线调试断开，`adb.exe` 仍在 PATH 里，
/// `adb devices` 为空；旧实现把「adb 可执行文件存在」当成「adb 这条路可用」，
/// `adb_now.is_none()` 永远为假，多设备引擎既不连 adb、也从不进入局域网广播发现，
/// 日志里 0 次连接尝试，手机端只能干等。
///
/// 判据只看「这一轮有没有真的就绪的 adb 设备 / 会话」：
///   * `running_sessions == 0`：没有正在跑的会话（含 LAN 会话本身，防重复起）；
///   * `adb_has_ready_device == false`：这一轮 `adb devices` 没有可用设备（或命令失败）；
///   * 用户没有在配置里钉死某个 ADB 串号（钉死时绝不去连广播里的别的手机）；
///   * 没有待处理的扫码直连、没有因被拒而停手。
fn should_start_lan_discovery(
    running_sessions: usize,
    adb_present: bool,
    adb_has_ready_device: bool,
    adb_pinned: bool,
    manual_pending: bool,
    lan_gave_up: bool,
) -> bool {
    running_sessions == 0
        && !adb_has_ready_device
        && !(adb_present && adb_pinned)
        && !manual_pending
        && !lan_gave_up
}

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
    // adb 这条路上到底看不看得见设备（决定局域网回退开哪一档，见 LanFallback）。
    // 起手按"有 adb 就当看得见"：pinned 线程本来就是因为看得见才被监督者起出来的，
    // 先按窄的那一档走，第一轮 attempt 会把真实情况告诉我们。
    let mut adb_device_visible = adb.is_some();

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
                    adb_device_visible = true;
                    if !sleep_unless_stopped(stop, backoff.next_delay()) {
                        break;
                    }
                    // adb 不通时也给局域网发现一次机会
                }
                Attempt::NoDevice => adb_device_visible = false,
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

        // A pinned ADB worker reports to one serial-keyed card. The multi-device
        // supervisor alone dispatches QR connections under their actual LAN endpoints.
        if options.pinned {
            if !sleep_unless_stopped(stop, Duration::from_millis(800)) {
                break;
            }
            continue;
        }
        let lan = lan_fallback(options.pinned, adb_device_visible);
        match try_discovery(&discovery, options, stop, on_state, &mut backoff, lan) {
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
        // 这条路的存在意义就是「不靠 adb 也用得上」：整档放开
        let lan = lan_fallback(options.pinned, false);
        match try_discovery(&discovery, options, stop, on_state, &mut backoff, lan) {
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

// The supervisor slot is not a device identity; expose the actual peer endpoint.
fn run_multi_lan(
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &MultiStateSink,
) -> bool {
    let discovery = Discovery::shared(DISCOVERY_PORT);
    let mut backoff = Backoff::new();
    let mut previous = None::<String>;
    while !stop.load(Ordering::Relaxed) {
        if let Some(peer) = discovery.best() {
            let key = SocketAddr::new(peer.ip, peer.port).to_string();
            if previous.as_deref() != Some(&key) {
                if let Some(old) = previous.replace(key.clone()) {
                    on_state(&old, EngineState::Stopped);
                }
                let message = format!(
                    "{} {}:{}（{}）",
                    tr("局域网发现手机", "found phone on LAN"),
                    peer.ip,
                    peer.port,
                    peer.name
                );
                on_state(&key, EngineState::Waiting(message));
            }
            let notify = Arc::clone(on_state);
            let sink: StateSink = Arc::new(move |state| notify(&key, state));
            match try_connect(peer.ip, peer.port, options, stop, &sink, &mut backoff, None) {
                DiscoveryAttempt::Blocked => return true,
                DiscoveryAttempt::Ran => {
                    backoff.reset();
                    sink(EngineState::Stopped);
                    previous = None;
                }
                DiscoveryAttempt::NoPeer => {}
            }
        }
        if !sleep_unless_stopped(stop, Duration::from_millis(800)) {
            break;
        }
    }
    false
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

/// 一次扫码授权仅交给对应的一条直连，不影响其它连接的配对开关。
struct ManualPeer {
    ip: IpAddr,
    port: u16,
    secret: [u8; 32],
    expires: Instant,
}

static MANUAL_PEERS: OnceLock<Mutex<Vec<ManualPeer>>> = OnceLock::new();

fn manual_peers() -> &'static Mutex<Vec<ManualPeer>> {
    MANUAL_PEERS.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn push_manual_peer(ip: IpAddr, port: u16, secret: [u8; 32], expires: Instant) {
    if let Ok(mut queue) = manual_peers().lock() {
        queue.retain(|q| (q.ip, q.port) != (ip, port) && Instant::now() < q.expires);
        log::info(&format!("扫码配对：{}:{} 加入安全直连队列", ip, port));
        queue.push(ManualPeer {
            ip,
            port,
            secret,
            expires,
        });
    }
}

pub fn manual_peers_pending() -> bool {
    manual_peers()
        .lock()
        .map(|mut q| {
            q.retain(|peer| Instant::now() < peer.expires);
            !q.is_empty()
        })
        .unwrap_or(false)
}

fn take_manual_peer() -> Option<ManualPeer> {
    manual_peers().lock().ok().and_then(|mut q| {
        q.retain(|peer| Instant::now() < peer.expires);
        (!q.is_empty()).then(|| q.remove(0))
    })
}

fn run_qr_peer(
    peer: ManualPeer,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
) -> DiscoveryAttempt {
    if stop.load(Ordering::Relaxed) || Instant::now() >= peer.expires {
        return DiscoveryAttempt::NoPeer;
    }
    log::info(&format!("扫码：尝试安全连接 {}:{}", peer.ip, peer.port));
    try_connect(
        peer.ip,
        peer.port,
        options,
        stop,
        on_state,
        &mut Backoff::default(),
        Some(&peer.secret),
    )
}

fn try_discovery(
    discovery: &Discovery,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
    backoff: &mut Backoff,
    lan: LanFallback,
) -> DiscoveryAttempt {
    // 扫码报到过的先连：它比广播更可信，也免得广播被掐时一直「没发现手机」
    if let Some(ManualPeer {
        ip,
        port,
        secret,
        expires: _,
    }) = take_manual_peer()
    {
        log::info(&format!(
            "{} {}:{}（扫码）",
            tr("直接连接", "connecting to"),
            ip,
            port
        ));
        return try_connect(ip, port, options, stop, on_state, backoff, Some(&secret));
    }
    // 已绑定设备、且 adb 那条路通着：这条线程不该因为「广播里谁最近」去连别的手机
    // （那不是它负责的设备，而且会把这条线程卡进对方的会话里，见 LanFallback）。
    if lan == LanFallback::ManualOnly {
        return DiscoveryAttempt::NoPeer;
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
    try_connect(peer.ip, peer.port, options, stop, on_state, backoff, None)
}

/// 连一台已知地址的手机，连上就一直跑到会话结束（和广播发现那条路完全同一套）。
fn try_connect(
    ip: IpAddr,
    port: u16,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
    backoff: &mut Backoff,
    qr_secret: Option<&[u8; 32]>,
) -> DiscoveryAttempt {
    let key = SocketAddr::new(ip, port).to_string();
    let limit = crate::ratelimit::device_limit(&key);
    let connection = match qr_secret {
        Some(secret) => {
            Session::connect_qr_device(ip, port, &home_dir(options), secret, Some(limit))
        }
        None => Session::connect_with_device(ip, port, &home_dir(options), 0, limit),
    };
    match connection {
        Ok(mut session) => {
            session.device = key;
            #[cfg(feature = "cpui-pilot")]
            {
                session.receive_observer = options.receive_observer.clone();
                session.send_observer = options.send_observer.clone();
                session.send_progress_observer = options.send_progress_observer.clone();
            }
            attach_channel_sink(&mut session, on_state);
            report_connected(&session, on_state);
            let end = run_session(&mut session, stop);
            match end {
                SessionEnd::Shutdown => on_state(EngineState::Waiting(
                    tr(
                        "手机端已停止服务，在手机上点「启动服务」后会自动连上",
                        "the phone stopped the server; tap Start on the phone to reconnect",
                    )
                    .to_string(),
                )),
                // 局域网/扫码直连断开（例如手机传输入中切换网络）：不能把界面留在
                // “已连接/正在传输”。改成等待状态，让进度窗退出、界面显示可重试提示；
                // 旧的死会话已经被 session 的超时收尾释放，不会占着同一个地址阻止重连。
                SessionEnd::Disconnected(_) => on_state(EngineState::Waiting(
                    if qr_secret.is_some() {
                        tr(
                            "手机已断开；切网后请确认手机和电脑在同一网络，再重新扫码连接",
                            "the phone disconnected; on the new network scan the pairing code again to retry",
                        )
                    } else {
                        tr(
                            "手机已断开；切网后请确认手机和电脑在同一网络再重试",
                            "the phone disconnected; connect both devices to the same network and retry",
                        )
                    }
                    .to_string(),
                )),
                SessionEnd::Stopped => {}
            }
            DiscoveryAttempt::Ran
        }
        Err(e) => {
            if qr_secret.is_some() {
                let message = format!("扫码连接失败，请重新出码扫码：{e}");
                log::warn(&message);
                on_state(EngineState::Blocked(message));
                return DiscoveryAttempt::Blocked;
            }
            if is_permanent_refusal(&e) {
                log::warn(&format!("{} {}: {}", refused_headline(&e), ip, e));
                on_state(EngineState::Blocked(blocked_message(&e)));
                return DiscoveryAttempt::Blocked;
            }
            // 版本不符在发现路径上也要留下能读的一行（这条平时只记 debug，
            // 真机上出问题时 logcat/日志里得有「电脑 319 / 手机 309」这个事实）。
            if crate::pairing::wire::is_protocol_version_mismatch(&e) {
                log::warn(&e.to_string());
            }
            // 连不上：按退避等（1s → 2s → … → 15s），别 1 Hz 刷同一句话
            log::debug(&format!("connect to discovered peer: {}", e));
            sleep_unless_stopped(stop, backoff.next_delay());
            DiscoveryAttempt::NoPeer
        }
    }
}

fn run_ip(
    ip: IpAddr,
    options: &EngineOptions,
    stop: &Arc<AtomicBool>,
    on_state: &StateSink,
    multi_state: Option<&MultiStateSink>,
) {
    log::info(&format!(
        "{} {}:{}",
        tr("直接连接", "connecting to"),
        ip,
        options.port
    ));
    on_state(EngineState::Waiting(format!(
        "{} {}:{}",
        tr("连接", "connecting"),
        ip,
        options.port
    )));
    let mut last_warn = Instant::now() - Duration::from_secs(60);
    while !stop.load(Ordering::Relaxed) {
        if let Some(peer) = take_manual_peer() {
            if let Some(notify) = multi_state {
                let key = SocketAddr::new(peer.ip, peer.port).to_string();
                let notify = Arc::clone(notify);
                let sink: StateSink = Arc::new(move |state| notify(&key, state));
                if !matches!(
                    run_qr_peer(peer, options, stop, &sink),
                    DiscoveryAttempt::Blocked
                ) {
                    sink(EngineState::Stopped);
                }
            } else {
                run_qr_peer(peer, options, stop, on_state);
            }
            continue;
        }
        let key = SocketAddr::new(ip, options.port).to_string();
        let limit = crate::ratelimit::device_limit(&key);
        match Session::connect_with_device(ip, options.port, &home_dir(options), 0, limit) {
            Ok(mut session) => {
                session.device = key;
                #[cfg(feature = "cpui-pilot")]
                {
                    session.receive_observer = options.receive_observer.clone();
                    session.send_observer = options.send_observer.clone();
                    session.send_progress_observer = options.send_progress_observer.clone();
                }
                attach_channel_sink(&mut session, on_state);
                report_connected(&session, on_state);
                if matches!(run_session(&mut session, stop), SessionEnd::Stopped) {
                    break;
                }
                if !sleep_unless_stopped(stop, Duration::from_millis(500)) {
                    break;
                }
            }
            Err(e) => {
                // 版本不符：界面上要看到「电脑 319 / 手机 309」这句原文。
                // 这条和配对开关无关，所以既不算「被拒」，也不停手 —— 换掉一端就好。
                if crate::pairing::wire::is_protocol_version_mismatch(&e) {
                    let message = e.to_string();
                    log::warn(&format!("{} {}: {}", tr("连接", "connecting"), ip, message));
                    on_state(EngineState::Retrying(message));
                    if !sleep_unless_stopped(stop, Duration::from_secs(3)) {
                        break;
                    }
                    continue;
                }
                // 手机明确拒绝（没配对/被吊销）：3 秒一拍的自动重连到此为止。
                // 日志留技术版（io::Error 里带着 PE 码），界面只给人话。
                if is_permanent_refusal(&e) {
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

fn run_session(session: &mut Session, stop: &Arc<AtomicBool>) -> SessionEnd {
    ACTIVE_SESSIONS.fetch_add(1, Ordering::SeqCst);
    // 进度按设备分开记：主界面每台设备那一行读的是 progress_for(串号)（gui_slint.rs 设备行），
    // 以前这里一律用 with_shared —— 它的键是固定的 "default"，
    // 于是 progress_for(真串号) 那份从来没人写，设备行永远显示「已接收 0 B · 0 个文件」。
    // 收块时本来就同时写「本设备」和「全局」两份（见 receiver.rs write_block 的进度上报），
    // 所以这里带上串号只是把「本设备」那份接到正确的键上，全局那份和界面大卡片不受影响。
    let receiver = {
        let dir = crate::webserve::current_dir();
        if session.device.is_empty() {
            Arc::new(Receiver::with_shared(dir))
        } else {
            Arc::new(Receiver::with_device(dir, &session.device))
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
            log::warn(&format!(
                "{} {}",
                tr("连接已断开：", "disconnected:"),
                reason
            ));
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
        #[cfg(feature = "cpui-pilot")]
        receive_observer: None,
        #[cfg(feature = "cpui-pilot")]
        send_observer: None,
        #[cfg(feature = "cpui-pilot")]
        send_progress_observer: None,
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
        push_manual_peer(ip, 5740, [42; 32], Instant::now() + Duration::from_secs(60));
        assert!(manual_peers_pending());

        // 同一台手机重复报到（用户又扫了一次）不该在队列里堆两条
        push_manual_peer(ip, 5740, [42; 32], Instant::now() + Duration::from_secs(60));
        assert_eq!(manual_peers().lock().unwrap().len(), 1, "同一地址只留一条");

        let peer = take_manual_peer().expect("pending QR peer");
        assert_eq!((peer.ip, peer.port, peer.secret), (ip, 5740, [42; 32]));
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

    /// 「这台设备现在没开配对」**不是**永久拒绝：真机 2026-12-05 B1 的根因之一。
    ///
    /// 现场（run2 09:06:19）：配对窗口开着，平板回 `REPLY{err:4,"未开启配对"}`。wire 把它
    /// 折成 `PermissionDenied` → 引擎 `Attempt::Blocked` → 监督者把它记进 `BlockedDevices`
    /// 按串号拉黑；而 `BlockedDevices` 只在"用户又发起一次配对"时解开 —— 平板压根没有这个
    /// 开关，点了也没用。用户看到的就是"配好一台，另一台只能重启电脑端"。
    ///
    /// 现在 wire 给这种情况的是 `ConnectionAborted` + 一句可操作的话：引擎照旧退避重试，
    /// 窗口关掉之后同一台设备会走明文重连并连上。
    #[test]
    fn peer_pairing_unavailable_is_not_a_permanent_refusal() {
        use crate::pairing::handshake::Mode;
        for (mode, long_term) in [(Mode::RequestPairing, false), (Mode::ConnectOnly, true)] {
            let e = crate::pairing::wire::pairing_unavailable_error(mode, long_term);
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::ConnectionAborted,
                "不能是 PermissionDenied：BlockedDevices 只认它，一认就「只能重启」"
            );
            assert!(crate::pairing::wire::is_peer_pairing_unavailable(&e));
            assert!(
                !is_permanent_refusal(&e),
                "「对端现在没开配对」被引擎当成了永久拒绝：{e}"
            );
            // 也不许被当成"退明文"的内部信号：否则配对窗口里会静默降级成明文。
            assert!(!crate::pairing::wire::is_plaintext_fallback(&e), "{e}");
            // 没有被记进台账 → 监督者照旧会给它起会话线程（不是"只能重启"）。
            assert!(BlockedDevices::default().may_spawn("a6eb08a5", 7));
            let _ = mode;
        }
        // 对照：真·对端拒绝（未配对/被吊销/用户取消）仍然要停手。
        let refused = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "未完成配对");
        assert!(is_permanent_refusal(&refused));
    }

    // ---- 版本不符：不许折成「手机没有开启配对与加密」（2026-12-06 现场） ----
    //
    // 事故链条是这样的：3.9.1 的 APK 协议 309 / 电脑 319 → 手机回「版本不对」→
    // session 报 InvalidData → engine 把它记进 handshake_fails → 连撞三次 →
    // gives_up_after_handshake_fails 返回 true → 界面显示 pairing_off_message()
    // （「手机没有开启「配对与加密」，请先在手机上打开这个开关」）+ Attempt::Blocked
    // → BlockedDevices 按串号拉黑。用户照着那句话去点手机开关，点一万次也不会好。

    /// 版本不符**不是**永久拒绝：它既不该被 Blocked，也不该进 BlockedDevices。
    ///
    /// 换掉一端就能连上，所以它是「出错但还能重试」；一旦被拉黑，用户换完 APK
    /// 还得重启电脑端才认 —— 那等于把一次可修的版本错配变成一次事故。
    #[test]
    fn protocol_version_mismatch_is_not_a_permanent_refusal() {
        let mismatch = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            crate::pairing::wire::protocol_version_mismatch_message(319, 309),
        );
        assert!(crate::pairing::wire::is_protocol_version_mismatch(
            &mismatch
        ));
        assert!(
            !is_permanent_refusal(&mismatch),
            "版本不符被当成了永久拒绝（会按串号拉黑，换完 APK 也要重启）：{mismatch}"
        );
        // 监督者照旧会给它起会话线程（不会被 BlockedDevices 拦住）。
        assert!(BlockedDevices::default().may_spawn("a6eb08a5", 7));
        let _ = mismatch;
    }

    /// 「连撞三次就停手」这条兜底**不许**收走版本不符。
    ///
    /// 这条正是 3.9.1 事故里真正扣动扳机的那一句：不计入、也不许被这句兜底判停手。
    #[test]
    fn handshake_fail_streak_does_not_swallow_a_version_mismatch() {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::pairing::set_enabled_for_test(false);
            }
        }
        let _restore = Restore;
        crate::pairing::set_enabled_for_test(true);

        let mismatch = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            crate::pairing::wire::protocol_version_mismatch_message(319, 309),
        );
        for fails in [HANDSHAKE_FAIL_LIMIT, HANDSHAKE_FAIL_LIMIT + 10] {
            assert!(
                !gives_up_after_handshake_fails(fails, &mismatch),
                "连撞 {} 次就停手了：版本不符会被报成「手机没有开启配对」并永久拉黑",
                fails
            );
        }
        // 对照：别的「连上就断」照旧兜底（这条修复不许把既有兜底一起废掉）。
        let unexplained = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "boom");
        assert!(
            gives_up_after_handshake_fails(HANDSHAKE_FAIL_LIMIT, &unexplained),
            "普通的「连上就断」必须继续兜底，否则日志会被刷成瀑布"
        );
    }

    /// 「连撞三次就停手」这条兜底不许把上一条也算进去。
    ///
    /// 窗口开着的时候，那台设备每轮都会以同一个原因失败一次；要是按 3 次封禁，
    /// 用户会在配对窗口里丢设备（真机 B1 的第二种形态）。
    #[test]
    fn handshake_fail_streak_does_not_block_a_device_that_cannot_pair() {
        use crate::pairing::handshake::Mode;
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::pairing::set_enabled_for_test(false);
            }
        }
        let _restore = Restore;
        // `gives_up_after_handshake_fails` 只在"本端开着配对"时才有这一说
        crate::pairing::set_enabled_for_test(true);

        let pairing_off =
            crate::pairing::wire::pairing_unavailable_error(Mode::RequestPairing, false);
        for fails in [HANDSHAKE_FAIL_LIMIT, HANDSHAKE_FAIL_LIMIT + 10] {
            assert!(
                !gives_up_after_handshake_fails(fails, &pairing_off),
                "连撞 {} 次就停手了：「对端没开配对」不许进这本账（只能重启）",
                fails
            );
        }
        // 别的「连上就断」照旧兜底：那是真的没人应答/被中间件掐断。
        let unexplained = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "boom");
        assert!(gives_up_after_handshake_fails(
            HANDSHAKE_FAIL_LIMIT,
            &unexplained
        ));
        assert!(!gives_up_after_handshake_fails(
            HANDSHAKE_FAIL_LIMIT - 1,
            &unexplained
        ));
    }

    // ── 监督生命周期（真机 2026-12-05 run2 09:57:31 → 10:00:38）──────────────

    /// 回归：已绑定设备的会话线程不许因为「广播里谁最近」跑去做局域网发现。
    ///
    /// 现场（run2 09:57:31.745 → 09:57:46.818）：平板 a6eb08a5 这一轮以
    /// ConnectionAborted（本机 secure_pairing=1、它没开「配对与加密」）失败 ——
    /// 这是 transient，引擎照旧退避重试；15 秒到点（09:57:46.795）之后
    /// try_discovery 在广播里发现了**另一台**手机（Redmi 192.168.3.119:5740），
    /// 这条线程就连了过去（09:57:46.818）并进了 run_session。
    /// 此后到日志结束（10:00:38，173 秒）它一次都没再试过平板；监督者只收「线程
    /// 结束了没有」，线程活着 → 不重起、不打日志 —— 用户看到的就是「会话线程静默
    /// 消失，监督者不再重起」，同一段时间里把 secure_pairing 从 1 改回 0 也不会重试。
    #[test]
    fn pinned_device_thread_does_not_wander_off_to_another_phone() {
        assert_eq!(
            lan_fallback(true, true),
            LanFallback::ManualOnly,
            "已绑定设备、adb 又通着的时候还去做广播发现：这条线程会连上别的手机并卡进那场会话里，自己那台从此一次都不再试（真机 09:57:46 → 10:00:38，173 秒 0 次）"
        );
        // adb 真的用不上（设备不在列表里）：整档放开 —— 局域网回退本来的用途就是这个
        assert_eq!(lan_fallback(true, false), LanFallback::Full);
        // 单设备入口 / 监督者的网络会话：adb 用不上时这是唯一的路
        assert_eq!(lan_fallback(false, true), LanFallback::Full);
        assert_eq!(lan_fallback(false, false), LanFallback::Full);
    }

    /// 回归（2026-12-31 真机）：adb.exe 存在但 `adb devices` 为空（手机/电脑重启后
    /// 无线调试断开）时，多设备监督者必须进入局域网广播发现，不能因为
    /// `adb_now.is_some()` 就永远沉默。
    #[test]
    fn lan_discovery_starts_when_adb_exists_but_has_no_ready_device() {
        // 现场条件：adb 可执行文件在 PATH 里，设备列表为空 → 必须走 LAN 广播发现
        assert!(
            should_start_lan_discovery(0, true, false, false, false, false),
            "adb.exe 存在但没有就绪设备时没有启动局域网发现（真机日志 0 次连接尝试的根因）"
        );
        // 对照：机器上根本没有 adb → 照旧走 LAN
        assert!(should_start_lan_discovery(
            0, false, false, false, false, false
        ));
        // 已有会话（USB / 扫码 / LAN 自己）→ 不重复起
        assert!(!should_start_lan_discovery(
            1, true, false, false, false, false
        ));
        // 这一轮真有就绪 adb 设备 → 优先 adb，不起 LAN
        assert!(!should_start_lan_discovery(
            0, true, true, false, false, false
        ));
        // 有台账待扫码直连 → 由扫码队列处理
        assert!(!should_start_lan_discovery(
            0, true, false, false, true, false
        ));
        // 网络会话已被对端明确拒绝并停手 → 不重开
        assert!(!should_start_lan_discovery(
            0, true, false, false, false, true
        ));
        // 配置钉死 ADB 串号且 adb 存在 → 不许去连广播里的别的手机
        assert!(!should_start_lan_discovery(
            0, true, false, true, false, false
        ));
        // 没有 adb 可执行文件时，钉死的 ADB 串号不拦 LAN（与旧行为一致）
        assert!(should_start_lan_discovery(
            0, false, false, true, false, false
        ));
    }

    /// 线程结束之后监督者要不要重新拉起：这张真值表就是这一轮的验收条件。
    ///
    ///   * transient（对端现在没开配对 = ConnectionAborted、连接被掐、超时）→ **重起**，
    ///     重起的那条线程用自己的 Backoff 从 1s 重新走 1s→2s→4s→8s→15s；
    ///   * 永久拒绝（未配对 / 被吊销 / 用户取消 / SAS 不符 / 对端要求配对）→ 记进台账，
    ///     不重起，直到用户再点一次「配对手机…」（配对序号 +1）；
    ///   * 用户点了「停止接收」→ 谁都不重起，transient 也不行。
    #[test]
    fn respawn_truth_table_after_a_session_thread_ends() {
        use crate::pairing::handshake::Mode;
        use std::io::ErrorKind;

        const PAD: &str = "a6eb08a5";

        // 把「线程是怎么结束的」喂给监督者，和 run_multi 里那三行一致：
        // 只有 run_auto 说「被明确拒绝」（Attempt::Blocked → 返回 true）才记台账。
        fn finish(
            ledger: &mut BlockedDevices,
            serial: &str,
            epoch: u64,
            err: &std::io::Error,
        ) -> bool {
            let refused = is_permanent_refusal(err);
            if refused {
                ledger.note(serial, epoch);
            }
            refused
        }

        // ① transient：退避到点之后必须还能重起（这正是本轮的 bug：线程没了就再也不起）
        let transient = crate::pairing::wire::pairing_unavailable_error(Mode::ConnectOnly, true);
        assert_eq!(
            transient.kind(),
            ErrorKind::ConnectionAborted,
            "这条必须落在可重试的那一类"
        );
        let mut ledger = BlockedDevices::default();
        for round in 0..25 {
            assert!(
                !finish(&mut ledger, PAD, 7, &transient),
                "transient 被当成了永久拒绝"
            );
            assert!(
                should_spawn(false, &mut ledger, PAD, 7),
                "第 {} 轮扫描没给这台起线程：transient 失败之后监督者必须照既有退避重新拉起",
                round
            );
        }
        assert_eq!(
            Backoff::new().next_delay().as_millis() as u64,
            1000,
            "重起的那条线程退避要从 1s 重来（既有退避序列不变）"
        );

        // ② 永久拒绝：五种都进台账；只有「用户再发起配对」能解开 —— 修复不许把这几类
        //    （用户取消 / 吊销 / 未知设备 / SAS 不符 / 对端要求配对）一起复活。
        let eof = || std::io::Error::new(ErrorKind::UnexpectedEof, "failed to fill whole buffer");
        let permanent: [(&str, std::io::Error); 5] = [
            (
                "本机开着配对、这台没配过",
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    crate::pairing::wire::unpaired_device_message(),
                ),
            ),
            (
                "用户在本机点了取消",
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "已取消配对（已通知手机端，PE 2）",
                ),
            ),
            (
                "手机把它从信任表里删了",
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "安全配对未通过：设备已被移出信任表（PE 7）",
                ),
            ),
            (
                "SAS 不符",
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "安全配对未通过：配对码不一致（PE 5）",
                ),
            ),
            (
                "对端要求配对、本端没开",
                crate::pairing::wire::map_first_frame_error(eof(), true, PAIR_V),
            ),
        ];
        for (why, err) in &permanent {
            let mut ledger = BlockedDevices::default();
            assert!(finish(&mut ledger, PAD, 7, err), "{}：必须算永久拒绝", why);
            assert_eq!(
                err.kind(),
                ErrorKind::PermissionDenied,
                "{}：这类失败必须停在 Blocked，不能退化成重试",
                why
            );
            for round in 0..25 {
                assert!(
                    !should_spawn(false, &mut ledger, PAD, 7),
                    "{}：第 {} 轮又自动重连了（用户没再发起配对）",
                    why,
                    round
                );
            }
            // 用户点了「配对手机…」→ 配对序号变了 → 这台重新可连（唯一的解开口）
            assert!(
                should_spawn(false, &mut ledger, PAD, 8),
                "{}：用户主动发起配对之后必须能重新连上",
                why
            );
        }

        // ③ 正常停止接收：谁都不许被自动拉起来（transient 也不行）
        let mut ledger = BlockedDevices::default();
        assert!(
            !should_spawn(true, &mut ledger, PAD, 7),
            "停止接收之后还在自动重拉"
        );
        assert!(
            !should_spawn(true, &mut ledger, PAD, 8),
            "停止接收之后还在自动重拉（配对序号变了也一样）"
        );
        let stop = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(
            !sleep_unless_stopped(&stop, Duration::from_secs(5)),
            "stop 置位时必须立刻返回 false"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "stop 置位之后不该再睡满退避"
        );
    }

    // ── 本机转发端口账本（run_multi 分号）────────────────────────────────────

    /// 中间那台掉线之后，新起的会话不许拿到**另一条在跑的**会话占着的号。
    ///
    /// 老写法 `5750 + running.len()` 的现场：三台并存 = 5750/5751/5752；
    /// 中间那台（5751）掉线，长度回到 2，新来的拿到 5750+2 = **5752**，
    /// 而 5752 正绑在第三台的 adb.forward 上（就地改绑、不报错）——
    /// 第三台的控制通道就被这次转发静默抢走了。
    #[test]
    fn local_ports_never_collide_when_a_middle_session_ends() {
        let mut ledger = PortLedger::default();
        let a = ledger.allocate("a6eb08a5", 5750);
        let b = ledger.allocate("192.168.3.119:41531", 5750);
        let c = ledger.allocate("R5CT30XXXX", 5750);
        assert_eq!((a, b, c), (5750, 5751, 5752), "起始端口与分配顺序不许变");
        // 中间那台掉线（线程收掉 → 账本还号）
        ledger.release("192.168.3.119:41531");
        let d = ledger.allocate("a-new-phone", 5750);
        assert_eq!(
            d, 5751,
            "中间空出来的槽位该被复用；拿到 5752 就是把第三台正在用的号发给了新设备"
        );
        // 在跑的那两条绝不能被别人的号盖掉
        assert_eq!(ledger.port_of("a6eb08a5"), Some(5750));
        assert_eq!(ledger.port_of("R5CT30XXXX"), Some(5752));
    }

    /// 多台并存：每台一个号、互不相同，并且从 5750 起连续（不跳号）。
    #[test]
    fn local_ports_are_unique_and_dense_for_a_full_house() {
        let mut ledger = PortLedger::default();
        let mut got: Vec<u16> = Vec::new();
        for i in 0..8 {
            got.push(ledger.allocate(&format!("dev{i}"), 5750));
        }
        let expect: Vec<u16> = (5750..5758).collect();
        assert_eq!(got, expect, "八台并存的号不是 5750 起连续的");
        let mut sorted = got.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), got.len(), "有两条会话拿到了同一个转发端口");
    }

    /// 线程收掉之后号要还回来：反复起停同一台不会把端口越推越高。
    #[test]
    fn local_ports_are_reused_after_a_session_ends() {
        let mut ledger = PortLedger::default();
        for round in 0..50 {
            assert_eq!(ledger.allocate("a6eb08a5", 5750), 5750, "第 {} 轮", round);
            assert_eq!(ledger.allocate("other", 5750), 5751, "第 {} 轮", round);
            ledger.release("other");
            ledger.release("a6eb08a5");
        }
        // 空账本从头再来：还是 5750，不长成 5800
        assert_eq!(ledger.allocate("a6eb08a5", 5750), 5750);
    }

    /// 旧号被别人接手之后，同一台设备重连不许把号抢回去（避开"本线程旧占用"）。
    #[test]
    fn a_respawned_device_does_not_take_back_a_port_someone_else_now_holds() {
        let mut ledger = PortLedger::default();
        assert_eq!(ledger.allocate("pad", 5750), 5750);
        ledger.release("pad");
        assert_eq!(ledger.allocate("phone", 5750), 5750, "空出来的号该给下一台");
        assert_eq!(
            ledger.allocate("pad", 5750),
            5751,
            "平板重连时 5750 已经归手机了，不能把它抢回来"
        );
        assert_eq!(ledger.port_of("phone"), Some(5750));
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn cpui_options_default_without_observer_and_cloned_options_share_generation_publisher() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut options = options_from_config(
            &crate::config::Config::default(),
            ConnectMode::Ip(ip),
            Path::new("C:/hfx-isolated/bin"),
        );
        assert!(
            options.receive_observer.is_none(),
            "default engine options never observe"
        );

        let generation = 17;
        let (publisher, mut subscription) = crate::receive_terminal::channel(generation, 4);
        options.receive_observer = Some(publisher);
        let cloned_for_device = options.clone();
        assert!(format!("{cloned_for_device:?}").contains("<receive-terminal-publisher>"));
        let receipt = cloned_for_device
            .receive_observer
            .as_ref()
            .expect("cloned per-device options retain the same publisher")
            .begin("192.0.2.10:5740")
            .expect("original subscription is alive");
        receipt.finish(crate::receive_terminal::Outcome::Completed);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, generation);
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.events[0].device, "192.0.2.10:5740");
        assert!(matches!(
            batch.events[1].kind,
            crate::receive_terminal::Kind::Finished(crate::receive_terminal::Outcome::Completed)
        ));
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn cpui_send_observer_defaults_none_is_redacted_and_clones_share_generation_publisher() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut options = options_from_config(
            &crate::config::Config::default(),
            ConnectMode::Ip(ip),
            Path::new("C:/hfx-isolated/bin"),
        );
        assert!(
            options.send_observer.is_none(),
            "default engine options never observe sends"
        );
        assert!(
            format!("{options:?}").contains("send_observer: None"),
            "default options expose no send observer"
        );

        let generation = 23;
        let (publisher, mut subscription) = crate::send_terminal::channel(generation, 4);
        options.send_observer = Some(publisher);
        let cloned_for_device = options.clone();
        let rendered = format!("{cloned_for_device:?}");
        assert!(rendered.contains("<send-terminal-publisher>"));
        assert!(!rendered.contains("send_terminal::channel"));
        assert!(cloned_for_device.receive_observer.is_none());
        let receipt = cloned_for_device
            .send_observer
            .as_ref()
            .expect("cloned per-device options retain the same send publisher")
            .begin("USB-SEND-KEY")
            .expect("original subscription is alive");
        receipt.finish(crate::send_terminal::Outcome::LocalFailure);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, generation);
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.events[0].operation, 1);
        assert_eq!(batch.events[0].device, "USB-SEND-KEY");
        assert_eq!(batch.events[0].sequence, 1);
        assert_eq!(batch.events[1].sequence, 2);
        assert!(matches!(
            batch.events[1].kind,
            crate::send_terminal::Kind::Finished(crate::send_terminal::Outcome::LocalFailure)
        ));
        assert!(batch.events.iter().all(|event| event.kind
            != crate::send_terminal::Kind::Finished(crate::send_terminal::Outcome::Verified)));
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn cpui_send_progress_observer_defaults_none_is_redacted_and_clones_share_generation_publisher()
    {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut options = options_from_config(
            &crate::config::Config::default(),
            ConnectMode::Ip(ip),
            Path::new("C:/hfx-isolated/bin"),
        );
        assert!(options.send_progress_observer.is_none());
        assert!(format!("{options:?}").contains("send_progress_observer: None"));
        let generation = 24;
        let (publisher, mut subscription) = crate::send_progress::channel(generation, 8);
        options.send_progress_observer = Some(publisher);
        let cloned_for_device = options.clone();
        let rendered = format!("{cloned_for_device:?}");
        assert!(rendered.contains("<send-progress-publisher>"));
        assert!(cloned_for_device.send_observer.is_none());
        let guard = cloned_for_device
            .send_progress_observer
            .as_ref()
            .expect("cloned per-device options retain publisher")
            .begin_round(
                1,
                "USB-PROGRESS-KEY",
                crate::send_progress::RoundPlan {
                    planned_files: 1,
                    planned_bytes: 10,
                    resumed_bytes: 0,
                    channels: vec!["USB_ADB".to_owned()],
                    source_paths: Vec::new(),
                },
            )
            .expect("original subscription is alive");
        guard.reporter().record_written(0, "a.bin", 10, 4);
        drop(guard);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, generation);
        assert_eq!(batch.events.len(), 3);
        assert!(batch
            .events
            .iter()
            .all(|event| event.device == "USB-PROGRESS-KEY"));
        assert!(batch
            .events
            .iter()
            .all(|event| event.generation == generation));
    }
}
