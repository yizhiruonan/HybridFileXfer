//! 待发送队列：Explorer「发送到 → 手机」把文件塞进来，手机轮询时取走。
//!
//! 多设备：每条可以指定目标设备（串号）。没有指定时任何一台都能取走（谁先来谁拿到）。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

#[derive(Clone)]
pub struct Item {
    pub path: PathBuf,
    /// None = 任意设备
    pub target: Option<String>,
    /// CPUI 自有批次的归属；遗留 push_with_target/assign 等产生的条目为 None。
    owner: Option<OwnedTicket>,
    /// 自有条目是否已经通过 snapshot_for 向某台设备实际提供过。
    offered: bool,
}

static PENDING: LazyLock<Mutex<Vec<Item>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// 暂扣开关：多台设备在线时先不把手里的文件交出去，等用户选好设备
static HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 推送代次：每来一批新推送就 +1。
///
/// GUI 主循环靠它认「有新推送进来了」—— 投递是从托盘线程（WM_COPYDATA）或启动时的
/// 命令行进来的，界面线程不该去解析那条消息，比较这个数字变没变就够了。
/// 代次一变 = 一批全新的推送：小窗回第 1 屏重新开始，不带上一次的选择。
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 不透明票据：每次 CPUI 自有批次成功入队时分配，只用于与自身比较/查询。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OwnedTicket(pub u64);

impl OwnedTicket {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// CPUI 自有待发批次的队列归属。
///
/// 这些状态只描述 pending 内存队列，不描述线上发送结果：
/// `Taken` 只说明手机发起的取件把条目从 pending 取走，既不等于送达，也不等于手机落盘成功。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedBatchState {
    /// 仍在 pending，尚未通过 snapshot_for 提供给任何设备。
    Queued,
    /// 至少一次通过 snapshot_for 实际提供给了目标设备，仍在 pending。
    Offered,
    /// 被目标设备的 take_for 取走，已不在 pending。
    Taken,
    /// 在尚未 Offered 之前由宿主持有票据显式撤回，已不在 pending。
    Withdrawn,
}

/// 一次成功入队的 CPUI 自有批次回执（仅队列事实）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedBatch {
    pub ticket: OwnedTicket,
    pub target: String,
    pub paths: Vec<PathBuf>,
}

/// L1 opt-in fan-out data layer: one parent id, one independent child ticket
/// per exact target. Not yet used by the production picker or send engine.
pub const MAX_OWNED_FANOUT_TARGETS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FanoutId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedFanout {
    pub id: FanoutId,
    pub targets: Vec<OwnedBatch>,
}

/// 自有批次入队被整体拒绝的原因；任何错误均保证零部分入队。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedEnqueueError {
    EmptyTarget,
    EmptyPaths,
    EmptyPath {
        index: usize,
    },
    DuplicatePath {
        first_index: usize,
        index: usize,
        path: PathBuf,
    },
    /// 已有另一个 CPUI 自有批次仍留在 pending。
    OwnedBatchActive {
        ticket: OwnedTicket,
    },
    /// 全局 pending 中有遗留 push_with_target/assign 条目；自有批次不与其混队。
    LegacyQueueNotEmpty {
        items: usize,
    },
    /// Fan-out requires at least one exact target and no duplicates.
    EmptyTargets,
    DuplicateTarget {
        first: usize,
        index: usize,
    },
    TooManyTargets {
        max: usize,
    },
    QueueUnavailable,
}

impl OwnedEnqueueError {
    pub fn message(&self) -> String {
        match self {
            Self::EmptyTarget => "发送目标不能为空".to_owned(),
            Self::EmptyPaths => "没有可加入待发送列表的文件".to_owned(),
            Self::EmptyPath { index } => format!("待发送路径为空（第 {} 项）", index + 1),
            Self::DuplicatePath {
                first_index,
                index,
                path,
            } => format!(
                "待发送列表包含重复路径（第 {} 项与第 {} 项相同）：{}",
                first_index + 1,
                index + 1,
                path.display()
            ),
            Self::OwnedBatchActive { .. } => "已有待发送批次尚未结清".to_owned(),
            Self::LegacyQueueNotEmpty { items } => {
                format!("待发送队列已有其他来源的 {items} 个条目")
            }
            Self::EmptyTargets => "至少选择一台已连接设备".to_owned(),
            Self::DuplicateTarget { first, index } => format!(
                "发送目标包含重复设备（第 {} 项与第 {} 项相同）",
                first + 1,
                index + 1
            ),
            Self::TooManyTargets { max } => format!("一次最多选择 {max} 台设备"),
            Self::QueueUnavailable => "待发送队列暂时不可用".to_owned(),
        }
    }
}

impl fmt::Display for OwnedEnqueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

/// 撤回自有批次的结果；只有 `Withdrawn` 表示条目已从 pending 移除。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedWithdrawal {
    Withdrawn {
        ticket: OwnedTicket,
        files: usize,
    },
    /// 已经向手机提供过列表，可能已有 REQUEST_SEND 在途，拒绝撤回且保持原队列。
    AlreadyOffered {
        ticket: OwnedTicket,
        files: usize,
    },
    AlreadyTaken {
        ticket: OwnedTicket,
    },
    AlreadyWithdrawn {
        ticket: OwnedTicket,
    },
    Unknown {
        ticket: OwnedTicket,
    },
    QueueUnavailable {
        ticket: OwnedTicket,
    },
}

impl OwnedWithdrawal {
    pub fn ticket(self) -> OwnedTicket {
        match self {
            Self::Withdrawn { ticket, .. }
            | Self::AlreadyOffered { ticket, .. }
            | Self::AlreadyTaken { ticket }
            | Self::AlreadyWithdrawn { ticket }
            | Self::Unknown { ticket }
            | Self::QueueUnavailable { ticket } => ticket,
        }
    }

    pub fn is_withdrawn(self) -> bool {
        matches!(self, Self::Withdrawn { .. })
    }
}

/// 已离开 pending 的自有批次终态；仍在 pending 的 Queued/Offered 从条目推导。
static OWNED_END: LazyLock<Mutex<HashMap<OwnedTicket, OwnedBatchState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static NEXT_OWNED_TICKET: AtomicU64 = AtomicU64::new(1);
static NEXT_OWNED_FANOUT: AtomicU64 = AtomicU64::new(1);
/// Child tickets allocated by enqueue_owned_fanout. Fan-out deliberately does
/// not write the single-value SEND_TARGET, so withdrawing its last child must
/// not clear a pre-existing value either.
static FANOUT_TICKETS: LazyLock<Mutex<HashSet<OwnedTicket>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn is_fanout_ticket(ticket: OwnedTicket) -> bool {
    FANOUT_TICKETS
        .lock()
        .map(|set| set.contains(&ticket))
        .unwrap_or(false)
}

pub fn set_hold(on: bool) {
    HOLD.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// 撤销暂扣（用户取消 / 关掉小窗时用）。
///
/// 撤销之后条目不标目标也能被任意设备取走 —— 文件照旧留在队列里
/// （用户要求「取消不解散队列」），只是不再卡在那儿等人选。
pub fn clear_hold() {
    HOLD.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// 追加一批待发送文件（已存在的去重）
pub fn push(paths: Vec<PathBuf>) {
    push_with_target(paths, None);
}

/// 追加一批待发送文件，指定目标设备（串号）
///
/// 返回签名保持 `()`，不改变任何既有调用方。只要队列里有 CPUI 自有批次，本入口整批拒绝：
/// 不插入、不置 `HOLD`、不改 `control::SEND_TARGET`、不递增 `GENERATION`。拒绝判定与入队、
/// 上述副作用全在同一把 `PENDING` 锁内完成；与 `enqueue_owned` 互斥，因此正常路径下队列
/// 只可能是纯 legacy 或纯 owned，两者不会混存、混供。自有批次结清（Taken/Withdrawn）后
/// legacy 推送恢复原有行为。
///
/// 因返回签名保持 `()`，被拒绝的 legacy 调用方无法从返回值区分；此时源文件不受影响，只是
/// 整批不入队。需要感知拒绝的新调用方应改用自有批次容量检查/接入层显式串行化。
pub fn push_with_target(paths: Vec<PathBuf>, target: Option<String>) {
    let empty = paths.is_empty();
    if empty {
        return;
    }
    let Ok(mut guard) = PENDING.lock() else {
        return;
    };
    // owned 活跃时 legacy 推送整批拒绝，且在设置任何全局状态之前返回。
    if guard.iter().any(|item| item.owner.is_some()) {
        return;
    }
    // 没点名目标：**在同一个临界区里**就把暂扣打开。
    //
    // 不能等界面线程 150ms 后再扣 —— 手机侧 CHECK_PENDING 是立刻来的，
    // 中间那 150ms 足够它把文件取走：真机上「选设备」小窗刚弹出来，文件已经
    // 传给其中一台了（2026-11-21 撞见，推送 80MB 直接飞给了小米平板）。
    if target.is_none() {
        HOLD.store(true, Ordering::Relaxed);
    }
    // 点名了目标就记进 control：界面靠它分辨「这一轮是谁在收」（见 control::send_target_is）
    // 与 enqueue_owned 相同，保持在 PENDING 临界区内写 SEND_TARGET（锁序 PENDING→SEND_TARGET）。
    crate::control::set_send_target(target.as_deref());
    for path in paths {
        if !guard.iter().any(|item| item.path == path) {
            guard.push(Item {
                path,
                target: target.clone(),
                owner: None,
                offered: false,
            });
        }
    }
    drop(guard);
    // 代次**最后**才 +1，而且放在锁外面。
    //
    // 顺序在这里是有语义的：界面线程看到代次变了就会去读队列（pending::totals() 量文件数和
    // 字节数）。先 +1 再入队的话，那一帧读到的还是空队列 —— 真机上小窗标题下面写着
    // 「0 B」（文件明明推过去了），就是踩的这个。先入队、后 +1，读的人一定看得到条目。
    //
    // 而按「收到一批」算、不按「真加进去几条」算：同一个文件再推一次会被去重跳过，
    // 但用户确实又推了一次，界面照样得弹出来（否则第二次推送毫无反应，像程序死了）。
    GENERATION.fetch_add(1, Ordering::Release);
}

fn matches(item: &Item, device: &str) -> bool {
    match &item.target {
        None => true,
        // CPUI 自有批次只属于完整、非空的精确目标，空串不能像遗留条目那样通配。
        Some(target) if item.owner.is_some() => !device.is_empty() && target == device,
        Some(target) => device.is_empty() || target == device,
    }
}

/// 某台设备视角的待发送列表（路径 + 大小）
pub fn snapshot_for(device: &str) -> Vec<(PathBuf, u64)> {
    let Ok(mut guard) = PENDING.lock() else {
        return Vec::new();
    };
    // 正常路径下双向入队互斥已保证纯 legacy 或纯 owned；下面仍按条目类型防御性隔离：
    // * 有 owned 时只可能返回该 owned 批次，绝不夹带 legacy；HOLD 是 legacy 的暂扣开关，
    //   不得隐藏已经精确点名的自有批次。
    // * 纯 legacy 时完全保留原语义：HOLD 且存在未点名 legacy 条目 → 整表为空。
    let owned_active = guard.iter().any(|item| item.owner.is_some());
    let legacy_held = HOLD.load(std::sync::atomic::Ordering::Relaxed)
        && guard
            .iter()
            .any(|item| item.owner.is_none() && item.target.is_none());
    let mut visible = Vec::new();
    for item in guard.iter_mut() {
        if owned_active {
            if item.owner.is_none() {
                continue;
            }
        } else if legacy_held {
            continue;
        }
        if !matches(item, device) {
            continue;
        }
        // 这是手机 CHECK_PENDING 实际看见条目的唯一读取路径。自有条目一旦
        // 被看见就视为已提供：之后不允许再假装“还没发出去”把它从队列撤回。
        if item.owner.is_some() {
            item.offered = true;
        }
        let size = std::fs::metadata(&item.path).map(|m| m.len()).unwrap_or(0);
        visible.push((item.path.clone(), size));
    }
    visible
}

/// 取走属于该设备的条目
pub fn take_for(device: &str) -> Vec<PathBuf> {
    let Ok(mut guard) = PENDING.lock() else {
        return Vec::new();
    };
    let mut taken = Vec::new();
    let mut taken_owned: Vec<OwnedTicket> = Vec::new();
    guard.retain(|item| {
        if matches(item, device) {
            if let Some(ticket) = item.owner {
                if !taken_owned.contains(&ticket) {
                    taken_owned.push(ticket);
                }
            }
            taken.push(item.path.clone());
            false
        } else {
            true
        }
    });
    if !taken_owned.is_empty() {
        if let Ok(mut ended) = OWNED_END.lock() {
            for ticket in taken_owned {
                ended.insert(ticket, OwnedBatchState::Taken);
            }
        }
    }
    taken
}

/// 队列里是否有"未指定目标"的条目（多设备时需要让用户选）
pub fn needs_target() -> bool {
    PENDING
        .lock()
        .map(|guard| guard.iter().any(|item| item.target.is_none()))
        .unwrap_or(false)
}

/// 把未指定目标的条目统一定到某台设备
pub fn assign_all(target: &str) {
    if let Ok(mut guard) = PENDING.lock() {
        for item in guard.iter_mut() {
            if item.target.is_none() {
                item.target = Some(target.to_string());
            }
        }
    }
}

/// 多选：把未指定目标的条目**复制成 N 份**，每台一份。
///
/// 为什么要复制而不是「记一张目标表」：取件是按条目过滤的（take_for 只挑 target
/// 匹配自己的那些），一条只有一个 target，复制成每台一条才能让 N 台各取各的。
/// 复制的是路径（不是文件内容），手机来取时各自从磁盘读 —— 2 台就是各传一遍，
/// 这是「发到多台」本来就该有的语义。
pub fn assign_to(targets: &[String]) {
    if targets.is_empty() {
        return;
    }
    let Ok(mut guard) = PENDING.lock() else {
        return;
    };
    let mut out: Vec<Item> = Vec::with_capacity(guard.len() * targets.len().max(1));
    for item in guard.drain(..) {
        if item.target.is_some() {
            out.push(item);
            continue;
        }
        for target in targets {
            // 同一路径已经点过这台就别再加（重复推送同文件时也会走到这儿）
            if out
                .iter()
                .any(|other| other.path == item.path && other.target.as_deref() == Some(target))
            {
                continue;
            }
            out.push(Item {
                path: item.path.clone(),
                target: Some(target.clone()),
                owner: None,
                offered: false,
            });
        }
    }
    *guard = out;
}

/// 当前推送代次（每收到一批新推送 +1）。见 {@link GENERATION}。
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// 队列里已经点名要的那台设备（`--to <串号>` 推过来的）。
///
/// 点名了就不用再问用户「发送到哪台」——推送小窗直接进第 2 屏。
/// 混着点名和没点名的条目时返回 None（剩下的还得选）。
pub fn sole_target() -> Option<String> {
    let Ok(guard) = PENDING.lock() else {
        return None;
    };
    let mut found: Option<String> = None;
    for item in guard.iter() {
        match &item.target {
            None => return None,
            Some(target) => {
                if let Some(prev) = &found {
                    if prev != target {
                        return None;
                    }
                } else {
                    found = Some(target.clone());
                }
            }
        }
    }
    found
}

/// 队列里的条目数 + 字节总数（不管目标、不管暂扣）。
///
/// 推送小窗第 1 屏标题下那行「3 个文件 · 128.4 MB」用它 ——
/// 走 snapshot_for 会被暂扣逻辑挡掉（多台设备、还没选目标时它返回空），量不出总数。
pub fn totals() -> (usize, u64) {
    let Ok(guard) = PENDING.lock() else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for item in guard.iter() {
        files += 1;
        bytes += std::fs::metadata(&item.path).map(|m| m.len()).unwrap_or(0);
    }
    (files, bytes)
}

/// 某台设备视角的条目数 + 字节总数（和 snapshot_for 同一套匹配规则，但不看暂扣）。
pub fn totals_for(device: &str) -> (usize, u64) {
    let Ok(guard) = PENDING.lock() else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for item in guard.iter().filter(|item| matches(item, device)) {
        files += 1;
        bytes += std::fs::metadata(&item.path).map(|m| m.len()).unwrap_or(0);
    }
    (files, bytes)
}

/// 把已指定目标的条目退回「任意设备」。
///
/// **只在「一个字节都没发出去」的失败上用**（连不上 / 一直不来取 / 取消发送）：
/// 这一轮没人拿到文件，条目却已经点过名，不退回去就永远只有那台（还不存在的）
/// 设备能取 —— 队列看起来卡死，下次推送也带不动它。
///
/// 反过来，传了一半的失败**不能**调用它：真机上就是这样把 25MB 的 apk
/// 顺手塞给了另一台手机（另一台立刻 CHECK_PENDING 取走了），用户以为发的是 A，实际 B 收到了。
pub fn release_targets() {
    if let Ok(mut guard) = PENDING.lock() {
        for item in guard.iter_mut() {
            // 遗留的“退回任意设备”只适用于遗留条目；绝不改变 CPUI
            // 自有批次的精确目标、归属或 offered 记录。
            if item.owner.is_none() {
                item.target = None;
            }
        }
    }
}

pub fn is_empty() -> bool {
    PENDING.lock().map(|g| g.is_empty()).unwrap_or(true)
}

/// CPUI 自有批次入队：只接受完整非空 `target` 与互不相同的非空路径，整批原子成功或零写入。
///
/// 与遗留 `push_with_target` 的故意差别：不打开全局 `HOLD`，不去重后假装成功，不覆盖已有
/// 任何遗留/自有条目；失败不消耗票据、不递增 generation、不改 `control::SEND_TARGET`。
/// 成功只证明条目已在内存 pending 中，绝不表示已发送或已送达。
pub fn enqueue_owned(paths: Vec<PathBuf>, target: &str) -> Result<OwnedBatch, OwnedEnqueueError> {
    if target.trim().is_empty() {
        return Err(OwnedEnqueueError::EmptyTarget);
    }
    if paths.is_empty() {
        return Err(OwnedEnqueueError::EmptyPaths);
    }
    let mut first: HashMap<PathBuf, usize> = HashMap::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        if path.as_os_str().is_empty() {
            return Err(OwnedEnqueueError::EmptyPath { index });
        }
        if let Some(&first_index) = first.get(path) {
            return Err(OwnedEnqueueError::DuplicatePath {
                first_index,
                index,
                path: path.clone(),
            });
        }
        first.insert(path.clone(), index);
    }

    let mut guard = PENDING
        .lock()
        .map_err(|_| OwnedEnqueueError::QueueUnavailable)?;
    if let Some(ticket) = guard.iter().find_map(|item| item.owner) {
        return Err(OwnedEnqueueError::OwnedBatchActive { ticket });
    }
    if !guard.is_empty() {
        return Err(OwnedEnqueueError::LegacyQueueNotEmpty { items: guard.len() });
    }
    // 与旧 token 分配口径一致：原子回绕时跳过 0，票据始终非零；同时跳过已经结清、
    // 仍记录在 OWNED_END 的回绕旧票，避免旧票查询/撤回命中新批次。PENDING→OWNED_END
    // 与 take_for/withdraw_owned 的锁序一致。
    let ticket = {
        let ended = OWNED_END
            .lock()
            .map_err(|_| OwnedEnqueueError::QueueUnavailable)?;
        loop {
            let raw = NEXT_OWNED_TICKET.fetch_add(1, Ordering::Relaxed);
            let candidate = OwnedTicket(raw);
            if raw != 0 && !ended.contains_key(&candidate) {
                break candidate;
            }
        }
    };
    for path in paths.iter().cloned() {
        guard.push(Item {
            path,
            target: Some(target.to_owned()),
            owner: Some(ticket),
            offered: false,
        });
    }
    // 与遗留推送一样记下本轮点名目标；仅在条目确已整批加入后设置。
    crate::control::set_send_target(Some(target));
    drop(guard);
    GENERATION.fetch_add(1, Ordering::Release);
    Ok(OwnedBatch {
        ticket,
        target: target.to_owned(),
        paths,
    })
}

/// Opt-in L1 fan-out enqueue: atomically enqueue one child batch per exact target.
///
/// All validation and the queue/ownership checks happen before any ticket,
/// fan-out id, generation or pending entry is mutated. Every target gets its
/// own ticket so snapshot/take/withdraw remain per target. The legacy
/// single-target API stays untouched and fan-out is not yet wired to the UI or
/// engine. The process-global SEND_TARGET is deliberately not modified: a
/// single target string cannot represent N targets and pause/cancel isolation
/// is a later layer.
pub fn enqueue_owned_fanout(
    paths: Vec<PathBuf>,
    targets: &[String],
) -> Result<OwnedFanout, OwnedEnqueueError> {
    if targets.is_empty() {
        return Err(OwnedEnqueueError::EmptyTargets);
    }
    if targets.len() > MAX_OWNED_FANOUT_TARGETS {
        return Err(OwnedEnqueueError::TooManyTargets {
            max: MAX_OWNED_FANOUT_TARGETS,
        });
    }
    for (index, target) in targets.iter().enumerate() {
        if target.trim().is_empty() {
            return Err(OwnedEnqueueError::EmptyTarget);
        }
        if let Some(first) = targets[..index].iter().position(|prior| prior == target) {
            return Err(OwnedEnqueueError::DuplicateTarget { first, index });
        }
    }
    if paths.is_empty() {
        return Err(OwnedEnqueueError::EmptyPaths);
    }
    let mut first: HashMap<PathBuf, usize> = HashMap::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        if path.as_os_str().is_empty() {
            return Err(OwnedEnqueueError::EmptyPath { index });
        }
        if let Some(&first_index) = first.get(path) {
            return Err(OwnedEnqueueError::DuplicatePath {
                first_index,
                index,
                path: path.clone(),
            });
        }
        first.insert(path.clone(), index);
    }

    let mut guard = PENDING
        .lock()
        .map_err(|_| OwnedEnqueueError::QueueUnavailable)?;
    if let Some(ticket) = guard.iter().find_map(|item| item.owner) {
        return Err(OwnedEnqueueError::OwnedBatchActive { ticket });
    }
    if !guard.is_empty() {
        return Err(OwnedEnqueueError::LegacyQueueNotEmpty { items: guard.len() });
    }
    let ended = OWNED_END
        .lock()
        .map_err(|_| OwnedEnqueueError::QueueUnavailable)?;
    let mut tickets = Vec::with_capacity(targets.len());
    for _ in targets {
        let ticket = loop {
            let raw = NEXT_OWNED_TICKET.fetch_add(1, Ordering::Relaxed);
            let candidate = OwnedTicket(raw);
            if raw != 0 && !ended.contains_key(&candidate) {
                break candidate;
            }
        };
        tickets.push(ticket);
    }
    let id = loop {
        let raw = NEXT_OWNED_FANOUT.fetch_add(1, Ordering::Relaxed);
        if raw != 0 {
            break FanoutId(raw);
        }
    };
    let mut fanout_tickets = FANOUT_TICKETS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    fanout_tickets.extend(tickets.iter().copied());
    let mut children = Vec::with_capacity(targets.len());
    for (target, ticket) in targets.iter().zip(tickets) {
        for path in paths.iter().cloned() {
            guard.push(Item {
                path,
                target: Some(target.clone()),
                owner: Some(ticket),
                offered: false,
            });
        }
        children.push(OwnedBatch {
            ticket,
            target: target.clone(),
            paths: paths.clone(),
        });
    }
    drop(fanout_tickets);
    drop(ended);
    drop(guard);
    GENERATION.fetch_add(1, Ordering::Release);
    Ok(OwnedFanout {
        id,
        targets: children,
    })
}

/// 查询一张 CPUI 自有批次票据的队列归属；未知/从未签发的票据返回 `None`。
/// `Offered` 只表示 `snapshot_for` 曾实际向目标设备返回该批条目，不是发送结果。
pub fn owned_state(ticket: OwnedTicket) -> Option<OwnedBatchState> {
    let guard = PENDING.lock().ok()?;
    let mut present = false;
    let mut offered = false;
    for item in guard.iter().filter(|item| item.owner == Some(ticket)) {
        present = true;
        offered |= item.offered;
    }
    if present {
        return Some(if offered {
            OwnedBatchState::Offered
        } else {
            OwnedBatchState::Queued
        });
    }
    drop(guard);
    OWNED_END.lock().ok()?.get(&ticket).copied()
}

/// 撤回一张尚未提供给任何设备的 CPUI 自有批次。
///
/// 仅当该票据的条目全部仍在 pending 且从未通过 `snapshot_for` 提供过时，才在同一把队列锁下
/// 整批移除并记 `Withdrawn`；一旦已 Offered，手机可能已经拿到列表并发出 `REQUEST_SEND`，
/// 此时返回 `AlreadyOffered` 且**不删除任何条目**。`Taken` 只说明队列条目已被取走，
/// 两者都不代表线上传输已经取消、失败或成功。撤回不调用 `clear_hold/release_targets`，
/// 不影响任何遗留条目，也不递增推送 generation。
///
/// `control::SEND_TARGET` 的清零也在同一把 `PENDING` 锁内、仅在队列已空且当前无发送时执行：
/// 下一次 `enqueue_owned`/legacy 推送必须等本函数释放锁后才能入队并写入各自目标，因此不会
/// 出现“新批次已换成目标 B，旧撤回随后把它清成 None”的丢失更新。
pub fn withdraw_owned(ticket: OwnedTicket) -> OwnedWithdrawal {
    withdraw_owned_after_release(ticket, || {})
}

/// `withdraw_owned` 的实际实现。`after_queue_release` 仅作为确定性并发测试的调度缝：在成功
/// 撤回、目标状态已按锁内规则处理且 `PENDING` 已释放之后、函数返回之前执行；生产调用传入
/// 空闭包，不改变任何语义。
fn withdraw_owned_after_release<F: FnOnce()>(
    ticket: OwnedTicket,
    after_queue_release: F,
) -> OwnedWithdrawal {
    let Ok(mut guard) = PENDING.lock() else {
        return OwnedWithdrawal::QueueUnavailable { ticket };
    };
    let files = guard
        .iter()
        .filter(|item| item.owner == Some(ticket))
        .count();
    let fanout_child = is_fanout_ticket(ticket);
    if files > 0 {
        if guard
            .iter()
            .any(|item| item.owner == Some(ticket) && item.offered)
        {
            return OwnedWithdrawal::AlreadyOffered { ticket, files };
        }
        guard.retain(|item| item.owner != Some(ticket));
        if let Ok(mut ended) = OWNED_END.lock() {
            ended.insert(ticket, OwnedBatchState::Withdrawn);
        }
        // 仍持有 PENDING：新 enqueue/legacy push 不可能在这之后抢先设置新目标再被旧撤回覆盖。
        // 只有队列确已结清且没有正在进行的发送时才撤销本轮点名；若仍有条目（防御性处理异常
        // 混队）或发送进行中，保留 SEND_TARGET 交给对应批次/ SendingGuard 处理。
        if !fanout_child && guard.is_empty() && !crate::control::sending() {
            crate::control::set_send_target(None);
        }
        drop(guard);
        after_queue_release();
        return OwnedWithdrawal::Withdrawn { ticket, files };
    }
    drop(guard);
    match OWNED_END
        .lock()
        .ok()
        .and_then(|ended| ended.get(&ticket).copied())
    {
        Some(OwnedBatchState::Taken) => OwnedWithdrawal::AlreadyTaken { ticket },
        Some(OwnedBatchState::Withdrawn) => OwnedWithdrawal::AlreadyWithdrawn { ticket },
        // OWNED_END 只记录 Taken/Withdrawn 两种终态；其余值视为未知票据。
        _ => OwnedWithdrawal::Unknown { ticket },
    }
}

#[cfg(test)]
mod owned_batch_tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn reset_fixture() {
        if let Ok(mut guard) = PENDING.lock() {
            guard.clear();
        }
        if let Ok(mut ended) = OWNED_END.lock() {
            ended.clear();
        }
        FANOUT_TICKETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        HOLD.store(false, Ordering::Relaxed);
        GENERATION.store(0, Ordering::Release);
        NEXT_OWNED_TICKET.store(1, Ordering::Relaxed);
        NEXT_OWNED_FANOUT.store(1, Ordering::Relaxed);
        crate::control::set_send_target(None);
    }

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("hfx-pending-owned-fixture-{name}"))
    }

    fn owned_targets() -> Vec<(PathBuf, Option<String>, Option<OwnedTicket>, bool)> {
        PENDING
            .lock()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item.path.clone(),
                    item.target.clone(),
                    item.owner,
                    item.offered,
                )
            })
            .collect()
    }

    #[test]
    fn owned_enqueue_is_exact_target_only_and_snapshot_marks_offered() {
        let _guard = lock_tests();
        reset_fixture();
        let one = p("one.bin");
        let two = p("two.bin");
        let batch = enqueue_owned(vec![one.clone(), two.clone()], "device-A").expect("fresh queue");
        assert_eq!(batch.target, "device-A");
        assert_eq!(batch.paths, vec![one.clone(), two.clone()]);
        assert!(batch.ticket.get() >= 1);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Queued));
        assert_eq!(GENERATION.load(Ordering::Relaxed), 1);

        // 其他目标、空串、带尾空格、前缀都不能看到或取走自有条目。
        assert!(snapshot_for("device-B").is_empty());
        assert!(snapshot_for("").is_empty());
        assert!(snapshot_for("device-A ").is_empty());
        assert!(snapshot_for("device-").is_empty());
        assert!(take_for("device-B").is_empty());
        assert!(take_for("").is_empty());
        assert_eq!(totals_for(""), (0, 0));
        assert_eq!(totals_for("device-B"), (0, 0));
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Queued));
        assert_eq!(owned_targets().len(), 2);
        assert!(owned_targets().iter().all(|(_, target, owner, offered)| {
            target.as_deref() == Some("device-A") && *owner == Some(batch.ticket) && !*offered
        }));

        // 第一次真正向精确目标列出后就成为 Offered；重复列出不改归属。
        let shown: Vec<PathBuf> = snapshot_for("device-A")
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(shown, vec![one.clone(), two.clone()]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));
        assert!(snapshot_for("device-B").is_empty());
        assert_eq!(totals_for("device-A").0, 2);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));

        // 只有精确目标取走；取走只记 Taken，不是送达或成功。
        assert_eq!(take_for("device-A"), vec![one, two]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Taken));
        assert!(snapshot_for("device-A").is_empty());
        assert!(is_empty());
        reset_fixture();
    }

    #[test]
    fn withdraw_only_succeeds_before_first_advertisement() {
        let _guard = lock_tests();
        reset_fixture();
        let first = enqueue_owned(vec![p("withdraw.bin")], "device-A").unwrap();
        assert_eq!(owned_state(first.ticket), Some(OwnedBatchState::Queued));
        assert_eq!(
            withdraw_owned(first.ticket),
            OwnedWithdrawal::Withdrawn {
                ticket: first.ticket,
                files: 1
            }
        );
        assert_eq!(
            withdraw_owned(first.ticket),
            OwnedWithdrawal::AlreadyWithdrawn {
                ticket: first.ticket
            }
        );
        assert_eq!(owned_state(first.ticket), Some(OwnedBatchState::Withdrawn));
        assert!(snapshot_for("device-A").is_empty());
        assert_eq!(totals_for("device-A"), (0, 0));
        assert!(is_empty());
        assert_eq!(
            withdraw_owned(first.ticket),
            OwnedWithdrawal::AlreadyWithdrawn {
                ticket: first.ticket
            }
        );

        // 撤回后可开始全新的自有批次，票据不同；已提供的批次拒绝撤回且保持原样。
        let second = enqueue_owned(vec![p("offered.bin")], "device-A").unwrap();
        assert_ne!(second.ticket, first.ticket);
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Queued));
        assert_eq!(snapshot_for("device-A").len(), 1);
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(
            withdraw_owned(second.ticket),
            OwnedWithdrawal::AlreadyOffered {
                ticket: second.ticket,
                files: 1
            }
        );
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(snapshot_for("device-A").len(), 1);
        assert_eq!(take_for("device-A"), vec![p("offered.bin")]);
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Taken));
        assert_eq!(
            withdraw_owned(second.ticket),
            OwnedWithdrawal::AlreadyTaken {
                ticket: second.ticket
            }
        );
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Taken));

        let unknown = OwnedTicket(999_999);
        assert_eq!(owned_state(unknown), None);
        assert_eq!(
            withdraw_owned(unknown),
            OwnedWithdrawal::Unknown { ticket: unknown }
        );
        reset_fixture();
    }

    #[test]
    fn invalid_or_repeated_paths_and_busy_batches_never_partially_enqueue() {
        let _guard = lock_tests();
        reset_fixture();
        assert_eq!(
            enqueue_owned(vec![p("target.bin")], "  \t"),
            Err(OwnedEnqueueError::EmptyTarget)
        );
        assert_eq!(
            enqueue_owned(Vec::new(), "device-A"),
            Err(OwnedEnqueueError::EmptyPaths)
        );
        assert_eq!(
            enqueue_owned(vec![p("ok.bin"), PathBuf::new()], "device-A"),
            Err(OwnedEnqueueError::EmptyPath { index: 1 })
        );
        let repeated = p("repeated.bin");
        assert_eq!(
            enqueue_owned(
                vec![repeated.clone(), p("other.bin"), repeated.clone()],
                "device-A"
            ),
            Err(OwnedEnqueueError::DuplicatePath {
                first_index: 0,
                index: 2,
                path: repeated.clone(),
            })
        );
        assert!(owned_targets().is_empty());
        assert_eq!(GENERATION.load(Ordering::Relaxed), 0);
        assert!(OWNED_END.lock().unwrap().is_empty());

        // 计数器处于回绕后的 0 时必须跳过，不能签发 OwnedTicket(0)。
        NEXT_OWNED_TICKET.store(0, Ordering::Relaxed);
        let first = enqueue_owned(vec![p("first.bin")], "device-A").unwrap();
        let ticket = first.ticket;
        assert_eq!(ticket, OwnedTicket(1));
        assert_ne!(ticket.get(), 0);
        let generation = GENERATION.load(Ordering::Relaxed);
        assert_eq!(
            enqueue_owned(vec![p("second.bin")], "device-B"),
            Err(OwnedEnqueueError::OwnedBatchActive { ticket })
        );
        assert_eq!(GENERATION.load(Ordering::Relaxed), generation);
        let entries = owned_targets();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, p("first.bin"));
        assert_eq!(entries[0].1.as_deref(), Some("device-A"));
        assert_eq!(entries[0].2, Some(ticket));
        assert!(!entries[0].3);
        assert_eq!(owned_state(ticket), Some(OwnedBatchState::Queued));
        assert_eq!(totals_for("device-B"), (0, 0));
        assert_eq!(
            OwnedEnqueueError::DuplicatePath {
                first_index: 0,
                index: 2,
                path: repeated,
            }
            .message(),
            "待发送列表包含重复路径（第 1 项与第 3 项相同）：hfx-pending-owned-fixture-repeated.bin"
        );
        reset_fixture();
    }

    #[test]
    fn legacy_queue_conflicts_and_legacy_helpers_never_mutate_owned_items() {
        let _guard = lock_tests();
        reset_fixture();
        let legacy = p("legacy.bin");
        let owned = p("owned.bin");
        push_with_target(vec![legacy.clone()], None);
        assert!(HOLD.load(Ordering::Relaxed));
        let generation = GENERATION.load(Ordering::Relaxed);
        assert_eq!(
            enqueue_owned(vec![owned.clone()], "device-A"),
            Err(OwnedEnqueueError::LegacyQueueNotEmpty { items: 1 })
        );
        assert_eq!(GENERATION.load(Ordering::Relaxed), generation);
        assert!(OWNED_END.lock().unwrap().is_empty());
        let entries = owned_targets();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1, None);
        assert_eq!(entries[0].2, None);
        assert!(snapshot_for("phone-1").is_empty());
        assert_eq!(totals().0, 1);
        clear_hold();
        assert!(!HOLD.load(Ordering::Relaxed));
        assert_eq!(take_for("phone-1"), vec![legacy]);
        assert!(is_empty());

        let batch = enqueue_owned(vec![owned.clone()], "device-A").unwrap();
        // 遗留 assign/release 系不得改变自有条目的目标、归属或 offered。
        assign_to(&["device-B".to_owned()]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Queued));
        release_targets();
        assign_all("device-B");
        assert_eq!(totals_for("device-B"), (0, 0));
        assert_eq!(totals_for(""), (0, 0));
        let entries = owned_targets();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.as_deref(), Some("device-A"));
        assert_eq!(entries[0].2, Some(batch.ticket));
        assert!(!entries[0].3);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Queued));
        let shown = snapshot_for("device-A");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, owned);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(take_for("device-A"), vec![owned]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Taken));
        reset_fixture();
    }

    #[test]
    fn legacy_push_hold_target_and_take_behavior_is_unchanged() {
        let _guard = lock_tests();
        reset_fixture();
        let any = p("legacy-any.bin");
        push_with_target(vec![any.clone()], None);
        assert!(HOLD.load(Ordering::Relaxed));
        assert_eq!(GENERATION.load(Ordering::Relaxed), 1);
        assert!(snapshot_for("phone-1").is_empty());
        let totals_now = totals();
        assert_eq!(totals_now.0, 1);
        clear_hold();
        let shown = snapshot_for("phone-1");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, any);
        // 遗留未点名条目仍是任意非空设备可先到先得。
        assert_eq!(take_for("phone-2"), vec![p("legacy-any.bin")]);
        assert!(is_empty());

        let targeted = p("legacy-target.bin");
        push_with_target(vec![targeted.clone()], Some("device-X".to_owned()));
        assert!(!HOLD.load(Ordering::Relaxed));
        assert_eq!(GENERATION.load(Ordering::Relaxed), 2);
        assert!(snapshot_for("device-Y").is_empty());
        assert!(take_for("device-Y").is_empty());
        assert_eq!(totals_for("device-Y"), (0, 0));
        let shown = snapshot_for("device-X");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, targeted);
        // 旧 matches 对显式目标仍允许空 device 通配；自有 API 不走这条旧分支。
        assert_eq!(take_for(""), vec![p("legacy-target.bin")]);
        assert!(is_empty());
        reset_fixture();
    }

    #[test]
    fn legacy_push_during_owned_is_rejected_then_resumes_without_mixing() {
        let _guard = lock_tests();
        reset_fixture();
        let first = p("owned-isolated-one.bin");
        let second = p("owned-isolated-two.bin");
        let batch = enqueue_owned(vec![first.clone(), second.clone()], "device-A").unwrap();
        let generation = GENERATION.load(Ordering::Relaxed);
        assert_eq!(generation, 1);
        assert!(!HOLD.load(Ordering::Relaxed));
        assert!(crate::control::send_target_is("device-A"));
        assert!(!crate::control::send_target_is("device-B"));

        // owned 活跃时，未点名 legacy 推送整批拒绝：不插入、不置 HOLD、不清目标、不换代次。
        push_with_target(vec![p("legacy-intruder-held.bin")], None);
        assert!(!HOLD.load(Ordering::Relaxed));
        assert_eq!(GENERATION.load(Ordering::Relaxed), generation);
        assert!(crate::control::send_target_is("device-A"));
        assert!(!crate::control::send_target_is("device-B"));
        assert_eq!(totals().0, 2);
        assert_eq!(sole_target(), Some("device-A".to_owned()));
        assert!(!needs_target());
        let entries = owned_targets();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, first);
        assert_eq!(entries[1].0, second);
        assert!(entries.iter().all(|(_, target, owner, offered)| {
            target.as_deref() == Some("device-A") && *owner == Some(batch.ticket) && !*offered
        }));

        // owned 活跃时，点名给 B 的 legacy 推送同样整批拒绝，不覆盖仍在等待的 A 目标。
        push_with_target(
            vec![p("legacy-intruder-targeted-b.bin")],
            Some("device-B".to_owned()),
        );
        assert!(!HOLD.load(Ordering::Relaxed));
        assert_eq!(GENERATION.load(Ordering::Relaxed), generation);
        assert!(crate::control::send_target_is("device-A"));
        assert!(!crate::control::send_target_is("device-B"));
        assert_eq!(totals().0, 2);
        assert_eq!(owned_targets().len(), 2);

        // HOLD 只属于 legacy 暂扣；即使它仍开着，也绝不能隐藏已精确点名的 owned 批次。
        set_hold(true);
        let shown: Vec<PathBuf> = snapshot_for("device-A")
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(shown, vec![first.clone(), second.clone()]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));
        assert!(snapshot_for("device-B").is_empty());
        assert!(snapshot_for("").is_empty());
        assert_eq!(totals_for("device-B"), (0, 0));
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));
        let entries = owned_targets();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|(_, target, owner, offered)| {
            target.as_deref() == Some("device-A") && *owner == Some(batch.ticket) && *offered
        }));

        // legacy 分派/退回 helper 不克隆、不改目标、不提前提供 owned，更不会夹带 legacy。
        assign_to(&["device-B".to_owned(), "device-A".to_owned()]);
        assign_all("device-B");
        release_targets();
        assert!(snapshot_for("device-B").is_empty());
        assert_eq!(totals_for("device-B"), (0, 0));
        assert_eq!(totals_for("device-A").0, 2);
        assert_eq!(take_for("device-B"), Vec::<PathBuf>::new());
        assert_eq!(take_for(""), Vec::<PathBuf>::new());
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(owned_targets().len(), 2);

        assert_eq!(take_for("device-A"), vec![first, second]);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Taken));
        assert!(is_empty());

        // 自有批次结清后 legacy 恢复原契约：未点名推送照常置 HOLD、换代次、去重后入队。
        clear_hold();
        let legacy = p("legacy-resumes-after-owned.bin");
        push_with_target(vec![legacy.clone()], None);
        assert!(HOLD.load(Ordering::Relaxed));
        assert_eq!(GENERATION.load(Ordering::Relaxed), generation + 1);
        assert_eq!(owned_state(batch.ticket), Some(OwnedBatchState::Taken));
        let entries = owned_targets();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, legacy);
        assert_eq!(entries[0].1, None);
        assert_eq!(entries[0].2, None);
        assert!(!entries[0].3);
        assert_eq!(sole_target(), None);
        assert!(needs_target());
        assert!(snapshot_for("device-A").is_empty());
        clear_hold();
        let shown = snapshot_for("device-B");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, legacy);
        assert_eq!(take_for("device-B"), vec![legacy]);
        assert!(is_empty());
        reset_fixture();
    }

    #[test]
    fn ticket_wrap_skips_zero_and_already_terminal_tickets() {
        let _guard = lock_tests();
        reset_fixture();
        let old_path = p("wrap-old.bin");
        let old = enqueue_owned(vec![old_path.clone()], "device-A").unwrap();
        assert_eq!(old.ticket, OwnedTicket(1));
        assert_eq!(take_for("device-A"), vec![old_path]);
        assert_eq!(owned_state(old.ticket), Some(OwnedBatchState::Taken));

        // 模拟 u64 回绕到 0：既要跳过 0，也要跳过 OWNED_END 中仍是终态的旧票 1。
        NEXT_OWNED_TICKET.store(0, Ordering::Relaxed);
        let fresh_path = p("wrap-fresh.bin");
        let fresh = enqueue_owned(vec![fresh_path.clone()], "device-A").unwrap();
        assert_eq!(fresh.ticket, OwnedTicket(2));
        assert_eq!(owned_state(old.ticket), Some(OwnedBatchState::Taken));
        assert_eq!(owned_state(fresh.ticket), Some(OwnedBatchState::Queued));
        // 拿旧票撤回绝不能误删新批次。
        assert_eq!(
            withdraw_owned(old.ticket),
            OwnedWithdrawal::AlreadyTaken { ticket: old.ticket }
        );
        assert_eq!(snapshot_for("device-A").len(), 1);
        assert_eq!(owned_state(fresh.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(
            withdraw_owned(fresh.ticket),
            OwnedWithdrawal::AlreadyOffered {
                ticket: fresh.ticket,
                files: 1
            }
        );
        assert_eq!(take_for("device-A"), vec![fresh_path]);
        assert_eq!(owned_state(fresh.ticket), Some(OwnedBatchState::Taken));
        assert_eq!(owned_state(old.ticket), Some(OwnedBatchState::Taken));
        reset_fixture();
    }

    #[test]
    fn withdraw_clears_target_under_lock_before_next_enqueue_replaces_it() {
        let _guard = lock_tests();
        reset_fixture();
        let first = enqueue_owned(vec![p("handoff-first.bin")], "device-A").unwrap();
        assert!(!crate::control::send_target_is("device-B"));
        let second_path = p("handoff-second.bin");
        let second_for_thread = second_path.clone();
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        let enqueuer = std::thread::spawn(move || loop {
            match enqueue_owned(vec![second_for_thread.clone()], "device-B") {
                Ok(batch) => {
                    second_tx
                        .send(batch)
                        .expect("test receiver must stay alive");
                    break;
                }
                // 第一张票仍活跃时只允许这一种失败；首线程一释放 PENDING 就应入队成功。
                Err(OwnedEnqueueError::OwnedBatchActive { .. }) => std::thread::yield_now(),
                Err(other) => panic!("unexpected enqueue error: {other:?}"),
            }
        });
        let mut raced_second: Option<OwnedBatch> = None;
        // 旧实现先 drop(guard) 再清 SEND_TARGET；此缝把下一次真实入队插在二者之间即可稳定
        // 观察到目标 B 被清回 None。修复后清零已在锁内完成，后续入队写下的 B 保持为最终值。
        let outcome = withdraw_owned_after_release(first.ticket, || {
            raced_second = Some(
                second_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("next enqueue must complete after PENDING is released"),
            );
        });
        enqueuer.join().expect("enqueuer thread must not panic");
        let second = raced_second.expect("second batch must have been observed mid-handoff");
        assert_eq!(
            outcome,
            OwnedWithdrawal::Withdrawn {
                ticket: first.ticket,
                files: 1
            }
        );
        assert_eq!(second.ticket, OwnedTicket(2));
        assert_eq!(second.target, "device-B");
        assert_eq!(second.paths, vec![second_path.clone()]);
        assert_eq!(owned_state(first.ticket), Some(OwnedBatchState::Withdrawn));
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Queued));
        assert!(
            !crate::control::send_target_is("device-A"),
            "new batch target B must survive the old withdrawal"
        );
        assert!(crate::control::send_target_is("device-B"));
        // 新票仍只属于其精确目标，旧撤回既没有清掉它，也没有让它误投 A。
        assert!(snapshot_for("device-A").is_empty());
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Queued));
        let shown: Vec<PathBuf> = snapshot_for("device-B")
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(shown, vec![second_path.clone()]);
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Offered));
        assert_eq!(
            withdraw_owned(second.ticket),
            OwnedWithdrawal::AlreadyOffered {
                ticket: second.ticket,
                files: 1
            }
        );
        assert_eq!(take_for("device-B"), vec![second_path]);
        assert_eq!(owned_state(second.ticket), Some(OwnedBatchState::Taken));
        reset_fixture();
    }

    // ---- L1 opt-in fan-out data layer (not wired to production) ----

    fn fanout_targets(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn fanout_enqueue_binds_one_unique_ticket_per_exact_target() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-one.bin"), p("fanout-two.bin")];
        crate::control::set_send_target(Some("fanout-sentinel"));
        let fanout = enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B", "C"]))
            .expect("fresh fanout");
        assert_ne!(fanout.id.0, 0);
        assert_eq!(fanout.targets.len(), 3);
        let mut tickets = Vec::new();
        for (index, target) in ["A", "B", "C"].iter().enumerate() {
            let child = &fanout.targets[index];
            assert_eq!(child.target, *target);
            assert_eq!(child.paths, paths);
            assert!(child.ticket.get() != 0);
            assert!(!tickets.contains(&child.ticket));
            tickets.push(child.ticket);
            assert_eq!(owned_state(child.ticket), Some(OwnedBatchState::Queued));
        }
        assert_eq!(GENERATION.load(Ordering::Relaxed), 1);
        // A single-value SEND_TARGET cannot represent the fan-out, and the
        // enqueue must leave any prior value (sentinel) untouched.
        assert!(!crate::control::send_target_is("not-the-sentinel"));
        assert_eq!(owned_targets().len(), 6);
        assert_eq!(totals_for("A").0, 2);
        assert_eq!(totals_for("B").0, 2);
        reset_fixture();
    }

    #[test]
    fn fanout_snapshot_and_take_are_isolated_per_child_ticket() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-iso.bin")];
        let fanout =
            enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B", "C"])).unwrap();
        let (a, b, c) = (
            fanout.targets[0].ticket,
            fanout.targets[1].ticket,
            fanout.targets[2].ticket,
        );
        assert_eq!(
            snapshot_for("A")
                .into_iter()
                .map(|x| x.0)
                .collect::<Vec<_>>(),
            paths
        );
        assert_eq!(owned_state(a), Some(OwnedBatchState::Offered));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Queued));
        assert_eq!(owned_state(c), Some(OwnedBatchState::Queued));
        assert!(snapshot_for("A ").is_empty());
        assert!(snapshot_for("a").is_empty());
        assert_eq!(take_for("A"), paths);
        assert_eq!(owned_state(a), Some(OwnedBatchState::Taken));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Queued));
        assert!(snapshot_for("B").into_iter().map(|x| x.0).eq(paths.clone()));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Offered));
        assert_eq!(owned_state(c), Some(OwnedBatchState::Queued));
        assert_eq!(take_for("B"), paths);
        assert_eq!(owned_state(b), Some(OwnedBatchState::Taken));
        assert_eq!(
            snapshot_for("C")
                .into_iter()
                .map(|x| x.0)
                .collect::<Vec<_>>(),
            paths
        );
        assert_eq!(take_for("C"), paths);
        assert_eq!(owned_state(c), Some(OwnedBatchState::Taken));
        assert!(is_empty());
        reset_fixture();
    }

    #[test]
    fn fanout_withdraw_removes_only_that_unoffered_child() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-withdraw.bin")];
        crate::control::set_send_target(Some("preserved-by-fanout"));
        let fanout =
            enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B", "C"])).unwrap();
        let (a, b, c) = (
            fanout.targets[0].ticket,
            fanout.targets[1].ticket,
            fanout.targets[2].ticket,
        );
        assert!(snapshot_for("B").len() == 1);
        assert_eq!(owned_state(b), Some(OwnedBatchState::Offered));
        assert_eq!(
            withdraw_owned(a),
            OwnedWithdrawal::Withdrawn {
                ticket: a,
                files: 1
            }
        );
        assert_eq!(owned_state(a), Some(OwnedBatchState::Withdrawn));
        assert!(snapshot_for("A").is_empty());
        assert_eq!(owned_state(b), Some(OwnedBatchState::Offered));
        assert_eq!(owned_state(c), Some(OwnedBatchState::Queued));
        assert_eq!(
            withdraw_owned(b),
            OwnedWithdrawal::AlreadyOffered {
                ticket: b,
                files: 1
            }
        );
        assert_eq!(
            snapshot_for("B")
                .into_iter()
                .map(|x| x.0)
                .collect::<Vec<_>>(),
            paths
        );
        assert_eq!(
            withdraw_owned(c),
            OwnedWithdrawal::Withdrawn {
                ticket: c,
                files: 1
            }
        );
        assert_eq!(owned_state(c), Some(OwnedBatchState::Withdrawn));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Offered));
        assert_eq!(take_for("B"), paths);
        assert_eq!(owned_state(b), Some(OwnedBatchState::Taken));
        assert_eq!(
            withdraw_owned(b),
            OwnedWithdrawal::AlreadyTaken { ticket: b }
        );
        assert!(is_empty());
        // Fan-out never wrote SEND_TARGET; withdrawing/taking every child must
        // not clear the unrelated pre-existing sentinel either.
        assert!(!crate::control::send_target_is("not-the-sentinel"));
        reset_fixture();
        assert!(crate::control::send_target_is("not-the-sentinel"));
    }

    #[test]
    fn fanout_validation_rejects_whole_batch_without_consuming_ids_or_generation() {
        let _guard = lock_tests();
        reset_fixture();
        let good = fanout_targets(&["A", "B"]);
        let pth = vec![p("fanout-bad.bin")];
        assert_eq!(
            enqueue_owned_fanout(pth.clone(), &[]),
            Err(OwnedEnqueueError::EmptyTargets)
        );
        assert_eq!(
            enqueue_owned_fanout(pth.clone(), &fanout_targets(&["A", ""])),
            Err(OwnedEnqueueError::EmptyTarget)
        );
        assert_eq!(
            enqueue_owned_fanout(pth.clone(), &fanout_targets(&["A", "  "])),
            Err(OwnedEnqueueError::EmptyTarget)
        );
        assert_eq!(
            enqueue_owned_fanout(pth.clone(), &fanout_targets(&["A", "B", "A"])),
            Err(OwnedEnqueueError::DuplicateTarget { first: 0, index: 2 })
        );
        assert_eq!(
            enqueue_owned_fanout(vec![], &good),
            Err(OwnedEnqueueError::EmptyPaths)
        );
        assert_eq!(
            enqueue_owned_fanout(vec![PathBuf::new()], &good),
            Err(OwnedEnqueueError::EmptyPath { index: 0 })
        );
        assert_eq!(
            enqueue_owned_fanout(vec![pth[0].clone(), pth[0].clone()], &good),
            Err(OwnedEnqueueError::DuplicatePath {
                first_index: 0,
                index: 1,
                path: pth[0].clone()
            })
        );
        let too_many: Vec<String> = (0..=MAX_OWNED_FANOUT_TARGETS)
            .map(|i| format!("target-{i}"))
            .collect();
        assert_eq!(
            enqueue_owned_fanout(pth.clone(), &too_many),
            Err(OwnedEnqueueError::TooManyTargets {
                max: MAX_OWNED_FANOUT_TARGETS
            })
        );
        assert!(is_empty());
        assert_eq!(owned_targets().len(), 0);
        assert_eq!(GENERATION.load(Ordering::Relaxed), 0);
        assert_eq!(NEXT_OWNED_TICKET.load(Ordering::Relaxed), 1);
        assert_eq!(NEXT_OWNED_FANOUT.load(Ordering::Relaxed), 1);
        let first = enqueue_owned_fanout(pth, &good).expect("no ids were consumed by rejects");
        assert_eq!(first.targets[0].ticket, OwnedTicket(1));
        assert_eq!(first.targets[1].ticket, OwnedTicket(2));
        assert_eq!(first.id, FanoutId(1));
        reset_fixture();
    }

    #[test]
    fn fanout_rejects_legacy_queue_and_delivers_nothing_of_it() {
        let _guard = lock_tests();
        reset_fixture();
        let legacy = p("fanout-legacy-blocker.bin");
        push(vec![legacy.clone()]);
        let before_generation = GENERATION.load(Ordering::Relaxed);
        assert_eq!(
            enqueue_owned_fanout(vec![p("fanout-new.bin")], &fanout_targets(&["A", "B"])),
            Err(OwnedEnqueueError::LegacyQueueNotEmpty { items: 1 })
        );
        assert_eq!(GENERATION.load(Ordering::Relaxed), before_generation);
        // The rejected fanout wrote nothing; only the pre-existing held legacy
        // item remains (no owner and no target), still hidden by legacy HOLD.
        let rows = owned_targets();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, legacy);
        assert!(rows.iter().all(|row| row.2.is_none() && row.1.is_none()));
        assert!(snapshot_for("A").is_empty());
        reset_fixture();
    }

    #[test]
    fn active_fanout_blocks_owned_legacy_and_second_fanout_until_all_children_settle() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-block.bin")];
        let fanout = enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B"])).unwrap();
        let (a, b) = (fanout.targets[0].ticket, fanout.targets[1].ticket);
        assert!(matches!(
            enqueue_owned(vec![p("other.bin")], "C"),
            Err(OwnedEnqueueError::OwnedBatchActive { .. })
        ));
        assert!(matches!(
            enqueue_owned_fanout(vec![p("other.bin")], &fanout_targets(&["C"])),
            Err(OwnedEnqueueError::OwnedBatchActive { .. })
        ));
        let before = owned_targets();
        push(vec![p("legacy-intruder.bin")]);
        push_with_target(vec![p("legacy-targeted.bin")], Some("C".to_owned()));
        assert_eq!(owned_targets(), before);
        assert!(snapshot_for("C").is_empty());
        assert!(take_for("C").is_empty());
        assert_eq!(take_for("A"), paths.clone());
        assert!(
            enqueue_owned_fanout(vec![p("other.bin")], &fanout_targets(&["C"])).is_err(),
            "B still active"
        );
        assert_eq!(
            withdraw_owned(b),
            OwnedWithdrawal::Withdrawn {
                ticket: b,
                files: 1
            }
        );
        assert!(snapshot_for("C").is_empty());
        assert_eq!(owned_state(a), Some(OwnedBatchState::Taken));
        let next = enqueue_owned_fanout(vec![p("next.bin")], &fanout_targets(&["C"]))
            .expect("all old children settled");
        assert_ne!(next.id, fanout.id);
        assert_ne!(next.targets[0].ticket, a);
        assert_ne!(next.targets[0].ticket, b);
        assert_eq!(owned_state(a), Some(OwnedBatchState::Taken));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Withdrawn));
        reset_fixture();
    }

    #[test]
    fn fanout_single_child_behaves_like_one_ticket_and_generation_counts_once() {
        let _guard = lock_tests();
        reset_fixture();
        let before = GENERATION.load(Ordering::Relaxed);
        let only = enqueue_owned_fanout(
            vec![p("fanout-single.bin")],
            &fanout_targets(&["only-device"]),
        )
        .unwrap();
        assert_eq!(only.targets.len(), 1);
        assert_eq!(GENERATION.load(Ordering::Relaxed), before + 1);
        assert_eq!(only.targets[0].ticket, OwnedTicket(1));
        assert_eq!(snapshot_for("other").len(), 0);
        assert_eq!(take_for("other").len(), 0);
        assert_eq!(
            owned_state(only.targets[0].ticket),
            Some(OwnedBatchState::Queued)
        );
        reset_fixture();
    }

    #[test]
    fn fanout_unknown_ticket_and_wrong_targets_cannot_mutate_children() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-unknown.bin")];
        let fanout = enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B"])).unwrap();
        let (a, b) = (fanout.targets[0].ticket, fanout.targets[1].ticket);
        assert_eq!(owned_state(OwnedTicket(999)), None);
        assert_eq!(
            withdraw_owned(OwnedTicket(999)),
            OwnedWithdrawal::Unknown {
                ticket: OwnedTicket(999)
            }
        );
        assert!(snapshot_for("A/B").is_empty());
        assert!(snapshot_for("A,B").is_empty());
        assert!(take_for("B ").is_empty());
        assert_eq!(owned_state(a), Some(OwnedBatchState::Queued));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Queued));
        assert!(snapshot_for("A").into_iter().map(|x| x.0).eq(paths));
        assert_eq!(owned_state(a), Some(OwnedBatchState::Offered));
        assert_eq!(owned_state(b), Some(OwnedBatchState::Queued));
        reset_fixture();
    }

    #[test]
    fn fanout_keeps_each_child_terminal_state_after_redelivery_like_transitions_are_impossible() {
        let _guard = lock_tests();
        reset_fixture();
        let paths = vec![p("fanout-terminal.bin")];
        let fanout = enqueue_owned_fanout(paths.clone(), &fanout_targets(&["A", "B"])).unwrap();
        let (a, b) = (fanout.targets[0].ticket, fanout.targets[1].ticket);
        assert_eq!(snapshot_for("A").len(), 1);
        assert_eq!(snapshot_for("A").len(), 1);
        assert_eq!(owned_state(a), Some(OwnedBatchState::Offered));
        assert_eq!(take_for("A"), paths);
        assert_eq!(take_for("A"), Vec::<PathBuf>::new());
        assert_eq!(snapshot_for("A"), Vec::new());
        assert_eq!(owned_state(a), Some(OwnedBatchState::Taken));
        assert_eq!(
            withdraw_owned(a),
            OwnedWithdrawal::AlreadyTaken { ticket: a }
        );
        assert_eq!(owned_state(b), Some(OwnedBatchState::Queued));
        assert_eq!(
            withdraw_owned(b),
            OwnedWithdrawal::Withdrawn {
                ticket: b,
                files: 1
            }
        );
        assert_eq!(owned_state(b), Some(OwnedBatchState::Withdrawn));
        assert_eq!(owned_state(a), Some(OwnedBatchState::Taken));
        reset_fixture();
    }

    #[test]
    fn fanout_error_messages_do_not_echo_target_identities() {
        let err = OwnedEnqueueError::DuplicateTarget { first: 0, index: 1 };
        let msg = err.to_string();
        assert!(msg.contains("重复设备"));
        assert_eq!(
            OwnedEnqueueError::EmptyTargets.to_string(),
            "至少选择一台已连接设备"
        );
        assert_eq!(
            OwnedEnqueueError::TooManyTargets {
                max: MAX_OWNED_FANOUT_TARGETS
            }
            .to_string(),
            "一次最多选择 64 台设备"
        );
    }
}
