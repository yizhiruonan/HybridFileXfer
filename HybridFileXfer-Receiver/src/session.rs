//! One connection to the phone: handshake, control channel and file receiving.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::log;
use crate::pairing::stream::{DataChannel, Probe};
use crate::proto::{self, controller, current_file_system, transfer, BLOCK_SIZE};
use crate::queue;
use crate::receiver::Receiver;
use crate::util;

/// 单条通道的连接超时。并行连之后总耗时就等于它，所以压到 1.5 秒：
/// 同一个局域网里 1.5 秒还连不上的通道，多半本来就不通
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// 控制通道在记录层里的 cid（文档 §5.13.9：控制通道固定 0xFF，传输通道用 0..n）。
const CONTROL_CHANNEL_CID: u8 = 0xFF;

/// 记录层/配对的错误 → io::Error。
///
/// 不能一股脑变成 `Other`：调用方（引擎的重试逻辑、界面文案）靠 `InvalidData` 区分
/// 「对端有问题，别急着重试」和「本机出了问题，可以重试」。
fn pair_to_io(err: crate::pairing::PairError) -> io::Error {
    let kind = match err {
        crate::pairing::PairError::Timeout => io::ErrorKind::TimedOut,
        crate::pairing::PairError::Io => io::ErrorKind::Other,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, format!("{}", err.msg_zh()))
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// 多久没收到手机的心跳就当它已经走了。
///
/// 手机端每 3 秒发一次 PING（ServerService.PING_INTERVAL_MS），所以 12 秒＝连丢 4 次，
/// 真断了不会误判。以前这里是 IDLE_TIMEOUT * 5 = 100 秒 —— 用户在手机上点「停止服务」
/// 再点「启动服务」时，手机那边根本不发 FIN（服务停了、进程还在，套接字还开着），
/// 电脑只能干等超时：界面上一直显示「已连接」，手机一直显示「等待电脑连接」，
/// 用户看到的就是「要等一分钟才连上」。
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(12);
/// 传输进行中，多久既没有新数据也没有任何控制帧就判定对端已失联。
///
/// 手机在传输期间每约 250ms 会发 PAUSE_STATE（另有每 3 秒 PING），正常接收/发送
/// 也持续有块流动；所以 12 秒既没有数据也没有控制帧，说明旧 TCP 已经是半开死链
/// （典型场景：手机中途切换网络/关 Wi-Fi）。以前接收线程只在等下一个块头时死等，
/// 控制通道的 500ms 空转也不做心跳判定，界面会一直停在“正在传输 0 KB/s”，
/// 手机早已回主页等待连接，电脑却把重试入口占住。到点主动结束会话，由引擎复位
/// 进度并进入重连/可重试状态。
const TRANSFER_PEER_TIMEOUT: Duration = Duration::from_secs(12);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
/// 取消路径上写一帧 CANCEL 的时间上限。
///
/// 取消这条路上**任何一步都不许无限期等**：手机处于暂停态时它不读控制通道、
/// 也不往传输通道写，任何一次「等对端」都可能永远等下去（实测：点了取消，
/// 日志停在「先关传输通道，再通知手机端」那一行，后面一行都没有了）。
/// CANCEL 只有 2 字节，只要 socket 发送缓冲还有一点空就瞬间写完 ——
/// 正常路径上这个超时一次也用不上，它只是把「可能永远等」变成「最多等半秒」。
const CANCEL_FRAME_TIMEOUT: Duration = Duration::from_millis(500);
/// 本机取消时重建开场/快路径该写哪一帧。`sending`/`receiving` 是真实控制 guard，
/// `discard_partial` 是用户在确认框里的「不保留」选择。
/// * 只有真实处于接收或发送方向且选了不保留才发 `CANCEL_DISCARD`；
/// * 接收方向发它是「电脑端未保留已收到的部分」的取消原因通知（手机发件端只据此选文案，
///   绝不删除手机源文件）；发送方向发它才是让手机接收端删除已收到的半成品；
/// * 保留进度或没有任何方向 guard 的残留标志一律发普通 `CANCEL`。
fn cancel_frame_opcode(sending: bool, receiving: bool, discard_partial: bool) -> i16 {
    if discard_partial && (sending || receiving) {
        controller::CANCEL_DISCARD
    } else {
        controller::CANCEL
    }
}
/// 收尾时等手机端结论帧（RESULT）的总上限。
///
/// 不能用「socket 读超时」当保险：手机在收尾期间每 250ms 发一帧 PAUSE_STATE，
/// 每次读都能读满，读超时永远不触发，那个循环就能一直转下去。用户报的
/// 「双方互等」（手机停在等待电脑校验、电脑显示收满却不出接收完成）就是这种僵持。
/// 给一个总上限，超时按失败收尾 —— 两边都能拿到结论，而不是一起沉默。
/// 数值给得宽：手机要在这段时间里算完整个文件的 SHA-256（4.9 GB 实测 20~40 秒，
/// 慢机上更久），不能按 socket 那个尺度算。
const RESULT_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
/// 取消 / 停止之后，还留给传输线程多久自己退出（整段合计，不是每条通道各算）。
///
/// 会话线程**不能**无条件 join 它们：暂停态下那些线程正停在「等手机发下一块」
/// 的阻塞读里，等它们退出就是把取消按钮钉死。过了这个宽限期，
/// 还没退出的线程就脱离 join 继续跑（它们自己会随取消标志 / socket shutdown 走掉），
/// 会话线程带着「有一个线程还没退」这件事继续收尾和重建。
const CANCEL_JOIN_GRACE: Duration = Duration::from_millis(1500);
/// 传输通道读循环里等「下一帧帧头」的轮询粒度，也是取消在通道读线程里的响应粒度。
///
/// 以前这里直接拿 120 秒的读超时去读帧头：手机在块与块之间暂停时（它不发数据），
/// 一次读就要挂到超时，取消之后会话线程还得 join 它 —— 取消看起来「卡死」的
/// 一大半时间就是这种没人打断的阻塞读。
const TRANSFER_POLL: Duration = Duration::from_millis(50);
/// 传输通道多久一点数据都没读到就当它已经死了（和原来的 120 秒读超时同一个尺度）。
///
/// 以前这个数是 socket 上一次读的超时，现在是「累计没有任何进展」的上限：
/// 每读一段都回去看一眼取消标志，所以取消不必等这个数。
const TRANSFER_STALL: Duration = Duration::from_secs(120);
/// 连不上的通道地址记多久：这段时间里重连/拔插直接跳过，不用每条再等 1.5 秒超时。
///
/// 原来是 120 秒，实际是个陷阱：手机切换网卡（svc wifi disable/enable、开关蓝牙、
/// USB 网络共享）时，电脑恰好会在「Wi-Fi 还没回来」的那两秒里重握手一次，于是
/// **新老地址**都被判成不可达并记两分钟 —— 之后 Wi-Fi 明明回来了，每次重连还是直接
/// 跳过它，界面显示 6 条、实际只有 2 条在跑（用户报的就是这个）。
///
/// 和重连节拍的关系（代码审查提的「8 秒 TTL 撞 10 秒重连」）：
///  - 引擎失败后的重连间隔是 3 秒（engine.rs 的 sleep_unless_stopped），**小于** TTL，
///    所以缓存确实能省掉中间那两次白等的 1.5 秒超时；
///  - 手机那边重新开始监听通常要十几秒，比 TTL 长，所以网卡回来之后一定能重新试到；
///  - 即便节拍反过来（TTL < 间隔），后果也只是「每轮都真去连一次」，那是**多花 1.5 秒**，
///    不是"反复建链断链"：连接失败不会建出任何链路，也不会让已有会话断开；
///    并行连接的总耗时按最慢那条算，所以给整体握手加的上限就是 1.5 秒。
/// 另外成功连上就会立刻把这条地址从缓存里删掉（见 connect 成功那条路），
/// 所以它不会把「某张网卡不通」记成长期结论。
const UNREACHABLE_TTL: Duration = Duration::from_secs(8);
/// 空闲时多久探一次传输通道（见 prune_dead_transfers）。
const CHANNEL_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// 判死要**两次确认**：第一次探到 FIN/RST 不当场剪，隔这么久再探一次，两次都说断才剪。
///
/// 为什么要这么一道：单次 pecheck 里的 `set_nonblocking` 翻错、对端只发半个 FIN 之类
/// 都会让一条好通道在日志里「断」一次。一条好通道被剪掉的代价是它上面排队的真数据
/// 全部作废；而多等 150ms 的代价只是界面晚刷一下 —— 不对称，所以要站到慢的那边。
const CHANNEL_PROBE_CONFIRM: Duration = Duration::from_millis(150);

/// 每个会话最多「自动补回」几轮。手机如果反复把通道关掉，补回就成了死循环，
/// 所以给上限，到顶之后只报不补（日志里说明白，不装作还在努力）。
const MAX_PRUNE_REPAIRS: u8 = 2;

/// 一轮补回最多占用主循环多久。超了就收手并如实报告 —— 补通道这件事
/// 不能让手机的心跳没人回（那是比少几条通道更重的问题）。
const PRUNE_REPAIR_WINDOW: Duration = Duration::from_secs(6);

/// 补回额度多久回一次。
///
/// 为什么要有它：真机上单张网卡通道掉线会**反复**发生（换 Wi-Fi、休眠、手机自己收拾通道），
/// 每次 1 秒左右掉一条。额度如果一辈子只给 2 轮，掉到第 3 次就不补了，通道数会一路衰减，
/// 用户看到「6 条 → 5 条 → 4 条」。所以额度按时回（每 10 秒 1 轮）—— 稳态下最多
/// 每 10 秒补一次，既不会死循环，也不会眼睁睁看着通道数掉下去。
const PRUNE_REPAIR_REFILL: Duration = Duration::from_secs(10);

/// 首连「差几条通道」时补齐的上限：最多 3 次、退避 200/400/800 ms、封顶 2 s，
/// 每次等 REBUILD_ACK 最多 1.5 s。加起来最坏 ≈ 4.6 s，比"整盘重来"（4~14 秒一轮、
/// 还要重连 8 条通道）短得多，而且**不会打断已经连上的那几条**。
const COMPLETE_MAX_ATTEMPTS: usize = 3;
const COMPLETE_BACKOFF_BASE: Duration = Duration::from_millis(200);
const COMPLETE_BACKOFF_CAP: Duration = Duration::from_secs(2);
const COMPLETE_ACK_WINDOW: Duration = Duration::from_millis(1500);

/// 「这条通道刚才超时过」的记账，键是 **（地址, 端口）**。
///
/// 键里必须带端口：以前只用地址，而 `127.0.0.1` 被**所有设备的 USB_ADB 通道共用** ——
/// 一条局域网会话把 127.0.0.1:5740 记成超时之后，8 秒之内**别的设备**走 adb 的那条会话
/// （它的 127.0.0.1:5750 明明是通的）也会以「上次连接超时」被跳过，白掉 2 条通道。
/// 真机 2026-12-05 09:50–09:54 那几轮里两种会话同时在跑，正好会互相踩。
fn unreachable_channels() -> &'static Mutex<HashMap<(IpAddr, u16), Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<(IpAddr, u16), Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 一条传输通道的连线计划：拨哪个地址、要不要直接跳过。
struct ChannelAttempt {
    name: String,
    address: IpAddr,
    bind: Option<IpAddr>,
    /// 该拨的目标；`None` = 这条按「跳过」上报给手机（此时 `skip` 必有原因），不会发起连接。
    ///
    /// 为什么是 `Option` 而不是给个占位地址：占位地址一旦被后来的人当成真目标，
    /// 就又是「拿猜来的端口去拨 127.0.0.1」这个原始缺陷。类型上钉死更省心。
    target: Option<SocketAddr>,
    /// 直接跳过、不再尝试的原因
    skip: Option<&'static str>,
}

/// 回环（USB_ADB）通道「证明不了转发端口归属」时的跳过原因。也进日志，便于对账。
const USB_FORWARD_UNKNOWN: &str =
    "本次控制连接不是 adb 转发：不知道这台设备自己的转发端口，不猜 127.0.0.1";

/// 这条网卡通道该拨哪个地址 —— **只有能证明端口归属时才给回环目标**。
///
/// 手机报的 `USB_ADB` 只是它**自己**的 USB 状态（Android `NetInterfaces.enumerate` 只看
/// 供电/UDC 状态），和「电脑这边有没有为它开 adb 转发、开在哪个端口」毫无关系。所以：
///
///   * 非回环网卡：拨手机报来的地址 + 手机监听的端口，这条从来不需要猜；
///   * 回环网卡：只有 `usb_forward`（= 本会话控制连接走的就是这台设备的转发端口）时
///     才拨它；否则返回 {@link USB_FORWARD_UNKNOWN} 让调用方跳过 ——
///     **绝不拿手机的远端端口冒充本机转发端口**。
///
/// 真机 2026-12-05 09:50:32–34：平板报 6 张网卡（USB_ADB ×2 + wlan0 ×4），局域网控制
/// 会话把两条 USB_ADB 拨到 127.0.0.1:5740（那是手机的监听端口，不是转发端口）等满
/// 1.5 秒超时，只连上 4 条；同一台设备走 adb 的那次拨的是 127.0.0.1:5750，6/6。
fn channel_target(
    interface: &PeerInterface,
    port: u16,
    usb_forward: Option<u16>,
) -> Result<SocketAddr, &'static str> {
    if interface.address.is_loopback() {
        match usb_forward {
            Some(forward) => Ok(SocketAddr::new(interface.address, forward)),
            None => Err(USB_FORWARD_UNKNOWN),
        }
    } else {
        Ok(SocketAddr::new(interface.address, port))
    }
}

/// 一条通道的完整判据：拨哪里、还是直接跳过。三条都过才算「可以连」。
///
/// 纯函数（超时记账由调用方传进来），所以「局域网会话不许拨 127.0.0.1:手机端口」
/// 和「127.0.0.1 上不同端口互不污染」这两条都能各写一条单测钉住，不用起 socket。
fn plan_channel(
    interface: &PeerInterface,
    port: u16,
    usb_forward: Option<u16>,
    local_v4: &[Ipv4Addr],
    cache: &HashMap<(IpAddr, u16), Instant>,
) -> Result<SocketAddr, &'static str> {
    let target = channel_target(interface, port, usb_forward)?;
    if let IpAddr::V4(v4) = interface.address {
        if !v4.is_loopback() {
            let o = v4.octets();
            // 只比前三段（/24）：手机和电脑在同一个局域网时前缀一定相同
            let same_subnet = local_v4
                .iter()
                .any(|local| !local.is_loopback() && local.octets()[..3] == o[..3]);
            if !same_subnet {
                return Err("本机没有同网段网卡");
            }
        }
    }
    if let Some(at) = cache.get(&(target.ip(), target.port())) {
        if at.elapsed() < UNREACHABLE_TTL {
            return Err("上次连接超时");
        }
    }
    Ok(target)
}

#[derive(Clone, Debug)]
pub struct PeerInterface {
    pub name: String,
    pub address: IpAddr,
    pub bind: Option<IpAddr>,
}

/// 会话持有的「5742 来源白名单」凭证；Drop 时逐条撤销。
struct WebGrant {
    ips: Vec<IpAddr>,
}

impl WebGrant {
    fn new(mut ips: Vec<IpAddr>) -> WebGrant {
        ips.sort();
        ips.dedup();
        for ip in &ips {
            crate::webserve::allow_peer(*ip);
        }
        WebGrant { ips }
    }
}

impl Drop for WebGrant {
    fn drop(&mut self) {
        for ip in &self.ips {
            crate::webserve::forget_peer(*ip);
        }
    }
}

pub struct Session {
    /// 本会话对应的手机串号（多设备时用于对待发送队列分流）
    pub device: String,
    #[cfg(feature = "cpui-pilot")]
    pub(crate) receive_observer: Option<crate::receive_terminal::Publisher>,
    /// CPUI 试用专用的发送方向权威终态发布端。与接收回执是完全独立的通道，
    /// 只由引擎从 EngineOptions.send_observer 显式注入；None 时不发布任何事件，
    /// 发送流程的协议与日志行为不变。
    #[cfg(feature = "cpui-pilot")]
    pub(crate) send_observer: Option<crate::send_terminal::Publisher>,
    /// CPUI 试用专用的按轮发送只读遥测发布端。与 send_terminal 回执、接收
    /// 回执和全局 receiver::PROGRESS 都独立；None 时不发布、旧流程零变化。
    #[cfg(feature = "cpui-pilot")]
    pub(crate) send_progress_observer: Option<crate::send_progress::Publisher>,
    /// 控制通道读/写端：开关关着时是透明包装（= 原来的 TcpStream），打开时走记录层。
    ///
    /// 换成包装类型而不是在每处调用点分支：`Session` 里有一百多处 proto 读写，
    /// 分散分支等于在最稳定的代码里撒一百个 if，而且"漏了一处"只会表现为抓包才看得见。
    reader: crate::pairing::stream::CtlReader,
    writer: crate::pairing::stream::CtlWriter,
    transfers: Vec<(String, DataChannel)>,
    /// 本会话最近一次真实收到对端数据/控制帧的单调计数。
    ///
    /// 传输期间由控制帧读取（poll_control_during_transfer）和各传输线程在真实读写
    /// 到字节时递增；不把“暂停时定时喂看门狗”算进来。传输循环据此发现半开死链
    /// （手机切网后旧 socket 既没有 FIN 也没有 RST 的情况），避免永远停在 0 KB/s。
    activity: Arc<AtomicU64>,
    /// 会话级配对密钥，只在开关打开且握手成功时有值。
    ///
    /// 建连循环里它能从局部变量借到，可 `rebuild_transfers` 要等到「用户点取消」
    /// 那一刻才跑 —— 那时 `connect` 的栈早没了，而 `paired_keys` 在控制通道构造时
    /// 就已经被 move 走。密钥只有存在 Session 里，重建出来的通道才可能还是加密的。
    pairing_keys: Option<crate::pairing::kdf::DerivedKeys>,
    /// 传输期间"偷看"控制通道时读到的、暂不处理的指令：
    /// 传输结束后由主循环按原顺序继续处理
    pending_opcode: Option<i16>,
    /// 重建传输通道期间，手机端要求「开下一单」（REQUEST_RECEIVE）的记号。
    ///
    /// 手机端有了「多选排队」之后，电脑取消当前这一单，手机立刻取下一个开始：
    /// 它往控制通道写一帧 REQUEST_RECEIVE，紧跟一帧 RESUME_QUERY（整份文件清单）。
    /// 这两帧落在「电脑正等 REBUILD_ACK」的窗口里是必然的（真机 06:54:45 那三条
    /// 「意外的控制帧」就是这么来的），而处理它要 receiver 参数（主循环里是
    /// handle_receive(receiver)），rebuild_transfers 拿不到。
    ///
    /// 所以只能连帧带载荷一起读下来存进这里，重建结束回到主循环后立刻补办 ——
    /// 以前是「打个警告就地 break」：帧头读走了、载荷留在流里，下一次读 opcode
    /// 读到的就是文件清单里的字节，整条控制通道当场错位，重建和会话一起报废。
    pending_receive: bool,
    /// 已经替主循环读好的「下一单文件清单」（RESUME_QUERY 的载荷）。
    ///
    /// 主循环补办 handle_receive 时直接用这一份，别再去流里读一遍 ——
    /// 那一帧已经消费掉了，再读会一直等到读超时。
    pending_resume: Option<Vec<(String, u64, i64)>>,
    pub interfaces: Vec<PeerInterface>,
    /// 本会话给 5742 文件夹浏览接口开的来源白名单，会话销毁时自动撤销。
    ///
    /// 为什么是一串而不是一个：电脑是**主动连接**手机的那一方，拨号用的是手机
    /// 报来的某一个网卡地址；手机反过来访问 5742 时，源地址由它自己的路由决定，
    /// 可能是另一张网卡。把手机报来的所有网卡地址都登记上，才不会出现
    /// 「连着能用、换个网卡就 403」。这些地址全都是这台手机的，不扩大权限面。
    ///
    /// 用「带 Drop 的守卫」而不是给 Session 自己写 Drop：Session 有几处是部分移动
    /// （把 transfers / reader 单独取走），一旦类型自己实现了 Drop 就编不过。
    /// 前导下划线是给编译器看的：这个字段本来就只是「活着的时候有效」，
    /// 没有任何代码需要读它。
    _web_grant: WebGrant,
    /// 手机监听的端口（非回环网卡上的传输通道重连要用）
    port: u16,
    /// 这台手机**自己的** adb 转发端口 —— 只有「控制连接本身就是 127.0.0.1:<p>」时才是
    /// `Some(p)`。回环（USB_ADB）通道只能拨它（见 {@link channel_target}）。
    ///
    /// 以前这里是**无条件**的 `local_port`，而 `Session::connect`（局域网发现 / 扫码报到 /
    /// 直连那几条路）把手机的**远端端口**当成本机转发端口传了进来 —— 于是回环通道被拨到
    /// `127.0.0.1:<手机端口>`（默认 5740）。真机 2026-12-05 09:50:32–34：那两条 USB_ADB
    /// 白等 1.5 秒超时，6 张网卡只连上 4 条；同一台设备走 adb 时拨的是 127.0.0.1:5750，6/6。
    ///
    /// `None` = 证明不了这个端口属于这台设备，**不猜**：回环通道按「跳过」上报给手机
    /// （协议本来就支持逐条 false，见第二遍握手），而不是白等一次超时、更不是赌
    /// 5740 上恰好是它。端口归属以后还能按稳定设备身份（adb `ro.serialno` / 配对指纹）
    /// 从注册表补上，但那是另一件事，不在这里做。
    usb_forward: Option<u16>,
    /// 上一次把限速值推给手机时的代次（见 ratelimit::configured_epoch）。
    /// 轮询里发现代次变了就补发一帧 SPEED_LIMIT。
    ///
    /// 3.10 起这一帧承载的是**每设备**的值（[DeviceLimit]），不再是聚合值。
    limit_epoch: i64,
    /// 这台设备的独立限速账本（3.10）。None = 只有聚合上限（standalone / 测试）。
    ///
    /// 传输时 [ratelimit::throttle_dual] 会同时喂聚合账本和它；握手 / SPEED_LIMIT
    /// 帧只同步它（每设备独立，改一台不影响另一台）。
    device_limit: Option<Arc<crate::ratelimit::DeviceLimit>>,
    /// 通道集合发生变化时的回调（发动机用它把界面上的通道数改对）。
    ///
    /// 为什么需要它：手机切换网卡之后，握手那一刻的报告是过时的，只有真连上的那几条
    /// 才是通道。空闲时探活发现某条死了，也必须当场把界面上的通道数改小 —— 否则
    /// 用户看到「6 条通道」，实际只有 2 条在跑（本次修的缺陷）。
    channels_sink: Option<ChannelSink>,
    /// 上一次探活传输通道的时间（见 prune_dead_transfers）
    last_channel_probe: Instant,
    /// 「剪掉之后自动补回」还剩几轮（见 repair_pruned）。
    prune_repairs_left: u8,
    /// 上一次「剪了就补」发生在什么时候（额度按 PRUNE_REPAIR_REFILL 回血）。
    last_prune_repair: Option<Instant>,
    /// 本会话已经历过几次「整批关闭」（见 is_batch_teardown）。
    batch_teardowns: u8,
    /// 第一次整批关闭发生在会话开始后多久 —— 日志里要能读出两次的时间点。
    first_batch_at: Option<Duration>,
    /// 会话开始的时刻（整批关闭的时间点都按它算）。
    session_began: Instant,
    /// 主动重连的原因：主循环看到它就结束会话（None = 照常跑）。
    give_up_reason: Option<String>,
    /// 这个会话已经「稳住了」并把重连连击清零过没有。
    streak_cleared: bool,
    /// 用户点的「停止」标志，run() 时存进来一份。
    ///
    /// 传输循环（等通道 / 重建握手 / 等结论）原来都不读它 —— 只有主循环顶部读，
    /// 而主循环在传输期间根本不转。于是「传输中途点停止」要等这一轮传完才有反应，
    /// 期间用户再点一次「开始接收」，就又建了一条会话（手机上凑成两台电脑）。
    stop: Option<Arc<AtomicBool>>,
}

/// 通道集合变了就回调一次（界面上「N 条通道」只该反映真连上的那几条）。
pub type ChannelSink = Arc<dyn Fn(&[String]) + Send + Sync>;

pub enum SessionEnd {
    /// The phone asked us to stop.
    Shutdown,
    /// Connection was closed or broke.
    Disconnected(String),
    /// 用户在本机点了"停止"
    Stopped,
}

/// 补齐缺失通道的结果。
pub(crate) struct RepairReport {
    /// 要打出来的日志行，(是否 debug 级, 文本)。顺序就是该打出来的顺序：
    /// `通道未齐：7/8，缺 wlan0#4` → `补齐 wlan0#4 … 成功（第 2 次，用时 96 ms）` → `通道已齐：8/8（用时 1.2 s）`。
    pub lines: Vec<(bool, String)>,
    /// 补了几条回来
    pub added: usize,
    /// 试到最后还缺的
    pub still_missing: Vec<String>,
    /// 一共发起了多少次尝试（不含首连）
    pub attempts: usize,
}

/// 补齐的调度策略：**只针对缺的那几条**，逐条短退避重试；与 IO 无关，可按注入的
/// `try_take` 单测（真 socket 在单测里没法稳定造"第一次失败"）。
///
/// `connected` 是首连之后已经连上的条数，`total` 是手机报的网卡数（期望条数）。
/// **已连上的通道一次都不会被碰到** —— 这正是这条策略存在的理由：以前差一条就把整条
/// 会话重来，正在跑的传输被打断（8 条全部重连，connect 调用 16 次）。
pub(crate) fn repair_missing<F>(
    missing: &[String],
    connected: usize,
    total: usize,
    mut try_take: F,
) -> RepairReport
where
    F: FnMut(&str, usize) -> bool,
{
    let started = Instant::now();
    let mut lines: Vec<(bool, String)> = Vec::new();
    let mut still_missing: Vec<String> = Vec::new();
    let mut added = 0usize;
    let mut attempts = 0usize;
    lines.push((
        false,
        format!(
            "通道未齐：{}/{}，缺 {}",
            connected,
            total,
            missing.join("，")
        ),
    ));
    for name in missing {
        let channel_started = Instant::now();
        let mut ok = false;
        for attempt in 1..=COMPLETE_MAX_ATTEMPTS {
            if attempt > 1 {
                let backoff = COMPLETE_BACKOFF_BASE * (1u32 << (attempt as u32 - 2));
                thread::sleep(backoff.min(COMPLETE_BACKOFF_CAP));
            }
            attempts += 1;
            if try_take(name, attempt) {
                ok = true;
                added += 1;
                lines.push((
                    true,
                    format!(
                        "补齐 {} … 成功（第 {} 次，用时 {} ms）",
                        name,
                        attempt,
                        channel_started.elapsed().as_millis()
                    ),
                ));
                break;
            }
        }
        if !ok {
            still_missing.push(name.clone());
        }
    }
    if still_missing.is_empty() {
        lines.push((
            false,
            format!(
                "通道已齐：{}/{}（用时 {:.1} s）",
                connected + added,
                total,
                started.elapsed().as_secs_f32()
            ),
        ));
    } else {
        // 明说：已经连上的有几条、剩下哪条连不上、试了几次。别让人以为程序还在忙。
        lines.push((
            false,
            format!(
                "通道未齐：{}/{} 已连，剩下 {} 连不上（已试 {} 次，用时 {:.1} s）",
                connected + added,
                total,
                still_missing.join("，"),
                attempts,
                started.elapsed().as_secs_f32()
            ),
        ));
    }
    RepairReport {
        lines,
        added,
        still_missing,
        attempts,
    }
}

/// 判「整批关闭」：一次剪枝里死掉的 ≥ 2 条**且不少于一半**。
///
/// 为什么不是「掉一条也算」：真机上单个网卡通道掉线是常见的（换 Wi-Fi、休眠），
/// 那种情况该补、不该断会话。而「一半以上同时死」只有一种解释 —— 手机那边把这一批
/// 一起关了（2026-11-30 真机：连着 5 条同一毫秒 FIN）。
pub(crate) fn is_batch_teardown(dead: usize, total_before: usize) -> bool {
    dead >= 2 && dead * 2 >= total_before
}

/// 连续多少次「整批关闭 → 主动重连」。见 `bump_batch_reconnect_streak`。
static BATCH_RECONNECT_STREAK: AtomicU8 = AtomicU8::new(0);

/// 连续几次都这样就不再来回重连了（用户机器上真出问题时不放大成死循环）。
const MAX_BATCH_RECONNECTS: u8 = 3;

/// 一个会话活过这么久，就认为「通道稳住了」，把连击清零。
const STABLE_SESSION: Duration = Duration::from_secs(30);

fn bump_batch_reconnect_streak() -> u8 {
    BATCH_RECONNECT_STREAK
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1)
}

fn clear_batch_reconnect_streak() {
    BATCH_RECONNECT_STREAK.store(0, Ordering::Relaxed);
}

/// 这一次（本会话第 `seen` 次整批关闭）该主动重连吗。
///
/// 第一次整批关闭仍然修补（真机上修补能救回 6 条），第二次起就交给重连：
/// 「显示 6 条」没有价值，能传才有价值 —— 靠反复重建撑着的会话，用户感受到的是
/// 抖动，比干脆重连一次更差。连续 `MAX_BATCH_RECONNECTS` 次重连都这样，说明这台设备的
/// 通道真的不稳，停下来只如实报，不再来回折腾。
pub(crate) fn should_reconnect_after_batch(seen_in_session: u8, streak: u8) -> bool {
    seen_in_session >= 2 && streak < MAX_BATCH_RECONNECTS
}

#[cfg(test)]
mod batch_teardown_tests {
    //! 「整批关闭」的判据与重连决策 —— 两条都不能靠读日志反推，必须是可断言的规则。

    use super::{is_batch_teardown, should_reconnect_after_batch, MAX_BATCH_RECONNECTS};

    #[test]
    fn six_channels_losing_five_is_a_batch() {
        // 真机形状：6 条里同一毫秒死 5 条
        assert!(is_batch_teardown(5, 6));
        assert!(is_batch_teardown(6, 6));
        // 掉一半也算（4 条里死 2 条：手机把这一批关了）
        assert!(is_batch_teardown(2, 4));
    }

    #[test]
    fn a_single_dead_channel_is_not_a_batch() {
        // 单张网卡掉线是常见现象：该补，不该断会话
        assert!(!is_batch_teardown(1, 6));
        assert!(!is_batch_teardown(1, 1));
        assert!(!is_batch_teardown(0, 6));
        // 8 条里死 3 条：不到一半，仍按「逐条剔除」处理
        assert!(!is_batch_teardown(3, 8));
    }

    #[test]
    fn first_batch_is_repaired_second_one_reconnects() {
        assert!(
            !should_reconnect_after_batch(1, 0),
            "第一次整批关闭仍然修补"
        );
        assert!(should_reconnect_after_batch(2, 0), "第二次整批关闭交给重连");
        assert!(should_reconnect_after_batch(3, 1), "后面的整批关闭同样重连");
    }

    #[test]
    fn reconnect_stops_after_the_limit() {
        // 连续 MAX 次重连都还是「整批关闭」：不再重连（否则就是死循环）
        assert!(should_reconnect_after_batch(2, MAX_BATCH_RECONNECTS - 1));
        assert!(!should_reconnect_after_batch(2, MAX_BATCH_RECONNECTS));
        assert!(!should_reconnect_after_batch(2, MAX_BATCH_RECONNECTS + 1));
    }
}

impl Session {
    /// 用户点了「停止」没有。传输循环里每转一圈都问一次。
    fn stop_requested(&self) -> bool {
        self.stop
            .as_ref()
            .map(|s| s.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    pub fn connect(
        address: IpAddr,
        port: u16,
        home_dir: &str,
        expected_interfaces: usize,
    ) -> io::Result<Session> {
        Session::connect_with_local_port(address, port, port, home_dir, expected_interfaces)
    }

    /// 3.10：带**每设备限速账本**的直连（引擎用）。
    ///
    /// 与 [connect] 完全同一条路，只是把这台设备的 [DeviceLimit] 带进会话 ——
    /// 握手时电脑报它的值、SPEED_LIMIT 帧只同步它、传输时它和聚合账本一起限速。
    /// 旧 [connect] 内部转调本方法并传 None（只有聚合上限），行为与改动前一致。
    pub fn connect_with_device(
        address: IpAddr,
        port: u16,
        home_dir: &str,
        expected_interfaces: usize,
        device: Arc<crate::ratelimit::DeviceLimit>,
    ) -> io::Result<Session> {
        Session::connect_with_local_port_device(
            address,
            port,
            port,
            home_dir,
            expected_interfaces,
            Some(device),
        )
    }

    /// 多设备时每台手机有独立的 adb 转发端口：`local_port` **只在控制连接本身走回环
    /// （= 我们刚从 127.0.0.1 拨过去）时**才被当作「这台设备的转发端口」用于回环通道；
    /// 走局域网 / 直连时它是手机的远端端口，回环通道按「跳过」处理（见 {@link channel_target}）。
    ///
    /// 这里多一层「明文重连」：**配对开着、但对端压根不认配对**时（没接配对协议的老设备，
    /// 或者手机上那个开关关着），wire 会把这条失败认成「能力事实」而不是「两端开关不一致」
    /// （判据见 `pairing::wire::should_fall_back_to_plaintext`：只有 `PeerClosed` + 自动重连 +
    /// 没开长期加密才成立）。代价是**这一条连接作废** —— 对端把 `PAIR_HELLO` 的头 4 字节当
    /// 限速值读了，同一根 socket 上没法退回明文，只能重开一条。用户点的是「开始接收」，
    /// 不该因为对端没有这个功能就整台设备连不上
    /// （2026-12-05 真机：配好 Redmi 之后，小米平板只能靠重启电脑端才连得上）。
    ///
    /// 只重连**一次**，而且**不留任何跨连接记忆**：第二次连接用
    /// `wire::intercept_control_handshake_skipping_pairing` 显式跳过配对。
    /// 不留记忆是刻意的 —— 记忆只能按 socket 地址存，而 ADB 转发的
    /// `127.0.0.1:{local_port}` 会复用，那会把"这台不认配对"错套到**另一台**（可能是已配对的）
    /// 设备上，变成静默明文。别的错误一概不重连 —— 它们各有各的话要说。
    pub fn connect_with_local_port(
        address: IpAddr,
        port: u16,
        local_port: u16,
        home_dir: &str,
        expected_interfaces: usize,
    ) -> io::Result<Session> {
        // 旧构造器：给这条会话一个**匿名**的每设备账本（默认不限速）。
        // 这样聚合值永远不会走线（聚合是纯本机概念），而旧调用点（测试 / standalone）
        // 的行为与改动前一致：默认不限速，除非测试自己 set_configured_mb。
        Self::connect_with_local_port_device(
            address,
            port,
            local_port,
            home_dir,
            expected_interfaces,
            Some(Arc::new(crate::ratelimit::DeviceLimit::new())),
        )
    }

    /// 3.10：带每设备限速账本的版本（引擎用）。`device` 为 None 时只有聚合上限。
    ///
    /// 明文重连那一次（对端不认配对）同样把 device 带过去 —— 重连后照样要按这台
    /// 设备的限速跑，不能因为重连一次就退回「只有聚合」。
    pub fn connect_with_local_port_device(
        address: IpAddr,
        port: u16,
        local_port: u16,
        home_dir: &str,
        expected_interfaces: usize,
        device: Option<Arc<crate::ratelimit::DeviceLimit>>,
    ) -> io::Result<Session> {
        match Self::connect_once(
            address,
            port,
            local_port,
            home_dir,
            expected_interfaces,
            false,
            None,
            device.clone(),
        ) {
            Err(err) if crate::pairing::wire::is_plaintext_fallback(&err) => {
                // 代价说明（B 方案的已知代价，别当成 bug 修）：对端不认配对时，**每个连接周期**
                // 都会先白撞一次 PAIR_HELLO；能主动切断首条连接的一方也可以把这条连接逼成
                // 这一次明文重试。它不是"无降级"方案 —— 要长期加密请用 secure_pairing=1。
                crate::log::info(&format!(
                    "{} 没有进入配对（它不认 PAIR 帧），这一次改用明文老协议重连（只重连一次，本条连接不加密）",
                    address
                ));
                Self::connect_once(
                    address,
                    port,
                    local_port,
                    home_dir,
                    expected_interfaces,
                    true,
                    None,
                    device,
                )
            }
            other => other,
        }
    }

    pub(crate) fn connect_qr(
        address: IpAddr,
        port: u16,
        home_dir: &str,
        secret: &[u8; 32],
    ) -> io::Result<Session> {
        // 旧构造器：匿名每设备账本（见 connect_with_local_port 的说明）。
        Self::connect_once(
            address,
            port,
            port,
            home_dir,
            0,
            false,
            Some(secret),
            Some(Arc::new(crate::ratelimit::DeviceLimit::new())),
        )
    }

    /// 3.10：带每设备限速账本的扫码连接（引擎用）。
    pub(crate) fn connect_qr_device(
        address: IpAddr,
        port: u16,
        home_dir: &str,
        secret: &[u8; 32],
        device: Option<Arc<crate::ratelimit::DeviceLimit>>,
    ) -> io::Result<Session> {
        Self::connect_once(
            address,
            port,
            port,
            home_dir,
            0,
            false,
            Some(secret),
            device,
        )
    }

    /// 一条连接的全部握手。**只有 `connect_with_local_port` 调它**（那里管上面那次明文重连）。
    ///
    /// `skip_pairing` 只在那一次明文重连时才为 true：它表示"**这一次**不发 PAIR 帧"，
    /// 不是"这台设备以后都明文"（没有跨连接记忆，见 `connect_with_local_port` 的文档）。
    fn connect_once(
        address: IpAddr,
        port: u16,
        local_port: u16,
        home_dir: &str,
        expected_interfaces: usize,
        skip_pairing: bool,
        qr_secret: Option<&[u8; 32]>,
        device: Option<Arc<crate::ratelimit::DeviceLimit>>,
    ) -> io::Result<Session> {
        let control_port = if address.is_loopback() {
            local_port
        } else {
            port
        };
        // 回环（USB_ADB）通道能用的端口只有「我们刚为本设备开的那个转发」，而它的判据
        // 就是控制连接本身：走 127.0.0.1 才说明 `local_port` 属于这台设备。走局域网 /
        // 直连时 `local_port` 只是手机的远端端口，拿它去拨 127.0.0.1 就是猜（见字段文档）。
        let usb_forward = if address.is_loopback() {
            Some(local_port)
        } else {
            None
        };
        // 控制通道也一样走"绑定物理网卡"的连接：梯子/虚拟网卡抢走默认路由时
        // 连手机的第一步就会失败或绕远路
        let control = crate::netif::connect(
            SocketAddr::new(address, control_port),
            CONNECT_TIMEOUT,
            None,
        )?;
        // 真机排查要的：这条连接到底是从「哪个本机地址、哪个源端口」出去的。
        // 走本地代理和直连在 PC 侧能看到的差别只有这一个 + 下面那行网卡清单，
        // 否则「代理能通、直连超时」就只能靠猜。
        match (control.local_addr(), control.peer_addr()) {
            (Ok(local), Ok(remote)) => log::info(&format!(
                "控制通道已连接 {} → {}（本机非回环网卡：{:?}）",
                local,
                remote,
                crate::netif::local_ipv4()
                    .iter()
                    .filter(|ip| !ip.is_loopback())
                    .collect::<Vec<_>>()
            )),
            _ => log::debug("控制通道已连接（本端/对端地址取不到）"),
        }
        control.set_nodelay(true)?;
        control.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        control.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let writer = control.try_clone()?;
        let mut reader = control;

        // ---- 叫停闸门的最前一道：**写第一个字节之前** ----
        //
        // 用户点了「取消配对」（或对端刚明确拒过）之后，这台设备的自动重连必须连一个字节
        // 都不发。原因是对端每收到一次连接，它那边就要走一遍"来了连接"的流程（手机侧限流
        // 计数会涨），而 HFXC + 版本这两帧正是在下面这两行写出去的 —— 所以判停要抢在它前面。
        //
        // 这里只判「这台设备停没停」：不需要握手信息（对端地址连接一建立就有）。
        // 「开关开没开、能不能发 PAIR、认证还是配对」仍然由 S1 缝隙里的
        // wire::intercept_control_handshake 判，那里还留着同一道检查做二道锁。
        let peer_device = reader
            .peer_addr()
            .map(|remote| remote.to_string())
            .unwrap_or_else(|_| format!("{}:{}", address, control_port));
        if qr_secret.is_none() {
            crate::pairing::wire::preflight(&peer_device)?;
        }

        let mut w = writer.try_clone()?;
        w.write_all(if qr_secret.is_some() {
            b"HFXQ"
        } else {
            proto::CLIENT_HEADER
        })?;
        proto::write_i32(&mut w, proto::VERSION_CODE)?;
        if !proto::read_bool(&mut reader)? {
            // 手机明确回了「版本不对」+ 它自己的版本号。这是**能力事实**，不是配对问题：
            // 以前这句话在引擎里会掉进「连撞三次就停手」那条兜底，被报成
            // 「手机没有开启「配对与加密」」并记进 BlockedDevices —— 用户照那句提示去点
            // 手机上的配对开关，点一万次也不会变好（2026-12-06 现场：3.9.1 的 APK 仍是
            // 协议 309，而电脑接收器是 319）。
            //
            // 现在文案直接带上两个数字（「电脑 319 / 手机 309」），并说明两端必须同批发布：
            // 用户看到谁高谁低，就知道该换哪一端。kind 仍是 InvalidData —— 版本帧是
            // **读成功**了、值不对，不是网络断了，这一点让 is_protocol_version_mismatch
            // 能把它和「抖动」、「配对被拒」彻底分开。
            let remote = proto::read_i32(&mut reader).unwrap_or(0);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                crate::pairing::wire::protocol_version_mismatch_message(
                    proto::VERSION_CODE,
                    remote,
                ),
            ));
        }
        // ---- 安全配对（PAIR）：版本判定之后、308 限速帧之前 ----
        //
        // 这个位置就是 A-rust.md §5.2 的 S1 缝隙（手机端对应"写版本 ok 之后"）：
        // 手机还没报网卡、电脑还没连任何通道，所以在这里失败只让"这一次连接"失败，
        // 不会留下半截会话，也不需要动传输路径的一个字节。
        //
        // 三条纪律都在 pairing::wire 里守着：开关关的时候它一个字节都不写
        // （字节流与同为 319 的对端一致；结构与 3.7.1 相同，只有版本字段 309→319）；
        // 认证压在 2s 级，只有用户显式发起配对才等 pair_pending（65s = 手机 60s + 5s 宽限）；
        // 失败时它已经写完 ABORT 并礼让关闭（L21：带着未读数据 close 会发 RST，
        // 把"我拒绝了你"变成"连接被重置"，手机会按断线 3 秒重连）。
        // 成功后它把读/写超时还给 HANDSHAKE_TIMEOUT，下面那几帧仍按老预算跑。
        //
        // 上面那个 bool 是 true（版本匹配），而版本判定是**严格相等**而不是 >=，
        // 所以此刻对端版本就是本机版本 —— "能不能发 PAIR"这个能力判定只需要这一个数：
        // 307/309 的手机在限速帧那个位置读的是 i32，收到 PAIR_HELLO 会把它当限速值。
        let peer_version = proto::VERSION_CODE;
        // 叫停闸门按**设备**保存（wire::pairing_stopped_message）。设备标识只能用
        // **对端地址**：那时还没握手、拿不到对端指纹；同一台手机重连时它稳定不变
        // （局域网是 手机IP:5740，USB 走 adb 转发时是 127.0.0.1 + 各自不同的转发端口）。
        // 它在上面 `preflight` 那里就算好了 —— 那道闸门要在版本帧之前生效（见那段注释）。
        // 返回值就是「这次连接要不要加密」的唯一依据（见 wire::intercept_control_handshake）：
        // 开关关着 / 对端不支持 PAIR 时它是 None，下面走明文分支；明文分支的字节与
        // 同为 319 的对端一致（结构与 3.7.1 相同，只有版本字段 309→319）。
        let paired_keys = if let Some(secret) = qr_secret {
            Some(crate::pairing::wire::intercept_qr_handshake(
                &mut reader,
                &peer_device,
                HANDSHAKE_TIMEOUT,
                secret,
            )?)
        } else if skip_pairing {
            // 上一次连接已经证明"对端不认配对"：这一次直接明文（一个 PAIR 字节都不发）。
            crate::pairing::wire::intercept_control_handshake_skipping_pairing(
                &mut reader,
                &peer_device,
                peer_version,
                HANDSHAKE_TIMEOUT,
            )?
        } else {
            crate::pairing::wire::intercept_control_handshake(
                &mut reader,
                &peer_device,
                peer_version,
                HANDSHAKE_TIMEOUT,
            )?
        };

        // 下面的 match 会把 paired_keys move 进控制通道，而传输通道（建连循环和
        // 之后的 rebuild_transfers）同样需要它 —— 因此在这里留一份会话级的副本。
        let session_keys = paired_keys.clone();
        // 闸门关着 = 这次一个字节都没走配对。下面第一帧就断的话，最可能的解释是
        // 「对端开了配对开关、正等着 PAIR_HELLO」——那时它会把我们的普通控制帧当成
        // 配对消息解析然后关连接。把这个判断记在这里，好让断线时能说清原因
        // （见 pairing::wire::map_first_frame_error 的三条判据）。
        let pairing_off = paired_keys.is_none();

        // ---- 从这一行起，控制通道的每个字节都要走记录层（IS-4） ----
        //
        // 位置在限速帧之前不是随意的：限速、网卡清单、通道确认都是「配对之后」的流量，
        // 少包一帧就是「加密一半」—— 而那在半加密状态下从日志上看一模一样。
        let (mut reader, mut writer) = match paired_keys {
            Some(keys) => {
                // 读方向是手机→电脑（dir=1），写方向是电脑→手机（dir=0）；
                // 两个方向的 nonce 前缀由握手派生，绝不许相同（§5.13.7）。
                let read_key = crate::pairing::record::RecordKey::new(
                    &keys.s2c,
                    keys.nprefix_s2c,
                    CONTROL_CHANNEL_CID,
                    1,
                )
                .map_err(pair_to_io)?;
                let write_key = crate::pairing::record::RecordKey::new(
                    &keys.c2s,
                    keys.nprefix_c2s,
                    CONTROL_CHANNEL_CID,
                    0,
                )
                .map_err(pair_to_io)?;
                // 读句柄和写句柄必须是**同一条连接**：今天安卓侧的真凶就是「明明包了记录层，
                // 写却走了另一条（旧的）连接」——日志上完全正常，对端永远收不到。
                // 这里把两边的对端地址都记下来，一眼能看出它们是不是同一个。
                let read_peer = reader.peer_addr().ok();
                let write_peer = writer.peer_addr().ok();
                let same = read_peer.is_some() && read_peer == write_peer;
                let (rp, wp) = (
                    read_peer
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    write_peer
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                );
                log::info(&format!(
                    "控制通道已加密（AES-256-GCM 记录层，cid=0xFF；读句柄 {} / 写句柄 {}{}）",
                    rp,
                    wp,
                    if same {
                        "，同一个连接"
                    } else {
                        " —— 读写句柄不是同一条连接！"
                    }
                ));
                (
                    crate::pairing::stream::CtlReader::secure(reader, read_key)
                        .map_err(pair_to_io)?,
                    crate::pairing::stream::CtlWriter::secure(writer, write_key)
                        .map_err(pair_to_io)?,
                )
            }
            // 开关关着：这两个包装是纯转发，线上字节与同为 319 的对端完全一致
            // （结构与 3.7.1 相同，只有版本字段不同；有整条流的
            // 基线用例守着，见 control_stream_fixture 模块）。
            None => (
                crate::pairing::stream::CtlReader::plain(reader),
                crate::pairing::stream::CtlWriter::plain(writer),
            ),
        };
        // ---- 307/308：双端限速协商（每设备独立）----
        //
        // 位置刻意选在「版本匹配」之后：版本不匹配时这一对帧不交换，
        // 老版本对端看到的仍然是原来那句「版本不一致」，不会卡在一个它没见过的字段上。
        //
        // 协议 319 的 SPEED_LIMIT 帧**不变**：仍是 {i16 opcode}{i32 MB/s}。
        // 语义改成**每设备独立**：这一帧承载的是**这台设备**的限速值，不是聚合值。
        //   * 电脑这边报这台设备的 handshake_value()（0 = 我这端不限）；
        //   * 手机读完把它认下来的值写回来，电脑 adopt 到**这台设备**的账本。
        // 聚合上限是纯本机概念，**永远不进这一帧**（旧构造器也给匿名每设备账本）。
        // 每设备账本一定有值（旧构造器也会给一个匿名账本），所以这里不再有
        // 「None → 聚合」的退化分支：聚合值**永远不走线**。
        let local_limit_mb = device.as_ref().map(|d| d.handshake_value()).unwrap_or(0);
        // 握手开始前这台设备的代次：用来判断「握手期间本机又改了限速」。
        let epoch_before_handshake = device.as_ref().map(|d| d.configured_epoch()).unwrap_or(0);
        // 这三处是"配对之后的第一帧"。用 map_first_frame_error 而不是裸 ?：
        // 对端要求配对时它会立刻关连接，以前这里折成 failed to fill whole buffer，
        // 用户看不到"你的手机开了配对"。判据不成立时这个函数原样返回，一个字都不改。
        proto::write_i32(&mut writer, local_limit_mb).map_err(|e| {
            crate::pairing::wire::map_first_frame_error(e, pairing_off, peer_version)
        })?;
        writer.flush().map_err(|e| {
            crate::pairing::wire::map_first_frame_error(e, pairing_off, peer_version)
        })?;
        // 手机读完会把它认下来的值写回来（可能等于它自己的值）。
        let shared_mb = proto::read_i32(&mut reader).map_err(|e| {
            crate::pairing::wire::map_first_frame_error(e, pairing_off, peer_version)
        })?;
        // 采纳到这台设备的账本（不提升代次）。
        //
        // 校验：对端报的值钳到 0..=1000（和手机端 / config 的钳制范围一致），
        // 负值 / 离谱值一律当 0（不限速），绝不让一个坏数字把传输堵死。
        let shared_mb = shared_mb.clamp(0, 1000);
        // 显式 0 的处理：手机对「电脑报 0」会回一个非零 fallback（它自己的默认值）；
        // 若本机**显式**配了 0（device 的 configured 是 0 且本机改过），不能让它把 0
        // 覆盖成 fallback —— 否则这台就被悄悄限速了。
        //
        // 另外：握手期间若本机用户又改了这台设备的限速（代次变了），说明有一个更新的
        // 本机值正在路上（会话线程随后会 flush 一帧 SPEED_LIMIT 推给手机），此时**不**
        // 采纳手机的旧回帧，免得把刚设的本机值悄悄抹掉。
        // 握手是否需要在 Session 构造后**立刻补发一帧** SPEED_LIMIT（见下）。
        let mut force_flush_after_handshake = false;
        if let Some(d) = &device {
            let explicit_zero = d.configured_mb() == 0 && d.is_explicit();
            let local_changed_in_flight = d.configured_epoch() != epoch_before_handshake;
            if explicit_zero {
                // 本机显式 0：保留 0，不采纳手机的 fallback。
                d.adopt_configured_mb(0);
                // 若手机回了个非 0（它自己的默认值），必须**主动补发一帧 0** 告诉它
                // 「我这端不限速」—— 否则手机那边会按它的 fallback 限速。
                if shared_mb != 0 {
                    force_flush_after_handshake = true;
                }
            } else if local_changed_in_flight {
                // 握手期间本机又改了限速：保留本机值，稍后由会话线程 flush 推给手机。
                log::info(crate::i18n::tr(
                    "握手期间本机又改了限速，保留本机值、稍后推给手机",
                    "limit changed locally during handshake; keeping the local value",
                ));
            } else {
                d.adopt_configured_mb(shared_mb as i64);
            }
        }
        // limit_text 自己带单位（"5 MB/s" / "不限速"），所以格式串里不要再写 MB/s ——
        // 否则不限速时会拼出「生效 不限速 MB/s」。
        log::info(&format!(
            "限速（设备 {}）：本机 {}，手机 {}",
            peer_device,
            limit_text(local_limit_mb),
            limit_text(shared_mb)
        ));
        // 这一帧已经把值对齐了。代次不用在这里记：Session 结构体就是在握手之后
        // 构造的，limit_epoch 的初值取的就是此刻的代次，刚连上不会多发一帧。

        let count = proto::read_i32(&mut reader).map_err(|e| {
            crate::pairing::wire::map_first_frame_error(e, pairing_off, peer_version)
        })?;
        if count <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the phone is not offering any network interface",
            ));
        }
        // 这一段同样属于「配对之后的第一段交换」：手机在我们写完限速帧之后就把连接关掉时，
        // 断点可能落在其中任何一处（实测落在网卡数量那一帧）。所以逐处过同一个翻译器，
        // 判据不成立时它原样返回，行为与改动前完全一致。
        let first_exchange = |e: std::io::Error| {
            crate::pairing::wire::map_first_frame_error(e, pairing_off, peer_version)
        };
        let mut interfaces = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let name = proto::read_utf(&mut reader).map_err(first_exchange)?;
            let address_length = proto::read_u8(&mut reader).map_err(first_exchange)? as usize;
            let mut address_bytes = vec![0u8; address_length];
            reader
                .read_exact(&mut address_bytes)
                .map_err(first_exchange)?;
            let address = ip_from_bytes(&address_bytes)?;
            let bind_length = proto::read_u8(&mut reader).map_err(first_exchange)? as usize;
            let bind = if bind_length == 0 {
                None
            } else {
                let mut bind_bytes = vec![0u8; bind_length];
                reader.read_exact(&mut bind_bytes).map_err(first_exchange)?;
                Some(ip_from_bytes(&bind_bytes)?)
            };
            interfaces.push(PeerInterface {
                name,
                address,
                bind,
            });
        }
        // 真机排查要的：手机到底报了几张网卡、每张是什么地址。
        // 「4 条传输通道全超时」这种故障，第一件要排除的就是「四个名字其实指向同一个地址」
        // 或者「地址不在本机任何网卡的网段里」—— 这两件事这一行就能看出来。
        log::info(&format!(
            "手机报了 {} 张网卡：{}",
            interfaces.len(),
            interfaces
                .iter()
                .map(|i| match i.bind {
                    Some(bind) => format!("{}({}，指定源 {})", i.name, i.address, bind),
                    None => format!("{}({})", i.name, i.address),
                })
                .collect::<Vec<_>>()
                .join("，")
        ));
        if expected_interfaces > 0 && expected_interfaces != interfaces.len() {
            log::debug(&format!(
                "interface count changed: expected {} got {}",
                expected_interfaces,
                interfaces.len()
            ));
        }

        // 通道连接必须快：插上线就该连上。以前是一条条串行连、每条最多等 CONNECT_TIMEOUT，
        // 手机那边 4 条 wlan2（192.168.173.x，电脑压根没有这个网段的网卡）就能把「已连接」
        // 拖到几十秒 —— 用户看到的就是「插上一分钟了还连不上」。
        // 现在：本机没有同网段网卡的地址直接跳过（照规矩给手机回 false），其余并行连接、顺序握手。
        let local_v4 = crate::netif::local_ipv4();
        let mut plan: Vec<ChannelAttempt> = Vec::with_capacity(interfaces.len());
        // 「证明不了转发端口归属」而被跳过的回环通道数：整场会话只报一次（见下面的 info）
        let mut usb_unproven = 0usize;
        {
            let cache = unreachable_channels().lock().unwrap();
            for interface in &interfaces {
                let (target, skip) =
                    match plan_channel(interface, port, usb_forward, &local_v4, &cache) {
                        Ok(target) => (Some(target), None),
                        Err(reason) => {
                            if usb_forward.is_none() && interface.address.is_loopback() {
                                usb_unproven += 1;
                            }
                            (None, Some(reason))
                        }
                    };
                plan.push(ChannelAttempt {
                    name: interface.name.clone(),
                    address: interface.address,
                    bind: interface.bind,
                    target,
                    skip,
                });
            }
        }
        if usb_unproven > 0 {
            // 一次会话一行、info 级：这条以前只能靠「1.5 秒超时 + 4/6」去反推，太难认。
            log::info(&format!(
                "跳过 {} 条 USB_ADB 通道：本次控制连接走的是 {}（不是本机的 adb 转发），\
没有可证明属于这台设备的转发端口，不猜 127.0.0.1:{}",
                usb_unproven, address, port
            ));
        }

        // One transfer channel per network interface. 先并行把 TCP 连上（各自带超时，
        // 总耗时 = 最慢的那条，而不是所有失败通道累加），再按手机广播的顺序握手。
        let mut results: Vec<Option<io::Result<TcpStream>>> = thread::scope(|scope| {
            let mut slots: Vec<Option<io::Result<TcpStream>>> = Vec::with_capacity(plan.len());
            let handles: Vec<_> = plan
                .iter()
                .map(|attempt| {
                    // 跳过的条目没有目标可拨（`target` 是 None）—— 这里同时把「为什么没目标」
                    // 和「为什么跳过」两件事绑在一次判断上，将来改坏了编译期就会红。
                    let (Some(target), None) = (attempt.target, attempt.skip) else {
                        return None;
                    };
                    log::debug(&format!(
                        "connecting transfer channel {} -> {} (bind: {})",
                        attempt.name,
                        target,
                        attempt
                            .bind
                            .map(|b| b.to_string())
                            .unwrap_or_else(|| "system default".to_string())
                    ));
                    let bind = attempt.bind;
                    Some(scope.spawn(move || crate::netif::connect(target, CONNECT_TIMEOUT, bind)))
                })
                .collect();
            for handle in handles {
                slots.push(match handle {
                    None => None,
                    Some(handle) => Some(handle.join().unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::Other,
                            "connect thread panicked",
                        ))
                    })),
                });
            }
            slots
        });

        // cid 是「手机报的网卡清单」里的下标，不是 transfers 里的位置：清单中连不上被跳过的
        // 网卡会让后者的下标整体前移，两端算出来的通道号就对不上了。
        // 所以这里留一份完整清单，循环里只按名字查下标（interfaces 随后会被移进 Session）。
        let all_names: Vec<String> = interfaces.iter().map(|i| i.name.clone()).collect();

        // A writer/reader dedicated to the control channel: the "channel connected"
        // flags are exchanged there, not on the transfer channels.
        let mut transfers: Vec<(String, DataChannel)> = Vec::with_capacity(interfaces.len());
        let mut cw = writer.try_clone()?;
        // ---- 第一遍：能连上的都**先连上、先把报头写出去** ----
        //
        // 为什么不能一条一条来（原来是：连 0 → 报头 0 → 控制帧 0 → 等回执 → 才连 1）：
        // 平板那边是「读到第 i 个 name → 用 1.5s 预算等第 i 条 socket → 超时就判失败 → 下一个 i」。
        // 两个节奏互相依赖、互相等待 —— 平板等不到第 i 条，恰恰是因为电脑要等第 i 条的
        // 失败才去连第 i+1 条。真机现场：cid=0 的报头比平板「等 wlan0 超时」晚到 24 毫秒，
        // 于是它被当成「留给后面」的（平板日志：排队：加密通道 cid=0 → boundSpare），
        // 而后面再也不会回到 cid=0。
        //
        // 平板在握手阶段就 `wantBoundTransfers(N)` 挂好了号，所以只要所有报头在它第一次
        // 等待之前全部躺在 boundSpare 里就行 —— 它按 cid 取，取哪个都在。
        let mut prepared: Vec<Option<DataChannel>> = Vec::with_capacity(plan.len());
        let mut refused: Vec<Option<String>> = Vec::with_capacity(plan.len());
        for (index, attempt) in plan.iter().enumerate() {
            let outcome = results[index].take();
            let refusal = match (&attempt.skip, &outcome) {
                (Some(reason), _) => Some((*reason).to_string()),
                (None, Some(Err(e))) => Some(e.to_string()),
                (None, Some(Ok(_))) => None,
                (None, None) => Some("连接未完成".to_string()),
            };
            let stream = match (refusal, outcome) {
                (None, Some(Ok(stream))) => stream,
                (reason, _) => {
                    // 这张网卡连不上（比如电脑和手机的 WIFI 不在同一网段）：这一条留给第二遍
                    // 去告诉手机「跳过它」，其它通道照常建 —— 自适应多通道。
                    // 超时的先记两分钟，重连时不再白等。
                    if attempt.skip.is_none() {
                        // 按（地址, 端口）记账：只记地址会把 127.0.0.1 上「这台设备不通」
                        // 误伤到「另一台设备的另一个转发端口」（见 unreachable_channels 的文档）。
                        if let Some(target) = attempt.target {
                            unreachable_channels()
                                .lock()
                                .unwrap()
                                .insert((target.ip(), target.port()), Instant::now());
                        }
                    }
                    refused.push(reason);
                    prepared.push(None);
                    continue;
                }
            };
            if let Some(target) = attempt.target {
                unreachable_channels()
                    .lock()
                    .unwrap()
                    .remove(&(target.ip(), target.port()));
            }
            match (stream.local_addr(), stream.peer_addr()) {
                (Ok(local), Ok(remote)) => log::debug(&format!(
                    "传输通道 {} 已连接 {} → {}（目标 {}）",
                    attempt.name,
                    local,
                    remote,
                    attempt
                        .target
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "-".to_string())
                )),
                _ => log::debug(&format!("传输通道 {} 已连接", attempt.name)),
            }
            stream.set_nodelay(true)?;
            stream.set_read_timeout(Some(TRANSFER_TIMEOUT))?;
            stream.set_write_timeout(Some(TRANSFER_TIMEOUT))?;
            // ★ HFXT 报头必须**连上就发**，不能等控制通道那一次 bool/name 往返。
            // 平板是在 accept 的那一刻就 classify() 的，绑定期望下只给 ~100ms 首字节窗口。
            // 等 accepted 回来再发，它看到的就是「一个字节都没有」→ 判成静默的旧式传输
            // 通道 → 关连接（真机实测：平板 `classify got=0` → 拒，电脑这一侧收到
            // `the phone refused the transfer channel wlan0`）。
            // proto.rs 对传输通道的定义本来就是「开头就是 33 字节 HFXT 明文报头」，
            // 所以这个顺序是协议定义的一部分，不是性能优化。
            let cid = match crate::pairing::channel_open::transfer_cid(&all_names, &attempt.name) {
                Some(cid) => cid,
                None => {
                    // 名字来自 interfaces，理论上查得到；真查不到也不 panic（一条通道配错
                    // 不该拖垮整次连接），但必须说出来，否则表现只是「这条通道解不开」。
                    log::warn(&format!(
                        "网卡清单里找不到传输通道 {}，cid 兜底为 0（两端通道号可能对不上）",
                        attempt.name
                    ));
                    0
                }
            };
            // 唯一决策点：开关关着时原样返回明文通道（基线行为），打开时**在这里**就把
            // 33 字节报头写出去并接管记录层。改回先握手再发，就是今天真机上那个
            // 「4 条通道全被判成静默」—— 而它只在真机上出现，单测里两边顺序一致就看不见。
            prepared.push(Some(crate::pairing::channel_open::open_transfer_channel(
                session_keys.as_ref(),
                &attempt.name,
                cid,
                stream,
            )));
            refused.push(None);
        }

        // ---- 第二遍：按**清单顺序**逐条告诉手机，并收它的回执 ----
        //
        // 顺序必须和手机端的循环一致（它按下标 i 走），但这一步已经不再依赖「哪条先连上」：
        // 所有报头在上一遍里就已经写进各自 socket 的缓冲了，手机无论先取哪条 cid 都在。
        // 手机明确拒掉的通道（不是我们连不上）：首连结束后要单独补这几条，
        // 而不是把整条会话重来 —— 见 Session::complete_channels。
        let mut refused_by_phone: Vec<String> = Vec::new();
        for (index, attempt) in plan.iter().enumerate() {
            match prepared[index].take() {
                Some(ch) => {
                    proto::write_bool(&mut cw, true)?;
                    proto::write_utf(&mut cw, &attempt.name)?;
                    let accepted = proto::read_bool(&mut reader)?;
                    if accepted {
                        transfers.push((attempt.name.clone(), ch));
                    } else {
                        // 报头已经发出去了：对端会把这条 socket 关掉，这里丢掉即可（无副作用）。
                        drop(ch);
                        log::warn(&format!(
                            "the phone refused the transfer channel {} ({})",
                            attempt.name, attempt.address
                        ));
                        refused_by_phone.push(attempt.name.clone());
                    }
                }
                None => {
                    // 这条连不上：照旧告诉手机「跳过它」，并把回执读掉 ——
                    // 不读的话后面每一帧都会错位一格。
                    let _ = proto::write_bool(&mut cw, false);
                    let _ = proto::write_utf(&mut cw, &attempt.name);
                    let _ = proto::read_bool(&mut reader);
                    let reason = refused[index]
                        .clone()
                        .unwrap_or_else(|| "连接失败".to_string());
                    if attempt.skip.is_some() {
                        log::debug(&format!(
                            "skip transfer channel {} ({}) : {}",
                            attempt.name, attempt.address, reason
                        ));
                    } else if let Some(target) = attempt.target {
                        log::warn(&format!(
                            "cannot reach transfer channel {} ({}:{}，目标 {}) : {} — skipped",
                            attempt.name,
                            attempt.address,
                            target.port(),
                            target,
                            reason
                        ));
                    } else {
                        // 没有目标（规划阶段就跳过了）——这里理论上到不了，留一条兜底日志
                        log::debug(&format!(
                            "skip transfer channel {} ({}) : {}",
                            attempt.name, attempt.address, reason
                        ));
                    }
                }
            }
        }

        // Buffer blocks: the phone tells us how many it wants us to allocate.
        // This receiver writes straight to disk, so acknowledge without
        // allocating anything.
        let buffer_count = proto::read_i32(&mut reader)?;
        log::debug(&format!(
            "phone requested {} buffer blocks (not needed by this receiver)",
            buffer_count
        ));
        proto::write_bool(&mut cw, true)?;
        if !proto::read_bool(&mut reader)? {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "the phone could not allocate its buffer blocks (out of memory)",
            ));
        }
        proto::write_i32(&mut cw, current_file_system())?;
        proto::write_utf(&mut cw, home_dir)?;

        // 一条通道都没连上就没有会话可言：以前这里照样返回 Session，界面显示
        // 「已连接、6 条通道」，第一次点击传文件才发现「没有可用的传输通道」。
        // 手机端在握手时也会因为 connections.isEmpty() 放弃这次连接，两端口径一致。
        if transfers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "no transfer channel could be established",
            ));
        }

        // 数据通道的加密与否到这时才定下来，所以这句话只能放在这里。条数按 is_secure()
        // 实算而不是 transfers.len()：某条通道绑定失败会退回明文，报「N 条已绑定」时必须
        // 把退回的那几条单独说出来，否则这一行本身就是假话。
        if session_keys.is_some() {
            let bound = transfers.iter().filter(|(_, ch)| ch.is_secure()).count();
            log::info(&format!(
                "数据通道已绑定记录层（{} 条通道，cid/conn_seq 见各通道『已发 HFXT 报头』日志）",
                bound
            ));
            if bound < transfers.len() {
                log::warn(&format!(
                    "有 {} 条传输通道退回明文（见上面『绑定通道 … 失败，退回明文』）",
                    transfers.len() - bound
                ));
            }
        }

        reader.set_read_timeout(Some(IDLE_TIMEOUT))?;
        reader.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

        // 握手成功 = 这台手机确实是刚才连上来的那一台，此时才给它的地址开 5742 的口子。
        // 顺带把控制连接的对端地址也算上：手机报的网卡清单可能漏掉它正在用的那一张。
        let mut web_ips: Vec<IpAddr> = interfaces.iter().map(|i| i.address).collect();
        if let Ok(peer) = reader.peer_addr() {
            web_ips.push(peer.ip());
        }

        let expected_channels = interfaces.len();
        let mut session = Session {
            device: String::new(),
            #[cfg(feature = "cpui-pilot")]
            receive_observer: None,
            #[cfg(feature = "cpui-pilot")]
            send_observer: None,
            #[cfg(feature = "cpui-pilot")]
            send_progress_observer: None,
            reader,
            writer,
            transfers,
            activity: Arc::new(AtomicU64::new(0)),
            // 手里这一份就是 rebuild_transfers 唯一的密钥来源（它拿不到 connect 的局部变量）
            pairing_keys: session_keys.clone(),
            pending_opcode: None,
            pending_receive: false,
            pending_resume: None,
            // limit_epoch 取**握手开始前**的代次：若握手期间本机又改了限速，
            // 此刻 device 的代次已经变了 → 会话线程第一次 flush 就会把新值推给手机。
            // 若握手时本机显式 0 被手机的 fallback 覆盖（force_flush），用哨兵 -1 强制
            // 立刻补发一帧 0，告诉手机「我这端不限速」。
            limit_epoch: if force_flush_after_handshake {
                -1
            } else {
                epoch_before_handshake
            },
            device_limit: device,
            interfaces,
            _web_grant: WebGrant::new(web_ips),
            port,
            usb_forward,
            channels_sink: None,
            last_channel_probe: Instant::now(),
            prune_repairs_left: MAX_PRUNE_REPAIRS,
            last_prune_repair: None,
            batch_teardowns: 0,
            first_batch_at: None,
            session_began: Instant::now(),
            give_up_reason: None,
            streak_cleared: false,
            stop: None,
        };
        // ---- 首连之后：只补手机拒掉的那几条，绝不拆已经连上的 ----
        //
        // 以前这里直接返回 7 条的会话，手机紧接着自己把会话掐掉重来，用户看到
        // 「连上、断开、还是 7 条」循环。补齐是**尽力而为**的：补不上就带着 7 条
        // 继续（日志里写明「7/8 已连，剩下 wlan0#4 连不上」），不在这里报错。
        if !refused_by_phone.is_empty() {
            session.complete_channels(refused_by_phone, expected_channels);
        }
        Ok(session)
    }

    /// 真连上的传输通道名（界面上的「N 条通道」只认这个）。
    ///
    /// 和 interfaces（手机广播的网卡计划）故意分开：手机报 6 条、电脑只连上 2 条时，
    /// 界面上就该显示 2 条。以前报告用的是 interfaces，于是「显示 6 条、速度 2 条」
    /// 这个现象在用户眼里根本没有线索可查。
    pub fn channel_names(&self) -> Vec<String> {
        self.transfers
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// 会话级的「这条网卡通道该拨哪里」—— **建连、重建、补齐三处共用这一个入口**。
    ///
    /// 三处原先各自写了一遍「回环就用 local_port」，规则重复三份，改一处漏两处就会
    /// 出现「首连不猜、取消重建时又拨 127.0.0.1:手机端口」这种半修状态。现在统一走
    /// {@link channel_target}，本方法只负责把会话里那份「本设备的转发端口」递进去。
    fn channel_target_for(&self, interface: &PeerInterface) -> Result<SocketAddr, &'static str> {
        channel_target(interface, self.port, self.usb_forward)
    }

    /// 挂上通道变化的回调（引擎用来刷新界面上的通道列表）
    pub fn set_channels_sink(&mut self, sink: ChannelSink) {
        self.channels_sink = Some(sink);
    }

    /// 通道集合变了：回调一次（顺序由调用方保证只在真的变化时调）。
    fn notify_channels(&self) {
        if let Some(sink) = &self.channels_sink {
            sink(&self.channel_names());
        }
    }

    /// 空闲时探活：把已经死掉的传输通道踢出去，并把新的通道列表报给界面。
    ///
    /// 为什么必须有这一步：控制通道有 12 秒心跳，但**传输通道是哑的** —— 空闲时电脑端
    /// 既不读也不探，一条已经断掉的 TCP 连接可以静静地挂很久。手机切换网卡之后正是
    /// 这个状态：界面「已连接、6 条通道」，实际只有 2 条能写，用户看到的是「速度只有
    /// 2 条的水平，非要杀掉 App 才好」。
    ///
    /// 探法照抄手机端 hasDeadChannel()（droidcore/HFXServer.java）：先用 1ms 超时的
    /// peek 看一眼有没有数据在队，没有就非阻塞读 1 字节判 EOF —— peek/读到的这个字节
    /// 会原样留在流里，不会吃掉块头（传输中本来也不调用这个方法）。
    fn prune_dead_transfers(&mut self) {
        // 传输期间**一律不探**。理由不是"偷字节"（peek 不消费数据），而是
        // 探活（DataChannel::peer_closed → stream::probe_closed）会临时把 socket 切成非阻塞：
        // 非阻塞标志是**整条连接**的属性，
        // 而传输线程拿的是 try_clone 出来的同一个 socket —— 探活那一瞬如果传输线程
        // 正在读写同一 fd，它会拿到 WouldBlock，被当成传输错误（真机表现是偶发
        // "通道异常"、甚至整单失败，且只在空闲探活的节拍上出现，极难复现）。
        // 主循环在传输入口里本来就不会走到这里，这个判断是给"取消后传输线程还没退干净"
        // 那一小段窗口兜底的。
        if crate::control::receiving() || crate::control::sending() {
            return;
        }
        if self.last_channel_probe.elapsed() < CHANNEL_PROBE_INTERVAL {
            return;
        }
        self.last_channel_probe = Instant::now();
        let mut alive: Vec<(String, DataChannel)> = Vec::with_capacity(self.transfers.len());
        let mut suspects: Vec<(String, DataChannel, Probe)> = Vec::new();
        for (name, stream) in std::mem::take(&mut self.transfers) {
            // 判据只有 stream::probe 一份（控制循环和传输线程共用），
            // 两处一旦分叉就会出现「控制循环认为断了、传输线程认为还活着」。
            // 这里连结论带原因一起收下来：日志里写清是 FIN 还是 RST，
            // 才分得出「手机真的关了」和「我们自己看错了」。
            let state = stream.peer_state();
            if state.is_closed() {
                suspects.push((name, stream, state));
            } else {
                alive.push((name, stream));
            }
        }
        // 第二遍：可疑的先别剪，隔一会儿再探一次 —— 两次都说断才算真死。
        // 真机证据（2026-11-30 22:03 那次 `剔除 … USB_ADB(FIN), USB_ADB#2(FIN), …`）
        // 说明手机确实会成片发 FIN，所以这道确认不是为了「掩盖」掉线，而是为了把
        // 「单次探测抖动」和「对端真的关了」分开 —— 前者不该让一条好通道陪葬。
        let mut dead: Vec<(String, Probe)> = Vec::new();
        if !suspects.is_empty() {
            thread::sleep(CHANNEL_PROBE_CONFIRM);
            for (name, stream, first) in suspects {
                let second = stream.peer_state();
                if second.is_closed() {
                    // 关掉它：手机端那边下一次写会立刻失败，就不用等我们自己发现
                    stream.abort();
                    // 两次结论可能不同（第一次 FIN、第二次 RST）：日志留第二次的 —— 那才是终判
                    dead.push((name, second));
                } else {
                    log::debug(&format!(
                        "探活复核：{} 第一次判「{}」，{}ms 后是「{}」——留用",
                        name,
                        first.short(),
                        CHANNEL_PROBE_CONFIRM.as_millis(),
                        second.short()
                    ));
                    alive.push((name, stream));
                }
            }
        }
        self.transfers = alive;
        if dead.is_empty() {
            return;
        }
        let total_before = dead.len() + self.transfers.len();
        log::warn(&format!(
            "{} {}",
            crate::i18n::tr("剔除已断开的传输通道：", "removed dead transfer channels:"),
            dead.iter()
                .map(|(name, state)| format!("{}({})", name, state.short()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        self.notify_channels();
        // 「整批关闭」= 一次剪枝里死掉一半以上（见 is_batch_teardown）。
        // 第一次整批关闭仍然修补；**第二次**就不再纠缠，直接交给引擎重连。
        //
        // 为什么不接着补：真机三跑（2026-11-30 14:14）每一跑都是
        // 「补回 6/6 → 1.16 秒后手机又关掉 5 条」，靠反复重建撑着的会话里，
        // 用户看到的是「刚显示 6 条就掉、传到一半通道异常」，比干脆重连一次更差；
        // 而同一台设备新开会话一次就 6/6 的概率是 2/3。
        if is_batch_teardown(dead.len(), total_before) {
            self.batch_teardowns = self.batch_teardowns.saturating_add(1);
            let at = self.session_began.elapsed();
            if self.batch_teardowns == 1 {
                self.first_batch_at = Some(at);
            }
            let streak = BATCH_RECONNECT_STREAK.load(Ordering::Relaxed);
            if should_reconnect_after_batch(self.batch_teardowns, streak) {
                let streak = bump_batch_reconnect_streak();
                let first = self.first_batch_at.unwrap_or(at);
                log::warn(&format!(
                    "本会话第二次被整批关闭，不再修补，主动重连（第 {} 次）：第一次在第 {:.1} 秒，这一次在第 {:.1} 秒，掉了 {} 条，剩下 {} 条",
                    streak,
                    first.as_secs_f32(),
                    at.as_secs_f32(),
                    dead.len(),
                    self.transfers.len()
                ));
                self.give_up_reason = Some(format!(
                    "本会话第二次被整批关闭（第 {:.1} 秒），主动重连（第 {} 次）",
                    at.as_secs_f32(),
                    streak
                ));
                return;
            }
            // 连续几次重连都是这个形状：这台设备的通道真的不稳，不再来回折腾，
            // 只如实报出来（下一圈还会照常修补、照常显示真实条数）。
            log::warn(&format!(
                "这台设备的通道不稳定：连续 {} 次重连之后仍然是「整批关闭」（本会话第 {} 次，第 {:.1} 秒，掉了 {} 条），不再主动重连",
                MAX_BATCH_RECONNECTS,
                self.batch_teardowns,
                at.as_secs_f32(),
                dead.len()
            ));
            clear_batch_reconnect_streak();
        }
        // 剪了就补：真机上「手机回绝一条 → 顺手把已绑好的几条一起关掉」会让用户从
        // 6 条掉成 1 条。手机对 `REBUILD_REQ` 是幂等的，补回比少一条好得多。
        let dropped: Vec<String> = dead.into_iter().map(|(name, _)| name).collect();
        self.repair_pruned(&dropped);
        if self.transfers.is_empty() {
            // 一条都不剩（补也补不回来）：留着会话只会显示「已连接」却一传就失败，
            // 交给上层断线重连
            log::warn(crate::i18n::tr(
                "所有传输通道都已断开，交给上层重连",
                "all transfer channels are gone; reconnecting",
            ));
        }
    }

    /// 把刚剪掉的通道补回来（`REBUILD_REQ`，手机侧幂等）。
    ///
    /// 只用一次机会、不逐条退避：这是**空闲时的自愈**，不是首连补齐。
    /// 首连补齐（`complete_channels` / `repair_missing`）那套「每条约 3 次、
    /// 200/400/800ms 退避、每次等 1.5s 回执」是给「刚连上、还差一条」用的；
    /// 在这里重复它会把主循环按住十几秒（这段手机的心跳没人回），比少几条通道更糟。
    fn repair_pruned(&mut self, dropped: &[String]) {
        if dropped.is_empty() {
            return;
        }
        if self.prune_repairs_left == 0 {
            // 额度用完就先不补 —— 但按时间回血（见 PRUNE_REPAIR_REFILL），
            // 否则「每隔一秒掉一条」会把通道数一路啃到 4 条。
            let refilled = match self.last_prune_repair {
                Some(at) => at.elapsed() >= PRUNE_REPAIR_REFILL,
                None => true,
            };
            if refilled {
                self.prune_repairs_left = 1;
            } else {
                log::warn(&format!(
                    "自动补回的额度用完了（每 {} 秒回 1 轮，本会话共 {} 轮底额）：这次只报不补，仍缺 {} 条（{}）",
                    PRUNE_REPAIR_REFILL.as_secs(),
                    MAX_PRUNE_REPAIRS,
                    dropped.len(),
                    dropped.join("，")
                ));
                return;
            }
        }
        self.prune_repairs_left -= 1;
        self.last_prune_repair = Some(Instant::now());
        let started = Instant::now();
        let budget = started + PRUNE_REPAIR_WINDOW;
        let mut added = 0usize;
        // 两遍：真机上「刚被手机掐过」的那一小会儿，第一条常常白发一次请求
        // （手机那边的通道队列还没收拾干净），隔 150ms 再来一遍就收下了。
        // 两遍共用同一个 6 秒窗口，超了就不补了 —— 见 PRUNE_REPAIR_WINDOW。
        let mut failed: Vec<&str> = dropped.iter().map(|n| n.as_str()).collect();
        let mut interrupted = false;
        for pass in 1..=2u8 {
            if failed.is_empty() {
                break;
            }
            // 「等 6 秒」和「卡死」在用户眼里是同一件事：这里必须能被「停止接收」打断。
            // 一次 try_take 里还要 connect + 等 1.5s 回执，所以两个粒度都要查。
            if self.stop_requested() {
                interrupted = true;
                break;
            }
            if pass > 1 {
                thread::sleep(Duration::from_millis(150));
            }
            let mut still: Vec<&str> = Vec::new();
            for name in failed.drain(..) {
                if Instant::now() > budget || self.stop_requested() {
                    still.push(name);
                    continue;
                }
                if self.try_take_channel_once(name) {
                    added += 1;
                } else {
                    still.push(name);
                }
            }
            failed = still;
        }
        if self.stop_requested() {
            interrupted = true;
        }
        let total = self.interfaces.len();
        if added > 0 {
            self.notify_channels();
        }
        if interrupted && !failed.is_empty() {
            log::info(&format!(
                "用户点了停止：补回中断（已补 {} 条，仍缺 {} 条：{}）",
                added,
                failed.len(),
                failed.join("，")
            ));
            return;
        }
        if failed.is_empty() {
            log::info(&format!(
                "已补回剪掉的 {} 条传输通道：{} / {}（用时 {:.1} s）",
                added,
                self.transfers.len(),
                total,
                started.elapsed().as_secs_f32()
            ));
        } else {
            log::warn(&format!(
                "补回剪掉的 {} 条里成功 {} 条，仍缺 {}（{} / {}，用时 {:.1} s）",
                dropped.len(),
                added,
                failed.join("，"),
                self.transfers.len(),
                total,
                started.elapsed().as_secs_f32()
            ));
        }
    }

    pub fn interface_names(&self) -> String {
        self.interfaces
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Serve the control channel until the phone hangs up, asks to stop, or the
    /// local stop flag is raised.
    pub fn run(&mut self, receiver: &Arc<Receiver>, stop: &Arc<AtomicBool>) -> SessionEnd {
        // 看门狗跑在**另一个线程**里：安静 10 秒就把「本端停在哪一行」记下来。
        //
        // 为什么不能再靠主循环自己：真机上出现过「两边同时静默 16 秒，日志里连空闲心跳
        // 都没有」——主循环连 12 秒心跳断线都没判出来，说明它根本不在读超时分支里。
        // 主循环卡住时它自己也打不出日志，所以「心跳行没出现」这件事本身说明不了什么；
        // 只有另一个线程才问得出「你到底卡在哪一行」。
        let _watchdog = crate::progress::spawn(
            Duration::from_millis(250),
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        self.serve(receiver, stop)
    }

    fn serve(&mut self, receiver: &Arc<Receiver>, stop: &Arc<AtomicBool>) -> SessionEnd {
        // 存一份给传输循环看：那几个循环跑起来之后主循环是不转的，
        // 不存的话「停止」要等传完才生效（手机上会因此凑出两台电脑）。
        self.stop = Some(Arc::clone(stop));
        let mut last_activity = Instant::now();
        // 空闲时每 30 秒留一行「本端还活着、收发到第几条」：真机上出现过
        // 「电脑日志停在 `控制帧: 20`、进程还活着、平板也静默」，那时分不出电脑是在
        // 正常轮询、还是卡在某个写/读里 —— 有这个心跳，最后一条日志就能回答它。
        let mut idle_note: Option<Instant> = None;
        // 用较短的读超时轮询 stop 标志；手机端每隔几秒会发心跳
        let _ = self
            .reader
            .set_read_timeout(Some(Duration::from_millis(500)));
        loop {
            // 每一圈都把读超时钉回 500ms：上面那些分支里临时放宽到 120 秒（等大文件
            // 结论、等重建），只要有一条路径忘了还原，主循环就会安静地卡在长超时里 ——
            // 日志上看着和「卡死在某个写里」一模一样。钉在这里就不依赖分支自觉了。
            let _ = self
                .reader
                .set_read_timeout(Some(Duration::from_millis(500)));
            crate::progress::mark("主循环顶部");
            if stop.load(Ordering::Relaxed) {
                return SessionEnd::Stopped;
            }
            // 空闲时探一次传输通道：手机切换网卡之后，那些 TCP 连接早就死了，
            // 而控制通道（走 adb / 另一张网卡）还是好的 —— 不探的话界面会一直
            // 显示「已连接、N 条通道」，实际只有少数几条能写。
            //
            // 放在主循环顶部：这一圈本来就是 500ms 读超时轮询，加一次 peek 是微秒级；
            // 传输入口（handle_receive / handle_send）内部不经过这里，所以不会在
            // 传输中把块头偷走。
            self.prune_dead_transfers();
            // 整批关闭第二次之后不再修补：交给引擎重连（见 prune_dead_transfers）
            if let Some(reason) = self.give_up_reason.take() {
                return SessionEnd::Disconnected(reason);
            }
            // 这个会话活够久了：之前那些「整批关闭 → 重连」的连击可以清零，
            // 否则一台偶尔抖一次的设备会把计数器攒到上限，之后就再也不主动重连了。
            if !self.streak_cleared && self.session_began.elapsed() >= STABLE_SESSION {
                clear_batch_reconnect_streak();
                self.streak_cleared = true;
            }
            if self.transfers.is_empty() {
                // 一条可用通道都不剩：报断开，让引擎重连（重连会重新握手、重新报通道，
                // 界面的通道数也跟着变成新的）
                return SessionEnd::Disconnected("all transfer channels are gone".to_string());
            }
            // 空闲时也要把「本机改了限速」推过去：这时主循环在 500ms 的读超时里转，
            // 不推的话用户改完设置要等下一次握手才同步（手机上会一直显示旧值）。
            if let Err(e) = self.flush_speed_limit() {
                return SessionEnd::Disconnected(describe_read_error(&e));
            }
            // 取消之后重建通道时，手机端可能已经把下一单排上了（REQUEST_RECEIVE，
            // 见 rebuild_transfers）：那一帧和它的文件清单都已经读好存在 pending 里，
            // 处理它要 receiver，只能回到这里办。
            //
            // 必须排在「读下一帧」之前：手机端此刻正卡在等 RESUME_REPLY 上，
            // 我们晚回它就一直停在那儿（队列里剩下的那几个文件也就一直不开始）。
            if self.pending_receive {
                self.pending_receive = false;
                let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
                let result = self.handle_receive(receiver);
                let _ = self
                    .reader
                    .set_read_timeout(Some(Duration::from_millis(500)));
                if let Err(e) = result {
                    return SessionEnd::Disconnected(format!("{}", e));
                }
                last_activity = Instant::now();
                continue;
            }
            // 传输期间偷看控制通道时会先把指令头取走，这里优先处理暂存的那条
            let id = match self.pending_opcode.take() {
                Some(id) => {
                    last_activity = Instant::now();
                    idle_note = None;
                    id
                }
                None => match {
                    crate::progress::mark("等下一个控制帧（500ms 轮询）");
                    proto::read_i16(&mut self.reader)
                } {
                    Ok(id) => {
                        crate::progress::frame();
                        last_activity = Instant::now();
                        idle_note = None;
                        id
                    }
                    Err(e) if is_timeout(&e) => {
                        // 手机每 3 秒一次心跳：连着 12 秒一个字都没收到就是断了
                        if last_activity.elapsed() > HEARTBEAT_TIMEOUT {
                            return SessionEnd::Disconnected(describe_read_error(&e));
                        }
                        // 空闲心跳：只有「安静超过 5 秒」才记，之后每 30 秒一行。
                        // 它证明的是「主循环还在转」——和「卡在某个写里」正好相反，
                        // 而这两种情况在日志上原本一模一样（都只剩最后一条帧）。
                        let quiet = last_activity.elapsed();
                        let due = match idle_note {
                            None => quiet >= Duration::from_secs(5),
                            Some(at) => at.elapsed() >= Duration::from_secs(30),
                        };
                        if due {
                            idle_note = Some(Instant::now());
                            log::info(&format!(
                                "控制通道空闲：{} 秒没有新帧（已收 {} 条记录，已回 {} 条），本端仍在轮询",
                                quiet.as_secs(),
                                self.reader.records_read(),
                                self.writer.records_sent()
                            ));
                        }
                        continue;
                    }
                    Err(e) => {
                        return SessionEnd::Disconnected(describe_read_error(&e));
                    }
                },
            };
            // -v 时把每一帧控制指令记下来：空闲时「控制通道有没有在转」只能从
            // 这里看出来（排查 30 秒一整圈断线时靠它定位到主循环被探活按住了）。
            log::debug(&format!("控制帧: {}", id));
            // 处理指令期间用长一点的超时（手机端处理大文件需要时间）
            let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
            crate::progress::opcode(id);
            crate::progress::mark("处理控制帧");
            let result = match id {
                controller::SHUTDOWN => return SessionEnd::Shutdown,
                // 20 = PING：手机的心跳（它靠「写不出去」发现断线，不需要回帧）。
                // 这里刻意什么都不做 —— 每 3 秒回一帧只会让两端的帧流更难对账。
                // 真机排查提示：日志里 `控制帧: 20` 之后若两边都静默，说明心跳已经发出、
                // 而对面在等一个协议里从来不存在的"回声"。
                controller::PING => Ok(()),
                controller::CHECK_PENDING => self.handle_check_pending(),
                controller::PAUSE_STATE => self.handle_pause_state(),
                controller::SPEED_LIMIT => self.handle_speed_limit(),
                // 309：手机的队列快照。正常只在空闲时来（用户又勾了 / 删了排队项），
                // 整表覆盖进登记表，界面下一帧就能看见「等待中」那几块。
                controller::QUEUE_STATE => self.handle_queue_state(),
                controller::LIST_FILES => self.handle_list_files(),
                controller::DELETE_FILE => self.handle_delete(),
                controller::MKDIR => self.handle_mkdir(),
                controller::REQUEST_RECEIVE => self.handle_receive(receiver),
                controller::REQUEST_SEND => self.handle_send(),
                // 305：续传查询本该紧跟 REQUEST_RECEIVE、由 handle_receive 同步读掉。
                // 万一那帧 REQUEST_RECEIVE 落在了重建窗口里（见 rebuild_transfers），
                // 只剩这一帧漏到主循环：先把载荷（整份文件清单）读干净存起来，
                // 下一圈的开头按「下一单」补办 —— 只读帧头就走，文件名就成了下一个帧头。
                controller::RESUME_QUERY => self.stash_resume_query(),
                // 306：这个方向的续传状态帧只该由 handle_send 里的 read_resume_state 读。
                // 出现在别处就把载荷读干净再丢（留着它同样是帧序错位）。
                controller::RESUME_STATE => self.discard_resume_state(),
                // 302：结论帧正常只在传输收尾读，漏到这里说明时序错位，读干净别留半帧
                controller::RESULT => self.discard_result(),
                other => {
                    // 不认识的控制指令就忽略（协议要求老客户端也能兼容），别断开连接，
                    // 否则新手机端 + 旧电脑端会陷入"连上-被踢-重连"的死循环
                    let _ = self
                        .reader
                        .set_read_timeout(Some(Duration::from_millis(500)));
                    log::warn(&format!(
                        "{} {}（已忽略）",
                        crate::i18n::tr("收到不认识的控制指令", "unknown controller command"),
                        other
                    ));
                    Ok(())
                }
            };
            let _ = self
                .reader
                .set_read_timeout(Some(Duration::from_millis(500)));
            // 这条指令可能执行了很久（传输 / 取消后的重建，实测重建要 13 秒）。
            // 期间手机端的心跳是**在这条指令内部**被就地处理掉的，没有更新
            // last_activity；回到循环里若正好赶上一次读超时，就会拿十几秒前的
            // 时间戳去比 12 秒的心跳上限 —— 明明刚重建成功 9 条通道，
            // 下一秒却报「连接超时」把会话拆掉（真机 2026-11-21 撞见）。
            // 指令正常返回就说明对端一直活着，直接把计时器归零。
            crate::progress::opcode(-1);
            crate::progress::mark("控制帧处理完毕");
            if result.is_ok() {
                last_activity = Instant::now();
            }
            if let Err(e) = result {
                return SessionEnd::Disconnected(format!("{}", e));
            }
        }
    }

    /// 304：取消之后把传输通道重新连回来（会话不断）。
    ///
    /// 手机端发完 CANCEL 只关传输通道、控制通道留着，就在这儿等我们连回去。
    /// 每条通道：connect → 发 REBUILD_REQ{名字} → 等 REBUILD_ACK{bool}；
    /// 等 ACK 期间手机端的暂停同步可能还在飞，就地处理掉，别让帧序错位。
    ///
    /// 一条都没恢复就返回错误：留着一条都传不了的会话，界面会一直显示"已连接"、
    /// 一传就失败，还不如老老实实断线重连。
    ///
    /// 帧流上的硬规矩（上一轮错位的根因）：**每一条退出路径上都不许留下没读走的变长载荷**。
    /// 也就是说帧头读下来之后，要么当场把载荷读完，要么把「还没读完」这件事记下来
    /// 交给能读完的人 —— 绝不允许"读了 opcode 就 break/return"。
    ///
    /// 「手机端要开下一单」（REQUEST_RECEIVE + RESUME_QUERY）的策略：读下来、存进
    /// pending_receive / pending_resume，等重建彻底结束回主循环再办（那里才有 receiver）。
    /// 为什么这样延迟是安全的 —— 时序的闸门在电脑手里：
    ///   * 手机端发完 RESUME_QUERY 就停在那里等 RESUME_REPLY，位图没拿到之前它不会往
    ///     任何传输通道写一个字节（对端 handle_resume_query 的那段逻辑就是这么写的）；
    ///   * RESUME_REPLY 是主循环重新进入 handle_receive 之后才发的，而那时重建已经结束了
    ///     —— 不存在"重建还没收全通道、手机已经开始发块"的窗口；
    ///   * 重建只成功一部分也没关系：这一单的通道集合就是 self.transfers 里剩下的那些，
    ///     handle_receive 按它们 spawn 读线程，手机端也只往它 ACK 过的那几条上写，
    ///     少几条通道只是慢一点，不会写丢；
    ///   * 一条都没重建回来的话，rebuild_transfers 照旧返回错误（下面那支），会话断掉、
    ///     pending 里的那一单一起作废：没有能收的通道，硬留着会话只会让手机端卡在等
    ///     RESUME_REPLY 上直到超时，还不如老实断线重连。
    fn rebuild_transfers(&mut self) -> io::Result<usize> {
        // 先告诉手机"这是取消，不是断线" —— 本机点「中断发送」时它还不知道；
        // 手机自己点的取消，这一帧重复一次也无害（它是幂等的）。
        log::warn(crate::i18n::tr(
            "开始重建传输通道（已通知手机端取消）",
            "rebuilding the transfer channels",
        ));
        // 先把这一轮用过的通道名字记下来（下面 self.transfers 会被整个取空）。
        let names: Vec<String> = self
            .transfers
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        // 旧通道必须**扔掉**，不能只 shutdown：shutdown 只发 FIN，手机端那头照样能
        // 继续往这条连接里写（FIN 只表示"我不发了"），它要写到自己的发送缓冲满了才
        // 发现 —— 真机实测这一刻要拖 4~5 秒，手机还在按满速往一条死连接里灌数据，
        // 用户看到的就是「点了取消，进度条挂着不动，二十秒后才开始下一单」。
        // 所以先把 SO_LINGER 设成 0（关闭时回 RST 而不是 FIN），再 drop：手机下一次写
        // 立刻抛 "Connection reset by peer"，发块线程当场退出。
        // （linger=0 只影响 close 的收尾方式，对正常收发没有副作用。）
        //
        // 先关+发帧、还是先发帧+关？这里保持「先关再发帧」：这一段跑在会话线程上，
        // 主循环里那条「先写 CANCEL」的快路径通常已经先把帧发出去了（claim_cancel_frame），
        // 走到这里时多半不用再写。
        // （read_transfer_channel / handle_receive 的等待循环里已经关过一遍，
        //   这里再关一次是幂等的，覆盖"线程已经正常 EOF 退出"的情形。）
        let old_transfers = std::mem::take(&mut self.transfers);
        for (_, stream) in old_transfers.iter() {
            stream.abort();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        drop(old_transfers);
        // 整个取消过程只写**一帧**（CANCEL 或 CANCEL_DISCARD）：它是「重建握手」的开场白，
        // 不是可重复的指令。第二次点「取消 → 保留」会被 control::cancel_receive 的幂等闸门
        // 挡掉；等待循环里通常已经抢先把这一帧写出去了（claim_cancel_frame），这里只是兜底
        // （比如线程已经全部正常退出、等待循环没机会发现取消）。
        if crate::control::claim_cancel_frame() {
            // CANCEL_DISCARD 是「取消，并且接收方丢弃自己这轮收到的半成品」：
            //   * 发送方向（电脑是发件方，半截文件在手机）：用户选了「不保留」就要
            //     让手机把它写了一半的文件和续传日志删掉 —— CANCEL_DISCARD；
            //   * 接收方向（手机是发件方，半截文件在电脑）：用户选了「不保留」时
            //     电脑本地仍由 finish_with(false) 删除半成品，同时也发 CANCEL_DISCARD，
            //     让手机发件端知道「对端未保留已收到的部分」，从而显示诚实的取消文案。
            //     该通知只影响手机发件端的提示，手机原始源文件绝不能被删除；
            //     只有发送方向才是在要求手机接收端删除它已收到的半成品。
            // 任一方向只要是「保留进度」就仍发普通 CANCEL。
            let sending = crate::control::sending();
            let receiving = crate::control::receiving();
            let discard_selected = crate::control::discard_partial();
            let notify_discard = discard_selected && (sending || receiving);
            let opcode = cancel_frame_opcode(sending, receiving, discard_selected);
            if notify_discard && sending {
                log::warn(crate::i18n::tr(
                    "已通知手机：把没传完的文件和续传记录删掉（CANCEL_DISCARD）",
                    "the phone was told to remove the incomplete file (CANCEL_DISCARD)",
                ));
            } else if notify_discard {
                log::warn(crate::i18n::tr(
                    "已通知手机：电脑端选择不保留已收到的部分（CANCEL_DISCARD；仅告知取消原因，不删除手机源文件）",
                    "the phone was told the computer discarded the partially received data (CANCEL_DISCARD notice; phone source files are never deleted)",
                ));
            }
            // 兜底那一帧同样带超时：这里要是顶满 15 秒的写超时，
            // 「取消 → CANCEL 发出」这段时间又回到十几秒（用户看到的就是进度还在涨）。
            let _ = self.write_control_frame_within(opcode, CANCEL_FRAME_TIMEOUT);
        }
        if names.is_empty() {
            return Ok(0);
        }
        // 等手机端 ACK 的总窗口。手机那边要"等传输线程退出（最长 15s）+ 每条新通道
        // 400ms 分类 + takeTransferChannel"，6 条要 2~12 秒；以前只给 20 秒，
        // 实测（PC 端「中断发送」）会超时把整条会话拆掉。给到 45 秒，超时仍然按失败处理。
        //
        // 读超时本身用短的（500ms）轮询，不是一次等 45 秒：45 秒里点了「停止」
        // 会一直卡在 read 上，stop_engine 的 join 就得陪着等 —— 界面按停止要卡 45 秒。
        // 真正的总窗口由下面的 deadline 控制，超时才按失败处理。
        let rebuild_deadline = Instant::now() + Duration::from_secs(45);
        // 轮询用短超时只是为了让 stop 能被及时看到，但**不能直接拿短超时去读 i16**：
        // 帧头两个字节若分在两个 TCP 片段里到达，第一个字节读到、第二个超时，
        // 这条控制通道从此错位一拍。所以照 poll_control_during_transfer 的写法，
        // 先用 peek 确认整帧到了再正式读。
        let _ = self
            .reader
            .set_read_timeout(Some(Duration::from_millis(200)));
        // 重建时的 cid 同样必须是「手机报的网卡清单」下标 —— 这里不能用上面那份 names：
        // 它是上一轮**连上的**通道名，中间被跳过的网卡不在里面，下标会比清单里小。
        // 那正是「取消重连后某条通道莫名其妙解不开」的来源，所以从 interfaces 重新取。
        let all_names: Vec<String> = self.interfaces.iter().map(|i| i.name.clone()).collect();
        // 先把「名字 → 目标地址」整批算出来：下面要预连接，握手循环里还要用同一份。
        let plan: Vec<(String, SocketAddr, Option<IpAddr>)> = names
            .into_iter()
            .filter_map(|name| {
                let interface = match self.interfaces.iter().find(|iface| iface.name == name) {
                    Some(interface) => interface.clone(),
                    None => {
                        log::warn(&format!("rebuild: unknown channel {name}"));
                        return None;
                    }
                };
                // 和建连时**同一个纯函数**：回环通道只有证明得了转发端口归属才拨，
                // 否则跳过（否则「取消后重建」会绕回「拨 127.0.0.1:手机端口」那个缺陷）。
                // 这条通道本来就连上过才会进 names，所以实际到不了 Err —— 但规则必须一致，
                // 不能留一条“另一条路”能让猜出来的端口溜进去。
                let target = match self.channel_target_for(&interface) {
                    Ok(target) => target,
                    Err(reason) => {
                        log::warn(&format!(
                            "rebuild: 跳过通道 {}（{}）：{}",
                            name, interface.address, reason
                        ));
                        return None;
                    }
                };
                Some((name, target, interface.bind))
            })
            .collect();
        // 预连接：把这一批通道一次全连上，再逐条做握手。
        //
        // 手机端每收一条连接要付一个 100ms 的「分类窗口」（它在 accept 线程里串行做，
        // 靠「连上之后安静不安静」区分控制通道和传输通道），而 connect 本身只要几毫秒。
        // 以前是「连一条 → 发 REQ → 等 ACK → 连下一条」，那 6 个 100ms 全落在握手窗口里，
        // 光分类就 0.6 秒；而这些连接早一秒躺进它的 accept 队列是没关系的 ——
        // 它那边这会儿正忙着等自己的传输线程退出（真机 1 秒左右），分类正好和那段并行。
        // 握手开始时通道已经在它的待领队列里，一条只要几毫秒。
        let mut pre: Vec<Option<TcpStream>> = Vec::with_capacity(plan.len());
        for (name, target, bind) in &plan {
            let stream = crate::netif::connect(*target, CONNECT_TIMEOUT, *bind).ok();
            match stream.as_ref() {
                Some(stream) => {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(TRANSFER_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(TRANSFER_TIMEOUT));
                }
                None => log::debug(&format!(
                    "rebuild: 通道 {} 预连接失败，握手时再试一次",
                    name
                )),
            }
            pre.push(stream);
        }
        let mut rebuilt: Vec<(String, DataChannel)> = Vec::with_capacity(plan.len());
        for (index, (name, target, bind)) in plan.into_iter().enumerate() {
            let mut prepared = pre[index].take();
            // 为什么这里要允许「重连一次」：手机端从收到 CANCEL 到真正进入重建握手，
            // 中间隔着它自己的传输线程退出（真机实测 1~6 秒）。我们这个 socket 要是
            // 比它早到，就会落在它「还没登记要通道」的空窗里 —— 那边 accept 线程把这种
            // 安静连接当成上一轮的残留关掉，于是这一条通道永远等不到，手机端白等一个
            // 读超时（以前 12 秒）才回 REBUILD_ACK false，整条队列就卡在那里不开工。
            // 重连一次能把这条通道捡回来，代价只有一次 connect。
            let mut restored: Option<DataChannel> = None;
            let channel_started = Instant::now();
            for attempt in 0..2 {
                // 第一次用预连接好的那条；它没连上或者被手机端拒了，这里再连一条。
                let stream = match prepared.take() {
                    Some(stream) => stream,
                    None => match crate::netif::connect(target, CONNECT_TIMEOUT, bind) {
                        Ok(stream) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(TRANSFER_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(TRANSFER_TIMEOUT));
                            stream
                        }
                        Err(e) => {
                            log::warn(&format!(
                                "{} {}: {} — {}",
                                crate::i18n::tr("重建通道失败", "cannot rebuild channel"),
                                name,
                                target,
                                e
                            ));
                            break;
                        }
                    },
                };
                // ★ 和建连循环**同一个顺序**：连上就先发 33 字节 HFXT 报头，然后才在控制通道
                // 上发 REBUILD_REQ。等 REBUILD_ACK 回来再发，平板那边早已把这条安静连接
                // 当成「上一轮的残留 / 静默的旧式通道」关掉（它的 classify 窗口约 100ms）——
                // 症状是「取消后重连，通道全丢」，而单测里两边顺序一致，根本看不见。
                let cid = match crate::pairing::channel_open::transfer_cid(&all_names, &name) {
                    Some(cid) => cid,
                    None => {
                        log::warn(&format!(
                            "重建时网卡清单里找不到通道 {}，cid 兜底为 0（两端通道号可能对不上）",
                            name
                        ));
                        0
                    }
                };
                let mut channel = Some(crate::pairing::channel_open::open_transfer_channel(
                    self.pairing_keys.as_ref(),
                    &name,
                    cid,
                    stream,
                ));
                proto::write_i16(&mut self.writer, controller::REBUILD_REQ)?;
                proto::write_utf(&mut self.writer, &name)?;
                self.writer.flush()?;
                loop {
                    // 重建要等 REBUILD_ACK（读超时 45 秒）。这里点了「停止」也得能走开，
                    // 否则 stop_engine 的 join 会把界面卡住这么久。
                    if self.stop_requested() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
                    }
                    if Instant::now() > rebuild_deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "rebuild timed out"));
                    }
                    let id = match self.pending_opcode.take() {
                        Some(id) => id,
                        None => {
                            let mut window = [0u8; 2];
                            match self.reader.peek(&mut window) {
                                // 对端把控制通道关了
                                Ok(0) => {
                                    return Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "control channel closed by peer",
                                    ))
                                }
                                // 半个帧头：下一轮再看（此时一个字节都还没读走）
                                Ok(n) if n < 2 => continue,
                                Ok(_) => {
                                    let _ =
                                        self.reader.set_read_timeout(Some(Duration::from_secs(45)));
                                    proto::read_i16(&mut self.reader)?
                                }
                                // 200ms 没数据：回去再看一眼 stop / deadline
                                Err(e) if is_timeout(&e) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                    };
                    match id {
                        controller::REBUILD_ACK => {
                            if proto::read_bool(&mut self.reader)? {
                                log::debug(&format!("rebuild: channel {} is back", name));
                                // 通道在连上那一刻就已经绑好了（报头也发出去了），这里只是收下它。
                                restored = channel.take();
                            } else {
                                log::warn(&format!(
                                    "{} {}",
                                    crate::i18n::tr("手机端没有收下通道", "the phone refused the channel"),
                                    name
                                ));
                            }
                            break;
                        }
                        controller::RESULT => self.discard_result()?,
                        // 重建期间手机端照旧会发暂停同步、翻目录、取消：必须当场应答，
                        // 否则它那边会卡在 controlLock 上等应答（界面的目录请求），
                        // 重建循环也跟着停摆。以前这里一律 break + 不读载荷，帧流直接错位。
                        controller::PING
                        | controller::CANCEL
                        | controller::CANCEL_DISCARD
                        | controller::PAUSE_STATE
                        | controller::SPEED_LIMIT
                        // 309：队列快照也是「走到哪儿都能吞」的那种 —— 它载荷变长，
                        // 当 pending 留给主循环会把后面的帧读错位
                        | controller::QUEUE_STATE
                        | controller::LIST_FILES
                        | controller::DELETE_FILE
                        | controller::MKDIR
                        | controller::CHECK_PENDING
                        // 手机端正常断开前会发这一帧：当成断线报上去（不是"意外帧"），
                        // 否则要干等到 45 秒的 deadline 才失败，界面卡在那儿不动
                        | controller::SHUTDOWN => self.handle_control_frame(id)?,
                        // 手机端要开「下一单」（多选排队）。REQUEST_RECEIVE 自己不载荷，
                        // 真正带载荷的是紧跟其后的一帧 RESUME_QUERY（整份文件清单）。
                        // 这里只做记号、把帧头吃掉是安全的；清单那一帧由下面那支读干净。
                        controller::REQUEST_RECEIVE => self.note_pending_receive(),
                        // 清单来了：载荷当场读完存进 pending_resume（回主循环再回位图）。
                        // 也可能 REQUEST_RECEIVE 已经落在重建窗口之前，这里补上记号。
                        controller::RESUME_QUERY => self.stash_resume_query()?,
                        // 306：反方向的续传状态帧。重建期间没有 handle_send 在读它，
                        // 也没有能接手它的人 —— 载荷读干净丢掉，绝不能留在流里。
                        controller::RESUME_STATE => self.discard_resume_state()?,
                        // 手机来电脑取文件（发送方向的「下一单」）：它的载荷变长，
                        // 而重建窗口里跑不了 handle_send —— 同样读干净丢掉。
                        controller::REQUEST_SEND => self.discard_send_request()?,
                        other => {
                            // 认不出来的帧：协议里没有"帧长"字段，它有没有载荷、
                            // 载荷多长都无从得知。但**不能**因此放弃重建 —— 那等于因为
                            // 手机上多传了一帧就把整条会话拆掉（就是这一轮报的那个 bug）。
                            // 只吃掉它的 opcode（和主循环遇到不认识指令时一模一样：
                            // 警告 + 忽略），重建继续等 ACK。
                            log::warn(&format!(
                                "{} {}（已忽略，重建继续）",
                                crate::i18n::tr(
                                    "重建通道时收到不认识的控制帧",
                                    "unknown control frame while waiting for REBUILD_ACK",
                                ),
                                other
                            ));
                        }
                    }
                }
                if let Some(channel) = restored {
                    // 每条通道恢复要多久，是「取消之后下一单多久才开跑」里最大的一块。
                    // 打这一行（debug 级）是为了以后不用再靠猜：真机实测 300~400ms/条，
                    // 大头是手机端 accept 线程里那 100ms 分类窗口（一次只处理一条连接）。
                    log::debug(&format!(
                        "rebuild: channel {} restored in {} ms",
                        name,
                        channel_started.elapsed().as_millis()
                    ));
                    // 加密与否在连上那一刻就按建连循环同一个决策点定下了（密钥取自
                    // self.pairing_keys —— 这个 &mut self 方法原来根本拿不到它）。这里
                    // **不能**再绑一次：那会写出第二个 33 字节报头，平板必然判错。
                    rebuilt.push((name.clone(), channel));
                    break;
                }
                if attempt == 0 {
                    log::warn(&format!(
                        "{} {}",
                        crate::i18n::tr(
                            "手机端没能在窗口里收下通道，重连一次",
                            "the phone did not take the channel in time, retrying once",
                        ),
                        name
                    ));
                }
            }
        }
        if rebuilt.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "no transfer channel could be rebuilt",
            ));
        }
        let count = rebuilt.len();
        self.transfers = rebuilt;
        // 重建只收回一部分通道时，界面上的通道数要跟着掉（否则又是「显示 N 条、
        // 实际更少」）。名字顺序可能和原来不同，但界面只关心条数和名字集合。
        self.notify_channels();
        // 回到主循环前把轮询用的超时恢复过来
        let _ = self
            .reader
            .set_read_timeout(Some(Duration::from_millis(500)));
        Ok(count)
    }

    /// 首连结束后「差几条通道」的补齐：**只补缺的那几条，绝不拆已连上的**。
    ///
    /// 为什么需要：真机首连经常是 7/8 —— 手机对最后一条回 false（它那边等超时了），
    /// 紧接着整条会话被它自己掐掉重来，用户看到「连上、断开、还是 7 条」循环，
    /// 直到某一轮碰巧凑齐 8 条（日志 2026-11-28 14:56 / 15:00 两段：
    /// `the phone refused the transfer channel wlan0#4` → `只连上 7 条通道` → 4 秒后重连）。
    ///
    /// 这里复用「取消后重建」那套单通道协议（`REBUILD_REQ{名字}` / `REBUILD_ACK{bool}`）：
    /// 手机端读帧线程随时能领一条通道（HFXService：读到 CANCEL / REBUILD_REQ 时补一次，幂等），
    /// 所以它不要求先 CANCEL、也不要求把已有的通道拆掉。
    ///
    /// 三条纪律：
    ///   1. **不动已连上的通道**：只把补齐成功的追加进 self.transfers；
    ///   2. **有上限**：最多 3 次、退避 200/400/800 ms、每次等 ACK 最多 1.5 s；
    ///      失败就明说「N/M 已连，剩下这条连不上」，**不返回错误**（少一条比断线好）；
    ///   3. **不抢主循环**：补齐跑在会话启动之前，控制通道此时还没人读；期间的暂停/目录帧
    ///      就地处理，轮到主循环时不会留下"没人读的帧"。
    pub fn complete_channels(&mut self, missing: Vec<String>, expected: usize) -> usize {
        if missing.is_empty() {
            return 0;
        }
        let connected = self.transfers.len();
        let report = repair_missing(&missing, connected, expected, |name, _attempt| {
            self.try_take_channel_once(name)
        });
        for (debug, line) in &report.lines {
            if *debug {
                log::debug(line);
            } else {
                log::info(line);
            }
        }
        if report.added > 0 {
            // 通道集合变了：界面上的条数要跟着涨（和重建成功时同一条路径）
            self.notify_channels();
        }
        report.added
    }

    /// 补一条通道：connect → 发 HFXT 报头 → REBUILD_REQ → 等 REBUILD_ACK。
    ///
    /// 返回 true 表示手机收下了（此时通道已经追加进 self.transfers）。
    fn try_take_channel_once(&mut self, name: &str) -> bool {
        let interface = match self.interfaces.iter().find(|i| i.name == name) {
            Some(interface) => interface.clone(),
            None => return false,
        };
        // 和建连 / 重建**同一个纯函数**：回环通道证明不了转发端口归属就跳过，
        // 不拿手机的远端端口去拨 127.0.0.1（否则补齐会把猜出来的端口再拨一次）。
        let target = match self.channel_target_for(&interface) {
            Ok(target) => target,
            Err(reason) => {
                log::debug(&format!(
                    "补齐 {} 跳过（{}）：{}",
                    name, interface.address, reason
                ));
                return false;
            }
        };
        let stream = match crate::netif::connect(target, CONNECT_TIMEOUT, interface.bind) {
            Ok(stream) => stream,
            Err(e) => {
                log::debug(&format!("补齐 {}：connect 失败 {}", name, e));
                return false;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(TRANSFER_TIMEOUT));
        let _ = stream.set_write_timeout(Some(TRANSFER_TIMEOUT));
        // ★ 和建连 / 重建**同一个顺序**：连上就先发 33 字节 HFXT 报头，再发 REBUILD_REQ。
        // 反过来的话平板那边（100ms 首字节窗口）会把它当成静默的旧式连接关掉。
        let all_names: Vec<String> = self.interfaces.iter().map(|i| i.name.clone()).collect();
        let cid = crate::pairing::channel_open::transfer_cid(&all_names, name).unwrap_or(0);
        let channel = crate::pairing::channel_open::open_transfer_channel(
            self.pairing_keys.as_ref(),
            name,
            cid,
            stream,
        );
        if proto::write_i16(&mut self.writer, controller::REBUILD_REQ).is_err()
            || proto::write_utf(&mut self.writer, name).is_err()
            || self.writer.flush().is_err()
        {
            return false;
        }
        let deadline = Instant::now() + COMPLETE_ACK_WINDOW;
        match self.await_rebuild_ack_short(name, deadline) {
            Ok(Some(true)) => {
                self.transfers.push((name.to_string(), channel));
                true
            }
            Ok(Some(false)) => {
                log::debug(&format!("补齐 {}：手机没有收下这条通道", name));
                false
            }
            Ok(None) => {
                log::debug(&format!(
                    "补齐 {}：{}ms 内没等到回执",
                    name,
                    COMPLETE_ACK_WINDOW.as_millis()
                ));
                false
            }
            Err(e) => {
                log::debug(&format!("补齐 {}：控制通道出错 {}", name, e));
                false
            }
        }
    }

    /// 等一帧 REBUILD_ACK（补齐用，窗口短、不杀会话）。
    ///
    /// 和 rebuild_transfers 里那段循环守同一套规矩：**每条退出路径都不许留下没读走的载荷**。
    /// 没有直接复用那一段，是因为它和「取消 / 45 秒窗口 / 每条重连两次」绑在一起 ——
    /// 动它就得连带验证取消路径，而补齐只需要「短窗口 + 失败不杀会话」这一种语义。
    fn await_rebuild_ack_short(
        &mut self,
        name: &str,
        deadline: Instant,
    ) -> io::Result<Option<bool>> {
        let _ = self
            .reader
            .set_read_timeout(Some(Duration::from_millis(200)));
        loop {
            if self.stop_requested() {
                return Ok(None);
            }
            if Instant::now() > deadline {
                return Ok(None);
            }
            let id = match self.pending_opcode.take() {
                Some(id) => id,
                None => {
                    let mut window = [0u8; 2];
                    match self.reader.peek(&mut window) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "control channel closed by peer",
                            ))
                        }
                        Ok(n) if n < 2 => continue,
                        Ok(_) => {
                            let _ = self.reader.set_read_timeout(Some(Duration::from_secs(1)));
                            proto::read_i16(&mut self.reader)?
                        }
                        Err(e) if is_timeout(&e) => continue,
                        Err(e) => return Err(e),
                    }
                }
            };
            match id {
                controller::REBUILD_ACK => return Ok(Some(proto::read_bool(&mut self.reader)?)),
                controller::RESULT => self.discard_result()?,
                controller::PING
                | controller::CANCEL
                | controller::CANCEL_DISCARD
                | controller::PAUSE_STATE
                | controller::SPEED_LIMIT
                | controller::QUEUE_STATE
                | controller::LIST_FILES
                | controller::DELETE_FILE
                | controller::MKDIR
                | controller::CHECK_PENDING
                | controller::SHUTDOWN => self.handle_control_frame(id)?,
                controller::REQUEST_RECEIVE => self.note_pending_receive(),
                controller::RESUME_QUERY => self.stash_resume_query()?,
                controller::RESUME_STATE => self.discard_resume_state()?,
                controller::REQUEST_SEND => self.discard_send_request()?,
                other => log::warn(&format!(
                    "补齐 {} 时收到不认识的控制帧 {}（已忽略，补齐继续）",
                    name, other
                )),
            }
        }
    }

    /// 304：传输线程都退出了，但手机的 CANCEL 可能还在路上
    /// （它先写 CANCEL 再关传输通道，两个 socket 之间没有先后保证）。
    /// 收尾前再轮询一小会儿，别把"取消"误判成"断线"。
    fn grace_poll_cancel(&mut self, budget_ms: u64) {
        if crate::control::cancelled() {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        while Instant::now() < deadline {
            if self.poll_control_during_transfer().is_err() {
                return;
            }
            if crate::control::cancelled() {
                return;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    /// 取消收尾：把传输通道重建回来（会话不断）；重建失败才真的断线。
    fn finish_cancelled(&mut self) -> io::Result<()> {
        match self.rebuild_transfers() {
            Ok(count) => {
                log::info(&format!(
                    "{} {} {} {}",
                    crate::i18n::tr("取消后已重建通道", "rebuilt after cancel:"),
                    count,
                    crate::i18n::tr("条，会话保持连接", "channel(s), the session stays up"),
                    "",
                ));
                Ok(())
            }
            Err(e) => {
                log::warn(&format!(
                    "{}: {}",
                    crate::i18n::tr(
                        "重建传输通道失败",
                        "rebuilding the transfer channels failed"
                    ),
                    e
                ));
                Err(e)
            }
        }
    }
    fn handle_list_files(&mut self) -> io::Result<()> {
        let path = proto::read_utf(&mut self.reader)?;
        let entries = list_directory(&path);
        match entries {
            Some(entries) => {
                proto::write_i32(&mut self.writer, entries.len() as i32)?;
                for entry in entries {
                    proto::write_utf(&mut self.writer, &entry.name)?;
                    proto::write_utf(&mut self.writer, &entry.path)?;
                    proto::write_i64(&mut self.writer, entry.modified_ms)?;
                    proto::write_i64(&mut self.writer, entry.size)?;
                    proto::write_bool(&mut self.writer, entry.is_dir)?;
                }
            }
            None => {
                proto::write_i32(&mut self.writer, -1)?;
            }
        }
        Ok(())
    }

    fn handle_delete(&mut self) -> io::Result<()> {
        let path = proto::read_utf(&mut self.reader)?;
        let ok = remove_recursive(std::path::Path::new(&path));
        proto::write_bool(&mut self.writer, ok)
    }

    fn handle_mkdir(&mut self) -> io::Result<()> {
        let parent = proto::read_utf(&mut self.reader)?;
        let child = proto::read_utf(&mut self.reader)?;
        let mut path = std::path::PathBuf::from(parent);
        path.push(child);
        let ok = std::fs::create_dir_all(&path).is_ok();
        log::info(&format!(
            "{} {}",
            crate::i18n::tr("创建文件夹", "create folder"),
            path.display()
        ));
        proto::write_bool(&mut self.writer, ok)
    }

    /// 暂停状态同步：手机发它当前是否暂停，电脑回自己是否暂停。
    ///
    /// 载荷 bool 只是手机闸门的观测值，不直接等于本机暂停命令：Android 每 ~250ms
    /// 上报自己的闸门，其中既有手机用户的真实操作，也有对电脑先前 PAUSE_REPLY 的滞后
    /// 回声。交给 control 的确定性仲裁区分本地驱动/被动跟随，只有确认过的真实远端
    /// 变化才会返回 `Some`；这里不再用手机上报表的 bool 直接覆盖本机新点的意图。
    fn handle_pause_state(&mut self) -> io::Result<()> {
        let phone = proto::read_bool(&mut self.reader)?;
        self.apply_pause_state(phone)
    }

    /// 观测一帧手机上报的暂停状态并回报电脑自己的状态。
    ///
    /// 每帧仍然读掉 bool 载荷并写恰好一帧 PAUSE_REPLY；回包的值是此刻最新的本机意图
    /// 的单飞广播命令 C（`observed.reply`），不是 `control::paused()` 的本地生效闸门 P：
    /// 本地点击立即改 P，但 C 只确认后前进、pending 中绝不改值，所以线上只会重复旧值再
    /// 重复新值，不会排出交替回包；等待真实远端变化确认时仍重复原稳定 C，Android 的
    /// lastPcPaused 与该值相同时会忽略回包，不会盖掉手机用户的操作。
    fn apply_pause_state(&mut self, phone: bool) -> io::Result<()> {
        let observed = crate::control::observe_phone_pause(phone);
        if let Some(applied) = observed.remote_applied {
            // 只有真实应用/确认的远端变化才报「手机端暂停/继续」；本地点击的旧回声、
            // 手机确认本机意图、取消期间的迟到帧都不走这里，日志不再虚报手机用户操作。
            log::info(crate::i18n::tr(
                if applied {
                    "手机端暂停了传输"
                } else {
                    "手机端继续传输"
                },
                if applied {
                    "the phone paused the transfer"
                } else {
                    "the phone resumed the transfer"
                },
            ));
        }
        // 302：回报带 opcode。手机端传输期间只有一个读循环（发送线程），
        // 裸 bool 会被它当成别的帧读串。
        // 写之前先标记：真机上最后一条日志往往就是下一行那句「已回」，之后再无动静 ——
        // 有了这个标记，看门狗能把「卡在写 PAUSE_REPLY 里」和「写完了卡在读」分开。
        crate::progress::mark("写 PAUSE_REPLY");
        let wire_before = self.writer.bytes_sent();
        // 必须写状态机给的广播命令 C，不能写 paused() 的 P：本地点击可能恰好发生在
        // 观测之后、写帧之前，如果把尚未广播的新 P 直接写出去就会绕过单飞/保持窗口。
        let reply = observed.reply;
        proto::write_i16(&mut self.writer, controller::PAUSE_REPLY)?;
        proto::write_bool(&mut self.writer, reply)?;
        let wire_frame = self.writer.bytes_sent().saturating_sub(wire_before);
        crate::progress::mark("PAUSE_REPLY 已写出，回到主循环");
        // 「回没回」的唯一凭据。手机每 ~250ms 一帧 PAUSE_STATE，电脑必须每帧都回；
        // 真机上出现过「前 11 次都回了、第 12 次之后平板再也不动」，而电脑这边只剩
        // 一行 `控制帧: 22`（收到）—— 有这行才能立刻分开「没写」和「写了但对面没收到」。
        // 这一行报的数字是**可对账的**：`这一帧线上 N 字节` 和平板「累计读到 N 字节」
        // 是同一个口径（线上字节，含每条记录 5 字节头 + 16 字节标签）；两边一比就知道
        // 是「字节没出去」还是「出去了但对端没吃完」。
        log::debug(&format!(
            "已回 PAUSE_REPLY（opcode={}，电脑暂停={}，这一帧线上 {} 字节 = 载荷 3 + 开销 21×2；\
             这条通道累计已写 {} 条记录 / 线上 {} 字节；{}）",
            controller::PAUSE_REPLY,
            reply,
            wire_frame,
            self.writer.records_sent(),
            self.writer.bytes_sent(),
            self.writer.socket_note()
        ));
        Ok(())
    }

    /// 303：写一帧结论 `[i16 RESULT][bool ok][i32 n][(i64 size, 32B sha256)*n][utf 错误信息?]`.
    /// 两个方向共用：接收数据的一方报"落盘结论 + 本端落盘文件的指纹"，
    /// 发送数据的一方报"读文件结论"（指纹表为空）。
    fn write_result(
        &mut self,
        ok: bool,
        error: Option<&str>,
        digests: &[FileDigest],
    ) -> io::Result<()> {
        proto::write_i16(&mut self.writer, controller::RESULT)?;
        proto::write_bool(&mut self.writer, ok)?;
        proto::write_i32(&mut self.writer, digests.len() as i32)?;
        for digest in digests {
            proto::write_i64(&mut self.writer, digest.size as i64)?;
            self.writer.write_all(&digest.sha256)?;
        }
        self.writer.flush()?;
        if let Some(message) = error {
            proto::write_utf(&mut self.writer, message)?;
            self.writer.flush()?;
        }
        Ok(())
    }

    /// 303：读一帧结论（含对端产出的文件指纹）。期间遇到手机发来的 PAUSE_STATE /
    /// PING 就地处理 —— 收尾时手机端的暂停同步还在飞，不处理就会把结论读串。
    fn read_result(&mut self) -> io::Result<PeerResult> {
        // 用户报过「双方互等」：手机停在「等待电脑校验」，电脑显示收满了却一直不出
        // 「接收完成」，两边日志都像没事发生。这个循环就是最可能待着的地方 ——
        // 手机每 250ms 发一帧 PAUSE_STATE，本端就地应答，每一帧读都能读满，
        // **socket 读超时永远不会触发**，于是光靠读超时兜不住，循环可以无限转下去。
        //
        // 两件事一起补：每 20 秒记一条 warn（等了多久 / 收到多少帧 / 最后一条是什么，
        // 僵持时日志里终于有东西可看）；再加一个硬上限，超时按失败收尾，让两边都拿到
        // 结论，而不是一起沉默。
        //
        // 注意上限的检测粒度受读超时约束：这里读帧头仍用长超时（短超时会读断帧头、
        // 把控制通道错位一拍，见 rebuild 里那段注释），所以最长要等
        // RESULT_WAIT_TIMEOUT + 一次读超时才被发现。
        let deadline = Instant::now() + RESULT_WAIT_TIMEOUT;
        let started = Instant::now();
        let mut frames = 0u64;
        let mut last_report = Instant::now();
        let mut last_id = -1i16;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{}（等了 {:.0} 秒，收到 {} 帧，最后一帧 {}）",
                        crate::i18n::tr(
                            "等手机端结论帧超时",
                            "timed out waiting for the phone's RESULT"
                        ),
                        started.elapsed().as_secs_f64(),
                        frames,
                        last_id
                    ),
                ));
            }
            // 这里在等结论帧，但手机可能先插一帧队列快照进来（用户随时能改队列）。
            // 由辅助函数就地吞掉，别的帧照原样返回。
            let id = self.read_control_frame_skipping_queue()?;
            frames += 1;
            last_id = id;
            if last_report.elapsed() >= Duration::from_secs(20) {
                last_report = Instant::now();
                log::warn(&format!(
                    "还在等手机端结论：已等 {:.1} 秒，期间收到 {} 帧（最后一帧 {}）",
                    started.elapsed().as_secs_f64(),
                    frames,
                    id
                ));
            }
            log::debug(&format!("waiting phone RESULT: frame {}", id));
            match id {
                controller::RESULT => {
                    let ok = proto::read_bool(&mut self.reader)?;
                    let count = proto::read_i32(&mut self.reader)?.max(0) as usize;
                    let mut digests = Vec::with_capacity(count.min(4096));
                    for _ in 0..count {
                        let size = proto::read_i64(&mut self.reader)?;
                        let mut sha256 = [0u8; 32];
                        self.reader.read_exact(&mut sha256)?;
                        digests.push(FileDigest {
                            size: size.max(0) as u64,
                            sha256,
                        });
                    }
                    let message = if ok {
                        None
                    } else {
                        Some(proto::read_utf(&mut self.reader).unwrap_or_default())
                    };
                    return Ok(PeerResult {
                        ok,
                        message,
                        digests,
                        cancelled: false,
                    });
                }
                controller::PAUSE_STATE => {
                    let phone = proto::read_bool(&mut self.reader)?;
                    self.apply_pause_state(phone)?;
                }
                // 308：等结论的这段时间也会收到限速同步帧，就地吃掉（不处理的话
                // 它会被当成「帧序错位」，取消或同步一次就把会话打断）。
                controller::SPEED_LIMIT => {
                    let mb = proto::read_i32(&mut self.reader)?.clamp(0, 1000);
                    match &self.device_limit {
                        Some(d) => {
                            d.adopt_configured_mb(mb as i64);
                            self.limit_epoch = d.configured_epoch();
                        }
                        // 没有每设备账本（当前所有构造器都会给一个，正常走不到）：
                        // 不碰聚合 —— 聚合值永远不走线，也不因对端帧而改。
                        None => {}
                    }
                    log::info(&format!(
                        "限速已同步到本机（手机上改的，设备 {}）：{}",
                        self.device,
                        limit_text(mb)
                    ));
                }
                controller::PING => {}
                // 304：手机在这个窗口里点取消是正常的 —— 数据可能已经收全、本端正在
                // 算 SHA-256 / 等它的结论帧，用户完全可能这时候按取消。以前这里把它当
                // 「帧序错位」直接断开整条会话（实测日志：unexpected control frame 25
                // while waiting for RESULT），取消又变成断线。现在置取消标志，
                // 由调用方走「取消后重建通道」的收尾。
                controller::CANCEL => {
                    log::warn(crate::i18n::tr(
                        "手机端取消了传输",
                        "the phone cancelled the transfer",
                    ));
                    crate::control::cancel();
                    return Ok(PeerResult::cancelled());
                }
                // 同上，只是手机端还选了「不保留进度」：先记下来，收尾时把这次
                // 写到一半的文件和 .hfxpart 一起删掉（见 handle_receive 的 finish_with）
                controller::CANCEL_DISCARD => {
                    log::warn(crate::i18n::tr(
                        "手机端取消了传输（不保留已传的部分）",
                        "the phone cancelled the transfer and asked to discard it",
                    ));
                    crate::control::set_discard_partial(true);
                    crate::control::cancel();
                    return Ok(PeerResult::cancelled());
                }
                // 收尾 / 算校验这两分钟里手机界面照样会翻目录、问待推送文件，而且它
                // 是在自己的锁里等应答：必须当场回，否则它卡住、重建也跟着停摆。
                controller::LIST_FILES => self.handle_list_files()?,
                controller::DELETE_FILE => self.handle_delete()?,
                controller::MKDIR => self.handle_mkdir()?,
                controller::CHECK_PENDING => self.handle_check_pending()?,
                controller::SHUTDOWN => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "phone shut the session down",
                    ))
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unexpected control frame {} while waiting for RESULT",
                            other
                        ),
                    ));
                }
            }
        }
    }

    /// 传输进行中也要服务控制通道。
    ///
    /// 手机端每 250ms 会发一条 PAUSE_STATE（带着它自己的暂停状态、并读回电脑的状态）。
    /// 如果电脑在 handle_send / handle_receive 里一直等到传输结束才读控制通道，
    /// 暂停状态就要等整个传输传完才能同步 —— 表现就是"点了暂停另一边没反应"。
    ///
    /// 这里用 peek 偷看：只有拿到完整的 2 字节指令头才去读，避免把半个指令头吃掉。
    /// PING / PAUSE_STATE / CHECK_PENDING 直接处理，其它指令暂存给主循环，
    /// 传输结束后按原顺序继续。
    /// 控制通道已经没了（手机被杀 / 拔线 / 服务被停止）：把传输 socket 也一起 shutdown。
    ///
    /// 不这么做，卡在 read/write 里的传输线程会一直等到 socket 的 120 秒超时才醒，
    /// 期间界面和日志整段冻住 —— 实测 am force-stop 之后 PC 静默 120 秒才去删半截文件。
    /// shutdown 之后阻塞中的读写立刻返回，收尾（删半截文件、写结论帧）马上做。
    ///
    /// **只做 shutdown，绝不 join 线程、也不拿锁**：这条路径是取消 / 停止时从会话线程
    /// 直接调用的，暂停态下传输线程正停在「等手机发下一块」里，等它们退出就是死等。
    /// shutdown 本身是一次内核调用（把本地这一端关掉，让对端那次阻塞的 write 立刻失败），
    /// 数据还堵在不在缓冲区里都一样，几十微秒就返回。
    fn shutdown_transfers(&self) {
        for (_, stream) in self.transfers.iter() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// 把一帧控制指令写出去，最多等 timeout 这么久；写成功返回 true。
    ///
    /// 控制通道的写超时是握手时设的 15 秒（HANDSHAKE_TIMEOUT），而手机暂停时它根本不读
    /// 控制通道 —— 一次写就可能顶满整个超时。取消路径上这一等就把会话线程钉住了
    /// （实测日志停在「先关传输通道，再通知手机端」之后，一行都没有）。
    ///
    /// 写失败时**不**把「这一帧的写名额」还给别人：一轮取消在控制通道上只写一帧 CANCEL
    /// 是硬要求（多写一帧会被手机端正在做的重建握手当成未知指令，帧序一乱整条会话就废，
    /// 见 control::claim_cancel_frame）。代价是这一次取消可能没通知到手机，那就靠它自己
    /// 那条被 shutdown 的传输通道发现异常 —— 它会重连，重建握手照样能对上。
    fn write_control_frame_within(&mut self, opcode: i16, timeout: Duration) -> bool {
        let mut written = self.writer.set_write_timeout(Some(timeout)).is_ok();
        if written {
            written =
                proto::write_i16(&mut self.writer, opcode).is_ok() && self.writer.flush().is_ok();
        }
        // 恢复握手时的写超时：下面还要写 REBUILD_REQ、RESULT 这些帧，不能留着这个短超时
        let _ = self.writer.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        written
    }

    fn poll_control_during_transfer(&mut self) -> io::Result<()> {
        // 本地点了「取消」就先回主循环去办正事（关传输通道 + 发 CANCEL），
        // 别把这一轮控制帧的应答先做完 —— 那些应答是**阻塞写**，手机那边一时
        // 读得慢就会顶住几百毫秒到几秒，用户看到的就是「按下取消，进度还在涨」。
        //
        // 说清楚它的边界：这只是「取消之后不再多干一份活」，打断不了已经在飞的
        // read/write（见 handle_receive 等待循环里那段注释）。
        if crate::control::cancelled() {
            return Ok(());
        }
        // 传输期间照样把「本机改了限速」推过去（这一步每圈都过，代价是一次原子读）。
        self.flush_speed_limit()?;
        if self.pending_opcode.is_some() {
            return Ok(());
        }
        let _ = self.reader.set_read_timeout(Some(Duration::from_millis(2)));
        // 先 peek 出足够判断"整帧到齐没有"的字节再动手。
        // 只在 peek 到 2 字节就去读 opcode 是有坑的：PAUSE_STATE 是 opcode + 1 字节参数，
        // 参数可能还在下一个 TCP 片段里 —— 那时读出 opcode、等 300ms 超时、把 opcode
        // 记成 pending，控制通道上就留下了一个孤零零的 bool（0x00）。之后下一次读
        // 正好是"残留的 00 + 下一帧的高位 00"，于是读出 opcode 0（SHUTDOWN），
        // 整条控制通道彻底错位。所以这里按帧长判断：不够 3 字节就一个字节都不读。
        // 6 = 最大的「定长载荷帧」整帧长度：帧头 2 + 限速帧的 i32 4（308）。
        // 窗口必须装得下最长的那个，否则帧永远判成「还没到齐」，一个字节都不读，
        // 它就永远卡在缓冲区里（实测：只开 3 字节时 SPEED_LIMIT 一直不被采纳）。
        let mut window = [0u8; 6];
        // None = 这一轮没数据（超时）；0 = 对端已关闭（EOF）。两者必须分开：
        // 把 EOF 也当成"没数据"，等待循环就永远转下去 —— 手机取消/断线后
        // handle_receive 收不了尾，界面和日志一起定格在「已暂停」。
        let available = match self.reader.peek(&mut window) {
            Ok(n) => Some(n),
            Err(ref e) if is_timeout(e) => None,
            Err(e) => return Err(e),
        };
        let Some(available) = available else {
            let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
            return Ok(());
        };
        if available == 0 {
            // 对端把控制通道关了：叫醒还在暂停里等的传输线程，再报给上层
            crate::control::cancel();
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "control channel closed by peer",
            ));
        }
        if available < 2 {
            // 没数据或半个指令头，下一轮再看
            let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
            return Ok(());
        }
        let id = i16::from_be_bytes([window[0], window[1]]);
        let payload_len = match id {
            controller::PAUSE_STATE => 1,
            // 308：限速帧带一个 i32，不按 6 字节等就会把 4 字节载荷留在通道里，
            // 下一次读的「opcode」正好是那个 i32 的高位 —— 帧流当场错位。
            controller::SPEED_LIMIT => 4,
            // 309 的 QUEUE_STATE 载荷是变长的（条数 + 每条变长文件名），peek 这两个字节
            // 算不出整帧要多少，所以落到下面这个 0：帧头读完由 handle_control_frame
            // 顺着载荷读下去。手机是把整帧一次 write 出来的，中间那几毫秒的等待可以接受。
            _ => 0,
        };
        if available < 2 + payload_len {
            // 帧还没到齐，等它齐了再读，绝不把半个帧吃掉
            let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
            return Ok(());
        }
        // 读帧体前必须把超时恢复成正常值：QUEUE_STATE 是变长帧，payload_len 落在 0，
        // 也就是「peek 到 2 字节就动手读帧头」。手机虽然整帧一次 writeFully，TCP 仍可能
        // 把几百字节的文件名载荷切成两段 —— 还顶着 2ms 超时去读，读到一半就超时，
        // 帧体读残缺，下一个「opcode」成了文件名的半截字节，整条控制通道当场错位。
        // 定长帧（PAUSE_STATE / SPEED_LIMIT）在上面已经确认到齐，这一步对它们没有代价。
        let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
        let id = proto::read_i16(&mut self.reader)?;
        // 真正读到了一帧控制指令：记录对端活动，传输循环的失联计时器据此刷新。
        // 同时刷新看门狗：暂停期间手机仍会每约 250ms 发 PAUSE_STATE，真正安静下来
        // 才应该报“疑似卡住”，不能用定时喂狗把死链伪装成正常暂停。
        self.activity.fetch_add(1, Ordering::Relaxed);
        crate::progress::frame();
        let result = self.handle_control_frame(id);
        let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
        result?;
        Ok(())
    }

    /// 传输 / 重建期间收到一帧控制指令。
    ///
    /// 能当场处理的必须当场处理：手机界面在传输和重建期间照样会发
    /// LIST_FILES / CHECK_PENDING，并且在它自己的锁里等应答 —— 推迟处理就会把
    /// 手机端那个调用堵死，连带把暂停同步和写侧一起堵住（实测卡 100 秒）。
    /// 本机改了限速就把新值推给手机（308 的「两端共用一个值」）。
    ///
    /// 由界面去写 socket 是行不通的：控制通道有且只有一个写者（会话线程），
    /// 两个线程同时写会把帧切开。所以界面只改配置 + 提升代次，这里在会话
    /// 自己的轮询里发现代次变了再补发 —— 传输中（poll_control_during_transfer）
    /// 和空闲（主循环）都会转到这里，最迟 250ms 内发出去。
    fn flush_speed_limit(&mut self) -> io::Result<()> {
        // 每设备独立：只看**这台设备**的代次。没有 device（正常走不到，所有构造器都给
        // 一个匿名账本）时**不发帧**——聚合值永远不走线。
        let Some(d) = &self.device_limit else {
            return Ok(());
        };
        let epoch = d.configured_epoch();
        if epoch == self.limit_epoch {
            return Ok(());
        }
        self.limit_epoch = epoch;
        let mb = d.configured_mb();
        proto::write_i16(&mut self.writer, controller::SPEED_LIMIT)?;
        proto::write_i32(&mut self.writer, mb)?;
        self.writer.flush()?;
        log::info(&format!(
            "限速已同步给手机（设备 {}）：{}",
            self.device,
            limit_text(mb)
        ));
        Ok(())
    }

    /// 手机改了限速，推给本机：采纳它的值（不提升代次，否则会互相反弹）。
    fn handle_speed_limit(&mut self) -> io::Result<()> {
        // 校验：对端值钳到 0..=1000（与手机端 / config 一致），坏值当 0（不限速）。
        let mb = proto::read_i32(&mut self.reader)?.clamp(0, 1000);
        // 手机改了限速：只采纳到**这台设备**的账本（别的设备不受影响）。
        // 采纳不提升代次，避免两端把同一个数来回推。
        match &self.device_limit {
            Some(d) => {
                d.adopt_configured_mb(mb as i64);
                self.limit_epoch = d.configured_epoch();
            }
            // 没有每设备账本（正常走不到）：不碰聚合，聚合值不走线。
            None => {}
        }
        log::info(&format!(
            "限速已同步到本机（手机上改的，设备 {}）：{}",
            self.device,
            limit_text(mb)
        ));
        Ok(())
    }

    /// 33（309）：手机推来「排队中」任务的快照。
    ///
    /// 载荷 `{i32 count}{ (UTF 文件名, i64 字节数, u8 状态) * count }`，整表覆盖。
    /// 只发不答：手机不等电脑确认，电脑端把这张表存进登记表就够了 ——
    /// 界面每 16ms 读一次登记表，读不到就当队列是空的，不需要一次控制通道往返。
    fn handle_queue_state(&mut self) -> io::Result<()> {
        let items = queue::read_items(&mut self.reader)?;
        let previous = queue::get_for(&self.device);
        let waiting = items
            .iter()
            .filter(|item| item.state == queue::state::WAITING)
            .count();
        // 手机在传输期间每秒还会补发一帧兜底（那边 ServerService 的 1 秒节拍），
        // 内容通常和上一帧一模一样 —— 每帧都按 info 记，日志就成了每秒一行。
        // 只有「这一帧和登记表里那张不一样」才值得写进日志。
        let line = format!(
            "{} {} {} {}",
            crate::i18n::tr("手机队列更新：共", "queue update from the phone:"),
            items.len(),
            crate::i18n::tr("条，其中等待中", "item(s), waiting:"),
            waiting
        );
        if previous == items {
            log::debug(&line);
        } else {
            log::info(&line);
        }
        // 整表覆盖（含空表）：手机每报一次就以这一次为准，见 queue::set_for
        queue::set_for(&self.device, items);
        Ok(())
    }

    /// 读下一个控制帧的 opcode；路上撞见 QUEUE_STATE 就地吃掉（解析存表）再继续读。
    ///
    /// 控制通道的读点都是「上下文特定」的：这里在等 RESULT（收尾时），那里在等
    /// RESUME_QUERY / RESUME_STATE（开传之前）。手机随时可能推队列快照（用户在手机上
    /// 又勾了几个文件、或者删掉排队里的某一条），它插在哪两次读之间只取决于线程调度。
    ///
    /// 所以不在每个等待点各写一个 switch 分支 —— 漏一处就是帧序错位（那一帧的载荷
    /// 会被当成下一个帧头读走，整条会话当场报废）。统一走这个入口：QUEUE_STATE 是
    /// 唯一「出现在哪儿都能吞掉」的帧，其它帧原样交回给调用方自己判。
    fn read_control_frame_skipping_queue(&mut self) -> io::Result<i16> {
        loop {
            let id = match self.pending_opcode.take() {
                Some(id) => id,
                None => proto::read_i16(&mut self.reader)?,
            };
            if id != controller::QUEUE_STATE {
                return Ok(id);
            }
            self.handle_queue_state()?;
        }
    }

    fn handle_control_frame(&mut self, id: i16) -> io::Result<()> {
        match id {
            controller::PING => {}
            controller::CHECK_PENDING => self.handle_check_pending()?,
            controller::SPEED_LIMIT => self.handle_speed_limit()?,
            controller::PAUSE_STATE => {
                let phone = proto::read_bool(&mut self.reader)?;
                log::debug(&format!("control: PAUSE_STATE {} during transfer", phone));
                self.apply_pause_state(phone)?;
            }
            // 303：手机端点了「取消」。以前取消只有硬断 socket，电脑端在线程里
            // 既等不到数据也等不到错误（暂停时连读都不读），整条会话就卡死在这里。
            // 现在就地置取消标志：所有传输线程下一轮检查时干净退出。
            controller::CANCEL => {
                log::warn(crate::i18n::tr(
                    "手机端取消了传输",
                    "the phone cancelled the transfer",
                ));
                crate::control::cancel();
            }
            // 304 + 取消确认框：手机端取消时选了「不保留进度」——
            // 除了当取消处理，还要让收尾把半截文件和续传日志删掉
            controller::CANCEL_DISCARD => {
                log::warn(crate::i18n::tr(
                    "手机端取消了传输（不保留已传的部分）",
                    "the phone cancelled the transfer and asked to discard it",
                ));
                crate::control::set_discard_partial(true);
                crate::control::cancel();
            }
            // 309：队列快照在传输 / 重建期间也可能来（手机那头随时能改队列）。
            // 载荷是变长的，必须就地读完存表 —— 当 pending 留给主循环，
            // 「只读了帧头没读载荷」的通道立刻错位一拍。
            controller::QUEUE_STATE => self.handle_queue_state()?,
            controller::RESULT => {
                // 手机端的落盘结论可能在本机发送线程收尾那一瞬间到：先记下指令头，
                // 载荷由收尾时的 read_result() 接着读，不能当成不相干的指令丢掉
                self.pending_opcode = Some(controller::RESULT);
            }
            // 手机界面在传输期间也会翻目录/改文件，这些同步命令必须当场应答
            controller::LIST_FILES => self.handle_list_files()?,
            controller::DELETE_FILE => self.handle_delete()?,
            controller::MKDIR => self.handle_mkdir()?,
            // 手机端正常断开前会先发一帧 SHUTDOWN：留成 pending 会让轮询永久
            // 「有货待处理」而不再读通道，连 EOF 都发现不了，等待循环就永远转下去
            // （实测卡死 3 分钟以上，传输线程也醒不过来）。直接当断线报上去。
            controller::SHUTDOWN => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "phone shut the session down",
                ))
            }
            other => {
                // 传输期间正常不会出现别的指令；先记下来，传输结束后处理
                log::warn(&format!(
                    "{} {}（传输结束后处理）",
                    crate::i18n::tr("传输中收到控制指令", "control command during transfer"),
                    other
                ));
                self.pending_opcode = Some(other);
            }
        }
        Ok(())
    }

    /// 读掉一帧 RESULT 并记一笔（时序错位时的兜底，避免把载荷留成半个帧）
    fn discard_result(&mut self) -> io::Result<()> {
        let ok = proto::read_bool(&mut self.reader)?;
        let count = proto::read_i32(&mut self.reader)?.max(0);
        for _ in 0..count {
            let _size = proto::read_i64(&mut self.reader)?;
            let mut sha256 = [0u8; 32];
            self.reader.read_exact(&mut sha256)?;
        }
        let message = if ok {
            String::new()
        } else {
            proto::read_utf(&mut self.reader).unwrap_or_default()
        };
        log::warn(&format!(
            "{} ok={} {}",
            crate::i18n::tr(
                "空闲时收到传输结论帧（已丢弃）",
                "unexpected RESULT frame while idle, dropped"
            ),
            ok,
            message
        ));
        Ok(())
    }

    /// 手机请求从电脑取文件（REQUEST_SEND）：把选中的文件/文件夹切块，
    /// 通过所有传输通道发过去。格式与手机端 ReceiveFileCall 对应。
    /// 手机问"有没有要推给我的文件"：回列表（路径 + 大小）
    fn handle_check_pending(&mut self) -> io::Result<()> {
        let items = crate::pending::snapshot_for(&self.device);
        if !items.is_empty() {
            log::info(&format!("CHECK_PENDING -> {} item(s)", items.len()));
        }
        proto::write_i32(&mut self.writer, items.len() as i32)?;
        for (path, size) in &items {
            proto::write_utf(&mut self.writer, &path.to_string_lossy())?;
            proto::write_i64(&mut self.writer, *size as i64)?;
        }
        Ok(())
    }

    /// 306：读手机作为接收端上报的"已经收到哪些块"（电脑→手机方向的续传）
    fn read_resume_state(&mut self) -> io::Result<HashMap<String, Vec<u8>>> {
        // 同上：等 RESUME_STATE 时也要能跳过路上插进来的队列快照
        let id = self.read_control_frame_skipping_queue()?;
        if id != controller::RESUME_STATE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected RESUME_STATE, got {}", id),
            ));
        }
        let count = proto::read_i32(&mut self.reader)?.max(0) as usize;
        let mut map: HashMap<String, Vec<u8>> = HashMap::new();
        for _ in 0..count {
            let dest = proto::read_utf(&mut self.reader)?;
            let _size = proto::read_i64(&mut self.reader)?;
            let _mtime = proto::read_i64(&mut self.reader)?;
            let len = proto::read_i32(&mut self.reader)?.max(0) as usize;
            let len = len.min(4 * 1024 * 1024);
            let mut bits = vec![0u8; len];
            if len > 0 {
                self.reader.read_exact(&mut bits)?;
            }
            if !bits.is_empty() {
                map.insert(dest, bits);
            }
        }
        Ok(map)
    }

    fn handle_send(&mut self) -> io::Result<()> {
        // 只观测这一轮已经被请求的发送。回执绑定完整设备键和所属引擎代次，
        // 不携带进度或预设结论：之后每条 early return 要么显式提交终态，要么
        // 由 Receipt 的 Drop 保守报告 Unconfirmed（绝不会变成 Verified）。
        #[cfg(feature = "cpui-pilot")]
        let mut send_receipt = self
            .send_observer
            .as_ref()
            .and_then(|publisher| publisher.begin(&self.device));
        // Read-only per-round telemetry is opt-in and only ever uses the same
        // real receipt operation as its round id. Never touches PROGRESS/SEND_TARGET.
        #[cfg(feature = "cpui-pilot")]
        let send_progress_publisher = self.send_progress_observer.clone();
        #[cfg(feature = "cpui-pilot")]
        let send_progress_round_id = send_progress_publisher
            .as_ref()
            .and(send_receipt.as_ref().map(|receipt| receipt.operation()));
        // 请求前言（文件清单 / 手机目录 / 续传位图）在这里同步读入。单独收拢
        // 它的错误：对端在请求还没送完就断开属于中断；超时或畸形请求没有产生
        // 任何可验证的正结论，只能算 Unconfirmed，不能静默漏报。
        let preamble = (|| -> io::Result<(Vec<String>, String, HashMap<String, Vec<u8>>)> {
            // 手机来拉了，队列清空，避免重复推送
            let _ = crate::pending::take_for(&self.device);
            let count = proto::read_i32(&mut self.reader)?.max(0);
            let mut sources = Vec::with_capacity(count as usize);
            for _ in 0..count {
                sources.push(proto::read_utf(&mut self.reader)?);
            }
            let phone_dir = proto::read_utf(&mut self.reader)?;
            let _phone_fs = proto::read_i32(&mut self.reader)?;
            let _pc_dir = proto::read_utf(&mut self.reader)?;
            // 306：手机紧接着回一帧"我已经有哪些块"（电脑→手机方向的断点续传）
            let resume = self.read_resume_state()?;
            Ok((sources, phone_dir, resume))
        })();
        let (sources, phone_dir, resume) = match preamble {
            Ok(preamble) => preamble,
            Err(error) => {
                #[cfg(feature = "cpui-pilot")]
                finish_send_receipt(&mut send_receipt, classify_send_preflight_error(&error));
                return Err(error);
            }
        };

        if self.transfers.is_empty() {
            #[cfg(feature = "cpui-pilot")]
            finish_send_receipt(
                &mut send_receipt,
                crate::send_terminal::Outcome::LocalFailure,
            );
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "no transfer channel available",
            ));
        }

        log::info(crate::i18n::tr(
            "手机开始从电脑取文件",
            "the phone is downloading files from this PC",
        ));
        // 这次发送期间允许界面暂停 / 中断；离开作用域自动清标志
        let _sending = crate::control::SendingGuard::begin();
        // 限速账本**不**随本次传输清零：聚合账本是所有会话 / 所有方向共用的虚拟排程，
        // 一单接一单地传时总速率必须钉在聚合上限上（旧实现每单开头 reset_window，
        // 每单都白送一笔免费额度）。空闲时间由虚拟排程的 max(now, next) 夹掉，
        // 不需要在这里重置。
        // 每次"手机来取文件"都重置会话计数，避免"已接收 10.41 GB"把上几次的也算进来
        crate::receiver::PROGRESS.reset();
        // 发送方向同样要登记通道名，否则明细里全是「通道 1 / 通道 2 …」。
        //
        // set_channels 原来**只在接收路径**调用（handle_receive），发送路径漏了。
        // 而明细那张表是 mark_sent / mark_received **共用**的同一套行：owner 存的是
        // 通道号，画的时候用 channel_name(owner) 换成名字。接收方向登记过所以正常，
        // 发送方向 names 一直是空的 → channel_name() 全返回 None → 整张表掉进
        // 「通道 N」的兜底文案（真机截图：推送 mp4 时 10 行全是「通道 1..通道 10」）。
        // 下标必须和下面 spawn 时的 index 一致（同一个 iter().enumerate() 顺序）。
        crate::receiver::PROGRESS.set_channels(
            self.transfers
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
        );

        let base = PathBuf::from(&phone_dir);
        let mut tasks: Vec<SendTask> = Vec::new();
        let mut next_index = 0i32;
        for source in &sources {
            collect_send_tasks(
                Path::new(source),
                &base,
                Path::new(source),
                &mut tasks,
                &mut next_index,
            );
        }
        // 收尾算 SHA-256 用：按"这次涉及的全部文件"算，不能按过滤后的任务算 ——
        // 已经全在手机上的文件不会产生任何块任务，但它照样要参与两端比对。
        let all_files = source_files_of(&tasks);
        // Immutable original plan (before resume filtering): only computed when
        // a real telemetry observer and a real receipt round exist.
        #[cfg(feature = "cpui-pilot")]
        let send_progress_plan = if send_progress_round_id.is_some() {
            Some(send_progress_original_plan(&tasks, &resume))
        } else {
            None
        };
        if resume.is_empty() {
            if tasks.is_empty() {
                log::warn(crate::i18n::tr("没有可发送的文件", "nothing to send"));
            }
        } else {
            let mut skipped = 0usize;
            tasks.retain(|task| match task {
                SendTask::Block { dest, index, .. } => match resume.get(dest) {
                    Some(bits) if resume_has_block(bits, *index) => {
                        skipped += 1;
                        false
                    }
                    _ => true,
                },
                _ => true,
            });
            log::info(&format!(
                "{} {} {} {}",
                crate::i18n::tr(
                    "续传：跳过已有块",
                    "resume: skipping blocks already on the phone"
                ),
                skipped,
                crate::i18n::tr("块，剩余待发", "block(s), tasks left:"),
                tasks.len()
            ));
        }

        // 回合身份（发送方向）：按队列顺序登记这一单要传的文件清单。
        // 续传里被整个跳过的文件不登记 —— 它已经在手机上了，不该占着标题不让位。
        let mut planned: Vec<(String, u64)> = Vec::new();
        let mut planned_seen: std::collections::HashSet<i32> = std::collections::HashSet::new();
        for task in tasks.iter() {
            if let SendTask::Block {
                file_index,
                dest,
                total_size,
                ..
            } = task
            {
                if planned_seen.insert(*file_index) {
                    planned.push((dest.clone(), *total_size));
                }
            }
        }
        // 部分续传的文件：跳过的那几块也算「已完成」。
        // 不补这一下，它的完成度永远差一截，「主文件」就一直卡在它身上不往下走，
        // 后面的文件永远轮不到做标题（多文件续传时标题会一直停在第一个文件）。
        for (dest, bits) in &resume {
            if let Some((_, total)) = planned.iter().find(|(p, _)| p == dest) {
                crate::receiver::PROGRESS.mark_resumed(dest, *total, bits);
            }
        }
        crate::receiver::PROGRESS.set_round_files(planned);

        // IDM 式动态分段：一开始按通道数把任务表切成连续区间（一条通道一段），
        // 谁先传完自己的段，就把剩余最多的一段再切一半过来。手机端的进度条
        // 按"哪个通道送了第几块"还原这些段，段数会随传输过程变化。
        let tasks = Arc::new(tasks);
        let plan = Arc::new(Mutex::new(SendPlan::new(tasks.len(), self.transfers.len())));
        // 一开始就是"通道数"段，之后谁抢了别人的段，新的边界会一直留着
        reset_send_segments();
        if let Ok(guard) = plan.lock() {
            publish_segments(&guard);
        }
        let sent = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        // 只记录本轮真实观察到的中断事实，供权威回执归类；不改变原发送流程。
        #[cfg(feature = "cpui-pilot")]
        let mut stopped_locally = false;
        #[cfg(feature = "cpui-pilot")]
        let mut control_lost = false;

        let mut handles = Vec::with_capacity(self.transfers.len());
        // 让写线程在“对端失联/控制通道断开”时能从暂停睡眠中及时醒来退出（活锁保护）。
        let send_abort = Arc::new(AtomicBool::new(false));
        // Primary telemetry guard lives for this whole real send round; Drop
        // only publishes a neutral Stopped marker after the workers are joined.
        #[cfg(feature = "cpui-pilot")]
        let mut _send_progress_round = None;
        #[cfg(feature = "cpui-pilot")]
        let mut send_progress_reporter: Option<crate::send_progress::RoundReporter> = None;
        #[cfg(feature = "cpui-pilot")]
        if let (
            Some(publisher),
            Some(round_id),
            Some((planned_files, planned_bytes, resumed_bytes)),
        ) = (
            send_progress_publisher.as_ref(),
            send_progress_round_id,
            send_progress_plan,
        ) {
            let progress_plan = crate::send_progress::RoundPlan {
                planned_files,
                planned_bytes,
                resumed_bytes,
                source_paths: sources.clone(),
                channels: self
                    .transfers
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect(),
            };
            if let Some(guard) = publisher.begin_round(round_id, &self.device, progress_plan) {
                send_progress_reporter = Some(guard.reporter());
                _send_progress_round = Some(guard);
            }
        }
        for (index, (name, stream)) in self.transfers.iter().enumerate() {
            let stream = match stream.try_clone() {
                Ok(stream) => stream,
                Err(error) => {
                    #[cfg(feature = "cpui-pilot")]
                    finish_send_receipt(
                        &mut send_receipt,
                        crate::send_terminal::Outcome::LocalFailure,
                    );
                    return Err(error);
                }
            };
            let tasks = Arc::clone(&tasks);
            let plan = Arc::clone(&plan);
            let sent = Arc::clone(&sent);
            let device = self.device_limit.clone();
            let name = name.clone();
            #[cfg(feature = "cpui-pilot")]
            let progress: SendProgressHook = send_progress_reporter.clone();
            #[cfg(not(feature = "cpui-pilot"))]
            let progress: SendProgressHook = ();
            let channel_activity = Arc::clone(&self.activity);
            let channel_abort = Arc::clone(&send_abort);
            handles.push((
                name,
                thread::spawn(move || {
                    send_channel(
                        stream,
                        index,
                        tasks,
                        plan,
                        sent,
                        device,
                        progress,
                        channel_activity,
                        channel_abort,
                    )
                }),
            ));
        }

        let mut hard_error: Option<String> = None;
        // 等各通道结束的同时继续服务控制通道：暂停同步不能等整个传输结束
        let channel_count = handles.len();
        let mut peer_closed = 0usize;
        let mut finished = vec![false; handles.len()];
        let mut remaining = handles.len();
        let mut peer_liveness = PeerLiveness::new(&self.activity, Instant::now());
        let mut peer_unreachable = false;
        while remaining > 0 {
            // 点「停止」也要能打断传输：主循环这时候不转，只有这里看一眼
            if self.stop_requested() {
                log::warn(crate::i18n::tr(
                    "发送中途被停止（关掉传输通道）",
                    "sending stopped midway (closing the transfer channels)",
                ));
                #[cfg(feature = "cpui-pilot")]
                {
                    stopped_locally = true;
                }
                self.shutdown_transfers();
                hard_error = Some(crate::i18n::tr("已停止", "stopped").to_string());
                break;
            }
            // 手机暂停后会停止读数据通道；此时发送线程可能已经阻塞在
            // write_all，单靠 cancel 原子量无法唤醒它（实测要等约 25 秒
            // 对端关 socket 才结束，进度窗一直停在“正在中断发送，等待收尾…”）。
            // 与接收路径相同：取消一旦受理就 shutdown 本轮已克隆的传输 socket，
            // 让阻塞写立刻返回；随后 join 退出线程，由既有取消/重建路径写入
            // 唯一一帧 CANCEL/CANCEL_DISCARD 并提交真实的中断回执。只动本轮
            // transfers，不碰 PC 源文件，也不触碰其它 Session。
            if crate::control::cancelled() {
                self.shutdown_transfers();
                break;
            }
            if let Err(e) = self.poll_control_during_transfer() {
                log::warn(&format!(
                    "{}: {}",
                    crate::i18n::tr("控制通道断开", "control channel closed"),
                    e
                ));
                #[cfg(feature = "cpui-pilot")]
                {
                    control_lost = true;
                }
                peer_unreachable = true;
                send_abort.store(true, Ordering::Relaxed);
                // 手机被杀 / 拔线：别让发送线程干等 120s 超时
                self.shutdown_transfers();
                break;
            }
            // 发送方向同样不能对着半开死链永远等：手机切网后控制帧和数据写进展都会停。
            if peer_liveness.is_stale(&self.activity, TRANSFER_PEER_TIMEOUT, Instant::now()) {
                log::warn(crate::i18n::tr(
                    "手机长时间没有数据或控制帧，连接已断开（可能切换了网络）；结束本轮并重试",
                    "the phone sent no data or control frames; connection lost (the network may have changed); ending this transfer and retrying",
                ));
                #[cfg(feature = "cpui-pilot")]
                {
                    control_lost = true;
                }
                peer_unreachable = true;
                send_abort.store(true, Ordering::Relaxed);
                self.shutdown_transfers();
                break;
            }
            for (i, (_, handle)) in handles.iter().enumerate() {
                if !finished[i] && handle.is_finished() {
                    finished[i] = true;
                    remaining -= 1;
                }
            }
            if remaining > 0 {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
        for (name, handle) in handles {
            match handle.join() {
                Ok(Ok(bytes)) => {
                    log::info(&format!(
                        "{}: {} {}",
                        name,
                        crate::i18n::tr("已发送", "sent"),
                        crate::receiver::human_bytes(bytes)
                    ));
                }
                Ok(Err(e)) => {
                    // 手机端点取消时本端线程以 Interrupted 退出，这不是发送失败
                    if crate::control::cancelled()
                        || e.kind() == io::ErrorKind::Interrupted
                        || is_disconnect(&e)
                    {
                        peer_closed += 1;
                        log::debug(&format!("{}: cancelled ({})", name, e));
                    } else {
                        log::error(&format!("{}: {}", name, e));
                        if hard_error.is_none() {
                            hard_error = Some(format!("{}: {}", name, e));
                        }
                    }
                }
                Err(_) => {
                    if hard_error.is_none() {
                        hard_error = Some(format!("{}: panic", name));
                    }
                }
            }
        }

        let total = sent.load(Ordering::Relaxed);
        let seconds = started.elapsed().as_secs_f64().max(0.001);
        // 被取消的那一轮不能报「发送完成」：上一句是「用户点了取消」，
        // 下一句却是「完成，共 447.0 MB」，日志读起来像自相矛盾
        // （真机 2026-11-21 取「不保留」时就是这么写的）。
        log::info(&format!(
            "{} {} · {} · {:.1}s",
            if crate::control::cancelled() {
                crate::i18n::tr("已取消发送，已发出共", "cancelled after")
            } else {
                crate::i18n::tr("发送完成，共", "sent")
            },
            crate::receiver::human_bytes(total),
            crate::i18n::tr("结束", "done"),
            seconds
        ));

        // 302 收尾（与手机端 HFXService.receiveFiles() 对齐）：
        //   手机：RESULT{落盘结论} → 读电脑的 RESULT{读文件结论}
        //   电脑：先读手机的 RESULT，再回自己的 RESULT
        // 发一半断了：把界面上的进度清掉，别留个停住不动的进度条
        if hard_error.is_some() {
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
        }

        // 304：取消标记可能还差几毫秒才到（手机先写 CANCEL 再关传输通道，
        // 两个 socket 之间没有先后保证），收尾前再等一会儿，别把取消当断线。
        self.grace_poll_cancel(600);
        // 手机端取消只关传输通道：所有通道都是被对端关掉 / 中断退出，也算取消，
        // 哪怕 CANCEL 帧丢了（它先写 CANCEL 再关通道，两个 socket 没有先后保证）。
        let peer_went_away =
            hard_error.is_none() && peer_closed > 0 && peer_closed >= channel_count;
        if peer_unreachable && !crate::control::cancelled() {
            // 控制通道失联/传输期间长时间无进展：不写结论帧、不等手机端 RESULT，
            // 直接让会话退出，由引擎复位进度并重连/允许重试。
            log::warn(crate::i18n::tr(
                "发送中断：手机长时间无响应或控制通道断开，结束本轮并准备重试",
                "send interrupted: the phone stopped responding or the control channel closed; ending this transfer and retrying",
            ));
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
            #[cfg(feature = "cpui-pilot")]
            finish_send_receipt(
                &mut send_receipt,
                crate::send_terminal::Outcome::Interrupted,
            );
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "手机长时间无响应，连接已断开",
            ));
        }
        if crate::control::cancelled() || peer_went_away {
            // 别再去读结论帧：手机端这次传输也作废了，不会写。
            // 304：它只关了传输通道、控制通道留着，正等着我们把通道连回去。
            log::warn(crate::i18n::tr("发送已取消", "the transfer was cancelled"));
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
            #[cfg(feature = "cpui-pilot")]
            finish_send_receipt(
                &mut send_receipt,
                crate::send_terminal::Outcome::Interrupted,
            );
            return self.finish_cancelled();
        }

        // 本地停止或控制通道已在等待结论前失去：终态必然是 Interrupted，
        // 先提交回执，别让随后可能等待 300 秒的 read_result 拖延权威终态。
        #[cfg(feature = "cpui-pilot")]
        if stopped_locally || control_lost {
            finish_send_receipt(
                &mut send_receipt,
                crate::send_terminal::Outcome::Interrupted,
            );
        }

        // 303：本端是发送方，先把自己发出去的文件算一遍指纹（和手机端算它落盘
        // 文件的指纹同时进行），再读手机的结论帧比对。
        let mine = if hard_error.is_none() {
            digest_files(&all_files)
        } else {
            Vec::new()
        };
        let mut verify_error: Option<String> = None;
        #[cfg(feature = "cpui-pilot")]
        let mut peer_verdict: Option<PeerResult> = None;
        match self.read_result() {
            // 304：手机在等结论的窗口里取消（数据已经发完）—— 重建通道，会话不断
            Ok(peer) if peer.cancelled => {
                log::warn(crate::i18n::tr("发送已取消", "the transfer was cancelled"));
                crate::receiver::PROGRESS.reset();
                reset_send_segments();
                #[cfg(feature = "cpui-pilot")]
                finish_send_receipt(
                    &mut send_receipt,
                    crate::send_terminal::Outcome::Interrupted,
                );
                return self.finish_cancelled();
            }
            Ok(peer) => {
                if let Some(message) = peer.message.clone().filter(|_| !peer.ok) {
                    log::error(&format!(
                        "{}: {}",
                        crate::i18n::tr("手机写入文件时出错", "the phone failed to write a file"),
                        message
                    ));
                }
                if hard_error.is_none() && !peer.digests.is_empty() {
                    match compare_digests(&mine, &peer.digests) {
                        None => {
                            log::info(&format!(
                                "{} {} {}",
                                crate::i18n::tr("校验通过：", "verified:"),
                                mine.len(),
                                crate::i18n::tr(
                                    "个文件 SHA-256 与手机端一致",
                                    "file(s) match the phone byte for byte"
                                )
                            ));
                        }
                        Some(reason) => {
                            log::error(&format!(
                                "{} {}",
                                crate::i18n::tr("文件校验失败：", "file verification failed:"),
                                reason
                            ));
                            verify_error = Some(format!(
                                "{} {}",
                                crate::i18n::tr("文件校验失败：", "file verification failed:"),
                                reason
                            ));
                        }
                    }
                }
                // The raw RESULT is kept only for the receipt classifier below.
                // It is not a conclusion until classified against the local digests.
                #[cfg(feature = "cpui-pilot")]
                {
                    peer_verdict = Some(peer);
                }
            }
            // 对端已经没了：下面写结论会再报一次错，这里不额外放大
            Err(e) => log::warn(&format!(
                "{}: {}",
                crate::i18n::tr("读取手机端的结论失败", "reading the phone's verdict failed"),
                e
            )),
        }
        // Authoritative send receipt. This runs after the existing flow has made
        // all of its observations and before write_result: writing our own RESULT
        // is never evidence of success. If write_result then fails, an explicit
        // outcome already earned from peer evidence stays as classified; every
        // other early return above has already finished or will Drop as Unconfirmed.
        #[cfg(feature = "cpui-pilot")]
        {
            let interrupted = control_lost || crate::control::cancelled();
            let outcome = classify_send_outcome(
                stopped_locally,
                interrupted,
                hard_error.is_some(),
                peer_verdict.as_ref(),
                &mine,
                all_files.len(),
            );
            debug_assert!(
                !matches!(outcome, crate::send_terminal::Outcome::Verified)
                    || (hard_error.is_none() && verify_error.is_none()),
                "Verified may only be emitted when the existing flow also found matching evidence"
            );
            finish_send_receipt(&mut send_receipt, outcome);
        }
        match hard_error.clone().or(verify_error) {
            None => self.write_result(true, None, &[])?,
            Some(message) => {
                log::warn(&format!("send finished with error: {message}"));
                self.write_result(false, Some(&message), &[])?;
            }
        }
        Ok(())
    }

    /// 305：读手机的续传查询，回每个文件"已经收到哪些块"的位图。
    ///
    /// 帧格式见 {@link proto::controller::RESUME_QUERY} / {@link proto::controller::RESUME_REPLY}。
    /// 手机端在 `REQUEST_RECEIVE` 之后立刻发这一帧，所以这里可以同步读。
    fn handle_resume_query(&mut self, receiver: &Arc<Receiver>) -> io::Result<()> {
        let entries = self.read_resume_query_entries()?;
        self.reply_resume_entries(receiver, entries)
    }

    /// 读一帧 RESUME_QUERY（帧头 + 载荷）。
    fn read_resume_query_entries(&mut self) -> io::Result<Vec<(String, u64, i64)>> {
        // 手机在 REQUEST_RECEIVE 之后立刻发这一帧，但队列快照有可能正好插在中间
        // （用户在手机上点了「发送」又顺手改了队列）：照常跳过它，别把帧序读歪。
        let id = self.read_control_frame_skipping_queue()?;
        if id != controller::RESUME_QUERY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected RESUME_QUERY, got {}", id),
            ));
        }
        self.read_resume_query_payload()
    }

    /// 读 RESUME_QUERY 的载荷：{i32 count}{ (UTF 路径, i64 大小, i64 修改时间) * count }
    /// —— 帧头已经读掉了。
    ///
    /// 和帧头拆开是给 rebuild_transfers / 主循环用的：那两处的 opcode 是自己按
    /// 帧序读到的（不能重读），而载荷必须当场读干净 —— 留在流里就是帧序错位；
    /// 但"回位图"那一步要 receiver，只能回主循环做。
    fn read_resume_query_payload(&mut self) -> io::Result<Vec<(String, u64, i64)>> {
        let count = proto::read_i32(&mut self.reader)?.max(0) as usize;
        let mut entries: Vec<(String, u64, i64)> = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            let path = proto::read_utf(&mut self.reader)?;
            let size = proto::read_i64(&mut self.reader)?.max(0) as u64;
            let mtime = proto::read_i64(&mut self.reader)?;
            entries.push((path, size, mtime));
        }
        Ok(entries)
    }

    /// 回一帧 RESUME_REPLY：每个文件"已经收到哪些块"的位图，并把这些块标进进度。
    fn reply_resume_entries(
        &mut self,
        receiver: &Arc<Receiver>,
        entries: Vec<(String, u64, i64)>,
    ) -> io::Result<()> {
        proto::write_i16(&mut self.writer, controller::RESUME_REPLY)?;
        proto::write_i32(&mut self.writer, entries.len() as i32)?;
        let mut resumed = 0usize;
        // 命中续传的文件：位图留着，稍后把「磁盘上已有的块」直接标成本次进度的已完成
        let mut resumed_files: Vec<(String, u64, Vec<u8>)> = Vec::new();
        for (path, size, mtime) in &entries {
            match receiver.resume_bitmap(path, *size, *mtime) {
                Some(bitmap) => {
                    resumed += 1;
                    let done = bitmap.iter().map(|b| b.count_ones() as u64).sum::<u64>();
                    log::info(&format!(
                        "{} {} ({} {})",
                        crate::i18n::tr("续传：已有块", "resume: blocks already on disk"),
                        done,
                        crate::receiver::human_bytes(*size),
                        path
                    ));
                    resumed_files.push((path.clone(), *size, bitmap.clone()));
                    proto::write_bool(&mut self.writer, true)?;
                    proto::write_i32(&mut self.writer, bitmap.len() as i32)?;
                    self.writer.write_all(&bitmap)?;
                }
                None => {
                    proto::write_bool(&mut self.writer, false)?;
                    proto::write_i32(&mut self.writer, 0)?;
                }
            }
        }
        self.writer.flush()?;
        // 回合身份：把这一单的**整份文件清单（队列顺序）**登记给进度。
        // 界面据此锁定「主文件」—— 第一个还没传完的。不登记的话标题 / 分段条只能跟着
        // 「最后到达一块的那个文件」走，多文件并行时一秒跳好几次名（用户截图报的）。
        // 两台设备各一份进度，两份都要登记。
        let planned: Vec<(String, u64)> = entries
            .iter()
            .map(|(path, size, _)| (path.clone(), *size))
            .collect();
        crate::receiver::PROGRESS.set_round_files(planned.clone());
        receiver.progress.set_round_files(planned);
        log::info(&format!(
            "{} {}/{}",
            crate::i18n::tr("续传：可续传的文件", "resumable files"),
            resumed,
            entries.len()
        ));
        // 305：口径统一 —— 续传时「磁盘上已有的块」= 已完成（手机端也是这么算的）。
        // 以前只有本轮真收到的块才会计账，跳过的区间既没有归属也不算完成，
        // 进度条就成了「最左边一小段 + 中间一大片空白 + 右边一串碎段」，
        // 而「已接收」的数字却是含这些块的，两个数字对不上。
        for (path, size, bits) in &resumed_files {
            let blocks = crate::receiver::PROGRESS.mark_resumed(path, *size, bits);
            receiver.progress.mark_resumed(path, *size, bits);
            log::info(&format!(
                "{} {} / {} ({})",
                crate::i18n::tr(
                    "续传：本次按已完成计的块数",
                    "resume: blocks counted as done"
                ),
                blocks,
                crate::i18n::tr("共", "of"),
                crate::receiver::human_bytes(*size)
            ));
        }
        Ok(())
    }

    /// 记下「手机端要开下一单」这件事（REQUEST_RECEIVE）。
    ///
    /// 这一帧自己不带载荷（只有两字节 opcode），真正带载荷的是紧跟其后的
    /// RESUME_QUERY —— 见 stash_resume_query。这里只置记号：
    /// 处理这一单要 receiver，而当前线程（重建 / 传输收尾）拿不到它。
    fn note_pending_receive(&mut self) {
        self.pending_receive = true;
        log::info(crate::i18n::tr(
            "手机端要开始下一单（等通道就绪后接着接收）",
            "the phone queued the next transfer (it starts once the channels are back)",
        ));
    }

    /// 读掉一帧 RESUME_QUERY 的载荷（整份文件清单）并暂存，回主循环再回位图。
    ///
    /// 必须当场读完：这一帧是变长的，只读帧头就走，下一次「读 opcode」读到的是
    /// 清单里的字节 —— 真机日志上那一串 0 / 75 / -20960 / 418 就是这么来的。
    fn stash_resume_query(&mut self) -> io::Result<()> {
        // 走到这儿的调用方都已经把帧头（RESUME_QUERY 那两个字节）读掉了
        let entries = self.read_resume_query_payload()?;
        log::info(&format!(
            "{} {} {}",
            crate::i18n::tr(
                "手机端已经排好下一单（清单已读好，等通道重建完就开传）",
                "the phone queued the next transfer; its file list is buffered",
            ),
            entries.len(),
            crate::i18n::tr("个文件", "file(s)")
        ));
        // 清掉上一份：同一时刻只可能有一单在开头，旧的只可能是没来得及办就作废的那种
        self.pending_resume = Some(entries);
        // 记号在这儿置上就够了（上面那行日志已经说明"要做下一单"）：
        // 万一 10 那帧没走到 note_pending_receive（比如它落在重建窗口之前），
        // 光凭这一帧也得让主循环去把这一单办了。
        self.pending_receive = true;
        Ok(())
    }

    /// 读掉一帧 REQUEST_SEND（手机来电脑取文件）连同它后面的续传状态帧。
    ///
    /// 重建窗口里没有发送计划可跑（传输通道正在重建），但这一帧的载荷是变长的
    /// —— 只吃 opcode 就会把后面每一帧读歪。所以整段读干净再丢，日志里说清楚
    /// 这一次取文件请求没有被满足（用户再点一次就行）。
    fn discard_send_request(&mut self) -> io::Result<()> {
        // 字段顺序和 handle_send 读的那一段完全一致（协议里两者是一份）
        let count = proto::read_i32(&mut self.reader)?.max(0).min(4096);
        for _ in 0..count {
            let _source = proto::read_utf(&mut self.reader)?;
        }
        let _phone_dir = proto::read_utf(&mut self.reader)?;
        let _phone_fs = proto::read_i32(&mut self.reader)?;
        let _pc_dir = proto::read_utf(&mut self.reader)?;
        // 手机在这之后紧接着还会发一帧 RESUME_STATE（它已经有哪些块）：
        // handle_send 里是用 read_resume_state 同步读的，这里照同一个顺序读掉。
        let id = self.read_control_frame_skipping_queue()?;
        if id == controller::RESUME_STATE {
            self.discard_resume_state()?;
        } else {
            // 正常不会有别的帧；真出现了也不能丢 —— opcode 已经读走，放回 pending_opcode，
            // 由调用方的循环按原顺序接手（它会接着把这一帧的载荷读干净）。
            self.pending_opcode = Some(id);
        }
        log::warn(crate::i18n::tr(
            "重建通道时收到手机端取文件请求（已读干净丢弃，请让手机再点一次）",
            "a file pull request arrived while the channels were being rebuilt; it was dropped",
        ));
        Ok(())
    }

    /// 读掉一帧 RESUME_STATE 的载荷并丢掉。
    ///
    /// 306 的这帧只属于「电脑 → 手机」那个方向，正常由 handle_send 里的
    /// read_resume_state 同步读掉。它要是出现在别的地方（手机那边时序被取消 /
    /// 排队打乱），也必须把载荷读干净再丢 —— 留着它，下一条帧的头就是位图里的字节。
    fn discard_resume_state(&mut self) -> io::Result<()> {
        // count 是变长载荷的总开关：真错位时它可能是任意垃圾值，别照着它转几百万圈
        let count = proto::read_i32(&mut self.reader)?.max(0).min(65536) as usize;
        for _ in 0..count {
            let _dest = proto::read_utf(&mut self.reader)?;
            let _size = proto::read_i64(&mut self.reader)?;
            let _mtime = proto::read_i64(&mut self.reader)?;
            let len = proto::read_i32(&mut self.reader)?.max(0) as usize;
            let len = len.min(4 * 1024 * 1024);
            let mut bits = vec![0u8; len];
            if len > 0 {
                self.reader.read_exact(&mut bits)?;
            }
        }
        log::warn(crate::i18n::tr(
            "当前不该收到续传状态帧（已读干净丢弃）",
            "a RESUME_STATE frame arrived out of place; read and dropped",
        ));
        Ok(())
    }

    fn handle_receive(&mut self, receiver: &Arc<Receiver>) -> io::Result<()> {
        if self.transfers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "no transfer channel available",
            ));
        }
        log::info(crate::i18n::tr(
            "手机开始发送文件",
            "the phone is sending files",
        ));
        // 「下一单」这一单就在这里办了，记号清掉（清单接着从 pending_resume 取）
        self.pending_receive = false;
        // 新一轮开始了：把上一轮的「接收失败」清掉。
        // 不点「开始接收」、直接由手机发起的那一轮（手机主动发文件）也是从这里进的，
        // 不清的话上一轮的失败红字会挂在窗口上，看着像这一轮也失败了（真机 2026-11-17 撞见）。
        crate::receiver::clear_failure();
        // 本次接收从头计数：上一次传过的字节/文件不能算进来（否则收尾日志会写「4 个文件 5.48 GB」）。
        // 必须排在续传查询之前 —— 查询会把"已经全在"的文件登记进本次会话（收尾要复算它的 SHA-256），
        // 排在后面就会把这些登记一起清掉，日志里出现「0 个文件」。
        receiver.reset_session_counters();
        // 每次接收都要重置进度：不清的话上一条会话里传过的文件还留在 files 表里，
        // 界面会显示「已接收 9.75 GB · 3 个文件」（其实是同一个文件传了三次）。
        //
        // 必须排在续传查询**之前**：查询会把「磁盘上已有的块」标成本次进度的已完成，
        // 排在后面就把这些标记一起清掉了，进度条又变回「大片空白 + 一串碎段」。
        crate::receiver::PROGRESS.reset();
        receiver.progress.reset();
        // Only observe this already-started receive round. The ticket carries
        // the exact device key and the owning engine generation, not progress.
        #[cfg(feature = "cpui-pilot")]
        let mut receipt = self
            .receive_observer
            .as_ref()
            .and_then(|publisher| publisher.begin(&self.device));
        // 通道名必须**在** handle_resume_query 之前登记。
        //
        // reset() 会连 channels 一起清空（它是「清干净再来一轮」）。
        // 原来 set_channels 排在 handle_resume_query **之后** —— 而续传查询会立刻
        // 把「磁盘上已经有的块」标成完成（mark_received → owner = OWNER_RESUMED）
        // 并建出文件条目。于是那一段时间的明细行算通道名时 channels 还是空的，
        // channel_name() 全返回 None，整张表掉进「通道 1 / 通道 2 …」的兜底文案；
        // 而续传一轮里未分配 / 续传的段特别多，正好把整张表占满 —— 真机上看到的
        // 「通道名称没有显示」就是这个（截图里 12 条通道 + 一堆「续传」行）。
        //
        // 顺序要求：reset → set_channels → handle_resume_query。
        //
        // 两份都要登记：全局那份给主窗口的大卡片，receiver.progress 那份是"本设备"的，
        // 多设备时每台设备一个操作块，各读各的（见 receiver::progress_for）。
        let channel_names: Vec<String> = self
            .transfers
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        receiver.progress.set_channels(channel_names.clone());
        crate::receiver::PROGRESS.set_channels(channel_names);
        // 305：手机发完 REQUEST_RECEIVE 会立刻来一帧 RESUME_QUERY（这次要传的文件清单），
        // 这里读它、回每个文件"已经收到哪些块"的位图，发送端据此跳过已收到的块；
        // 同时把这些块直接标进进度（手机端也是把它们当完成的）。
        //
        // 清单也可能已经替我们读好了（取消后重建通道时收到的那一单，
        // 见 rebuild_transfers / stash_resume_query）：那种情况下去流里再读一次
        // 会一直等到读超时 —— 那一帧早就消费掉了。
        match self.pending_resume.take() {
            Some(entries) => self.reply_resume_entries(receiver, entries)?,
            None => self.handle_resume_query(receiver)?,
        }
        // 接收方向没有发送计划：清掉上一次的发送分段，界面改按"谁写了第几块"还原
        reset_send_segments();
        // 通道名已在上面（reset 之后、续传查询之前）登记 —— 那时下标就和下面
        // spawn 时的 channel 一致，早登记才不会让续传自查那一段掉进兜底文案。
        // 接收期间界面显示「暂停 / 已暂停」，暂停时通知手机端停发
        let _receiving = crate::control::ReceivingGuard::begin();
        let started = Instant::now();
        let mut handles = Vec::with_capacity(self.transfers.len());
        for (channel, (name, stream)) in self.transfers.iter().enumerate() {
            let stream = stream.try_clone()?;
            let receiver = Arc::clone(receiver);
            let device = self.device_limit.clone();
            let name = name.clone();
            let channel = channel as u8;
            let channel_activity = Arc::clone(&self.activity);
            handles.push((
                name,
                thread::spawn(move || {
                    read_transfer_channel(stream, receiver, channel, device, channel_activity)
                }),
            ));
        }
        let monitor_stop = Arc::new(AtomicBool::new(false));
        let monitor = {
            let stop = Arc::clone(&monitor_stop);
            let receiver = Arc::clone(receiver);
            thread::spawn(move || monitor_speed(receiver, stop))
        };

        let mut hard_error: Option<String> = None;
        let mut aborts: Vec<String> = Vec::new();
        // 等各通道结束的同时继续服务控制通道：手机端的暂停同步不能等整个传输结束
        let channel_count = handles.len();
        let mut finished = vec![false; handles.len()];
        let mut remaining = handles.len();
        // 取消时"关掉所有传输通道"只做一次（关 socket 是幂等的，但没必要每 10ms 打一遍）
        let mut abort_shutdown = false;
        // 关掉通道之后开始计时的宽限期：过了它就不再等线程，带着「还有线程没退」往下走。
        // 取消 / 停止都必须有这一个上限，否则暂停态下这里就是一堵墙（见 CANCEL_JOIN_GRACE）。
        let mut grace_deadline: Option<Instant> = None;
        // 手机切网/断线时旧 TCP 可能既没有 FIN 也没有 RST：内部循环不能无限停在 0 KB/s。
        // 12 秒既没有新数据也没有控制帧就按断链收尾（见 TRANSFER_PEER_TIMEOUT）。
        let mut peer_liveness = PeerLiveness::new(&self.activity, Instant::now());
        let mut peer_lost = false;
        while remaining > 0 {
            // 点「停止」也要能打断传输（主循环这时候不转，只有这里看一眼）。
            // 和取消同一条路：先关传输通道，手机端那次阻塞的 write 才会立刻失败。
            if self.stop_requested() {
                // 下面紧跟着就 break 出去，abort_shutdown 不用置：它的作用是
                // 「取消那段只关一次通道」，停止之后这一轮已经结束了。
                log::warn(crate::i18n::tr(
                    "接收中途被停止（关掉传输通道）",
                    "receiving stopped midway (closing the transfer channels)",
                ));
                #[cfg(feature = "cpui-pilot")]
                if let Some(receipt) = receipt.take() {
                    receipt.finish(crate::receive_terminal::Outcome::Interrupted);
                }
                self.shutdown_transfers();
                // 停止同样是「通知手机端」的时刻，这一帧也必须带超时写：
                // 手机暂停时它不读控制通道，裸 write 会顶满握手时设的 15 秒写超时。
                if crate::control::claim_cancel_frame() {
                    let _ =
                        self.write_control_frame_within(controller::CANCEL, CANCEL_FRAME_TIMEOUT);
                }
                break;
            }
            if let Err(e) = self.poll_control_during_transfer() {
                log::warn(&format!(
                    "{}: {}",
                    crate::i18n::tr("控制通道断开", "control channel closed"),
                    e
                ));
                // 对端没打招呼就走了：别让传输线程干等 120s 超时
                self.shutdown_transfers();
                break;
            }
            // 控制帧与数据块都会推进 activity；连续 TRANSFER_PEER_TIMEOUT 没有任何进展，
            // 说明手机已经不在这条链路上（切换网络后旧 TCP 最容易变成半开死链）。
            if peer_liveness.is_stale(&self.activity, TRANSFER_PEER_TIMEOUT, Instant::now()) {
                peer_lost = true;
                let reason = crate::i18n::tr(
                    "手机长时间没有数据或控制帧，连接已断开（可能切换了网络）",
                    "the phone sent no data or control frames; connection lost (the network may have changed)",
                )
                .to_string();
                log::warn(&format!(
                    "{}；{} {} 秒无进展，结束本轮并重试",
                    reason,
                    crate::i18n::tr("等待了", "quiet for"),
                    TRANSFER_PEER_TIMEOUT.as_secs()
                ));
                hard_error = Some(reason);
                self.shutdown_transfers();
                if grace_deadline.is_none() {
                    grace_deadline = Some(Instant::now() + CANCEL_JOIN_GRACE);
                }
                break;
            }
            // 3.0.0：本地点了「取消」（control::cancel_receive）就立刻通知手机端 + 关通道。
            // 放在这里而不是只放在 rebuild_transfers：那一步要等所有线程 join +
            // finish_with 写完续传日志，中间那几百毫秒到几秒手机一直在发
            // （用户报的"取消后手机还在继续发"）。
            if !abort_shutdown && crate::control::cancelled() {
                abort_shutdown = true;
                grace_deadline = Some(Instant::now() + CANCEL_JOIN_GRACE);
                log::warn(crate::i18n::tr(
                    "取消接收：先通知手机端，再关传输通道",
                    "cancel: telling the phone first, then closing the transfer channels",
                ));
                // 顺序：**先写 CANCEL，再关通道**。
                //
                // 以前是先关再写，理由是「手机端那次阻塞的 write 失败得越早它停得越早」。
                // 真机测下来这个理由站不住：shutdown 这一步本身要花将近 1 秒（6 条通道
                // 上有别的线程正在写，Windows 的 shutdown 得等内核把在途数据收拾掉，
                // 实测 985 ms），而手机端认取消靠的是控制通道上这一帧 —— 它读到就自己
                // 把 6 条通道关掉了，根本不依赖我们把 socket 关掉。
                // 所以先写帧：手机端立刻开始收尾，那 1 秒的 shutdown 就在它收尾的同时跑。
                // 关通道留着，是给「手机暂停了、没在读控制通道」那种情形兜底。
                //
                // 写这一帧**必须有上限**：手机暂停时它不读控制通道，裸 write 会一直顶到
                // 握手时设的 15 秒写超时才回来 —— 用户在界面上看到的就是「点了取消没反应」。
                // 写不出去只记一行日志，取消流程照旧往下走（关通道 + 重建）。
                // claim_cancel_frame() 保证重建阶段不会再写第二帧。
                // 接收方向：用户选了「不保留」就发 CANCEL_DISCARD 告诉手机发件端
                // 「电脑未保留已收到的部分」；它只是取消原因通知，不是让手机删源文件。
                // 「保留进度」仍发普通 CANCEL，与 rebuild_transfers 的兜底选择一致。
                if crate::control::claim_cancel_frame() {
                    let started = Instant::now();
                    let sending = crate::control::sending();
                    let receiving = crate::control::receiving();
                    let discard_partial = crate::control::discard_partial();
                    let discard_notice = receiving && discard_partial;
                    let opcode = cancel_frame_opcode(sending, receiving, discard_partial);
                    if self.write_control_frame_within(opcode, CANCEL_FRAME_TIMEOUT) {
                        log::warn(&format!(
                            "{}（写信令 {} ms）",
                            if discard_notice {
                                crate::i18n::tr(
                                    "已通知手机端：电脑端不保留已收到的部分（CANCEL_DISCARD 帧已发出，不删除手机源文件）",
                                    "the phone was told the computer discarded the partially received data (CANCEL_DISCARD sent; phone source files are kept)",
                                )
                            } else {
                                crate::i18n::tr(
                                    "已通知手机端取消（CANCEL 帧已发出）",
                                    "the phone has been told about the cancel (CANCEL sent)",
                                )
                            },
                            started.elapsed().as_millis()
                        ));
                    } else {
                        log::warn(crate::i18n::tr(
                            "取消帧没写出去（手机端可能没在读控制通道），继续走重建",
                            "the cancel frame could not be written (the phone may not be reading the control channel); going on with the rebuild",
                        ));
                    }
                }
                // 最后才关通道（给「手机没读控制通道」兜底）。这一步在真机上要花将近
                // 1 秒，放在写帧之后，它就和手机端的收尾并行跑了。
                // 它只做 shutdown：不 join、不拿锁；「等线程退出」挪到循环外面的 join 段，
                // 那里有 grace_deadline 兜着。
                let shutdown_started = Instant::now();
                self.shutdown_transfers();
                log::debug(&format!(
                    "取消：关通道用了 {} ms",
                    shutdown_started.elapsed().as_millis()
                ));
            }
            for (i, (_, handle)) in handles.iter().enumerate() {
                if !finished[i] && handle.is_finished() {
                    finished[i] = true;
                    remaining -= 1;
                }
            }
            if remaining > 0 {
                // 宽限期到了还剩下的线程不再等：它们自己会随取消标志 / socket shutdown
                // 走掉，等在这里只会让取消这条路径没有终点。
                if let Some(deadline) = grace_deadline {
                    if Instant::now() >= deadline {
                        log::warn(&format!(
                            "{}（{} 条通道）",
                            crate::i18n::tr(
                                "取消：传输线程还没全部退出，先继续收尾（不再等它们）",
                                "cancel: some transfer threads are still running; going on without waiting for them",
                            ),
                            remaining
                        ));
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.reader.set_read_timeout(Some(Duration::from_secs(120)));
        // 等各通道线程退出，但**整段有上限**：grace_deadline 是取消 / 停止那一刻算好的
        // （正常传完时没有它，也不会有线程没退），过了它还没退的线程就脱离 join 继续跑。
        //
        // 为什么要这条：暂停态下传输线程正停在阻塞读里等手机发下一块，
        // 这里无条件的 join 就是取消流程真正的「墙」—— 会话线程钉在这儿，
        // 后面的 finish_with / rebuild_transfers 一步都走不到，日志也就停了。
        // 脱离 join 是安全的：线程持有的是 Arc<Receiver>，取消标志 + socket 已 shutdown
        // 之后它自己会退出；代价只是这一次少了一条通道的退出原因。
        let join_deadline = grace_deadline.unwrap_or_else(Instant::now);
        for (name, handle) in handles {
            while !handle.is_finished() && Instant::now() < join_deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if !handle.is_finished() {
                log::warn(&format!(
                    "{}: {}",
                    name,
                    crate::i18n::tr(
                        "传输线程还没退出（不再等它，先走取消收尾）",
                        "the transfer thread has not finished; not waiting for it, going on with the wrap-up",
                    )
                ));
                continue;
            }
            match handle.join() {
                Ok(Ok(ChannelEnd::Eof)) => {}
                Ok(Ok(ChannelEnd::RemoteAbort(reason))) => {
                    log::warn(&format!("{}: {}", name, reason));
                    aborts.push(format!("{}: {}", name, reason));
                }
                Ok(Err(e)) => {
                    // 用户取消时线程是以 Interrupted/连接被 reset 退出的，
                    // 那不是"接收失败"，别当成错误弹窗，也别写进错误结论帧。
                    // （卡在帧体里的线程由 TransferReader 叫醒，它故意用 Other
                    //   而不是 Interrupted —— read_exact 会重试 Interrupted，见那里的注释。）
                    if crate::control::cancelled()
                        || e.kind() == io::ErrorKind::Interrupted
                        || is_disconnect(&e)
                    {
                        log::debug(&format!("{}: cancelled ({})", name, e));
                        aborts.push(format!(
                            "{}: {}",
                            name,
                            crate::i18n::tr("已取消", "cancelled")
                        ));
                    } else {
                        log::error(&format!("{}: {}", name, e));
                        if hard_error.is_none() {
                            hard_error = Some(format!("{}: {}", name, e));
                        }
                    }
                }
                Err(_) => {
                    log::error(&format!("{}: receive thread panicked", name));
                    if hard_error.is_none() {
                        hard_error = Some(format!("{}: receive thread panicked", name));
                    }
                }
            }
        }
        monitor_stop.store(true, Ordering::Relaxed);
        let _ = monitor.join();
        // 304：传输线程退出了，但手机的 CANCEL 可能还在路上，先等一小会儿再判"是不是取消"
        if !aborts.is_empty() && !crate::control::cancelled() {
            self.grace_poll_cancel(600);
        }
        // 手机端"取消"只会关传输通道：所有通道都是被对端关掉退出（不是本地磁盘错），
        // 那就一定是取消 —— 哪怕 CANCEL 帧丢了（手机暂停时我们读不到控制通道，
        // 它发完 CANCEL 就关通道也是可能的）。真断线的话下面重建会失败，照样重连。
        let peer_went_away = !aborts.is_empty() && aborts.len() >= channel_count;

        let bytes = receiver.bytes();
        let files = receiver.file_count();
        let elapsed = started.elapsed().as_secs_f64().max(0.001);
        // 这次到底收全了没有。没传完要不要留在电脑上由下面的 keep_incomplete 决定：
        // 默认留着（续传），任意一端在取消时选了「不保留进度」才删。
        let complete = hard_error.is_none() && aborts.is_empty();
        // 303：先把落盘文件列表记下来，finish_with() 会把条目清空
        let received = receiver.received_files();
        // 2026-11-17：块账本核对 —— 传输线程全都正常退出了（手机端认为发完了），
        // 文件大小也一定和声明的一模一样（set_len 提前占满了整份），
        // 但账本里还缺块 / 缺字节，那就说明盘上的内容有洞。这正是
        // 「两边大小完全一致、SHA-256 不一致」的现场（NEXT-TODO 第 11 条）。
        //
        // 以前这一支当作"数据收齐"往下走：照算 SHA-256、照回 ok 的结论帧，
        // 只能等手机端报「SHA-256 不一致」，电脑端日志里一句解释都没有。
        // 现在电脑端自己就能指名道姓：哪个文件缺哪几块、哪几块只写了一半；
        // 并且按失败收尾 —— 续传位图里那几块是"未完成"，手机端重发时会被补上。
        if hard_error.is_none() && aborts.is_empty() {
            let gaps = receiver.missing_blocks();
            if !gaps.is_empty() {
                let mut parts: Vec<String> = Vec::new();
                for (path, indexes, count, short, short_count) in gaps.iter() {
                    let mut gaps_of_file: Vec<String> = Vec::new();
                    if *count > 0 {
                        let list: Vec<String> = indexes.iter().map(|i| format!("#{}", i)).collect();
                        gaps_of_file.push(format!(
                            "{} {} {}",
                            crate::i18n::tr("缺", "missing"),
                            count,
                            list.join(" ")
                        ));
                    }
                    if *short_count > 0 {
                        let list: Vec<String> = short
                            .iter()
                            .map(|(i, got, want)| format!("#{}({}/{})", i, got, want))
                            .collect();
                        gaps_of_file.push(format!(
                            "{} {} {}",
                            crate::i18n::tr("长度不足", "short"),
                            short_count,
                            list.join(" ")
                        ));
                    }
                    parts.push(format!("{} [{}]", path.display(), gaps_of_file.join(", ")));
                }
                let detail = parts.join("; ");
                log::error(&format!(
                    "{}: {}",
                    crate::i18n::tr(
                        "块账本与写盘不一致（文件大小会是对的，内容是坏的）",
                        "the block ledger disagrees with what is on disk (size right, content wrong)"
                    ),
                    detail
                ));
                if hard_error.is_none() {
                    hard_error = Some(format!(
                        "{}: {}",
                        crate::i18n::tr(
                            "块账本与写盘不一致（缺块/短块）",
                            "block ledger mismatch (missing/short blocks)"
                        ),
                        detail
                    ));
                }
            }
        }
        // 收尾阶段的可观测性：收尾时两边都在等对方，卡住时日志必须能指出卡在哪一步
        // （实测出现过「PC 界面已显示 800.0 MB 收满、手机停在等待校验」的僵持，日志里却什么都没有）
        log::info(&format!(
            "{} ({} {} / {} {})",
            crate::i18n::tr("收尾：数据收齐，开始落盘收尾", "finalising transfer"),
            files,
            crate::i18n::tr("个文件", "file(s)"),
            crate::receiver::human_bytes(bytes),
            ""
        ));
        // 取消确认框：不管选择是手机端给的（CANCEL_DISCARD）还是电脑端给的
        // （「当前文件」卡片上的「取消」→ 保留 / 不保留，见 control::cancel_receive），
        // 都汇总到 DISCARD_PARTIAL 这一个开关上：选了「不保留进度」，收尾就把这次
        // 写到一半的文件和 `.hfxpart` 续传记录一起删掉（下次同一个文件从头传）。
        // 必须在 `_receiving` 这个 guard 结束之前读 —— 它 drop 时会把 DISCARD_PARTIAL
        // 一起 reset 掉。
        let keep_incomplete = !crate::control::discard_partial();
        let cancelling = crate::control::cancelled() || peer_went_away;
        if !keep_incomplete {
            log::warn(crate::i18n::tr(
                "选择不保留进度：这次没传完的文件会被删掉",
                "discard chosen: incomplete files will be removed",
            ));
        } else if cancelling {
            log::warn(crate::i18n::tr(
                "取消接收：保留已收到的部分（可续传）",
                "cancel: keeping what already arrived (resumable)",
            ));
        }
        let finish_result = receiver.finish_with(keep_incomplete);
        match &finish_result {
            Ok((kept, kept_bytes)) if *kept > 0 => log::warn(&format!(
                "{} {} · {}",
                crate::i18n::tr(
                    "保留未接收完的文件（可续传）",
                    "kept incomplete files (resumable)"
                ),
                kept,
                crate::receiver::human_bytes(*kept_bytes)
            )),
            Ok(_) => {}
            Err(e) => log::warn(&format!("finish(): {}", e)),
        }

        // 电脑端在「当前文件」上点了「取消」，而此时数据其实已经收齐（传输线程全部正常退出，
        // 现在正卡在算校验/等结论这两步里）：文件是完整的，不动它 —— 删除只针对没传完的文件；
        // 但这次传输按取消收尾 —— 不写结论帧、不比对指纹、把传输通道重建回来，
        // 手机端收到那帧 CANCEL 也会停在那里显示"已中断"，不会干等到超时。
        if hard_error.is_none() && aborts.is_empty() && crate::control::cancelled() {
            log::warn(crate::i18n::tr(
                "接收已取消（数据已收齐，文件保留）",
                "receiving cancelled after all data arrived; the files stay",
            ));
            receiver.progress.reset();
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
            #[cfg(feature = "cpui-pilot")]
            if let Some(receipt) = receipt.take() {
                receipt.finish(crate::receive_terminal::Outcome::Cancelled(
                    crate::receive_terminal::CancelDisposition::ArrivedFilesKept,
                ));
            }
            return self.finish_cancelled();
        }

        // 303：整文件 SHA-256 复算（本端是接收方，算自己落盘的文件）。
        // 和手机端算它发出去的文件同时进行，收尾只多这一遍读盘。
        log::info(&format!(
            "{} ({} {})",
            crate::i18n::tr("收尾：开始计算 SHA-256", "hashing received files"),
            received.len(),
            crate::i18n::tr("个文件", "file(s)")
        ));
        let digests = if complete && hard_error.is_none() {
            digest_files(&received)
        } else {
            Vec::new()
        };
        log::info(crate::i18n::tr("收尾：SHA-256 计算完成", "hashing done"));

        if hard_error.is_none()
            && !aborts.is_empty()
            && (crate::control::cancelled() || peer_went_away)
        {
            // 取消：没有错，只是这次传输作废（半截文件上一步已经删掉）。
            // 不写结论帧（手机端不会读），304：把传输通道重建回来，会话不断。
            // r27：主动取消是核心已经知道并完成本轮收尾的确定终态，必须显式提交，
            // 不能把回执留给 Drop 按 Unconfirmed 报告（否则用户确认“不保留/取消”后，
            // 界面反而显示“结果未确认”）。只有本机确实取消了才报 Cancelled；单纯对端
            // 掉线仍报 Interrupted，本地写盘收尾失败仍由下面的 hard_error 分支报 Failed。
            let locally_cancelled = crate::control::cancelled();
            log::warn(crate::i18n::tr("接收已取消", "the transfer was cancelled"));
            receiver.progress.reset();
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
            #[cfg(feature = "cpui-pilot")]
            if let Some(receipt) = receipt.take() {
                use crate::receive_terminal::Outcome;
                if locally_cancelled {
                    let kept = finish_result.as_ref().ok().map(|(kept, _)| *kept);
                    receipt.finish(Outcome::Cancelled(classify_cancel_disposition(
                        keep_incomplete,
                        kept,
                    )));
                } else {
                    receipt.finish(Outcome::Interrupted);
                }
            }
            return self.finish_cancelled();
        }

        if let Some(error) = hard_error {
            log::error(&format!(
                "{}: {}",
                crate::i18n::tr("接收失败", "receiving failed"),
                error
            ));
            #[cfg(feature = "cpui-pilot")]
            if let Some(receipt) = receipt.take() {
                receipt.finish(if peer_lost {
                    crate::receive_terminal::Outcome::Interrupted
                } else {
                    crate::receive_terminal::Outcome::LocalFailure
                });
            }
            if peer_lost {
                // 对端已经不在这条链路上：不往半开控制通道写失败结论帧（那会再等写超时），
                // 直接把会话交给引擎结束：复位进度窗、发出断开/等待状态并允许重试/重连。
                receiver.progress.reset();
                crate::receiver::PROGRESS.reset();
                reset_send_segments();
                return Err(io::Error::new(io::ErrorKind::TimedOut, error));
            }
            // 界面也要知道：失败不能亮「已完成」然后自己收起来（见 receiver::set_failure）
            crate::receiver::set_failure(&error);
            // 结论帧带 opcode，手机端 sendFiles 正循环读帧等它
            let _ = self.write_result(false, Some(&error), &[]);
            return Ok(());
        }

        // 与手机端 sendFiles 对齐：电脑先报"落盘结论 + 文件指纹"，再读手机"读文件结论"。
        // 传输期间手机端的 PAUSE_STATE 还在飞，read_result 会就地处理掉。
        log::info(crate::i18n::tr(
            "收尾：回结论帧并等手机端结论",
            "sending RESULT and waiting for the phone's RESULT",
        ));
        self.write_result(true, None, &digests)?;
        log::info(crate::i18n::tr(
            "收尾：结论帧已写出，正在等手机端",
            "RESULT sent, waiting for the phone",
        ));
        // 收尾确认超时**不等于传输失败**：数据早就收齐了（上面块账本对过、盘上也落了），
        // 这一步只是等手机端把它复算的指纹结论发回来。以前这里用 `?` 直接冒泡，
        // 于是超时被当成「连接错误」收场 —— 解档不执行（.hfx.zip 就留在那），
        // 用户看到的是「传输失败」，而文件其实是好的。实测过一次：数据全对，
        // 界面报错、归档没解、用户白传 1.46GB。
        //
        // 所以这里降级：等不到结论就记一条 warn、按「数据已经收完」继续往下走
        // （清续传记录、解档都照做），只是明确告诉用户校验结论没拿到，让他自己复核。
        let peer = match self.read_result() {
            Ok(peer) => peer,
            Err(e) => {
                let reason = crate::i18n::tr(
                    "数据已经收完，但没等到手机端的校验结论",
                    "data is complete, but the phone's verification result did not arrive",
                );
                log::warn(&format!("{reason}：{e}"));
                // 界面要如实显示：既不能报「接收完成」（校验结论没拿到），
                // 也不能报「传输失败」（文件是好的）—— 用失败提示位挂一条中性说明，
                // 用户点掉窗口就消失，不影响已经落盘的文件。
                crate::receiver::set_failure(&format!("{reason}（{}）", e));
                // 数据确认收完：续传记录清掉，归档照解（否则用户还得自己解压）
                let received = receiver.received_files();
                clear_resume_journals(&received);
                extract_archives(&received);
                #[cfg(feature = "cpui-pilot")]
                if let Some(receipt) = receipt.take() {
                    receipt.finish(crate::receive_terminal::Outcome::Unconfirmed);
                }
                return Ok(());
            }
        };
        log::info(crate::i18n::tr(
            "收尾：收到手机端结论",
            "got the phone's RESULT",
        ));
        if peer.cancelled {
            // 304：数据已经收全（上面那帧结论也写出去了），手机却在这一步点了取消。
            // 按「取消后重建通道」收尾，会话不断；那帧结论会被手机的重建握手丢弃。
            log::warn(crate::i18n::tr("接收已取消", "the transfer was cancelled"));
            receiver.progress.reset();
            crate::receiver::PROGRESS.reset();
            reset_send_segments();
            #[cfg(feature = "cpui-pilot")]
            if let Some(receipt) = receipt.take() {
                receipt.finish(crate::receive_terminal::Outcome::Cancelled(
                    crate::receive_terminal::CancelDisposition::ArrivedFilesKept,
                ));
            }
            return self.finish_cancelled();
        }
        if let Some(message) = peer.message.clone().filter(|_| !peer.ok) {
            log::error(&format!(
                "{}: {}",
                crate::i18n::tr("手机端校验/读文件出错", "the phone reported a problem"),
                message
            ));
        }
        match peer.ok {
            true => {
                if aborts.is_empty() {
                    log::info(&format!(
                        "{} {} {} {} {}",
                        crate::i18n::tr("接收完成：", "received"),
                        files,
                        crate::i18n::tr("个文件", "file(s),"),
                        util::format_bytes(bytes),
                        format!(
                            "{} {:.1}s ({})",
                            crate::i18n::tr("用时", "in"),
                            elapsed,
                            util::format_speed(bytes as f64 / elapsed)
                        )
                    ));
                    // 303：接收方向的 SHA-256 由手机端比对（它复算自己发出去的文件，
                    // 和本端回给它的落盘指纹逐字节比），这里只转述结论，
                    // 让两个方向都打同样一句确认，用户不用猜这次到底校验了没有。
                    if !digests.is_empty() {
                        log::info(&format!(
                            "{} {} {}",
                            crate::i18n::tr("校验通过：", "verified:"),
                            digests.len(),
                            crate::i18n::tr(
                                "个文件 SHA-256 与手机端一致",
                                "file(s) match the phone byte for byte"
                            )
                        ));
                        // 手机端分享文件夹时勾了「打包成归档发送」：文件名是
                        // <文件夹名>.hfx.zip。校验通过了才解档（要的就是「送达再解档」），
                        // 解完把归档本身删掉。
                        // 文件已经完整（手机端复算的 SHA-256 和本端一致）：续传记录留着不但没用，
                        // 还会让下次传同一个文件按旧位图"续传"（见 clear_resume_journals 的注释）。
                        // 放在解档之前：归档本身也要执行这一步。
                        clear_resume_journals(&received);
                        extract_archives(&received);
                    }
                    #[cfg(feature = "cpui-pilot")]
                    if let Some(receipt) = receipt.take() {
                        receipt.finish(crate::receive_terminal::Outcome::Completed);
                    }
                } else {
                    log::warn(crate::i18n::tr(
                        "接收已中断",
                        "the transfer was interrupted",
                    ));
                    #[cfg(feature = "cpui-pilot")]
                    if let Some(receipt) = receipt.take() {
                        receipt.finish(crate::receive_terminal::Outcome::Interrupted);
                    }
                }
            }
            false => {
                log::warn(crate::i18n::tr(
                    "手机端报告传输/校验失败",
                    "the phone reported a failed transfer or check",
                ));
                // 手机端报的失败（多半是 SHA-256 不一致）同样要让用户在窗口上看见
                crate::receiver::set_failure(&match peer.message.clone() {
                    Some(message) if !message.is_empty() => message,
                    _ => crate::i18n::tr(
                        "手机端报告传输或校验失败",
                        "the phone reported a failed transfer or check",
                    )
                    .to_string(),
                });
                // 校验不一致：这次收下的文件是坏的，必须连同续传记录一起扔掉。
                // 留着它的后果是**修不好**：下一次传同一个文件时，接收端按这张位图回
                // 「这些块我都有了」，手机端就跳过它们 —— 坏块永远补不上，
                // 只有重启接收器（内存里的位图清空）才能传成功。
                // 那 4 次「大小一致但 SHA-256 不一致、重启接收器后重传正常」就是这么来的。
                let mismatch = peer
                    .message
                    .as_deref()
                    .map(|m| m.contains("SHA-256"))
                    .unwrap_or(false);
                if mismatch {
                    discard_received(&received);
                }
                #[cfg(feature = "cpui-pilot")]
                if let Some(receipt) = receipt.take() {
                    receipt.finish(crate::receive_terminal::Outcome::PeerRejected);
                }
            }
        }
        Ok(())
    }
}

/// 解归档：把收到的 "*.hfx.zip" 解开到同名文件夹，然后删掉归档文件本身。
///
/// zip 里的条目是 "<文件夹名>/<相对路径>"（手机端就是这么打的），所以直接解到接收
/// 目录下就会得到一个同名文件夹。用系统自带的 tar 解（Windows 10+ 的 bsdtar 认得
/// zip），不引新依赖；解档失败就把归档留着，别让用户两头空。
/// 校验不一致时把收下的文件和它的续传记录一起删掉（见调用处的注释）。
fn discard_received(files: &[PathBuf]) {
    for path in files {
        crate::journal::ReceiveJournal::remove(path);
        match std::fs::remove_file(path) {
            Ok(()) => log::warn(&format!(
                "{} {} {}",
                crate::i18n::tr("校验不一致，已删除：", "hash mismatch, removed:"),
                path.display(),
                crate::i18n::tr("（下次从头重传）", "(next attempt starts over)"),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn(&format!(
                "{} {}: {}",
                crate::i18n::tr(
                    "删除校验不一致的文件失败",
                    "cannot remove the mismatched file"
                ),
                path.display(),
                e
            )),
        }
    }
}

/// 校验通过之后，把这几份文件的断点续传记录（`<文件名>.hfxpart`）删掉。
///
/// 为什么非删不可：`Receiver::finish_with` 只在"位图认为已经传完"时才顺手删掉它，
/// 而实测会出现**位图没置全、文件却已经校验通过**的情况 ——
/// 900 MB 的文件传完、接收完成、校验通过之后，旁边还留着一个 145 字节的
/// `xxx.hfxpart`（145 = 32 字节头 + 113 字节位图，正是 900 块的那份旧记录）。
/// 留着它，下次传同一个文件就会按这张旧位图"续传"，从错误的偏移接着写 ——
/// 这正是「大小一致但 SHA-256 对不上」那条待办（NEXT-TODO 第 11 条）最可疑的成因。
fn clear_resume_journals(files: &[PathBuf]) {
    let mut removed = 0usize;
    for path in files {
        let sidecar = crate::journal::ReceiveJournal::sidecar_path(path);
        if sidecar.exists() {
            crate::journal::ReceiveJournal::remove(path);
            if !sidecar.exists() {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        log::info(&format!(
            "{} {} {}",
            crate::i18n::tr("清掉续传记录：", "dropped resume journals:"),
            removed,
            crate::i18n::tr("个（文件已经完整，留着会让下次误判成续传）", ""),
        ));
    }
}

fn extract_archives(files: &[PathBuf]) {
    for path in files {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name,
            None => continue,
        };
        if !name.ends_with(".hfx.zip") {
            continue;
        }
        let parent = match path.parent() {
            Some(dir) => dir.to_path_buf(),
            None => continue,
        };
        log::info(&format!(
            "{} {}",
            crate::i18n::tr("解档中：", "extracting:"),
            name
        ));
        let status = std::process::Command::new("tar")
            .arg("-xf")
            .arg(path)
            .arg("-C")
            .arg(&parent)
            .status();
        match status {
            Ok(code) if code.success() => match std::fs::remove_file(path) {
                Ok(_) => log::info(&format!(
                    "{} {}",
                    crate::i18n::tr("解档完成（归档已删除）：", "extracted (archive removed):"),
                    name
                )),
                Err(e) => log::warn(&format!(
                    "{} {}: {}",
                    crate::i18n::tr(
                        "解档完成，但归档删不掉：",
                        "extracted, but could not delete the archive:"
                    ),
                    name,
                    e
                )),
            },
            Ok(code) => log::error(&format!(
                "{} {} (tar exit {:?})",
                crate::i18n::tr("解档失败，归档留着：", "extraction failed, archive kept:"),
                name,
                code.code()
            )),
            Err(e) => log::error(&format!(
                "{} {}: {}",
                crate::i18n::tr(
                    "解档失败（找不到 tar），归档留着：",
                    "extraction failed (no tar), archive kept:"
                ),
                name,
                e
            )),
        }
    }
}

/// 一个文件的指纹：字节数 + SHA-256。两端各自算一遍再比对，
/// 不带路径（两端的绝对路径本来就不一样），所以按"集合"比。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileDigest {
    pub size: u64,
    pub sha256: [u8; 32],
}

/// 对端（手机）的结论帧
pub struct PeerResult {
    /// 对端这一步是否成功（落盘成功 / 读文件成功）
    pub ok: bool,
    /// 失败原因（只有 ok == false 时有）
    pub message: Option<String>,
    /// 对端产出的文件指纹；本端是发送方时对端为空表
    pub digests: Vec<FileDigest>,
    /// 304：还没等到结论帧，手机先取消了这次传输（等结论的窗口里点取消）。
    /// 调用方据此走「取消后重建通道」，而不是把它当成帧序错位去断开整条会话。
    pub cancelled: bool,
}

impl PeerResult {
    /// 304：手机在等结论的窗口里取消了这次传输
    fn cancelled() -> PeerResult {
        PeerResult {
            ok: false,
            message: None,
            digests: Vec::new(),
            cancelled: true,
        }
    }
}

/// Map the local receive wrap-up facts to a truthful cancellation disposition.
///
/// `kept` is `Some(n)` only when `Receiver::finish_with` returned normally and
/// reported how many incomplete files it kept with refreshed resume journals.
/// A bookkeeping error (`None`) or the keep path that retained nothing makes
/// no specific file claim, but the cancellation itself remains established.
#[cfg(feature = "cpui-pilot")]
fn classify_cancel_disposition(
    keep_incomplete: bool,
    kept: Option<usize>,
) -> crate::receive_terminal::CancelDisposition {
    use crate::receive_terminal::CancelDisposition;
    match (kept, keep_incomplete) {
        (Some(n), true) if n > 0 => CancelDisposition::IncompleteKept,
        (Some(_), false) => CancelDisposition::IncompleteDiscarded,
        _ => CancelDisposition::Acknowledged,
    }
}

/// 提交或关闭本轮发送的权威回执。取走回执后再次调用是空操作，
/// 因此显式终态只会入队一次；没有被显式提交的回执最终由 Receipt 的 Drop
/// 按 Unconfirmed 处理。
#[cfg(feature = "cpui-pilot")]
fn finish_send_receipt(
    receipt: &mut Option<crate::send_terminal::Receipt>,
    outcome: crate::send_terminal::Outcome,
) {
    if let Some(receipt) = receipt.take() {
        receipt.finish(outcome);
    }
}

/// 读取 REQUEST_SEND 请求前言（文件清单、手机目录、续传位图）失败时的保守归类。
/// 对端在请求还没读完整就断开属于中断；超时 / 畸形 / 不可读的请求没有产生
/// 任何可验证的正结论，只能算 Unconfirmed。
#[cfg(feature = "cpui-pilot")]
fn classify_send_preflight_error(error: &io::Error) -> crate::send_terminal::Outcome {
    use crate::send_terminal::Outcome;
    if is_disconnect(error) || error.kind() == io::ErrorKind::Interrupted {
        Outcome::Interrupted
    } else {
        Outcome::Unconfirmed
    }
}

/// 从 handle_send 实际观察到的事实推出唯一终态；不读取进度、字节数或 sent 计数。
///
/// * stopped_locally：本轮等待循环里真的看到了本机停止请求并因此拆通道。
/// * interrupted：控制通道在收尾前丢失，或本机/对端取消标志已生效。
/// * hard_error：发送线程返回硬错 / panic，或本机找不到可用传输通道。
/// * peer：None 表示没有读到有效的对端 RESULT（读取失败、超时、截断）。
/// * local_digests：本端 digest_files 对本次计划文件实际产出的指纹，可能因读盘
///   失败而比 planned_files 少；只有完整覆盖计划文件才可能 Verified。
/// * planned_files：all_files.len()，即按任务表应当发送并参与比对的全部文件。
///
/// Verified 仅在以下条件全部成立时返回：没有停止 / 中断 / 硬错；对端 RESULT
/// 明确 ok 且不是取消；对端携带非空指纹表；本端指纹完整覆盖全部计划文件且非空；
/// compare_digests 逐项一致。其余每一条路径都落到明确的非成功终态。
#[cfg(feature = "cpui-pilot")]
fn classify_send_outcome(
    stopped_locally: bool,
    interrupted: bool,
    hard_error: bool,
    peer: Option<&PeerResult>,
    local_digests: &[FileDigest],
    planned_files: usize,
) -> crate::send_terminal::Outcome {
    use crate::send_terminal::Outcome;
    if stopped_locally || interrupted {
        return Outcome::Interrupted;
    }
    if hard_error {
        return Outcome::LocalFailure;
    }
    let Some(peer) = peer else {
        // 读取 / 等待对端 RESULT 失败、超时或帧残缺：没有结论性证据。
        return Outcome::Unconfirmed;
    };
    if peer.cancelled {
        return Outcome::Interrupted;
    }
    if !peer.ok {
        // 对端明确报告失败；即使它同时附带了与本端一致的指纹，也不是 Verified。
        return Outcome::PeerRejected;
    }
    if peer.digests.is_empty() {
        // 对端只说 ok 却没给任何可核对的指纹：不把口头结论当校验通过。
        return Outcome::Unconfirmed;
    }
    if local_digests.len() != planned_files {
        // 本端有文件没能算出 SHA-256：指纹表不完整，不能拿子集去宣称全部匹配。
        return Outcome::LocalFailure;
    }
    if local_digests.is_empty() {
        // 计划里没有任何文件，本端没有可信指纹可核对。
        return Outcome::Unconfirmed;
    }
    match compare_digests(local_digests, &peer.digests) {
        None => Outcome::Verified,
        Some(_) => Outcome::VerificationFailed,
    }
}

/// 算一个文件的 SHA-256 和大小（流式读，1MiB 一块，边读边算）
fn sha256_file(path: &Path) -> io::Result<FileDigest> {
    use ring::digest;
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut context = digest::Context::new(&digest::SHA256);
    // 4MiB 一块：1MiB 时 1.78GB 要 read 1800 次，收尾那 1 秒里有一截耗在系统调用上
    let mut buffer = vec![0u8; (BLOCK_SIZE as usize).max(4 * 1024 * 1024)];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    let finished = context.finish();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(finished.as_ref());
    Ok(FileDigest { size, sha256 })
}

/// 把一组本地文件算成指纹表（排序后便于两端直接比对）
///
/// 多文件时按文件并行：单个文件的 SHA-256 没法拆（后一段的初值依赖前一段），
/// 但"文件夹里几十个文件"这种收尾能快好几倍。单文件时就是一次顺序读。
fn digest_files(paths: &[PathBuf]) -> Vec<FileDigest> {
    if paths.len() <= 1 {
        return paths
            .iter()
            .filter_map(|path| match sha256_file(path) {
                Ok(digest) => Some(digest),
                Err(e) => {
                    log::warn(&format!("{}: {}", path.display(), e));
                    None
                }
            })
            .collect();
    }
    let lanes = paths.len().min(4).max(1);
    let mut buckets: Vec<Vec<&PathBuf>> = (0..lanes).map(|_| Vec::new()).collect();
    for (i, path) in paths.iter().enumerate() {
        buckets[i % lanes].push(path);
    }
    let mut digests: Vec<FileDigest> = std::thread::scope(|scope| {
        let handles: Vec<_> = buckets
            .into_iter()
            .map(|bucket| {
                scope.spawn(move || {
                    let mut local = Vec::with_capacity(bucket.len());
                    for path in bucket {
                        match sha256_file(path) {
                            Ok(digest) => local.push(digest),
                            Err(e) => log::warn(&format!("{}: {}", path.display(), e)),
                        }
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    digests.sort();
    digests
}

/// 比对两端指纹表；一致返回 None，不一致返回一句给人看的原因
fn compare_digests(mine: &[FileDigest], theirs: &[FileDigest]) -> Option<String> {
    if mine.len() != theirs.len() {
        return Some(format!(
            "{} {} / {} {}",
            crate::i18n::tr("文件数量不一致：本端", "file count differs: local"),
            mine.len(),
            crate::i18n::tr("对端", "remote"),
            theirs.len()
        ));
    }
    for (index, (a, b)) in mine.iter().zip(theirs.iter()).enumerate() {
        if a != b {
            return Some(
                format!(
                    "{} {}（{} {} {} -> {}）",
                    crate::i18n::tr("第", "file"),
                    index + 1,
                    crate::i18n::tr("SHA-256 不一致", "SHA-256 mismatch"),
                    util::format_bytes(a.size),
                    crate::i18n::tr("对端", "remote"),
                    hex32(&b.sha256)
                ) + &format!(" {}/{}", hex32(&a.sha256), hex32(&b.sha256)),
            );
        }
    }
    None
}

fn hex32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

enum ChannelEnd {
    Eof,
    RemoteAbort(String),
}

/// 传输期间判断对端是否已经失联（见 TRANSFER_PEER_TIMEOUT）。
///
/// 只看真实活动计数是否前进：没有新数据/控制帧时不会因为本端定时醒来就刷新；
/// 时钟由调用方传入，离线单测可以确定性地验证边界，不需要真的睡 12 秒。
struct PeerLiveness {
    last_tick: u64,
    last_seen_at: Instant,
}

impl PeerLiveness {
    fn new(activity: &AtomicU64, now: Instant) -> Self {
        Self {
            last_tick: activity.load(Ordering::Relaxed),
            last_seen_at: now,
        }
    }

    /// 本轮检查：活动计数前进过就刷新时刻并返回 false；否则到时限返回 true。
    fn is_stale(&mut self, activity: &AtomicU64, timeout: Duration, now: Instant) -> bool {
        let tick = activity.load(Ordering::Relaxed);
        if tick != self.last_tick {
            self.last_tick = tick;
            self.last_seen_at = now;
            return false;
        }
        now.saturating_duration_since(self.last_seen_at) >= timeout
    }
}

/// 传输通道的读包了一层：每次读最多等 TRANSFER_POLL，回来先看一眼「取消」。
///
/// 为什么不能直接用 read_exact：本端 shutdown 一个 socket **叫不醒**另一个线程里
/// 已经阻塞住的读（实测 Windows 上：本端 shutdown 立刻返回，阻塞中的读一直等到
/// 对端关连接才醒）。手机暂停时它就停在块中间不发数据，那一块永远凑不齐，
/// 于是这个线程会挂到 120 秒的读超时才回来 —— 而这期间取消流程还得等它退出，
/// 用户看到的就是「点了取消，界面和日志一起定格」。
///
/// 这里把「等 120 秒」换成了「每 50 毫秒看一眼取消标志」，顺带把「多久没有任何
/// 进展就当连接死了」也管起来（语义和原来的读超时一致）。
/// 传输线程只用到「读」外加两件套：探活（peek）和中止（shutdown）。
///
/// 抽成 trait 是为了让 `TransferReader` 同时能包 `TcpStream`（明文通道）和 `DataChannel`
/// （绑了记录层的通道）：泛型参数只写 `Read` 不够 —— peek/shutdown 不在 `Read` 里；
/// 而写死 `TcpStream` 就等于加密通道永远接不进来。
trait ChannelIo: Read {
    fn peek_channel(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn shutdown_channel(&mut self) -> io::Result<()>;
}

impl ChannelIo for TcpStream {
    fn peek_channel(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.peek(buf)
    }

    fn shutdown_channel(&mut self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

impl ChannelIo for DataChannel {
    fn peek_channel(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.peek(buf)
    }

    fn shutdown_channel(&mut self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

struct TransferReader<'a, R: ChannelIo + ?Sized> {
    stream: &'a mut R,
    stall: Duration,
    last_progress: Instant,
    /// 会话级真实活动计数：每读到真实字节就递增，供传输循环的失联监视器观察。
    activity: &'a AtomicU64,
}

impl<'a, R: ChannelIo + ?Sized> TransferReader<'a, R> {
    fn new(stream: &'a mut R, stall: Duration, activity: &'a AtomicU64) -> Self {
        TransferReader {
            stream,
            stall,
            last_progress: Instant::now(),
            activity,
        }
    }

    /// peek 不消费数据，只是把还没处理的那几个字节打出来（日志用）
    fn peek(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.peek_channel(buf)
    }
}

impl<R: ChannelIo + ?Sized> Read for TransferReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if crate::control::cancelled() {
                // 取消：先把这条通道关掉，手机端那次阻塞的 write 才会立刻失败
                // （见下面 read_transfer_channel 里那段注释），再把错误交上去。
                //
                // 这里**不能**用 ErrorKind::Interrupted：Read::read_exact 的默认实现
                // 会把它当成「系统调用被打断」重新再读一遍，取消就又被吞掉了
                // （第一版就是这么写的，线程照样卡在帧体里到 120 秒超时）。
                let _ = self.stream.shutdown_channel();
                return Err(io::Error::new(io::ErrorKind::Other, "cancelled by user"));
            }
            match self.stream.read(buf) {
                Ok(n) => {
                    if n > 0 {
                        self.last_progress = Instant::now();
                        self.activity.fetch_add(1, Ordering::Relaxed);
                        // 数据通道上收到字节也算「会话还活着」：看门狗盯的是 LAST_FRAME，
                        // 而大文件传输期间控制通道本来就安静（1 GiB 要 10 秒，一个控制帧都没有），
                        // 不在这里喂它，每传一个大文件都会误报一行「会话疑似卡住」（实测 85 次）。
                        crate::progress::frame();
                    }
                    return Ok(n);
                }
                Err(ref e) if is_timeout(e) => {
                    if self.last_progress.elapsed() >= self.stall {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "the transfer channel stalled",
                        ));
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn read_transfer_channel(
    mut stream: DataChannel,
    receiver: Arc<Receiver>,
    channel: u8,
    device: Option<Arc<crate::ratelimit::DeviceLimit>>,
    activity: Arc<AtomicU64>,
) -> io::Result<ChannelEnd> {
    let mut buffer = vec![0u8; BLOCK_SIZE as usize];
    loop {
        // 暂停：接收方向也不再读（TCP 缓冲自然挡住手机端的发送）；中断：退出。
        //
        // 但暂停期间必须还能发现"对端已经走了"：手机点取消/拔线时 socket 被关掉，
        // 如果这里只会 sleep，线程就永远等下去 —— handle_receive 的等待循环
        // 不会结束，界面和日志都定格在「已暂停」（实测就是这么卡死的）。
        // peek 不消费数据，暂停期间对端也不发数据，所以用它探活是安全的。
        let _ = stream.set_read_timeout(Some(TRANSFER_POLL));
        let mut probe = [0u8; 1];
        while crate::control::paused() && !crate::control::cancelled() {
            match stream.peek(&mut probe) {
                Ok(0) => {
                    return Ok(ChannelEnd::RemoteAbort(
                        crate::i18n::tr("手机端取消了传输", "the phone cancelled the transfer")
                            .to_string(),
                    ))
                }
                Ok(n) => {
                    if n > 0 {
                        // 暂停时不再由本线程定时喂看门狗：只有缓冲区里真的还有对端字节
                        // 才算活动；手机端的 PAUSE_STATE 控制帧由会话线程计入 activity。
                        activity.fetch_add(1, Ordering::Relaxed);
                        crate::progress::frame();
                    }
                }
                Err(ref e) if is_timeout(e) => {}
                Err(e) if is_disconnect(&e) => {
                    return Ok(ChannelEnd::RemoteAbort(
                        crate::i18n::tr("手机端断开了连接", "the phone closed the connection")
                            .to_string(),
                    ))
                }
                Err(e) => return Err(e),
            }
            thread::sleep(TRANSFER_POLL);
        }
        if crate::control::cancelled() {
            // 3.0.0：取消的时候**必须**先把这条通道关掉，别只是自己退出。
            //
            // 取消的是「手机 → 电脑」这个方向，手机那边正一门心思往这条通道里写；
            // 写满 TCP 缓冲之后它就阻塞在 write 里，自己不会回头去看控制通道，
            // 也就看不到我们随后写的 CANCEL 帧。只有让它的 write 立刻失败
            // （shutdown 之后对端的写会拿到 RST / EPIPE），它才会走取消分支。
            // 以前这里只置了个本地标志就返回：要等 join、等 finish_with 写完续传日志、
            // 等 rebuild_transfers 里才 shutdown —— 实测那几秒手机还在继续发数据。
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled by user",
            ));
        }
        // 等下一帧的帧头：用短超时的 peek 轮询，每一圈都看一眼「取消」。
        //
        // 以前这里直接拿 120 秒的读超时去 read_i16：手机在块与块之间暂停时它不发数据，
        // 这一读就要挂满 120 秒，而取消之后会话线程还得 join 它 —— 用户看到的「点了取消
        // 卡死」里就有一大半是这种没人打断的阻塞读。
        //
        // 帧头只有 2 字节，所以先用 peek 等它到齐（peek 不消费数据，等到了再正式读，
        // 不会把半截帧头吃到肚子里）；帧体那一段交给下面的 TransferReader，
        // 同样是每 50 毫秒看一眼取消。整条通道的读从此都随时可以放手。
        let mut head = [0u8; 2];
        loop {
            if crate::control::cancelled() {
                // 和下面那段「取消必须关通道」同一个道理：先让手机那次阻塞的 write 失败
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "cancelled by user",
                ));
            }
            match stream.peek(&mut head) {
                // 对端把这条通道关了（手机取消 / 断线）：报给上层，别在这里转圈
                Ok(0) => {
                    return Ok(ChannelEnd::RemoteAbort(
                        crate::i18n::tr("手机端取消了传输", "the phone cancelled the transfer")
                            .to_string(),
                    ))
                }
                // 整帧头到齐。peek 不消费数据，下面 read_i16 读到的还是这两个字节
                Ok(n) if n >= 2 => break,
                // 半个帧头：它在 TCP 的下一段里，歇一下再看，别空转
                Ok(_) => thread::sleep(Duration::from_millis(2)),
                Err(ref e) if is_timeout(e) => {}
                Err(e) if is_disconnect(&e) => {
                    return Ok(ChannelEnd::RemoteAbort(
                        crate::i18n::tr("手机端断开了连接", "the phone closed the connection")
                            .to_string(),
                    ))
                }
                Err(e) => return Err(e),
            }
        }
        // 帧头已经在缓冲区里了（上面 peek 确认过），从这里开始整帧都走取消感知的读：
        // 帧体最大 1 MiB，手机暂停就是停在块中间，裸 read_exact 会把这一等变成 120 秒。
        let mut reader = TransferReader::new(&mut stream, TRANSFER_STALL, &activity);
        let header = match proto::read_i16(&mut reader) {
            Ok(h) => h,
            Err(e) => {
                log::debug(&format!("ch{}: read header failed: {}", channel, e));
                return Err(e);
            }
        };
        match header {
            transfer::FILE => {
                let _file_index = proto::read_i32(&mut reader)?;
                let path = proto::read_utf(&mut reader)?;
                let modified_ms = proto::read_i64(&mut reader)?;
                let total_size = proto::read_i64(&mut reader)?;
                let index = proto::read_i32(&mut reader)?;
                let length = proto::read_i32(&mut reader)?;
                // 303：这一块的 CRC32，写盘前必须一致
                let expected_crc = proto::read_i32(&mut reader)? as u32;
                log::debug(&format!(
                    "ch{}: FILE idx={} len={} path={}",
                    channel, index, length, path
                ));
                if index < 0 || length < 0 || length as usize > buffer.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid block: index={} length={}", index, length),
                    ));
                }
                if total_size < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid file size",
                    ));
                }
                let length = length as usize;
                if length > 0 {
                    reader.read_exact(&mut buffer[..length])?;
                }
                let actual_crc = crc32fast::hash(&buffer[..length]);
                if actual_crc != expected_crc {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        crate::i18n::tr(
                            "数据校验失败：块内容与发送端不一致",
                            "data check failed: block differs from what the phone sent",
                        )
                        .to_string()
                            + &format!(
                                " (ch{} {}#{}: crc {:08x} != {:08x})",
                                channel, path, index, actual_crc, expected_crc
                            ),
                    ));
                }
                receiver.write_block(
                    channel,
                    &path,
                    total_size as u64,
                    index as u32,
                    modified_ms,
                    &buffer[..length],
                )?;
                // 接收方向也计入限速：手机发来的字节同样占聚合账本（聚合 = 本机上传+下载
                // 的实际总量），并按这台设备的账本限速。放在 write_block 之后 ——
                // 这一块确实已经收下并落盘，进度就该认它。
                crate::ratelimit::throttle_dual(device.as_deref(), length);
            }
            transfer::FOLDER => {
                let _file_index = proto::read_i32(&mut reader)?;
                let path = proto::read_utf(&mut reader)?;
                let _modified_ms = proto::read_i64(&mut reader)?;
                receiver.make_dir(&path)?;
            }
            transfer::EOF => return Ok(ChannelEnd::Eof),
            transfer::END_OF_INTERRUPTED => {
                return Ok(ChannelEnd::RemoteAbort(
                    crate::i18n::tr(
                        "传输被其他通道中断",
                        "interrupted because another channel failed",
                    )
                    .to_string(),
                ))
            }
            transfer::END_OF_READ_ERROR => {
                return Ok(ChannelEnd::RemoteAbort(
                    crate::i18n::tr("手机读取文件时出错", "the phone failed to read a file")
                        .to_string(),
                ))
            }
            transfer::END_OF_WRITE_ERROR => {
                return Ok(ChannelEnd::RemoteAbort(
                    crate::i18n::tr("写入文件时出错", "writing the file failed").to_string(),
                ))
            }
            other => {
                // 顺手把后续字节抓出来：能看出对端到底发了什么（错误帧？控制帧？半截块？）
                let mut tail = [0u8; 32];
                let n = reader.peek(&mut tail).unwrap_or(0);
                log::error(&format!(
                    "ch{}: unexpected transfer frame {} tail={:02x?}",
                    channel,
                    other,
                    &tail[..n]
                ));
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected transfer frame {}", other),
                ));
            }
        }
    }
}

fn monitor_speed(receiver: Arc<Receiver>, stop: Arc<AtomicBool>) {
    let mut last_bytes = receiver.bytes();
    let mut last_tick = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();
        if now.duration_since(last_tick) < Duration::from_millis(900) {
            continue;
        }
        let bytes = receiver.bytes();
        let seconds = now.duration_since(last_tick).as_secs_f64().max(0.001);
        let speed = (bytes.saturating_sub(last_bytes)) as f64 / seconds;
        log::progress(&format!(
            "{} {}/s  {} {}",
            crate::i18n::tr("接收中", "receiving"),
            util::format_bytes(speed as u64),
            util::format_bytes(bytes),
            crate::i18n::tr("已接收", "total")
        ));
        last_bytes = bytes;
        last_tick = now;
    }
}

fn ip_from_bytes(bytes: &[u8]) -> io::Result<IpAddr> {
    match bytes.len() {
        4 => Ok(IpAddr::from([bytes[0], bytes[1], bytes[2], bytes[3]])),
        16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Ok(IpAddr::from(octets))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid IP address length {}", bytes.len()),
        )),
    }
}

// 探活只有一个实现：`pairing::stream::probe_closed`（`DataChannel::peer_closed` 也转发到它）。
// 原来这里自己抄了一份，和记录层那份重复 —— 两份一旦分叉，就会出现「控制循环认为断了、
// 传输线程认为还活着」这种最难查的状态，所以旧的这份删掉，别再抄回来。
fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// 对端消失类的错误（被 reset / 关闭 / 管道断）：和"真的出错"要分开处理
fn is_disconnect(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
    )
}

fn describe_read_error(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => crate::i18n::tr(
            "与手机的连接超时（没有收到心跳）",
            "connection to the phone timed out (no heartbeat)",
        )
        .to_string(),
        io::ErrorKind::UnexpectedEof => {
            crate::i18n::tr("手机断开了连接", "the phone closed the connection").to_string()
        }
        _ => format!("{}", error),
    }
}

struct ListedEntry {
    name: String,
    path: String,
    modified_ms: i64,
    size: i64,
    is_dir: bool,
}

fn list_directory(path: &str) -> Option<Vec<ListedEntry>> {
    let trimmed = path.trim();
    // Root: on Windows this is the list of drives, like the Java client.
    #[cfg(windows)]
    {
        if trimmed.is_empty() || trimmed == "/" {
            let mut drives = Vec::new();
            for letter in b'A'..=b'Z' {
                let root = format!("{}:\\", letter as char);
                if std::path::Path::new(&root).exists() {
                    drives.push(ListedEntry {
                        name: root.clone(),
                        path: root,
                        modified_ms: 0,
                        size: 0,
                        is_dir: true,
                    });
                }
            }
            return Some(drives);
        }
    }
    let lookup = if trimmed.is_empty() { "/" } else { trimmed };
    let dir = std::fs::read_dir(lookup).ok()?;
    let mut entries = Vec::new();
    for entry in dir.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();
        let full_path = entry.path().to_string_lossy().to_string();
        let metadata = entry.metadata().ok();
        let is_dir = metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = metadata
            .as_ref()
            .map(|m| if is_dir { 0 } else { m.len() as i64 })
            .unwrap_or(0);
        let modified_ms = metadata
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        entries.push(ListedEntry {
            name: file_name,
            path: full_path,
            modified_ms,
            size,
            is_dir,
        });
    }
    Some(entries)
}

fn remove_recursive(path: &std::path::Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.is_dir() {
        std::fs::remove_dir_all(path).is_ok()
    } else {
        std::fs::remove_file(path).is_ok()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_frame_opcode_sends_discard_for_receive_discard_and_keeps_cancel_for_keep() {
        // 接收方向（手机发件、电脑收件）选「不保留」：通知手机发件端，pc 本地仍由
        // Receiver::finish_with(false) 删除半成品。
        assert_eq!(
            cancel_frame_opcode(false, true, true),
            controller::CANCEL_DISCARD,
            "receive + discard must send the existing CANCEL_DISCARD notice"
        );
        // 发送方向原逻辑不变：电脑发件、手机收件时由 CANCEL_DISCARD 让手机删半成品。
        assert_eq!(
            cancel_frame_opcode(true, false, true),
            controller::CANCEL_DISCARD
        );
        // 保留进度两方向都仍是普通 CANCEL。
        assert_eq!(cancel_frame_opcode(false, true, false), controller::CANCEL);
        assert_eq!(cancel_frame_opcode(true, false, false), controller::CANCEL);
        // 没有真实方向 guard 的残留 discard 标志不能把停止/其他路径变成丢弃指令。
        assert_eq!(cancel_frame_opcode(false, false, true), controller::CANCEL);
    }

    #[test]
    fn secure_qr_uses_distinct_header_and_does_not_retry_in_plaintext() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = server.local_addr().unwrap();
        let peer = thread::spawn(move || {
            let (mut first, _) = server.accept().unwrap();
            first
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut header = [0; 4];
            first.read_exact(&mut header).unwrap();
            assert_eq!(&header, b"HFXQ");
            assert_eq!(proto::read_i32(&mut first).unwrap(), proto::VERSION_CODE);
            // 旧对端可能不认识 HFXQ，直接关连接；不允许再拨一次 HFXC。
            drop(first);
            server.set_nonblocking(true).unwrap();
            server
        });
        assert!(Session::connect_qr(endpoint.ip(), endpoint.port(), ".", &[9; 32]).is_err());
        let listener = peer.join().unwrap();
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }
    use crate::proto::transfer;
    use std::net::TcpListener;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hfx-session-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Block {
        path: String,
        modified_ms: i64,
        total_size: u64,
        index: u32,
        data: Vec<u8>,
    }

    /// A minimal implementation of the phone side of the protocol, following
    /// HybridFileXfer-Android/.../droidcore/HFXServer.java and SendFileCall.java.
    fn spawn_mock_phone(
        listener: TcpListener,
        folder: String,
        blocks: Vec<Block>,
        home_dir: String,
    ) -> thread::JoinHandle<()> {
        spawn_mock_phone_expecting(listener, folder, blocks, home_dir, true)
    }

    /// 电脑端主动推给手机的限速值（308）。由 {@link next_opcode} 记录。
    static PUSHED_LIMITS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

    /// 读下一个控制帧的 opcode，顺手吞掉电脑端主动推来的 SPEED_LIMIT（308）。
    ///
    /// 那一帧是电脑端「本机限速被改过」时在轮询里补发的，落在对端哪一次读帧上
    /// 只取决于线程调度 —— mock 里凡是「等某个特定帧」的地方都走这里，断言
    /// 才不会因为它的先后顺序随机红。
    fn next_opcode(cr: &mut &TcpStream) -> i16 {
        loop {
            let code = proto::read_i16(cr).unwrap();
            if code == controller::SPEED_LIMIT {
                // 载荷是 i32 MB/s，读掉它才算把这一帧消费干净。
                // 同时记下来，测试末尾断言「电脑改了限速确实推了」。
                PUSHED_LIMITS
                    .lock()
                    .unwrap()
                    .push(proto::read_i32(cr).unwrap());
                continue;
            }
            return code;
        }
    }

    /// 同 {@link spawn_mock_phone}，但可以要求电脑最后回一个"失败"的结论帧
    /// （用来断言电脑自己发现了"块账本对不上"，而不是照回 ok 让手机端去喊 SHA 不一致）。
    fn spawn_mock_phone_expecting(
        listener: TcpListener,
        folder: String,
        blocks: Vec<Block>,
        home_dir: String,
        expect_ok: bool,
    ) -> thread::JoinHandle<()> {
        spawn_mock_phone_with_reply(listener, folder, blocks, home_dir, expect_ok, Some(true))
    }

    fn spawn_mock_phone_with_reply(
        listener: TcpListener,
        folder: String,
        blocks: Vec<Block>,
        home_dir: String,
        expect_ok: bool,
        peer_ok: Option<bool>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut cr: &TcpStream = &control;
            let mut cw: &TcpStream = &control;
            // 308 起电脑端改了限速会在轮询里补发一帧 SPEED_LIMIT，它落到对端哪一次
            // 读帧上取决于线程调度 —— mock 里所有「读下一个 opcode」都走这个助手，
            // 顺手把这种同步帧吞掉，断言就不会随机红。
            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            // 限速协商：版本一致之后先交换（电脑先报自己的配置值，手机把两边
            // 认下来的共用值写回来）。这一段是握手的一部分，漏掉它电脑端就会
            // 一直等这个 i32 而超时 —— 加协议字段时忘了同步 mock，测试就是从这儿红的。
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            assert!(
                pc_limit >= 0,
                "电脑端报的限速应该是非负整数（0 = 不限速），实际 {}",
                pc_limit
            );
            // mock 手机这一侧：本机值是 0（不限速），共用值 = 电脑非 0 就用电脑的
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            // Two interfaces on localhost -> two transfer channels.
            proto::write_i32(&mut cw, 2).unwrap();
            for name in ["USB_ADB", "wlan0"] {
                proto::write_utf(&mut cw, name).unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();
            }
            let mut transfers = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                // The "channel connected" flag and name travel on the control channel.
                assert!(proto::read_bool(&mut cr).unwrap());
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_bool(&mut cw, true).unwrap();
                transfers.push(transfer);
            }
            // Buffer handshake: the phone asks the client to allocate 512 blocks.
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), home_dir);

            // Heartbeat frames must be ignored by the client.
            proto::write_i16(&mut cw, controller::PING).unwrap();
            // 308：连上之后手机改了限速，推给电脑一帧。电脑必须就地采纳 ——
            // 认不出来就会被当成「帧序错位」把整条会话断掉。
            proto::write_i16(&mut cw, controller::SPEED_LIMIT).unwrap();
            proto::write_i32(&mut cw, 9).unwrap();
            proto::write_i16(&mut cw, controller::REQUEST_RECEIVE).unwrap();
            // 309：手机可能在这一帧之后、RESUME_QUERY 之前插一帧队列快照
            // （用户在手机上点了「发送」又顺手改了队列，就是这个时序）。
            // 电脑端必须顺着载荷把它读完、存进登记表 —— 认成「等错了帧」直接断开，
            // 或只读帧头不读载荷，都会让帧流错位。
            proto::write_i16(&mut cw, controller::QUEUE_STATE).unwrap();
            crate::queue::write_items(
                &mut cw,
                &[
                    crate::queue::QueueItem {
                        name: "排队一.mp4".to_string(),
                        size: 4096,
                        state: crate::queue::state::WAITING,
                    },
                    crate::queue::QueueItem {
                        name: "排队二.mp4".to_string(),
                        size: 8192,
                        state: crate::queue::state::RUNNING,
                    },
                ],
            )
            .unwrap();
            // 305：REQUEST_RECEIVE 之后紧跟着必须是 RESUME_QUERY（电脑端同步读这一帧），
            // 一个文件都不查也要发，只是 count = 0。
            proto::write_i16(&mut cw, controller::RESUME_QUERY).unwrap();
            proto::write_i32(&mut cw, 0).unwrap();
            // 本机（电脑）在连上之后把限速改成了 11，会话线程会在轮询里补发一帧
            // SPEED_LIMIT。它插在哪两次读之间只取决于线程调度，所以不赌顺序：
            // next_opcode 遇到就记进 PUSHED_LIMITS，测试末尾统一断言。
            assert_eq!(
                next_opcode(&mut cr),
                controller::RESUME_REPLY,
                "电脑端应该用 RESUME_REPLY 帧回答续传查询"
            );
            assert_eq!(proto::read_i32(&mut cr).unwrap(), 0);

            let first = transfers[0].try_clone().unwrap();
            let second = transfers[1].try_clone().unwrap();
            let folder_a = folder.clone();
            let blocks_a = blocks
                .iter()
                .filter(|b| b.index % 2 == 0)
                .map(|b| Block {
                    path: b.path.clone(),
                    modified_ms: b.modified_ms,
                    total_size: b.total_size,
                    index: b.index,
                    data: b.data.clone(),
                })
                .collect::<Vec<_>>();
            let blocks_b = blocks
                .iter()
                .filter(|b| b.index % 2 == 1)
                .map(|b| Block {
                    path: b.path.clone(),
                    modified_ms: b.modified_ms,
                    total_size: b.total_size,
                    index: b.index,
                    data: b.data.clone(),
                })
                .collect::<Vec<_>>();
            let writer_a = thread::spawn(move || {
                let mut w: &TcpStream = &first;
                proto::write_i16(&mut w, transfer::FOLDER).unwrap();
                proto::write_i32(&mut w, 0).unwrap();
                proto::write_utf(&mut w, &folder_a).unwrap();
                proto::write_i64(&mut w, 1_700_000_000_000).unwrap();
                let mut file_index = 1;
                let mut last_path = String::new();
                for block in &blocks_a {
                    if block.path != last_path {
                        file_index += 1;
                        last_path = block.path.clone();
                    }
                    proto::write_i16(&mut w, transfer::FILE).unwrap();
                    proto::write_i32(&mut w, file_index).unwrap();
                    proto::write_utf(&mut w, &block.path).unwrap();
                    proto::write_i64(&mut w, block.modified_ms).unwrap();
                    proto::write_i64(&mut w, block.total_size as i64).unwrap();
                    proto::write_i32(&mut w, block.index as i32).unwrap();
                    proto::write_i32(&mut w, block.data.len() as i32).unwrap();
                    // 303：每块后面跟一个 i32 CRC32
                    proto::write_i32(&mut w, crc32fast::hash(&block.data) as i32).unwrap();
                    w.write_all(&block.data).unwrap();
                }
                proto::write_i16(&mut w, transfer::EOF).unwrap();
            });
            let writer_b = thread::spawn(move || {
                let mut w: &TcpStream = &second;
                let mut file_index = 1;
                let mut last_path = String::new();
                for block in &blocks_b {
                    if block.path != last_path {
                        file_index += 1;
                        last_path = block.path.clone();
                    }
                    proto::write_i16(&mut w, transfer::FILE).unwrap();
                    proto::write_i32(&mut w, file_index).unwrap();
                    proto::write_utf(&mut w, &block.path).unwrap();
                    proto::write_i64(&mut w, block.modified_ms).unwrap();
                    proto::write_i64(&mut w, block.total_size as i64).unwrap();
                    proto::write_i32(&mut w, block.index as i32).unwrap();
                    proto::write_i32(&mut w, block.data.len() as i32).unwrap();
                    // 303：每块后面跟一个 i32 CRC32
                    proto::write_i32(&mut w, crc32fast::hash(&block.data) as i32).unwrap();
                    w.write_all(&block.data).unwrap();
                }
                proto::write_i16(&mut w, transfer::EOF).unwrap();
            });
            // 302：传输期间的暂停同步 —— 手机发 PAUSE_STATE，电脑回 PAUSE_REPLY 帧。
            // 以前电脑回的是裸 bool，手机端发送线程的读循环会把它当结论读串。
            proto::write_i16(&mut cw, controller::PAUSE_STATE).unwrap();
            proto::write_bool(&mut cw, false).unwrap();
            // 电脑**可能**在收到这个查询之前就已经把块全收完、把结论帧发出来了 ——
            // 两个都是合法时序，所以两种都接：拿到 PAUSE_REPLY 就回读那个 bool，
            // 拿到 RESULT 就当「已经收尾」，下面那段结论帧不再重读 opcode。
            // （以前这里写死了「下一个帧一定是 PAUSE_REPLY」，偶发红就是撞上另一条路。）
            let mut result_opcode_consumed = false;
            match next_opcode(&mut cr) {
                controller::PAUSE_REPLY => {
                    assert!(!proto::read_bool(&mut cr).unwrap());
                }
                controller::RESULT => result_opcode_consumed = true,
                other => panic!("暂停查询之后来了一帧没预料到的 {other}"),
            }

            writer_a.join().unwrap();
            writer_b.join().unwrap();

            // 302 收尾：电脑先给落盘结论（RESULT），手机再回读文件结论（RESULT）
            if !result_opcode_consumed {
                assert_eq!(next_opcode(&mut cr), controller::RESULT);
            }
            let ok = proto::read_bool(&mut cr).unwrap();
            assert_eq!(ok, expect_ok, "落盘结论帧的 ok 和预期不符");
            // 303：成功时结论帧后面跟一张指纹表（这里是空的），失败时跟一段错误信息
            let count = proto::read_i32(&mut cr).unwrap();
            for _ in 0..count.max(0) {
                let _size = proto::read_i64(&mut cr).unwrap();
                let mut sha = [0u8; 32];
                cr.read_exact(&mut sha).unwrap();
            }
            if !ok {
                // 失败时电脑端必须说清楚是哪几块对不上账（不能只写"接收失败"）
                let message = proto::read_utf(&mut cr).unwrap();
                assert!(
                    message.contains("块") || message.contains("block"),
                    "失败结论里要指出缺块，实际是：{}",
                    message
                );
            }
            if expect_ok {
                // 电脑端会读手机端的"读文件结论"，成功后这条通道才收得干净
                let Some(peer_ok) = peer_ok else {
                    control.shutdown(std::net::Shutdown::Write).unwrap();
                    return;
                };
                proto::write_i16(&mut cw, controller::RESULT).unwrap();
                proto::write_bool(&mut cw, peer_ok).unwrap();
                proto::write_i32(&mut cw, 0).unwrap();
                if !peer_ok {
                    proto::write_utf(&mut cw, "mock phone rejected the transfer").unwrap();
                }
            }
            proto::write_i16(&mut cw, controller::SHUTDOWN).unwrap();
            // 别立刻关 socket：电脑端还要读走 SHUTDOWN。马上 drop 这一端会被当成
            // "连接被重置"（10054），测试就会偶发地变红。
            thread::sleep(Duration::from_millis(150));
        })
    }

    #[cfg(feature = "cpui-pilot")]
    fn attach_mock_receive_observer(
        session: &mut Session,
        generation: u64,
    ) -> crate::receive_terminal::Subscription {
        let (publisher, subscription) = crate::receive_terminal::channel(generation, 8);
        session.receive_observer = Some(publisher);
        subscription
    }

    #[cfg(feature = "cpui-pilot")]
    fn assert_mock_receive_receipt(
        subscription: &mut crate::receive_terminal::Subscription,
        generation: u64,
        device: &str,
        outcome: crate::receive_terminal::Outcome,
    ) {
        use crate::receive_terminal::Kind;
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, generation);
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.events[0].kind, Kind::Started);
        assert_eq!(batch.events[1].kind, Kind::Finished(outcome));
        for (i, event) in batch.events.iter().enumerate() {
            assert_eq!(event.device, device);
            assert_eq!(event.generation, generation);
            assert_eq!(event.sequence, i as u64 + 1);
            assert_ne!(event.operation, 0);
            assert_eq!(event.operation, batch.events[0].operation);
        }
        assert!(subscription.drain().events.is_empty());
    }

    /// 这几个用例都会跑握手，握手会写全局的限速（ratelimit），
    /// 和 ratelimit 自己的用例抢同一套量 —— 并行跑就会偶发红，所以统一排队。
    fn rate_serial() -> std::sync::MutexGuard<'static, ()> {
        crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn receives_files_from_a_mock_phone() {
        let _serial = rate_serial();
        let dir = temp_dir("receive");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let big: Vec<u8> = (0..(BLOCK_SIZE as usize * 2 + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        let small = b"hello hybrid file xfer".to_vec();
        let big_path = dir.join("big.bin").to_string_lossy().to_string();
        let small_path = dir.join("small.txt").to_string_lossy().to_string();
        let folder_path = dir.join("sub dir").to_string_lossy().to_string();

        let mut blocks = Vec::new();
        for (path, data) in [(&big_path, &big), (&small_path, &small)] {
            if data.is_empty() {
                blocks.push(Block {
                    path: path.clone(),
                    modified_ms: 1_700_000_000_000,
                    total_size: 0,
                    index: 0,
                    data: Vec::new(),
                });
                continue;
            }
            let mut offset = 0usize;
            let mut index = 0u32;
            while offset < data.len() {
                let end = (offset + BLOCK_SIZE as usize).min(data.len());
                blocks.push(Block {
                    path: path.clone(),
                    modified_ms: 1_700_000_000_000,
                    total_size: data.len() as u64,
                    index,
                    data: data[offset..end].to_vec(),
                });
                offset = end;
                index += 1;
            }
        }

        // 每设备限速：本机给这台设备配 7，mock 手机报 0（不限速）→ 共用值必须是 7，
        // 而且电脑要真的采纳它（连上就生效，不等第一块数据）。
        PUSHED_LIMITS.lock().unwrap().clear();
        // 309：队列登记表是进程级的，先清干净再断言 mock 推来的那一帧
        crate::queue::clear("MOCK-QUEUE-PHONE");
        // 每设备账本：本机显式配 7（走 device，不再动聚合）。
        let dev = crate::ratelimit::device_limit("MOCK-QUEUE-PHONE");
        dev.set_configured_mb(7);
        let server = spawn_mock_phone(listener, folder_path.clone(), blocks, home.clone());
        let mut session =
            Session::connect_with_device(IpAddr::from([127, 0, 0, 1]), port, &home, 0, dev.clone())
                .unwrap();
        // 串号是队列登记表的键（会话里用 self.device 入库，界面用设备串号查）
        session.device = "MOCK-QUEUE-PHONE".to_string();
        #[cfg(feature = "cpui-pilot")]
        let mut receipts = attach_mock_receive_observer(&mut session, 7);
        assert_eq!(session.interface_names(), "USB_ADB, wlan0");
        assert_eq!(
            dev.configured_mb(),
            7,
            "两端共用值应当是电脑配置值（本机非 0 以本机为准）"
        );
        let epoch_after_connect = dev.configured_epoch();
        assert_eq!(
            dev.limit(),
            7 * 1024 * 1024,
            "采纳共用值之后要立即对发送路径生效"
        );
        // 连上之后用户在电脑上把限速改成 11：会话线程要主动推给手机
        // （mock 那边会断言收到 SPEED_LIMIT + 11）。
        dev.set_configured_mb(11);
        let epoch_after_local_change = dev.configured_epoch();
        assert_eq!(
            epoch_after_local_change,
            epoch_after_connect + 1,
            "本机改一次只该提一代"
        );
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        match session.run(&receiver, &stop) {
            SessionEnd::Shutdown => {}
            SessionEnd::Disconnected(reason) => panic!("unexpected disconnect: {}", reason),
            SessionEnd::Stopped => panic!("unexpected stop"),
        }
        server.join().unwrap();

        // mock 在握手之后推了一帧 SPEED_LIMIT 9（手机那边改的）：它是在 run() 的
        // 主循环里被吃掉的，所以断言必须放在 run 之后。
        assert_eq!(
            dev.configured_mb(),
            9,
            "SPEED_LIMIT 帧应当被就地采纳（而不是当成帧序错位断开）"
        );
        assert_eq!(dev.limit(), 9 * 1024 * 1024);
        assert_eq!(
            dev.configured_epoch(),
            epoch_after_local_change,
            "采纳对端推来的值不得提升代次，否则两端会互相把同一个数推个没完"
        );
        // 反方向：本机（电脑）改了限速，会话线程要在轮询里把它推给手机。
        // 这一帧可能插在任何两次读之间，所以由 next_opcode 一路记下来，这里才断言。
        assert!(
            PUSHED_LIMITS.lock().unwrap().contains(&11),
            "电脑改了限速要把新值推给手机，实际推送：{:?}",
            PUSHED_LIMITS.lock().unwrap()
        );

        // 309：mock 在 REQUEST_RECEIVE 之后插的那一帧 QUEUE_STATE 必须落在登记表里，
        // 而且只有「等待中」的那一条会被界面画成等待块（state == 1 就是正在传的那个块）。
        let queued = crate::queue::get_for("MOCK-QUEUE-PHONE");
        assert_eq!(queued.len(), 2, "整表覆盖要存下手机报来的全部条目");
        assert_eq!(queued[0].name, "排队一.mp4");
        assert_eq!(queued[0].size, 4096);
        assert_eq!(queued[0].state, crate::queue::state::WAITING);
        let waiting = crate::queue::waiting_for("MOCK-QUEUE-PHONE");
        assert_eq!(waiting.len(), 1, "只有 state == 0 的那条才是等待块");
        assert_eq!(waiting[0].name, "排队一.mp4");
        crate::queue::clear("MOCK-QUEUE-PHONE");

        assert_eq!(std::fs::read(&big_path).unwrap(), big);
        assert_eq!(std::fs::read(&small_path).unwrap(), small);
        assert!(std::path::Path::new(&folder_path).is_dir());
        #[cfg(feature = "cpui-pilot")]
        assert_mock_receive_receipt(
            &mut receipts,
            7,
            &session.device,
            crate::receive_terminal::Outcome::Completed,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn receive_receipt_distinguishes_phone_rejection_from_missing_confirmation() {
        use crate::receive_terminal::Outcome;
        let _serial = rate_serial();
        for (generation, peer_ok, outcome) in [
            (9, Some(false), Outcome::PeerRejected),
            (10, None, Outcome::Unconfirmed),
        ] {
            let dir = temp_dir(&format!("receive-receipt-{generation}"));
            let home = util::normalize_dir(&dir).to_string_lossy().to_string();
            let target = dir.join("observed.txt");
            let payload = b"observed test payload";
            let blocks = vec![Block {
                path: target.to_string_lossy().into_owned(),
                modified_ms: 1_700_000_000_000,
                total_size: payload.len() as u64,
                index: 0,
                data: payload.to_vec(),
            }];
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = spawn_mock_phone_with_reply(
                listener,
                home.clone(),
                blocks,
                home.clone(),
                true,
                peer_ok,
            );
            let mut session =
                Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
            session.device = "MOCK-RECEIPT-PHONE".to_owned();
            let mut receipts = attach_mock_receive_observer(&mut session, generation);
            let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
            let stop = Arc::new(AtomicBool::new(false));
            let end = session.run(&receiver, &stop);
            server.join().unwrap();
            assert!(
                match peer_ok {
                    Some(false) => matches!(end, SessionEnd::Shutdown),
                    None => matches!(end, SessionEnd::Disconnected(_)),
                    _ => false,
                },
                "unexpected mock session exit for reply {peer_ok:?}"
            );
            assert_mock_receive_receipt(&mut receipts, generation, &session.device, outcome);
            assert_eq!(std::fs::read(target).unwrap(), payload);
        }
    }

    /// 电脑推文件时**手机端是接收方**。这块按 HFXServer 的收端时序写：
    /// 握手 → REQUEST_SEND + RESUME_STATE → 从两条传输通道收块 → 回自己的 RESULT → 读电脑的 RESULT。
    struct SentBlock {
        dest: String,
        index: i32,
        length: i32,
        data: Vec<u8>,
    }

    /// 收一条传输通道上的所有块，直到 EOF。返回（块表，最后一个帧的 opcode）。
    fn read_sent_blocks(mut r: &TcpStream) -> (Vec<SentBlock>, i16) {
        let mut blocks = Vec::new();
        loop {
            let kind = proto::read_i16(&mut r).unwrap();
            match kind {
                transfer::FILE => {
                    let _file_index = proto::read_i32(&mut r).unwrap();
                    let dest = proto::read_utf(&mut r).unwrap();
                    let _mtime = proto::read_i64(&mut r).unwrap();
                    let _total = proto::read_i64(&mut r).unwrap();
                    let index = proto::read_i32(&mut r).unwrap();
                    let length = proto::read_i32(&mut r).unwrap();
                    let crc = proto::read_i32(&mut r).unwrap() as u32;
                    let mut data = vec![0u8; length as usize];
                    if length > 0 {
                        r.read_exact(&mut data).unwrap();
                    }
                    // CRC 在数据前面（见 send_task）：收端先校验再落盘
                    assert_eq!(
                        crc32fast::hash(&data),
                        crc,
                        "块 #{} 的 CRC32 与帧头里的不一致",
                        index
                    );
                    blocks.push(SentBlock {
                        dest,
                        index,
                        length,
                        data,
                    });
                }
                // EOF = 这条通道没活了；其它收尾帧（读文件出错等）也是一条通道的终点
                other => return (blocks, other),
            }
        }
    }

    /// 模拟手机在收完块之后回哪一帧 RESULT，供发送方向权威回执的真实路径用例使用。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MockSendVerdict {
        /// 真实正向：ok + 按收到的块重建出的文件 SHA-256 指纹表。
        DigestOk,
        /// 矛盾帧：ok=false 却附带与真实文件一致的指纹，用来钉住 peer.ok 是必需条件。
        RejectedWithDigest,
        /// 对端说 ok，但指纹表为空：没有可核对的证据。
        OkWithoutDigest,
        /// 对端说 ok，但指纹的 SHA-256 与本端不一致（大小 / 数量相同）。
        MismatchedDigest,
        /// 对端明确拒绝（ok=false，无指纹，带失败原因）。
        Rejected,
        /// 只写了 RESULT 的 opcode 就半关写方向：结论帧残缺，读取失败。
        TruncatedResult,
    }

    /// 假的"收文件的手机"：电脑推给它的块全收下，回一帧自己的 RESULT，再读电脑的结论。
    fn spawn_mock_phone_receiving(
        listener: TcpListener,
        sources: Vec<String>,
        phone_dir: String,
        pc_dir: String,
        home_dir: String,
    ) -> thread::JoinHandle<(Vec<SentBlock>, bool)> {
        spawn_mock_phone_receiving_with_verdict(
            listener,
            sources,
            phone_dir,
            pc_dir,
            home_dir,
            MockSendVerdict::DigestOk,
        )
    }

    fn spawn_mock_phone_receiving_with_verdict(
        listener: TcpListener,
        sources: Vec<String>,
        phone_dir: String,
        pc_dir: String,
        home_dir: String,
        verdict: MockSendVerdict,
    ) -> thread::JoinHandle<(Vec<SentBlock>, bool)> {
        thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut cr: &TcpStream = &control;
            let mut cw: &TcpStream = &control;
            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            // 两条通道（相当于手机报了两张网卡）
            proto::write_i32(&mut cw, 2).unwrap();
            for name in ["USB_ADB", "wlan0"] {
                proto::write_utf(&mut cw, name).unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();
            }
            let mut transfers = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                transfer
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                assert!(proto::read_bool(&mut cr).unwrap());
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_bool(&mut cw, true).unwrap();
                transfers.push(transfer);
            }
            // 缓冲握手 + 文件系统 / 家目录
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), home_dir);

            // 手机来取文件：REQUEST_SEND {count, sources...} {phone_dir} {phone_fs} {pc_dir}
            proto::write_i16(&mut cw, controller::REQUEST_SEND).unwrap();
            proto::write_i32(&mut cw, sources.len() as i32).unwrap();
            for source in &sources {
                proto::write_utf(&mut cw, source).unwrap();
            }
            proto::write_utf(&mut cw, &phone_dir).unwrap();
            proto::write_i32(&mut cw, proto::current_file_system()).unwrap();
            proto::write_utf(&mut cw, &pc_dir).unwrap();
            // 紧接着一帧"我已经有哪些块"（这里一个都没有 → 从头传）
            proto::write_i16(&mut cw, controller::RESUME_STATE).unwrap();
            proto::write_i32(&mut cw, 0).unwrap();
            cw.flush().unwrap();

            // 两条通道各起一个读线程，把自己那条收干净
            let mut handles = Vec::new();
            for transfer in transfers {
                handles.push(thread::spawn(move || read_sent_blocks(&transfer)));
            }
            let mut blocks: Vec<SentBlock> = Vec::new();
            let mut last = Vec::new();
            for handle in handles {
                let (mut part, end) = handle.join().unwrap();
                blocks.append(&mut part);
                last.push(end);
            }
            assert_eq!(
                last,
                vec![transfer::EOF, transfer::EOF],
                "两条通道都该以 EOF（数据发完）收尾，而不是中途出错"
            );

            // 按块还原出手机"落盘"的那个文件，算指纹回给电脑。
            // 走临时文件是为了复用 sha256_file（和生产代码同一套算法，不另写一份）。
            let mut by_index = std::collections::BTreeMap::new();
            for block in &blocks {
                by_index.insert(block.index, block.data.clone());
            }
            let mut whole = Vec::new();
            for data in by_index.values() {
                whole.extend_from_slice(data);
            }
            let digest = {
                let path = std::env::temp_dir()
                    .join(format!("hfx-mock-received-{}.bin", std::process::id()));
                std::fs::write(&path, &whole).unwrap();
                let digest = sha256_file(&path).unwrap();
                let _ = std::fs::remove_file(&path);
                digest
            };
            match verdict {
                MockSendVerdict::DigestOk | MockSendVerdict::RejectedWithDigest => {
                    proto::write_i16(&mut cw, controller::RESULT).unwrap();
                    proto::write_bool(&mut cw, verdict == MockSendVerdict::DigestOk).unwrap();
                    proto::write_i32(&mut cw, 1).unwrap();
                    proto::write_i64(&mut cw, digest.size as i64).unwrap();
                    cw.write_all(&digest.sha256).unwrap();
                    if verdict == MockSendVerdict::RejectedWithDigest {
                        // ok=false 的 RESULT 在指纹表之后必须带失败原因。
                        proto::write_utf(&mut cw, "mock phone rejected the transfer").unwrap();
                    }
                }
                MockSendVerdict::OkWithoutDigest => {
                    proto::write_i16(&mut cw, controller::RESULT).unwrap();
                    proto::write_bool(&mut cw, true).unwrap();
                    proto::write_i32(&mut cw, 0).unwrap();
                }
                MockSendVerdict::MismatchedDigest => {
                    let mut bad = digest;
                    bad.sha256[0] ^= 0xff;
                    proto::write_i16(&mut cw, controller::RESULT).unwrap();
                    proto::write_bool(&mut cw, true).unwrap();
                    proto::write_i32(&mut cw, 1).unwrap();
                    proto::write_i64(&mut cw, bad.size as i64).unwrap();
                    cw.write_all(&bad.sha256).unwrap();
                }
                MockSendVerdict::Rejected => {
                    proto::write_i16(&mut cw, controller::RESULT).unwrap();
                    proto::write_bool(&mut cw, false).unwrap();
                    proto::write_i32(&mut cw, 0).unwrap();
                    proto::write_utf(&mut cw, "mock phone rejected the transfer").unwrap();
                }
                MockSendVerdict::TruncatedResult => {
                    // 只有 opcode，没有 ok / count / 指纹；半关写方向让电脑读到 EOF。
                    proto::write_i16(&mut cw, controller::RESULT).unwrap();
                    cw.flush().unwrap();
                    control.shutdown(std::net::Shutdown::Write).unwrap();
                }
            }
            if verdict != MockSendVerdict::TruncatedResult {
                cw.flush().unwrap();
            }

            // 电脑的结论帧必须在通道收完 EOF 之后才来（先关通道再写结论，手机会判失败）
            assert_eq!(
                next_opcode(&mut cr),
                controller::RESULT,
                "电脑发完之后应当回一帧 RESULT"
            );
            let pc_ok = proto::read_bool(&mut cr).unwrap();
            let pc_digests = proto::read_i32(&mut cr).unwrap();
            if !pc_ok {
                // 电脑的失败结论后面跟 UTF 原因；读干净再收尾。
                let _ = proto::read_utf(&mut cr);
            }
            (blocks, pc_ok && pc_digests == 0)
        })
    }

    /// 电脑 → 手机推送的端到端用例（task-8）：REQUEST_SEND 之后切块、过传输通道、收尾对指纹。
    /// 重点盯三件事：
    ///   1. 切好的块不重不漏（每块恰好一次，索引连续）；
    ///   2. 数据逐字节与源文件一致（CRC 与内容都验）；
    ///   3. 全程走**不加密**通道（mock 从不谈加密，正是真机默认路径），
    ///      且电脑的 RESULT 在两条通道 EOF 之后才到。
    #[test]
    fn sends_files_to_a_mock_phone() {
        let _serial = rate_serial();
        let dir = temp_dir("send");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // 源文件故意做成「两块半」：能同时验整块和尾块
        let payload: Vec<u8> = (0..(BLOCK_SIZE as usize * 2 + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        let source = dir.join("push me.bin");
        std::fs::write(&source, &payload).unwrap();
        let source_path = source.to_string_lossy().to_string();

        let phone_dir = "/sdcard/Download/HybridFileXfer".to_string();
        let server = spawn_mock_phone_receiving(
            listener,
            vec![source_path],
            phone_dir,
            home.clone(),
            home.clone(),
        );
        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        session.device = "MOCK-PUSH-PHONE".to_string();
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        // 手机回完结论就把控制通道关掉 → 电脑这边按 Disconnected 收场
        let _ = session.run(&receiver, &stop);
        let (blocks, pc_ok) = server.join().unwrap();

        assert!(pc_ok, "电脑端的结论帧应当是 ok，且发送方向不带指纹表");
        let expected_blocks = (payload.len() as u64).div_ceil(BLOCK_SIZE) as i32;
        assert_eq!(
            blocks.len() as i32,
            expected_blocks,
            "块数应当等于 ceil(大小 / BLOCK_SIZE)"
        );
        let mut seen: Vec<i32> = blocks.iter().map(|b| b.index).collect();
        seen.sort_unstable();
        assert_eq!(
            seen,
            (0..expected_blocks).collect::<Vec<_>>(),
            "切块索引必须连续且不重复"
        );
        // 两条通道并发抢任务，按索引拼回来才等于原文件
        let mut rebuilt = vec![0u8; payload.len()];
        for block in &blocks {
            assert!(
                block.dest.ends_with("push me.bin"),
                "目标路径应当落在手机目录下，实际 {}",
                block.dest
            );
            assert_eq!(block.length as usize, block.data.len());
            let start = block.index as usize * BLOCK_SIZE as usize;
            rebuilt[start..start + block.data.len()].copy_from_slice(&block.data);
        }
        assert_eq!(rebuilt, payload, "按块拼回来的内容要和源文件逐字节一致");
    }

    #[cfg(feature = "cpui-pilot")]
    fn attach_mock_send_observer(
        session: &mut Session,
        generation: u64,
    ) -> crate::send_terminal::Subscription {
        let (publisher, subscription) = crate::send_terminal::channel(generation, 16);
        session.send_observer = Some(publisher);
        subscription
    }

    #[cfg(feature = "cpui-pilot")]
    fn assert_mock_send_receipt(
        subscription: &mut crate::send_terminal::Subscription,
        generation: u64,
        device: &str,
        outcome: crate::send_terminal::Outcome,
    ) {
        use crate::send_terminal::Kind;
        let batch = subscription.drain();
        assert!(!batch.loss, "one observed send round must not lose events");
        assert_eq!(batch.generation, generation);
        assert_eq!(
            batch.events.len(),
            2,
            "one Started followed by one Finished"
        );
        assert_eq!(batch.events[0].kind, Kind::Started);
        assert_eq!(batch.events[1].kind, Kind::Finished(outcome));
        for (i, event) in batch.events.iter().enumerate() {
            assert_eq!(event.device, device);
            assert_eq!(event.generation, generation);
            assert_eq!(event.sequence, i as u64 + 1);
            assert_eq!(event.operation, batch.events[0].operation);
            assert_ne!(event.operation, 0);
        }
        assert!(subscription.drain().events.is_empty());
        if outcome != crate::send_terminal::Outcome::Verified {
            assert!(batch.events.iter().all(|event| !matches!(
                event.kind,
                Kind::Finished(crate::send_terminal::Outcome::Verified)
            )));
        }
    }

    /// 经真实 Session::run 主循环触发一次 handle_send，并断言它发布的唯一权威终态。
    /// 所有变体都让 mock 手机正常读走传输通道的 EOF，并读走电脑最后写出的 RESULT：
    /// expect_pc_ok 描述的是电脑那帧本地结论，它本身绝不能决定回执是否为 Verified。
    #[cfg(feature = "cpui-pilot")]
    fn observe_real_handle_send_receipt(
        generation: u64,
        verdict: MockSendVerdict,
        expected: crate::send_terminal::Outcome,
        expect_pc_ok: bool,
    ) {
        let dir = temp_dir(&format!("send-receipt-{generation}"));
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let payload: Vec<u8> = (0..1503u32).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        let source = dir.join("observed.bin");
        std::fs::write(&source, &payload).unwrap();
        let source_path = source.to_string_lossy().to_string();
        let phone_dir = "/sdcard/Download/HybridFileXfer".to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = spawn_mock_phone_receiving_with_verdict(
            listener,
            vec![source_path],
            phone_dir,
            home.clone(),
            home.clone(),
            verdict,
        );
        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        let device = format!("MOCK-SEND-RECEIPT-{generation}-{}", std::process::id());
        session.device = device.clone();
        let mut receipts = attach_mock_send_observer(&mut session, generation);

        // 必须走真实 run/serve 路径：serve 先读走 REQUEST_SEND 的 opcode，再调用
        // handle_send；直接调 handle_send 会把 opcode 的两个字节当成载荷读，
        // 同时也会跳过 serve 安装 stop 标志、设置读超时等必要准备。
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        let end = session.run(&receiver, &stop);
        let (_blocks, pc_ok) = server.join().expect("mock phone thread must finish");

        // mock 读完电脑的 RESULT 后挂断；真实主循环在 handle_send 返回后
        // 观察到这次断线，因此会话以 Disconnected 收场。
        assert!(
            matches!(end, SessionEnd::Disconnected(_)),
            "real run/serve loop should drive handle_send for {verdict:?} and then observe the mock phone hanging up"
        );
        assert_eq!(
            pc_ok, expect_pc_ok,
            "local PC RESULT for {verdict:?} must stay observable but is not receipt evidence"
        );
        assert_mock_send_receipt(&mut receipts, generation, &device, expected);
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "cpui-pilot")]
    fn attach_mock_send_progress_observer(
        session: &mut Session,
        generation: u64,
        capacity: usize,
    ) -> crate::send_progress::Subscription {
        let (publisher, subscription) = crate::send_progress::channel(generation, capacity);
        session.send_progress_observer = Some(publisher);
        subscription
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn original_send_progress_plan_keeps_pre_resume_totals_and_counts_real_resume_baseline() {
        let total = BLOCK_SIZE * 2 + 123;
        let tasks = vec![
            SendTask::Folder {
                file_index: 0,
                dest: "/phone/sub".to_owned(),
                modified_ms: 1,
            },
            SendTask::Block {
                file_index: 1,
                dest: "/phone/sub/a.bin".to_owned(),
                modified_ms: 1,
                total_size: total,
                index: 0,
                length: BLOCK_SIZE as u32,
                host_path: PathBuf::from("a.bin"),
            },
            SendTask::Block {
                file_index: 1,
                dest: "/phone/sub/a.bin".to_owned(),
                modified_ms: 1,
                total_size: total,
                index: 1,
                length: BLOCK_SIZE as u32,
                host_path: PathBuf::from("a.bin"),
            },
            SendTask::Block {
                file_index: 1,
                dest: "/phone/sub/a.bin".to_owned(),
                modified_ms: 1,
                total_size: total,
                index: 2,
                length: 123,
                host_path: PathBuf::from("a.bin"),
            },
        ];
        let mut resume: HashMap<String, Vec<u8>> = HashMap::new();
        resume.insert("/phone/sub/a.bin".to_owned(), vec![0b0000_0101]);
        resume.insert("/phone/unrelated.bin".to_owned(), vec![0xff]);
        assert_eq!(
            send_progress_original_plan(&tasks, &resume),
            (1, total, BLOCK_SIZE + 123),
            "folder is not a planned file; original total is before resume filtering; only present real blocks count as baseline"
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_publishes_private_cumulative_progress_with_receipt_round_id_and_neutral_stop(
    ) {
        use crate::send_progress::{EventKind, RoundPlan};
        let _serial = rate_serial();
        let dir = temp_dir("send-progress-observed");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let payload: Vec<u8> = (0..(BLOCK_SIZE as usize * 2 + 123))
            .map(|index| ((index * 29 + 7) % 251) as u8)
            .collect();
        let source = dir.join("progress payload.bin");
        std::fs::write(&source, &payload).unwrap();
        let source_path = source.to_string_lossy().to_string();
        let phone_dir = "/sdcard/Download/HybridFileXfer".to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = spawn_mock_phone_receiving(
            listener,
            vec![source_path.clone()],
            phone_dir,
            home.clone(),
            home.clone(),
        );
        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        let device = format!("MOCK-SEND-PROGRESS-{}", std::process::id());
        session.device = device.clone();
        let generation = 301u64;
        let mut receipts = attach_mock_send_observer(&mut session, generation);
        let mut progress = attach_mock_send_progress_observer(&mut session, generation, 64);
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        let end = session.run(&receiver, &stop);
        let (blocks, pc_ok) = server.join().expect("mock phone thread must finish");
        assert!(matches!(end, SessionEnd::Disconnected(_)));
        assert!(pc_ok);
        let expected_blocks = (payload.len() as u64).div_ceil(BLOCK_SIZE);
        assert_eq!(blocks.len() as u64, expected_blocks);

        let receipt_batch = receipts.drain();
        assert!(!receipt_batch.loss);
        assert_eq!(receipt_batch.events.len(), 2);
        assert_eq!(receipt_batch.events[0].operation, 1);
        assert_eq!(receipt_batch.events[0].device, device);

        let batch = progress.drain();
        assert_eq!(batch.generation, generation);
        assert!(!batch.loss, "capacity fits this real round");
        assert_eq!(batch.events.len() as u64, expected_blocks + 2);
        let mut plan_seen: Option<RoundPlan> = None;
        let mut samples = Vec::new();
        let mut stopped_last = false;
        let mut previous_sequence = 0u64;
        for (index, event) in batch.events.iter().enumerate() {
            assert_eq!(event.generation, generation);
            assert_eq!(
                event.round_id, 1,
                "same round id as the real receipt operation"
            );
            assert_eq!(event.round_id, receipt_batch.events[0].operation);
            assert_eq!(event.device, device);
            if index > 0 {
                assert_eq!(event.sequence, previous_sequence + 1);
            }
            previous_sequence = event.sequence;
            match &event.kind {
                EventKind::Started(plan) => {
                    assert!(index == 0);
                    plan_seen = Some(plan.clone());
                }
                EventKind::Progress(sample) => {
                    assert!(index > 0 && !stopped_last);
                    samples.push(sample.clone());
                }
                EventKind::Stopped => {
                    stopped_last = true;
                    assert_eq!(index + 1, batch.events.len());
                }
            }
        }
        assert!(
            stopped_last,
            "guard Drop emits only a neutral Stopped marker last"
        );
        let plan = plan_seen.expect("Started carried immutable plan");
        assert_eq!(plan.planned_files, 1);
        assert_eq!(plan.planned_bytes, payload.len() as u64);
        assert_eq!(
            plan.resumed_bytes, 0,
            "fresh mock transfer has no resume baseline"
        );
        assert_eq!(
            plan.channels,
            vec!["USB_ADB".to_owned(), "wlan0".to_owned()]
        );
        assert_eq!(
            plan.source_paths,
            vec![source_path.clone()],
            "CPUI-only send plan preserves the real local source root for history reveal"
        );
        assert_eq!(samples.len() as u64, expected_blocks);
        let mut previous_written = 0u64;
        for sample in &samples {
            assert!(sample.written_bytes > previous_written);
            previous_written = sample.written_bytes;
            assert_eq!(
                sample.channels.iter().map(|c| c.written_bytes).sum::<u64>(),
                sample.written_bytes
            );
            assert_eq!(
                sample
                    .channels
                    .iter()
                    .map(|c| c.blocks_written)
                    .sum::<u64>(),
                sample.blocks_written
            );
        }
        let last = samples.last().expect("real progress samples");
        assert_eq!(last.written_bytes, payload.len() as u64);
        assert_eq!(last.blocks_written, expected_blocks);
        let file = last.current_file.as_ref().expect("actual written file");
        assert!(file.dest.ends_with("progress payload.bin"));
        assert_eq!(file.done_bytes, payload.len() as u64);
        assert_eq!(file.total_bytes, payload.len() as u64);
        assert_eq!(file.done_blocks, expected_blocks);
        assert_eq!(file.total_blocks, expected_blocks);
        assert!(progress.drain().events.is_empty());
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_verifies_only_peer_ok_with_matching_nonempty_digests() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            201,
            MockSendVerdict::DigestOk,
            crate::send_terminal::Outcome::Verified,
            true,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_peer_ok_without_digest_is_unconfirmed_not_verified() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            202,
            MockSendVerdict::OkWithoutDigest,
            crate::send_terminal::Outcome::Unconfirmed,
            true,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_mismatched_digest_is_verification_failed() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            203,
            MockSendVerdict::MismatchedDigest,
            crate::send_terminal::Outcome::VerificationFailed,
            false,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_explicit_rejection_is_peer_rejected() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            204,
            MockSendVerdict::Rejected,
            crate::send_terminal::Outcome::PeerRejected,
            true,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_rejection_with_matching_digest_is_still_peer_rejected() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            205,
            MockSendVerdict::RejectedWithDigest,
            crate::send_terminal::Outcome::PeerRejected,
            true,
        );
    }

    #[cfg(feature = "cpui-pilot")]
    #[test]
    fn real_handle_send_truncated_result_is_unconfirmed() {
        let _serial = rate_serial();
        observe_real_handle_send_receipt(
            206,
            MockSendVerdict::TruncatedResult,
            crate::send_terminal::Outcome::Unconfirmed,
            true,
        );
    }

    /// 2026-11-17：手机端把同一块发了两遍、漏了另一块 ——
    /// 文件大小照样等于声明大小（set_len 预先占满），收到的字节数也"刚好"，
    /// 但内容是坏的。这就是 NEXT-TODO 第 11 条「大小一致、SHA-256 不一致」。
    ///
    /// 以前电脑端会照回 ok 的结论帧、照算 SHA-256，然后在手机端喊不一致之后
    /// 一句解释都留不下来。现在电脑端自己按块账本发现缺块，回失败的结论帧，
    /// 结论里点名缺哪一块。
    #[test]
    fn a_repeated_block_with_a_hole_fails_the_transfer_locally() {
        let _serial = rate_serial();
        let dir = temp_dir("receive-hole");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let target = dir.join("hole.bin").to_string_lossy().to_string();
        let total = 2 * BLOCK_SIZE;
        let blocks = vec![
            Block {
                path: target.clone(),
                modified_ms: 1_700_000_000_000,
                total_size: total,
                index: 0,
                data: vec![1u8; BLOCK_SIZE as usize],
            },
            // 第 0 块又来一遍（内容不同），第 1 块一次都没发
            Block {
                path: target.clone(),
                modified_ms: 1_700_000_000_000,
                total_size: total,
                index: 0,
                data: vec![9u8; BLOCK_SIZE as usize],
            },
        ];
        let server =
            spawn_mock_phone_expecting(listener, home.clone(), blocks, home.clone(), false);

        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        #[cfg(feature = "cpui-pilot")]
        let mut receipts = {
            session.device = "MOCK-HOLE-PHONE".to_owned();
            attach_mock_receive_observer(&mut session, 8)
        };
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        match session.run(&receiver, &stop) {
            SessionEnd::Shutdown => {}
            SessionEnd::Disconnected(reason) => panic!("unexpected disconnect: {}", reason),
            SessionEnd::Stopped => panic!("unexpected stop"),
        }
        server.join().unwrap();

        // 大小是对的（预分配），内容有洞 —— 这正是"看起来一切正常"的那种坏文件
        let data = std::fs::read(&target).unwrap();
        assert_eq!(data.len() as u64, total, "文件大小仍然是声明的大小");
        assert!(data[..BLOCK_SIZE as usize].iter().all(|b| *b == 9));
        assert!(
            data[BLOCK_SIZE as usize..].iter().all(|b| *b == 0),
            "第 1 块从没来过，那一段留在盘上是 0"
        );
        // 收尾时必须留下"缺第 1 块"的续传记录：下次同一个文件重传会补上这一段
        let sidecar = crate::journal::ReceiveJournal::sidecar_path(std::path::Path::new(&target));
        assert!(sidecar.exists(), "没传完（有洞）的文件要留续传记录");
        let raw = std::fs::read(&sidecar).unwrap();
        let bitmap = &raw[32..];
        assert_eq!(bitmap[0] & 0b0000_0001, 1, "第 0 块是收到的");
        assert_eq!(bitmap[0] & 0b0000_0010, 0, "第 1 块必须留着让重传补");
        #[cfg(feature = "cpui-pilot")]
        assert_mock_receive_receipt(
            &mut receipts,
            8,
            &session.device,
            crate::receive_terminal::Outcome::LocalFailure,
        );
    }

    /// 这一轮的核心验收：取消之后手机立刻开「下一单」，不许把重建和会话搞死。
    ///
    /// 复现真机 06:54:45 的时序（逐字对应日志里那三条「意外的控制帧」）：
    ///   1. 电脑点了「取消 · 不保留」→ rebuild_transfers 发出 CANCEL_DISCARD，等 REBUILD_ACK；
    ///   2. 手机端（多选排队）不发 ACK，先发 REQUEST_RECEIVE(10)，
    ///      紧跟一帧 RESUME_QUERY(28)，载荷是下一单的整份文件清单；
    ///   3. 再回 REBUILD_ACK。
    ///
    /// 以前第 2 步那支 other => break 会把 10 的帧头读走、把 28 整帧留在流里，
    /// 之后读到的「opcode」就是清单里的字节（日志上的 0 / 75 / -20960 / 418），
    /// 重建失败 → 会话被判成断线 → 进度窗口整个消失。
    ///
    /// 现在断言：这两帧的载荷都被读走（清单进了 pending_resume）、REBUILD_ACK 照常
    /// 收到、重建成功、下一单在主循环里被补办（回 RESUME_REPLY）、整条帧流一帧不差
    /// （REBUILD_ACK / RESUME_REPLY / EOF / RESULT / SHUTDOWN 全按顺序对上），
    /// 会话以 Shutdown 正常收场 —— 不是 Disconnected。
    #[test]
    fn a_queued_next_task_does_not_break_the_cancel_rebuild() {
        let _serial = rate_serial();
        let dir = temp_dir("rebuild-next-task");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let next_path = dir.join("下一单.bin").to_string_lossy().to_string();
        let next_size = 2 * BLOCK_SIZE;
        let next_mtime = 1_700_000_000_000i64;

        let next_path_for_mock = next_path.clone();
        let home_for_mock = home.clone();
        let server = thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut cr: &TcpStream = &control;
            let mut cw: &TcpStream = &control;
            // ---- 握手：和 spawn_mock_phone 那一套完全一致 ----
            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            proto::write_i32(&mut cw, 2).unwrap();
            for name in ["USB_ADB", "wlan0"] {
                proto::write_utf(&mut cw, name).unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();
            }
            let mut old = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                assert!(proto::read_bool(&mut cr).unwrap());
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_bool(&mut cw, true).unwrap();
                old.push(transfer);
            }
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), home_for_mock);

            // ---- 电脑点了「取消 · 不保留」：重建的敲门砖是 CANCEL_DISCARD ----
            // 本用例是接收方向（手机发件、电脑收件）且 set_discard_partial(true)：
            // 通知手机发件端「电脑未保留已收到的部分」，同时仍只有这一帧。
            assert_eq!(
                next_opcode(&mut cr),
                controller::CANCEL_DISCARD,
                "接收方向选不保留时，重建开始应发出一帧 CANCEL_DISCARD"
            );

            // ---- 手机端立刻开下一单，全部插在 REBUILD_ACK 之前 ----
            // 10 自己不带载荷，带载荷的是紧跟其后的 28（整份文件清单）
            proto::write_i16(&mut cw, controller::REQUEST_RECEIVE).unwrap();
            proto::write_i16(&mut cw, controller::RESUME_QUERY).unwrap();
            proto::write_i32(&mut cw, 1).unwrap();
            proto::write_utf(&mut cw, &next_path_for_mock).unwrap();
            proto::write_i64(&mut cw, next_size as i64).unwrap();
            proto::write_i64(&mut cw, next_mtime).unwrap();
            // 306 的反方向续传状态帧：重建窗口里没人处理它，但载荷是变长的，
            // 必须被读干净丢掉（留下来同样是帧序错位）
            proto::write_i16(&mut cw, controller::RESUME_STATE).unwrap();
            proto::write_i32(&mut cw, 1).unwrap();
            proto::write_utf(&mut cw, "back.bin").unwrap();
            proto::write_i64(&mut cw, BLOCK_SIZE as i64).unwrap();
            proto::write_i64(&mut cw, next_mtime).unwrap();
            proto::write_i32(&mut cw, 1).unwrap();
            cw.write_all(&[0xFF]).unwrap();
            // 发送方向的「下一单」（手机来电脑取文件）：重建窗口里跑不了 handle_send，
            // 但它同样是一整段变长载荷，必须读干净丢掉，不能留在流里
            proto::write_i16(&mut cw, controller::REQUEST_SEND).unwrap();
            proto::write_i32(&mut cw, 1).unwrap();
            proto::write_utf(&mut cw, "/sdcard/取这个.mp4").unwrap();
            proto::write_utf(&mut cw, "/sdcard/DCIM").unwrap();
            proto::write_i32(&mut cw, proto::current_file_system()).unwrap();
            proto::write_utf(&mut cw, &home_for_mock).unwrap();
            // 这一帧后面紧跟的续传状态帧（这一单没有已收到的块）
            proto::write_i16(&mut cw, controller::RESUME_STATE).unwrap();
            proto::write_i32(&mut cw, 0).unwrap();

            // ---- 现在才回两条 REBUILD_ACK ----
            let mut rebuilt = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                assert_eq!(
                    next_opcode(&mut cr),
                    controller::REBUILD_REQ,
                    "手机端开下一单不能影响重建握手的第一帧"
                );
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_i16(&mut cw, controller::REBUILD_ACK).unwrap();
                proto::write_bool(&mut cw, true).unwrap();
                rebuilt.push(transfer);
            }
            drop(old);

            // ---- 主循环把被推迟的那一单办了：回 RESUME_REPLY ----
            assert_eq!(
                next_opcode(&mut cr),
                controller::RESUME_REPLY,
                "重建之后必须补办下一单：回 RESUME_REPLY"
            );
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                1,
                "RESUME_REPLY 的文件数要和手机发来的清单一致（帧没错位才读得对）"
            );
            assert!(
                !proto::read_bool(&mut cr).unwrap(),
                "文件不在盘上，不该报可续传"
            );
            assert_eq!(proto::read_i32(&mut cr).unwrap(), 0);

            // ---- 两条重建回来的通道各来一帧 EOF：这一单没有数据块 ----
            for transfer in &rebuilt {
                let mut w: &TcpStream = transfer;
                proto::write_i16(&mut w, transfer::EOF).unwrap();
            }

            // ---- 收尾：电脑先给落盘结论，手机回读文件结论，然后断开 ----
            assert_eq!(
                next_opcode(&mut cr),
                controller::RESULT,
                "帧流错了才会在这儿读到别的"
            );
            assert!(proto::read_bool(&mut cr).unwrap());
            assert_eq!(proto::read_i32(&mut cr).unwrap(), 0);
            proto::write_i16(&mut cw, controller::RESULT).unwrap();
            proto::write_bool(&mut cw, true).unwrap();
            proto::write_i32(&mut cw, 0).unwrap();
            proto::write_i16(&mut cw, controller::SHUTDOWN).unwrap();
            thread::sleep(Duration::from_millis(150));
        });

        crate::control::reset();
        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        session.device = "MOCK-NEXT-TASK-PHONE".to_string();
        // 界面上点「取消 · 不保留」= 先记选择，再置取消标志（见 control::cancel_receive）。
        // 这是接收方向，必须有真实的接收 guard：control 发送帧的选择同时看
        // sending()/receiving() 与 discard_partial()，不能用残留标志伪造方向。
        let rebuilt = {
            let _receiving = crate::control::ReceivingGuard::begin();
            crate::control::set_discard_partial(true);
            assert!(
                crate::control::cancel_receive(crate::control::CancelChoice::Discard),
                "接收方向选择不保留必须被受理"
            );
            match session.rebuild_transfers() {
                Ok(count) => count,
                Err(e) => panic!("手机端开下一单不该让重建失败（真机就是这儿断的）：{}", e),
            }
        };
        assert_eq!(rebuilt, 2, "两条通道都该重建回来");

        // 这两帧必须已经读走并记下来 —— 留在流里就是下一条帧的头被读歪
        assert!(
            session.pending_receive,
            "REQUEST_RECEIVE 要记下来交给主循环"
        );
        let pending = match session.pending_resume.as_ref() {
            Some(entries) => entries.clone(),
            None => panic!("RESUME_QUERY 的载荷必须已经被读进来"),
        };
        assert_eq!(pending.len(), 1, "清单里就那一个文件");
        assert_eq!(pending[0].0, next_path);
        assert_eq!(pending[0].1, next_size);
        assert_eq!(pending[0].2, next_mtime);

        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        match session.run(&receiver, &stop) {
            SessionEnd::Shutdown => {}
            SessionEnd::Disconnected(reason) => {
                panic!("会话不该断（真机就是这个症状）：{}", reason)
            }
            SessionEnd::Stopped => panic!("unexpected stop"),
        }
        server.join().unwrap();
        assert!(!session.pending_receive, "下一单办完就该把记号清掉");
        assert!(
            session.pending_resume.is_none(),
            "清单用完就该清掉，别带到再下一单"
        );
        crate::control::reset();
    }

    /// 手机已经暂停（PAUSE_STATE = true）时，用户在电脑上点「取消」。
    ///
    /// 这是「取消卡死」那条 bug 的现场：暂停态下手机既不往传输通道写、也不读控制通道，
    /// 于是电脑这边「关通道 / 写 CANCEL / 等传输线程退出」任何一步都可能永远等下去 ——
    /// 实测日志停在「取消接收：先关传输通道，再通知手机端」那一行，之后一行都没有，
    /// 界面也没有任何重建 / 报错。
    ///
    /// 现在断言三件事：
    ///   1. CANCEL 帧确实写进控制通道了（mock 手机在 1 秒内读得到它）；
    ///   2. 整条取消路径在有限时间内走完（会话线程不会为了等传输线程而挂住）；
    ///   3. 会话继续走到重建阶段：两条通道都重建回来，最后正常 SHUTDOWN 收场，
    ///      既不是挂死，也不是被当成断线。
    #[test]
    fn cancel_while_the_phone_is_paused_does_not_hang() {
        let _serial = rate_serial();
        let dir = temp_dir("cancel-paused");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // 手机暂停之后「不读控制通道」多久（模拟它那边停在暂停等待里）
        const PHONE_DEAF_MS: u64 = 400;
        // 电脑端确实把暂停应用到本地了（收到它回的 PAUSE_REPLY 才算数）
        let paused_confirmed = Arc::new(AtomicBool::new(false));
        // mock 手机读到 CANCEL 帧的时刻 —— 这就是「取消到 CANCEL 发出」的实测点
        let cancel_seen = Arc::new(Mutex::new(None::<Instant>));
        let rebuilt_count = Arc::new(AtomicU64::new(0));

        // 手机停在「一块的中间」用的那个文件（这一块永远传不完，因为手机随后就暂停了）
        let partial_path = dir.join("半块.bin").to_string_lossy().to_string();
        let home_for_mock = home.clone();
        let partial_for_mock = partial_path.clone();
        let paused_flag = Arc::clone(&paused_confirmed);
        let cancel_stamp = Arc::clone(&cancel_seen);
        let rebuilt = Arc::clone(&rebuilt_count);
        let server = thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut cr: &TcpStream = &control;
            let mut cw: &TcpStream = &control;
            // ---- 握手：和 spawn_mock_phone 那一套完全一致 ----
            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            proto::write_i32(&mut cw, 2).unwrap();
            for name in ["USB_ADB", "wlan0"] {
                proto::write_utf(&mut cw, name).unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();
            }
            let mut old = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                assert!(proto::read_bool(&mut cr).unwrap());
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_bool(&mut cw, true).unwrap();
                old.push(transfer);
            }
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), home_for_mock);

            // ---- 手机开始发送：这一单故意一个文件都没有（要考的是取消，不是数据）----
            proto::write_i16(&mut cw, controller::REQUEST_RECEIVE).unwrap();
            proto::write_i16(&mut cw, controller::RESUME_QUERY).unwrap();
            proto::write_i32(&mut cw, 0).unwrap();
            assert_eq!(
                next_opcode(&mut cr),
                controller::RESUME_REPLY,
                "电脑端应该用 RESUME_REPLY 回答续传查询"
            );
            assert_eq!(proto::read_i32(&mut cr).unwrap(), 0);

            // ---- 手机在「一块的中间」停下：先写半块，再暂停 ----
            //
            // 这是真机上的停法：暂停不是停在块边界上，而是手机写了一半就停了。
            // 电脑那条通道的读循环此刻正卡在帧体中间（还差 1 MiB - 4 KiB），
            // 以前那里是一次 120 秒的 read_exact：本端 shutdown 根本叫不醒它
            // （实测：本端 shutdown 立刻返回，阻塞中的读要等对端关连接才醒），
            // 于是取消之后会话线程只能干等 —— 这就是「卡死在取消路径上」的真相。
            {
                let mut w: &TcpStream = &old[0];
                proto::write_i16(&mut w, transfer::FILE).unwrap();
                proto::write_i32(&mut w, 1).unwrap();
                proto::write_utf(&mut w, &partial_for_mock).unwrap();
                proto::write_i64(&mut w, 1_700_000_000_000).unwrap();
                proto::write_i64(&mut w, BLOCK_SIZE as i64).unwrap();
                proto::write_i32(&mut w, 0).unwrap();
                proto::write_i32(&mut w, BLOCK_SIZE as i32).unwrap();
                // 这一块的 CRC32：反正永远收不齐，写什么都无所谓
                proto::write_i32(&mut w, 0).unwrap();
                w.write_all(&[7u8; 4096]).unwrap();
                w.flush().unwrap();
            }
            // 让电脑那条通道先把帧头读进去、停在帧体上，再让暂停生效（时序才确定）
            thread::sleep(Duration::from_millis(150));

            // ---- 手机点了暂停：按真实心跳节拍重复上报自己的闸门 ----
            //
            // PC 现在用确定性仲裁：被动跟随下，真实手机暂停要连续多拍（3 拍）且跨过
            // 确认窗口（500ms）才生效；等待确认期间回原稳定 C=false，Android 的
            // lastPcPaused 与它相同会忽略，不会盖掉手机本地按下的暂停。旧测试只发
            // 一帧就要求立刻暂停，那是回声振荡修复前的行为。这里按真实 ~250ms 节拍
            // 发到电脑确认为止：前两拍回 false（手机忽略），第三拍才回 true。
            for beat in 0..crate::control::REMOTE_CONFIRM_BEATS {
                proto::write_i16(&mut cw, controller::PAUSE_STATE).unwrap();
                proto::write_bool(&mut cw, true).unwrap();
                assert_eq!(
                    next_opcode(&mut cr),
                    controller::PAUSE_REPLY,
                    "暂停之后电脑端每帧都要回 PAUSE_REPLY"
                );
                let reply = proto::read_bool(&mut cr).unwrap();
                if beat + 1 < crate::control::REMOTE_CONFIRM_BEATS {
                    assert!(
                        !reply,
                        "远端暂停确认期间必须保持原稳定 PC 状态 false，不能提前覆盖手机本地操作"
                    );
                    // 略大于一个心跳周期，保证第三拍时距首拍已跨过 500ms 确认窗口。
                    thread::sleep(Duration::from_millis(260));
                } else {
                    assert!(
                        reply,
                        "连续多拍确认后电脑端应当已经跟着暂停（否则下面这一轮就不是暂停态下的取消）"
                    );
                }
            }
            // 从这里开始电脑端确实处于「手机已暂停」：传输线程停在暂停等待里，
            // 手机这边也不读控制通道 —— 正是取消会卡死的那个状态。
            paused_flag.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(PHONE_DEAF_MS));

            // ---- 现在才回头读控制通道：取消那一帧必须已经在这儿 ----
            assert_eq!(
                next_opcode(&mut cr),
                controller::CANCEL,
                "暂停态下点了取消，CANCEL 帧必须真的写出来（不能卡在写控制帧上）"
            );
            *cancel_stamp.lock().unwrap() = Some(Instant::now());

            // ---- 取消之后电脑会把传输通道重建回来（会话不断）----
            let mut rebuilt_streams = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                assert_eq!(
                    next_opcode(&mut cr),
                    controller::REBUILD_REQ,
                    "取消之后紧接着就该是重建握手"
                );
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_i16(&mut cw, controller::REBUILD_ACK).unwrap();
                proto::write_bool(&mut cw, true).unwrap();
                rebuilt.fetch_add(1, Ordering::SeqCst);
                rebuilt_streams.push(transfer);
            }
            drop(old);

            proto::write_i16(&mut cw, controller::SHUTDOWN).unwrap();
            thread::sleep(Duration::from_millis(150));
            drop(rebuilt_streams);
        });

        crate::control::reset();
        let mut session = Session::connect(IpAddr::from([127, 0, 0, 1]), port, &home, 0).unwrap();
        session.device = "MOCK-PAUSED-CANCEL".to_string();
        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop = Arc::new(AtomicBool::new(false));
        let receiver_for_run = Arc::clone(&receiver);
        let stop_for_run = Arc::clone(&stop);
        // run() 会一直转到会话结束，所以放到自己的线程里：主线程要在「暂停中」点取消
        let runner = thread::spawn(move || session.run(&receiver_for_run, &stop_for_run));

        // 等到「接收已经在进行、手机已经暂停」—— 界面上那颗「取消」这时才点得下去
        let ready_by = Instant::now() + Duration::from_secs(5);
        while Instant::now() < ready_by {
            if paused_confirmed.load(Ordering::SeqCst) && crate::control::receiving() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            crate::control::receiving(),
            "接收应当已经开始（否则取消点不下去，这个用例就没意义了）"
        );
        assert!(crate::control::paused(), "手机上报的暂停必须已经应用到本地");

        // ---- 用户点「取消 · 保留进度」（界面上先记选择、再置取消标志）----
        let started = Instant::now();
        assert!(
            crate::control::cancel_receive(crate::control::CancelChoice::Keep),
            "这一次取消必须被受理"
        );

        // 会话线程必须在有限时间内收场。这里只轮询 -- 不用无超时的 join，
        // 否则这个用例自己也会跟着挂死（真机上挂的就是这条 join）。
        let finished_by = Instant::now() + Duration::from_secs(8);
        while !runner.is_finished() && Instant::now() < finished_by {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            runner.is_finished(),
            "取消路径必须在有限时间内走完：会话线程到现在还挂着（暂停态下就是死等）"
        );
        let total = started.elapsed();
        match runner.join().unwrap() {
            SessionEnd::Shutdown => {}
            SessionEnd::Disconnected(reason) => {
                panic!("取消不该被当成断线（会话要保持连接并重建通道）：{}", reason)
            }
            SessionEnd::Stopped => panic!("unexpected stop"),
        }
        server.join().unwrap();

        // 1) CANCEL 帧写出去了，而且够快：mock 手机暂停 400ms 之后才回来读，
        //    它读到的时刻减去点取消的时刻必须在 1 秒以内（旧代码这里要等十几秒）。
        let seen = (*cancel_seen.lock().unwrap()).expect("CANCEL 帧必须真的写进控制通道");
        let to_frame = seen.saturating_duration_since(started);
        assert!(
            to_frame < Duration::from_secs(1),
            "从点取消到 CANCEL 发出花了 {:?}，必须在 1 秒以内",
            to_frame
        );
        // 2) 取消之后走到了重建阶段（不是挂死、也不是直接断线）
        assert_eq!(
            rebuilt_count.load(Ordering::SeqCst),
            2,
            "取消之后两条传输通道都要重建回来"
        );
        // 3) 整条路径（关通道 + 写 CANCEL + 收尾 + 重建）的总时长
        assert!(
            total < Duration::from_secs(5),
            "整条取消路径用了 {:?}，太久了",
            total
        );
        crate::control::reset();
    }

    // ---- 每设备限速：改 A 只推 A，不广播给 B（真实两条 mock 会话）----

    /// 最小控制通道 mock：走完握手（到 buffer handshake），之后**只读**控制帧，
    /// 把收到的每一帧 SPEED_LIMIT 的值记进 `received`（共享 Vec）。
    ///
    /// 不建传输通道、不发文件：本用例只验证「限速同步帧只发给这台设备」。
    /// 电脑端主循环空闲时每 500ms 会 flush_speed_limit 一次，所以改完 device 后
    /// 等一小会儿，mock 就能读到那一帧。
    fn spawn_control_only_mock(
        listener: TcpListener,
        received: Arc<Mutex<Vec<i32>>>,
        stop: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut cr: &TcpStream = &control;
            let mut cw: &TcpStream = &control;
            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            // 限速协商：读电脑报的值，回「共用值」（本机 0 → 用电脑的）。
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            // 一条回环网卡 → 一条传输通道（本用例不真连它，只把握手走完）。
            proto::write_i32(&mut cw, 1).unwrap();
            proto::write_utf(&mut cw, "USB_ADB").unwrap();
            proto::write_u8(&mut cw, 4).unwrap();
            cw.write_all(&[127, 0, 0, 1]).unwrap();
            proto::write_u8(&mut cw, 0).unwrap();
            // 传输通道握手：电脑会拨一条过来。
            let (transfer, _) = listener.accept().unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
            proto::write_bool(&mut cw, true).unwrap();
            // buffer handshake
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            let _home = proto::read_utf(&mut cr).unwrap();
            // 握手完成。之后只读控制帧，记录 SPEED_LIMIT；读到 EOF / stop 就退出。
            let _ = transfer;
            while !stop.load(Ordering::Relaxed) {
                match proto::read_i16(&mut cr) {
                    Ok(code) => {
                        if code == controller::SPEED_LIMIT {
                            if let Ok(mb) = proto::read_i32(&mut cr) {
                                received.lock().unwrap().push(mb);
                            }
                        } else if code == controller::PING {
                            // 忽略
                        } else {
                            // 其它帧（本用例不该出现）——读掉可能的载荷就退出，避免卡死。
                        }
                    }
                    Err(ref e) if is_timeout(e) => {}
                    Err(_) => break,
                }
            }
        })
    }

    /// 两条真实会话 A / B，各自一个 DeviceLimit。改 A 的限速 → 只有 A 收到 SPEED_LIMIT，
    /// B 一帧都收不到；聚合值（configured_mb）不受影响。
    #[test]
    fn per_device_limit_only_syncs_the_edited_device() {
        let _serial = rate_serial();
        // 聚合值保持 0（本用例只关心每设备，不引入聚合干扰）。
        crate::ratelimit::set_configured_mb(0);

        let dir = temp_dir("per-device-limit");
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();

        let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_a = listener_a.local_addr().unwrap().port();
        let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_b = listener_b.local_addr().unwrap().port();

        let recv_a = Arc::new(Mutex::new(Vec::<i32>::new()));
        let recv_b = Arc::new(Mutex::new(Vec::<i32>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let mock_a = spawn_control_only_mock(listener_a, Arc::clone(&recv_a), Arc::clone(&stop));
        let mock_b = spawn_control_only_mock(listener_b, Arc::clone(&recv_b), Arc::clone(&stop));

        let dev_a = crate::ratelimit::device_limit("PER-DEV-A");
        let dev_b = crate::ratelimit::device_limit("PER-DEV-B");
        // 两台初始都显式 0（不限速）。
        dev_a.set_configured_mb(0);
        dev_b.set_configured_mb(0);

        let mut session_a = Session::connect_with_device(
            IpAddr::from([127, 0, 0, 1]),
            port_a,
            &home,
            0,
            dev_a.clone(),
        )
        .unwrap();
        session_a.device = "PER-DEV-A".to_string();
        let mut session_b = Session::connect_with_device(
            IpAddr::from([127, 0, 0, 1]),
            port_b,
            &home,
            0,
            dev_b.clone(),
        )
        .unwrap();
        session_b.device = "PER-DEV-B".to_string();

        let receiver = Arc::new(Receiver::new(util::normalize_dir(&dir)));
        let stop_a = Arc::clone(&stop);
        let stop_b = Arc::clone(&stop);
        let recv_a_run = Arc::clone(&receiver);
        let recv_b_run = Arc::clone(&receiver);
        let run_a = thread::spawn(move || {
            let _ = session_a.run(&recv_a_run, &stop_a);
        });
        let run_b = thread::spawn(move || {
            let _ = session_b.run(&recv_b_run, &stop_b);
        });

        // 让两条会话进入空闲主循环（会每 500ms flush 一次）。
        thread::sleep(Duration::from_millis(400));
        // 清掉握手期间可能已经推过的帧（初始都 0，一般没有）。
        recv_a.lock().unwrap().clear();
        recv_b.lock().unwrap().clear();

        // 先把**聚合**值改成 7：聚合是纯本机概念，改了它**绝不能**往任何一台手机发帧。
        crate::ratelimit::set_configured_mb(7);
        thread::sleep(Duration::from_millis(700));
        assert!(
            recv_a.lock().unwrap().is_empty(),
            "聚合值改动不该发给 A；实际 {:?}",
            recv_a.lock().unwrap()
        );
        assert!(
            recv_b.lock().unwrap().is_empty(),
            "聚合值改动不该发给 B；实际 {:?}",
            recv_b.lock().unwrap()
        );

        // 再改 **A** 的每设备限速到 13：只有 A 该收到恰好一帧 SPEED_LIMIT 13。
        dev_a.set_configured_mb(13);
        thread::sleep(Duration::from_millis(900));

        let a_frames = recv_a.lock().unwrap().clone();
        let b_frames = recv_b.lock().unwrap().clone();
        let agg_before_reset = crate::ratelimit::configured_mb();

        // 收尾：停两条会话。
        stop.store(true, Ordering::Relaxed);
        let _ = run_a.join();
        let _ = run_b.join();
        let _ = mock_a.join();
        let _ = mock_b.join();
        crate::ratelimit::set_configured_mb(0);

        assert_eq!(
            a_frames,
            vec![13],
            "A 改了每设备限速，A 必须收到恰好 [13]（聚合 7 不得混进来）；实际 {:?}",
            a_frames
        );
        assert!(
            b_frames.is_empty(),
            "B 没被改，绝不能收到任何 SPEED_LIMIT（不广播）；实际 {:?}",
            b_frames
        );
        // 聚合值不受每设备改动影响（收尾前仍是 7）。
        assert_eq!(agg_before_reset, 7, "聚合值不该被每设备改动带偏");
    }
}
// ---------------- 发送方向（电脑 -> 手机） ----------------

/// 发往手机的一条记录：文件夹，或者某个文件的第 index 块
enum SendTask {
    Folder {
        file_index: i32,
        dest: String,
        modified_ms: i64,
    },
    Block {
        file_index: i32,
        dest: String,
        modified_ms: i64,
        total_size: u64,
        index: u32,
        length: u32,
        host_path: PathBuf,
    },
}

/// 303：发送任务里出现过的文件（按 file_index 去重），收尾算 SHA-256 用
fn source_files_of(tasks: &[SendTask]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::new();
    for task in tasks {
        if let SendTask::Block {
            file_index,
            host_path,
            ..
        } = task
        {
            if seen.insert(*file_index) {
                files.push(host_path.clone());
            }
        }
    }
    files
}

/// 把源路径展开成发送任务；目录按协议逐条发 FOLDER 记录，文件按 1MiB 切块
fn collect_send_tasks(
    host: &Path,
    dest_root: &Path,
    base: &Path,
    tasks: &mut Vec<SendTask>,
    next_index: &mut i32,
) {
    let meta = match std::fs::metadata(host) {
        Ok(meta) => meta,
        Err(e) => {
            log::warn(&format!("{}: {}", host.display(), e));
            return;
        }
    };
    // 顶层文件的 strip_prefix 结果是空路径，这时要用文件名，否则目标会变成目录本身
    let relative: PathBuf = host
        .strip_prefix(base)
        .ok()
        .filter(|rest| !rest.as_os_str().is_empty())
        .map(|rest| rest.to_path_buf())
        .unwrap_or_else(|| host.file_name().map(PathBuf::from).unwrap_or_default());
    // 目标路径是 Android 上的路径，统一用正斜杠
    let dest = dest_root
        .join(relative.to_string_lossy().replace('\\', "/"))
        .to_string_lossy()
        .to_string();

    let file_index = *next_index;
    *next_index += 1;
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    if meta.is_dir() {
        tasks.push(SendTask::Folder {
            file_index,
            dest: dest.clone(),
            modified_ms,
        });
        if let Ok(reader) = std::fs::read_dir(host) {
            let mut children: Vec<_> = reader.flatten().map(|e| e.path()).collect();
            children.sort();
            for child in children {
                collect_send_tasks(&child, dest_root, base, tasks, next_index);
            }
        }
        return;
    }

    let total_size = meta.len();
    let blocks = ((total_size + BLOCK_SIZE - 1) / BLOCK_SIZE).max(1) as u32;
    for index in 0..blocks {
        let offset = index as u64 * BLOCK_SIZE;
        let length = (total_size.saturating_sub(offset)).min(BLOCK_SIZE) as u32;
        tasks.push(SendTask::Block {
            file_index,
            dest: dest.clone(),
            modified_ms,
            total_size,
            index,
            length,
            host_path: host.to_path_buf(),
        });
    }
}

/// 一个通道的发送循环：按分段计划不断领任务，全部发完就写 EOF
#[cfg(feature = "cpui-pilot")]
type SendProgressHook = Option<crate::send_progress::RoundReporter>;
#[cfg(not(feature = "cpui-pilot"))]
type SendProgressHook = ();

/// Original immutable send plan before resume filtering plus the real resume
/// baseline bytes for those original files. Read-only; never publishes.
#[cfg(feature = "cpui-pilot")]
fn send_progress_original_plan(
    tasks: &[SendTask],
    resume: &HashMap<String, Vec<u8>>,
) -> (u64, u64, u64) {
    let mut seen = std::collections::HashSet::new();
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut resumed = 0u64;
    for task in tasks {
        let SendTask::Block {
            file_index,
            dest,
            total_size,
            ..
        } = task
        else {
            continue;
        };
        if !seen.insert(*file_index) {
            continue;
        }
        files = files.saturating_add(1);
        bytes = bytes.saturating_add(*total_size);
        let Some(bits) = resume.get(dest) else {
            continue;
        };
        let total = *total_size;
        let blocks = if total == 0 {
            0
        } else {
            total.div_ceil(BLOCK_SIZE)
        };
        let mut index = 0u64;
        while index < blocks {
            let present = bits
                .get((index / 8) as usize)
                .is_some_and(|byte| (byte & (1u8 << (index % 8))) != 0);
            if present {
                let offset = index.saturating_mul(BLOCK_SIZE);
                let len = total.saturating_sub(offset).min(BLOCK_SIZE);
                resumed = resumed.saturating_add(len);
            }
            index += 1;
        }
    }
    (files, bytes, resumed)
}

fn send_channel(
    mut stream: DataChannel,
    me: usize,
    tasks: Arc<Vec<SendTask>>,
    plan: Arc<Mutex<SendPlan>>,
    sent: Arc<AtomicU64>,
    device: Option<Arc<crate::ratelimit::DeviceLimit>>,
    progress: SendProgressHook,
    activity: Arc<AtomicU64>,
    abort: Arc<AtomicBool>,
) -> io::Result<u64> {
    let mut written = 0u64;
    loop {
        // 暂停：原地等（手上的 1MB 写完后停）；中断/失联：直接退出，对端会看到断线
        while crate::control::paused()
            && !crate::control::cancelled()
            && !abort.load(Ordering::Relaxed)
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if abort.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "peer unreachable"));
        }
        if crate::control::cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled by user",
            ));
        }
        let next = {
            let mut guard = plan.lock().unwrap();
            let taken = guard.take(me);
            // 领完任务就把"谁负责哪一段"发给界面：被切走的段会留下自己的边界
            publish_segments(&guard);
            taken
        };
        let Some(index) = next else { break };
        written += send_task(
            &mut stream,
            &tasks[index],
            &sent,
            me as u8,
            device.as_deref(),
            &progress,
        )?;
        // 每成功发出一块都算真实对端活动（用于传输循环的失联判定）。
        activity.fetch_add(1, Ordering::Relaxed);
    }
    use std::io::Write as _;
    proto::write_i16(&mut stream, transfer::EOF)?;
    stream.flush()?;
    Ok(written)
}

/// 限速值的说法（日志用）：0 写「不限速」，别写成「0 MB/s」—— 那读起来像堵死。
fn limit_text(mb: i32) -> String {
    if mb <= 0 {
        crate::i18n::tr("不限速", "unlimited").to_string()
    } else {
        format!("{mb} MB/s")
    }
}

/// 306：位图第 index 位是否为 1（那块已经在接收端了）
fn resume_has_block(bits: &[u8], index: u32) -> bool {
    let byte = index as usize / 8;
    byte < bits.len() && (bits[byte] & (1u8 << (index % 8))) != 0
}

/// 发一条任务（文件夹 / 一个文件块），返回这一块写了多少字节
fn send_task<W: Write>(
    stream: &mut W,
    task: &SendTask,
    sent: &AtomicU64,
    channel: u8,
    device: Option<&crate::ratelimit::DeviceLimit>,
    progress: &SendProgressHook,
) -> io::Result<u64> {
    match task {
        SendTask::Folder {
            file_index,
            dest,
            modified_ms,
        } => {
            proto::write_i16(stream, transfer::FOLDER)?;
            proto::write_i32(stream, *file_index)?;
            proto::write_utf(stream, dest)?;
            proto::write_i64(stream, *modified_ms)?;
            Ok(0)
        }
        SendTask::Block {
            file_index,
            dest,
            modified_ms,
            total_size,
            index,
            length,
            host_path,
        } => {
            let mut buffer = vec![0u8; *length as usize];
            let mut file = match std::fs::File::open(host_path) {
                Ok(file) => file,
                Err(e) => {
                    log::error(&format!("{}: {}", host_path.display(), e));
                    let _ = proto::write_i16(stream, transfer::END_OF_READ_ERROR);
                    return Err(e);
                }
            };
            // 写端从 `TcpStream` 换成了泛型 `W: Write`：`write_all`/`flush` 由 trait bound
            // 提供，所以这里不再需要 `Write as _`（留着就是一条 unused import 警告）。
            use std::io::{Read as _, Seek as _, SeekFrom};
            if let Err(e) = file.seek(SeekFrom::Start(*index as u64 * BLOCK_SIZE)) {
                let _ = proto::write_i16(stream, transfer::END_OF_READ_ERROR);
                return Err(e);
            }
            if let Err(e) = file.read_exact(&mut buffer) {
                let _ = proto::write_i16(stream, transfer::END_OF_READ_ERROR);
                return Err(e);
            }

            proto::write_i16(stream, transfer::FILE)?;
            proto::write_i32(stream, *file_index)?;
            proto::write_utf(stream, dest)?;
            proto::write_i64(stream, *modified_ms)?;
            proto::write_i64(stream, *total_size as i64)?;
            proto::write_i32(stream, *index as i32)?;
            proto::write_i32(stream, *length as i32)?;
            // 303：块校验和（CRC32），手机端写盘前校验这一块的数据
            proto::write_i32(stream, crc32fast::hash(&buffer) as i32)?;
            stream.write_all(&buffer)?;
            stream.flush()?;
            // Per-round CPUI telemetry: only real payload bytes that were just
            // written and flushed to the local socket count. Never folders,
            // planned bytes, phone-disk receipts or success.
            #[cfg(feature = "cpui-pilot")]
            if let Some(reporter) = progress.as_ref() {
                reporter.record_written(channel, dest, *total_size, u64::from(*length));
            }
            #[cfg(not(feature = "cpui-pilot"))]
            let _ = progress;
            // 发送方向同样要喂看门狗：LAST_FRAME 只在控制通道有帧时才刷新，而
            // 限速 10MB/s 推 100MB 要整整 10 秒，控制通道一个帧都没有，
            // 于是每推一个大文件就误报一行「会话疑似卡住：已经 10.x 秒没有任何新帧」
            // （2026-12-04 真机：10.0s 推完 100.0 MB，紧接着就是这条误报）。
            // 接收方向在 TransferReader::read 里喂的是同一处，两边对称。
            crate::progress::frame();

            sent.fetch_add(*length as u64, Ordering::Relaxed);
            crate::receiver::PROGRESS.mark_sent(channel, dest, *index, *total_size, *length as u64);
            // 307：限速。每一块写完之后才睡（和手机端 SendFileCall 里那次调用对称）。
            //
            // 放在 mark_sent **之后**：这一块确实已经出去了，进度就该认它；
            // 放到前面会让「进度」比实际发送慢一拍，限速时那点延迟肉眼可见。
            //
            // 多通道共享同一个全局账本，所以 N 条通道并发跑出来的是**总**速率 = 上限，
            // 不是每条各一份（后者实测限 1MB/s 能跑到 ~60MB/s）。
            crate::ratelimit::throttle_dual(device, *length as usize);
            Ok(*length as u64)
        }
    }
}

/// 进度条上的一段（GUI 用）：一段 = 计划里一条通道负责的连续任务区间
#[derive(Clone, Copy, Default, Debug)]
pub struct SendSegView {
    /// 这一段的任务数（决定宽度）
    pub span: u32,
    /// 这一段已完成比例 0..1
    pub filled: f32,
}

static SEND_SEGS: OnceLock<Mutex<Vec<SendSegView>>> = OnceLock::new();

fn send_seg_cache() -> &'static Mutex<Vec<SendSegView>> {
    SEND_SEGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 当前这次发送的分段结构（一次「手机来取文件」开始时重置）。
/// 和手机端一样按"哪条通道负责哪一段"画：被切走的段会作为新的段留下，
/// 不会因为数据传完就重新合并回通道数。
pub fn send_segments() -> Vec<SendSegView> {
    send_seg_cache()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn reset_send_segments() {
    if let Ok(mut g) = send_seg_cache().lock() {
        g.clear();
    }
}

/// 把计划里的分段发布给界面；段数过多时退化成一条整进度
fn publish_segments(plan: &SendPlan) {
    let mut view = match send_seg_cache().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    view.clear();
    let mut segs: Vec<(usize, usize, usize)> = plan
        .segments
        .iter()
        .map(|s| (s.start, s.end, s.cursor))
        .collect();
    if segs.is_empty() {
        return;
    }
    segs.sort_by_key(|s| s.0);
    const MAX_SEGMENTS: usize = 32;
    if segs.len() > MAX_SEGMENTS {
        let total: usize = segs.iter().map(|(s, e, _)| e.saturating_sub(*s)).sum();
        let done: usize = segs
            .iter()
            .map(|(s, e, c)| c.saturating_sub(*s).min(e.saturating_sub(*s)))
            .sum();
        let total = total.max(1);
        view.push(SendSegView {
            span: total as u32,
            filled: (done as f32 / total as f32).clamp(0.0, 1.0),
        });
        return;
    }
    for (start, end, cursor) in segs {
        let span = end.saturating_sub(start).max(1);
        let done = cursor.saturating_sub(start).min(span);
        view.push(SendSegView {
            span: span as u32,
            filled: (done as f32 / span as f32).clamp(0.0, 1.0),
        });
    }
}

/// 发送任务的动态分段计划（IDM 式：一段 = 一条通道负责的连续任务区间）
struct Segment {
    #[allow(dead_code)]
    start: usize,
    end: usize,
    cursor: usize,
    owner: Option<usize>,
}

struct SendPlan {
    segments: Vec<Segment>,
}

impl SendPlan {
    /// 初始：把任务表按通道数切成连续区间
    fn new(total: usize, channels: usize) -> Self {
        let mut segments = Vec::new();
        if total > 0 && channels > 0 {
            let per = (total + channels - 1) / channels;
            let mut start = 0;
            let mut owner = 0usize;
            while start < total {
                let end = (start + per).min(total);
                // 初始一段对应一条通道：一开始 N 条连接就是 N 段
                segments.push(Segment {
                    start,
                    end,
                    cursor: start,
                    owner: Some(owner),
                });
                owner += 1;
                start = end;
            }
        }
        SendPlan { segments }
    }

    /// 领一个任务：先自己的段，再没人认领的段，最后把剩余最多的一段切一半抢过来
    fn take(&mut self, me: usize) -> Option<usize> {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.owner == Some(me) && s.cursor < s.end)
        {
            let index = seg.cursor;
            seg.cursor += 1;
            return Some(index);
        }
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.owner.is_none() && s.cursor < s.end)
        {
            seg.owner = Some(me);
            let index = seg.cursor;
            seg.cursor += 1;
            return Some(index);
        }
        let victim = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.end.saturating_sub(s.cursor) > 1)
            .max_by_key(|(_, s)| s.end - s.cursor)
            .map(|(i, _)| i)?;
        let (mid, old_end) = {
            let seg = &mut self.segments[victim];
            let mid = seg.cursor + (seg.end - seg.cursor) / 2;
            let old_end = seg.end;
            seg.end = mid;
            (mid, old_end)
        };
        self.segments.push(Segment {
            start: mid,
            end: old_end,
            cursor: mid + 1,
            owner: Some(me),
        });
        Some(mid)
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[test]
    fn plan_covers_every_task_once_and_splits() {
        let mut plan = SendPlan::new(100, 2);
        let mut seen = vec![false; 100];

        // 通道 0 抢跑，把剩下的段切走一半
        let mut taken = 0;
        for _ in 0..60 {
            if let Some(i) = plan.take(0) {
                assert!(!seen[i]);
                seen[i] = true;
                taken += 1;
            }
        }
        assert_eq!(taken, 60);
        assert!(
            plan.segments.len() > 2,
            "通道 0 抢了别人的段，应该产生新的段"
        );

        // 两条通道交替把剩下的任务领完
        for _ in 0..300 {
            for me in [0usize, 1] {
                if let Some(i) = plan.take(me) {
                    assert!(!seen[i], "同一个任务不能发两次");
                    seen[i] = true;
                }
            }
        }
        assert!(seen.iter().all(|&x| x), "每个任务都必须被发到");
    }
}

#[cfg(test)]
mod bugfix_tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hfx-bugfix-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// BUG-2：传完之后旁边的 `.hfxpart` 必须消失，文件本身不动
    #[test]
    fn clear_resume_journals_removes_sidecar_only() {
        let dir = tmp("clear");
        let file = dir.join("a.bin");
        fs::write(&file, b"hello").unwrap();
        let sidecar = crate::journal::ReceiveJournal::sidecar_path(&file);
        fs::write(&sidecar, b"dummy").unwrap();
        assert!(sidecar.exists());

        clear_resume_journals(&[file.clone()]);

        assert!(!sidecar.exists(), "sidecar must be gone");
        assert!(file.exists(), "the file itself must stay");
    }

    /// 校验不一致：文件和续传记录一起删掉（否则下次传同一个文件还是旧的坏数据）
    #[test]
    fn discard_received_removes_file_and_sidecar() {
        let dir = tmp("discard");
        let file = dir.join("b.bin");
        fs::write(&file, b"broken").unwrap();
        let sidecar = crate::journal::ReceiveJournal::sidecar_path(&file);
        fs::write(&sidecar, b"dummy").unwrap();

        discard_received(&[file.clone()]);

        assert!(!file.exists(), "the mismatched file must be removed");
        assert!(!sidecar.exists(), "its sidecar must be removed too");
    }

    /// 删一个本来就不存在的文件不许 panic（收尾路径上会碰到）
    #[test]
    fn discard_received_tolerates_missing_file() {
        let dir = tmp("missing");
        let file = dir.join("c.bin");
        discard_received(&[file.clone()]);
        assert!(!file.exists());
    }

    /// 没有续传记录的普通文件：两个函数都得当作没事发生
    #[test]
    fn both_helpers_are_noops_without_sidecar() {
        let dir = tmp("noop");
        let file = dir.join("d.bin");
        fs::write(&file, b"x").unwrap();
        clear_resume_journals(&[file.clone()]);
        assert!(file.exists());
        discard_received(&[file.clone()]);
        assert!(!file.exists());
    }
}

#[cfg(test)]
mod control_stream_fixture {
    //! 控制通道字节流的整条基线（不只是握手那几帧）。
    //!
    //! 为什么要有它：记录层包装（CtlReader/CtlWriter）会改动控制通道的**每一条**读写路径。
    //! 开关关着时它们必须是纯转发 —— 这一条不能靠读代码时觉得「应该没变」，只能靠
    //! 「录一次、之后逐字节比」。`testdata/control-stream-baseline.hex` 是**本版**
    //! （319）行为下录下来的那一份，改任何一处字节它都会红。
    //!
    //! 与 3.7.1 的关系（3.7.1 那份基线已经随版本号升级作废）：版本号 309 → 319 是
    //! 一次**必然改字节**的改动，所以新保证不是「与 3.7.1 逐字节一致」，而是
    //! **「配对关闭时，与同为 319 的对端字节一致；结构与 3.7.1 完全相同，
    //! 只有版本字段从 309 变成 319」**。这份基线逐字节钉住了后半句：新旧两串只差
    //! 版本那 4 个字节（`00 00 01 35` → `00 00 01 3f`），其余 31 个字节一字不差。
    //!
    //! 录制范围：首帧 → 版本 → 限速 → 网卡清单 → 通道握手 → 块大小 → 文件系统 id，
    //! 即 Session::connect 里电脑在控制通道上写出去的全部字节。

    use super::*;
    use std::net::TcpListener;
    use std::thread;

    /// 限速是**全局**量，这些用例会读它，所以要跟别的用例串行。
    fn rate_serial() -> std::sync::MutexGuard<'static, ()> {
        crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 边读边抄：mock 手机能拿到的只有它读到的，抄下来的才是电脑真写出去的字节。
    ///
    /// 不能「用 proto::read_* 读完再按格式拼回去」—— 那样拼的是我以为它写了什么。
    struct Recorder<'a, R: Read> {
        inner: R,
        log: &'a mut Vec<u8>,
    }

    impl<R: Read> Read for Recorder<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.log.extend_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    /// 跑一次完整的明文会话，返回电脑在控制通道上写出的全部字节。
    fn record_plain_session() -> Vec<u8> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let phone = thread::spawn(move || {
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut log: Vec<u8> = Vec::new();
            {
                let mut cr = Recorder {
                    inner: &control,
                    log: &mut log,
                };
                let mut cw: &TcpStream = &control;
                let mut header = [0u8; 4];
                cr.read_exact(&mut header).unwrap();
                let _version = proto::read_i32(&mut cr).unwrap();
                proto::write_bool(&mut cw, true).unwrap();
                let pc_limit = proto::read_i32(&mut cr).unwrap();
                let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
                proto::write_i32(&mut cw, shared).unwrap();
                // 一条网卡，指向本机 —— 电脑随后会在同一个端口上开传输通道。
                proto::write_i32(&mut cw, 1).unwrap();
                proto::write_utf(&mut cw, "USB_ADB").unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();

                // 通道握手走的是**控制通道**（电脑写「连上了 + 通道名」，我们回 true），
                // 传输通道自己上面这一轮一个字节都没有。写错地方的话，电脑会一直等
                // 控制通道上那个 bool，最后以连接超时收场。
                let _transfer = listener.accept().unwrap();
                assert!(proto::read_bool(&mut cr).unwrap());
                assert!(!proto::read_utf(&mut cr).unwrap().is_empty());
                proto::write_bool(&mut cw, true).unwrap();

                // 回到控制通道：块大小 / 文件系统 id / 接收目录。
                proto::write_i32(&mut cw, 512).unwrap();
                assert!(proto::read_bool(&mut cr).unwrap());
                proto::write_bool(&mut cw, true).unwrap();
                let _fs = proto::read_i32(&mut cr).unwrap();
                let _home = proto::read_utf(&mut cr).unwrap();
            }
            log
        });

        // 固定目录名（不带 pid）：接收目录会出现在控制通道的最后一帧里，
        // 带 pid 的话每次运行的基线都不一样，这份基线就没法比了。
        let dir = std::env::temp_dir().join("hfx-control-stream-fixture");
        let _ = std::fs::create_dir_all(&dir);
        let home = util::normalize_dir(&dir).to_string_lossy().to_string();
        // 「8 秒内别重试这个地址」的缓存是**全局**的：别的用例刚连失败过，就会留下
        // 127.0.0.1 的记号，这条通道会被直接跳过，然后本用例以「没有传输通道」的形式
        // 偶发变红 —— 那跟基线一个字节都没关系。基线用例只要结果确定，所以先清掉。
        unreachable_channels().lock().unwrap().clear();
        let session = Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 1);
        assert!(
            session.is_ok(),
            "明文会话没跑通，录制无意义：{:?}",
            session.err()
        );
        let bytes = phone.join().unwrap();

        // 最后一帧是「接收目录」，里面带着本机的临时路径（机器不同、用户名不同）。
        // 把它换成固定记号，基线才能跨机器比 —— 前面的字节一个都不许变。
        let mut home_frame = Vec::new();
        proto::write_utf(&mut home_frame, &home).unwrap();
        let mut out = bytes;
        if out.ends_with(&home_frame) {
            out.truncate(out.len() - home_frame.len());
            out.extend_from_slice(b"<HOME>");
        }
        out
    }

    fn to_hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 3);
        for (i, b) in bytes.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&format!("{:02x}", b));
        }
        out
    }

    fn baseline_path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join("control-stream-baseline.hex")
    }

    #[test]
    fn control_stream_matches_recorded_baseline() {
        let _serial = rate_serial();
        // 记录层包装与 PAIR 接线都挂在这个开关后面；关着时必须是纯转发。
        // 这里显式写成 false（而不是"指望默认值"）：这条用例守的就是「关着 = 只多了版本字段」。
        crate::pairing::set_enabled(false);
        crate::ratelimit::set_configured_mb(0);
        let actual = to_hex(&record_plain_session());

        // 录制模式：改动前后各生成一份、人工 diff（正常跑测试时不设这个变量）。
        if let Ok(path) = std::env::var("HFX_FIXTURE_OUT") {
            std::fs::write(&path, &actual).unwrap();
            eprintln!("已写出 {} 个十六进制字符到 {}", actual.len(), path);
            return;
        }

        let path = baseline_path();
        let expected = match std::fs::read_to_string(&path) {
            Ok(text) => text.trim().to_string(),
            Err(_) => panic!("缺基线文件 {}：先设 HFX_FIXTURE_OUT 录一份", path.display()),
        };
        assert_eq!(actual, expected, "控制通道的字节流变了（左=实际，右=基线）");
    }
}

#[cfg(test)]
mod secure_session_e2e {
    //! 端到端：**配对开启 → `Session::connect` 全程加密**。
    //!
    //! 记录层自己的单测只能证明「记录层是对的」，证明不了「`Session` 真的用了它」。
    //! 这里拿一个真的 TCP 假手机走完整 PAIR 握手，然后交替验证两个方向：
    //!   1. 手机侧**按记录层解密**电脑写出的每一个字节 —— 少包一帧、或某处仍写明文，
    //!      这一侧当场解不开；
    //!   2. 手机按记录层加密回去的帧，电脑必须解对（否则连接根本走不完，`connect` 会报错）；
    //!   3. 传输通道上冒出来的第一个东西必须是 33 字节 HFXT 报头，且 `kcommit` 由**这一轮**
    //!      握手的 prk 派生 —— 这条把「通道密钥」和「会话密钥」钉死在一起；
    //!   4. 原始字节流里不许出现明文通道名/接收目录（只做第 1 条的实现里，
    //!      「先写一遍明文再写一遍密文」也能过，所以必须有这一条）。
    //!
    //! 打开方式走的是**生产路径**：`pairing::enabled()` 开关 + `wire::pairing_dir()` 里的
    //! 身份/信任表。测试不另开一条数据目录（那是 `pc_pair` 的做法，本分支不采用）。

    use super::*;
    use ring::rand::SystemRandom;
    use std::net::TcpListener;
    use std::thread;

    use crate::pairing::bind::{BindHeader, BIND_LEN};
    use crate::pairing::channel::channel_record_keys;
    use crate::pairing::identity::Identity;
    use crate::pairing::kdf;
    use crate::pairing::record::{RecordKey, RecordReader, RecordWriter};
    use crate::pairing::trust::TrustStore;
    use crate::pairing::wire::{self, TRUST_FILE};
    use crate::pairing::{ecdh, message};

    /// 控制通道的记录层 cid（和 `session` 里那个常量必须一致，这里独立写一遍当作对照）。
    const CONTROL_CID: u8 = 0xFF;

    /// 限速是**全局**量，这些用例会读它，所以要跟别的用例串行。
    fn rate_serial() -> std::sync::MutexGuard<'static, ()> {
        crate::ratelimit::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 边读边抄：只有抄下来的才是电脑**真写出去**的字节（不是「我以为它写了什么」）。
    struct Tee<R: Read> {
        inner: R,
        log: Vec<u8>,
    }

    impl<R: Read> Read for Tee<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.log.extend_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    /// 把配对开关打开，**作用域结束（含 panic）就还原**。
    ///
    /// 为什么必须 RAII：写成「用例末尾再 set false」的话，中途 panic 那行永远执行不到，
    /// 而开关是线程局部的、会跟着线程活到下一个用例（libtest 复用线程）——
    /// 下一个用例就带着「配对开着」跑，红得跟它测的东西毫无关系。
    struct PairingOn;

    impl PairingOn {
        fn new() -> PairingOn {
            // 前提断言：进来的时候必须是关的。既防上一轮的残留，也防有人把
            // `set_enabled_for_test` 当成「模拟配置」在别处乱调。
            assert!(
                !crate::pairing::enabled(),
                "进用例时配对开关就是开着的：有别的用例没还原"
            );
            // 只打开协议层是不够的：`gate()` 现在只认**用户显式要求过**的配对
            //（`--pair` / 界面「配对手机…」/ `secure_pairing=1`），免得配完一台就把
            // 没接配对协议的老设备一起拉黑。用例要模拟的是「用户点了配对手机」，
            // 所以两个开关都得开，少一个就走回 3.7.x 的明文老路。
            crate::pairing::wire::request_user_pairing();
            crate::pairing::set_enabled_for_test(true);
            PairingOn
        }
    }

    impl Drop for PairingOn {
        fn drop(&mut self) {
            crate::pairing::set_enabled_for_test(false);
            // `PAIRING_REQUESTED` 是**进程级**的（不像 `enabled()` 是线程局部），
            // 漏还原就会让后面并行跑的用例凭空进入配对模式。这些用例都持有
            // `TEST_SERIAL`，所以「还原」和「下一家用例进来」之间没有缝隙。
            crate::pairing::wire::reset_user_pairing_for_test();
        }
    }

    /// 所有通道的报头必须在**任何一条控制回执之前**全部发出。
    ///
    /// 真机现场（本轮最后一个卡点）：电脑串行拨号 —— 连 0 → 报头 0 → 控制帧 0 → 等回执 →
    /// 才连 1；平板按 cid 顺序等，读到第 i 个 name 就用 1.5 秒预算等第 i 条 socket。
    /// 两个节奏互相依赖：平板等不到第 i 条，恰恰因为电脑要等第 i 条的失败才去连第 i+1 条。
    /// 结果 cid=0 的报头比平板超时晚到 24 毫秒，被它当成「留给后面」的，而后面再也不会回到 cid=0。
    ///
    /// 这条用例把「串行」钉成红色：假手机先 accept 两条传输连接、**把两条 33 字节报头都读掉**，
    /// 之后才去应答第一帧控制回执。串行实现下电脑在等回执、假手机在 accept 第二条 ——
    /// 谁都不动，电脑那边超时报错，用例红。
    #[test]
    fn every_channel_header_goes_out_before_the_first_reply() {
        let _serial = rate_serial();
        crate::ratelimit::set_configured_mb(0);

        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let rng = SystemRandom::new();
        let (phone_identity, _pkcs8) = Identity::generate(&rng).unwrap();
        {
            let mut store = TrustStore::empty().with_path(dir.join(TRUST_FILE));
            store.add(*phone_identity.fingerprint(), "Pixel-319", 1_700_000_000);
            store.save().unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();

            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut sock).unwrap(), 319);
            proto::write_bool(&mut sock, true).unwrap();

            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!("手机侧收到的第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
            };
            let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Pixel-319".to_string(),
                err: message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
            let keys = kdf::derive(&z, &transcript).unwrap();
            let sig = phone_identity.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &message::Confirm {
                    sig,
                    err: message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            match message::read_message(&mut sock).unwrap() {
                message::Incoming::Confirm(_) => {}
                other => panic!("手机侧应当收到电脑的 CONFIRM，实际 {}", other.kind()),
            }

            let read_key = RecordKey::new(&keys.c2s, keys.nprefix_c2s, CONTROL_CID, 0).unwrap();
            let write_key = RecordKey::new(&keys.s2c, keys.nprefix_s2c, CONTROL_CID, 1).unwrap();
            let mut cr = RecordReader::new(sock.try_clone().unwrap(), read_key);
            let mut cw = RecordWriter::new(sock.try_clone().unwrap(), write_key);

            let pc_limit = proto::read_i32(&mut cr).expect("限速那一帧必须是记录");
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            cw.flush().unwrap();

            // 两张网卡，都是回环：目标端口 = local_port，两条都会连到这一个 listener。
            proto::write_i32(&mut cw, 2).unwrap();
            let names = ["lo0", "lo0#2"];
            for name in names {
                proto::write_utf(&mut cw, name).unwrap();
                proto::write_u8(&mut cw, 4).unwrap();
                cw.write_all(&[127, 0, 0, 1]).unwrap();
                proto::write_u8(&mut cw, 0).unwrap();
            }
            cw.flush().unwrap();

            // ★ 判据：两条传输连接的报头必须**都在**这里读得到，而且顺序上早于任何控制回执。
            let mut cids = Vec::new();
            for _ in 0..2 {
                let (transfer, _) = listener.accept().unwrap();
                transfer
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut raw = [0u8; BIND_LEN];
                (&transfer).read_exact(&mut raw).expect(
                    "两条通道的报头必须在任何控制回执之前全部发出：读不到说明电脑还是一条一条来",
                );
                cids.push(BindHeader::decode(&raw).unwrap().cid);
            }
            cids.sort_unstable();
            assert_eq!(
                cids,
                vec![0u8, 1u8],
                "两条通道的 cid 必须是清单里的下标 0 和 1"
            );

            // 报头都到齐了，现在才轮到控制通道那两帧往返（顺序仍按清单）。
            for name in names {
                assert!(
                    proto::read_bool(&mut cr).unwrap(),
                    "电脑应当说「通道连上了」"
                );
                assert_eq!(proto::read_utf(&mut cr).unwrap(), name);
                proto::write_bool(&mut cw, true).unwrap();
                cw.flush().unwrap();
            }

            proto::write_i32(&mut cw, 512).unwrap();
            cw.flush().unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            cw.flush().unwrap();
            let _fs = proto::read_i32(&mut cr).unwrap();
            let seen_home = proto::read_utf(&mut cr).unwrap();
            (cids.len(), seen_home)
        });

        let home_dir = std::env::temp_dir().join("hfx-parallel-header-e2e");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        unreachable_channels().lock().unwrap().clear();
        let session = {
            let _pairing_on = PairingOn::new();
            Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 2)
        };
        let (header_count, seen_home) = phone.join().unwrap();
        assert_eq!(header_count, 2, "两条通道的报头都得出去");
        assert_eq!(seen_home, home, "握手后面的帧没乱");
        assert!(session.is_ok(), "两条通道都该建起来：{:?}", session.err());
    }

    #[test]
    fn pairing_on_makes_the_whole_session_encrypted() {
        let _serial = rate_serial();
        crate::ratelimit::set_configured_mb(0);

        // ---- 电脑侧：身份密钥与信任表就放在生产路径用的目录里 ----
        //
        // 已配对的设备走 `ConnectOnly`（2s 级、不弹 6 位码），所以要把手机的公钥指纹
        // 先写进信任表 —— 这也正好把「信任表读得到」这件事一起验了。
        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let rng = SystemRandom::new();
        let (phone_identity, _pkcs8) = Identity::generate(&rng).unwrap();
        {
            let mut store = TrustStore::empty().with_path(dir.join(TRUST_FILE));
            store.add(*phone_identity.fingerprint(), "Pixel-319", 1_700_000_000);
            store.save().unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (control, _) = listener.accept().unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            control
                .set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut sock = control;

            // ---- 明文段：HFXC + 版本，回一个 bool ----
            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(
                proto::read_i32(&mut sock).unwrap(),
                319,
                "电脑必须报 319，配对门禁才可能打开（这是本用例的前提）"
            );
            proto::write_bool(&mut sock, true).unwrap();

            // ---- PAIR：手机侧握手（附录 B 的流程）----
            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!("手机侧收到的第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
            };
            let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Pixel-319".to_string(),
                err: message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
            let keys = kdf::derive(&z, &transcript).unwrap();
            let sig = phone_identity.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &message::Confirm {
                    sig,
                    err: message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            match message::read_message(&mut sock).unwrap() {
                message::Incoming::Confirm(_) => {}
                other => panic!("手机侧应当收到电脑的 CONFIRM，实际 {}", other.kind()),
            }

            // ---- 从这一行起，控制通道上的每个字节都必须是记录 ----
            let read_key = RecordKey::new(&keys.c2s, keys.nprefix_c2s, CONTROL_CID, 0).unwrap();
            let write_key = RecordKey::new(&keys.s2c, keys.nprefix_s2c, CONTROL_CID, 1).unwrap();
            let mut cr = RecordReader::new(
                Tee {
                    inner: sock.try_clone().unwrap(),
                    log: Vec::new(),
                },
                read_key,
            );
            let mut cw = RecordWriter::new(sock.try_clone().unwrap(), write_key);

            // 限速协商
            let pc_limit = proto::read_i32(&mut cr).expect("限速那一帧必须是记录");
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();
            cw.flush().unwrap();

            // 网卡清单
            proto::write_i32(&mut cw, 1).unwrap();
            proto::write_utf(&mut cw, "USB_ADB").unwrap();
            proto::write_u8(&mut cw, 4).unwrap();
            cw.write_all(&[127, 0, 0, 1]).unwrap();
            proto::write_u8(&mut cw, 0).unwrap();
            cw.flush().unwrap();

            // 传输通道：电脑**一连上**就必须把 33 字节 HFXT 报头写出来。
            //
            // ★ 这里的顺序是**考出来的**：平板在 accept 的那一刻就 classify()，绑定期望下
            //   只给 ~100ms 的首字节窗口。所以先在传输 socket 上等报头，**之后**才去应答
            //   控制通道那次 bool/name 往返。要是电脑改回「先握手、再发报头」，它就在等
            //   accepted、这边在等报头 —— 5 秒超时，用例红（真机上是「4 条通道全被拒」）。
            let (transfer, _) = listener.accept().unwrap();
            transfer
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bind_raw = [0u8; BIND_LEN];
            let header_t0 = Instant::now();
            {
                let mut t: &TcpStream = &transfer;
                t.read_exact(&mut bind_raw).expect(
                    "传输通道的第一个东西必须是 HFXT 报头（明文）；读不到说明报头在等控制通道往返",
                );
            }
            let header_delay = header_t0.elapsed();
            assert!(
                header_delay < Duration::from_millis(500),
                "HFXT 报头来得太晚（{:?}）：平板的首字节窗口只有 ~100ms，晚了就被判成静默通道",
                header_delay
            );
            let bind = BindHeader::decode(&bind_raw).unwrap();

            // 报头已经在路上，现在才轮到控制通道那次「通道连上了吗」的往返。
            assert!(
                proto::read_bool(&mut cr).unwrap(),
                "电脑应当说「通道连上了」"
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), "USB_ADB");
            proto::write_bool(&mut cw, true).unwrap();
            cw.flush().unwrap();

            proto::write_i32(&mut cw, 512).unwrap();
            cw.flush().unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            cw.flush().unwrap();
            let _fs = proto::read_i32(&mut cr).unwrap();
            let seen_home = proto::read_utf(&mut cr).unwrap();

            // 加密控制通道上的**暂停同步往返**：手机发 PAUSE_STATE，电脑必须回 PAUSE_REPLY。
            //
            // 真机上「前 11 次都回了、第 12 次之后两边全静默」正是这条不变式被破坏的样子
            // （平板 `exchangePause` 是同步读回帧的，少一帧它就永远等下去）。
            // 所以这里把它钉死：读了载荷就必须回帧，一条分支都不许漏。
            proto::write_i16(&mut cw, crate::proto::controller::PAUSE_STATE).unwrap();
            proto::write_bool(&mut cw, true).unwrap();
            cw.flush().unwrap();
            assert_eq!(
                proto::read_i16(&mut cr).expect("电脑必须回 PAUSE_REPLY：少一帧平板就永远等下去"),
                crate::proto::controller::PAUSE_REPLY,
                "PAUSE_STATE 的回帧 opcode 必须是 PAUSE_REPLY"
            );
            let pc_paused = proto::read_bool(&mut cr).expect("PAUSE_REPLY 后面跟着电脑的暂停状态");
            (
                cr.into_inner().log,
                bind,
                keys,
                seen_home,
                pc_limit,
                shared,
                pc_paused,
            )
        });

        // ---- 电脑侧：走生产路径（`enabled()` + `pairing_dir()`）----
        //
        // 线程局部打开，只影响本测试线程：`cargo test` 是并行的，全局打开会让
        // 同时跑的其它会话用例看到「配对开着」而随机变红（见 `set_enabled_for_test`）。
        let home_dir = std::env::temp_dir().join("hfx-secure-session-e2e");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        // 「8 秒内别重试这个地址」的缓存是全局的，先清掉，否则这条通道可能被跳过。
        unreachable_channels().lock().unwrap().clear();
        // 开关只在这个块里开着：`connect` 走完，所有「要不要加密」的判断都已经落定。
        let session = {
            let _pairing_on = PairingOn::new();
            Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 1)
        };
        // 还原之后再读一次：这个线程回到「关」，而且**全局量一点没动**
        //（`set_enabled_for_test` 只写线程局部；写了全局就会污染并行用例）。
        assert!(
            !crate::pairing::enabled(),
            "配对开关没还原：同一线程上后续用例会带着「开着」跑"
        );
        assert!(
            !crate::pairing::global_enabled_for_test(),
            "单测开关改到了全局量 —— 并行用例会被污染"
        );

        // 手机发了一帧 PAUSE_STATE，电脑必须当场回 PAUSE_REPLY（走的就是生产路径）。
        let mut session = session.expect("加密会话没跑通（配对开着时 connect 必须成功）");
        // 观测入口有全局仲裁状态：先清回初始一致态，避免别的用例留下半截确认候选。
        crate::control::reset();
        session
            .handle_pause_state()
            .expect("PAUSE_STATE 必须得到应答（读了载荷却不回帧，平板就永远等下去）");
        // 新仲裁下第一拍手机暂停只是候选（不立即改 P/C），无论是否应用，跑完 reset
        // 清掉观测镜像/候选/计时，别把半截确认状态带到别的用例。
        crate::control::reset();

        let (raw, bind, keys, seen_home, pc_limit, shared, pc_paused) = phone.join().unwrap();
        // 回帧里那个 bool 是「电脑自己的暂停态」，它的值取决于全局暂停标志（别的用例也会动），
        // 这里只要求那一帧**确实到了**（手机侧已经把 opcode 验过），值随它去。
        let _ = pc_paused;

        // ① 手机解出来的明文就是电脑写的东西（说明整条流是同一条记录流，没漏帧）
        assert_eq!(seen_home, home, "接收目录这一帧解出来不对");
        assert_eq!(shared, pc_limit, "限速共用值解出来不对");

        // ② 原始字节流里不许出现明文：只做 ① 的话，「先写一遍明文再写一遍密文」也能过
        assert!(
            !raw.windows(b"USB_ADB".len()).any(|w| w == b"USB_ADB"),
            "控制通道上出现了明文通道名 —— 记录层漏了这一帧"
        );
        assert!(
            !raw.windows(home.len()).any(|w| w == home.as_bytes()),
            "控制通道上出现了明文接收目录 —— 记录层漏了这一帧"
        );

        // ③ 传输通道：HFXT 报头 + 由**这一轮**握手的 prk 派生的 kcommit
        assert_eq!(
            bind.cid, 0,
            "cid 必须是网卡清单下标（0），不是 transfers 里的位置"
        );
        assert_eq!(
            bind.kcommit,
            kdf::kcommit(&keys.prk, 0, b"USB_ADB").unwrap(),
            "kcommit 与握手 prk 对不上：传输通道用的不是这一轮会话的密钥"
        );
        assert!(bind.conn_seq >= 1, "conn_seq 从 1 起严格递增，0 是非法值");
        assert_ne!(bind.csalt, [0u8; 16], "csalt 不能全 0（每条连接一个新盐）");
        // 通道密钥真能派生出来（手机侧解得了这条通道的记录）；这条通道本轮没有数据，
        // 所以只断言派生成功，不造流量。
        let _ = channel_record_keys(
            &keys.prk,
            0,
            b"USB_ADB",
            &bind.csalt,
            keys.nprefix_c2s,
            keys.nprefix_s2c,
            bind.conn_seq,
        )
        .unwrap();
    }

    /// 首次配对：电脑必须在「等用户比对」的那段时间里把 6 位数交出来。
    ///
    /// 这条用例专门盯一个真实缺口：以前电脑侧从头到尾没有那 6 个数字
    /// （`Established::summary()` 只有「已配对（指纹 …）」，而且是握手**成功之后**才打），
    /// 于是手机上显示了、电脑上什么都没有 ——「两边对着看」退化成「只看一边」，
    /// SAS 防中间人的意义直接归零。
    ///
    /// 「在等待期间」怎么验：假手机在**收到电脑交出的配对码之后**才发自己的 CONFIRM。
    /// 顺序反了、或者压根没交出来，`recv_timeout` 直接超时，用例红。
    #[test]
    fn first_pairing_reports_the_six_digit_code_before_confirm() {
        let _serial = rate_serial();

        // 空信任表 = 首次配对（65s 那一档，Mode 必须是 RequestPairing）。
        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let trust_path = dir.join(TRUST_FILE);
        let _ = std::fs::remove_file(&trust_path);
        TrustStore::empty()
            .with_path(trust_path.clone())
            .save()
            .unwrap();

        let rng = SystemRandom::new();
        let (phone_identity, _pkcs8) = Identity::generate(&rng).unwrap();
        let phone_fingerprint = *phone_identity.fingerprint();

        // 电脑交出来的码：>0 条就说明回调真的走了，值是几由下面的断言管。
        let reported: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_tx = Arc::new(Mutex::new(go_tx));

        /// 用例结束（含 panic）就注销出口，别把回调留给同一线程上的后续用例。
        struct SasHook;
        impl Drop for SasHook {
            fn drop(&mut self) {
                wire::set_sas_reporter(None);
            }
        }
        let hook = {
            let reported = reported.clone();
            let go_tx = go_tx.clone();
            wire::set_sas_reporter(Some(Arc::new(move |_device: &str, code: &str| {
                reported.lock().unwrap().push(code.to_string());
                let _ = go_tx.lock().unwrap().send(());
            })));
            SasHook
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();

            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(proto::read_i32(&mut sock).unwrap(), 319);
            proto::write_bool(&mut sock, true).unwrap();

            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!("手机侧收到的第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
            };
            let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Pixel-319".to_string(),
                err: message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
            let keys = kdf::derive(&z, &transcript).unwrap();

            // ★ 这里就是「用户比对」那 65 秒：手机已经显示了码，电脑也必须在同一时刻显示。
            go_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("电脑没有把配对码交出来（密码只显示在手机上 = SAS 失效）");

            let sig = phone_identity.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &message::Confirm {
                    sig,
                    err: message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            match message::read_message(&mut sock).unwrap() {
                message::Incoming::Confirm(_) => {}
                other => panic!("手机侧应当收到电脑的 CONFIRM，实际 {}", other.kind()),
            }
            // 握手两侧都完成了。关掉连接让 connect 立刻收场：这条用例只关心
            // 配对码与信任表，不关心后面的传输通道。
            let _ = sock.shutdown(std::net::Shutdown::Both);
            keys.sas_code
        });

        let home_dir = std::env::temp_dir().join("hfx-first-pairing-e2e");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        let session = {
            let _pairing_on = PairingOn::new();
            // 一次性开关（用完即清）：必须紧挨着 connect 之前设置。
            wire::request_pairing();
            Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 0)
        };
        let phone_sas = phone.join().unwrap();
        drop(hook);

        let codes = reported.lock().unwrap().clone();
        assert_eq!(
            codes.len(),
            1,
            "首次配对必须正好交出来一次配对码，实际 {:?}",
            codes
        );
        assert_eq!(codes[0].len(), 6, "配对码必须是 6 位：{:?}", codes[0]);
        assert_eq!(
            codes[0], phone_sas,
            "电脑显示的码与手机算出来的不一致 —— 那 SAS 就白做了"
        );

        // 首次配对的副作用：信任表里必须留下这台手机。
        let store = TrustStore::load(&trust_path);
        assert!(
            store.is_trusted(&phone_fingerprint),
            "首次配对成功之后信任表里没有这台手机"
        );

        // 手机在握手之后立刻关了连接，所以 connect 必然报错；但**不能是配对错误**。
        if let Err(err) = session {
            assert_ne!(
                err.kind(),
                io::ErrorKind::PermissionDenied,
                "配对本身被拒了（{:?}），不是握手之后的断开",
                err
            );
        }
    }

    /// 叫停的这台设备，**对端一个字节都收不到** —— 连版本帧都不许发。
    ///
    /// 为什么要在会话层再考一条（wire 里已经有一条"不再算码"的）：真机 2026-11-29 09:01
    /// 的原始记录是「取消后 10 秒里 `配对码` 0 条」，但每次重连仍然先把 HFXC + 版本两帧
    /// 写出去，对端每次都要走一遍"来了连接"的流程（手机侧限流计数在涨）。所以判停必须抢在
    /// 写第一个字节之前 —— 这条用例的判据就是**手机侧读到了几个字节**：只能是 0。
    #[test]
    fn stopped_device_gets_zero_bytes_before_the_version_exchange() {
        let _serial = rate_serial();
        let _pairing_on = PairingOn::new();

        // 手机侧先监听并拿到端口：叫停表按**对端地址**记，测试得先知道这个地址。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let device = format!("127.0.0.1:{}", port);
        let phone = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(1500)));
            let mut buf = [0u8; 64];
            sock.read(&mut buf).unwrap_or(0)
        });

        crate::pairing::wire::note_pairing_stopped_for_test(
            &device,
            "已取消配对：这台设备等用户点「配对手机…」",
        );
        let home_dir = std::env::temp_dir().join("hfx-stopped-zero-bytes");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        // Session 没有 Debug，不能 unwrap_err()；这里只关心它是不是被拒了。
        let err = match Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 0)
        {
            Ok(_) => panic!("这台设备已经被叫停，不该连上"),
            Err(e) => e,
        };
        let received = phone.join().unwrap();
        crate::pairing::wire::clear_pairing_stopped();

        assert_eq!(
            received, 0,
            "叫停之后对端必须一个字节都收不到（版本帧也不行），实际收到 {} 字节",
            received
        );
        assert_eq!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "叫停要按「不会自动重试」那一类报错：{:?}",
            err
        );
        assert!(
            err.to_string().contains("已取消配对"),
            "必须原样返回用户当时看到的那句话：{:?}",
            err
        );
    }

    /// `--pair` 必须跨「重试」粘住：连续两次连接、两台**都不在信任表里**的手机，
    /// 两次都必须进配对模式并各交出一个码。
    ///
    /// 为什么第二次要换一台手机：第一次配对成功会把 A 写进信任表，拿 A 再连一次走的是
    /// 「已配对重连」，本来就没有码可比 —— 那样即使开关是一次性的也照样绿。用新手机 B 才能
    /// 把「第二次还是不是 RequestPairing」考出来：一次性开关下 B 会被 UnknownDevice 拒掉。
    #[test]
    fn pairing_mode_stays_on_across_retries() {
        let _serial = rate_serial();

        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let trust_path = dir.join(TRUST_FILE);
        let _ = std::fs::remove_file(&trust_path);
        TrustStore::empty().with_path(trust_path).save().unwrap();

        let reported: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        struct Hooks;
        impl Drop for Hooks {
            fn drop(&mut self) {
                wire::set_sas_reporter(None);
                wire::set_pairing_mode(false);
            }
        }
        let hooks = {
            let reported = reported.clone();
            wire::set_sas_reporter(Some(Arc::new(move |_device: &str, code: &str| {
                reported.lock().unwrap().push(code.to_string());
            })));
            wire::set_pairing_mode(true);
            Hooks
        };

        let home_dir = std::env::temp_dir().join("hfx-pair-retry-e2e");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();

        let mut phone_codes: Vec<String> = Vec::new();
        for attempt in 0..2 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let rng = SystemRandom::new();
            let (phone_identity, _pkcs8) = Identity::generate(&rng).unwrap();
            let phone = thread::spawn(move || {
                let rng = SystemRandom::new();
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap();
                sock.set_write_timeout(Some(Duration::from_secs(20)))
                    .unwrap();

                let mut header = [0u8; 4];
                sock.read_exact(&mut header).unwrap();
                assert_eq!(proto::read_i32(&mut sock).unwrap(), 319);
                proto::write_bool(&mut sock, true).unwrap();

                let hello = match message::read_message(&mut sock).unwrap() {
                    message::Incoming::Hello(raw) => raw,
                    other => panic!("第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
                };
                let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
                let reply = message::Reply {
                    flags: 0,
                    eph_pub: eph_public,
                    stat_pub: *phone_identity.public(),
                    nonce: [0x5a; message::NONCE_LEN],
                    name: "Pixel-319".to_string(),
                    err: message::ERR_NONE,
                };
                sock.write_all(&reply.encode().unwrap()).unwrap();
                let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
                let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
                let keys = kdf::derive(&z, &transcript).unwrap();
                let sig = phone_identity.sign(&transcript, &rng).unwrap();
                sock.write_all(
                    &message::Confirm {
                        sig,
                        err: message::ERR_NONE,
                    }
                    .encode()
                    .unwrap(),
                )
                .unwrap();
                match message::read_message(&mut sock).unwrap() {
                    message::Incoming::Confirm(_) => {}
                    other => panic!("应当收到电脑的 CONFIRM，实际 {}", other.kind()),
                }
                let _ = sock.shutdown(std::net::Shutdown::Both);
                keys.sas_code
            });

            // 注意：这里**不**再调 `wire::request_pairing()` —— 考的就是粘住的模式本身。
            let session = {
                let _pairing_on = PairingOn::new();
                Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 0)
            };
            let code = phone.join().unwrap();
            assert!(
                session.is_err(),
                "手机握手完就断开，connect 不该成功（第 {} 次）",
                attempt + 1
            );
            phone_codes.push(code);
        }
        drop(hooks);

        let codes = reported.lock().unwrap().clone();
        assert_eq!(
            codes.len(),
            2,
            "两次重试都必须进配对模式并各交出一个码；只交出 {} 个说明 `--pair` 没粘住",
            codes.len()
        );
        assert_eq!(codes, phone_codes, "每次交出的码必须与那一次的手机一致");
    }

    /// 安全边界：**不带** `--pair` 时，陌生设备必须当场拒绝，而且一个码都不许交。
    ///
    /// `--pair` 放宽的只是「用户主动发起的那一次」。如果它顺手把自动重连也变成
    /// 「谁都能配进来」，那门禁就等于没有了：同网段的任何人都能把自己的指纹塞进信任表。
    #[test]
    fn without_pairing_mode_an_unknown_phone_is_aborted() {
        use crate::pairing::PairError;

        let _serial = rate_serial();
        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let trust_path = dir.join(TRUST_FILE);
        let _ = std::fs::remove_file(&trust_path);
        TrustStore::empty().with_path(trust_path).save().unwrap();
        // 显式确认「没有 --pair」；顺手清掉可能残留的一次性请求。
        wire::set_pairing_mode(false);

        let reported: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        struct Hooks;
        impl Drop for Hooks {
            fn drop(&mut self) {
                wire::set_sas_reporter(None);
            }
        }
        let hooks = {
            let reported = reported.clone();
            wire::set_sas_reporter(Some(Arc::new(move |_device: &str, code: &str| {
                reported.lock().unwrap().push(code.to_string());
            })));
            Hooks
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let rng = SystemRandom::new();
        let (phone_identity, _pkcs8) = Identity::generate(&rng).unwrap();

        let phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(proto::read_i32(&mut sock).unwrap(), 319);
            proto::write_bool(&mut sock, true).unwrap();

            // 陌生设备连 HELLO 都收得到（认证本来就要先握手），差别在下一步。
            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!("第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
            };
            let (_, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *phone_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Stranger".to_string(),
                err: message::ERR_NONE,
            };
            let _ = hello;
            sock.write_all(&reply.encode().unwrap()).unwrap();

            // 期望：PAIR_ABORT(UnknownDevice)，而不是继续走 CONFIRM。
            message::read_message(&mut sock).unwrap().abort_err()
        });

        let home_dir = std::env::temp_dir().join("hfx-stranger-e2e");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        let session = {
            let _pairing_on = PairingOn::new();
            Session::connect(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port, &home, 0)
        };
        let abort = phone.join().unwrap();
        drop(hooks);

        assert_eq!(
            abort,
            Some(PairError::UnknownDevice),
            "陌生设备应当收到 PAIR_ABORT(UnknownDevice)，实际 {:?}",
            abort
        );
        let session = session.err().expect("陌生设备不许连上");
        assert_eq!(
            session.kind(),
            io::ErrorKind::PermissionDenied,
            "拒绝的类型应当是「被拒」而不是随便什么错误：{:?}",
            session
        );
        assert!(
            reported.lock().unwrap().is_empty(),
            "拒绝陌生设备时不该交出任何配对码"
        );
    }

    /// 真机 2026-12-05 现场（用户报的那一条）：**配好 Redmi K70 Ultra 之后，没接配对协议的
    /// 老设备（小米平板 7 Pro，App 里根本没有「配对与加密」开关）被一起拒掉，只能重启电脑端。**
    ///
    /// 按生产顺序把现场重演一遍（顺序就是 gui_slint 里那几行的顺序）：
    ///
    ///   ① 用户点「配对手机…」：`set_enabled(true)` + `request_user_pairing()`
    ///      + `set_pairing_mode(true)` + `request_pairing()`；
    ///   ② 一台手机配对成功（信任表落盘）；
    ///   ③ 收尾：`set_pairing_mode(false)` —— **协议总开关仍然开着**，因为已配对的手机
    ///      下次回来还要走 PAIR 认证 + 加密（真机 2026-12-05「再连接只认证」那一条）；
    ///   ④ 老设备连上来 → **必须连得上，而且必须是明文老协议**。
    ///
    /// 老设备的样子照真机复刻：版本交换之后，它把 PAIR_HELLO 的头 4 字节当限速值读，
    /// 值不合法就抛异常、直接关连接（与 PAIRING-PLAN §3.1.1 记录的是同一种形态）。
    /// 所以对它的第一条连接注定失败 —— 那一次失败**不对外报错**（也不把这台设备记进
    /// `PAIRING_STOPPED` / engine 的 `BlockedDevices`），而是让 session 立刻改明文重连一次。
    /// 断言以第二次连接为准：`Session::connect` 必须 Ok，而且只多出这一次明文连接。
    ///
    /// 改之前的行为（红色证据）：第二条连接根本不会发生，`connect` 直接 PermissionDenied
    /// （"手机没有进入配对…"），这台设备还会被 engine 记进 `BlockedDevices` —— 只能重启。
    #[test]
    fn old_phone_connects_plaintext_after_a_pairing_success() {
        let _serial = rate_serial();

        // ---- 空信任表：这一次是真·首次配对（所以会写信任表） ----
        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let trust_path = dir.join(TRUST_FILE);
        let _ = std::fs::remove_file(&trust_path);
        TrustStore::empty()
            .with_path(trust_path.clone())
            .save()
            .unwrap();

        let rng = SystemRandom::new();
        let (pair_identity, _pkcs8) = Identity::generate(&rng).unwrap();
        let paired_fingerprint = *pair_identity.fingerprint();

        // === ② 一台手机配对成功（假手机：出 REPLY、收到电脑 CONFIRM 后自己发 CONFIRM） ===
        let pair_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let pair_port = pair_listener.local_addr().unwrap().port();
        let pair_phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (mut sock, _) = pair_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(proto::read_i32(&mut sock).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut sock, true).unwrap();
            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!("手机侧收到的第一条应当是 PAIR_HELLO，实际 {}", other.kind()),
            };
            assert_eq!(
                hello.value.flags,
                message::FLAG_REQUEST_PAIRING,
                "「配对手机…」发出去的 HELLO 必须带 FLAG_REQUEST_PAIRING"
            );
            let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *pair_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Pixel-319".to_string(),
                err: message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
            let _keys = kdf::derive(&z, &transcript).unwrap();
            // 用户在两块屏上看到的是同一个 6 位数 → 手机上点「确认」，握手收尾。
            let sig = pair_identity.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &message::Confirm {
                    sig,
                    err: message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            match message::read_message(&mut sock).unwrap() {
                message::Incoming::Confirm(_) => {}
                other => panic!("手机侧应当收到电脑的 CONFIRM，实际 {}", other.kind()),
            }
            // 握手完成就关连接：这条用例只关心门禁，不关心后面的传输通道。
            let _ = sock.shutdown(std::net::Shutdown::Both);
        });

        // === ① 用户点「配对手机…」（四行与 gui_slint 里的一致） ===
        let pairing_on = PairingOn::new(); // set_enabled(true) + request_user_pairing()
        wire::set_pairing_mode(true);
        wire::request_pairing();
        let pair_home = std::env::temp_dir().join("hfx-old-phone-after-pairing-pair");
        let _ = std::fs::create_dir_all(&pair_home);
        let pair_home = util::normalize_dir(&pair_home)
            .to_string_lossy()
            .to_string();
        unreachable_channels().lock().unwrap().clear();
        let _paired = Session::connect(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            pair_port,
            &pair_home,
            0,
        );
        pair_phone.join().unwrap();
        // 配对成功的判据取**副作用**（信任表），不取 connect 的返回值：假手机在握手之后
        // 立刻关连接，connect 后面那几帧必然失败，而那与"配对成没成"无关。
        assert!(
            TrustStore::load(&trust_path).is_trusted(&paired_fingerprint),
            "首次配对没有把手机写进信任表"
        );

        // === ③ 收尾：gui_slint 的「配对成功」分支只做这一件事 ===
        wire::set_pairing_mode(false);

        // === ④ 老设备（没有配对开关的那种）连上来 ===
        let old_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let old_port = old_listener.local_addr().unwrap().port();
        let old_phone = thread::spawn(move || {
            // 第 1 条连接：版本交换之后把 PAIR_HELLO 当垃圾 → 直接关（真机现象）。
            let (mut first, _) = old_listener.accept().unwrap();
            first
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut header = [0u8; 4];
            first.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut first).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut first, true).unwrap();
            // 老设备这里读的是「限速值」的 4 个字节 = PAIR_HELLO 的开头。它不认识 → 关连接。
            let mut garbage = [0u8; 4];
            let got = first.read(&mut garbage).unwrap();
            assert!(got > 0, "第一条连接上电脑什么都没写");
            drop(first);

            // 第 2 条连接：这一次必须是一条**明文**会话（等 5 秒，等不到就算"没发生"）。
            old_listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let accepted = loop {
                match old_listener.accept() {
                    Ok((s, _)) => break Some(s),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            break None;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break None,
                }
            };
            let Some(sock) = accepted else {
                return (false, false);
            };
            old_listener.set_nonblocking(false).unwrap();
            sock.set_nonblocking(false).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut reader = sock.try_clone().unwrap();
            let mut writer = sock;

            let mut header = [0u8; 4];
            reader.read_exact(&mut header).unwrap();
            assert_eq!(
                &header,
                proto::CLIENT_HEADER,
                "第二条连接的第一步必须是明文 HFXC 头（加密会话的开头是 33 字节 HFXT 报头）"
            );
            assert_eq!(proto::read_i32(&mut reader).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut writer, true).unwrap();
            let pc_limit = proto::read_i32(&mut reader).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut writer, shared).unwrap();
            // 一条网卡，指向本机 —— 电脑随后会在同一个端口上开传输通道。
            proto::write_i32(&mut writer, 1).unwrap();
            proto::write_utf(&mut writer, "USB_ADB").unwrap();
            proto::write_u8(&mut writer, 4).unwrap();
            writer.write_all(&[127, 0, 0, 1]).unwrap();
            proto::write_u8(&mut writer, 0).unwrap();
            // 通道握手走的是控制通道（电脑写「连上了 + 通道名」，我们回 true）。
            let _transfer = old_listener.accept().unwrap();
            assert!(proto::read_bool(&mut reader).unwrap());
            assert!(!proto::read_utf(&mut reader).unwrap().is_empty());
            proto::write_bool(&mut writer, true).unwrap();
            proto::write_i32(&mut writer, 512).unwrap();
            assert!(proto::read_bool(&mut reader).unwrap());
            proto::write_bool(&mut writer, true).unwrap();
            let _fs = proto::read_i32(&mut reader).unwrap();
            let _home = proto::read_utf(&mut reader).unwrap();

            // 事后 400ms：**重连只许一次**（撞一次 + 明文重连一次）。要是实现退化成
            // "失败-重连"的循环，这里会看到第三条连接。
            old_listener.set_nonblocking(true).unwrap();
            let quiet_until = std::time::Instant::now() + Duration::from_millis(400);
            let mut extra = false;
            while std::time::Instant::now() < quiet_until {
                match old_listener.accept() {
                    Ok((s, _)) => {
                        drop(s);
                        extra = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
            (true, extra)
        });

        let home_dir = std::env::temp_dir().join("hfx-old-phone-after-pairing");
        let _ = std::fs::create_dir_all(&home_dir);
        let home = util::normalize_dir(&home_dir).to_string_lossy().to_string();
        unreachable_channels().lock().unwrap().clear();
        let session = Session::connect(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            old_port,
            &home,
            1,
        );
        let (plain_second_connection, extra_connection) = old_phone.join().unwrap();
        drop(pairing_on);

        assert!(
            session.is_ok(),
            "配好一台手机之后，没接配对协议的老设备被一起拒了（只能重启电脑端）：{:?}",
            session.err()
        );
        assert!(
            plain_second_connection,
            "老设备的第二条连接没有发生：本机没有改明文重连（第一条失败之后把它当成「开关不一致」拉黑了）"
        );
        assert!(
            !extra_connection,
            "重连超过了两次：说明重试不是「最多一次」"
        );
        // 这一次失败**不许**被记成"用户叫停/对端拒绝"：
        //   * 记进 PAIRING_STOPPED → 下次重连连试都不试（也是"只能重启"的一种）；
        //   * 变成 PermissionDenied → engine 把它记进 BlockedDevices，同样只能重启。
        let old_device = format!("127.0.0.1:{}", old_port);
        assert!(
            wire::pairing_stopped_message(&old_device).is_none(),
            "改明文重连的这台设备被记进「已叫停」了：{:?}",
            wire::pairing_stopped_message(&old_device)
        );
    }

    /// 真机 2026-12-05 现场 B1（run2 09:06:19 → 09:10:20）：**配对窗口开着的时候**，
    /// 平板（小米平板 7 Pro，App 里没有配对开关）回 `REPLY{err:4,"未开启配对"}` 再关连接。
    /// 旧行为把这一次当成"对端的决定"：写进 `PAIRING_STOPPED`、折成 `PermissionDenied`，于是
    ///   * 后来那次**真实配对成功**（只做 `set_pairing_mode(false)`）解不开这两张表；
    ///   * 平板的每一条后续连接都在 `preflight` 就被零字节拦死（日志里连「配对：手机回…」
    ///     都没有，直接一句「手机没有进入配对…」），用户只能重启电脑端。
    ///
    /// 本次修复要守住的顺序（本用例按它排）：
    ///   ① 窗口开着，平板连上来 → 这次连不上（可以），但**不许**被记成叫停；
    ///   ② 另一台手机真配对成功（信任表落盘）→ 窗口关掉；
    ///   ③ 平板重连 → PAIR 被拒一次 → 自动改明文重连 → **连上**（不用再点按钮、不用重启）。
    #[test]
    fn old_phone_answering_pairing_off_in_the_window_does_not_block_it_later() {
        let _serial = rate_serial();

        // ---- 空信任表：这一次是真·首次配对 ----
        let dir = wire::pairing_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let trust_path = dir.join(TRUST_FILE);
        let _ = std::fs::remove_file(&trust_path);
        TrustStore::empty()
            .with_path(trust_path.clone())
            .save()
            .unwrap();

        let rng = SystemRandom::new();
        let (pair_identity, _pkcs8) = Identity::generate(&rng).unwrap();
        let paired_fingerprint = *pair_identity.fingerprint();

        // === 平板：三条连接，顺序与真机一致 ===
        let tablet_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tablet_port = tablet_listener.local_addr().unwrap().port();
        let tablet = thread::spawn(move || {
            // 前两条：版本交换之后读到 PAIR_HELLO，回 err=4「未开启配对」然后关连接。
            // 第一条在配对窗口里（HELLO 带 FLAG_REQUEST_PAIRING），第二条是窗口关掉后的自动重连。
            for round in 0..2 {
                let (mut sock, _) = tablet_listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                sock.set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut header = [0u8; 4];
                sock.read_exact(&mut header).unwrap();
                assert_eq!(&header, proto::CLIENT_HEADER);
                assert_eq!(proto::read_i32(&mut sock).unwrap(), proto::VERSION_CODE);
                proto::write_bool(&mut sock, true).unwrap();
                let hello = match message::read_message(&mut sock).unwrap() {
                    message::Incoming::Hello(raw) => raw,
                    other => panic!(
                        "第 {} 条：应当收到 PAIR_HELLO，实际 {}",
                        round + 1,
                        other.kind()
                    ),
                };
                if round == 0 {
                    assert_eq!(
                        hello.value.flags,
                        message::FLAG_REQUEST_PAIRING,
                        "配对窗口里的 HELLO 必须带 FLAG_REQUEST_PAIRING"
                    );
                } else {
                    assert_eq!(
                        hello.value.flags, 0,
                        "窗口关掉之后的自动重连应当是「只认证」，不带 FLAG_REQUEST_PAIRING"
                    );
                }
                let phone_rng = SystemRandom::new();
                let (_, eph_pub) = ecdh::generate(&phone_rng).unwrap();
                let (tablet_identity, _) = Identity::generate(&phone_rng).unwrap();
                let reply = message::Reply {
                    flags: 0,
                    eph_pub,
                    stat_pub: *tablet_identity.public(),
                    nonce: [0x5a; message::NONCE_LEN],
                    // 两端约定的那句：err=4 + 「未开启配对」= 手机没开这个开关（真机平板就是这样）
                    name: "未开启配对".to_string(),
                    // err=4 = 手机协议里的「未开启配对」（配 name 一起认，见 handshake::run）
                    err: 4,
                };
                sock.write_all(&reply.encode().unwrap()).unwrap();
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }

            // 第三条：窗口关掉之后的那一次明文重连，必须是一条完整的明文会话。
            let (sock, _) = tablet_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut reader = sock.try_clone().unwrap();
            let mut writer = sock;
            let mut header = [0u8; 4];
            reader.read_exact(&mut header).unwrap();
            assert_eq!(
                &header,
                proto::CLIENT_HEADER,
                "第三条连接必须是明文老协议（加密会话的开头是 33 字节 HFXT 报头）"
            );
            assert_eq!(proto::read_i32(&mut reader).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut writer, true).unwrap();
            let pc_limit = proto::read_i32(&mut reader).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut writer, shared).unwrap();
            proto::write_i32(&mut writer, 1).unwrap();
            proto::write_utf(&mut writer, "USB_ADB").unwrap();
            proto::write_u8(&mut writer, 4).unwrap();
            writer.write_all(&[127, 0, 0, 1]).unwrap();
            proto::write_u8(&mut writer, 0).unwrap();
            let _transfer = tablet_listener.accept().unwrap();
            assert!(proto::read_bool(&mut reader).unwrap());
            assert!(!proto::read_utf(&mut reader).unwrap().is_empty());
            proto::write_bool(&mut writer, true).unwrap();
            proto::write_i32(&mut writer, 512).unwrap();
            assert!(proto::read_bool(&mut reader).unwrap());
            proto::write_bool(&mut writer, true).unwrap();
            let _fs = proto::read_i32(&mut reader).unwrap();
            let _home = proto::read_utf(&mut reader).unwrap();

            // 事后再看 400ms：只许多出这一次明文重连。
            tablet_listener.set_nonblocking(true).unwrap();
            let quiet_until = std::time::Instant::now() + Duration::from_millis(400);
            let mut extra = false;
            while std::time::Instant::now() < quiet_until {
                match tablet_listener.accept() {
                    Ok((s, _)) => {
                        drop(s);
                        extra = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
            extra
        });

        // === ① 窗口开着（GUI 那四行）：平板连上来 ===
        let pairing_on = PairingOn::new();
        wire::set_pairing_mode(true);
        wire::request_pairing();
        let tablet_device = format!("127.0.0.1:{}", tablet_port);
        let window_home = std::env::temp_dir().join("hfx-tablet-in-window");
        let _ = std::fs::create_dir_all(&window_home);
        let window_home = util::normalize_dir(&window_home)
            .to_string_lossy()
            .to_string();
        unreachable_channels().lock().unwrap().clear();
        let in_window = Session::connect(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            tablet_port,
            &window_home,
            0,
        );
        assert!(
            in_window.is_err(),
            "配对窗口里配不上它，这一次本来就该失败（不该静默成功）"
        );
        assert!(
            wire::pairing_stopped_message(&tablet_device).is_none(),
            "「对端没开配对」被记成了叫停：之后每条连接都会被 preflight 零字节拦死，只能重启（真机 B1）：{:?}",
            wire::pairing_stopped_message(&tablet_device)
        );

        // === ② 另一台手机真配对成功（红色手机），窗口关掉 ===
        let pair_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let pair_port = pair_listener.local_addr().unwrap().port();
        let pair_phone = thread::spawn(move || {
            let rng = SystemRandom::new();
            let (mut sock, _) = pair_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut header = [0u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(proto::read_i32(&mut sock).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut sock, true).unwrap();
            let hello = match message::read_message(&mut sock).unwrap() {
                message::Incoming::Hello(raw) => raw,
                other => panic!(
                    "配对手机收到的第一条应当是 PAIR_HELLO，实际 {}",
                    other.kind()
                ),
            };
            assert_eq!(hello.value.flags, message::FLAG_REQUEST_PAIRING);
            let (eph_private, eph_public) = ecdh::generate(&rng).unwrap();
            let reply = message::Reply {
                flags: 0,
                eph_pub: eph_public,
                stat_pub: *pair_identity.public(),
                nonce: [0x5a; message::NONCE_LEN],
                name: "Pixel-319".to_string(),
                err: message::ERR_NONE,
            };
            sock.write_all(&reply.encode().unwrap()).unwrap();
            let z = ecdh::agree(eph_private, &hello.value.eph_pub).unwrap();
            let transcript = kdf::transcript(&hello.body, &reply.body().unwrap());
            let _keys = kdf::derive(&z, &transcript).unwrap();
            let sig = pair_identity.sign(&transcript, &rng).unwrap();
            sock.write_all(
                &message::Confirm {
                    sig,
                    err: message::ERR_NONE,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            match message::read_message(&mut sock).unwrap() {
                message::Incoming::Confirm(_) => {}
                other => panic!("配对手机应当收到电脑的 CONFIRM，实际 {}", other.kind()),
            }
            let _ = sock.shutdown(std::net::Shutdown::Both);
        });
        let pair_home = std::env::temp_dir().join("hfx-tablet-pair-second");
        let _ = std::fs::create_dir_all(&pair_home);
        let pair_home = util::normalize_dir(&pair_home)
            .to_string_lossy()
            .to_string();
        unreachable_channels().lock().unwrap().clear();
        let _paired = Session::connect(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            pair_port,
            &pair_home,
            0,
        );
        pair_phone.join().unwrap();
        assert!(
            TrustStore::load(&trust_path).is_trusted(&paired_fingerprint),
            "首次配对没有把手机写进信任表"
        );
        // GUI 的「配对成功」分支只做这一件事（不解任何表 —— 也不该需要解）
        wire::set_pairing_mode(false);

        // === ③ 平板重连：必须连上（PAIR 被拒一次 → 明文重连一次） ===
        let retry_home = std::env::temp_dir().join("hfx-tablet-after-window");
        let _ = std::fs::create_dir_all(&retry_home);
        let retry_home = util::normalize_dir(&retry_home)
            .to_string_lossy()
            .to_string();
        unreachable_channels().lock().unwrap().clear();
        let after = Session::connect(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            tablet_port,
            &retry_home,
            1,
        );
        let extra_connection = tablet.join().unwrap();
        drop(pairing_on);
        assert!(
            after.is_ok(),
            "窗口关掉之后，这台设备仍然连不上（真机 B1 的「只能重启」）：{:?}",
            after.err()
        );
        assert!(!extra_connection, "重连超过了两次：重试不是「最多一次」");
        assert!(
            wire::pairing_stopped_message(&tablet_device).is_none(),
            "整轮跑完，这台设备被记进「已叫停」了：{:?}",
            wire::pairing_stopped_message(&tablet_device)
        );
    }
}

#[cfg(test)]
mod complete_channel_tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Instant;

    /// 造一套「8 条网卡、7 条连上、第 8 条被手机拒」的局面：
    /// 第 8 条第一次尝试必失败、第二次成功。
    ///
    /// 断言三件事（就是这次改动的验收口径）：
    ///   1. **总用时 < 500 ms**（退避 200ms + 一次成功，不该拖到秒级）；
    ///   2. 日志先出现「通道未齐：7/8」再出现「通道已齐：8/8」；
    ///   3. **已连的 7 条一次都没被重连** —— 每条通道的 connect 调用次数都是 1，
    ///      总调用 = 8（首连）+ 2（只针对缺的那条）= 10，绝不是 16。
    #[test]
    fn eighth_channel_is_repaired_without_touching_the_other_seven() {
        let names: Vec<String> = vec![
            "wlan1", "wlan1#2", "wlan1#3", "wlan1#4", "wlan0", "wlan0#2", "wlan0#3", "wlan0#4",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let mut calls: HashMap<String, usize> = HashMap::new();

        // 首连：8 条各连一次（第 8 条连上了 TCP，但手机在握手时拒了它）
        for name in &names {
            *calls.entry(name.clone()).or_insert(0) += 1;
        }
        let connected = names.len() - 1;
        let missing = vec!["wlan0#4".to_string()];

        let started = Instant::now();
        let mut try_count = 0usize;
        let report = repair_missing(&missing, connected, names.len(), |name, attempt| {
            *calls.entry(name.to_string()).or_insert(0) += 1;
            try_count += 1;
            // 第 1 次失败、第 2 次成功
            attempt >= 2
        });
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "补齐必须在 500ms 内完成，实际 {:?}",
            elapsed
        );
        assert_eq!(report.attempts, 2, "第 8 条应只尝试 2 次");
        assert_eq!(try_count, 2, "只对缺的那条发起尝试");
        assert_eq!(report.added, 1);
        assert!(report.still_missing.is_empty());

        // 3) 已连的 7 条没被重连
        for name in &names[..connected] {
            assert_eq!(
                calls.get(name).copied().unwrap_or(0),
                1,
                "已连上的通道 {} 不该被重连",
                name
            );
        }
        assert_eq!(
            calls.get("wlan0#4").copied().unwrap_or(0),
            3,
            "首连 1 + 补齐 2"
        );
        let total_calls: usize = calls.values().sum();
        assert_eq!(total_calls, 10, "8 首连 + 2 次补齐");
        assert_ne!(total_calls, 16, "整盘重来会是 16 次");

        // 2) 日志顺序与文案
        let texts: Vec<&str> = report.lines.iter().map(|(_, t)| t.as_str()).collect();
        assert!(
            texts[0].starts_with("通道未齐：7/8，缺 wlan0#4"),
            "第一行应当说明缺哪条：{:?}",
            texts
        );
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("补齐 wlan0#4 … 成功（第 2 次")),
            "要有逐条的补齐结果：{:?}",
            texts
        );
        let last = texts.last().unwrap();
        assert!(
            last.starts_with("通道已齐：8/8"),
            "最后一行应当是「通道已齐」：{:?}",
            texts
        );
        // 成功那行是 debug 级、首尾两行是 info 级
        assert_eq!(report.lines[0].0, false);
        assert_eq!(report.lines.last().unwrap().0, false);
        assert_eq!(report.lines[1].0, true);
    }

    /// 补不上时必须**明说**：条数、哪条、试了几次 —— 而不是无限循环或只说「重试中」。
    #[test]
    fn unrecoverable_channel_is_reported_not_retried_forever() {
        let missing = vec!["wlan0#4".to_string()];
        let mut calls = 0usize;
        let report = repair_missing(&missing, 7, 8, |_name, _attempt| {
            calls += 1;
            false
        });
        assert_eq!(calls, COMPLETE_MAX_ATTEMPTS, "上限就是 3 次");
        assert_eq!(report.attempts, COMPLETE_MAX_ATTEMPTS);
        assert_eq!(report.added, 0);
        assert_eq!(report.still_missing, missing);
        let last = &report.lines.last().unwrap().1;
        assert!(
            last.starts_with("通道未齐：7/8 已连，剩下 wlan0#4 连不上（已试 3 次"),
            "最后一行要明说卡在哪：{}",
            last
        );
        // 退避不该超过 2 秒一次：3 次尝试最多两次等待（200 + 400）
        assert!(
            report.lines.len() == 2,
            "没有任何补齐记录：{:?}",
            report.lines
        );
    }
}

#[cfg(test)]
mod usb_forward_tests {
    //! 「USB_ADB 通道拨哪个端口」这条规则的单测与真握手回归。
    //!
    //! 缺陷现场（真机 2026-12-05 09:50:32–34）：局域网控制会话里手机报 6 张网卡
    //! （USB_ADB ×2 + wlan0 ×4），电脑把两条 USB_ADB 拨到 **127.0.0.1:5740**
    //! （= 手机的远端端口，不是本机转发端口），各白等 1.5 秒超时 → 4/6；同一台设备
    //! 同一分钟走 adb 的那次拨的是 127.0.0.1:5750 → 6/6。
    //!
    //! 这里钉住三件事：
    //!   1. 回环通道**只有**证明得了转发端口归属才连（channel_target 的真值表）；
    //!   2. 局域网会话规划出来的回环通道是「跳过」，**不是**去拨手机端口；
    //!   3. adb 会话仍按 local_port 连（不许把 6/6 修回 4/6）。
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn iface(name: &str, address: IpAddr) -> PeerInterface {
        PeerInterface {
            name: name.to_string(),
            address,
            bind: None,
        }
    }

    fn loopback() -> IpAddr {
        "127.0.0.1".parse().unwrap()
    }

    fn lan() -> IpAddr {
        "192.168.3.117".parse().unwrap()
    }

    fn a_local_lan_ip() -> Option<Ipv4Addr> {
        crate::netif::local_ipv4().into_iter().find(|ip| {
            let o = ip.octets();
            // 不要回环（127/8）、不要未指定、不要链路本地（169.254/16，那是网线没通）
            !ip.is_loopback() && o != [0, 0, 0, 0] && !(o[0] == 169 && o[1] == 254)
        })
    }
    // ---------------- 1. 纯函数真值表 ----------------

    #[test]
    fn loopback_target_requires_a_proven_forward() {
        let usb = iface("USB_ADB", loopback());

        // 证明了归属（本会话控制连接就走这个转发端口）→ 拨它
        assert_eq!(
            channel_target(&usb, 5740, Some(5750)).unwrap(),
            "127.0.0.1:5750".parse().unwrap()
        );
        // 证明不了 → 报「不猜」，而不是拿远端 port 顶上
        assert_eq!(
            channel_target(&usb, 5740, None),
            Err(USB_FORWARD_UNKNOWN),
            "没有可证明的转发端口时必须拒绝，不许退回 127.0.0.1:5740"
        );

        let wlan = iface("wlan0", lan());
        // 非回环：永远用手机监听的端口，且**不受** usb_forward 影响
        assert_eq!(
            channel_target(&wlan, 5740, None).unwrap(),
            "192.168.3.117:5740".parse().unwrap()
        );
        assert_eq!(
            channel_target(&wlan, 5740, Some(5750)).unwrap(),
            "192.168.3.117:5740".parse().unwrap(),
            "别把 adb 转发端口串到局域网通道上"
        );
    }

    #[test]
    fn lan_session_skips_usb_instead_of_guessing_the_phone_port() {
        let cache: HashMap<(IpAddr, u16), Instant> = HashMap::new();
        let local_v4 = vec!["192.168.3.54".parse::<Ipv4Addr>().unwrap()];
        let usb = iface("USB_ADB", loopback());

        // 局域网会话：usb_forward = None
        assert_eq!(
            plan_channel(&usb, 5740, None, &local_v4, &cache),
            Err(USB_FORWARD_UNKNOWN)
        );
        // adb 会话：同一个网卡、同一个 port，但这次有归属证明
        assert_eq!(
            plan_channel(&usb, 5740, Some(5750), &local_v4, &cache).unwrap(),
            "127.0.0.1:5750".parse().unwrap()
        );
    }

    #[test]
    fn unreachable_cache_is_keyed_by_address_and_port() {
        // 局域网会话把 127.0.0.1:5740 记成超时 —— 不许牵连 5751 上的 adb 会话
        let mut cache: HashMap<(IpAddr, u16), Instant> = HashMap::new();
        cache.insert((loopback(), 5740), Instant::now());
        let local_v4 = vec!["192.168.3.54".parse::<Ipv4Addr>().unwrap()];
        let usb = iface("USB_ADB", loopback());

        assert_eq!(
            plan_channel(&usb, 5740, Some(5740), &local_v4, &cache),
            Err("上次连接超时"),
            "同一条 (地址,端口) 上的超时记录仍然要生效"
        );
        assert_eq!(
            plan_channel(&usb, 5740, Some(5751), &local_v4, &cache).unwrap(),
            "127.0.0.1:5751".parse().unwrap(),
            "另一个转发端口必须不受影响：以前按地址记账，会把好通道一起跳过"
        );

        // 非回环网卡同样按（地址,端口）记账，行为与改动前一致
        let wlan = iface("wlan0", lan());
        assert_eq!(
            plan_channel(&wlan, 5740, None, &local_v4, &cache).unwrap(),
            "192.168.3.117:5740".parse().unwrap()
        );
        cache.insert((lan(), 5740), Instant::now());
        assert_eq!(
            plan_channel(&wlan, 5740, None, &local_v4, &cache),
            Err("上次连接超时")
        );
    }

    #[test]
    fn non_loopback_channel_still_needs_a_local_subnet() {
        // 「本机没有同网段网卡就跳过」这条老规则不许被顺手改掉
        let cache: HashMap<(IpAddr, u16), Instant> = HashMap::new();
        let local_v4 = vec!["192.168.3.54".parse::<Ipv4Addr>().unwrap()];
        assert_eq!(
            plan_channel(
                &iface("wlan2", "192.168.173.5".parse().unwrap()),
                5740,
                None,
                &local_v4,
                &cache
            ),
            Err("本机没有同网段网卡")
        );
        // 回环地址不受网段判据影响（它本来就不走网卡）
        let empty: Vec<Ipv4Addr> = Vec::new();
        assert_eq!(
            plan_channel(
                &iface("USB_ADB", loopback()),
                5740,
                Some(5750),
                &empty,
                &cache
            )
            .unwrap(),
            "127.0.0.1:5750".parse().unwrap()
        );
    }
    // ---------------- 2. 真握手：局域网会话不许拨手机端口 ----------------

    /// 在 budget 内等一条进来的连接；等不到返回 None（**不许无限等** ——
    /// 电脑要是把通道拨到别的端口去，mock 卡死在 accept 上会把用例拖成「跑不完」，
    /// 而不是一个能读懂的红色断言）。
    fn accept_within(listener: &TcpListener, budget: Duration) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + budget;
        let mut got = None;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    got = Some(sock);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        let _ = listener.set_nonblocking(false);
        got
    }

    /// 一台「手机」：先按老规矩握手，然后按网卡清单逐条读电脑的应答。
    ///
    /// 只会对 accept_names 里的通道接受传输连接；其余一律回 false —— 和真机平板
    /// （HFXServer 逐条 writeBoolean）一样。回环通道的传输 socket 从 forward 收，
    /// 其它网卡的从控制 listener 收（真机上两者也是同一个监听端口）。
    #[allow(clippy::too_many_arguments)]
    fn spawn_phone(
        control: TcpListener,
        forward: Option<TcpListener>,
        interfaces: Vec<(String, IpAddr)>,
        accept_names: Vec<String>,
        seen: mpsc::Sender<(String, bool)>,
        home_dir: String,
        accepted: mpsc::Sender<usize>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let (control_sock, _) = control.accept().unwrap();
            control_sock
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            control_sock
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut cr: &TcpStream = &control_sock;
            let mut cw: &TcpStream = &control_sock;

            let mut header = [0u8; 4];
            cr.read_exact(&mut header).unwrap();
            assert_eq!(&header, proto::CLIENT_HEADER);
            assert_eq!(proto::read_i32(&mut cr).unwrap(), proto::VERSION_CODE);
            proto::write_bool(&mut cw, true).unwrap();
            // 限速交换（308 之后成为握手的一部分，漏掉电脑会一直等这个 i32）
            let pc_limit = proto::read_i32(&mut cr).unwrap();
            let shared = crate::ratelimit::shared_value(pc_limit as i64, 0) as i32;
            proto::write_i32(&mut cw, shared).unwrap();

            proto::write_i32(&mut cw, interfaces.len() as i32).unwrap();
            for (name, address) in &interfaces {
                proto::write_utf(&mut cw, name).unwrap();
                match address {
                    IpAddr::V4(v4) => {
                        proto::write_u8(&mut cw, 4).unwrap();
                        cw.write_all(&v4.octets()).unwrap();
                    }
                    IpAddr::V6(v6) => {
                        proto::write_u8(&mut cw, 16).unwrap();
                        cw.write_all(&v6.octets()).unwrap();
                    }
                }
                proto::write_u8(&mut cw, 0).unwrap(); // 不指定源地址
            }

            let mut accepted_count = 0usize;
            for (name, _) in &interfaces {
                let connected = proto::read_bool(&mut cr).unwrap();
                let called = proto::read_utf(&mut cr).unwrap();
                assert_eq!(&called, name, "电脑报上来的通道名要和清单同序同名");
                let mut take = false;
                if connected {
                    let listener = match forward.as_ref() {
                        Some(f) if name.starts_with("USB_ADB") => Some(f),
                        _ => Some(&control),
                    };
                    match listener.and_then(|l| accept_within(l, Duration::from_secs(5))) {
                        Some(sock) => {
                            drop(sock);
                            accepted_count += 1;
                            take = accept_names.contains(name);
                        }
                        None => panic!(
                            "电脑说 {} 已连上，但这条通道的传输连接没等到（多半被拨到别的端口去了）",
                            name
                        ),
                    }
                }
                let _ = seen.send((name.clone(), connected));
                proto::write_bool(&mut cw, take).unwrap();
            }
            let _ = accepted.send(accepted_count);

            // 块数握手 + 目录：电脑到这一步才算建连完成
            proto::write_i32(&mut cw, 512).unwrap();
            assert!(proto::read_bool(&mut cr).unwrap());
            proto::write_bool(&mut cw, true).unwrap();
            assert_eq!(
                proto::read_i32(&mut cr).unwrap(),
                proto::current_file_system()
            );
            assert_eq!(proto::read_utf(&mut cr).unwrap(), home_dir);
            // 握手到此为止：电脑那边已经拿到 Session，剩下的由测试收尾
            thread::sleep(Duration::from_millis(200));
        })
    }

    #[test]
    fn lan_session_never_dials_the_phone_port_for_usb_channels() {
        unreachable_channels().lock().unwrap().clear();
        let Some(lan_ip) = a_local_lan_ip() else {
            eprintln!("跳过：本机没有局域网 IPv4（这条用例要一台真连在网络上的电脑）");
            return;
        };
        let home_dir = std::env::temp_dir().to_string_lossy().to_string();

        // 控制通道挂在局域网地址上（= 真机里的 192.168.3.117:5740）
        let control = TcpListener::bind((lan_ip, 0)).unwrap();
        let port = control.local_addr().unwrap().port();
        // 「手机的 5740」在本机回环上的诱饵：老代码会把 USB_ADB 拨到这里
        let decoy = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), port)).unwrap();
        decoy.set_nonblocking(true).unwrap();

        let (seen_tx, seen_rx) = mpsc::channel();
        let (ok_tx, ok_rx) = mpsc::channel();
        let phone = spawn_phone(
            control,
            None,
            vec![
                ("USB_ADB".to_string(), loopback()),
                ("USB_ADB#2".to_string(), loopback()),
                ("wlan0".to_string(), IpAddr::V4(lan_ip)),
            ],
            vec!["wlan0".to_string()],
            seen_tx,
            home_dir.clone(),
            ok_tx,
        );

        let started = Instant::now();
        let session = Session::connect(IpAddr::V4(lan_ip), port, &home_dir, 0).unwrap();
        let elapsed = started.elapsed();

        // 决定性证据：手机端口那个「诱饵」一个连接都不许收到
        assert!(
            decoy.accept().is_err(),
            "有连接拨到了 127.0.0.1:{}（那就是缺陷本身：拿手机端口冒充 adb 转发端口）",
            port
        );
        assert_eq!(
            session.channel_names(),
            vec!["wlan0".to_string()],
            "回环通道被跳过，只有 wlan0 算通道"
        );
        assert_eq!(
            session.interfaces.len(),
            3,
            "手机报的网卡照旧全记下来，只是没连的那几条不算通道"
        );

        // 补齐走的是同一个入口：回环通道证明不了归属就必须直接 false，且不发起连接
        let usb = session
            .interfaces
            .iter()
            .find(|i| i.name == "USB_ADB")
            .unwrap()
            .clone();
        assert_eq!(
            session.channel_target_for(&usb),
            Err(USB_FORWARD_UNKNOWN),
            "重建/补齐必须和首连同一条规则"
        );
        let mut session = session;
        assert!(!session.try_take_channel_once("USB_ADB"));
        assert!(decoy.accept().is_err(), "补齐也不许去拨手机端口");
        drop(session);

        // 手机端的断言要在这里冒出来，不能被「收集事件」挡住
        phone.join().unwrap();
        let seen: Vec<(String, bool)> = seen_rx.try_iter().collect();
        assert_eq!(
            seen,
            vec![
                ("USB_ADB".to_string(), false),
                ("USB_ADB#2".to_string(), false),
                ("wlan0".to_string(), true),
            ],
            "局域网会话里两条 USB_ADB 必须是「跳过」，不能报连上（真机 4/6 就是这么来的）"
        );
        assert_eq!(ok_rx.try_recv().unwrap(), 1, "只有 wlan0 一条通道该连上");
        assert!(
            elapsed < Duration::from_millis(1200),
            "跳过的通道不该再白等 1.5 秒超时，实际用了 {:?}",
            elapsed
        );
    }

    // ---------------- 3. adb 会话仍是 6/6（不许修回 4/6）----------------

    #[test]
    fn adb_session_dials_the_forward_port_for_both_usb_channels() {
        unreachable_channels().lock().unwrap().clear();
        let home_dir = std::env::temp_dir().to_string_lossy().to_string();

        // adb 这条路的真实形态（真机 09:54:47）：控制连接拨的是本机转发端口
        // 127.0.0.1:5750，两条 USB_ADB 传输通道也拨同一个转发端口 —— 全落在同一个
        // 监听器上（转发那头才是手机的 5740）。
        let listener = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0)).unwrap();
        let forward_port = listener.local_addr().unwrap().port();
        // 「手机的监听端口」：adb 会话里**一次都不该被拨**（它是转发目标的另一端）
        let decoy = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0)).unwrap();
        let phone_port = decoy.local_addr().unwrap().port();
        decoy.set_nonblocking(true).unwrap();

        let (seen_tx, seen_rx) = mpsc::channel();
        let (ok_tx, ok_rx) = mpsc::channel();
        let phone = spawn_phone(
            listener,
            None,
            vec![
                ("USB_ADB".to_string(), loopback()),
                ("USB_ADB#2".to_string(), loopback()),
            ],
            vec!["USB_ADB".to_string(), "USB_ADB#2".to_string()],
            seen_tx,
            home_dir.clone(),
            ok_tx,
        );

        // (address, port, local_port, …)：port = 手机的监听端口，local_port = 本机转发端口
        let session = Session::connect_with_local_port(
            IpAddr::from([127, 0, 0, 1]),
            phone_port,
            forward_port,
            &home_dir,
            0,
        )
        .unwrap();

        assert_eq!(
            session.channel_names(),
            vec!["USB_ADB".to_string(), "USB_ADB#2".to_string()]
        );
        // 会话级入口在 adb 场景下给出的还是转发端口，不是手机端口
        let usb = session
            .interfaces
            .iter()
            .find(|i| i.name == "USB_ADB")
            .unwrap()
            .clone();
        assert_eq!(
            session.channel_target_for(&usb).unwrap(),
            SocketAddr::new(IpAddr::from([127, 0, 0, 1]), forward_port),
            "adb 会话的 USB_ADB 通道必须拨本机转发端口"
        );
        // 「手机监听端口」那个诱饵一个连接都不该收到：adb 会话也从不拿它当传输目标
        assert!(
            decoy.accept().is_err(),
            "有连接拨到了手机的监听端口 127.0.0.1:{}",
            phone_port
        );
        drop(session);

        phone.join().unwrap();
        let seen: Vec<(String, bool)> = seen_rx.try_iter().collect();
        assert_eq!(
            seen,
            vec![
                ("USB_ADB".to_string(), true),
                ("USB_ADB#2".to_string(), true),
            ],
            "adb 会话两条 USB_ADB 都必须连上（真机 6/6 那条路径）"
        );
        assert_eq!(ok_rx.try_recv().unwrap(), 2, "两条通道都要真的连上转发端口");
    }
}

/// 发送方向权威回执的纯判定表。不碰网络、全局取消标志或进度：每条规则都由
/// 观察到的事实直接决定，真实 handle_send 的 loopback 用例另行验证接线。
#[cfg(all(test, feature = "cpui-pilot"))]
mod send_receipt_tests {
    use super::{
        classify_cancel_disposition, classify_send_outcome, classify_send_preflight_error,
        finish_send_receipt, FileDigest, PeerResult,
    };
    use crate::send_terminal::Outcome;

    fn digest(tag: u8, size: u64) -> FileDigest {
        FileDigest {
            size,
            sha256: [tag; 32],
        }
    }

    fn peer_ok(digests: Vec<FileDigest>) -> PeerResult {
        PeerResult {
            ok: true,
            message: None,
            digests,
            cancelled: false,
        }
    }

    fn peer_rejected(digests: Vec<FileDigest>) -> PeerResult {
        PeerResult {
            ok: false,
            message: Some("mock phone rejected the transfer".to_owned()),
            digests,
            cancelled: false,
        }
    }

    fn peer_cancelled() -> PeerResult {
        PeerResult {
            ok: false,
            message: None,
            digests: Vec::new(),
            cancelled: true,
        }
    }

    fn observed(peer: Option<&PeerResult>, local: &[FileDigest], planned: usize) -> Outcome {
        classify_send_outcome(false, false, false, peer, local, planned)
    }

    #[test]
    fn explicit_send_receipt_is_committed_once_and_never_rewritten_by_drop() {
        let (publisher, mut subscription) = crate::send_terminal::channel(88, 8);
        let mut receipt = Some(publisher.begin("opaque-device").expect("empty channel"));
        finish_send_receipt(&mut receipt, Outcome::Verified);
        assert!(
            receipt.is_none(),
            "explicit commit consumes the receipt exactly once"
        );
        // A later explicit finish on the already-consumed slot is a no-op, and dropping
        // the empty slot cannot append a second terminal event.
        finish_send_receipt(&mut receipt, Outcome::Unconfirmed);
        drop(receipt);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, 88);
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.events[0].kind, crate::send_terminal::Kind::Started);
        assert_eq!(
            batch.events[1].kind,
            crate::send_terminal::Kind::Finished(Outcome::Verified)
        );
        assert!(subscription.drain().events.is_empty());

        // An uncommitted receipt is closed out only as Unconfirmed by its Drop.
        let mut abandoned = Some(publisher.begin("opaque-device").expect("second operation"));
        drop(abandoned.take());
        assert!(abandoned.is_none());
        let dropped = subscription.drain();
        assert!(!dropped.loss);
        assert_eq!(dropped.events.len(), 2);
        assert_eq!(dropped.events[0].operation, 2);
        assert_eq!(dropped.events[0].sequence, 3);
        assert_eq!(dropped.events[1].sequence, 4);
        assert_eq!(
            dropped.events[1].kind,
            crate::send_terminal::Kind::Finished(Outcome::Unconfirmed)
        );
    }

    #[test]
    fn verified_is_the_only_positive_and_needs_peer_ok_with_matching_nonempty_digests() {
        let all = [
            Outcome::Verified,
            Outcome::PeerRejected,
            Outcome::VerificationFailed,
            Outcome::LocalFailure,
            Outcome::Interrupted,
            Outcome::Unconfirmed,
        ];
        assert_eq!(
            all.iter()
                .filter(|outcome| **outcome == Outcome::Verified)
                .count(),
            1
        );

        let local = [digest(1, 10), digest(2, 20)];
        let matching = peer_ok(local.to_vec());
        assert_eq!(
            observed(Some(&matching), &local, 2),
            Outcome::Verified,
            "peer ok + non-empty complete local digest + exact match"
        );

        // 大小相同、SHA-256 不同。
        let mut wrong_hash = local.to_vec();
        wrong_hash[1].sha256[7] ^= 0x01;
        assert_eq!(
            observed(Some(&peer_ok(wrong_hash)), &local, 2),
            Outcome::VerificationFailed
        );

        // SHA-256 相同、字节数不同。
        let mut wrong_size = local.to_vec();
        wrong_size[0].size += 1;
        assert_eq!(
            observed(Some(&peer_ok(wrong_size)), &local, 2),
            Outcome::VerificationFailed
        );

        // 对端少报一个文件的指纹 / 多报一个文件的指纹。
        assert_eq!(
            observed(Some(&peer_ok(vec![local[0]])), &local, 2),
            Outcome::VerificationFailed
        );
        let mut extra = local.to_vec();
        extra.push(digest(3, 30));
        assert_eq!(
            observed(Some(&peer_ok(extra)), &local, 2),
            Outcome::VerificationFailed
        );

        // 顺序不同不等于同一个指纹表：沿用现有 compare_digests 的逐项比较。
        let reversed = vec![local[1], local[0]];
        assert_eq!(
            observed(Some(&peer_ok(reversed)), &local, 2),
            Outcome::VerificationFailed
        );
    }

    #[test]
    fn peer_rejection_is_peer_rejected_even_when_attached_digests_match_local() {
        let local = [digest(7, 70)];
        let contradictory = peer_rejected(local.to_vec());
        assert_eq!(
            observed(Some(&contradictory), &local, 1),
            Outcome::PeerRejected,
            "peer.ok == false must dominate matching digests"
        );
        assert_eq!(
            observed(Some(&peer_rejected(Vec::new())), &local, 1),
            Outcome::PeerRejected
        );
    }

    #[test]
    fn peer_ok_without_digest_or_unreadable_verdict_is_unconfirmed_not_success() {
        let local = [digest(1, 10)];
        assert_eq!(
            observed(Some(&peer_ok(Vec::new())), &local, 1),
            Outcome::Unconfirmed,
            "verbal ok without any digest is not evidence"
        );
        assert_eq!(
            observed(None, &local, 1),
            Outcome::Unconfirmed,
            "read_result error / timeout / truncated RESULT"
        );
        assert_eq!(observed(None, &[], 0), Outcome::Unconfirmed);
        assert_eq!(
            observed(Some(&peer_ok(Vec::new())), &[], 0),
            Outcome::Unconfirmed
        );
    }

    #[test]
    fn incomplete_local_digest_cannot_be_upgraded_by_a_matching_subset() {
        // 计划两个文件，其中一个本端读盘 / 算哈希失败：只剩第二个的指纹。
        // 对端也只回这一个相同指纹时 compare_digests 会返回 None，但证据不完整。
        let only_second = [digest(2, 20)];
        let partial_peer = peer_ok(only_second.to_vec());
        assert_eq!(
            observed(Some(&partial_peer), &only_second, 2),
            Outcome::LocalFailure,
            "a matching subset must never become Verified for an incomplete local digest"
        );
        assert_eq!(
            observed(Some(&peer_ok(vec![digest(1, 10)])), &[], 1),
            Outcome::LocalFailure
        );
        // 没有任何计划文件时，对端凭空给的指纹也不是本端可核对的证据。
        assert_eq!(
            observed(Some(&peer_ok(vec![digest(1, 10)])), &[], 0),
            Outcome::Unconfirmed
        );
    }

    #[test]
    fn hard_error_is_local_failure_while_local_stop_or_cancel_is_interrupted() {
        let local = [digest(1, 10)];
        let ok = peer_ok(local.to_vec());
        assert_eq!(
            classify_send_outcome(false, false, true, Some(&ok), &local, 1),
            Outcome::LocalFailure,
            "a hard channel error blocks Verified even if a peer verdict later matches"
        );
        assert_eq!(
            classify_send_outcome(
                false,
                false,
                true,
                Some(&peer_rejected(Vec::new())),
                &local,
                1
            ),
            Outcome::LocalFailure
        );
        assert_eq!(
            classify_send_outcome(true, false, false, Some(&ok), &local, 1),
            Outcome::Interrupted,
            "local stop observed by the send loop"
        );
        assert_eq!(
            classify_send_outcome(true, false, true, Some(&ok), &local, 1),
            Outcome::Interrupted,
            "local stop sets the stopped hard error; it is still an interruption"
        );
        assert_eq!(
            classify_send_outcome(false, true, false, Some(&ok), &local, 1),
            Outcome::Interrupted,
            "local/peer cancel flag or control-channel loss before the verdict"
        );
        assert_eq!(
            classify_send_outcome(false, true, true, Some(&ok), &local, 1),
            Outcome::Interrupted
        );
    }

    #[test]
    fn peer_cancel_and_transport_interruption_before_verdict_are_interrupted() {
        let local = [digest(1, 10)];
        assert_eq!(
            observed(Some(&peer_cancelled()), &local, 1),
            Outcome::Interrupted
        );
        assert_eq!(
            classify_send_outcome(false, true, false, None, &[], 0),
            Outcome::Interrupted,
            "control channel lost while waiting for verdict"
        );
        assert_eq!(
            observed(Some(&peer_rejected(Vec::new())), &local, 1),
            Outcome::PeerRejected
        );
        assert_eq!(
            classify_send_outcome(
                true,
                false,
                false,
                Some(&peer_rejected(Vec::new())),
                &local,
                1
            ),
            Outcome::Interrupted,
            "an observed local stop/cancel dominates a later peer rejection"
        );
    }

    #[test]
    fn request_preflight_failures_are_conservatively_classified() {
        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::Interrupted,
        ] {
            let error = std::io::Error::new(kind, "peer went away before request completed");
            assert_eq!(
                classify_send_preflight_error(&error),
                Outcome::Interrupted,
                "{kind:?}"
            );
        }
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::InvalidData,
        ] {
            let error = std::io::Error::new(kind, "no usable request preamble");
            assert_eq!(
                classify_send_preflight_error(&error),
                Outcome::Unconfirmed,
                "{kind:?}"
            );
        }
        let other = std::io::Error::new(std::io::ErrorKind::Other, "malformed request");
        assert_eq!(classify_send_preflight_error(&other), Outcome::Unconfirmed);
    }

    #[test]
    fn receive_cancel_disposition_reflects_only_actual_local_wrap_up() {
        use crate::receive_terminal::CancelDisposition;
        // User chose discard and finish_with returned normally.
        assert_eq!(
            classify_cancel_disposition(false, Some(0)),
            CancelDisposition::IncompleteDiscarded
        );
        assert_eq!(
            classify_cancel_disposition(false, Some(2)),
            CancelDisposition::IncompleteDiscarded
        );
        // Incomplete files were actually kept with resume journals.
        assert_eq!(
            classify_cancel_disposition(true, Some(1)),
            CancelDisposition::IncompleteKept
        );
        // Keep path retained nothing, or finish_with returned an error: the
        // cancellation is still definite, but make no local-file claim.
        assert_eq!(
            classify_cancel_disposition(true, Some(0)),
            CancelDisposition::Acknowledged
        );
        assert_eq!(
            classify_cancel_disposition(true, None),
            CancelDisposition::Acknowledged
        );
        assert_eq!(
            classify_cancel_disposition(false, None),
            CancelDisposition::Acknowledged
        );
    }
}

#[cfg(test)]
mod peer_liveness_tests {
    use super::*;

    #[test]
    fn peer_liveness_only_refreshes_on_real_activity_and_times_out() {
        // 手机切网后旧 TCP 半开：不再有数据块也没有控制帧，必须在时限后判失联，
        // 而不能因为本端还活着轮询就无限期显示“正在传输 0 KB/s”。
        let activity = AtomicU64::new(0);
        let t0 = Instant::now();
        let mut watch = PeerLiveness::new(&activity, t0);
        let limit = Duration::from_secs(12);
        assert!(!watch.is_stale(&activity, limit, t0));
        assert!(!watch.is_stale(&activity, limit, t0 + Duration::from_millis(11_999)));
        assert!(watch.is_stale(&activity, limit, t0 + Duration::from_secs(12)));
        assert!(watch.is_stale(&activity, limit, t0 + Duration::from_secs(30)));

        // 真正收到了数据/控制帧：刷新时刻，不判失联。
        activity.fetch_add(1, Ordering::Relaxed);
        assert!(!watch.is_stale(&activity, limit, t0 + Duration::from_secs(30)));
        assert!(!watch.is_stale(&activity, limit, t0 + Duration::from_secs(41)));
        assert!(watch.is_stale(&activity, limit, t0 + Duration::from_secs(42)));
        assert_eq!(TRANSFER_PEER_TIMEOUT, Duration::from_secs(12));
    }

    #[test]
    fn transfer_peer_watch_reports_stale_after_one_update_more_than_heartbeat() {
        // 与空闲控制通道的 HEARTBEAT_TIMEOUT 同尺度：不能比它更长，否则手机已经
        // 回主页等待了，电脑还挂着旧传输不让重试。手机在传输期间每 ~250ms 发
        // PAUSE_STATE，12 秒窗口足够容纳偶发抖动而不会误伤正常慢速/暂停传输。
        assert!(TRANSFER_PEER_TIMEOUT <= HEARTBEAT_TIMEOUT);
        assert!(TRANSFER_PEER_TIMEOUT >= Duration::from_secs(5));
    }
}
