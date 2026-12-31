//! 全局限速：按字节虚拟排程限制**本机**速度，0 表示不限速。
//!
//! 和手机端的 `core/SpeedLimiter.java` 是同一套算法，两边必须同构 ——
//! 否则「协商出来的同一个上限」在两端跑出来的实际速率会不一样。
//!
//! ## 算法（虚拟排程 / next-slot）
//!
//! 每个账本只记一个 `next`：**下一个字节最早可以写出的时刻**。
//! 写 `bytes` 字节时：
//!
//!   * `start = max(now, next)` —— 如果账本还欠着债（next 在未来），
//!     就从 next 起算；否则从现在起算（**空闲时间不会攒成免费额度**，见下）；
//!   * `next = start + bytes / rate`；
//!   * 要睡 `next - now`。
//!
//! 这等价于旧的「累计式」账本，但**没有两个致命缺陷**：
//!   1. 旧写法把 `elapsed` 一直算到「本轮开始」，空闲 90 秒再传，
//!      前 90 秒 × rate 的字节全成了免费额度。这里用 `max(now, next)` 把
//!      空闲时间**夹掉**：空闲再久，下一块也是从现在开始排，不补不送。
//!   2. 旧写法 `sent as i64 * 1_000_000_000` 在 sent 超过 ~9GB 时溢出 i64。
//!      这里用 `u128` 算纳秒，几十 TB 也不会溢出。
//!
//! 关键性质：
//!   * 债会累积。突发之后超发的部分会被后续的睡眠补回来，不会变成永久的免费额度；
//!   * 多通道共享同一个账本。N 条通道并发时，**总**速率才等于 limit，
//!     而不是每条通道各 limit（后者实测限 1MB/s 能跑到 ~60MB/s）。
//!
//! ## 聚合账本 + 每设备账本
//!
//! 限速从「一个进程级全局量」拆成两类**互相独立**的账本：
//!
//!   * **聚合**：这台电脑**所有**会话、**所有**方向（手机发来的接收 + 手机来取时的
//!     发送）共用一个账本。它**绝不因为某一单传输开始/结束而清零**，所以一单接一单
//!     地传时，总速率仍然钉在聚合上限上（以前每单开始都 reset_window，于是每单开头
//!     都有一笔免费额度，连续传时实测能跑出远超上限的平均速率）。聚合值**不发给手机**。
//!   * **每设备（[DeviceLimit]）**：每台手机一个，各自独立、各自同步。手机改了限速只
//!     影响它自己这一台，电脑改了某一台也只推给那一台。
//!
//! 一次传输实际要睡的时间 = 两个账本各自算出来的延迟里**大的那个**（见 [throttle_dual]）。
//! 这样「聚合上限」和「每设备上限」谁更紧谁说了算，两者同时生效。
//!
//! ## 暂停 / 取消
//!
//! 虚拟排程下**空闲 / 暂停时间不会攒成免费额度**（max(now, next) 已经把空闲夹掉），
//! 所以取消 / 暂停时**不清**任何账本的债务：已经写出 / 读入的字节照样记在账上，
//! `throttle*` 的等待只由限速账本变化唤醒、不读全局 pause/cancel（由各 worker 在领下一块
//! 前自己判断暂停/取消，取消后阻塞读写被 shutdown 叫醒）。这样别的会话 / 别的设备
//! 正在跑的排程不会被一条会话的取消顺手清掉（那等于给它们发免费额度）。
//! 只有「用户显式改了限速值（含对端 SPEED_LIMIT 采纳）/ 显式 reset_window」时才作废账本
//! 并唤醒在途等待按新速率重排（旧排程按旧速率算的，已无意义）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 本机**配置**的聚合上限（MB/s），0 = 不限速。
static CONFIGURED_MB: AtomicI64 = AtomicI64::new(0);

/// 当前生效的聚合上限（字节/秒）。0 = 不限速。
static LIMIT_BPS: AtomicI64 = AtomicI64::new(0);

/// 聚合账本的速率、`next` 与作废代次。`None` = 空闲，从现在起算。
///
/// ## 运行时限速热更新（P/C 外的限速「账本代次」）
///
/// 每个账本（聚合 / 每台设备）把**速率、`next`、代次**放在同一把锁里：
///
///   * 改限速（本地设置、对端 SPEED_LIMIT 采纳、显式清零、`set_limit`）在同一临界区里
///     更新速率、清空 `next` 并 `generation += 1`，然后唤醒所有正在 `throttle*` 里等待的线程。
///     旧速率算出的债务与正在睡的时长因此不可能残留在新速率下（旧实现只清 `next`，
///     已算好的 `sleep_debt` 仍会把旧长睡眠睡满；调高/清零也醒不过来）。
///   * `throttle*` 先为本次字节在两个账本各留一笔预约（`charged_at` = 本次 I/O 做完的时刻），
///     然后等待「较晚的截止时间」；等待用 `Condvar::wait_timeout`，任何限速变化都会唤醒。
///   * 醒来若自己的账本代次没变：继续睡剩余时间（别的设备/另一个账本改了与本预约无关）；
///     代次变了：旧预约作废，按**新速率**从最初的 `charged_at` 重新计费。保留 `charged_at`
///     意味着已经等过的时间照算 —— 调慢要补足新速率下的差额，调快则立刻减少剩余等待，
///     清零/放开直接返回；不会从头重睡整笔新成本。
///   * 代次只在真的作废账本时变化；与某个调用无关的账本变化只会造成一次空唤醒。

/// 单个虚拟排程账本：速率、下一个可用时刻、作废代次必须在同一临界区里一起变。
#[derive(Clone, Copy, Debug)]
struct Ledger {
    limit_bps: i64,
    next: Option<Instant>,
    generation: u64,
    /// 最近一次从**有限正值降为不限速(≤0)**发生在哪一代；用于识别「先清零放开、随后
    /// 又调回有限值」在等待线程醒来前已合并的情况：旧预约/旧 Watching 必须按已放开
    /// 结束(Settled)，不能把最新有限值误当成同一次仍有效的费率去重收费。
    released_at: Option<u64>,
    /// 当前代次下已预约、尚未结清的调用数（换速时全部登记为旧代等待者）。
    outstanding_current: usize,
    /// 过去代次里已预约但尚未 refresh 结清/重排的调用数。它 >0 时新调用不得先占新代
    /// `next`（见 [LedgerSlot::Queued]），保证旧代等待者先按原 charged_at 重排。
    outstanding_older: usize,
}

/// 只读限速诊断快照（给 CPUI 提交后的日志/界面核对用，不改变任何限速状态）。
///
/// 关键字段：`effective_bps == 0` 明确表示不限速（不会 sleep、新预约不会写债务）；
/// `next_in_ms == None` 表示采样时该账本没有未来的排程等待（清零/放开后应为 None）；
/// `outstanding_older` 只是尚待旧代线程 refresh 结清的计数，不是新流量的限速值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitSnapshot {
    /// 配置上限（MB/s，MiB/s 换算见 [device_limit] 的 B/s）；0 = 不限速。
    pub configured_mb: i32,
    /// 当前生效上限（字节/秒）；0 = 不限速。
    pub effective_bps: i64,
    /// 账本作废/改速代次。
    pub generation: u64,
    /// 当前代次仍在途、尚未结清的预约数。
    pub outstanding_current: usize,
    /// 旧代仍在途、等待 refresh 重排/结清的预约数（排查排空用，不是限速值）。
    pub outstanding_older: usize,
    /// 采样时相对 now 仍未来到期的最近排程等待毫秒数；None = 无在途排程债务。
    pub next_in_ms: Option<u64>,
}

fn snapshot_of(configured_mb: i32, ledger: &Ledger, now: Instant) -> LimitSnapshot {
    let next_in_ms = ledger.next.and_then(|next| {
        let remaining = next.saturating_duration_since(now);
        if remaining.is_zero() {
            None
        } else {
            // 向上取整毫秒，避免 0.4ms 债务显示成 0。
            let ms = (remaining.as_nanos().saturating_add(999_999)) / 1_000_000;
            Some(ms.min(u64::MAX as u128) as u64)
        }
    });
    LimitSnapshot {
        configured_mb,
        effective_bps: ledger.limit_bps,
        generation: ledger.generation,
        outstanding_current: ledger.outstanding_current,
        outstanding_older: ledger.outstanding_older,
        next_in_ms,
    }
}

/// 只读采样聚合账本当前配置/生效值/排程与在途计数。不获取全局唤醒锁、不改任何状态。
pub fn aggregate_snapshot() -> LimitSnapshot {
    let now = Instant::now();
    let agg = lock_agg();
    snapshot_of(
        CONFIGURED_MB.load(Ordering::Relaxed).max(0) as i32,
        &agg,
        now,
    )
}

/// 一次受限 I/O 在某个账本里留下的预约。
#[derive(Clone, Copy, Debug)]
struct Reservation {
    generation: u64,
    /// 这笔字节做完 I/O、第一次记账的时刻；换新速率重排时保留，已等待的时间照算。
    charged_at: Instant,
    /// 旧速率下这笔预约轮到完成的时刻。
    deadline: Instant,
}

impl Ledger {
    const fn new(limit_bps: i64) -> Self {
        Self {
            limit_bps,
            next: None,
            generation: 0,
            released_at: None,
            outstanding_current: 0,
            outstanding_older: 0,
        }
    }

    /// 改速率并作废旧排程：`next` 清空、代次前进。调用方随后必须 `notify_rate_change()`。
    /// 从有限正值变为不限速时记录 `released_at`：这是一次真正的「放开」，即使之后在
    /// 等待者被调度前又调成有限值，旧代次的预约也只能结束，不能重收费。
    fn reset(&mut self, limit_bps: i64) {
        let new_limit = limit_bps.max(0);
        let was_limited = self.limit_bps > 0;
        // 所有在旧代次预约、尚未结清的调用都要按新速率重排；它们排在新调用之前。
        self.outstanding_older = self
            .outstanding_older
            .saturating_add(self.outstanding_current);
        self.outstanding_current = 0;
        self.limit_bps = new_limit;
        self.next = None;
        self.generation = self.generation.wrapping_add(1);
        if was_limited && new_limit <= 0 {
            self.released_at = Some(self.generation);
        }
    }

    /// 在 `generation` 这笔预约/观察之后，是否发生过一次「有限 → 不限速」的放开。
    fn released_after(&self, generation: u64) -> bool {
        matches!(self.released_at, Some(released) if released > generation)
    }

    /// 按当前速率给 `bytes` 排一个位置（`at` 同时是记账时刻与实际现在，普通新预约）。
    /// 返回 None = 不限速或零字节，无需等待。
    fn reserve_at(&mut self, bytes: usize, at: Instant) -> Option<Reservation> {
        self.reserve_at_time(bytes, at, at)
    }

    /// 按当前速率给一笔字节排位置：`at` 是它做完 I/O、享有等待抵扣的 `charged_at`；
    /// `now` 是实际复核时刻（旧代重排时 `at` 可早于 `now`）。
    ///
    /// `start = max(at, next)`，但只把**相对实际 now 仍在未来**的 `next` 当作已有队列：
    /// 已过期的旧 frontier 不应拖住按历史 charged_at 重排的等待者。
    /// 新截止不晚于 now（调高后按已等时间早已轮到）时仍返回预约，但不写入 `next` 占位；
    /// 调用方立即按到期结清。
    fn reserve_at_time(&mut self, bytes: usize, at: Instant, now: Instant) -> Option<Reservation> {
        let rate = self.limit_bps;
        if rate <= 0 || bytes == 0 {
            return None;
        }
        let start = match self.next {
            Some(next) if next > now && next > at => next,
            _ => at,
        };
        let cost_ns: u128 = (bytes as u128) * 1_000_000_000u128 / (rate as u128);
        let deadline = start + Duration::from_nanos(cost_ns.min(u64::MAX as u128) as u64);
        self.outstanding_current = self.outstanding_current.saturating_add(1);
        if deadline > now {
            self.next = Some(deadline);
        }
        Some(Reservation {
            generation: self.generation,
            charged_at: at,
            deadline,
        })
    }
}

impl Reservation {
    /// 唤醒/时间推进后复核这笔预约：
    ///   * **代次仍一致**：未到 deadline → 保留；到 deadline → 完成（None）并结清本代计数。
    ///   * **代次已变**：先处理旧预约的归属，绝不先按旧 deadline 放行——即使线程在旧 deadline
    ///     之后才被调度，只要改速发生在旧 deadline 前，也必须按新速率从原 `charged_at` 重排。
    ///     - 期间已被「有限→0」放开 → 完成（None）；
    ///     - 否则按新速率从原 `charged_at`、以实际 now 判到期：新截止在未来 → 新代预约；
    ///       新速率下早已轮到（调快）→ 立即完成，且不把已过期的截止写进新代队列。
    fn refresh(self, ledger: &mut Ledger, bytes: usize, now: Instant) -> Option<Reservation> {
        if self.generation == ledger.generation {
            if self.deadline <= now {
                ledger.outstanding_current = ledger.outstanding_current.saturating_sub(1);
                return None;
            }
            return Some(self);
        }
        // 旧代预约无论结清还是重排，都从旧代等待者计数里消费一次。
        ledger.outstanding_older = ledger.outstanding_older.saturating_sub(1);
        if ledger.released_after(self.generation) {
            // 这笔预约已经被一次「有限→0」明确放开；即使随后又调回有限值（等待者可能
            // 尚未被调度），本次 I/O 也已结清，不能按新费率对同一笔字节重复收费。
            return None;
        }
        match ledger.reserve_at_time(bytes, self.charged_at, now) {
            Some(refreshed) if refreshed.deadline > now => Some(refreshed),
            Some(_) => {
                // 新速率下按已等时间早已到期：刚加的当前代计数立即结清，也不占 next。
                ledger.outstanding_current = ledger.outstanding_current.saturating_sub(1);
                None
            }
            None => None,
        }
    }
}

/// 本次受限 I/O 在**一个**账本上的完整生命周期。
///
/// 只用一个 `Option<Reservation>` 会把「一开始不限速、还没记过账」和「已经按旧排程等完 /
/// 已经被放开」混成同一个 None：前者在运行中把 0 调成有限正值时应当从原 I/O 时刻补记一笔
/// 并继续受限；后者属于同一次调用的既成事实，绝不能再被收费。因此显式四态：
#[derive(Clone, Copy, Debug)]
enum LedgerSlot {
    /// 记账时该账本不限速（rate≤0），尚未预约；`charged_at` 仍是这笔 I/O 做完的时刻。
    /// 若在本次调用结束前该账本从 0 热改为有限正值，就从 `charged_at` 补预约。
    Watching {
        generation: u64,
        charged_at: Instant,
    },
    /// 账本现在是有限速率，但改速时仍有旧代预约等待重排（`outstanding_older > 0`）。
    /// 新调用不得抢先在清空的 `next` 上占位；等旧代等待者全部结清/重排后，再从自己的
    /// `charged_at` 排到它们之后。等待期间若再改速仍保持排队；若被调成不限速则结清。
    Queued {
        generation: u64,
        charged_at: Instant,
    },
    /// 已在这笔账本上预约，正在按该代次/速率的截止时间等待。
    Reserved(Reservation),
    /// 本次调用在这笔账上已结束：已等到旧截止，或记账后该账本被放开/清零而完成。
    /// 之后同一次调用内即使该账本再次变有限，也不重新收费（不复用 Watching）。
    Settled,
}

impl LedgerSlot {
    /// 首次接触账本：有限速率且无旧代等待者时直接预约；否则不限速进 Watching，
    /// 或有限速率但必须排在旧代等待者之后 → Queued（不抢先在清空的 next 上占位）。
    fn start(ledger: &mut Ledger, bytes: usize, now: Instant) -> Self {
        if ledger.limit_bps > 0 && ledger.outstanding_older == 0 {
            match ledger.reserve_at_time(bytes, now, now) {
                Some(reservation) if reservation.deadline > now => {
                    LedgerSlot::Reserved(reservation)
                }
                Some(_) => {
                    // 零成本（极小字节/极高费率）当场到期：计数已在 reserve 里加过，立即结清。
                    ledger.outstanding_current = ledger.outstanding_current.saturating_sub(1);
                    LedgerSlot::Settled
                }
                None => LedgerSlot::Settled,
            }
        } else if ledger.limit_bps > 0 {
            LedgerSlot::Queued {
                generation: ledger.generation,
                charged_at: now,
            }
        } else {
            LedgerSlot::Watching {
                generation: ledger.generation,
                charged_at: now,
            }
        }
    }

    /// 唤醒/时间推进后复核：
    ///   * Watching：同代仍不限速就继续看；代次变了且新速率为正 → 无旧代等待者时从原
    ///     `charged_at` 补预约，有旧代等待者则转 Queued；新速率仍为 0 → 更新代次继续看。
    ///   * Queued：等 `outstanding_older==0` 才从自己的 `charged_at` 排到旧代预约之后；
    ///     期间再改有限速率继续排队，被清零/放开则 Settled。
    ///   * Reserved：交给 [Reservation::refresh]；代次变优先于旧 deadline；返回 None 即 Settled。
    ///   * Settled：终态，不再改账本、不再产生等待。
    fn refresh(self, ledger: &mut Ledger, bytes: usize, now: Instant) -> Self {
        match self {
            LedgerSlot::Watching {
                generation,
                charged_at,
            } => {
                if ledger.generation == generation {
                    LedgerSlot::Watching {
                        generation,
                        charged_at,
                    }
                } else if ledger.released_after(generation) {
                    // 观察期间已经历过「先有限、后清零放开」：本次 I/O 已结清为 Settled，
                    // 即使现在又看到有限值也不补记。
                    LedgerSlot::Settled
                } else if ledger.limit_bps > 0 {
                    if ledger.outstanding_older > 0 {
                        // 新变有限，但旧代预约为先：先排队，不抢 next。
                        LedgerSlot::Queued {
                            generation: ledger.generation,
                            charged_at,
                        }
                    } else {
                        match ledger.reserve_at_time(bytes, charged_at, now) {
                            Some(refreshed) if refreshed.deadline > now => {
                                LedgerSlot::Reserved(refreshed)
                            }
                            Some(_) => {
                                ledger.outstanding_current =
                                    ledger.outstanding_current.saturating_sub(1);
                                LedgerSlot::Settled
                            }
                            None => LedgerSlot::Settled,
                        }
                    }
                } else {
                    LedgerSlot::Watching {
                        generation: ledger.generation,
                        charged_at,
                    }
                }
            }
            LedgerSlot::Queued {
                mut generation,
                charged_at,
            } => {
                if ledger.limit_bps <= 0 {
                    // 排队期间被清零/放开：新调用还没有按旧有限值记过账，直接完成。
                    return LedgerSlot::Settled;
                }
                if ledger.generation != generation {
                    if ledger.released_after(generation) {
                        // 排队期间经历过「有限→0」：与 Watching 一样已结清，不能后来又收费。
                        return LedgerSlot::Settled;
                    }
                    // 仍是有限速率的后续改价：继续以新代次排队。
                    generation = ledger.generation;
                }
                if ledger.outstanding_older > 0 {
                    LedgerSlot::Queued {
                        generation,
                        charged_at,
                    }
                } else {
                    match ledger.reserve_at_time(bytes, charged_at, now) {
                        Some(refreshed) if refreshed.deadline > now => {
                            LedgerSlot::Reserved(refreshed)
                        }
                        Some(_) => {
                            ledger.outstanding_current =
                                ledger.outstanding_current.saturating_sub(1);
                            LedgerSlot::Settled
                        }
                        None => LedgerSlot::Settled,
                    }
                }
            }
            LedgerSlot::Reserved(reservation) => match reservation.refresh(ledger, bytes, now) {
                Some(refreshed) => LedgerSlot::Reserved(refreshed),
                None => LedgerSlot::Settled,
            },
            LedgerSlot::Settled => LedgerSlot::Settled,
        }
    }

    /// 用**同一个 now** 完成「复核并结算到期/旧代预约」与「算出下一截止」两件事。
    /// 返回 (复核后的槽, 仍需等待的截止)。Reserved 同代到期时 `refresh` 已 decrement；
    /// 这里再过期的槽不可能留下未结清计数，调用方在 deadline=None 时返回是安全的。
    fn refresh_due(
        self,
        ledger: &mut Ledger,
        bytes: usize,
        now: Instant,
    ) -> (Self, Option<Instant>) {
        let refreshed = self.refresh(ledger, bytes, now);
        let due = refreshed.deadline().filter(|deadline| *deadline > now);
        (refreshed, due)
    }

    /// 只有仍有未到期的预约才给出截止；Watching/Queued/Settled 自身不设截止。
    fn deadline(self) -> Option<Instant> {
        match self {
            LedgerSlot::Reserved(reservation) => Some(reservation.deadline),
            LedgerSlot::Watching { .. } | LedgerSlot::Queued { .. } | LedgerSlot::Settled => None,
        }
    }

    /// Queued 必须阻塞等待旧代等待者重排（即使另一个账本没有截止时间）。
    fn waiting_for_older(self) -> bool {
        matches!(self, LedgerSlot::Queued { .. })
    }
}

/// 全局唤醒源：任何账本被作废时递增票据并 `notify_all`。
///
/// 等待前先取票据、被唤醒后带着票据返回；即使变化恰好发生在「检查代次」与「开始等」之间，
/// 票据也已不同，`wait_timeout` 不会真的睡下去，避免丢唤醒。
fn rate_wake() -> &'static (Mutex<u64>, Condvar) {
    static WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn rate_wake_ticket() -> u64 {
    let (lock, _) = rate_wake();
    *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn notify_rate_change() {
    let (lock, wake) = rate_wake();
    let mut ticket = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *ticket = ticket.wrapping_add(1);
    wake.notify_all();
}

fn wait_rate_or_timeout(timeout: Duration, seen: u64) -> u64 {
    let (lock, wake) = rate_wake();
    let mut ticket = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if *ticket == seen {
        let (guard, _) = wake
            .wait_timeout(ticket, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ticket = guard;
    }
    *ticket
}

/// 没有截止时间但必须等（例如新代 Queued 等旧代等待者重排完成）时阻塞到票据变化。
fn wait_rate_change(seen: u64) -> u64 {
    let (lock, wake) = rate_wake();
    let mut ticket = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while *ticket == seen {
        ticket = wake
            .wait(ticket)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *ticket
}

/// 聚合账本（速率 + next + 代次）。`LIMIT_BPS` 是给无锁读取/兼容用的镜像。
static AGG: Mutex<Ledger> = Mutex::new(Ledger::new(0));

fn lock_agg() -> std::sync::MutexGuard<'static, Ledger> {
    AGG.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 308：两端共用一个限速值 —— 谁说了算。
///
/// `local` 是本机配置值，`remote` 是握手时对端报上来的值（MB/s）：
///   * 本机非 0：用本机的（用户就在这台机器上改的，最直观）；
///   * 本机为 0（「我这端不限速」）：才用对端的。
///
/// 0 仍然只是「不限速」，不是「限速到 0」。
pub fn shared_value(local: i64, remote: i64) -> i64 {
    if local > 0 {
        local
    } else {
        remote.max(0)
    }
}

/// 配置值的代次：本机用户每改一次 +1，没变不加。
///
/// 会话线程每转一圈比对一次代次，发现变了就发一帧 SPEED_LIMIT（每设备值，见
/// [DeviceLimit]）。代次只在「本机用户改」时增长 —— 采纳对端发来的值不动它，
/// 否则两端会互相把同一个值推来推去。
static CONFIGURED_EPOCH: AtomicI64 = AtomicI64::new(0);

/// 本机用户改了**聚合**限速（配置文件 + 界面）。
///
/// 立即对聚合账本生效**并且**提升代次。注意：聚合值**不发给手机**（聚合是
/// 纯本机概念，协议 319 的 SPEED_LIMIT 帧只承载「每设备」的值，见 [DeviceLimit]）。
pub fn set_configured_mb(mb: i64) {
    let mb = mb.max(0);
    let old = CONFIGURED_MB.swap(mb, Ordering::Relaxed);
    if old != mb {
        CONFIGURED_EPOCH.fetch_add(1, Ordering::Relaxed);
        set_limit(mb * 1024 * 1024);
    }
}

/// 采纳对端同步过来的**聚合**值（保留给旧调用点；聚合不走线，正常不会调用）。
pub fn adopt_configured_mb(mb: i64) {
    let mb = mb.max(0);
    if CONFIGURED_MB.swap(mb, Ordering::Relaxed) != mb {
        set_limit(mb * 1024 * 1024);
    }
}

/// 本机配置值的代次。
pub fn configured_epoch() -> i64 {
    CONFIGURED_EPOCH.load(Ordering::Relaxed)
}

/// 本机配置的聚合上限（MB/s）。
pub fn configured_mb() -> i32 {
    CONFIGURED_MB.load(Ordering::Relaxed) as i32
}

/// 设定协商后的聚合上限（字节/秒），并作废聚合账本（改上限后旧排程不再有意义）。
///
/// 运行中随时可调：速率、代次、清账在同一次锁内完成，随后唤醒所有在途等待，按新值重排。
pub fn set_limit(bps: i64) {
    let bps = bps.max(0);
    {
        let mut agg = lock_agg();
        agg.reset(bps);
        LIMIT_BPS.store(bps, Ordering::Relaxed);
    }
    notify_rate_change();
}

pub fn limit() -> i64 {
    LIMIT_BPS.load(Ordering::Relaxed)
}

/// 作废聚合账本（暂停恢复、改上限时用）。**不再由单次传输的起止调用**。
/// 保留当前速率，只清旧 `next` 并推进代次；在途等待会被唤醒并按同一速率从各自记账时刻重排。
pub fn reset_window() {
    {
        let mut agg = lock_agg();
        let rate = agg.limit_bps;
        agg.reset(rate);
    }
    notify_rate_change();
}

/// 给聚合账本和（可选的）设备账本各排一次位置，然后等到两者里较晚的截止时间。
///
/// 任何限速热更新都会通过 `Condvar` 立刻唤醒：代次变优先于旧 deadline，按新速率从最初
/// `charged_at` 重排（详见 [Reservation::refresh]）。重排遵守 FIFO 屏障：旧代预约未全部
/// 结清/重排前，新调用只能在 [LedgerSlot::Queued] 等位，不能抢先在清空的 `next` 上插队。
/// 这里只感知限速账本变化，**不**提前响应全局暂停/取消（那些由各 worker 在领块前判断）；
/// 与旧 `sleep_debt` 不同，不再有「一次算好几百 ms 就睡死」的不可中断长睡。
fn throttle_ledgers(device: Option<&DeviceLimit>, bytes: usize) {
    if bytes == 0 {
        return;
    }
    // 先取唤醒票据再记账：其后任一账本失效都会让票据变化，wait_timeout 不会漏唤醒。
    let mut wake_ticket = rate_wake_ticket();
    let now = Instant::now();
    // 初始不限速的账本也要留下 Watching{generation, charged_at}：若本次调用因另一个账本
    // 仍在等待，期间把它从 0 调成有限正值，下一轮 refresh 会从原 charged_at 补预约并等待。
    let mut agg_slot = {
        let mut agg = lock_agg();
        LedgerSlot::start(&mut agg, bytes, now)
    };
    let mut dev_slot = device.map(|d| {
        let mut state = d.lock_state();
        LedgerSlot::start(&mut state.ledger, bytes, now)
    });
    loop {
        // 本轮只取一次 now：refresh/结算、是否还有 deadline、剩余等待都用这同一个时刻。
        // 绝不出现「refresh at t1 保留预约，t2>=deadline 过滤 due 为空直接 return」而漏
        // decrement 的幽灵计数；到期预约一定在同一轮 refresh_due 里转 Settled。
        let now = Instant::now();
        let (agg_due, agg_older_drained) = {
            let mut agg = lock_agg();
            let older_before = agg.outstanding_older;
            let (slot, due) = agg_slot.refresh_due(&mut agg, bytes, now);
            agg_slot = slot;
            (due, agg.outstanding_older < older_before)
        };
        // 旧代等待者结清/重排后叫醒可能正在 Queued 等位的新调用（锁外通知）。
        if agg_older_drained {
            notify_rate_change();
        }
        let (dev_due, dev_older_drained) = if let (Some(d), Some(slot)) = (device, dev_slot) {
            let mut state = d.lock_state();
            let older_before = state.ledger.outstanding_older;
            let (refreshed, due) = slot.refresh_due(&mut state.ledger, bytes, now);
            dev_slot = Some(refreshed);
            (due, state.ledger.outstanding_older < older_before)
        } else {
            (None, false)
        };
        if dev_older_drained {
            notify_rate_change();
        }
        let due = [agg_due, dev_due].into_iter().flatten().max();
        let waiting_for_older =
            agg_slot.waiting_for_older() || dev_slot.is_some_and(LedgerSlot::waiting_for_older);
        match due {
            Some(due) => {
                // due 出自同一 now 的 refresh_due，必然严格晚于 now。
                let remaining = due.saturating_duration_since(now);
                if remaining.is_zero() {
                    continue;
                }
                wake_ticket = wait_rate_or_timeout(remaining, wake_ticket);
            }
            // Queued 没有自己的 deadline，但必须等旧代全部重排/结清才能占位；
            // 每次旧代计数下降都会 notify_rate_change 唤醒复核。
            None if waiting_for_older => {
                wake_ticket = wait_rate_change(wake_ticket);
            }
            // due=None 且无 Queued：所有槽已由同一 now 的 refresh_due 结算为
            // Reserved(不适用，否则 due 有值)、Watching 或 Settled；不会遗留未结清计数。
            None => return,
        }
    }
}

/// 刚做完一次受限 I/O 的 `bytes` 字节（**仅聚合账本**）：按当前总限速排程并等待。
///
/// 保留给「只有聚合上限、没有每设备上限」的旧路径（standalone / 测试）。
pub fn throttle(bytes: usize) {
    throttle_ledgers(None, bytes);
}

/// 一次受限读写完成 `bytes` 字节：**同时**喂聚合账本和本设备的账本，等到两者里较晚的截止。
///
/// `device` 为 None 时只按聚合上限（等价于 [throttle]）。两个账本各自独立热更新：
/// 改聚合只重排聚合账本，改某台设备只重排那台的账本，另一笔预约原样保留。
pub fn throttle_dual(device: Option<&DeviceLimit>, bytes: usize) {
    throttle_ledgers(device, bytes);
}

// ---------------------------------------------------------------------------
// 每设备限速
// ---------------------------------------------------------------------------

/// 一台设备限速的**全部可变状态**，放在一把锁里。
///
/// 为什么合并成一个锁：本机改值（set）和对端采纳（adopt）可能并发，若拆成几个
/// 原子量，会出现「configured 已经是新值、limit_bps 还是旧值」这种撕裂组合，
/// 传输时按 limit_bps 限速就会用错速率。合并后每次更新是一次原子替换。
struct DeviceState {
    /// 本机为这台设备配置的上限（MB/s），0 = 不限速。
    configured_mb: i64,
    /// 本机用户改这台设备限速的代次：变了就推一帧 SPEED_LIMIT 给这台手机。
    epoch: i64,
    /// 本机是否**显式**设置过（哪怕设成 0）。用来区分「显式 0」和「从没配过」——
    /// 显式 0 在握手时不能被手机的 fallback 覆盖掉。
    explicit: bool,
    /// 这台设备的虚拟排程：速率 + `next` + 作废代次，和配置在同一把锁里一起变。
    ledger: Ledger,
}

/// 一台设备的独立限速账本。
pub struct DeviceLimit {
    /// 配置 + 生效速率 + 协议代次 + 显式标记 + 排程账本（一把锁：不会撕裂、无旧债残留）。
    state: Mutex<DeviceState>,
}

impl DeviceLimit {
    pub(crate) fn new() -> Self {
        DeviceLimit {
            state: Mutex::new(DeviceState {
                configured_mb: 0,
                epoch: 0,
                explicit: false,
                ledger: Ledger::new(0),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DeviceState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 这台设备配置的上限（MB/s），0 = 不限速。
    pub fn configured_mb(&self) -> i32 {
        self.lock_state().configured_mb as i32
    }

    /// 当前生效的上限（字节/秒），0 = 不限速。
    pub fn limit(&self) -> i64 {
        self.lock_state().ledger.limit_bps
    }

    /// 只读诊断快照：配置/生效值、代次、排程等待与在途计数。不改变账本、不触发通知。
    pub fn snapshot(&self) -> LimitSnapshot {
        let now = Instant::now();
        let state = self.lock_state();
        snapshot_of(state.configured_mb as i32, &state.ledger, now)
    }

    /// 本机用户改了**这台设备**的限速：立即生效 + 提升代次（会话线程据此推给这台手机）。
    ///
    /// 即使把值设成 0（显式不限速）也要提升代次、并标记 explicit —— 否则「显式 0」
    /// 和「从没配过」在重启后分不出来，握手时会被手机的 fallback 悄悄覆盖。
    pub fn set_configured_mb(&self, mb: i64) {
        let mb = mb.max(0);
        let changed = {
            let mut state = self.lock_state();
            let changed = state.configured_mb != mb || !state.explicit;
            state.configured_mb = mb;
            state.explicit = true;
            if changed {
                state.epoch += 1;
                // 速率、清旧债、排程代次在同一临界区里一起换；释放锁后唤醒在途等待。
                state.ledger.reset(mb * 1024 * 1024);
            }
            changed
        };
        if changed {
            notify_rate_change();
        }
    }

    /// 采纳这台手机同步过来的值（握手回帧或 SPEED_LIMIT 帧）：改配置 + 立即生效，
    /// **不**提升代次（否则两端把同一个数来回推一辈子）。
    pub fn adopt_configured_mb(&self, mb: i64) {
        let mb = mb.max(0);
        let changed = {
            let mut state = self.lock_state();
            let changed = state.configured_mb != mb;
            if changed {
                state.configured_mb = mb;
                state.ledger.reset(mb * 1024 * 1024);
            }
            changed
        };
        if changed {
            notify_rate_change();
        }
    }

    /// 本机改这台设备限速的代次。
    pub fn configured_epoch(&self) -> i64 {
        self.lock_state().epoch
    }

    /// 本机是否**显式**设置过这台设备的限速（哪怕设成 0）。
    pub fn is_explicit(&self) -> bool {
        self.lock_state().explicit
    }

    /// 握手时电脑要报给**这台**手机的值（MB/s）。0 = 不限速，明确告诉手机「我这端不限」。
    pub fn handshake_value(&self) -> i32 {
        self.lock_state().configured_mb as i32
    }

    /// 作废**这台设备**的账本（暂停恢复 / 改上限时用）：保留该台当前速率，清旧 `next`
    /// 并推进代次。只动这一台和只唤醒等待者复核；别的设备的预约代次未变，继续按原排程。
    pub fn reset_window(&self) {
        {
            let mut state = self.lock_state();
            let rate = state.ledger.limit_bps;
            state.ledger.reset(rate);
        }
        notify_rate_change();
    }
}

/// 全局设备限速表：key（设备串号 / 对端地址）→ 该设备的账本。
fn device_table() -> &'static Mutex<HashMap<String, Arc<DeviceLimit>>> {
    static TABLE: OnceLock<Mutex<HashMap<String, Arc<DeviceLimit>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取某台设备的限速账本（不存在就建一个，默认不限速）。
pub fn device_limit(key: &str) -> Arc<DeviceLimit> {
    let mut table = match device_table().lock() {
        Ok(table) => table,
        Err(poisoned) => poisoned.into_inner(),
    };
    table
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(DeviceLimit::new()))
        .clone()
}

/// 测试用的全局量互斥锁（进程级量 + cargo test 并行）。
#[cfg(test)]
pub(crate) static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    fn serial() -> MutexGuard<'static, ()> {
        TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn shared_value_prefers_the_machine_that_set_it() {
        assert_eq!(shared_value(10, 5), 10);
        assert_eq!(shared_value(5, 10), 5);
        assert_eq!(shared_value(0, 7), 7);
        assert_eq!(shared_value(7, 0), 7);
        assert_eq!(shared_value(0, 0), 0);
        assert_eq!(shared_value(-3, 9), 9);
    }

    #[test]
    fn local_change_bumps_epoch_but_adopting_does_not() {
        let _serial = serial();
        let before = configured_epoch();
        set_configured_mb(12);
        let after_local = configured_epoch();
        assert_eq!(after_local, before + 1, "本机改值必须提升代次");
        assert_eq!(configured_mb(), 12);
        assert_eq!(limit(), 12 * 1024 * 1024, "本机改值要立即对发送路径生效");

        adopt_configured_mb(30);
        assert_eq!(configured_epoch(), after_local, "采纳对端不得提升代次");
        assert_eq!(configured_mb(), 30);
        assert_eq!(limit(), 30 * 1024 * 1024);

        set_configured_mb(30);
        assert_eq!(configured_epoch(), after_local);

        set_configured_mb(0);
    }

    #[test]
    fn zero_limit_never_sleeps() {
        let _serial = serial();
        set_limit(0);
        let started = Instant::now();
        for _ in 0..100 {
            throttle(1024);
        }
        assert!(started.elapsed().as_millis() < 50);
    }

    #[test]
    fn resuming_after_pause_does_not_grant_free_quota() {
        let _serial = serial();
        set_limit(1024 * 1024);
        throttle(1024 * 1024);
        crate::control::pause(true);
        crate::control::pause(false);
        let started = Instant::now();
        throttle(1024 * 1024);
        let took = started.elapsed().as_millis();
        crate::control::reset();
        set_limit(0);
        assert!(took >= 800, "暂停恢复后攒出了免费额度，只花了 {took}ms");
    }

    #[test]
    fn heavy_limit_actually_sleeps() {
        let _serial = serial();
        set_limit(1024 * 1024);
        let started = Instant::now();
        throttle(1024 * 1024);
        throttle(1024 * 1024);
        let took = started.elapsed().as_millis();
        assert!(took >= 800, "限速没生效，只花了 {took}ms");
        set_limit(0);
    }

    /// 聚合账本是虚拟排程：一单传完紧接着下一单，中间**不** reset，总速率必须钉在上限。
    #[test]
    fn aggregate_carries_debt_across_transfers() {
        let _serial = serial();
        set_limit(1024 * 1024);
        let started = Instant::now();
        throttle(1024 * 1024);
        // 模拟「一单结束、下一单开始」—— 不再调用 reset_window
        throttle(1024 * 1024);
        let took = started.elapsed().as_millis();
        set_limit(0);
        assert!(took >= 800, "聚合账本被单次传输清零了，只花了 {took}ms");
    }

    /// 空闲不攒免费额度：限 1MB/s，传一块后空闲 300ms 再传一块，
    /// 第二块仍要按「从现在起算」睡 ~1000ms（而不是因为空闲被抵扣掉）。
    #[test]
    fn idle_time_does_not_become_free_quota() {
        let _serial = serial();
        set_limit(1024 * 1024);
        throttle(1024 * 1024); // 即时
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        throttle(1024 * 1024);
        let took = started.elapsed().as_millis();
        set_limit(0);
        assert!(
            took >= 800,
            "空闲时间被当成了免费额度，第二块只花了 {took}ms（应 ~1000ms）"
        );
    }

    /// 长时间运行不溢出：给一个很大的累计量（远超 9GB 的旧溢出点），
    /// 只验证账本排程不 panic、截止时间有限且单调累积。
    #[test]
    fn long_running_does_not_overflow() {
        let base = Instant::now();
        // 20 GB 总量、限 100MB/s：约 200 秒。分块喂，u128 不溢出，也不需要真的睡 200 秒。
        let chunk = 1024 * 1024usize; // 1MB
        let total_chunks = 20 * 1024; // 20GB
        let mut ledger = Ledger::new(100 * 1024 * 1024);
        let mut last_deadline = None;
        for _ in 0..total_chunks {
            last_deadline = ledger.reserve_at(chunk, base).map(|r| r.deadline);
        }
        let deadline = last_deadline.expect("有限速率必须产生预约");
        assert!(deadline > base + Duration::from_secs(190));
        assert!(deadline < base + Duration::from_secs(210));
        assert_eq!(ledger.next, Some(deadline));
    }

    #[test]
    fn device_limit_is_independent_per_key() {
        let _serial = serial();
        let a = device_limit("dev-a");
        let b = device_limit("dev-b");
        a.set_configured_mb(5);
        b.set_configured_mb(20);
        assert_eq!(a.configured_mb(), 5);
        assert_eq!(b.configured_mb(), 20);
        assert!(Arc::ptr_eq(&a, &device_limit("dev-a")));
        a.set_configured_mb(0);
        assert_eq!(a.configured_mb(), 0);
        assert_eq!(b.configured_mb(), 20);
    }

    #[test]
    fn device_local_change_bumps_epoch_but_adopting_does_not() {
        let _serial = serial();
        let d = device_limit("epoch-dev");
        let before = d.configured_epoch();
        d.set_configured_mb(8);
        assert_eq!(d.configured_epoch(), before + 1, "本机改设备值要提升代次");
        assert_eq!(d.limit(), 8 * 1024 * 1024);
        let after_local = d.configured_epoch();
        d.adopt_configured_mb(3);
        assert_eq!(d.configured_epoch(), after_local, "采纳对端不得提升代次");
        assert_eq!(d.configured_mb(), 3);
        assert_eq!(d.limit(), 3 * 1024 * 1024);
        d.set_configured_mb(3);
        assert_eq!(d.configured_epoch(), after_local);
    }

    /// 聚合与每设备同时生效：谁更紧谁说了算（睡两者里大的延迟）。
    #[test]
    fn dual_throttle_takes_the_tighter_limit() {
        let _serial = serial();
        let d = device_limit("dual-dev");
        set_limit(0);
        d.set_configured_mb(1);
        let started = Instant::now();
        throttle_dual(Some(&d), 1024 * 1024);
        throttle_dual(Some(&d), 1024 * 1024);
        let took = started.elapsed().as_millis();
        assert!(took >= 800, "设备限速没生效，只花了 {took}ms");

        // 同一把 TEST_SERIAL 已经在上方持有，这里**不能**再 serial()（会自锁死）。
        d.set_configured_mb(0);
        set_limit(1024 * 1024);
        let started = Instant::now();
        throttle_dual(Some(&d), 1024 * 1024);
        throttle_dual(Some(&d), 1024 * 1024);
        let took = started.elapsed().as_millis();
        set_limit(0);
        assert!(took >= 800, "聚合限速没生效，只花了 {took}ms");
    }

    /// 单条设备取消/暂停只清它自己的账本，不清别的设备（不发免费额度）。
    #[test]
    fn resetting_one_device_leaves_others_untouched() {
        let _serial = serial();
        let a = device_limit("iso-a");
        let b = device_limit("iso-b");
        a.set_configured_mb(1);
        b.set_configured_mb(1);
        let now = Instant::now();
        // 让两台都欠债
        let a_before = {
            let mut sa = a.lock_state();
            sa.ledger.reserve_at(1024 * 1024, now).unwrap()
        };
        let b_before = {
            let mut sb = b.lock_state();
            sb.ledger.reserve_at(1024 * 1024, now).unwrap()
        };
        let b_gen = b.lock_state().ledger.generation;
        // 只清 a
        a.reset_window();
        let sa = a.lock_state();
        assert!(sa.ledger.next.is_none(), "a 应被清空");
        assert_eq!(
            sa.ledger.generation,
            a_before.generation + 1,
            "a 的旧预约作废"
        );
        drop(sa);
        let sb = b.lock_state();
        assert_eq!(sb.ledger.next, Some(b_before.deadline), "b 的排程一点不动");
        assert_eq!(
            sb.ledger.generation, b_gen,
            "b 的代次不变，唤醒后仍保留原预约"
        );
    }

    const MIB: usize = 1024 * 1024;

    /// 确定性（无真实等待）：调低沿用原 charged_at、按新速率补足成本；调高/清零按已等时间
    /// 折算，新截止已到就立即放行；旧代的预约不能要求旧速率下的剩余睡眠。
    #[test]
    fn reservation_recalculates_from_charged_at_when_rate_changes() {
        let base = Instant::now();
        // 调低：旧 8MB/s 对 1MiB 的排程是 125ms；20ms 时改成 1MB/s → 从原记账时刻起需 1000ms。
        let mut lower = Ledger::new(8 * MIB as i64);
        let old = lower.reserve_at(MIB, base).unwrap();
        assert_eq!(old.deadline, base + Duration::from_millis(125));
        assert_eq!(old.charged_at, base);
        let old_generation = old.generation;
        lower.reset(MIB as i64);
        assert!(lower.next.is_none(), "换速率必须清掉旧 next");
        assert_eq!(lower.generation, old_generation + 1);
        let slow = old
            .refresh(&mut lower, MIB, base + Duration::from_millis(20))
            .expect("调低后尚未到新截止，必须继续等");
        assert_eq!(slow.deadline, base + Duration::from_millis(1000));
        assert_eq!(
            slow.charged_at, base,
            "保留原记账时刻，已等的 20ms 照样抵扣"
        );
        assert_eq!(slow.generation, lower.generation);
        assert_eq!(lower.next, Some(slow.deadline));
        assert_eq!(
            slow.refresh(&mut lower, MIB, base + Duration::from_millis(999))
                .map(|r| r.deadline),
            Some(base + Duration::from_millis(1000)),
            "新截止前 1ms 仍保留预约"
        );
        assert!(
            slow.refresh(&mut lower, MIB, base + Duration::from_millis(1000))
                .is_none(),
            "到新截止即完成，不再按旧速率重睡"
        );

        // 调高：旧 1MB/s 对 1MiB 是 1000ms；已等 200ms 时改成 10MB/s，新成本 100ms，早已轮到。
        let mut fast = Ledger::new(MIB as i64);
        let slow_old = fast.reserve_at(MIB, base).unwrap();
        assert_eq!(slow_old.deadline, base + Duration::from_millis(1000));
        fast.reset(10 * MIB as i64);
        assert!(
            slow_old
                .refresh(&mut fast, MIB, base + Duration::from_millis(200))
                .is_none(),
            "调高后按新速率和已等待时间应立即放行，不能重睡旧长睡眠"
        );
        assert_eq!(
            fast.next, None,
            "调高后新截止已过：立即结清，不把过期截止写进新代队列占位"
        );
        assert_eq!(fast.outstanding_current, 0);
        assert_eq!(fast.outstanding_older, 0);

        // 清零：不限速，预约直接消失，连 next 都不留。
        let mut unlimited = Ledger::new(512 * 1024);
        let charged = unlimited.reserve_at(MIB, base).unwrap();
        unlimited.reset(0);
        assert!(charged
            .refresh(&mut unlimited, MIB, base + Duration::from_millis(10))
            .is_none());
        assert!(unlimited.next.is_none());
        assert!(unlimited
            .reserve_at(MIB, base + Duration::from_millis(20))
            .is_none());
    }

    /// controls-audit 反例 A（确定性）：旧 8MB/s 对 1MiB 的旧截止是 125ms；t=124ms 改 1MB/s，
    /// 但线程 t=126ms（已过旧截止）才被调度复核：必须 generation 变化优先，按新速率从
    /// 原 charged_at 重排到 1000ms，不能凭旧代 deadline 已过就提前放行；只有同代到期才完成。
    #[test]
    fn downgrade_before_old_deadline_reschedules_even_when_refresh_is_late() {
        let base = Instant::now();
        let mut ledger = Ledger::new(8 * MIB as i64);
        let old = ledger.reserve_at(MIB, base).unwrap();
        let old_generation = old.generation;
        assert_eq!(old.deadline, base + Duration::from_millis(125));
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (1, 0)
        );

        // t=124ms 降到 1MB/s（重置旧排程/旧计数），线程直到 t=126ms 才 refresh。
        ledger.reset(MIB as i64);
        assert_eq!(ledger.generation, old_generation + 1);
        assert!(ledger.next.is_none());
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 1)
        );
        let now = base + Duration::from_millis(126);
        let refreshed = old
            .refresh(&mut ledger, MIB, now)
            .expect("改速发生在旧截止前：即使复核已晚于旧截止，也必须按新速率继续等待");
        assert_eq!(refreshed.generation, ledger.generation);
        assert_eq!(refreshed.charged_at, base);
        assert_eq!(
            refreshed.deadline,
            base + Duration::from_millis(1000),
            "1MB/s 对 1MiB 从原 charged_at 起需 1000ms"
        );
        assert!(refreshed.deadline > now);
        assert_eq!(ledger.next, Some(base + Duration::from_millis(1000)));
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (1, 0)
        );

        // 同一代到新 deadline 才完成，且只结清一次当前代计数。
        let still = refreshed
            .refresh(&mut ledger, MIB, base + Duration::from_millis(999))
            .expect("同代未到新截止仍等待");
        assert_eq!(still.deadline, base + Duration::from_millis(1000));
        assert_eq!(ledger.outstanding_current, 1);
        assert!(refreshed
            .refresh(&mut ledger, MIB, base + Duration::from_millis(1000))
            .is_none());
        assert_eq!(ledger.outstanding_current, 0);
        assert_eq!(ledger.outstanding_older, 0);
    }

    /// controls-audit 反例 B（确定性、降速与升速同测）：旧代调用 T0 预约后改速；T21 新调用
    /// 到来时旧线程尚未重排。新调用必须 Queued 等位，不得先占新代 next；旧线程 refresh
    /// 先从原 charged_at 拿到新截止，之后新调用才从自己的 charged_at 排到旧代之后，
    /// 即 old_deadline < fresh_deadline（FIFO）。
    #[test]
    fn fresh_calls_queue_behind_old_generation_rebook_for_downshift_and_upshift() {
        let base = Instant::now();
        for (label, old_rate, new_rate, new_cost_ms) in [
            ("降速 8→1MB/s", 8 * MIB as i64, MIB as i64, 1000u64),
            ("升速 1→8MB/s", MIB as i64, 8 * MIB as i64, 125u64),
        ] {
            let mut ledger = Ledger::new(old_rate);
            let old = ledger.reserve_at(MIB, base).unwrap();
            let old_generation = old.generation;
            // T20：改速；旧调用仍挂着，未 refresh。
            ledger.reset(new_rate);
            assert_eq!(ledger.generation, old_generation + 1, "{label}");
            assert!(ledger.next.is_none(), "{label}: reset 清空 next");
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (0, 1),
                "{label}: 旧代等待者已登记"
            );

            // T21：新调用到来。必须在 Queued 等位，不能抢先在 next 上预约。
            let newcomer_at = base + Duration::from_millis(21);
            let mut newcomer = LedgerSlot::start(&mut ledger, MIB, newcomer_at);
            assert!(
                matches!(newcomer, LedgerSlot::Queued { generation, .. } if generation == ledger.generation),
                "{label}: 新调用必须先排队，实际 {newcomer:?}"
            );
            assert_eq!(newcomer.deadline(), None);
            assert!(ledger.next.is_none(), "{label}: 新调用不得先占 next");
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (0, 1)
            );
            // T22：旧线程仍未复核，新调用再 refresh 也只能继续排队。
            newcomer = newcomer.refresh(&mut ledger, MIB, base + Duration::from_millis(22));
            assert!(matches!(newcomer, LedgerSlot::Queued { .. }), "{label}");
            assert!(ledger.next.is_none());
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (0, 1)
            );

            // T30：旧线程终于复核。它先从原 charged_at=T0 按新速率得到新截止。
            let old_refreshed = old
                .refresh(&mut ledger, MIB, base + Duration::from_millis(30))
                .unwrap_or_else(|| panic!("{label}: 旧代按新速率仍需等待"));
            let old_deadline = base + Duration::from_millis(new_cost_ms);
            assert_eq!(old_refreshed.generation, ledger.generation, "{label}");
            assert_eq!(
                old_refreshed.charged_at, base,
                "{label}: 旧调用保留原 charged_at"
            );
            assert_eq!(old_refreshed.deadline, old_deadline, "{label}");
            assert_eq!(ledger.next, Some(old_deadline), "{label}");
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (1, 0),
                "{label}: 旧等待者已重排为新代，屏障解除"
            );

            // T31：旧代已全部重排，新调用才从自己的 T21 排到旧截止之后，再付完整一份成本。
            newcomer = newcomer.refresh(&mut ledger, MIB, base + Duration::from_millis(31));
            let fresh = match newcomer {
                LedgerSlot::Reserved(reservation) => reservation,
                other => panic!("{label}: 旧代排空后新调用应获得预约，实际 {other:?}"),
            };
            let fresh_deadline = old_deadline + Duration::from_millis(new_cost_ms);
            assert_eq!(
                fresh.charged_at, newcomer_at,
                "{label}: 新调用从自己的记账时刻计费"
            );
            assert_eq!(fresh.generation, ledger.generation, "{label}");
            assert_eq!(fresh.deadline, fresh_deadline, "{label}");
            assert!(
                old_refreshed.deadline < fresh.deadline,
                "{label}: 旧代 deadline {:?} 必须早于新调用 {:?}，不能反被插队",
                old_refreshed.deadline,
                fresh.deadline
            );
            assert_eq!(ledger.next, Some(fresh_deadline));
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (2, 0)
            );

            // 同代到各自截止时各自结清一次，不会重复收费或泄漏计数。
            assert!(old_refreshed
                .refresh(&mut ledger, MIB, old_deadline)
                .is_none());
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (1, 0)
            );
            assert!(fresh.refresh(&mut ledger, MIB, fresh_deadline).is_none());
            assert_eq!(
                (ledger.outstanding_current, ledger.outstanding_older),
                (0, 0)
            );
        }
    }

    /// 确定性：新调用在 Queued 等位期间若被清零成全局限速，直接结清且不写 next；
    /// 旧代等待者随后因「有限→0」释放，计数全部归零，不会把新调用拖到旧代截止。
    #[test]
    fn queued_new_call_is_released_if_rate_is_cleared_while_waiting() {
        let base = Instant::now();
        let mut ledger = Ledger::new(8 * MIB as i64);
        let old = ledger.reserve_at(MIB, base).unwrap();
        ledger.reset(MIB as i64); // T20 降速，产生旧代等待者
        let mut newcomer = LedgerSlot::start(&mut ledger, MIB, base + Duration::from_millis(21));
        assert!(matches!(newcomer, LedgerSlot::Queued { .. }));
        ledger.reset(0); // T22 清零放开
        assert!(
            ledger.released_after(newcomer_generation(&newcomer)),
            "记录放开代次"
        );
        newcomer = newcomer.refresh(&mut ledger, MIB, base + Duration::from_millis(23));
        assert!(matches!(newcomer, LedgerSlot::Settled));
        assert_eq!(newcomer.deadline(), None);
        assert!(ledger.next.is_none());
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 1)
        );
        assert!(old
            .refresh(&mut ledger, MIB, base + Duration::from_millis(24))
            .is_none());
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 0)
        );
        assert!(ledger.next.is_none());
    }

    fn newcomer_generation(slot: &LedgerSlot) -> u64 {
        match slot {
            LedgerSlot::Queued { generation, .. } | LedgerSlot::Watching { generation, .. } => {
                *generation
            }
            other => panic!("expected queued/watching slot, got {other:?}"),
        }
    }

    /// 确定性：换速率作废旧排程后，新预约不能继承旧速率留下的长债。
    #[test]
    fn rate_change_discards_stale_debt_for_new_reservations() {
        let base = Instant::now();
        let mut ledger = Ledger::new(MIB as i64);
        let old = ledger.reserve_at(MIB, base).unwrap();
        assert_eq!(old.deadline, base + Duration::from_millis(1000));
        ledger.reset(8 * MIB as i64);
        let now = base + Duration::from_millis(100);
        let fresh = ledger.reserve_at(MIB, now).unwrap();
        assert_eq!(fresh.generation, old.generation + 1);
        assert_eq!(
            fresh.deadline,
            now + Duration::from_millis(125),
            "旧 1s 债务已随改速作废，新排程从当前时刻按 8MB/s 起算"
        );
        assert_eq!(ledger.next, Some(fresh.deadline));
    }

    /// 确定性：只改一个账本时，另一个账本保持原截止时间和代次，不被重复计费或提前释放。
    #[test]
    fn unchanged_ledger_keeps_its_reservation_when_the_other_changes() {
        let base = Instant::now();
        let now = base + Duration::from_millis(20);
        let mut aggregate = Ledger::new(512 * 1024); // 1MiB 需 2000ms
        let mut device = Ledger::new(MIB as i64); // 1MiB 需 1000ms
        let agg_old = aggregate.reserve_at(MIB, base).unwrap();
        let dev_old = device.reserve_at(MIB, base).unwrap();
        assert_eq!(agg_old.deadline, base + Duration::from_millis(2000));
        assert_eq!(dev_old.deadline, base + Duration::from_millis(1000));

        // 总限速清零：只作废聚合预约；设备账本速率与代次都没变。
        aggregate.reset(0);
        assert!(agg_old.refresh(&mut aggregate, MIB, now).is_none());
        let kept = dev_old
            .refresh(&mut device, MIB, now)
            .expect("无关的聚合变化不能释放设备的原预约");
        assert_eq!(kept.deadline, dev_old.deadline);
        assert_eq!(kept.generation, dev_old.generation);
        assert_eq!(device.next, Some(dev_old.deadline), "设备账本不被重写");
    }

    /// 确定性（复审缺口）：记账时账本不限速 → Watching；期间仍为 0 的 reset 只更新代次、
    /// 不收费；运行中从 0 调成有限正值时，从原 `charged_at` 补预约并得到未来截止。
    #[test]
    fn watching_zero_rate_ledger_is_charged_from_original_time_when_raised_to_finite() {
        let base = Instant::now();
        let mut ledger = Ledger::new(0);
        let mut slot = LedgerSlot::start(&mut ledger, MIB, base);
        assert!(matches!(slot, LedgerSlot::Watching { generation: 0, .. }));
        assert_eq!(slot.deadline(), None);
        assert!(ledger.next.is_none(), "不限速不能写债务");

        // 仍不限速时的 reset（例如显式 0 标记/清账）：代次前进但不算放开过预约。
        ledger.reset(0);
        slot = slot.refresh(&mut ledger, MIB, base + Duration::from_millis(50));
        assert!(matches!(slot, LedgerSlot::Watching { generation: 1, .. }));
        assert!(ledger.next.is_none());

        // 0 → 1MB/s：必须从最开始的 charged_at(base) 补记 1MiB 的 1000ms，而不是从现在起算。
        ledger.reset(MIB as i64);
        slot = slot.refresh(&mut ledger, MIB, base + Duration::from_millis(100));
        let reservation = match slot {
            LedgerSlot::Reserved(reservation) => reservation,
            other => panic!("0→有限应在原记账时刻补预约，实际 {other:?}"),
        };
        assert_eq!(reservation.charged_at, base);
        assert_eq!(reservation.deadline, base + Duration::from_millis(1000));
        assert_eq!(reservation.generation, ledger.generation);
        assert_eq!(ledger.next, Some(reservation.deadline));
        assert_eq!(slot.deadline(), Some(base + Duration::from_millis(1000)));
    }

    /// 确定性：Watching 期间经历 0→有限→0；即使又立刻调回有限且等待线程还没被调度，
    /// 已放开的事实由代次记录，refresh 必须直接 Settled，不能把同一笔字节再次收费。
    #[test]
    fn watching_raised_then_cleared_settles_even_if_finite_again_before_refresh() {
        let base = Instant::now();
        let mut ledger = Ledger::new(0);
        let mut slot = LedgerSlot::start(&mut ledger, MIB, base);
        // 0 → 1MB/s：补预约到 base+1000ms。
        ledger.reset(MIB as i64);
        let raised_at = base + Duration::from_millis(20);
        slot = slot.refresh(&mut ledger, MIB, raised_at);
        let reserved = match slot {
            LedgerSlot::Reserved(r) => r,
            other => panic!("应收费等待，实际 {other:?}"),
        };
        assert_eq!(reserved.deadline, base + Duration::from_millis(1000));
        // 等待者尚未来得及复核：1MB/s→0 放开（gen+1），同一时刻又 0→8MB/s（gen+1）。
        let gen_before_clear = ledger.generation;
        ledger.reset(0);
        ledger.reset(8 * MIB as i64);
        assert_eq!(ledger.generation, gen_before_clear + 2);
        let settled = slot.refresh(&mut ledger, MIB, base + Duration::from_millis(200));
        assert!(matches!(settled, LedgerSlot::Settled));
        assert_eq!(settled.deadline(), None);
        assert_eq!(
            ledger.next, None,
            "已放开的 Watching 不能被后来的有限值重新记账"
        );
        // 再改一次有限值也仍是终态。
        ledger.reset(MIB as i64);
        let still = settled.refresh(&mut ledger, MIB, base + Duration::from_millis(300));
        assert!(matches!(still, LedgerSlot::Settled));
        assert!(ledger.next.is_none());
    }

    /// 确定性：有限速预约一旦到旧截止，或中途被调成 0/不限速放开，就转 Settled；
    /// 同一次调用内之后即使该账本再变有限，也绝不能重新收费。
    #[test]
    fn reserved_reaching_deadline_or_cleared_is_terminal_settled() {
        let base = Instant::now();
        // ---- 中途降为 0：先被正常复核为 Settled，之后又调回有限值 ----
        let mut cleared = Ledger::new(MIB as i64);
        let mut slot = LedgerSlot::start(&mut cleared, MIB, base);
        assert_eq!(slot.deadline(), Some(base + Duration::from_millis(1000)));
        cleared.reset(0);
        slot = slot.refresh(&mut cleared, MIB, base + Duration::from_millis(100));
        assert!(matches!(slot, LedgerSlot::Settled));
        assert!(cleared.next.is_none());
        cleared.reset(8 * MIB as i64);
        slot = slot.refresh(&mut cleared, MIB, base + Duration::from_millis(200));
        assert!(matches!(slot, LedgerSlot::Settled));
        assert_eq!(slot.deadline(), None);
        assert!(cleared.next.is_none(), "Settled 绝不能再写账本");

        // ---- 已到旧 deadline：不再产生新截止；之后改有限值也不重收费 ----
        let mut expired = Ledger::new(8 * MIB as i64);
        let mut due_slot = LedgerSlot::start(&mut expired, MIB, base);
        let old = match due_slot {
            LedgerSlot::Reserved(r) => r,
            other => panic!("有限速率应预约，实际 {other:?}"),
        };
        assert_eq!(old.deadline, base + Duration::from_millis(125));
        let gen_before = expired.generation;
        due_slot = due_slot.refresh(&mut expired, MIB, old.deadline);
        assert!(matches!(due_slot, LedgerSlot::Settled));
        assert_eq!(due_slot.deadline(), None);
        assert_eq!(
            expired.generation, gen_before,
            "到截止只结束本调用，不改账本"
        );
        assert_eq!(
            expired.next,
            Some(old.deadline),
            "原截止已到，保留旧值也不会多等"
        );
        // 外部把速率从 8MB/s 调到 0 再调到 1MB/s；终态槽都不能被重新预约。
        expired.reset(0);
        expired.reset(MIB as i64);
        due_slot = due_slot.refresh(&mut expired, MIB, base + Duration::from_millis(200));
        assert!(matches!(due_slot, LedgerSlot::Settled));
        assert!(expired.next.is_none());
    }

    /// 复审 HIGH（确定性、可控制 now）：t1=deadline-1ns refresh_due 仍 Reserved 且计数保留；
    /// 随后线程被抢占跨过 deadline，以 t2=deadline+1µs 走同一返回路径 refresh_due：
    /// 必须以同一 now 结清为 Settled/deadline=None，outstanding_current 归零，无幽灵计数。
    /// 此后 reset 不会把幽灵搬进 older，新调用直接获得预约而不是永久 Queued/阻塞。
    #[test]
    fn expired_reservation_is_settled_by_the_same_now_refresh_due_without_ghost_count() {
        let base = Instant::now();
        let mut ledger = Ledger::new(MIB as i64);
        let deadline = base + Duration::from_millis(1000);
        let mut slot = LedgerSlot::start(&mut ledger, MIB, base);
        assert!(matches!(slot, LedgerSlot::Reserved(_)));
        assert_eq!(slot.deadline(), Some(deadline));
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (1, 0)
        );

        // t1 = D-1ns：生产循环的 refresh_due 看到同代未到期，保留预约和计数。
        let (still, due) = slot.refresh_due(&mut ledger, MIB, deadline - Duration::from_nanos(1));
        assert!(matches!(still, LedgerSlot::Reserved(_)));
        assert_eq!(due, Some(deadline), "未到截止：返回下一 deadline");
        assert_eq!(ledger.outstanding_current, 1, "未到期只保留一次计数");
        assert_eq!(ledger.outstanding_older, 0);

        // 线程在 t1 后、下一次刷新前被抢占到 D+1µs；同一 refresh_due 既结算又算 due。
        let (done, due) = still.refresh_due(&mut ledger, MIB, deadline + Duration::from_micros(1));
        assert!(matches!(done, LedgerSlot::Settled));
        assert_eq!(due, None, "到期后没有剩余等待");
        assert_eq!(done.deadline(), None);
        assert_eq!(
            ledger.outstanding_current, 0,
            "due 为空时计数必须已结清，不能成幽灵"
        );
        assert_eq!(ledger.outstanding_older, 0);

        // reset 迁移：此刻没有幽灵可搬入 older；新调用必须能直接预约而非永久 Queued。
        ledger.reset(8 * MIB as i64);
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 0)
        );
        assert!(ledger.next.is_none());
        let newcomer_at = deadline + Duration::from_millis(2);
        let mut newcomer = LedgerSlot::start(&mut ledger, MIB, newcomer_at);
        let fresh_deadline = newcomer_at + Duration::from_millis(125);
        assert!(
            matches!(newcomer, LedgerSlot::Reserved(_)),
            "旧预约已结清，新调用不得因幽灵 older>0 被 Queued 卡死: {newcomer:?}"
        );
        assert_eq!(newcomer.deadline(), Some(fresh_deadline));
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (1, 0)
        );
        let (finished, due) =
            newcomer.refresh_due(&mut ledger, MIB, fresh_deadline + Duration::from_micros(1));
        assert!(matches!(finished, LedgerSlot::Settled));
        assert_eq!(due, None);
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 0)
        );

        // Watching（初始0）不预占计数；之后 0→有限 补预约也只计一次，同 now 到期归零。
        let mut zero = Ledger::new(0);
        let watched0 = LedgerSlot::start(&mut zero, MIB, base);
        let (watched, due) = watched0.refresh_due(&mut zero, MIB, base + Duration::from_millis(10));
        assert!(matches!(watched, LedgerSlot::Watching { .. }));
        assert_eq!(due, None);
        assert_eq!((zero.outstanding_current, zero.outstanding_older), (0, 0));
        zero.reset(MIB as i64);
        let (reserved, due) = watched.refresh_due(&mut zero, MIB, base + Duration::from_millis(20));
        assert!(matches!(reserved, LedgerSlot::Reserved(_)));
        assert_eq!(due, Some(base + Duration::from_millis(1000)));
        assert_eq!(zero.outstanding_current, 1);
        let (settled, due) =
            reserved.refresh_due(&mut zero, MIB, base + Duration::from_millis(1001));
        assert!(matches!(settled, LedgerSlot::Settled));
        assert_eq!(due, None);
        assert_eq!((zero.outstanding_current, zero.outstanding_older), (0, 0));
    }

    /// 复审 HIGH 的 reset 迁移边界：旧预约在旧 deadline 后仍未 refresh 时 reset，计数先
    /// 合法搬入 older（不是幽灵）；新调用此时 Queued 只是等旧代重排。旧线程迟到复核
    /// 确认新速率下早已到期 → 结清 older；新调用随即获预约，不会永久等待。
    #[test]
    fn reset_migration_of_late_expired_old_reservation_drains_then_new_call_proceeds() {
        let base = Instant::now();
        let mut ledger = Ledger::new(8 * MIB as i64);
        let old_slot = LedgerSlot::start(&mut ledger, MIB, base);
        assert_eq!(old_slot.deadline(), Some(base + Duration::from_millis(125)));
        // 旧预约已过截止但线程尚未复核时发生 reset（同速率重排/清账）：current 合法转 older。
        ledger.reset(8 * MIB as i64);
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 1)
        );
        let newcomer_at = base + Duration::from_millis(200);
        let mut newcomer = LedgerSlot::start(&mut ledger, MIB, newcomer_at);
        assert!(matches!(newcomer, LedgerSlot::Queued { .. }));
        assert!(ledger.next.is_none());
        // 旧线程迟到复核（now=201ms）：按新代同速率从 charged_at=0 算得 deadline=125ms 已过，
        // 立即结清，不占 next，同时消费 older。
        let (old_done, old_due) =
            old_slot.refresh_due(&mut ledger, MIB, base + Duration::from_millis(201));
        assert!(matches!(old_done, LedgerSlot::Settled));
        assert_eq!(old_due, None);
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 0)
        );
        assert!(ledger.next.is_none());
        // 新调用（若生产线程已等待，会由 older 下降的 notify 唤醒）现在直接预约。
        let (fresh_slot, fresh_due) =
            newcomer.refresh_due(&mut ledger, MIB, base + Duration::from_millis(202));
        assert!(matches!(fresh_slot, LedgerSlot::Reserved(_)));
        let expected_deadline = newcomer_at + Duration::from_millis(125);
        assert_eq!(fresh_due, Some(expected_deadline));
        assert_eq!(ledger.next, Some(expected_deadline));
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (1, 0)
        );
        let (done, due) = fresh_slot.refresh_due(
            &mut ledger,
            MIB,
            expected_deadline + Duration::from_micros(1),
        );
        assert!(matches!(done, LedgerSlot::Settled));
        assert_eq!(due, None);
        assert_eq!(
            (ledger.outstanding_current, ledger.outstanding_older),
            (0, 0)
        );
    }

    /// 只读诊断快照：有限速率显示生效 B/s 与在途排程毫秒；清零后明确 effective=0、
    /// next_in_ms=None（新流量不再受限）；采样本身绝不结算计数或改账本。
    #[test]
    fn limit_snapshot_reports_effective_rate_and_released_schedule_without_mutation() {
        let base = Instant::now();
        let mut ledger = Ledger::new(2 * MIB as i64);
        let idle = snapshot_of(2, &ledger, base);
        assert_eq!(idle.configured_mb, 2);
        assert_eq!(idle.effective_bps, 2 * MIB as i64);
        assert_eq!(idle.next_in_ms, None);
        assert_eq!((idle.outstanding_current, idle.outstanding_older), (0, 0));

        let reservation = ledger.reserve_at(MIB, base).unwrap();
        let busy = snapshot_of(2, &ledger, base);
        assert_eq!(busy.effective_bps, 2 * MIB as i64);
        assert_eq!(busy.next_in_ms, Some(500), "1MiB @2MiB/s = 500ms 排程债务");
        assert_eq!((busy.outstanding_current, busy.outstanding_older), (1, 0));
        // 采样只读：到了 deadline 后仅 snapshot 不会替调用方 decrement，也不会改 next。
        let sampled_late = snapshot_of(2, &ledger, base + Duration::from_millis(500));
        assert_eq!(sampled_late.next_in_ms, None, "已过截止不再显示未来等待");
        assert_eq!(sampled_late.outstanding_current, 1, "采样本身不结清");
        assert_eq!(ledger.next, Some(reservation.deadline));

        // 清零/不限速：生效 0 B/s、无排程债务；旧代计数只是一次性排空标记。
        ledger.reset(0);
        let zero = snapshot_of(0, &ledger, base + Duration::from_millis(500));
        assert_eq!(zero.configured_mb, 0);
        assert_eq!(zero.effective_bps, 0, "0 = 不限速，不是限到 0 字节");
        assert_eq!(zero.next_in_ms, None);
        assert_eq!(zero.generation, reservation.generation + 1);
        assert_eq!((zero.outstanding_current, zero.outstanding_older), (0, 1));
        assert_eq!(
            snapshot_of(0, &ledger, base + Duration::from_millis(500)),
            zero,
            "只读幂等"
        );
        // 旧代线程 refresh 结清后 older 归零，生效值与排程仍是不限速/无债务。
        assert!(reservation
            .refresh(&mut ledger, MIB, base + Duration::from_millis(501))
            .is_none());
        let drained = snapshot_of(0, &ledger, base + Duration::from_millis(502));
        assert_eq!(drained.effective_bps, 0);
        assert_eq!(drained.next_in_ms, None);
        assert_eq!(
            (drained.outstanding_current, drained.outstanding_older),
            (0, 0)
        );
        assert!(ledger
            .reserve_at(MIB, base + Duration::from_millis(503))
            .is_none());
    }

    fn wait_until_reserved(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if ready() {
                return;
            }
            assert!(Instant::now() < deadline, "限速预约迟迟没有建立");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// 真实短时测试（总限速）：一块 1MiB 在 0.5MB/s 下原本要睡 2 秒；
    /// 运行中清零或调高必须立刻唤醒并按新速率放行，不能把旧长睡眠睡满。
    #[test]
    fn aggregate_hot_clear_and_raise_release_inflight_sleep_promptly() {
        let _serial = serial();
        set_limit(0);

        // ---- 清零：旧排程 2s → 立即完成 ----
        set_limit(512 * 1024);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle(MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some());
        set_limit(0);
        let took = rx
            .recv_timeout(Duration::from_millis(700))
            .expect("总限速清零后仍卡在旧的约 2s 睡眠里");
        handle.join().unwrap();
        assert!(took < Duration::from_millis(700), "清零响应太慢: {took:?}");

        // ---- 调高：旧 2s → 新 8MB/s 对 1MiB 只要 125ms（从原记账时刻起算） ----
        set_limit(512 * 1024);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle(MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some());
        set_limit(8 * MIB as i64);
        let took = rx
            .recv_timeout(Duration::from_millis(900))
            .expect("总限速调高后仍卡在旧的约 2s 睡眠里");
        handle.join().unwrap();
        set_limit(0);
        assert!(
            took < Duration::from_millis(900),
            "调高后应按新速率约 125ms 完成: {took:?}"
        );
    }

    /// 真实短时测试（总限速调低）：4MB/s 下 1MiB 原排程 250ms，运行中降到 1MB/s 后
    /// 必须把当前等待重排为约 1s，而不是按旧排程 250ms 提前放行，也不能拖到旧实现那样更长。
    #[test]
    fn aggregate_hot_lower_reschedules_inflight_sleep_to_new_rate() {
        let _serial = serial();
        set_limit(4 * MIB as i64);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle(MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some());
        set_limit(MIB as i64);
        let took = rx
            .recv_timeout(Duration::from_millis(1800))
            .expect("总限速调低后没有在 1.8s 内按新速率完成");
        handle.join().unwrap();
        set_limit(0);
        assert!(
            took >= Duration::from_millis(800),
            "调低到 1MB/s 后仍按旧的 250ms 排程提前放行: {took:?}"
        );
        assert!(
            took < Duration::from_millis(1700),
            "新速率下约 1s 应完成: {took:?}"
        );
    }

    /// 真实短时测试：总限速与逐台限速同时生效时，清掉总限速只作废聚合预约；
    /// 仍生效的设备限速（约 250ms）必须继续约束当前块，不能被提前放行，也不该再睡旧总债 1s。
    #[test]
    fn clearing_aggregate_keeps_the_device_reservation_in_force() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-dual-after-agg-clear");
        d.set_configured_mb(0);
        // 512KiB：总限速 0.5MB/s 排 1s；设备 2MB/s 排 250ms；实际等较晚的 1s。
        set_limit(512 * 1024);
        d.set_configured_mb(2);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 512 * 1024);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some() && d.lock_state().ledger.next.is_some());
        set_limit(0);
        let took = rx
            .recv_timeout(Duration::from_millis(1100))
            .expect("清掉总限速后仍被旧聚合债的 1s 长睡拖住");
        handle.join().unwrap();
        d.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(150),
            "清掉总限速不能把仍生效的设备限速预约提前放行: {took:?}"
        );
        assert!(
            took < Duration::from_millis(900),
            "设备账本原排程约 250ms，不应再等旧总账本的 1s: {took:?}"
        );
    }

    /// 真实短时测试（逐台）：1MB/s 下 2MiB 原排程 2s；运行中把该设备清零或调到
    /// 16MB/s，在途等待必须及时醒来按新值完成。
    #[test]
    fn device_hot_clear_and_raise_release_inflight_sleep_promptly() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-device-clear-raise");
        d.set_configured_mb(0);

        // ---- 清零：旧排程 2s → 立即完成 ----
        d.set_configured_mb(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 2 * MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        d.set_configured_mb(0);
        let took = rx
            .recv_timeout(Duration::from_millis(700))
            .expect("逐台限速清零后仍卡在旧的约 2s 睡眠里");
        handle.join().unwrap();
        assert!(
            took < Duration::from_millis(700),
            "逐台清零响应太慢: {took:?}"
        );

        // ---- 调高：旧 2s → 新 16MB/s 对 2MiB 只要 125ms ----
        d.set_configured_mb(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 2 * MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        d.set_configured_mb(16);
        let took = rx
            .recv_timeout(Duration::from_millis(900))
            .expect("逐台限速调高后仍卡在旧的约 2s 睡眠里");
        handle.join().unwrap();
        d.set_configured_mb(0);
        assert!(
            took < Duration::from_millis(900),
            "逐台调高后应按新速率约 125ms 完成: {took:?}"
        );
    }

    /// 真实短时测试（逐台调低）：4MB/s 下 1MiB 原排程 250ms，运行中降到 1MB/s 后
    /// 必须按新速率从原记账时刻重排到约 1s，不能沿用旧短排程。
    #[test]
    fn device_hot_lower_reschedules_inflight_sleep_to_new_rate() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-device-lower");
        d.set_configured_mb(0);
        d.set_configured_mb(4);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        d.set_configured_mb(1);
        let took = rx
            .recv_timeout(Duration::from_millis(1800))
            .expect("逐台限速调低后没有在 1.8s 内按新速率完成");
        handle.join().unwrap();
        d.set_configured_mb(0);
        assert!(
            took >= Duration::from_millis(800),
            "逐台调低到 1MB/s 后仍按旧的约 250ms 排程提前放行: {took:?}"
        );
        assert!(
            took < Duration::from_millis(1700),
            "新速率下约 1s 应完成: {took:?}"
        );
    }

    /// 真实短时测试（无错设备）：A 在 1MB/s 下对 512KiB 预约 500ms；此时改 B 或动聚合账本
    /// 只应造成空唤醒，不能提前释放 A，也不能把 A 的设备预约改写或重复计费。
    #[test]
    fn editing_another_ledger_does_not_release_or_retarget_the_current_device() {
        let _serial = serial();
        set_limit(0);
        let a = device_limit("hot-isolated-target-a");
        let b = device_limit("hot-isolated-other-b");
        a.set_configured_mb(0);
        b.set_configured_mb(0);
        a.set_configured_mb(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = a.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 512 * 1024);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| a.lock_state().ledger.next.is_some());
        // 无关变化：另一台从无限到有限再到清零；聚合账本也复位一次。
        b.set_configured_mb(16);
        b.set_configured_mb(0);
        set_limit(0);
        let took = rx
            .recv_timeout(Duration::from_millis(900))
            .expect("A 的原预约应约 500ms 后自行完成");
        handle.join().unwrap();
        a.set_configured_mb(0);
        b.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(380),
            "无关设备/聚合变化把 A 的限速预约提前放行了: {took:?}"
        );
        assert!(
            took < Duration::from_millis(850),
            "A 应约 500ms 完成: {took:?}"
        );
    }

    /// 真实短时测试（对端采纳路径）：手机通过 SPEED_LIMIT 改这台设备的限速时走
    /// `adopt_configured_mb`，同样必须唤醒在途等待并按新速率重排（不是只有本机 UI 生效）。
    #[test]
    fn adopted_device_rate_change_also_releases_inflight_sleep_promptly() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-device-adopt");
        d.set_configured_mb(0);
        d.set_configured_mb(1); // 2MiB 在 1MB/s 下原排程约 2s
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 2 * MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        // 模拟收到手机 SPEED_LIMIT(16)：只采纳，不提升本机配置 epoch。
        d.adopt_configured_mb(16);
        let took = rx
            .recv_timeout(Duration::from_millis(900))
            .expect("采纳手机关联的新限速后仍卡在旧的约 2s 睡眠里");
        handle.join().unwrap();
        d.set_configured_mb(0);
        assert!(
            took < Duration::from_millis(900),
            "采纳新速率后应按 16MB/s 约 125ms 完成: {took:?}"
        );
    }

    /// 真实短时测试（复审缺口：总限速 0→有限）：聚合初始不限速，调用因设备限速已进入
    /// 在途等待；期间把本机总限速从 0 调到 0.5MB/s，本次调用必须从原记账时刻补记
    /// 512KiB≈1s 并继续等，不能仍只等设备账本的约 250ms 就放行。
    #[test]
    fn aggregate_zero_to_finite_charges_inflight_wait_from_original_charge_time() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-zero-aggregate-device");
        d.set_configured_mb(0);
        d.set_configured_mb(2); // 512KiB @2MB/s = 250ms
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 512 * 1024);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        assert!(
            lock_agg().next.is_none(),
            "总限速为 0 时聚合账本不应有预约，只应处于 Watching"
        );
        set_limit(512 * 1024); // 0→0.5MB/s：512KiB 从原 charged_at 起需约 1s
        let took = rx
            .recv_timeout(Duration::from_millis(1800))
            .expect("总限速从 0 调成有限值后没有按新速率继续约束在途调用");
        handle.join().unwrap();
        d.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(800),
            "总限速 0→有限 后仍只等设备的约 250ms 就提前放行: {took:?}"
        );
        assert!(
            took < Duration::from_millis(1700),
            "新总限速约 1s 应完成: {took:?}"
        );
    }

    /// 真实短时测试（复审缺口：逐台限速 0→有限）：设备初始不限速、调用因聚合限速在等；
    /// 期间把该设备从 0 调到 1MB/s，必须从原记账时刻补记 1MiB≈1s，而不是仍只等聚合约500ms。
    #[test]
    fn device_zero_to_finite_charges_inflight_wait_from_original_charge_time() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-zero-device");
        d.set_configured_mb(0);
        set_limit(2 * MIB as i64); // 聚合 2MB/s：1MiB = 500ms
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some());
        assert!(
            d.lock_state().ledger.next.is_none(),
            "逐台限速为 0 时该设备账本不应有预约，只应处于 Watching"
        );
        d.set_configured_mb(1); // 0→1MB/s：1MiB 从原 charged_at 起约 1s，比聚合更紧
        let took = rx
            .recv_timeout(Duration::from_millis(1800))
            .expect("逐台限速从 0 调成有限值后没有按新速率继续约束在途调用");
        handle.join().unwrap();
        d.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(800),
            "逐台限速 0→有限 后仍只等聚合的约 500ms 就提前放行: {took:?}"
        );
        assert!(
            took < Duration::from_millis(1700),
            "新逐台限速约 1s 应完成: {took:?}"
        );
    }

    /// 真实短时测试（复审缺口：0→有限→0）：聚合约50ms内先 0→0.5MB/s（若生效会排到约1s），
    /// 随后立即清零放开；本次调用必须回到仅由设备账本决定的原约250ms截止，不被新预约拖到1s。
    #[test]
    fn aggregate_zero_to_finite_then_zero_releases_at_existing_device_deadline() {
        let _serial = serial();
        set_limit(0);
        let d = device_limit("hot-zero-then-zero-device");
        d.set_configured_mb(0);
        d.set_configured_mb(2); // 512KiB @2MB/s = 250ms
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), 512 * 1024);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| d.lock_state().ledger.next.is_some());
        set_limit(512 * 1024); // 0→0.5MB/s：观察中的聚合一补预约就要等到约1s
        wait_until_reserved(|| lock_agg().next.is_some());
        set_limit(0); // 有限→0：已补的聚合约1s预约立即放开
        let took = rx
            .recv_timeout(Duration::from_millis(800))
            .expect("0→有限→0 后仍被已放开的聚合预约拖住，没有及时放行");
        handle.join().unwrap();
        d.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(150),
            "聚合清零后仍应服从设备账本约250ms的预约，不能无谓提前: {took:?}"
        );
        assert!(
            took < Duration::from_millis(750),
            "应在约250ms设备截止完成: {took:?}"
        );
    }

    /// 真实短时测试（复审缺口：有限→0已结束不重收费）：聚合4MB/s对1MiB排250ms、
    /// 设备2MB/s排500ms；约几十ms时把聚合清零（这笔已结束），随即又调回0.5MB/s（若错误
    /// 重收费会从原记账时刻排到约2s）。本次调用必须仍只在设备原约500ms截止完成。
    #[test]
    fn settled_aggregate_after_finite_to_zero_is_not_recharged_when_finite_again() {
        let _serial = serial();
        set_limit(4 * MIB as i64);
        let d = device_limit("hot-settled-no-recharge-device");
        d.set_configured_mb(0);
        d.set_configured_mb(2); // 1MiB @2MB/s = 500ms
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = d.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            throttle_dual(Some(&worker), MIB);
            let _ = tx.send(started.elapsed());
        });
        wait_until_reserved(|| lock_agg().next.is_some() && d.lock_state().ledger.next.is_some());
        set_limit(0); // 有限→0：聚合这笔预约立即结清为 Settled
        set_limit(512 * 1024); // 同一拍又调回有限（若被当成 Watching/新预约会排到约2s）
        let took = rx
            .recv_timeout(Duration::from_millis(1100))
            .expect("已清零结清的聚合约会被调回有限值时重新收费，拖过设备原截止");
        handle.join().unwrap();
        d.set_configured_mb(0);
        set_limit(0);
        assert!(
            took >= Duration::from_millis(380),
            "设备账本原约500ms排程不能被聚合清零/再调值破坏: {took:?}"
        );
        assert!(
            took < Duration::from_millis(900),
            "已 Settled 的聚合预约不应按再次有限值重收费到约2s: {took:?}"
        );
    }
}
