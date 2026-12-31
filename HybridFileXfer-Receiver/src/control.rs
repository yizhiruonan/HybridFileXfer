//! 发送侧（电脑 → 手机）的暂停 / 中断开关。
//!
//! 接收器是单进程单实例，用全局原子量最省事：界面改，传输线程读。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 暂停发送：send_channel 每领一块前检查，暂停时原地等
pub static PAUSE_SEND: AtomicBool = AtomicBool::new(false);
/// 中断本次发送：send_channel 抛错退出，手机端会看到断线
pub static CANCEL_SEND: AtomicBool = AtomicBool::new(false);
/// 当前是否有一条「手机来拉文件」的发送在进行（界面据此显示按钮）
pub static SENDING: AtomicBool = AtomicBool::new(false);
/// 当前是否正在接收手机推过来的文件（界面据此显示暂停按钮）
pub static RECEIVING: AtomicBool = AtomicBool::new(false);
/// 「电脑 → 手机」这一轮点名给了哪台设备（串号）；空 = 没点名（谁先来谁取走）。
///
/// 为什么需要它：发送方向的进度只有**全局**那一份 PROGRESS（session.rs 的 mark_sent
/// 写的就是它，会话层并不知道自己在跟哪台手机说话），于是「另一台手机在拉文件」和
/// 「这台手机在拉文件」在界面看来一模一样 —— 两台都连着时，只往其中一台投任务，
/// 另一台的传输窗口也会冒出来显示同一组数字（真机：红米那个窗口亮成「正在传输 0 B」）。
/// 这里记下目标串号，界面就能把「不是这一轮的主角」的窗口按住不动。
static SEND_TARGET: std::sync::LazyLock<std::sync::Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// 记下这一轮推送的目标设备（None = 没点名，任何一台都可能是主角）
pub fn set_send_target(serial: Option<&str>) {
    if let Ok(mut g) = SEND_TARGET.lock() {
        *g = serial.map(|s| s.to_string());
    }
}

/// 这一轮推送是不是点名给了这台设备；没点名时一律返回 true（不知道就别乱挡）
pub fn send_target_is(serial: &str) -> bool {
    match SEND_TARGET.lock() {
        Ok(g) => match g.as_deref() {
            None => true,
            Some(t) => t.is_empty() || t == serial,
        },
        Err(_) => true,
    }
}
/// 手机端最近一次上报的暂停闸门状态（观测镜像，供界面/诊断读取）。
///
/// 它**不再直接决定**本机暂停：手机上报的既有用户操作，也有 Android 对电脑先前
/// PAUSE_REPLY 的滞后回声。真正的仲裁在下面的 `PauseSync` 里，只有确认过的远端
/// 变化才会改 `PAUSE_SEND`；`set_phone_paused` 仅为兼容旧调用保留。
pub static PHONE_PAUSED: AtomicBool = AtomicBool::new(false);
/// 手机上取消时选了「不保留进度」（CANCEL_DISCARD）：收尾时把这次写到一半的文件
/// 和 `.hfxpart` 续传记录一起删掉，下次同一个文件从头传。
///
/// 用全局原子量而不是给 handle_receive 加参数：取消这一帧可能在任何时候到
/// （传输中、收尾算校验时、甚至传输线程都退出了才到），收到的那一处只管置位，
/// 由收尾的 finish_with 一次性消费。每次接收开始（ReceivingGuard::begin）都会清掉，
/// 不会把上一次的选择带到下一次。
pub static DISCARD_PARTIAL: AtomicBool = AtomicBool::new(false);
/// 「取消接收」这次请求是否**已经受理过**（幂等闸门）。
///
/// 用户可能连点两下「取消 → 保留」：第一下置好取消标志后，接收线程还要退出、
/// 收尾写日志、重建传输通道，这中间 RECEIVING 仍然是 true，界面上那颗「取消」
/// 还看得见。第二下如果照旧置位，就会在「已取消、控制通道正在重建」的状态下
/// 再插一次选择，和手机端正在做的重建握手抢帧序 —— 手机端报
/// `unexpected control frame while waiting for RESULT`，电脑端这边却显示"可续传"。
///
/// 所以第二次点击一律忽略：状态机是 Idle → Requested（一次性），
/// 由 ReceivingGuard（每次接收开始）和 reset() 复位。
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 这一轮取消的 {@code CANCEL} 帧是否已经写进控制通道（保证只写一帧）。
///
/// 取消要通知手机端，而通知的时机有两处：等待循环里一发现取消（越早越好）、
/// 以及收尾后的 {@code rebuild_transfers}（兜底）。两处都写就成了两帧 CANCEL，
/// 而手机端此时正在做重建握手 —— 多出来的一帧会被它当成"未知指令"或者被
/// 下一个读循环吃走，帧序一乱整条会话就废。用 swap 抢一个名额：谁先谁写。
static CANCEL_FRAME_SENT: AtomicBool = AtomicBool::new(false);

// ===================== 本机意图 / 单飞广播 / 手机回声仲裁 =====================
//
// 线上只有 PAUSE_STATE(手机闸门实际状态 h) 和 PAUSE_REPLY(电脑广播的命令 C) 两种帧，
// 没有序号或 ack。Android 每 ~250ms 上报自己的暂停闸门；控制通道的单读线程每收到一个
// PAUSE_REPLY，只要 bool 和 lastPcPaused 不同就改闸门（applyPcPause）。所以如果电脑每条
// 回包都写最新本地点按值，连续点击会在通道里排出一串交替回包，手机逐个应用后再把滞后
// 状态当心跳报回来；旧实现又把每个变化的回声写回 PAUSE_SEND/回给手机，形成延迟反馈振荡
// （r8 最后一次按钮后仍有 119 对「手机端暂停/继续」回声直到传完）。
//
// 这里采用「本地生效闸门 P」与「单飞广播命令 C」分离：
//   P = pc_paused，立即跟随 pause(on)，同步到 PAUSE_SEND，界面/引擎热循环/UI 只读它；
//   C = command，PAUSE_REPLY 里真正写给手机的值。C 任意时刻只有一个目标，重复发同一值
//       对已确认的 Android 是 no-op，绝不交替。
//
// 状态机不变量：
//   1. 本地 `pause(on)` 只在 P 实际变化时更新 P 与 last_local_change，并立即更新
//      PAUSE_SEND；短于 LOCAL_CLICK_HOLD(300ms) 的连点被合并，其间仍回已确认的旧 C。
//   2. C 单飞：没有在途广播时，心跳报告 h==C 且距最后一次本地点击已满 300ms，若 P!=C
//      才令 C:=P 进入 pending；pending 期间无论新点击怎么改 P、旧心跳怎么报，都不改 C。
//      只有手机首次报告 h==C 才确认并清 pending；若此时 P 又不同，再按上面的保持规则开
//      下一轮。因此线上回包只会出现「已确认旧值重复 → 新值重复」，队列深度只增加延迟。
//   3. 没有 pending、C 是已确认命令时，单飞协议内 h!=C 只可能是手机用户直接改了自己的
//      闸门（手机本地暂停/继续不改 lastPcPaused，PC 若永远回旧 C 会被 Android 当同值忽略
//      而永久分歧）；跨轮残留的短暂旧值也靠同一确认窗口吸收。
//      确认窗口：连续 REMOTE_CONFIRM_BEATS(3) 拍且跨越 REMOTE_CONFIRM_WINDOW(500ms) 的
//      一致相反报告后，直接接受 P:=h、C:=h（此时手机已稳定在新状态）并记一次真实远端变化。
//      等待确认期间仍回原稳定 C；真实手机本地操作时 Android 的 lastPcPaused==C，会忽略
//      这个回包，不会把用户刚做的操作盖回去。短暂旧回声达不到多拍+窗口。
//   4. pending 中 h==C 是回声确认；h!=C 是尚未收到新 C 的旧回声，或手机用户在新命令
//      生效后又本地切回了旧值（此时 lastPcPaused==C，会忽略 C 的重复回包）。只有真实收到
//      的矛盾报告才计时：连续 PEER_OVERRIDE_BEATS(4) 拍且自第一拍矛盾起跨越
//      PEER_OVERRIDE_WINDOW(1000ms) 仍为旧值，就放弃本次广播 P:=h、C:=h 并清 pending；
//      手机沉默本身不改任何状态。这同时覆盖了「驱动期间手机本地反向操作」的让位。
//   5. 取消/清理：cancel/reset 把 P、C 都清回 false，cancelled 期间迟到帧只观测并回 false；
//      ReceivingGuard/SendingGuard 结束后 RECEIVING/SENDING 均无归属，空闲心跳仍逐帧回 C
//      (reset 后是 false)，但绝不改 P、也不累计远端确认，残余心跳不会再把 CPUI 拉回暂停。
//      跨轮旧回包无法从对端队列撤回：reset 后新轮/空闲都从 C=false 重复广播，旧 pending 的
//      相反值只可能在新一轮作为短暂回声出现，靠确认窗口吸收；见 reset/文件末尾残余边界说明。
//
// 状态机是纯数据结构：`Instant` 全由调用方传入，单元测试可确定性地推进时钟；
// 全局实例由 `PAUSE_SYNC` 互斥保护，热路径 `paused()` 仍只读 PAUSE_SEND 原子量、无锁。

/// 最后一次本地点击后至少安静这么久才把最终 P 广播给手机；短于它的连点合并成一次。
/// 300ms 比 Android 250ms 心跳略长：落在两次心跳之间的连续点击不会各占一个回包。
pub(crate) const LOCAL_CLICK_HOLD: Duration = Duration::from_millis(300);
/// 被动确认手机真实本地操作所需的最少连续相反心跳数。
pub(crate) const REMOTE_CONFIRM_BEATS: u32 = 3;
/// 被动确认手机真实本地操作所需的最短时间跨度（约两个 250ms 心跳周期）。
pub(crate) const REMOTE_CONFIRM_WINDOW: Duration = Duration::from_millis(500);
/// pending 广播期间，连续收到相反心跳至少这么多拍才判定手机在本地反向接管。
pub(crate) const PEER_OVERRIDE_BEATS: u32 = 4;
/// pending 让位窗口：从第一拍**实际收到的**相反报告起算；250ms 心跳下 4 拍只有 750ms，
/// 加上本窗口后通常要连续多拍仍为旧值才考虑让位。留出约 2s 给仍在路上的新命令回包，
/// 避免把正常的慢确认误判为手机反向操作。手机沉默不计时、不改状态。
pub(crate) const PEER_OVERRIDE_WINDOW: Duration = Duration::from_millis(2000);
/// Once a slow pending command had to yield, a user's retry during the drain is
/// given a longer unconfirmed window before yielding again. The window doubles
/// per yield up to this ceiling, so retries on a consistently slow link can
/// still reach the phone while a genuine local override is still eventually
/// respected. A successful ack/reset restores the normal window.
pub(crate) const MAX_PENDING_OVERRIDE_WINDOW: Duration = Duration::from_millis(16_000);
/// 上一轮结束/取消时已广播过 true（或仍有单飞广播未确认/被放弃的回声）的话，新轮
/// 开始后的这段排空保护期内不把手机上报的 true 当作真实暂停候选：上一轮晚到的
/// PAUSE_REPLY(true) 可能让刚重置为 false 的新轮 phone gate 短暂变真。PC 会继续每帧
/// 回 false 把它纠正。取 4s，覆盖已验证的 2.6s 慢回包并留余量；极慢链路超过保护期
/// 仍属于无序号单 bit 协议的残余边界。
pub(crate) const RELEASE_DRAIN_GRACE: Duration = Duration::from_millis(4000);
/// 放弃一次超时未确认的广播后进入排空观察：优先等「被放弃的新值回声 → 旧值确认」；
/// 如果手机是真实本地反向接管、不会再把新值报回来，则在无分歧稳定这么久后恢复跟随。
pub(crate) const SETTLE_QUIET_FALLBACK: Duration = Duration::from_millis(5000);

/// 一次 PAUSE_STATE 观测的仲裁结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PauseObservation {
    /// 观测完成后本机生效的暂停状态 P（已由全局封装同步到 `PAUSE_SEND`）。
    pub pc_paused: bool,
    /// 这一帧手机上报的闸门状态 h（对应 `PHONE_PAUSED` 观测镜像）。
    pub phone_reported: bool,
    /// 仅当这一帧**确认并实际改变**了生效暂停位（真实远端接管/让位），或取消确认框的
    /// 自动暂停已在保留 P=true 的情况下被真实手机暂停**接管来源**（`Some(true)`）：
    /// `Some(新状态)`。本地意图的确认、pending 的 ack、过期回声、取消/空闲期间的帧都是
    /// `None`，调用方不得据此报「手机端暂停/继续」。
    pub remote_applied: Option<bool>,
    /// 这一帧 PAUSE_REPLY 必须写出的命令 C（不是 `paused()` 的 P）。
    /// C 单飞且不随本地点击即时变化，所以观测返回后即使界面又点了一下，本帧写它仍正确。
    pub reply: bool,
}

/// 取消确认框自动暂停的释放结果（由 `end_cancel_dialog_pause` 返回给宿主）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogPauseRelease {
    /// 自动暂停仍由本 dialog 持有、且没有手机暂停证据：已把 P 恢复为 false。
    /// 不直接改 C；若 C 与 P 不同，按正常 LOCAL_CLICK_HOLD / 单飞规则随后广播。
    Resumed,
    /// 保持暂停：手机已确认暂停、手机暂停候选正在形成，或本机手动暂停已接管。
    /// 若因「未确认的手机暂停候选正在形成」返回，本 dialog 令牌已消费但核心保留内部
    /// Releasing 观望：手机回到 false 自动恢复运行；持续 true 确认则保持真实远端暂停。
    LeftPaused,
    /// 当前没有 dialog hold（已结束、被手动操作/reset/cancel/远端恢复清掉）：什么也没改。
    Stale,
}

/// 当前取消确认框自动暂停的来源归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialogHold {
    /// P=true 完全由 dialog 本地冻结引入；C 没有因它改变，仍由本机正常单飞规则决定。
    Owned,
    /// dialog 打开期间手机持续上报暂停并已按 3 拍/500ms 确认为真实远端暂停：
    /// P=true 的来源已是手机，dialog 不能再自动恢复。
    TakenOver,
    /// 宿主已调用过一次 end：当时只有尚未确认的手机暂停候选，故返回 LeftPaused 并请求
    /// 继续观望；宿主令牌已消费（再调 end 为 Stale）。这里保留内部 hold 阻止广播，直到
    /// 手机回到 C=false 清掉候选（自动恢复 P=false/dialog=None），或持续 true 确认为真实
    /// 远端接管（P=C=true 保持暂停，hold 交给已确认的远端来源）。
    Releasing,
}

/// 手机连续上报的、与当前已确认命令 C 不同的状态，正在等待确认。
#[derive(Clone, Copy, Debug)]
struct RemoteCandidate {
    value: bool,
    beats: u32,
    since: Instant,
}

/// 确定性的暂停仲裁状态机。所有方法只读/改自身字段，不碰全局原子量。
#[derive(Clone, Copy, Debug)]
pub(crate) struct PauseSync {
    /// 本机生效闸门 P：立即跟随本地意图或已确认的远端操作，镜像到 PAUSE_SEND。
    pc_paused: bool,
    /// 唯一在发给手机的广播命令 C；PAUSE_REPLY 每帧写它。
    command: bool,
    /// 取消已受理：保持释放，迟到帧只观测不改 P，直到 reset 开启下一轮。
    cancelled: bool,
    /// 本机最后一次**实际改变** P 的时刻（同值调用不刷新）。
    last_local_change: Instant,
    /// Some = 新命令 C 已广播、尚未得到手机 h==C 确认（单飞中）。
    pending_since: Option<Instant>,
    /// pending 中连续收到 h!=C 的拍数与首拍时刻（只由真实收到的矛盾帧推进）。
    mismatch_beats: u32,
    mismatch_since: Option<Instant>,
    /// 无 pending 时，手机连续上报的 h!=C 候选。
    remote_candidate: Option<RemoteCandidate>,
    /// 上一轮释放后，新轮开始阶段的旧 true 回包排空保护截止时刻。
    release_drain_until: Option<Instant>,
    /// 超时放弃广播后的排空观察起点；期间忽略旧新值交替回声，不累计远端候选。
    settle_since: Option<Instant>,
    /// 排空观察期间是否先看到了被放弃的新值上报（说明手机仍有旧回包在途）。
    settle_saw_divergence: bool,
    /// Timeout used for the current/next unconfirmed local broadcast. Starts at
    /// PEER_OVERRIDE_WINDOW and doubles after each yield (bounded), so a retry
    /// on a slow link is not immediately abandoned by the same latency.
    pending_override_window: Duration,
    /// 取消确认框的本地自动暂停 hold。只冻结 P=true，**不**把 C 置 true、不启动广播；
    /// 因此不会制造 pending，也不受 pending 超时让位影响，更不会把手机本地暂停吞并成
    /// 普通本机命令。手动 pause()/reset/cancel/远端真实恢复都会清掉它。
    dialog: Option<DialogHold>,
}

impl PauseSync {
    /// 初始一致态：双方都未暂停，P=C=false，无在途广播/候选。
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            pc_paused: false,
            command: false,
            cancelled: false,
            last_local_change: now,
            pending_since: None,
            mismatch_beats: 0,
            mismatch_since: None,
            remote_candidate: None,
            release_drain_until: None,
            settle_since: None,
            settle_saw_divergence: false,
            pending_override_window: PEER_OVERRIDE_WINDOW,
            dialog: None,
        }
    }

    fn clear_observations(&mut self) {
        self.mismatch_beats = 0;
        self.mismatch_since = None;
        self.remote_candidate = None;
    }

    /// 清回初始一致态（接收/发送开始与结束、空闲清理都走这里）。
    pub(crate) fn reset(&mut self, now: Instant) {
        // A reset cannot retract PAUSE_REPLY(true) frames already queued on the
        // control channel. Remember that they may still be in flight and keep
        // the new round's true reports quarantined while we repeat false.
        let previous_command = self.command;
        let had_pending = self.pending_since.is_some();
        // A timed-out broadcast may already have reset C/P to false while its
        // abandoned true replies are still in flight; settling must also arm
        // the release guard so those frames cannot poison the next round.
        let had_settle = self.settle_since.is_some();
        let inherited = self.release_drain_until.filter(|until| *until > now);
        let armed =
            (previous_command || had_pending || had_settle).then(|| now + RELEASE_DRAIN_GRACE);
        self.release_drain_until = match (inherited, armed) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.pc_paused = false;
        self.command = false;
        self.cancelled = false;
        self.last_local_change = now;
        self.pending_since = None;
        self.pending_override_window = PEER_OVERRIDE_WINDOW;
        self.settle_since = None;
        self.settle_saw_divergence = false;
        // reset/cancel 无论来源一律清掉取消确认框的本地 hold；它从未广播过自己的 true，
        // 因此不需要为它设置 release drain（上面的 armed 只看真实的 C/pending/settle）。
        self.dialog = None;
        self.clear_observations();
    }

    /// 取消受理：P、C 释放为 false 并停止仲裁；迟到心跳只观测、不能把控制位翻起来。
    pub(crate) fn cancel(&mut self, now: Instant) {
        self.reset(now);
        self.cancelled = true;
    }

    /// 本机意图（界面/宿主/限速测试调用的 `pause(on)`）：只改 P 与最后点击时刻，
    /// **不直接改 C**。返回 P 是否实际变化；同值调用幂等，不刷新保持窗口。
    pub(crate) fn local_command(&mut self, on: bool, now: Instant) -> bool {
        if self.cancelled {
            return false;
        }
        // 任何手动 pause()/local_command 都优先取得暂停来源：即使 on 与当前 P 相同
        // （例如 dialog 自动暂停期间又显式 pause(true)），也清掉 dialog hold 归手动。
        // 返回值仍只表示 P 是否实际变化，保持旧 API 语义。
        let took_over_dialog = self.dialog.take().is_some();
        if on == self.pc_paused {
            if took_over_dialog {
                // P 保持 true 但现在是手动暂停；不刷新 last_local_change（P 没变）。
                debug_assert!(on);
            }
            return false;
        }
        self.pc_paused = on;
        self.last_local_change = now;
        // A new local intent supersedes any remote candidate collected before
        // it. In particular P->pause->resume inside one hold window must not be
        // overridden by the third stale report of the earlier candidate. If a
        // command is already in flight its old mismatch clock also restarts so
        // a click near the timeout cannot inherit an almost-expired window.
        if self.pending_since.is_some() {
            self.mismatch_beats = 0;
            self.mismatch_since = None;
        } else {
            self.remote_candidate = None;
        }
        true
    }

    /// 取消确认框打开时的本地自动暂停：只冻结 P=true，不碰 C/pending/候选。
    ///
    /// 若已暂停（手动、已确认手机暂停、已有 dialog）则返回 false，什么都不改；否则返回
    /// true 并进入 [DialogHold::Owned]。`last_local_change` 记为 now，但 dialog hold 存在期间
    /// [Self::maybe_start_broadcast] 一律不启动广播，因此不会因为 P!=C 自动发出 C=true。
    pub(crate) fn begin_dialog_pause(&mut self, now: Instant) -> bool {
        if self.cancelled || self.pc_paused || self.dialog.is_some() {
            return false;
        }
        self.pc_paused = true;
        self.dialog = Some(DialogHold::Owned);
        self.last_local_change = now;
        // 明确不动 self.command / pending_since / mismatch_* / settle_* /
        // release_drain_until / remote_candidate：先到的手机暂停候选原样保留，
        // 后续心跳继续按现有 3 拍/500ms 累计并确认来源接管。
        true
    }

    /// 结束取消确认框的自动暂停 hold，并按**当前来源**决定是否恢复本地生效位。
    ///
    /// 宿主令牌每次最多消费一次：Owned/TakenOver 首次 end 后令牌即消费；Releasing 是
    /// 首次 end 遇到未确认 true 候选后留下的内部观望 hold，再调 end 只返回 Stale 且不改它。
    /// 不直接改 C（false 的广播交给正常 HOLD / 单飞 / idle 规则）。Resumed 时更新
    /// `last_local_change=now`，让后续若 C 仍需跟随 false，也经过正常 300ms 保持窗口。
    pub(crate) fn end_dialog_pause(&mut self, now: Instant) -> DialogPauseRelease {
        match self.dialog {
            None => DialogPauseRelease::Stale,
            // 宿主令牌已消费；内部观望仍在继续，第二次 end 不得提前清掉它。
            Some(DialogHold::Releasing) => DialogPauseRelease::Stale,
            Some(DialogHold::TakenOver) => {
                self.dialog = None;
                DialogPauseRelease::LeftPaused
            }
            Some(DialogHold::Owned) => {
                if !self.pc_paused {
                    // 防御性不变量：Owned 正常情况下 P 必为 true；若其它路径已把 P 放开，
                    // 不能再把已经运行的传输「恢复」一次，但 hold 已清，按过期处理。
                    self.dialog = None;
                    return DialogPauseRelease::Stale;
                }
                if self.remote_candidate.is_some_and(|c| c.value) {
                    // 关键：手机暂停只是候选、尚未确认时宿主就点了 Continue。不能立即把
                    // P 恢复并清 hold——否则下一拍 phone 回到 false 会清候选，而 P!=C 已过
                    // 保持窗，maybe_start_broadcast 会把 C=true 广播出去，把刚恢复的手机
                    // 重新暂停。这里只把内部状态改为 Releasing，保留 hold 阻止广播，
                    // 返回 LeftPaused（宿主令牌已消费），继续观望：
                    //   * phone 回到 C=false 清候选 → 自动恢复 P=false、dialog=None；
                    //   * phone 持续 true 按 3 拍/500ms 确认 → 交给真实远端暂停，P=C=true。
                    self.dialog = Some(DialogHold::Releasing);
                    return DialogPauseRelease::LeftPaused;
                }
                self.dialog = None;
                self.pc_paused = false;
                self.last_local_change = now;
                DialogPauseRelease::Resumed
            }
        }
    }

    /// 无 pending 时决定是否开始下一轮单飞广播：P!=C 且最后一次点击已安静满
    /// LOCAL_CLICK_HOLD。只有收到心跳观测时调用（回包只在观测时写）。
    fn maybe_start_broadcast(&mut self, now: Instant) {
        if self.cancelled
            || self.dialog.is_some()
            || self.pending_since.is_some()
            || self.pc_paused == self.command
        {
            return;
        }
        if now.saturating_duration_since(self.last_local_change) < LOCAL_CLICK_HOLD {
            return;
        }
        self.command = self.pc_paused;
        self.pending_since = Some(now);
        self.mismatch_beats = 0;
        self.mismatch_since = None;
        self.remote_candidate = None;
    }

    /// 收到一帧手机 PAUSE_STATE 的 bool 载荷。`owned` = 当前有活跃收发归属
    /// （RECEIVING 或 SENDING）；没有归属时只观测、每帧回当前 C，绝不改 P/C/计时。
    pub(crate) fn observe(&mut self, phone: bool, now: Instant, owned: bool) -> PauseObservation {
        if self.cancelled {
            return PauseObservation {
                pc_paused: false,
                phone_reported: phone,
                remote_applied: None,
                reply: false,
            };
        }
        if !owned {
            self.clear_observations();
            return PauseObservation {
                pc_paused: self.pc_paused,
                phone_reported: phone,
                remote_applied: None,
                reply: self.command,
            };
        }
        if let Some(since) = self.settle_since {
            // We abandoned an unconfirmed broadcast and now repeat the old,
            // observed phone value. Late replies carrying the abandoned value
            // can still make the phone report it back: never treat those as a
            // new remote intent. Seeing the abandoned value followed by our
            // repeated old value proves (FIFO control channel) that the old
            // queue has drained. A phone which genuinely overrode locally never
            // reports the abandoned value again, so fall back to following it
            // after a quiet grace with no divergence.
            let elapsed = now.saturating_duration_since(since);
            if phone != self.command {
                self.settle_saw_divergence = true;
            }
            if (elapsed >= SETTLE_QUIET_FALLBACK && !self.settle_saw_divergence)
                || (self.settle_saw_divergence && phone == self.command)
            {
                self.settle_since = None;
                self.settle_saw_divergence = false;
                self.clear_observations();
            }
            return PauseObservation {
                pc_paused: self.pc_paused,
                phone_reported: phone,
                remote_applied: None,
                reply: self.command,
            };
        }
        // Start a held local broadcast as soon as its quiet window has elapsed,
        // even if this heartbeat still reports a different (possibly genuine
        // remote) value. The new command stays single-flight until acknowledged.
        self.maybe_start_broadcast(now);
        let mut remote_applied = None;
        if self.pending_since.is_some() {
            if phone == self.command {
                // 手机闸门已等于本轮广播的新命令：单飞确认。若 P 在 pending 期间又变过且
                // 已安静满保持窗口，可以立刻开下一轮；否则先后续回当前 C。
                self.pending_since = None;
                self.mismatch_beats = 0;
                self.mismatch_since = None;
                self.pending_override_window = PEER_OVERRIDE_WINDOW;
                self.maybe_start_broadcast(now);
            } else {
                // 仍是旧值：可能只是尚未应用新 C 的旧回声，也可能是手机用户在本机闸门上
                // 又切回旧值后忽略了 C 的重复回包。只累计真实收到的矛盾拍，绝不改 P。
                self.mismatch_beats = self.mismatch_beats.saturating_add(1);
                let since = *self.mismatch_since.get_or_insert(now);
                if self.mismatch_beats >= PEER_OVERRIDE_BEATS
                    && now.saturating_duration_since(since) >= self.pending_override_window
                {
                    // Sustained contradiction: give up this unconfirmed
                    // broadcast and repeat the value the phone reports. Do not
                    // claim a confirmed remote action here. Replies already in
                    // flight may still carry the abandoned value; enter a drain
                    // observation instead of following those echoes as new
                    // remote toggles (which used to restart the oscillation).
                    self.command = phone;
                    // Dialog 的自动暂停只冻结本地 P：即使某个更早的本机广播在途超时
                    // 让位，也不能把 dialog 冻结的 P=true 撤销；待 dialog 结束后再由
                    // 正常规则决定。没有 dialog 时保持原 let-go 语义。
                    if self.dialog.is_none() {
                        self.pc_paused = phone;
                    }
                    self.pending_since = None;
                    self.pending_override_window = self
                        .pending_override_window
                        .saturating_mul(2)
                        .min(MAX_PENDING_OVERRIDE_WINDOW);
                    self.clear_observations();
                    self.settle_since = Some(now);
                    self.settle_saw_divergence = false;
                }
            }
        } else if phone == self.command {
            // 手机与已确认命令 C 一致：收回任何尚未确认的远端候选；
            // 若本地 P 已安静满保持窗口且有不同意图，本帧开始新广播并回新 C。
            self.remote_candidate = None;
            // A fresh stable heartbeat starts a new override budget. Earlier
            // yields must not make a later deliberate phone resume wait for a
            // doubled timeout once both sides are already agreed again.
            self.pending_override_window = PEER_OVERRIDE_WINDOW;
            if self.dialog == Some(DialogHold::Releasing) {
                // 宿主已请求 Continue 观望，现在手机回到了已确认的 C(此时必为 false)：
                // 手机暂停证据消失，自动解除 dialog 冻结的 P，hold 也一并清掉。
                // 本帧仍在 maybe_start_broadcast 之后，因此本帧不会广播；释放后 P=C=false。
                self.dialog = None;
                self.pc_paused = false;
                self.last_local_change = now;
            }
            self.maybe_start_broadcast(now);
        } else {
            // 没有 pending，C 是已确认的。h!=C 只剩手机用户直接改了自己的闸门；
            // 等待多拍+窗口确认期间仍回旧 C（手机本地操作不会被提前盖掉）。
            if self.release_drain_until.is_some_and(|until| now < until) {
                // A previous round's PAUSE_REPLY(true) may still be queued.
                // New-round true reports are quarantined while we answer false.
                self.remote_candidate = None;
            } else {
                let candidate = match self.remote_candidate {
                    Some(mut c) if c.value == phone => {
                        c.beats = c.beats.saturating_add(1);
                        c
                    }
                    _ => RemoteCandidate {
                        value: phone,
                        beats: 1,
                        since: now,
                    },
                };
                if candidate.beats >= REMOTE_CONFIRM_BEATS
                    && now.saturating_duration_since(candidate.since) >= REMOTE_CONFIRM_WINDOW
                {
                    // 手机真实本地操作已稳定：P 与 C 一起跟随它，并清掉确认计时。
                    let was = self.pc_paused;
                    let mut source_takeover = false;
                    if phone {
                        match self.dialog {
                            Some(DialogHold::Owned) => {
                                // 手机在自己的闸门上真实暂停：即使 P 早已被 dialog 冻结为
                                // true，也把暂停来源交给手机，dialog 从此不能自动恢复。
                                // remote_applied=Some(true) 向日志说明「这是真实手机暂停」
                                // 而不是 dialog 自己的本地冻结。
                                self.dialog = Some(DialogHold::TakenOver);
                                source_takeover = true;
                            }
                            Some(DialogHold::Releasing) => {
                                // 已请求 Continue 观望期间手机仍持续暂停并达到 3 拍/500ms：
                                // 观望结束，来源确是手机；宿主令牌早已消费，清内部 hold。
                                // P=C=true 是已确认的远端暂停，不会触发任何自动广播。
                                self.dialog = None;
                                source_takeover = true;
                            }
                            _ => {}
                        }
                    } else if self.dialog.is_some() {
                        // 真实远端恢复 false 推翻了 dialog 自动暂停（或已接管的手机暂停）：
                        // 手机已在运行，dialog hold 过期，绝不允许 end 时再声称自动恢复。
                        self.dialog = None;
                    }
                    self.pc_paused = phone;
                    self.command = phone;
                    self.pending_since = None;
                    self.pending_override_window = PEER_OVERRIDE_WINDOW;
                    self.clear_observations();
                    if was != phone || source_takeover {
                        remote_applied = Some(phone);
                    }
                } else {
                    self.remote_candidate = Some(candidate);
                }
            }
        }
        PauseObservation {
            pc_paused: self.pc_paused,
            phone_reported: phone,
            remote_applied,
            reply: self.command,
        }
    }
}

/// 进程级唯一仲裁器。与 PAUSE_SEND/PHONE_PAUSED 的更新在同一把锁内完成；
/// 读暂停位的热循环只做原子 load，永不拿这把锁。
static PAUSE_SYNC: LazyLock<Mutex<PauseSync>> =
    LazyLock::new(|| Mutex::new(PauseSync::new(Instant::now())));

fn with_pause_sync<R>(f: impl FnOnce(&mut PauseSync) -> R) -> R {
    // 仲裁段不执行 I/O、不调用外部代码，正常不会 panic；即便锁被毒化也要继续服务连接。
    let mut guard = PAUSE_SYNC
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// 本机（界面按钮、CPUI 宿主或限速测试）改暂停意图：P 立即生效并写入 PAUSE_SEND，
/// 广播 C 由下一次心跳观测按单飞/保持规则推进。同值调用幂等。
pub fn pause(on: bool) {
    // The limiter no longer banks idle time, so pausing one transfer must not
    // erase the aggregate reservations of other devices.
    with_pause_sync(|sync| {
        sync.local_command(on, Instant::now());
        PAUSE_SEND.store(sync.pc_paused, Ordering::Relaxed);
    });
}

/// 打开取消确认框时调用：只做**本地**自动暂停（冻结 P=true），不向手机广播 C=true。
///
/// 返回 true 表示本次调用安装了一个由该 dialog 拥有的 hold；宿主必须记住这个 token，并在
/// Continue/Esc/关闭标题栏时**恰好调用一次** [end_cancel_dialog_pause]。返回 false 表示进入
/// 时已经暂停（手动/已确认手机/已有 dialog），本次没有安装新 hold、也没有改任何状态；
/// 宿主对 owns=false 的令牌不应调用 end（否则已有 dialog 的 hold 可能被误释放）。
pub fn begin_cancel_dialog_pause() -> bool {
    with_pause_sync(|sync| {
        let began = sync.begin_dialog_pause(Instant::now());
        PAUSE_SEND.store(sync.pc_paused, Ordering::Relaxed);
        began
    })
}

/// 结束本 dialog 的自动暂停 hold，由核心按暂停来源决定是否释放；不直接改广播命令 C。
///
/// * `Resumed`：P 仍仅由本 dialog 引入、且没有手机暂停确认/候选；P 已恢复 false，
///   若 C 仍需跟随 false，由正常 300ms 保持 / 单飞 / idle 规则随后广播。
/// * `LeftPaused`：手机已确认暂停、手机暂停候选正在形成，或手动暂停已接管；P 保持 true。
/// * `Stale`：本 dialog 的宿主令牌不存在/已消费——已经结束，或被手动 pause()/cancel/reset/
///   远端真实恢复清掉；也包括首次因未确认候选返回 LeftPaused 后的内部 Releasing 观望，
///   此时再调 end 只返回 Stale、不清内部观望也不改 P。
/// 每次调用最多消费一次宿主令牌；连续第二次调用返回 `Stale` 且不再改 P。
pub fn end_cancel_dialog_pause() -> DialogPauseRelease {
    with_pause_sync(|sync| {
        let release = sync.end_dialog_pause(Instant::now());
        PAUSE_SEND.store(sync.pc_paused, Ordering::Relaxed);
        release
    })
}

pub fn paused() -> bool {
    PAUSE_SEND.load(Ordering::Relaxed)
}

/// 收到一帧手机 PAUSE_STATE 的 bool 载荷：更新观测镜像、推进单飞仲裁；只有远端真实
/// 接管改变了 P 才更新 PAUSE_SEND。返回的 `reply` 是本帧必须写给手机的 C；
/// `remote_applied` 只在真实远端变化生效时为 Some，回声确认/确认中/空闲均为 None。
pub fn observe_phone_pause(phone: bool) -> PauseObservation {
    let owned = RECEIVING.load(Ordering::Relaxed) || SENDING.load(Ordering::Relaxed);
    with_pause_sync(|sync| {
        let observation = sync.observe(phone, Instant::now(), owned);
        PHONE_PAUSED.store(phone, Ordering::Relaxed);
        PAUSE_SEND.store(observation.pc_paused, Ordering::Relaxed);
        observation
    })
}

/// 受理取消（本机或手机发起）：控制位立即释放，仲裁清回初始一致态并进入「已取消」；
/// 之后迟到的心跳/回声只会被观测，不能把暂停位翻回来，也不会累计远端确认。
/// 下一轮开始或收尾的 `reset()` 清除取消态。
pub fn cancel() {
    with_pause_sync(|sync| {
        sync.cancel(Instant::now());
        PAUSE_SEND.store(false, Ordering::Relaxed);
        PHONE_PAUSED.store(false, Ordering::Relaxed);
        CANCEL_SEND.store(true, Ordering::Relaxed);
    });
}

/// 电脑端「当前文件」卡片上点「取消」时，用户在确认框里选的这一项。
///
/// 和手机端那套（CANCEL_DISCARD + Receiver::finish_with(keep_incomplete)）是同一份语义，
/// 只是选择权在电脑这边：选项直接写进 DISCARD_PARTIAL，收尾的 finish_with 照旧去读。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CancelChoice {
    /// 保留进度：半截文件 + .hfxpart 续传记录都留着，下次同一个文件接着传
    Keep,
    /// 不保留进度：删掉没传完的文件和续传记录，下次同一个文件从头传
    Discard,
}

impl CancelChoice {
    /// 传给 Receiver::finish_with 的 keep_incomplete 参数
    pub fn keep_incomplete(self) -> bool {
        matches!(self, CancelChoice::Keep)
    }
}

/// 电脑端点了「取消」并在确认框里做了选择：先记下选择，再置取消标志。
///
/// 顺序不能反：选择是收尾（handle_receive 里的 finish_with）才读的，
/// 先写选择再置取消，收尾时一定读得到；反过来会有一瞬间「已经是取消了、
/// 选择还是上一轮的」。
///
/// **幂等**：没有正在进行的接收、或者这次取消已经受理过（收尾 / 重建还没做完
/// 时用户又点了一下），直接返回 false —— 不置任何标志、不写任何帧。
/// 调用方（GUI）据此复用上一次的结果，而不是当成一次新的取消。
pub fn cancel_receive(choice: CancelChoice) -> bool {
    if !receiving() {
        return false;
    }
    if CANCEL_REQUESTED.swap(true, Ordering::Relaxed) {
        return false;
    }
    set_discard_partial(!choice.keep_incomplete());
    cancel();
    true
}

/// 发送方向（电脑 -> 手机：推送，或手机来电脑取文件）点了「取消」并做了选择。
///
/// 和 {@link #cancel_receive} 是同一套幂等闸门、同一套语义，区别只有两处：
///   * 判断的是"正在发送"而不是"正在接收"；
///   * 半截文件在手机那头，所以「不保留」不能只在本机删 —— 收尾时要把这个选择
///     变成一帧 {@code CANCEL_DISCARD} 发给手机，让它删掉自己写了一半的文件
///     （见 session.rs rebuild_transfers）。
pub fn cancel_send(choice: CancelChoice) -> bool {
    if !sending() {
        return false;
    }
    if CANCEL_REQUESTED.swap(true, Ordering::Relaxed) {
        return false;
    }
    set_discard_partial(!choice.keep_incomplete());
    cancel();
    true
}

/// 这次「取消接收」是否已经受理过（正在收尾 / 重建中）。
///
/// 界面用它把「取消」按钮灰掉 / 收起确认框：同一轮接收只允许一次取消。
pub fn cancel_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::Relaxed)
}

/// 抢"写 CANCEL 帧"的名额：返回 true 表示由调用方写，false 表示这一轮已经写过了。
///
/// 用它保证一轮取消在控制通道上**只有一帧** CANCEL（见 {@link CANCEL_FRAME_SENT}）。
pub fn claim_cancel_frame() -> bool {
    !CANCEL_FRAME_SENT.swap(true, Ordering::SeqCst)
}

pub fn cancelled() -> bool {
    CANCEL_SEND.load(Ordering::Relaxed)
}

pub fn reset() {
    // 清回初始一致态：双方未暂停、被动跟随、无候选/计时、取消态解除。
    // 收尾/空闲清理/下一轮开始都走这里；本端不保留旧轮候选/计时。对端队列里未消费的
    // 旧回包无法撤回：reset 后每帧回 C=false 重复纠正，无活跃归属时上报不改 P；
    // 新一轮启动后的短暂残留由 REMOTE_CONFIRM_* 多拍+窗口吸收，残余边界见测试。
    with_pause_sync(|sync| {
        sync.reset(Instant::now());
        PAUSE_SEND.store(false, Ordering::Relaxed);
        CANCEL_SEND.store(false, Ordering::Relaxed);
        PHONE_PAUSED.store(false, Ordering::Relaxed);
        DISCARD_PARTIAL.store(false, Ordering::Relaxed);
        // 下一轮接收可以再取消一次（幂等闸门复位），并且可以再写一帧 CANCEL
        CANCEL_REQUESTED.store(false, Ordering::Relaxed);
        CANCEL_FRAME_SENT.store(false, Ordering::Relaxed);
    });
}

/// 手机端要求「不保留进度」（收尾时删掉半截文件和续传日志）
pub fn set_discard_partial(on: bool) {
    DISCARD_PARTIAL.store(on, Ordering::Relaxed);
}

/// 本次接收是不是要丢弃半截文件（由 finish_with 消费；ReceivingGuard 结束时清掉）
pub fn discard_partial() -> bool {
    DISCARD_PARTIAL.load(Ordering::Relaxed)
}

pub fn sending() -> bool {
    SENDING.load(Ordering::Relaxed)
}

pub fn receiving() -> bool {
    RECEIVING.load(Ordering::Relaxed)
}

pub fn phone_paused() -> bool {
    PHONE_PAUSED.load(Ordering::Relaxed)
}

pub fn set_phone_paused(on: bool) {
    // 兼容旧调用：只更新观测镜像。仲裁状态由 observe_phone_pause / reset 管理。
    PHONE_PAUSED.store(on, Ordering::Relaxed);
}

/// 接收开始时重置开关并置位；离开作用域时清掉 RECEIVING
pub struct ReceivingGuard;

impl ReceivingGuard {
    pub fn begin() -> Self {
        reset();
        RECEIVING.store(true, Ordering::Relaxed);
        ReceivingGuard
    }
}

impl Drop for ReceivingGuard {
    fn drop(&mut self) {
        RECEIVING.store(false, Ordering::Relaxed);
        reset();
    }
}

/// 发送开始时重置开关并置位；离开作用域时清掉 SENDING
pub struct SendingGuard;

impl SendingGuard {
    pub fn begin() -> Self {
        reset();
        SENDING.store(true, Ordering::Relaxed);
        SendingGuard
    }
}

impl Drop for SendingGuard {
    fn drop(&mut self) {
        SENDING.store(false, Ordering::Relaxed);
        // 这一轮完了就把目标清掉：留着的话下一轮「没点名」的推送会被上一轮的目标挡住，
        // 主角那台窗口反而不亮。
        set_send_target(None);
        reset();
    }
}
#[cfg(test)]
mod tests {
    use super::{
        CancelChoice, DialogHold, DialogPauseRelease, PauseObservation, PauseSync,
        LOCAL_CLICK_HOLD, PEER_OVERRIDE_BEATS, PEER_OVERRIDE_WINDOW, RELEASE_DRAIN_GRACE,
        REMOTE_CONFIRM_BEATS, REMOTE_CONFIRM_WINDOW,
    };
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    /// 和 Android ServerService.sessionLoop 的心跳节拍一致。
    const HEARTBEAT_MS: u64 = 250;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// 单元测试直接给状态机 owned=true（等价于 ReceivingGuard/SendingGuard 活跃）。
    fn beat(sync: &mut PauseSync, base: Instant, phone: bool, ms: u64) -> PauseObservation {
        sync.observe(phone, at(base, ms), true)
    }

    fn ms_of(duration: Duration) -> u64 {
        duration.as_millis() as u64
    }

    /// 取消确认框的两个选项 -> Receiver::finish_with 的参数。
    /// 纯函数，不碰全局原子量（同一进程里别的用例也在跑，别去污染它们）
    #[test]
    fn cancel_choice_maps_to_keep_incomplete() {
        assert!(CancelChoice::Keep.keep_incomplete(), "保留进度要传 true");
        assert!(!CancelChoice::Discard.keep_incomplete(), "不保留要传 false");
    }

    /// 确定性 Android 手机模型：只模拟与本 bug 有关的暂停状态。
    ///
    /// - `gate` = pauseGate.isPaused()/isTransferPaused()，手机界面本地操作与 applyPcPause 都改它；
    /// - `last_pc_paused` = Android HFXService.lastPcPaused，**只有**收到 PAUSE_REPLY 且值不同才改；
    ///   手机用户直接本地暂停/继续不会动它；
    /// - `inbox` = 控制通道上尚未被单读线程按 FIFO 消费完的电脑回包，带到达拍号。
    #[derive(Clone)]
    struct SimPhone {
        gate: bool,
        last_pc_paused: bool,
        inbox: VecDeque<(u64, bool)>,
        reply_delay_ticks: u64,
    }

    impl SimPhone {
        fn new(reply_delay_ticks: u64) -> Self {
            Self {
                gate: false,
                last_pc_paused: false,
                inbox: VecDeque::new(),
                reply_delay_ticks,
            }
        }

        /// Android HFXService.applyPcPause：同值直接 return，不同值才改闸门。
        fn apply_pc_pause(&mut self, pc_paused: bool) {
            if pc_paused == self.last_pc_paused {
                return;
            }
            self.last_pc_paused = pc_paused;
            self.gate = pc_paused;
        }

        /// 手机用户直接按自己的暂停/继续：只动 gate，不动 lastPcPaused。
        fn local_pause(&mut self) {
            self.gate = true;
        }

        fn local_resume(&mut self) {
            self.gate = false;
        }

        /// 控制通道单读线程：把已经到达的回包按 FIFO 顺序逐个应用。
        fn deliver_replies(&mut self, tick: u64) {
            while self
                .inbox
                .front()
                .map_or(false, |(arrives, _)| *arrives <= tick)
            {
                let (_, reply) = self.inbox.pop_front().unwrap();
                self.apply_pc_pause(reply);
            }
        }
    }

    /// 一拍真实心跳：单读线程先消费到期回包，会话线程再上报当前 gate；
    /// 电脑处理这一帧产生回包 C，安排 reply_delay_ticks 拍后到达手机。
    fn heartbeat(
        sync: &mut PauseSync,
        phone: &mut SimPhone,
        base: Instant,
        tick: u64,
    ) -> PauseObservation {
        phone.deliver_replies(tick);
        let observation = sync.observe(phone.gate, at(base, tick * HEARTBEAT_MS), true);
        phone
            .inbox
            .push_back((tick + phone.reply_delay_ticks, observation.reply));
        if phone.reply_delay_ticks == 0 {
            // 延迟 0 = 单读线程在本拍心跳之后、下一拍之前立刻把回包消费掉；
            // 用户可以在下一拍上报前直接在本机闸门上再操作（pending 让位场景）。
            phone.deliver_replies(tick);
        }
        observation
    }

    /// 旧实现（r8 现场）的 PC 端暂停处理：只照抄旧的两条原子操作语义。
    struct LegacyPc {
        paused: bool,
        phone_paused: bool,
    }

    impl LegacyPc {
        fn new() -> Self {
            Self {
                paused: false,
                phone_paused: false,
            }
        }

        /// 旧 apply_pause_state：手机上报变了就写 phone_paused 并 pause(phone)，
        /// 回包写最新 paused。返回 (回包值, 这一拍是否打了「手机端暂停/继续」日志)。
        fn heartbeat(&mut self, phone: bool) -> (bool, bool) {
            let mut logged_remote = false;
            if phone != self.phone_paused {
                self.phone_paused = phone;
                self.paused = phone;
                logged_remote = true;
            }
            (self.paused, logged_remote)
        }
    }

    /// 本地单次暂停：P 立即生效；保持窗口内仍回已确认旧 C，到点才单飞广播新 C；
    /// 手机确认只结束 pending，绝不回写/回弹本地 P，也不产生远端日志。
    #[test]
    fn single_local_pause_is_immediate_and_converges_without_rebound() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none());

        assert!(sync.local_command(true, base), "本地意图实际变化");
        assert!(sync.pc_paused, "本地 P 必须立即生效，界面/引擎不等回包");
        assert!(!sync.command, "C 尚未到保持窗口，不能立刻广播");

        let hold_ms = ms_of(LOCAL_CLICK_HOLD);
        // 保持窗口内的心跳仍回旧 C=false；手机已是旧值，重复旧值是 no-op。
        let before_hold = beat(&mut sync, base, false, hold_ms - 1);
        assert_eq!((before_hold.pc_paused, before_hold.reply), (true, false));
        assert_eq!(before_hold.remote_applied, None);
        assert!(!sync.command && sync.pending_since.is_none());

        // 到保持窗口的那一拍才置 C:=P 并进入 pending。
        let start = beat(&mut sync, base, false, hold_ms);
        assert_eq!((start.pc_paused, start.reply), (true, true));
        assert_eq!(start.remote_applied, None, "开始广播不是远端变化");
        assert!(sync.command && sync.pending_since.is_some());
        assert_eq!(sync.mismatch_beats, 1, "开始广播的这拍手机还报旧值");

        // 手机还报旧值 false：这是尚未收到新 C 的旧回声，只能计时，不能改 P/C。
        let echo = beat(&mut sync, base, false, hold_ms + HEARTBEAT_MS);
        assert_eq!(
            (echo.pc_paused, echo.reply, echo.remote_applied),
            (true, true, None)
        );
        assert!(sync.pending_since.is_some());
        assert_eq!(sync.mismatch_beats, 2);

        // 手机首次报告 h==C 即确认：清 pending，不改 P，也不记「手机端暂停」。
        let ack = beat(&mut sync, base, true, hold_ms + 2 * HEARTBEAT_MS);
        assert_eq!(
            (ack.pc_paused, ack.reply, ack.remote_applied),
            (true, true, None)
        );
        assert!(sync.pending_since.is_none());
        assert_eq!(sync.mismatch_beats, 0);

        // 之后的回声/重复心跳都稳定：P、C 一直 true，不产生任何远端应用事件。
        for extra in 3..20u64 {
            let observation = beat(&mut sync, base, true, hold_ms + extra * HEARTBEAT_MS);
            assert_eq!(observation.pc_paused, true);
            assert_eq!(observation.reply, true);
            assert_eq!(observation.remote_applied, None);
        }
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
    }

    /// 保持窗口内的快速来回点击被合并：P 每次立即跟随，C 始终是已确认旧值，
    /// 最后一次点击后安静满 300ms 才广播最终 P。
    #[test]
    fn rapid_clicks_inside_hold_are_merged_and_broadcast_once() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // 0/100/200/300/400ms 每 100ms 一次连点，间隔小于 300ms 保持窗口。
        let clicks = [
            (0u64, true),
            (100, false),
            (200, true),
            (300, false),
            (400, true),
        ];
        for &(ms, on) in &clicks {
            assert!(sync.local_command(on, at(base, ms)));
            assert_eq!(sync.pc_paused, on, "P 立即等于最新点击");
            assert!(!sync.command, "连点期间 C 一直保持已确认旧值 false");
            let observation = beat(&mut sync, base, false, ms + 10);
            assert_eq!((observation.pc_paused, observation.reply), (on, false));
            assert_eq!(observation.remote_applied, None);
        }
        // 最后点击 400ms。699ms 距最后点击 299ms：仍回旧值。
        let still_holding = beat(&mut sync, base, false, 699);
        assert_eq!(
            (still_holding.pc_paused, still_holding.reply),
            (true, false)
        );
        assert!(!sync.command);
        // 700ms 正好满 300ms：一次广播最终 P=true。
        let broadcast = beat(&mut sync, base, false, 700);
        assert_eq!((broadcast.pc_paused, broadcast.reply), (true, true));
        assert_eq!(broadcast.remote_applied, None);
        assert!(sync.command && sync.pending_since.is_some());
        // 手机确认后稳定。
        let ack = beat(&mut sync, base, true, 950);
        assert_eq!(ack.remote_applied, None);
        assert!(sync.pending_since.is_none() && sync.pc_paused && sync.command);
    }

    /// 被动（无 pending、C 已确认）时手机用户真实暂停/继续：连续多拍且跨窗口才生效；
    /// 等待期间回包一直是旧稳定 C，Android lastPcPaused==旧 C 会忽略，手机本地操作保留。
    #[test]
    fn passive_phone_pause_and_resume_need_multi_beat_confirmation() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(!sync.pc_paused && !sync.command);

        // 手机本地暂停：第 1、2 拍只是候选，P/C 保持旧稳定 false，reply=false。
        for (ms, expected_beats) in [(1000u64, 1u32), (1250, 2)] {
            let observation = beat(&mut sync, base, true, ms);
            assert_eq!(observation.remote_applied, None);
            assert_eq!((observation.pc_paused, observation.reply), (false, false));
            assert_eq!(sync.remote_candidate.map(|c| c.beats), Some(expected_beats));
        }
        // 第三拍：3 拍且从首拍起正好 500ms → 真实远端暂停生效，P=C=true。
        let third = beat(&mut sync, base, true, 1500);
        assert_eq!(third.remote_applied, Some(true), "真实手机暂停只记一次");
        assert_eq!((third.pc_paused, third.reply), (true, true));
        assert!(sync.remote_candidate.is_none());

        // 稳定重复拍不再记远端变化。
        for ms in [1750u64, 2000, 2250] {
            let observation = beat(&mut sync, base, true, ms);
            assert_eq!(observation.remote_applied, None);
            assert_eq!((observation.pc_paused, observation.reply), (true, true));
        }

        // 手机本地继续：等待确认期间仍回旧稳定 true，不提前回 false。
        let r1 = beat(&mut sync, base, false, 3000);
        let r2 = beat(&mut sync, base, false, 3250);
        assert_eq!(
            (r1.pc_paused, r1.reply, r1.remote_applied),
            (true, true, None)
        );
        assert_eq!(
            (r2.pc_paused, r2.reply, r2.remote_applied),
            (true, true, None)
        );
        let r3 = beat(&mut sync, base, false, 3500);
        assert_eq!(r3.remote_applied, Some(false), "真实手机继续生效");
        assert_eq!((r3.pc_paused, r3.reply), (false, false));
        assert!(sync.remote_candidate.is_none());
    }

    /// 被动确认窗口边界：三拍但跨度不足 500ms 不生效；抖动回原稳定值立即清候选；
    /// 窗口边界到才生效，且只回一次 remote_applied。
    #[test]
    fn remote_confirmation_respects_beat_and_window_boundaries() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let window_ms = ms_of(REMOTE_CONFIRM_WINDOW);
        assert_eq!(REMOTE_CONFIRM_BEATS, 3);
        // 三拍来得很密：0/100/200ms，拍数够但跨度 200ms < 500ms。
        for ms in [0u64, 100, 200] {
            let observation = beat(&mut sync, base, true, ms);
            assert_eq!(observation.remote_applied, None);
            assert_eq!((observation.pc_paused, observation.reply), (false, false));
        }
        assert_eq!(sync.remote_candidate.map(|c| c.beats), Some(3));
        // 499ms：拍数更多但仍差 1ms，不提前生效。
        let before = beat(&mut sync, base, true, window_ms - 1);
        assert_eq!(before.remote_applied, None);
        assert!(!sync.pc_paused);
        // 500ms 边界：同值连续确认满窗口 → 生效。
        let boundary = beat(&mut sync, base, true, window_ms);
        assert_eq!(boundary.remote_applied, Some(true));
        assert_eq!((boundary.pc_paused, boundary.reply), (true, true));

        // 反向：回到稳定 true 后，手机一次短暂继续抖动（两拍后回到 true）不得生效。
        let glitch1 = beat(&mut sync, base, false, 1000);
        let glitch2 = beat(&mut sync, base, false, 1250);
        assert_eq!((glitch1.pc_paused, glitch1.reply), (true, true));
        assert_eq!((glitch2.pc_paused, glitch2.reply), (true, true));
        let back = beat(&mut sync, base, true, 1500);
        assert_eq!(back.remote_applied, None);
        assert_eq!((back.pc_paused, back.reply), (true, true));
        assert!(sync.remote_candidate.is_none(), "抖动回原值立即清候选");
        // 再来两拍继续然后恢复，也不累计旧的候选。
        assert_eq!(beat(&mut sync, base, false, 2000).remote_applied, None);
        assert_eq!(beat(&mut sync, base, false, 2250).remote_applied, None);
        assert_eq!(beat(&mut sync, base, true, 2500).pc_paused, true);
        assert!(sync.remote_candidate.is_none());
        // 真正连续三拍且跨 500ms 的继续才生效。
        assert_eq!(beat(&mut sync, base, false, 3000).remote_applied, None);
        assert_eq!(beat(&mut sync, base, false, 3250).remote_applied, None);
        let resume = beat(&mut sync, base, false, 3500);
        assert_eq!(resume.remote_applied, Some(false));
        assert_eq!((resume.pc_paused, resume.reply), (false, false));
    }

    /// pending 边界：必须同时满足连续 4 拍矛盾 + 从首拍矛盾起满 2000ms。
    /// 短暂矛盾被新 C 确认就清计时；手机沉默不改状态、不靠墙钟超时。
    #[test]
    fn pending_override_requires_sustained_contradicting_reports() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.local_command(true, base));
        // 300ms：开始广播 C=true 进入 pending；该帧 h=false 是尚未收到新值的旧报告，计首拍。
        let hold_ms = ms_of(LOCAL_CLICK_HOLD);
        let override_ms = ms_of(PEER_OVERRIDE_WINDOW);
        let start = beat(&mut sync, base, false, hold_ms);
        assert_eq!((start.pc_paused, start.reply), (true, true));
        assert!(sync.pending_since.is_some());
        assert_eq!(sync.mismatch_beats, 1);

        assert_eq!(PEER_OVERRIDE_BEATS, 4);
        // 密集旧报告让拍数很快够 4 拍，但从 300ms 首拍起只跨 300ms：窗口不够。
        for ms in [400u64, 500, 600] {
            let observation = beat(&mut sync, base, false, ms);
            assert_eq!(observation.remote_applied, None);
            assert_eq!((observation.pc_paused, observation.reply), (true, true));
        }
        assert_eq!(sync.mismatch_beats, PEER_OVERRIDE_BEATS);
        assert!(sync.pending_since.is_some(), "窗口未到不得放弃广播");
        // 首拍+2000ms-1：仍不生效。
        let before = beat(&mut sync, base, false, hold_ms + override_ms - 1);
        assert_eq!(before.remote_applied, None);
        assert_eq!((before.pc_paused, before.reply), (true, true));
        assert!(sync.pending_since.is_some());
        // 首拍+2000ms 边界：满窗且超过 4 拍 → 放弃未确认广播，进入排空观察。
        let boundary = beat(&mut sync, base, false, hold_ms + override_ms);
        assert_eq!(
            boundary.remote_applied, None,
            "超时让位不是已确认的远端操作"
        );
        assert_eq!((boundary.pc_paused, boundary.reply), (false, false));
        assert!(sync.pending_since.is_none());
        assert_eq!(sync.mismatch_beats, 0);
        assert!(sync.mismatch_since.is_none());
        assert_eq!(sync.settle_since, Some(at(base, hold_ms + override_ms)));
        // 被放弃的 true 回包仍在路上：手机又报 true 时只作为在途回声，不改 P/C。
        let late_true = beat(&mut sync, base, true, hold_ms + override_ms + 100);
        assert_eq!(
            (
                late_true.pc_paused,
                late_true.reply,
                late_true.remote_applied
            ),
            (false, false, None)
        );
        assert!(sync.settle_since.is_some() && sync.settle_saw_divergence);
        // FIFO：先见到被放弃值、再回到我们持续重发的旧值，证明在途回包已排空。
        let drained = beat(&mut sync, base, false, hold_ms + override_ms + 200);
        assert_eq!(
            (drained.pc_paused, drained.reply, drained.remote_applied),
            (false, false, None)
        );
        assert!(sync.settle_since.is_none() && !sync.settle_saw_divergence);

        // pending 中短暂旧回声三拍后手机确认新 C：只清计时，不改 P，不记远端。
        let base2 = Instant::now();
        let mut s2 = PauseSync::new(base2);
        assert!(s2.local_command(true, base2));
        assert_eq!(beat(&mut s2, base2, false, 400).reply, true);
        for ms in [650u64, 900, 1150] {
            let o = beat(&mut s2, base2, false, ms);
            assert_eq!((o.pc_paused, o.reply, o.remote_applied), (true, true, None));
        }
        assert_eq!(s2.mismatch_beats, 4);
        let ack = beat(&mut s2, base2, true, 1400);
        assert_eq!(
            (ack.pc_paused, ack.reply, ack.remote_applied),
            (true, true, None)
        );
        assert!(s2.pending_since.is_none());
        assert_eq!(s2.mismatch_beats, 0);
        assert!(s2.mismatch_since.is_none() && s2.pc_paused && s2.command);

        // 静默很久后的第一拍旧值只算第一拍矛盾，不因墙钟已过 1s 就立刻让位。
        let base3 = Instant::now();
        let mut s3 = PauseSync::new(base3);
        assert!(s3.local_command(true, base3));
        assert_eq!(beat(&mut s3, base3, false, 500).reply, true);
        let late = beat(&mut s3, base3, false, 5000);
        assert_eq!(late.remote_applied, None);
        assert_eq!((late.pc_paused, late.reply), (true, true));
        assert_eq!(s3.mismatch_beats, 2);
        assert!(s3.pending_since.is_some());
    }

    /// pending 中本地再次点击只改 P 和最后点击时刻，绝不改 C/清确认计时；
    /// 手机确认当前 C 后，若 P 又不同且已安静满保持窗口，才在同一拍开启下一轮单飞。
    #[test]
    fn clicks_during_pending_never_retarget_the_in_flight_command() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.local_command(true, base));
        let hold_ms = ms_of(LOCAL_CLICK_HOLD);
        let start = beat(&mut sync, base, false, hold_ms);
        assert_eq!((start.pc_paused, start.reply), (true, true));
        assert!(sync.command && sync.pending_since.is_some());
        // 开始广播的 tick 已计一拍旧报告；pending 中手机仍报旧 false，再累计一拍。
        let mismatch = beat(&mut sync, base, false, hold_ms + 250);
        assert_eq!((mismatch.pc_paused, mismatch.reply), (true, true));
        assert_eq!(sync.mismatch_beats, 2);

        // 本地点击「继续」：P 立即 false，但 C 仍 true，pending 与已广播命令不变；
        // 旧命令的矛盾计时重新起算，新点击不能继承一个即将到期的让位窗口。
        assert!(sync.local_command(false, at(base, 600)));
        assert!(!sync.pc_paused && sync.command && sync.pending_since.is_some());
        assert_eq!(sync.mismatch_beats, 0);
        assert!(sync.mismatch_since.is_none());
        let still_c = beat(&mut sync, base, false, 800);
        assert_eq!(still_c.pc_paused, false, "P 是最新本地意图");
        assert_eq!(still_c.reply, true, "回包仍是已广播的 C=true，不排交替回包");
        assert_eq!(still_c.remote_applied, None);
        assert_eq!(sync.mismatch_beats, 1, "新点击后的第一拍旧报告重新计数");

        // 手机确认了 C=true：清 pending；距最后点击 600ms 已安静 500ms>300ms，
        // 同一拍直接开下一轮广播 C=false。
        let ack_then_next = beat(&mut sync, base, true, 1100);
        assert_eq!(ack_then_next.remote_applied, None);
        assert_eq!(
            (ack_then_next.pc_paused, ack_then_next.reply),
            (false, false)
        );
        assert!(
            !sync.command && sync.pending_since.is_some(),
            "false 进入 pending 等确认"
        );
        // 手机还报旧 true：矛盾，但不能回弹本地 P。
        let echo = beat(&mut sync, base, true, 1350);
        assert_eq!(
            (echo.pc_paused, echo.reply, echo.remote_applied),
            (false, false, None)
        );
        // 手机确认 false：稳定，整个期间没有任何远端应用。
        let ack = beat(&mut sync, base, false, 1600);
        assert_eq!(
            (ack.pc_paused, ack.reply, ack.remote_applied),
            (false, false, None)
        );
        assert!(sync.pending_since.is_none());
    }

    /// 本地连点很快（50/90/150ms）且期间穿插任意旧回声心跳：只要手机还没确认/旧值
    /// 尚未跨过让位窗口，P 永远等于最新本地意图、C 不 retarget、不产生 remote_applied。
    #[test]
    fn rapid_local_toggles_are_never_overwritten_by_interleaved_stale_echoes() {
        for cadence in [50u64, 90, 150] {
            let base = Instant::now();
            let mut sync = PauseSync::new(base);
            let mut intent = false;
            // 约 2 秒连点：每个 250ms 心跳周期内点若干次，并在点击之间塞旧回声。
            for tick in 0..8u64 {
                let tick_ms = tick * HEARTBEAT_MS;
                let mut offset = 0u64;
                while offset + cadence <= HEARTBEAT_MS {
                    offset += cadence;
                    intent = !intent;
                    assert!(sync.local_command(intent, at(base, tick_ms + offset)));
                    assert_eq!(sync.pc_paused, intent, "P 每次点击立即是本地最新意图");
                    // 点击间隙穿插一拍旧回声（手机报相反值）；时间未跨 1s 让位窗口，
                    // 且本地改动每 <150ms 一次，绝不能被旧状态盖掉。
                    let echo = beat(&mut sync, base, !intent, tick_ms + offset);
                    assert_eq!(echo.pc_paused, intent, "旧回声不得改写最新本地意图");
                    assert_eq!(echo.reply, sync.command, "回包必须始终是状态机命令 C");
                    assert_eq!(echo.remote_applied, None, "连点回声不是远端操作");
                }
            }
            // 停手后真实心跳：先让手机报旧值若干拍（小于让位窗口），再报已确认新值。
            let last_ms = 8 * HEARTBEAT_MS;
            // 若最后一拍恰好把 P 点回已确认旧值 false，再点一次让最终意图是不同值 true，
            // 才能验证「旧 C 重复 → 新 C 一次广播」而不是本来就不需要广播。
            if !intent {
                intent = true;
                assert!(sync.local_command(true, at(base, last_ms + 10)));
            }
            assert_ne!(sync.command, intent, "广播前 C 仍是已确认旧值 false");
            let stale_beats = 3u64;
            for i in 1..=stale_beats {
                let observation = beat(&mut sync, base, !intent, last_ms + i * 250);
                assert_eq!(observation.pc_paused, intent);
                assert_eq!(observation.remote_applied, None);
            }
            // 本机最终广播的 C 必须是最终 intent；若 C 已是旧值且与 intent 不同，保持窗口
            // 300ms 早已过去（至少经过 3 拍），C 应已切到 intent。
            assert_eq!(
                sync.command, intent,
                "cadence={cadence}: C 已单飞广播最终意图"
            );
            assert!(
                sync.pending_since.is_some(),
                "cadence={cadence}: 等手机确认最终 C"
            );
            // 手机应用最终 C 后上报一致：确认，P 不再反弹。
            let ack = beat(&mut sync, base, intent, last_ms + (stale_beats + 1) * 250);
            assert_eq!(
                (ack.pc_paused, ack.reply, ack.remote_applied),
                (intent, intent, None)
            );
            assert!(sync.pending_since.is_none());
            for extra in 0..12u64 {
                let observation = beat(
                    &mut sync,
                    base,
                    intent,
                    last_ms + (stale_beats + 2 + extra) * 250,
                );
                assert_eq!(observation.pc_paused, intent);
                assert_eq!(observation.reply, intent);
                assert_eq!(observation.remote_applied, None);
            }
            assert!(sync.pc_paused && sync.command && sync.pending_since.is_none());
        }
    }

    /// reset/cancel：清回初始一致态、释放 P/C、不保留候选/计时；取消期间迟到心跳
    /// 只观测、固定回 false，不能再改 P；重新 reset 后新的一轮仍能正常确认手机暂停。
    #[test]
    fn reset_and_cancel_clear_arbitration_and_ignore_late_reports() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // 先进入 pending C=true（广播拍计首拍旧报告），再攒一拍矛盾。
        assert!(sync.local_command(true, base));
        assert_eq!(beat(&mut sync, base, false, 300).reply, true);
        assert_eq!(beat(&mut sync, base, false, 550).remote_applied, None);
        assert_eq!(sync.mismatch_beats, 2);
        assert!(sync.pending_since.is_some());

        // reset：P/C=false，无 pending/候选/矛盾计时，未取消。
        sync.reset(at(base, 600));
        assert!(!sync.pc_paused && !sync.command && !sync.cancelled);
        assert!(sync.pending_since.is_none());
        assert!(sync.mismatch_since.is_none());
        assert_eq!(sync.mismatch_beats, 0);
        assert!(sync.remote_candidate.is_none());
        assert_eq!(sync.last_local_change, at(base, 600));
        assert_eq!(
            sync.release_drain_until,
            Some(at(base, 600) + RELEASE_DRAIN_GRACE),
            "上一轮广播过 true：新轮先排空仍在途的 true 回包"
        );

        // reset 后手机还报旧 true（上一轮残留）：排空保护期内连候选都不建立。
        let residual = beat(&mut sync, base, true, 700);
        assert_eq!(
            (residual.pc_paused, residual.reply, residual.remote_applied),
            (false, false, None)
        );
        assert!(sync.remote_candidate.is_none());
        // 再次 reset 清掉半截候选，不会带到下一轮。
        sync.reset(at(base, 750));
        assert!(sync.remote_candidate.is_none());
        assert_eq!(beat(&mut sync, base, true, 800).remote_applied, None);
        assert!(sync.remote_candidate.is_none());

        // 进入 pending C=true 后受理取消：P/C 立即释放，取消态置位。
        sync.reset(at(base, 900));
        assert!(sync.local_command(true, at(base, 1000)));
        assert_eq!(beat(&mut sync, base, false, 1300).reply, true);
        assert!(sync.pending_since.is_some());
        sync.cancel(at(base, 1400));
        assert!(sync.cancelled);
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert_eq!(sync.mismatch_beats, 0);
        // 取消期间即使本地调用 pause(true) 也被忽略，保持释放。
        assert!(!sync.local_command(true, at(base, 1450)));
        assert!(!sync.pc_paused && !sync.command);
        // 迟到的手机心跳（连续很多拍 true）只被观测、每帧回 false，不改 P、不攒候选。
        for ms in [1500u64, 1750, 2000, 2250, 2500, 2750, 3000, 3250] {
            let observation = beat(&mut sync, base, true, ms);
            assert_eq!(
                observation.pc_paused, false,
                "取消后迟到报告不能把 P 翻起来"
            );
            assert_eq!(observation.reply, false, "每帧仍回释放命令 C=false");
            assert_eq!(observation.remote_applied, None);
            assert!(sync.remote_candidate.is_none() && sync.pending_since.is_none());
        }

        // 收尾 reset 解除取消态：新的一轮仍能按多拍确认手机真实暂停。
        let new_round = at(base, 6000);
        sync.reset(new_round);
        assert!(!sync.cancelled && !sync.pc_paused && !sync.command);
        let first = beat(&mut sync, base, true, 6050);
        let second = beat(&mut sync, base, true, 6300);
        assert_eq!(
            (first.pc_paused, first.reply, first.remote_applied),
            (false, false, None)
        );
        assert_eq!(
            (second.pc_paused, second.reply, second.remote_applied),
            (false, false, None)
        );
        let third = beat(&mut sync, base, true, 6550);
        assert_eq!(third.remote_applied, Some(true));
        assert_eq!((third.pc_paused, third.reply), (true, true));
        assert!(sync.pc_paused);
    }

    /// 没有活跃收发归属时（guard 已结束/空闲清理后）：每帧照常回当前 C，
    /// 迟到 PAUSE_STATE(true) 不能改 P、不能进入候选/确认，也不会制造「手机端暂停」。
    #[test]
    fn idle_heartbeats_are_answered_without_touching_local_pause() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // 模拟刚 reset：P=C=false，无活跃归属；连续多拍手机上报残留 true。
        for i in 0..10u64 {
            let observation = sync.observe(true, at(base, 100 + i * HEARTBEAT_MS), false);
            assert_eq!(observation.pc_paused, false, "无归属时上报永不改 P");
            assert_eq!(
                observation.reply, false,
                "仍每帧回 C=false 帮助手机排空旧态"
            );
            assert_eq!(observation.remote_applied, None);
            assert!(sync.remote_candidate.is_none() && sync.pending_since.is_none());
            // 即使手机每帧报告 true 并等确认，也不能把空闲观测算进任何计时。
            assert_eq!(sync.mismatch_beats, 0);
        }
        assert!(!sync.pc_paused && !sync.command);
        // 空闲时本地 pause(true) 仍立即生效到 P，但没有活跃心跳归属不会自动广播。
        assert!(sync.local_command(true, at(base, 4000)));
        assert!(sync.pc_paused);
        let idle = sync.observe(true, at(base, 4500), false);
        assert!(idle.pc_paused);
        assert_eq!(idle.reply, false, "C 未被空闲/新点击单方面改动");
        assert_eq!(idle.remote_applied, None);
    }

    /// 模拟真实 Android 单读线程按 FIFO 应用 PAUSE_REPLY、会话线程每 250ms 上报 gate 的
    /// 确定性联调：同一组连点/同一两拍回包延迟下，旧实现复现 r8 的「最后一次点击后仍
    /// 无限交替回声」，新实现只出现「旧值重复→新值重复」，并稳定收敛。
    #[test]
    fn legacy_echo_loop_oscillates_but_single_flight_broadcast_stays_stable() {
        // 每拍前手机用户交替点一下：暂停/继续/暂停/继续/暂停（最后意图=true），此后不再点。
        let clicks = [true, false, true, false, true];
        // 两拍回包延迟：r8 里被排队的交替 PAUSE_REPLY 就是这种滞后回声来源。
        const DELAY_TICKS: u64 = 2;
        let total_ticks = 32u64;
        let last_click_tick = (clicks.len() - 1) as u64;

        // ---------- 旧实现：复现振荡与虚假的「手机端暂停/继续」日志 ----------
        let mut legacy = LegacyPc::new();
        let mut legacy_phone = SimPhone::new(DELAY_TICKS);
        let mut legacy_logs_after_last_click = 0usize;
        let mut legacy_paused_after_last_click = Vec::new();
        for tick in 0..=total_ticks {
            legacy_phone.deliver_replies(tick);
            if let Some(&on) = clicks.get(tick as usize) {
                legacy.paused = on; // 旧 GUI 直接写 PAUSE_SEND
            }
            let (reply, logged_remote) = legacy.heartbeat(legacy_phone.gate);
            if tick > last_click_tick && logged_remote {
                legacy_logs_after_last_click += 1;
            }
            legacy_phone.inbox.push_back((tick + DELAY_TICKS, reply));
            if tick >= last_click_tick {
                legacy_paused_after_last_click.push(legacy.paused);
            }
        }
        let legacy_flips = legacy_paused_after_last_click
            .windows(2)
            .filter(|pair| pair[0] != pair[1])
            .count();
        assert!(
            legacy_flips >= 20,
            "旧实现应在最后一次点击后继续交替翻转: flips={legacy_flips} trace={legacy_paused_after_last_click:?}"
        );
        assert_eq!(
            legacy_logs_after_last_click as u64,
            total_ticks - last_click_tick,
            "旧实现每拍都把回声谎报成手机端暂停/继续"
        );
        assert!(legacy_paused_after_last_click.iter().any(|&p| !p));

        // ---------- 新实现：同一输入下稳定收敛 ----------
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let mut phone = SimPhone::new(DELAY_TICKS);
        let mut replies = Vec::new();
        let mut remote_events = Vec::new();
        for tick in 0..=total_ticks {
            phone.deliver_replies(tick);
            if let Some(&on) = clicks.get(tick as usize) {
                assert!(sync.local_command(on, at(base, tick * HEARTBEAT_MS)));
            }
            let expected_intent = if tick <= last_click_tick {
                clicks[tick as usize]
            } else {
                true
            };
            let observation = sync.observe(phone.gate, at(base, tick * HEARTBEAT_MS), true);
            assert_eq!(
                observation.pc_paused, expected_intent,
                "tick {tick}: P 始终等于最后一次本地点击"
            );
            assert_eq!(observation.reply, sync.command, "回包必须就是状态机命令 C");
            if let Some(v) = observation.remote_applied {
                remote_events.push((tick, v));
            }
            phone
                .inbox
                .push_back((tick + DELAY_TICKS, observation.reply));
            replies.push(observation.reply);
        }
        assert!(
            remote_events.is_empty(),
            "本地点击/回声确认不能产生「手机端暂停/继续」: {remote_events:?}"
        );
        // 线上命令只允许从 false 过渡到 true 一次；不能 true→false→true 交替排进队列。
        let transitions: Vec<usize> = replies
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[0] != pair[1])
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(
            transitions.len(),
            1,
            "单飞广播只应有一次旧值→新值切换: replies={replies:?}"
        );
        assert_eq!((replies[0], *replies.last().unwrap()), (false, true));
        assert!(sync.pc_paused && sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert!(phone.gate && phone.last_pc_paused);
        let transition_tick = transitions[0] as u64;
        assert!(
            total_ticks - transition_tick >= 20,
            "新实现应在最后点击后很快稳定并保持: transition_tick={transition_tick}"
        );
    }

    /// 被动时手机本地反向操作与 Android lastPcPaused 的完整交互（双方向）：
    /// 稳定 false → 手机本地暂停（L 仍 false，PC 回 false 被忽略）→ 多拍确认后 PC 跟随 true；
    /// 稳定 true → 手机本地继续（L 仍 true，PC 回 true 被忽略）→ 多拍确认后 PC 跟随 false。
    #[test]
    fn phone_local_pause_and_resume_survive_pc_replies_until_confirmed() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let mut phone = SimPhone::new(2);
        let mut applied = Vec::new();

        // 手机用户在稳定未暂停态直接按暂停：只动 gate，L 仍 false。
        phone.local_pause();
        assert!(phone.gate && !phone.last_pc_paused);
        for tick in 0..=8u64 {
            let observation = heartbeat(&mut sync, &mut phone, base, tick);
            if let Some(v) = observation.remote_applied {
                applied.push((tick, v));
            }
            if tick < 2 {
                assert!(
                    !observation.pc_paused,
                    "tick {tick}: 未确认前 P 保持旧稳定 false"
                );
                assert_eq!(
                    observation.reply, false,
                    "回原稳定 C=false，Android 同 L 忽略"
                );
            }
        }
        // 确认发生在手机本地操作后的第 3 拍心跳（tick2，t=0/250/500ms）。
        assert_eq!(applied, vec![(2, true)], "只记一次真实手机暂停");
        assert!(
            phone.gate && phone.last_pc_paused,
            "手机本地暂停已保持并获电脑 C=true 确认"
        );
        assert!(sync.pc_paused && sync.command);

        // 手机用户在稳定暂停态直接按继续：gate=false，L 仍 true。
        phone.local_resume();
        assert!(!phone.gate && phone.last_pc_paused);
        for tick in 9..=17u64 {
            let observation = heartbeat(&mut sync, &mut phone, base, tick);
            if let Some(v) = observation.remote_applied {
                applied.push((tick, v));
            }
        }
        assert_eq!(
            applied,
            vec![(2, true), (11, false)],
            "手机真实继续在 3 拍确认后生效一次"
        );
        assert!(
            !phone.gate && !phone.last_pc_paused,
            "手机本地继续已保持并收敛到 false"
        );
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
    }

    /// pending 期间手机把新命令应用后又本地点继续（reviewer 指出的 lastPcPaused 死锁）：
    /// PC 每帧重复 C=true 被 Android（L 已 true）忽略，手机持续报 false；满 4 拍矛盾
    /// 且跨 2000ms 才放弃未确认广播、让位 P=C=false。让位不是已确认的远端事件；
    /// 之后进入排空观察，没有新值回声、手机稳定旧值满静默兜底才恢复跟随。
    #[test]
    fn pending_yields_when_phone_user_locally_resumes_after_applying_pause() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // delay=0：控制通道单读线程在电脑写出回包后立刻应用（下一拍心跳之前）。
        let mut phone = SimPhone::new(0);
        let applied: Vec<(u64, bool)> = Vec::new();
        let mut replies = Vec::new();
        assert!(sync.local_command(true, base));

        // tick0/1：保持窗口内重复旧 C=false，手机尚未暂停。
        for tick in 0..=1u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (true, false, None)
            );
            assert!(sync.pending_since.is_none());
            assert!(!phone.gate && !phone.last_pc_paused);
            replies.push(o.reply);
        }
        // tick2 (500ms)：安静已满 300ms，广播 C=true 进入 pending；回包立刻被手机应用。
        let broadcast = heartbeat(&mut sync, &mut phone, base, 2);
        assert_eq!(
            (
                broadcast.pc_paused,
                broadcast.reply,
                broadcast.remote_applied
            ),
            (true, true, None)
        );
        assert!(sync.pending_since.is_some(), "C=true 尚待手机上报确认");
        assert!(
            phone.gate && phone.last_pc_paused,
            "Android 已把闸门与 L 都改为 true"
        );
        assert_eq!(sync.mismatch_beats, 1, "广播这一拍手机仍报旧 gate=false");
        replies.push(broadcast.reply);

        // 手机用户紧接着在本机闸门上点继续：只改 gate=false，lastPcPaused 仍 true。
        phone.local_resume();
        assert!(!phone.gate && phone.last_pc_paused);
        // tick3..9 持续矛盾（t=750..2250ms），距首拍 tick2=500ms 尚不足 2000ms：
        // PC 仍保持本地意图 P=true、每拍重复 C=true（Android 见同值 L 直接忽略）。
        for tick in 3..=9u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!(
                o.pc_paused, true,
                "tick {tick}: 让位窗口未满仍保持本地暂停意图"
            );
            assert_eq!(
                o.reply, true,
                "tick {tick}: pending 仍重复 C=true，不排交替回包"
            );
            assert_eq!(o.remote_applied, None);
            assert!(sync.pending_since.is_some());
            assert!(
                !phone.gate && phone.last_pc_paused,
                "手机本地继续未被 PC 回包覆盖"
            );
            assert_eq!(sync.mismatch_beats, tick as u32 - 1);
            replies.push(o.reply);
        }
        // tick10 (2500ms)：自广播首拍 tick2(500ms) 起满 2000ms、连续旧报告 → 让位。
        let takeover = heartbeat(&mut sync, &mut phone, base, 10);
        assert_eq!(
            takeover.remote_applied, None,
            "超时让位是未确认兜底，不谎报已确认的手机端继续"
        );
        assert_eq!((takeover.pc_paused, takeover.reply), (false, false));
        assert!(sync.pending_since.is_none() && sync.mismatch_beats == 0);
        assert!(sync.settle_since.is_some());
        assert!(
            !phone.gate && !phone.last_pc_paused,
            "手机收到 C=false 后 L 归位"
        );
        replies.push(takeover.reply);
        // 手机真实本地接管不会再报被放弃的 true：保持旧值直到静默兜底才退出观察。
        for tick in 11..=30u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (false, false, None)
            );
            replies.push(o.reply);
            assert_eq!(phone.gate, false);
        }
        assert!(sync.settle_since.is_none() && !sync.settle_saw_divergence);
        assert!(applied.is_empty());
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert!(!phone.gate && !phone.last_pc_paused);
        let transitions: Vec<(usize, bool, bool)> = replies
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[0] != pair[1])
            .map(|(i, pair)| (i + 1, pair[0], pair[1]))
            .collect();
        assert_eq!(
            transitions,
            vec![(2, false, true), (10, true, false)],
            "replies={replies:?}"
        );
    }

    /// 反向死锁边界：本地继续 P=false 广播 pending 后手机先应用 false，随后手机用户
    /// 本地点暂停 gate=true（lastPcPaused 仍 false）；PC 重复 C=false 被同值忽略，满
    /// 2000ms 后 PC 让位为 P=C=true。让位不谎报确认事件，稳定旧值后退出排空观察。
    #[test]
    fn pending_yields_when_phone_user_locally_pauses_after_applying_resume() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let mut phone = SimPhone::new(0);
        let mut applied: Vec<(u64, bool)> = Vec::new();
        let mut replies = Vec::new();

        // 先用正常本地暂停建立稳定 true：tick0 P 立即 true；tick2 广播 C=true；tick3 确认。
        assert!(sync.local_command(true, base));
        for tick in 0..=4u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            if let Some(v) = o.remote_applied {
                applied.push((tick, v));
            }
            assert_eq!(o.pc_paused, true, "tick {tick}");
            assert_eq!(o.reply, if tick < 2 { false } else { true }, "tick {tick}");
            replies.push(o.reply);
        }
        assert!(applied.is_empty(), "本地暂停的广播/确认不是远端操作");
        assert!(sync.pc_paused && sync.command && sync.pending_since.is_none());
        assert!(phone.gate && phone.last_pc_paused);

        // t=1250ms(tick5) 本地点继续：P 立即 false，C 仍 true 等保持窗口。
        assert!(sync.local_command(false, at(base, 5 * HEARTBEAT_MS)));
        for tick in 5..=6u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (false, true, None)
            );
            assert!(sync.pending_since.is_none());
            replies.push(o.reply);
        }
        // tick7 (1750ms)：距最后点击 500ms 已过保持窗口，广播 C=false 进入 pending，
        // 立刻被手机应用：Android L=true→false、gate=true→false。
        let broadcast = heartbeat(&mut sync, &mut phone, base, 7);
        assert_eq!(
            (
                broadcast.pc_paused,
                broadcast.reply,
                broadcast.remote_applied
            ),
            (false, false, None)
        );
        assert!(sync.pending_since.is_some());
        assert!(
            !phone.gate && !phone.last_pc_paused,
            "手机先应用了 PC 的继续"
        );
        assert_eq!(sync.mismatch_beats, 1, "广播这一拍手机仍报旧 gate=true");
        replies.push(broadcast.reply);

        // 手机用户此时在本机闸门上点暂停：只改 gate=true，lastPcPaused 仍 false。
        phone.local_pause();
        assert!(phone.gate && !phone.last_pc_paused);
        // tick8..14 持续矛盾（t=2000..3500ms），距首拍 tick7=1750ms 尚不足 2000ms。
        for tick in 8..=14u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!(o.pc_paused, false, "tick {tick}: 让位窗口未满保持本地继续");
            assert_eq!(
                o.reply, false,
                "tick {tick}: 重复 C=false，被 Android 同值忽略"
            );
            assert_eq!(o.remote_applied, None);
            assert!(sync.pending_since.is_some());
            assert!(
                phone.gate && !phone.last_pc_paused,
                "手机本地暂停未被 PC 回包覆盖"
            );
            assert_eq!(sync.mismatch_beats, tick as u32 - 6);
            replies.push(o.reply);
        }
        // tick15 (3750ms)：自广播首拍 tick7(1750ms) 起满 2000ms → 让位给手机持续旧值。
        let takeover = heartbeat(&mut sync, &mut phone, base, 15);
        assert_eq!(
            takeover.remote_applied, None,
            "反向超时让位同样不是已确认的远端事件"
        );
        assert_eq!((takeover.pc_paused, takeover.reply), (true, true));
        assert!(sync.pending_since.is_none() && sync.mismatch_beats == 0);
        assert!(sync.settle_since.is_some());
        assert!(
            phone.gate && phone.last_pc_paused,
            "手机收到 C=true 后 L 归位"
        );
        replies.push(takeover.reply);
        for tick in 16..=35u64 {
            let o = heartbeat(&mut sync, &mut phone, base, tick);
            assert_eq!((o.pc_paused, o.reply, o.remote_applied), (true, true, None));
            replies.push(o.reply);
            assert!(phone.gate && phone.last_pc_paused);
        }
        assert!(applied.is_empty());
        assert!(sync.settle_since.is_none() && !sync.settle_saw_divergence);
        assert!(sync.pc_paused && sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        let transitions: Vec<(usize, bool, bool)> = replies
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[0] != pair[1])
            .map(|(i, pair)| (i + 1, pair[0], pair[1]))
            .collect();
        assert_eq!(
            transitions,
            vec![(2, false, true), (7, true, false), (15, false, true)],
            "replies={replies:?}"
        );
    }

    /// 单读线程模拟：模拟 r8 的 19 次本地按钮（前 6 次稀疏交替、随后 13 次每 110ms
    /// 连点，最终意图为暂停），回包延迟 1..=4 拍。最终手机闸门/L 与 PC P/C 一致，
    /// 没有虚假远端事件；回包只在保持窗口后从旧值 false 单方向切到 true 一次。
    #[test]
    fn android_reader_model_converges_for_short_reply_delays() {
        for delay in 1..=4u64 {
            let base = Instant::now();
            let mut sync = PauseSync::new(base);
            let mut phone = SimPhone::new(delay);
            let mut presses: Vec<(u64, bool)> = Vec::new();
            let mut desired = false;
            for i in 0..19u32 {
                let ms = if i < 6 {
                    i as u64 * 500
                } else {
                    7000 + (i as u64 - 6) * 110
                };
                desired = !desired;
                presses.push((ms, desired));
            }
            let final_intent = desired;
            assert!(
                final_intent,
                "最后一次是暂停，和已确认旧值 false 不同，必须真的广播"
            );
            let mut next_press = 0usize;
            let mut replies = Vec::new();
            let mut applied = Vec::new();
            for tick in 0..=52u64 {
                phone.deliver_replies(tick);
                let tick_ms = tick * HEARTBEAT_MS;
                while next_press < presses.len() && presses[next_press].0 <= tick_ms {
                    let (ms, on) = presses[next_press];
                    assert!(sync.local_command(on, at(base, ms)), "本地 P 实际翻转");
                    assert_eq!(sync.pc_paused, on, "P 立即等于这次点击");
                    next_press += 1;
                }
                let current_intent = if next_press == 0 {
                    false
                } else {
                    presses[next_press - 1].1
                };
                assert_eq!(sync.pc_paused, current_intent, "delay={delay} tick={tick}");
                let observation = sync.observe(phone.gate, at(base, tick_ms), true);
                assert_eq!(
                    observation.pc_paused, current_intent,
                    "delay={delay} tick={tick}: 回声不改写最新本地意图"
                );
                assert_eq!(observation.reply, sync.command, "回包就是状态机命令 C");
                if let Some(v) = observation.remote_applied {
                    applied.push((tick, v));
                }
                phone.inbox.push_back((tick + delay, observation.reply));
                replies.push(observation.reply);
            }
            assert!(next_press == presses.len());
            assert!(
                applied.is_empty(),
                "delay={delay}: 本地连点的回声不应记成远端操作 {applied:?}"
            );
            assert_eq!(sync.pc_paused, final_intent, "delay={delay}: P=最终意图");
            assert_eq!(sync.command, final_intent, "delay={delay}: C=最终意图");
            assert!(
                sync.pending_since.is_none(),
                "delay={delay}: pending 已获确认"
            );
            assert!(sync.remote_candidate.is_none());
            assert_eq!(phone.gate, final_intent, "delay={delay}: 手机闸门收敛");
            assert_eq!(phone.last_pc_paused, final_intent);
            // 回包流：保持窗口前全是旧 false，之后全是新 true，没有第二次切换。
            let transitions: Vec<usize> = replies
                .windows(2)
                .enumerate()
                .filter(|(_, pair)| pair[0] != pair[1])
                .map(|(i, _)| i + 1)
                .collect();
            assert_eq!(transitions.len(), 1, "delay={delay}: replies={replies:?}");
            let switch = transitions[0];
            assert!(replies[..switch].iter().all(|&r| !r));
            assert!(replies[switch..].iter().all(|&r| r));
            // 切换发生在最后一次点击(8320ms)之后至少 300ms 保持窗口，且之后不再变化。
            assert!(
                switch as u64 * HEARTBEAT_MS >= 8320 + 300,
                "delay={delay}: switch={switch}"
            );
            assert!(
                replies.len() - switch >= 12,
                "delay={delay}: 尾部应稳定足够多拍"
            );
        }
    }

    /// 跨轮清理：本轮已经确认暂停 true 时 guard 结束/reset 把 P、C 一起清回 false；
    /// 之后没有活跃归属，迟到的手机 true 心跳与队列里旧 true 回包都不能把 P 再翻起来，
    /// 空闲回包持续发 false，最终手机闸门/L 也被纠正为 false，CPUI 不再拉锯。
    #[test]
    fn reset_then_idle_replies_drain_stale_pause_without_rebound() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let mut phone = SimPhone::new(2);
        // 先建立稳定暂停：tick0 P=true；tick2 广播 C=true；tick4 手机应用并上报确认。
        assert!(sync.local_command(true, base));
        for tick in 0..=4u64 {
            let observation = heartbeat(&mut sync, &mut phone, base, tick);
            if tick < 2 {
                assert_eq!((observation.pc_paused, observation.reply), (true, false));
            }
        }
        assert!(sync.pc_paused && sync.command && sync.pending_since.is_none());
        assert!(phone.gate && phone.last_pc_paused, "reset 前手机确实暂停着");
        // 模拟队列里还有几个旧 C=true 回包（重复同值，对已确认 Android 是 no-op）。
        phone.inbox.push_back((5, true));
        phone.inbox.push_back((6, true));
        assert!(!phone.inbox.is_empty());

        // 接收结束：ReceivingGuard::drop 先清 RECEIVING，再 reset；此刻 owned=false。
        sync.reset(at(base, 5 * HEARTBEAT_MS));
        assert!(!sync.pc_paused && !sync.command && !sync.cancelled);
        let mut replies = Vec::new();
        let mut remote_events = Vec::new();
        for tick in 5..=16u64 {
            phone.deliver_replies(tick);
            let observation = sync.observe(phone.gate, at(base, tick * HEARTBEAT_MS), false);
            assert_eq!(
                observation.pc_paused, false,
                "tick {tick}: reset 后无归属，迟到报告不得再暂停"
            );
            assert_eq!(
                observation.reply, false,
                "tick {tick}: 每帧仍回命令 C=false"
            );
            if let Some(v) = observation.remote_applied {
                remote_events.push((tick, v));
            }
            assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
            phone
                .inbox
                .push_back((tick + phone.reply_delay_ticks, observation.reply));
            replies.push(observation.reply);
        }
        assert!(
            remote_events.is_empty(),
            "清理期间没有真实远端变化: {remote_events:?}"
        );
        assert!(
            replies.iter().all(|&r| !r),
            "reset 后所有回包都是 false，不会再交替: {replies:?}"
        );
        assert!(!sync.pc_paused && !sync.command);
        assert!(
            !phone.gate && !phone.last_pc_paused,
            "手机迟到的暂停最终被 C=false 释放"
        );
    }

    /// Reviewer P0 + 二次复审 A/D：单次本地暂停后，手机报告比 250ms 快、而回包单程
    /// 很慢。2s 让位窗内的慢确认必须正常成功；超过让位窗时只进入排空观察，不能把在途
    /// 的 true/false 回包回声当成手机用户的新操作。排空期用户再次暂停/继续只能在本地
    /// 更新 P，不能解除隔离重排交替回包；极端 6s 慢回包也必须保持隔离直到 FIFO 排空。
    #[test]
    fn slow_reply_echoes_never_restart_oscillation_after_override_or_ack() {
        let report_ms = 100u64;
        let report_phase = 17u64;
        // (one-way reply delay ms, follow-up click mode ms, final intent,
        //  expected reply transitions, whether settle must have been used)
        for (reply_delay_ms, follow_up_ms, expected_final, expected_switches, expect_settle) in [
            (1200u64, 0u64, true, 1usize, false),
            (2600, 0, false, 2, true),
            (2600, 4000, true, 3, true),
            (2600, 4200, false, 2, true),
            (6000, 0, false, 2, true),
        ] {
            let base = Instant::now();
            let mut sync = PauseSync::new(base);
            let mut gate = false;
            let mut last_pc_paused = false;
            let mut inbox: VecDeque<(u64, bool)> = VecDeque::new();
            let mut replies = Vec::new();
            let mut remote_events = Vec::new();
            let mut saw_settle = false;
            for now in 0..=40_000u64 {
                while inbox.front().is_some_and(|(arrives, _)| *arrives <= now) {
                    let (_, reply) = inbox.pop_front().unwrap();
                    // Android applyPcPause: only a different reply changes gate/L.
                    if reply != last_pc_paused {
                        last_pc_paused = reply;
                        gate = reply;
                    }
                }
                if now == 1000 {
                    assert!(sync.local_command(true, at(base, now)));
                    assert!(sync.pc_paused, "local pause is immediate");
                }
                // 2600ms scenario fell back to running at 3317ms. A natural retry at
                // 4000ms (pause) or pause@4000 + resume@4200 must stay local while
                // the abandoned replies drain; only then may the final intent go out.
                if follow_up_ms == 4000 && now == 4000 {
                    assert!(sync.local_command(true, at(base, now)));
                    assert!(
                        sync.settle_since.is_some(),
                        "retry stays local while settling"
                    );
                }
                if follow_up_ms == 4200 && now == 4000 {
                    assert!(sync.local_command(true, at(base, now)));
                }
                if follow_up_ms == 4200 && now == 4200 {
                    assert!(sync.local_command(false, at(base, now)));
                    assert!(
                        sync.settle_since.is_some(),
                        "resume stays local while settling"
                    );
                }
                if now >= report_phase && (now - report_phase) % report_ms == 0 {
                    let observation = sync.observe(gate, at(base, now), true);
                    if let Some(value) = observation.remote_applied {
                        remote_events.push((now, value));
                    }
                    if sync.settle_since.is_some() {
                        saw_settle = true;
                    }
                    replies.push(observation.reply);
                    inbox.push_back((now + reply_delay_ms, observation.reply));
                }
            }
            // 1.2s reply delay is within the 2s yield window: original pause succeeds.
            // 2.6s exceeds it: unconfirmed command yields, then drains; a retry during
            // drain is delivered once after FIFO quiescence. 6s delay still drains
            // because fallback never fires after divergence was observed.
            assert_eq!(sync.pc_paused, expected_final, "delay={reply_delay_ms}");
            assert_eq!(sync.command, expected_final, "delay={reply_delay_ms}");
            assert_eq!(gate, expected_final, "delay={reply_delay_ms}: phone gate");
            assert_eq!(last_pc_paused, expected_final, "delay={reply_delay_ms}");
            assert_eq!(saw_settle, expect_settle, "delay={reply_delay_ms}");
            assert!(
                remote_events.is_empty(),
                "echoes/timeout yield are never confirmed phone actions: {remote_events:?}"
            );
            assert!(sync.pending_since.is_none() && sync.settle_since.is_none());
            assert!(sync.remote_candidate.is_none());
            let expected_transitions: Vec<(bool, bool)> = (0..expected_switches)
                .map(|i| {
                    if i % 2 == 0 {
                        (false, true)
                    } else {
                        (true, false)
                    }
                })
                .collect();
            let transitions: Vec<(bool, bool)> = replies
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .map(|pair| (pair[0], pair[1]))
                .collect();
            assert_eq!(
                transitions, expected_transitions,
                "delay={reply_delay_ms} follow_up={follow_up_ms} replies={replies:?}"
            );
            let tail = replies.len() - 50;
            assert!(
                replies[tail..].iter().all(|&reply| reply == expected_final),
                "delay={reply_delay_ms} follow_up={follow_up_ms}: last replies must stay constant"
            );
        }
    }

    /// Reviewer P1：上轮以暂停 true 结束，reset 后新一轮的手机闸门重置为 false，但一条
    /// 旧 PAUSE_REPLY(true) 迟到；新轮 false 回包单程 600ms 或 2600ms。排空保护必须
    /// 阻止 PC 把这条旧回声确认成新的手机暂停。保护窗内手机用户真实持续暂停仍会在
    /// 窗后按 3 拍/500ms 确认一次并生效。
    #[test]
    fn new_round_quarantines_late_old_true_then_follows_a_real_phone_pause() {
        fn run_new_round(
            base: Instant,
            inject_old_true: bool,
            phone_pauses_at: Option<u64>,
            reply_delay_ms: u64,
        ) -> (PauseSync, Vec<(u64, bool)>, Vec<bool>, bool, bool, u64) {
            let mut sync = PauseSync::new(base);
            // 上一轮先在 PC 本机建立并确认暂停 C=true。
            assert!(sync.local_command(true, base));
            let broadcast = beat(&mut sync, base, false, 300);
            assert_eq!((broadcast.pc_paused, broadcast.reply), (true, true));
            assert!(sync.pending_since.is_some());
            let ack = beat(&mut sync, base, true, 500);
            assert_eq!((ack.pc_paused, ack.reply), (true, true));
            assert!(sync.pending_since.is_none() && sync.command);

            // 上一轮结束（ReceivingGuard::drop -> reset）。这一刻手机新轮稍后才重置。
            sync.reset(at(base, 1000));
            let drain_until_ms = 1000 + ms_of(RELEASE_DRAIN_GRACE);
            assert_eq!(sync.release_drain_until, Some(at(base, drain_until_ms)));
            let mut gate = false;
            let mut last_pc_paused = false;
            let mut inbox: VecDeque<(u64, bool)> = VecDeque::new();
            if inject_old_true {
                // 旧轮已经写出的 true 在新轮开始后 20ms 才抵达手机单读线程。
                inbox.push_back((1020, true));
            }
            let mut remote_events = Vec::new();
            let mut replies = Vec::new();
            let mut quarantined_true_reports = 0u64;
            for now in 1000..=8000u64 {
                while inbox.front().is_some_and(|(arrives, _)| *arrives <= now) {
                    let (_, reply) = inbox.pop_front().unwrap();
                    if reply != last_pc_paused {
                        last_pc_paused = reply;
                        gate = reply;
                    }
                }
                if phone_pauses_at == Some(now) {
                    gate = true; // phone user acts locally; lastPcPaused is unchanged
                }
                if now >= 1100 && (now - 1100) % 250 == 0 {
                    let observation = sync.observe(gate, at(base, now), true);
                    if let Some(value) = observation.remote_applied {
                        remote_events.push((now, value));
                    }
                    if now < drain_until_ms && gate {
                        assert_eq!(observation.pc_paused, false, "quarantined at {now}");
                        assert_eq!(observation.reply, false, "keep releasing at {now}");
                        assert!(sync.remote_candidate.is_none());
                        quarantined_true_reports += 1;
                    }
                    replies.push(observation.reply);
                    inbox.push_back((now + reply_delay_ms, observation.reply));
                }
            }
            (
                sync,
                remote_events,
                replies,
                gate,
                last_pc_paused,
                quarantined_true_reports,
            )
        }

        let base = Instant::now();
        // 只有旧 true 回包造成的短暂手机暂停：排空期内 PC 始终 false，手机随后也回到 false。
        // 2.6s 慢回包 must also stay quarantined (reviewer C): 4s release grace covers it.
        for (reply_delay_ms, expected_quarantined_true) in [(600u64, 3u64), (2600, 11)] {
            let (sync, remote, replies, gate, last, quarantined) =
                run_new_round(base, true, None, reply_delay_ms);
            assert_eq!(
                quarantined, expected_quarantined_true,
                "delay={reply_delay_ms}: stale true reports quarantined until corrected"
            );
            assert!(
                remote.is_empty(),
                "delay={reply_delay_ms}: late old true is not a remote phone action: {remote:?}"
            );
            assert!(!sync.pc_paused && !sync.command);
            assert!(
                !gate && !last,
                "delay={reply_delay_ms}: phone gate/L corrected by repeated new-round false"
            );
            assert!(
                replies.iter().all(|&reply| !reply),
                "delay={reply_delay_ms}: no pause rebound: {replies:?}"
            );
            assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
            assert!(sync.settle_since.is_none());
        }

        // 保护窗内手机用户真实暂停：先隔离旧回声，窗后 3 拍/500ms 确认一次并生效。
        let (sync, remote, replies, gate, last, _) = run_new_round(base, false, Some(1200), 600);
        assert_eq!(remote, vec![(5600, true)]);
        assert!(sync.pc_paused && sync.command);
        assert!(gate && last);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        let transitions: Vec<usize> = replies
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[0] != pair[1])
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(
            transitions.len(),
            1,
            "drain false replies then one follow-up true: {replies:?}"
        );
        assert_eq!((replies[0], *replies.last().unwrap()), (false, true));
    }

    /// Reviewer 二次复审 B：超时让位时 C/P 已是 false、pending 已清，只剩 settle 与
    /// 在途的 abandoned true 回包。若此时本轮结束/取消 reset 并立刻进入新轮，排空保护
    /// 仍必须武装，否则旧 true 会让新轮误暂停并持续拉锯。
    #[test]
    fn reset_during_settle_quarantines_abandoned_true_in_the_next_round() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let report_ms = 100u64;
        let report_phase = 17u64;
        let reply_delay_ms = 2600u64;
        let mut gate = false;
        let mut last_pc_paused = false;
        let mut inbox: VecDeque<(u64, bool)> = VecDeque::new();
        let mut remote_events = Vec::new();
        let mut replies_before_reset = Vec::new();
        let mut replies_after_reset = Vec::new();
        let mut reset = false;
        for now in 0..=12_000u64 {
            while inbox.front().is_some_and(|(arrives, _)| *arrives <= now) {
                let (_, reply) = inbox.pop_front().unwrap();
                if reply != last_pc_paused {
                    last_pc_paused = reply;
                    gate = reply;
                }
            }
            if now == 1000 {
                assert!(sync.local_command(true, at(base, now)));
            }
            if now == 3500 {
                assert!(
                    sync.settle_since.is_some()
                        && sync.command == false
                        && sync.pending_since.is_none(),
                    "timeout fallback happened; abandoned true replies are still in flight"
                );
                // ReceivingGuard ends/cancels while draining, then a new round begins
                // immediately. Phone resets its new pauseGate and lastPcPaused to false.
                sync.reset(at(base, now));
                gate = false;
                last_pc_paused = false;
                assert_eq!(
                    sync.release_drain_until,
                    Some(at(base, now) + RELEASE_DRAIN_GRACE),
                    "reset during settle must still arm the next-round release guard"
                );
                reset = true;
            }
            if now >= report_phase && (now - report_phase) % report_ms == 0 {
                let observation = sync.observe(gate, at(base, now), true);
                if let Some(value) = observation.remote_applied {
                    remote_events.push((now, value));
                }
                if reset {
                    assert_eq!(
                        observation.pc_paused, false,
                        "new round stays running at {now}"
                    );
                    assert_eq!(
                        observation.reply, false,
                        "new round keeps replying false at {now}"
                    );
                    replies_after_reset.push(observation.reply);
                } else {
                    replies_before_reset.push(observation.reply);
                }
                inbox.push_back((now + reply_delay_ms, observation.reply));
            }
        }
        assert!(reset && replies_before_reset.iter().any(|&r| r));
        assert!(
            remote_events.is_empty(),
            "abandoned true echoes from last round are never new remote pauses: {remote_events:?}"
        );
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert!(sync.settle_since.is_none());
        assert!(
            !gate && !last_pc_paused,
            "phone new-round gate/L end released"
        );
        assert!(
            replies_after_reset.iter().all(|&reply| !reply),
            "new-round replies never alternate: {replies_after_reset:?}"
        );
    }

    /// Reviewer P2：手机短暂抖动先到两拍 true，随后 PC 在 300ms 保持窗内先点暂停再点
    /// 继续（最终意图 false）；第三拍旧 true 不能继承点击前的候选拍数/计时，把最终
    /// 继续覆盖成假「手机端暂停」再翻回去。
    #[test]
    fn local_clicks_clear_a_remote_candidate_collected_before_them() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // 手机连续两拍短暂 true（真实手机本地暂停候选 beats=2，还未满窗）。
        let p1 = beat(&mut sync, base, true, 0);
        let p2 = beat(&mut sync, base, true, 250);
        assert_eq!((p1.pc_paused, p2.pc_paused), (false, false));
        assert_eq!(sync.remote_candidate.map(|c| c.beats), Some(2));

        // PC 本地暂停，再在保持窗内继续：最终 P=false == C，返回原稳定态。
        assert!(sync.local_command(true, at(base, 260)));
        assert!(
            sync.remote_candidate.is_none(),
            "local intent drops old candidate"
        );
        assert!(sync.local_command(false, at(base, 400)));
        assert!(sync.remote_candidate.is_none());

        // 第三拍旧 true 只能从一拍重新算；随后手机恢复报 false，不产生任何翻转。
        let third = beat(&mut sync, base, true, 500);
        assert_eq!(
            (third.pc_paused, third.reply, third.remote_applied),
            (false, false, None)
        );
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1))
        );
        let back = beat(&mut sync, base, false, 750);
        assert_eq!(
            (back.pc_paused, back.reply, back.remote_applied),
            (false, false, None)
        );
        assert!(sync.remote_candidate.is_none());
        for ms in [1000u64, 1250, 1500, 2000] {
            let o = beat(&mut sync, base, false, ms);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (false, false, None)
            );
            assert!(o.remote_applied.is_none());
        }
        assert!(!sync.pc_paused && !sync.command && sync.pending_since.is_none());
    }

    /// 取消确认框 hold：只本地冻结 P=true，绝不因 P!=C 自动广播 C=true；即使长时间
    /// （>2s 慢链路）手机一直报告运行 false，也不产生 pending/fallback，P 始终为 true。
    /// end 在无手机暂停证据时只恢复 P=false，不直接改 C，第二次 end 为 Stale。
    #[test]
    fn dialog_hold_freezes_locally_without_broadcast_even_on_slow_link() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.begin_dialog_pause(base));
        assert!(sync.pc_paused);
        assert!(!sync.command, "dialog 自动暂停不得把广播命令 C 置 true");
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        assert!(sync.pending_since.is_none());

        for ms in [0u64, 100, 250, 500, 1000, 2000, 2500, 3000, 5000] {
            let o = beat(&mut sync, base, false, ms);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (true, false, None),
                "慢链路/长 dialog at {ms}ms: P 必须保持冻结且回包仍是旧 false"
            );
            assert!(!sync.command, "C 不能因 dialog 自动变 true at {ms}ms");
            assert!(
                sync.pending_since.is_none(),
                "dialog 不产生本机广播 pending"
            );
            assert!(sync.settle_since.is_none());
            assert_eq!(sync.dialog, Some(DialogHold::Owned));
            assert!(sync.remote_candidate.is_none());
        }

        // 已有 dialog 时再次 begin 必须拒绝：不改 P、不重装/替换 hold、不刷新计时。
        let before = sync.last_local_change;
        assert!(!sync.begin_dialog_pause(at(base, 5100)));
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        assert_eq!(sync.last_local_change, before);
        assert!(sync.pc_paused && !sync.command);

        assert_eq!(
            sync.end_dialog_pause(at(base, 5100)),
            DialogPauseRelease::Resumed
        );
        assert!(!sync.pc_paused);
        assert!(!sync.command, "end Resumed 不直接改 C");
        assert!(sync.dialog.is_none());
        assert_eq!(sync.last_local_change, at(base, 5100));
        assert!(sync.pending_since.is_none());
        let after = beat(&mut sync, base, false, 5150);
        assert_eq!(
            (after.pc_paused, after.reply, after.remote_applied),
            (false, false, None)
        );
        assert_eq!(
            sync.end_dialog_pause(at(base, 5200)),
            DialogPauseRelease::Stale,
            "hold 只消费一次"
        );
        assert!(!sync.pc_paused && !sync.command);
    }

    /// 原本已经手动暂停时 begin 返回 false 且不安装 hold；旧 API `local_command(true)`
    /// 仍是普通本机暂停：按 300ms 保持窗后单飞广播 C=true。dialog 结束后再用手动 pause，
    /// 同样恢复普通广播，不被 dialog 残留逻辑吞掉。
    #[test]
    fn dialog_begin_refuses_already_manual_pause_and_old_pause_api_still_broadcasts() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.local_command(true, base));
        assert!(sync.pc_paused);
        assert!(
            !sync.begin_dialog_pause(at(base, 10)),
            "原本手动暂停：begin 必须 false"
        );
        assert!(sync.dialog.is_none());
        assert!(sync.pc_paused && !sync.command);
        assert_eq!(
            sync.end_dialog_pause(at(base, 20)),
            DialogPauseRelease::Stale,
            "begin=false 未安装 hold，误调 end 也只是无操作"
        );
        assert!(sync.pc_paused);

        let hold_ms = ms_of(LOCAL_CLICK_HOLD);
        let before = beat(&mut sync, base, false, hold_ms - 1);
        assert_eq!((before.pc_paused, before.reply), (true, false));
        assert!(sync.pending_since.is_none());
        let broadcast = beat(&mut sync, base, false, hold_ms);
        assert_eq!(
            (
                broadcast.pc_paused,
                broadcast.reply,
                broadcast.remote_applied
            ),
            (true, true, None),
            "普通 pause 旧 API 仍按原规则广播 true"
        );
        assert!(sync.command && sync.pending_since.is_some());
        let ack = beat(&mut sync, base, true, hold_ms + 250);
        assert_eq!((ack.reply, ack.remote_applied), (true, None));
        assert!(sync.pc_paused && sync.pending_since.is_none());

        // 另一份干净状态：dialog 结束后，普通 pause(true) 必须完全恢复广播行为。
        let mut after_dialog = PauseSync::new(base);
        assert!(after_dialog.begin_dialog_pause(base));
        assert!(
            !after_dialog.begin_dialog_pause(at(base, 10)),
            "已有 dialog 时 begin=false"
        );
        assert_eq!(after_dialog.dialog, Some(DialogHold::Owned));
        assert_eq!(
            after_dialog.last_local_change, base,
            "重复 begin 不改原 hold"
        );
        assert_eq!(
            after_dialog.end_dialog_pause(at(base, 20)),
            DialogPauseRelease::Resumed
        );
        assert!(!after_dialog.pc_paused && after_dialog.dialog.is_none());
        assert!(after_dialog.local_command(true, at(base, 100)));
        let early = beat(&mut after_dialog, base, false, 399);
        assert_eq!((early.pc_paused, early.reply), (true, false));
        assert!(after_dialog.pending_since.is_none());
        let sent = beat(&mut after_dialog, base, false, 400);
        assert_eq!(
            (sent.pc_paused, sent.reply, sent.remote_applied),
            (true, true, None)
        );
        assert!(after_dialog.command && after_dialog.pending_since.is_some());
    }

    /// H1 方向一：手机真实本地暂停候选**先于**取消点击存在两拍；begin 必须保留候选、
    /// 不因 dialog 自动广播 C=true；第三/四拍按 3 拍/500ms 确认后来源由手机接管
    /// (`remote_applied=Some(true)`)，Continue 只能 LeftPaused，绝不恢复手机真实暂停。
    #[test]
    fn h1_phone_candidate_before_dialog_is_preserved_and_continues_to_real_takeover() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        let first = beat(&mut sync, base, true, 0);
        assert_eq!(
            (first.pc_paused, first.reply, first.remote_applied),
            (false, false, None)
        );
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1))
        );

        assert!(
            sync.begin_dialog_pause(at(base, 10)),
            "运行中允许 dialog 本地冻结"
        );
        assert!(sync.pc_paused && !sync.command);
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1)),
            "已存在的手机暂停候选不得被 begin 清掉或重置"
        );

        // 第二拍：仍不足 3 拍/500ms；P 已 true 超过保持窗但 dialog hold 阻止自动广播。
        let second = beat(&mut sync, base, true, 400);
        assert_eq!(
            (second.pc_paused, second.reply, second.remote_applied),
            (true, false, None)
        );
        assert!(!sync.command, "t=400ms 尚未确认远端，C 必须仍是旧 false");
        assert!(sync.pending_since.is_none());
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 2))
        );
        assert_eq!(sync.dialog, Some(DialogHold::Owned));

        // 第三拍距首拍 600ms：现有确认规则生效，真实手机暂停接管来源。
        let takeover = beat(&mut sync, base, true, 600);
        assert_eq!(
            (takeover.pc_paused, takeover.reply, takeover.remote_applied),
            (true, true, Some(true)),
            "P 未改变但来源由 dialog 转为真实手机暂停，应报远端接管"
        );
        assert!(sync.command && sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert_eq!(sync.dialog, Some(DialogHold::TakenOver));

        assert_eq!(
            sync.end_dialog_pause(at(base, 700)),
            DialogPauseRelease::LeftPaused,
            "Continue 不得把已确认的真实手机暂停恢复"
        );
        assert!(sync.pc_paused && sync.command);
        assert!(sync.dialog.is_none());
        let stable = beat(&mut sync, base, true, 750);
        assert_eq!(
            (stable.pc_paused, stable.reply, stable.remote_applied),
            (true, true, None)
        );
    }

    /// H1 方向二：点击取消时手机仍在运行，手机暂停是 dialog 打开之后才出现的本地
    /// 真实操作。dialog 期间同样从 3 拍/500ms 确认；确认后来源接管，长 dialog 的
    /// Continue 只能 LeftPaused。C 从旧稳定 false 变 true 只因手机真实暂停确认。
    #[test]
    fn h1_phone_pause_after_dialog_click_is_confirmed_and_never_auto_resumed() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.begin_dialog_pause(base));
        assert!(sync.pc_paused && !sync.command);

        let p1 = beat(&mut sync, base, true, 100);
        assert_eq!(
            (p1.pc_paused, p1.reply, p1.remote_applied),
            (true, false, None)
        );
        assert!(!sync.command);
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1))
        );
        let p2 = beat(&mut sync, base, true, 350);
        assert_eq!(
            (p2.pc_paused, p2.reply, p2.remote_applied),
            (true, false, None)
        );
        assert!(
            !sync.command,
            "两拍时尚未确认，C 仍不能被 dialog 或候选提前改 true"
        );
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 2))
        );

        let takeover = beat(&mut sync, base, true, 600);
        assert_eq!(
            (takeover.pc_paused, takeover.reply, takeover.remote_applied),
            (true, true, Some(true)),
            "点击后手机才本地暂停：第三拍确认并标记来源接管"
        );
        assert!(sync.command && sync.pending_since.is_none());
        assert_eq!(sync.dialog, Some(DialogHold::TakenOver));

        // 长 dialog（超过旧 2s fallback 窗口）期间手机持续报 true：不再有远端事件，P/C 稳。
        for ms in [700u64, 1000, 1500, 2100, 2600, 3200] {
            let o = beat(&mut sync, base, true, ms);
            assert_eq!((o.pc_paused, o.reply, o.remote_applied), (true, true, None));
            assert_eq!(sync.dialog, Some(DialogHold::TakenOver));
        }
        assert_eq!(
            sync.end_dialog_pause(at(base, 3300)),
            DialogPauseRelease::LeftPaused
        );
        assert!(sync.pc_paused && sync.command);
        assert!(sync.dialog.is_none());
    }

    /// H1 短 dialog + 手机持续真实暂停（两方向）：候选刚形成（先于点击或点击后才来）
    /// 宿主立刻 Continue，返回 LeftPaused 并保留内部 Releasing 观望；host令牌已消费，
    /// 第二次 end 为 Stale 且不提前清观望。手机持续 true 至 3 拍/500ms 后来源转真实
    /// 远端暂停接管，P=C=true 保持，绝不恢复运行。
    #[test]
    fn h1_short_dialog_continue_keeps_sustained_phone_pause_via_releasing() {
        let base = Instant::now();
        // ---- 点击后才出现手机真实暂停：仅一拍候选 → 立刻 end ----
        let mut after_click = PauseSync::new(base);
        assert!(after_click.begin_dialog_pause(base));
        let first = beat(&mut after_click, base, true, 100);
        assert_eq!((first.pc_paused, first.reply), (true, false));
        assert_eq!(after_click.remote_candidate.map(|c| c.value), Some(true));
        assert_eq!(
            after_click.end_dialog_pause(at(base, 150)),
            DialogPauseRelease::LeftPaused,
            "候选正在形成，Continue 不能恢复手机真实暂停"
        );
        assert!(after_click.pc_paused && !after_click.command);
        assert_eq!(
            after_click.dialog,
            Some(DialogHold::Releasing),
            "首次 end 遇未确认候选：保留内部 Releasing hold 阻止广播"
        );
        assert!(after_click.pending_since.is_none());
        // 第二次 end：host令牌已消费 → Stale，且不能提前清掉内部观望。
        assert_eq!(
            after_click.end_dialog_pause(at(base, 180)),
            DialogPauseRelease::Stale
        );
        assert_eq!(after_click.dialog, Some(DialogHold::Releasing));
        assert!(after_click.pc_paused && !after_click.command);
        assert_eq!(
            after_click.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1)),
            "Releasing 只观望，不丢未确认候选"
        );
        // 候选继续：第二拍到350ms仍不满3拍/500ms，继续回旧 C=false、不广播 true。
        let second = beat(&mut after_click, base, true, 350);
        assert_eq!(
            (second.pc_paused, second.reply, second.remote_applied),
            (true, false, None)
        );
        assert!(!after_click.command && after_click.pending_since.is_none());
        assert_eq!(after_click.dialog, Some(DialogHold::Releasing));
        assert_eq!(
            after_click.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 2))
        );
        // 第三拍距首拍500ms：真实远端暂停确认，来源接管并保持暂停。
        let confirm = beat(&mut after_click, base, true, 600);
        assert_eq!(
            (confirm.pc_paused, confirm.reply, confirm.remote_applied),
            (true, true, Some(true)),
            "持续 true 至3拍/500ms：转真实远端暂停接管，绝不恢复运行"
        );
        assert!(after_click.command && after_click.pc_paused);
        assert!(after_click.dialog.is_none());
        assert!(after_click.pending_since.is_none() && after_click.remote_candidate.is_none());
        for ms in [850u64, 1100, 1500] {
            let o = beat(&mut after_click, base, true, ms);
            assert_eq!((o.pc_paused, o.reply, o.remote_applied), (true, true, None));
        }
        assert_eq!(
            after_click.end_dialog_pause(at(base, 1600)),
            DialogPauseRelease::Stale
        );
        assert!(after_click.pc_paused && after_click.command);

        // ---- 候选先于点击：两拍已存在 → 立刻 end ----
        let mut before_click = PauseSync::new(base);
        assert_eq!(beat(&mut before_click, base, true, 0).pc_paused, false);
        assert_eq!(beat(&mut before_click, base, true, 250).pc_paused, false);
        assert_eq!(before_click.remote_candidate.map(|c| c.beats), Some(2));
        assert!(before_click.begin_dialog_pause(at(base, 260)));
        assert_eq!(
            before_click.end_dialog_pause(at(base, 270)),
            DialogPauseRelease::LeftPaused
        );
        assert!(before_click.pc_paused && !before_click.command);
        assert_eq!(before_click.dialog, Some(DialogHold::Releasing));
        assert_eq!(before_click.remote_candidate.map(|c| c.beats), Some(2));
        assert_eq!(
            before_click.end_dialog_pause(at(base, 280)),
            DialogPauseRelease::Stale,
            "第二次 end 为 Stale，不提前清 Releasing"
        );
        assert_eq!(before_click.dialog, Some(DialogHold::Releasing));
        // 第三拍（距首拍 500ms）确认手机暂停；P 保持 true，C 跟随真实远端确认变 true。
        let confirm = beat(&mut before_click, base, true, 500);
        assert_eq!(
            (confirm.pc_paused, confirm.reply, confirm.remote_applied),
            (true, true, Some(true)),
            "Releasing 期间持续 true 确认：来源接管并保持暂停"
        );
        assert!(before_click.pc_paused && before_click.command);
        assert!(before_click.dialog.is_none() && before_click.remote_candidate.is_none());
        for ms in [750u64, 1000, 1250] {
            let o = beat(&mut before_click, base, true, ms);
            assert_eq!((o.pc_paused, o.reply, o.remote_applied), (true, true, None));
        }
    }

    /// 复审 MEDIUM 精确反例：t0 begin Owned(P=true,C=false)；t100 手机本地暂停只到
    /// 第一拍候选；t150 Continue 返回 LeftPaused 并保留 Releasing hold；t350 手机已恢复
    /// false，必须清候选并自动恢复 P=false/dialog=None，本帧 reply=false、无 pending true；
    /// 之后即便过了 300ms 保持窗也绝不能把 C=true 广播出去固化暂停。第二次 end 为 Stale。
    #[test]
    fn early_continue_observes_candidate_and_auto_resumes_when_phone_returns_false() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.begin_dialog_pause(base));
        assert!(sync.pc_paused && !sync.command);
        assert_eq!(sync.dialog, Some(DialogHold::Owned));

        // t100：手机本地暂停第一拍到达，仅为候选。
        let p1 = beat(&mut sync, base, true, 100);
        assert_eq!(
            (p1.pc_paused, p1.reply, p1.remote_applied),
            (true, false, None)
        );
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1))
        );
        assert_eq!(sync.dialog, Some(DialogHold::Owned));

        // t150：宿主 Continue。不能把 P 恢复，也不能把 hold 清成无主状态。
        assert_eq!(
            sync.end_dialog_pause(at(base, 150)),
            DialogPauseRelease::LeftPaused,
            "只一拍真手机暂停候选：Continue 必须继续观望"
        );
        assert!(sync.pc_paused, "不能提前恢复运行");
        assert!(!sync.command, "不能因 Continue 把 C 改成 true");
        assert_eq!(sync.dialog, Some(DialogHold::Releasing));
        assert!(sync.pending_since.is_none() && sync.settle_since.is_none());
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((true, 1))
        );

        // 再次 end：Token 已消费 → Stale，且 Releasing 观望必须原样保留。
        assert_eq!(
            sync.end_dialog_pause(at(base, 180)),
            DialogPauseRelease::Stale
        );
        assert_eq!(sync.dialog, Some(DialogHold::Releasing));
        assert!(sync.pc_paused && !sync.command);

        // t350（已超过 begin+300ms 保持窗）：手机已恢复运行 false == C，候选被清。
        let back = beat(&mut sync, base, false, 350);
        assert_eq!(
            (back.pc_paused, back.reply, back.remote_applied),
            (false, false, None),
            "手机回 false 清候选：自动解除 dialog 暂停且本帧只回旧 C=false"
        );
        assert!(
            !sync.pc_paused && !sync.command,
            "最终 P=C=false，绝不能广播 true"
        );
        assert!(sync.dialog.is_none(), "Releasing 自动收口后内部 hold 清除");
        assert!(sync.remote_candidate.is_none());
        assert!(sync.pending_since.is_none());
        assert!(sync.settle_since.is_none());
        assert_eq!(sync.last_local_change, at(base, 350));

        // 之后多个心跳均已远过 300ms：P/C 一直 false、reply false、无 pending/auto true。
        for ms in [600u64, 1000, 1500, 2200, 3000] {
            let o = beat(&mut sync, base, false, ms);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (false, false, None),
                "at {ms}ms 手机已恢复运行，不能被已消费的 dialog 重新暂停"
            );
            assert!(!sync.pc_paused && !sync.command && sync.dialog.is_none());
            assert!(sync.remote_candidate.is_none());
            assert!(sync.pending_since.is_none() && sync.settle_since.is_none());
        }
        assert_eq!(
            sync.end_dialog_pause(at(base, 3100)),
            DialogPauseRelease::Stale
        );
        assert!(!sync.pc_paused && !sync.command);
    }

    /// 稍后 Esc：dialog 一直开着且未调用过 end；手机只短暂报两拍 true 后又自己回到
    /// false（候选在 Owned 阶段被清，不是 Releasing），之后 Esc 应返回 Resumed 恢复运行。
    /// 与「先 Continue 进入 Releasing，第二次 end 为 Stale」区分。
    #[test]
    fn later_escape_after_phone_returned_false_while_dialog_still_open_resumes() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.begin_dialog_pause(base));
        assert_eq!(beat(&mut sync, base, true, 100).reply, false);
        assert_eq!(beat(&mut sync, base, true, 350).reply, false);
        assert_eq!(sync.remote_candidate.map(|c| c.beats), Some(2));
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        // 手机自己恢复 false：候选取消，但宿主尚未 end，dialog 仍由 Owned 持有。
        let restored = beat(&mut sync, base, false, 450);
        assert_eq!(
            (restored.pc_paused, restored.reply, restored.remote_applied),
            (true, false, None)
        );
        assert!(sync.remote_candidate.is_none());
        assert_eq!(
            sync.dialog,
            Some(DialogHold::Owned),
            "尚未调用 end，不能自动消费 dialog"
        );
        assert!(sync.pc_paused);
        // 稍后 Esc 调 end：无确认/无候选/仍由本 dialog 引入 → Resumed，不直接改 C。
        assert_eq!(
            sync.end_dialog_pause(at(base, 800)),
            DialogPauseRelease::Resumed
        );
        assert!(!sync.pc_paused && !sync.command && sync.dialog.is_none());
        let after = beat(&mut sync, base, false, 850);
        assert_eq!(
            (after.pc_paused, after.reply, after.remote_applied),
            (false, false, None)
        );
        assert_eq!(
            sync.end_dialog_pause(at(base, 900)),
            DialogPauseRelease::Stale
        );
    }

    /// dialog 期间手机真实暂停已确认（来源接管 TakenOver），随后手机本地恢复 false 并
    /// 持续上报：3 拍/500ms 真实远端恢复推翻暂停，P/C 跟随 false；若 dialog 仍开着，
    /// 所有权过期，end 只能 Stale，不能再次声称 Resumed。
    #[test]
    fn real_phone_resume_during_dialog_clears_ownership_and_expires_hold() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        assert!(sync.begin_dialog_pause(base));
        assert_eq!(beat(&mut sync, base, true, 100).remote_applied, None);
        assert_eq!(beat(&mut sync, base, true, 350).remote_applied, None);
        let takeover = beat(&mut sync, base, true, 600);
        assert_eq!(
            (takeover.pc_paused, takeover.reply, takeover.remote_applied),
            (true, true, Some(true))
        );
        assert_eq!(sync.dialog, Some(DialogHold::TakenOver));

        // 手机用户本地继续：只动手机 gate；PC 仍重复已确认的 C=true，前两拍只观察。
        let f1 = beat(&mut sync, base, false, 850);
        let f2 = beat(&mut sync, base, false, 1100);
        assert_eq!(
            (f1.pc_paused, f1.reply, f1.remote_applied),
            (true, true, None)
        );
        assert_eq!(
            (f2.pc_paused, f2.reply, f2.remote_applied),
            (true, true, None)
        );
        assert_eq!(
            sync.remote_candidate.map(|c| (c.value, c.beats)),
            Some((false, 2))
        );
        assert_eq!(sync.dialog, Some(DialogHold::TakenOver));

        let resumed = beat(&mut sync, base, false, 1350);
        assert_eq!(
            (resumed.pc_paused, resumed.reply, resumed.remote_applied),
            (false, false, Some(false)),
            "真实手机关机式恢复：推翻自动暂停并记一次手机端继续"
        );
        assert!(
            sync.dialog.is_none(),
            "远端真实恢复后 dialog 所有权过期清除"
        );
        assert!(!sync.pc_paused && !sync.command);
        assert!(sync.pending_since.is_none() && sync.remote_candidate.is_none());
        assert_eq!(
            sync.end_dialog_pause(at(base, 1400)),
            DialogPauseRelease::Stale
        );
        assert!(!sync.pc_paused && !sync.command);
        let stable = beat(&mut sync, base, false, 1450);
        assert_eq!(
            (stable.pc_paused, stable.reply, stable.remote_applied),
            (false, false, None)
        );

        // 对照：dialog 点击后手机只短暂报两拍 true 又自己恢复 false（从未确认暂停），
        // 那只是收回候选；dialog 仍拥有自动暂停，Continue 应 Resumed。
        let mut glitch = PauseSync::new(base);
        assert!(glitch.begin_dialog_pause(base));
        assert_eq!(beat(&mut glitch, base, true, 100).remote_applied, None);
        assert_eq!(beat(&mut glitch, base, true, 350).remote_applied, None);
        assert_eq!(glitch.remote_candidate.map(|c| c.beats), Some(2));
        let back = beat(&mut glitch, base, false, 450);
        assert_eq!(
            (back.pc_paused, back.reply, back.remote_applied),
            (true, false, None)
        );
        assert!(glitch.remote_candidate.is_none());
        assert_eq!(glitch.dialog, Some(DialogHold::Owned));
        assert_eq!(
            glitch.end_dialog_pause(at(base, 500)),
            DialogPauseRelease::Resumed
        );
        assert!(!glitch.pc_paused && !glitch.command);
    }

    /// 手动 pause()/local_command 无论同值或异值都优先清除 dialog hold 归手动；cancel/reset
    /// 也清 hold；之后 end 为 Stale。手动同值 pause(true) 后旧 API 仍能正常广播。
    #[test]
    fn manual_cancel_and_reset_clear_dialog_hold() {
        let base = Instant::now();
        // ---- 手动再 pause(true)（同值）：P 不变，但来源改为手动，随后正常广播 ----
        let mut manual_same = PauseSync::new(base);
        assert!(manual_same.begin_dialog_pause(base));
        assert!(
            !manual_same.local_command(true, at(base, 50)),
            "P 本来就是 true，返回值仍只报 P 是否变化"
        );
        assert!(manual_same.pc_paused, "不得把手动暂停也恢复");
        assert!(
            manual_same.dialog.is_none(),
            "手动 pause 优先清除 dialog hold"
        );
        assert_eq!(
            manual_same.end_dialog_pause(at(base, 60)),
            DialogPauseRelease::Stale
        );
        assert!(manual_same.pc_paused);
        let sent = beat(&mut manual_same, base, false, 400);
        assert_eq!(
            (sent.pc_paused, sent.reply, sent.remote_applied),
            (true, true, None),
            "归手动的 pause(true) 走正常单飞广播 C=true"
        );
        assert!(manual_same.command && manual_same.pending_since.is_some());

        // ---- 手动 continue：直接恢复 P=false 并清 hold ----
        let mut manual_resume = PauseSync::new(base);
        assert!(manual_resume.begin_dialog_pause(base));
        assert!(manual_resume.local_command(false, at(base, 50)));
        assert!(!manual_resume.pc_paused && !manual_resume.command);
        assert!(manual_resume.dialog.is_none());
        assert_eq!(
            manual_resume.end_dialog_pause(at(base, 60)),
            DialogPauseRelease::Stale
        );

        // ---- cancel：清 hold、取消态保持释放 ----
        let mut cancelled = PauseSync::new(base);
        assert!(cancelled.begin_dialog_pause(base));
        cancelled.cancel(at(base, 10));
        assert!(cancelled.cancelled);
        assert!(cancelled.dialog.is_none());
        assert!(!cancelled.pc_paused && !cancelled.command);
        assert_eq!(
            cancelled.end_dialog_pause(at(base, 20)),
            DialogPauseRelease::Stale
        );
        assert!(!cancelled.pc_paused);

        // ---- reset：清 hold 但不取消；之后普通 pause 仍正常 ----
        let mut cleared = PauseSync::new(base);
        assert!(cleared.begin_dialog_pause(base));
        cleared.reset(at(base, 10));
        assert!(!cleared.cancelled);
        assert!(cleared.dialog.is_none());
        assert!(!cleared.pc_paused && !cleared.command);
        assert_eq!(
            cleared.end_dialog_pause(at(base, 20)),
            DialogPauseRelease::Stale
        );
        assert!(cleared.local_command(true, at(base, 100)));
        let resumed_manual = beat(&mut cleared, base, false, 400);
        assert_eq!(
            (resumed_manual.pc_paused, resumed_manual.reply),
            (true, true)
        );
    }

    /// dialog hold 冻结 P 也能抵抗一个**更早存在**的本机 pending 广播超时让位：让位只把
    /// 已广播的 C 退回手机实际旧值，不撤销 dialog 的 P=true；dialog 结束后按正常规则
    /// 释放 P，C 不再被 dialog 改成 true。
    #[test]
    fn dialog_hold_survives_preexisting_pending_override_fallback() {
        let base = Instant::now();
        let mut sync = PauseSync::new(base);
        // 更早的手动暂停在途：t=300ms 广播 C=true；随后本地继续，C 仍单飞 pending。
        assert!(sync.local_command(true, base));
        let broadcast = beat(&mut sync, base, false, 300);
        assert_eq!((broadcast.pc_paused, broadcast.reply), (true, true));
        assert!(sync.command && sync.pending_since.is_some());
        assert!(sync.local_command(false, at(base, 400)));
        assert!(!sync.pc_paused && sync.command && sync.pending_since.is_some());

        // 此刻运行中（P=false）打开取消框：dialog 只把 P 冻结为 true，不回滚/重排 C。
        assert!(sync.begin_dialog_pause(at(base, 450)));
        assert!(sync.pc_paused && sync.command && sync.pending_since.is_some());
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        for (ms, expected_beats) in [(550u64, 1u32), (1050, 2), (1550, 3), (2050, 4)] {
            let o = beat(&mut sync, base, false, ms);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (true, true, None),
                "pending 让位窗口内 dialog 冻结 P，重复旧 C=true"
            );
            assert_eq!(sync.mismatch_beats, expected_beats);
            assert!(sync.pending_since.is_some());
            assert_eq!(sync.dialog, Some(DialogHold::Owned));
        }
        // t=2550ms：距首拍矛盾 550ms 已满 2s，pending 超时让位 C:=false。
        let fallback = beat(&mut sync, base, false, 2550);
        assert_eq!(
            (fallback.pc_paused, fallback.reply, fallback.remote_applied),
            (true, false, None),
            "pending fallback 不得撤销 dialog 冻结的 P=true"
        );
        assert!(!sync.command && sync.pending_since.is_none());
        assert!(sync.settle_since.is_some());
        assert!(sync.pc_paused && sync.dialog == Some(DialogHold::Owned));

        // 排空观察期间 dialog 仍持有 P；更长时间（>2s）也不会自动恢复或广播 true。
        let still = beat(&mut sync, base, false, 3000);
        assert_eq!(
            (still.pc_paused, still.reply, still.remote_applied),
            (true, false, None)
        );
        assert_eq!(sync.dialog, Some(DialogHold::Owned));
        assert!(!sync.command);

        assert_eq!(
            sync.end_dialog_pause(at(base, 3100)),
            DialogPauseRelease::Resumed
        );
        assert!(!sync.pc_paused && !sync.command && sync.dialog.is_none());
        assert!(sync.pending_since.is_none());
        for ms in [3200u64, 4000, 6000, 7550, 8000] {
            let o = beat(&mut sync, base, false, ms);
            assert_eq!(
                (o.pc_paused, o.reply, o.remote_applied),
                (false, false, None)
            );
        }
        assert!(sync.settle_since.is_none());
        assert!(!sync.pc_paused && !sync.command && sync.dialog.is_none());
    }
}
