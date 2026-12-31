//! CPUI 主机侧的“发送选择 → 自有待发批次真实入队”交接模型（M1）。
//!
//! 这里只做一件事：把既有 [`PilotSendDraft`] 的显式单目标确认，经宿主当场重验后，
//! 通过窄 [`PendingSink`] 恰好一次加入真实的进程内 `pending` 队列。
//!
//! 模型本身不打开原生窗口、不接 Explorer/WM_COPYDATA、不启动或停止引擎；它只通过调用方
//! 注入的 [`LifecycleSnapshot`]、[`SendControlFacts`]、只读源路径检查与 [`PendingSink`] 工作，
//! 因此全部行为可用合成状态确定性测试。[`GlobalPendingSink`] 才绑定真实 `pending` 自有批次
//! 队列，[`SendControlFacts::read`] 才读取真实 `control` 状态。M2 起的 CPUI 私有发送入口
//! （主窗发送文件/CPUI主窗拖放/窗口内快捷键/私有选择确认窗）已由 `pilot_send_entry`、
//! `pilot_send_host` 与 `PilotApp` 真实路由到此模型；权威进度、暂停/取消、终态和发送记录由
//! 独立的 `send_progress`、`pilot_send_receipts`、`pilot_send_history` 等模块负责，不混入队列状态。
//!
//! 严格边界：
//! * 只允许单个目标；`SendSelected` 多目标由既有草稿拒绝，绝不降级成第一台。
//! * 只有 `DraftOutcome::Confirmed` 才触发一次 `enqueue_owned`；取消/关闭/重试/勾选/
//!   过期/旧轮次/重复意图永远不调用 sink，不删除或移动任何源文件。
//! * 入队前的宿主检查失败时草稿保持打开；一旦把确认动作交给 `PilotSendDraft::handle`，
//!   它按原契约成为一次性 Confirmed。此后若 sink 拒绝，不重试、不换目标、不谎报成功。
//! * 中性状态只描述队列：`Queued/Offered` 的文案始终是“已加入待发送列表（尚未发送）”；
//!   `Taken` 只说明手机取件流程拿走了队列条目，显示“发送结果尚未确认”；本模块本身不消费
//!   任何发送完成/失败/取消的权威回执，也绝不把队列状态显示成已发送、成功或已送达；真实结果
//!   只由宿主另行接入的权威回执/发送记录展示。

use std::path::{Path, PathBuf};

use hfx_receiver::engine::EngineState;
use hfx_receiver::pending::{
    self, OwnedBatch, OwnedBatchState, OwnedEnqueueError, OwnedTicket, OwnedWithdrawal,
};

use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::picker::{PickerIntent, PickerSnapshot};
use super::pilot_send_draft::{
    ConfirmedDraft, DraftOutcome, DraftReject, PilotSendDraft, MAX_DRAFT_PATHS,
};

pub(super) const NOTICE_CHOOSING: &str = "请选择要发送的手机（尚未发送）";
pub(super) const NOTICE_QUEUED: &str = "已加入待发送列表（尚未发送）";
pub(super) const NOTICE_TAKEN: &str = "手机已取走待发送列表；发送结果尚未确认";
pub(super) const NOTICE_WITHDRAWN: &str = "已从待发送列表撤回（尚未发送）";
pub(super) const NOTICE_EXPIRED: &str = "发送草稿已失效（未入队）";
pub(super) const NOTICE_NO_DRAFT: &str = "没有待确认的发送选择（尚未发送）";

/// 窄队列副作用面。生产绑定到 `hfx_receiver::pending` 的自有批次 API；测试既有假实现，也有
/// 直接经过生产 `GlobalPendingSink` 的真实 pending 集成回归。
pub(super) trait PendingSink {
    fn enqueue_owned(
        &mut self,
        paths: Vec<PathBuf>,
        target: &str,
    ) -> Result<OwnedBatch, OwnedEnqueueError>;
    fn owned_state(&mut self, ticket: OwnedTicket) -> Option<OwnedBatchState>;
    fn withdraw_owned(&mut self, ticket: OwnedTicket) -> OwnedWithdrawal;
}

/// 生产 sink：只转发到 `pending` 的 CPUI 自有批次入口，不触碰 Slint 遗留推送函数。
#[derive(Debug, Default)]
pub(super) struct GlobalPendingSink;

impl PendingSink for GlobalPendingSink {
    fn enqueue_owned(
        &mut self,
        paths: Vec<PathBuf>,
        target: &str,
    ) -> Result<OwnedBatch, OwnedEnqueueError> {
        pending::enqueue_owned(paths, target)
    }

    fn owned_state(&mut self, ticket: OwnedTicket) -> Option<OwnedBatchState> {
        pending::owned_state(ticket)
    }

    fn withdraw_owned(&mut self, ticket: OwnedTicket) -> OwnedWithdrawal {
        pending::withdraw_owned(ticket)
    }
}

/// 确认时注入的进程级活动事实；只表示有没有并发收发，不是发送结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SendControlFacts {
    pub receiving: bool,
    pub sending: bool,
}

impl SendControlFacts {
    /// 生产读取；纯模型测试直接传入合成值，不写真实全局原子量。
    pub(super) fn read() -> Self {
        Self {
            receiving: hfx_receiver::control::receiving(),
            sending: hfx_receiver::control::sending(),
        }
    }

    pub(super) fn is_idle(self) -> bool {
        !self.receiving && !self.sending
    }
}

/// 只读源路径复查：确认时源必须仍存在且是普通文件或目录。不打开、不修改、不删除。
pub(super) fn check_source_path(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() || metadata.is_dir() => Ok(()),
        Ok(_) => Err("不是普通文件或文件夹".to_owned()),
        Err(error) => Err(format!("无法读取：{error}")),
    }
}

/// 新草稿被宿主拒绝的原因；此时既不调用 sink，也不改动已有草稿/批次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StageError {
    DraftAlreadyOpen { round: u64 },
    PendingBatchActive { ticket: OwnedTicket },
    Rejected(DraftReject),
}

impl StageError {
    pub(super) fn message(&self) -> String {
        match self {
            Self::DraftAlreadyOpen { .. } => "上一轮发送选择仍在进行（尚未发送）".to_owned(),
            Self::PendingBatchActive { .. } => {
                "已有待发送批次尚未结清，暂不能开始新的发送选择".to_owned()
            }
            Self::Rejected(reject) => reject.message(),
        }
    }
}

/// 宿主在把发送意图交给草稿前的 fail-closed 拒绝，全部保证未入队。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HandoffRefusal {
    NoDraft,
    PendingBatchActive {
        ticket: OwnedTicket,
    },
    ActiveTransfer {
        receiving: bool,
        sending: bool,
    },
    PathRejected {
        index: usize,
        path: PathBuf,
        reason: String,
    },
    LifecycleNotRunning {
        phase: LifecyclePhase,
    },
    GenerationChanged {
        expected: u64,
        actual: Option<u64>,
    },
    TargetNotConnected {
        key: String,
    },
}

impl HandoffRefusal {
    pub(super) fn message(&self) -> String {
        match self {
            Self::NoDraft => NOTICE_NO_DRAFT.to_owned(),
            Self::PendingBatchActive { .. } => {
                "已有待发送批次尚未结清，暂不能确认新的发送（尚未入队）".to_owned()
            }
            Self::ActiveTransfer { receiving, sending } => {
                let busy = match (*receiving, *sending) {
                    (true, true) => "接收和发送",
                    (true, false) => "接收",
                    (false, true) => "发送",
                    (false, false) => "其他",
                };
                format!("当前有{busy}任务在进行，暂不能确认发送（尚未入队）")
            }
            Self::PathRejected { path, reason, .. } => {
                format!("无法发送 {}：{reason}（尚未入队）", path.display())
            }
            Self::LifecycleNotRunning { phase } => {
                format!("接收服务当前未运行（{phase:?}），无法确认发送（尚未入队）")
            }
            Self::GenerationChanged { expected, actual } => {
                format!(
                    "接收服务运行实例已更换（草稿 {expected}，当前 {actual:?}），发送草稿已失效（尚未入队）"
                )
            }
            Self::TargetNotConnected { key } => {
                format!("目标设备当前未连接：{key}（尚未入队）")
            }
        }
    }
}

/// 一次用户意图交给交接模型后的结果；只有 `Enqueued` 表示真实入队（仍不是已发送）。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HandoffOutcome {
    /// 非确认类意图/草稿自身拒绝，原样保留既有 `DraftOutcome`（无副作用）。
    Draft(DraftOutcome),
    /// 宿主预检或确认后防线的拒绝；不保证草稿仍打开（见各变体契约）。
    Refused(HandoffRefusal),
    /// `enqueue_owned` 成功返回的队列回执。
    Enqueued(OwnedBatch),
    /// 草稿已经一次性确认，但真实 sink 拒绝整批入队；不重试、不成功。
    EnqueueFailed(OwnedEnqueueError),
}

/// 宿主跟踪中的自有批次：队列票据 + 最近一次从 sink 读到的归属状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HandoffBatch {
    pub owned: OwnedBatch,
    pub state: OwnedBatchState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HandoffPhase {
    Idle,
    Choosing { round: u64 },
    Queued { ticket: OwnedTicket },
    Offered { ticket: OwnedTicket },
    Taken { ticket: OwnedTicket },
    Withdrawn { ticket: OwnedTicket },
    Expired { round: u64 },
    Closed,
}

/// 纯宿主交接模型。一次只持有一份草稿或一张自有批次票据；不拥有任何 OS/引擎资源。
#[derive(Debug)]
pub(super) struct PilotSend {
    next_round: u64,
    draft: Option<PilotSendDraft>,
    batch: Option<HandoffBatch>,
    notice: String,
}

impl Default for PilotSend {
    fn default() -> Self {
        Self::new()
    }
}

impl PilotSend {
    pub(super) fn new() -> Self {
        Self {
            next_round: 1,
            draft: None,
            batch: None,
            notice: String::new(),
        }
    }

    /// 暂存一批投递并显示 Choose。只做词法检查/生成草稿，不入队；单台设备也绝不自动确认。
    /// 活跃自有批次（Queued/Offered）或仍未关闭的草稿会拒绝新 staging，不改动旧状态。
    pub(super) fn stage<I>(
        &mut self,
        delivered: I,
        target_hint: Option<&str>,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<u64, StageError>
    where
        I: IntoIterator,
        I::Item: Into<PathBuf>,
    {
        if let Some(draft) = &self.draft {
            if draft.is_open() {
                return Err(StageError::DraftAlreadyOpen {
                    round: draft.round(),
                });
            }
        }
        if let Some(ticket) = self.pending_ticket() {
            return Err(StageError::PendingBatchActive { ticket });
        }
        let round = self.next_round;
        let draft = PilotSendDraft::stage(round, delivered, target_hint, lifecycle)
            .map_err(StageError::Rejected)?;
        self.next_round = round.saturating_add(1);
        self.draft = Some(draft);
        self.batch = None;
        self.notice = NOTICE_CHOOSING.to_owned();
        Ok(round)
    }

    /// 仍待手机取走的自有批次票据；`Taken/Withdrawn` 已离开 pending，不算活跃队列批次。
    pub(super) fn pending_ticket(&self) -> Option<OwnedTicket> {
        self.batch.as_ref().and_then(|batch| {
            matches!(
                batch.state,
                OwnedBatchState::Queued | OwnedBatchState::Offered
            )
            .then_some(batch.owned.ticket)
        })
    }

    pub(super) fn has_pending_batch(&self) -> bool {
        self.pending_ticket().is_some()
    }

    pub(super) fn batch(&self) -> Option<&HandoffBatch> {
        self.batch.as_ref()
    }

    pub(super) fn phase(&self) -> HandoffPhase {
        if let Some(batch) = &self.batch {
            let ticket = batch.owned.ticket;
            return match batch.state {
                OwnedBatchState::Queued => HandoffPhase::Queued { ticket },
                OwnedBatchState::Offered => HandoffPhase::Offered { ticket },
                OwnedBatchState::Taken => HandoffPhase::Taken { ticket },
                OwnedBatchState::Withdrawn => HandoffPhase::Withdrawn { ticket },
            };
        }
        match &self.draft {
            Some(draft) if draft.is_open() => HandoffPhase::Choosing {
                round: draft.round(),
            },
            Some(draft) if draft.is_expired() => HandoffPhase::Expired {
                round: draft.round(),
            },
            Some(_) => HandoffPhase::Closed,
            None => HandoffPhase::Idle,
        }
    }

    /// 当前唯一可向用户显示的中性状态文本。没有权威发送回执，因此永不含“已发送/成功”。
    pub(super) fn status_text(&self) -> &str {
        if let Some(batch) = &self.batch {
            return match batch.state {
                OwnedBatchState::Queued | OwnedBatchState::Offered => NOTICE_QUEUED,
                OwnedBatchState::Taken => NOTICE_TAKEN,
                OwnedBatchState::Withdrawn => NOTICE_WITHDRAWN,
            };
        }
        self.notice.as_str()
    }

    /// 只为未来选择窗刷新/取得只读 `PickerSnapshot`；不确认、不入队。
    pub(super) fn refresh_draft(
        &mut self,
        lifecycle: &LifecycleSnapshot,
    ) -> Option<PickerSnapshot> {
        let draft = self.draft.as_mut()?;
        let snapshot = draft.refresh(lifecycle);
        let expired = draft.is_expired();
        if expired {
            self.notice = NOTICE_EXPIRED.to_owned();
        }
        Some(snapshot)
    }

    /// 只读刷新宿主跟踪的队列状态（Queued → Offered → Taken 等），不把任何状态当发送结果。
    pub(super) fn refresh_batch(&mut self, sink: &mut dyn PendingSink) -> HandoffPhase {
        if let Some(batch) = &mut self.batch {
            if let Some(state) = sink.owned_state(batch.owned.ticket) {
                batch.state = state;
            }
        }
        self.phase()
    }

    /// 宿主隐藏/退出时的非确认收尾：仅丢弃尚未确认的草稿（Choosing，或已过期/已关闭的残留），
    /// 返回是否确实移除了草稿。它不产生 ConfirmedDraft、不调用 sink、不入队、不撤回、不删除文件；
    /// 已跟踪的自有批次与队列票据原样保留，后续仍可只读 `refresh_batch` 投影。
    pub(super) fn discard_unconfirmed_draft(&mut self) -> bool {
        let discardable = self
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.is_confirmed());
        if !discardable {
            return false;
        }
        self.draft = None;
        if self.batch.is_none() {
            self.notice = NOTICE_NO_DRAFT.to_owned();
        }
        true
    }

    /// 仅在队列仍为 `Queued`（从未向手机提供）时尽力撤回自有批次。
    /// Offered 会被核心拒绝且保持条目；结果只是队列事实，不是“已取消发送”回执。
    pub(super) fn withdraw_unoffered(
        &mut self,
        sink: &mut dyn PendingSink,
    ) -> Option<OwnedWithdrawal> {
        self.refresh_batch(sink);
        let ticket = self.batch.as_ref()?.owned.ticket;
        let outcome = sink.withdraw_owned(ticket);
        if let Some(batch) = &mut self.batch {
            match outcome {
                OwnedWithdrawal::Withdrawn { .. } | OwnedWithdrawal::AlreadyWithdrawn { .. } => {
                    batch.state = OwnedBatchState::Withdrawn;
                }
                OwnedWithdrawal::AlreadyOffered { .. } => {
                    batch.state = OwnedBatchState::Offered;
                }
                OwnedWithdrawal::AlreadyTaken { .. } => {
                    batch.state = OwnedBatchState::Taken;
                }
                OwnedWithdrawal::Unknown { .. } | OwnedWithdrawal::QueueUnavailable { .. } => {}
            }
        }
        Some(outcome)
    }

    /// 处理一个选择窗意图。只有单目标发送意图在草稿仍打开且轮次匹配时才做宿主预检；
    /// 预检失败不把草稿变成 Confirmed。之后交给既有草稿守卫，若确认成功才调用 sink 一次。
    pub(super) fn handle_intent(
        &mut self,
        intent: PickerIntent,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        admit: &mut dyn FnMut(&Path) -> Result<(), String>,
        sink: &mut dyn PendingSink,
    ) -> HandoffOutcome {
        self.refresh_batch(sink);
        if self.draft.is_none() {
            let reason = HandoffRefusal::NoDraft;
            self.notice = reason.message();
            return HandoffOutcome::Refused(reason);
        }
        let open_round = self
            .draft
            .as_ref()
            .filter(|draft| draft.is_open())
            .map(PilotSendDraft::round);
        let send_round = match &intent {
            PickerIntent::SendOne { round, .. } => Some(*round),
            PickerIntent::SendSelected { round, keys } if keys.len() == 1 => Some(*round),
            _ => None,
        };
        if let (Some(round), Some(send_round)) = (open_round, send_round) {
            if round == send_round {
                if let Some(ticket) = self.pending_ticket() {
                    let reason = HandoffRefusal::PendingBatchActive { ticket };
                    self.notice = reason.message();
                    return HandoffOutcome::Refused(reason);
                }
                if !control.is_idle() {
                    let reason = HandoffRefusal::ActiveTransfer {
                        receiving: control.receiving,
                        sending: control.sending,
                    };
                    self.notice = reason.message();
                    return HandoffOutcome::Refused(reason);
                }
                let mut rejected: Option<(usize, PathBuf, String)> = None;
                if let Some(draft) = &self.draft {
                    for (index, path) in draft.paths().iter().enumerate() {
                        if let Err(reason) = admit(path) {
                            rejected = Some((index, path.clone(), reason));
                            break;
                        }
                    }
                }
                if let Some((index, path, reason)) = rejected {
                    let refusal = HandoffRefusal::PathRejected {
                        index,
                        path,
                        reason,
                    };
                    self.notice = refusal.message();
                    return HandoffOutcome::Refused(refusal);
                }
            }
        }

        // 既有草稿守卫再次以点击时的 lifecycle 核对 phase/generation/完整键 Connected；
        // 这一步会一次性消费确认权，之后无论 sink 成败都不能重放同一草稿。
        let outcome = match self.draft.as_mut() {
            Some(draft) => draft.handle(intent, lifecycle),
            None => return HandoffOutcome::Refused(HandoffRefusal::NoDraft),
        };
        match outcome {
            DraftOutcome::Confirmed(confirmed) => {
                self.enqueue_confirmed(confirmed, lifecycle, control, sink)
            }
            other => {
                let text = other.message();
                if matches!(other, DraftOutcome::Expired { .. }) {
                    self.notice = NOTICE_EXPIRED.to_owned();
                } else {
                    self.notice = text;
                }
                if matches!(other, DraftOutcome::Dismissed { .. }) {
                    self.draft = None;
                }
                HandoffOutcome::Draft(other)
            }
        }
    }

    fn authorize_confirmed(
        &self,
        confirmed: &ConfirmedDraft,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
    ) -> Result<(), HandoffRefusal> {
        if let Some(ticket) = self.pending_ticket() {
            return Err(HandoffRefusal::PendingBatchActive { ticket });
        }
        if !control.is_idle() {
            return Err(HandoffRefusal::ActiveTransfer {
                receiving: control.receiving,
                sending: control.sending,
            });
        }
        if !lifecycle.is_running() {
            return Err(HandoffRefusal::LifecycleNotRunning {
                phase: lifecycle.phase,
            });
        }
        if lifecycle.generation != Some(confirmed.generation()) {
            return Err(HandoffRefusal::GenerationChanged {
                expected: confirmed.generation(),
                actual: lifecycle.generation,
            });
        }
        let key = confirmed.key();
        if !key.is_valid()
            || !matches!(
                lifecycle.sessions.get(key.as_str()),
                Some(EngineState::Connected(_))
            )
        {
            return Err(HandoffRefusal::TargetNotConnected {
                key: key.as_str().to_owned(),
            });
        }
        Ok(())
    }

    fn enqueue_confirmed(
        &mut self,
        confirmed: ConfirmedDraft,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        sink: &mut dyn PendingSink,
    ) -> HandoffOutcome {
        if let Err(reason) = self.authorize_confirmed(&confirmed, lifecycle, control) {
            self.notice = reason.message();
            self.draft = None;
            return HandoffOutcome::Refused(reason);
        }
        let (_round, _generation, paths, key) = confirmed.into_parts_with_generation();
        let target = key.as_str().to_owned();
        match sink.enqueue_owned(paths, &target) {
            Ok(batch) => {
                self.draft = None;
                self.batch = Some(HandoffBatch {
                    owned: batch.clone(),
                    state: OwnedBatchState::Queued,
                });
                self.notice = NOTICE_QUEUED.to_owned();
                HandoffOutcome::Enqueued(batch)
            }
            Err(error) => {
                self.draft = None;
                self.notice = format!("加入待发送列表失败：{}（尚未发送）", error.message());
                HandoffOutcome::EnqueueFailed(error)
            }
        }
    }
}

// `MAX_DRAFT_PATHS` is re-exported here only so future hosts can size UI bounds without
// reaching into the draft module's internals; it does not widen any guard.
pub(super) const MAX_STAGED_PATHS: usize = MAX_DRAFT_PATHS;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    use hfx_receiver::engine::EngineState;

    use super::super::lifecycle::LifecyclePhase;
    use super::super::picker::{PickerIntent, SessionKey};
    use super::super::pilot_send_draft::ConfirmRefusal;

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("C:/hfx-send-fixture/{name}"))
    }

    fn connected() -> EngineState {
        EngineState::Connected(vec!["wlan0".to_owned()])
    }

    fn one_device(generation: u64, state: EngineState) -> LifecycleSnapshot {
        let mut sessions = BTreeMap::new();
        sessions.insert("device-A".to_owned(), state);
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(generation),
            sessions,
        }
    }

    fn two_devices(generation: u64) -> LifecycleSnapshot {
        let mut sessions = BTreeMap::new();
        sessions.insert("device-A".to_owned(), connected());
        sessions.insert("device-B".to_owned(), connected());
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(generation),
            sessions,
        }
    }

    fn stopped() -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: LifecyclePhase::Stopped,
            generation: None,
            sessions: BTreeMap::new(),
        }
    }

    fn idle() -> SendControlFacts {
        SendControlFacts::default()
    }

    fn ok(_: &Path) -> Result<(), String> {
        Ok(())
    }

    fn send_one(round: u64, key: &str) -> PickerIntent {
        PickerIntent::SendOne {
            round,
            key: SessionKey::new(key),
        }
    }

    #[derive(Debug, Default)]
    struct FakeSink {
        calls: Vec<(Vec<PathBuf>, String)>,
        next_ticket: u64,
        states: HashMap<OwnedTicket, OwnedBatchState>,
        counts: HashMap<OwnedTicket, usize>,
        fail_next: Option<OwnedEnqueueError>,
        withdraw_calls: usize,
    }

    impl FakeSink {
        fn new() -> Self {
            Self {
                next_ticket: 1,
                ..Self::default()
            }
        }

        fn mark(&mut self, ticket: OwnedTicket, state: OwnedBatchState) {
            self.states.insert(ticket, state);
        }
    }

    impl PendingSink for FakeSink {
        fn enqueue_owned(
            &mut self,
            paths: Vec<PathBuf>,
            target: &str,
        ) -> Result<OwnedBatch, OwnedEnqueueError> {
            self.calls.push((paths.clone(), target.to_owned()));
            if let Some(error) = self.fail_next.take() {
                return Err(error);
            }
            let ticket = OwnedTicket(self.next_ticket);
            self.next_ticket += 1;
            self.states.insert(ticket, OwnedBatchState::Queued);
            self.counts.insert(ticket, paths.len());
            Ok(OwnedBatch {
                ticket,
                target: target.to_owned(),
                paths,
            })
        }

        fn owned_state(&mut self, ticket: OwnedTicket) -> Option<OwnedBatchState> {
            self.states.get(&ticket).copied()
        }

        fn withdraw_owned(&mut self, ticket: OwnedTicket) -> OwnedWithdrawal {
            self.withdraw_calls += 1;
            let files = self.counts.get(&ticket).copied().unwrap_or(0);
            match self.states.get(&ticket).copied() {
                Some(OwnedBatchState::Queued) => {
                    self.states.insert(ticket, OwnedBatchState::Withdrawn);
                    OwnedWithdrawal::Withdrawn { ticket, files }
                }
                Some(OwnedBatchState::Offered) => OwnedWithdrawal::AlreadyOffered { ticket, files },
                Some(OwnedBatchState::Taken) => OwnedWithdrawal::AlreadyTaken { ticket },
                Some(OwnedBatchState::Withdrawn) => OwnedWithdrawal::AlreadyWithdrawn { ticket },
                None => OwnedWithdrawal::Unknown { ticket },
            }
        }
    }

    #[test]
    fn confirmed_single_target_enqueues_exactly_once_and_never_reports_sent() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(7, connected());
        assert_eq!(host.phase(), HandoffPhase::Idle);
        assert_eq!(host.status_text(), "");

        let round = host
            .stage(vec![p("one.bin"), p("two.bin")], None, &lifecycle)
            .unwrap();
        assert_eq!(round, 1);
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        assert!(sink.calls.is_empty());

        let outcome = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        let batch = match outcome {
            HandoffOutcome::Enqueued(batch) => batch,
            other => panic!("expected one enqueue, got {other:?}"),
        };
        assert_eq!(
            sink.calls,
            vec![(vec![p("one.bin"), p("two.bin")], "device-A".to_owned())]
        );
        assert_eq!(batch.ticket, OwnedTicket(1));
        assert_eq!(batch.target, "device-A");
        assert_eq!(batch.paths, vec![p("one.bin"), p("two.bin")]);
        assert_eq!(
            host.phase(),
            HandoffPhase::Queued {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        assert!(host.status_text().contains("尚未发送"));
        assert!(!host.status_text().contains("已发送"));
        assert!(!host.status_text().contains("成功"));
        assert_eq!(host.batch().unwrap().owned, batch);

        // 同一意图重放、迟到或再次点击都不能二次入队；enqueue 调用仍恰好一次。
        let replay = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        assert_eq!(replay, HandoffOutcome::Refused(HandoffRefusal::NoDraft));
        assert_eq!(sink.calls.len(), 1);
        assert_eq!(host.status_text(), NOTICE_QUEUED);

        // 后续只是队列归属刷新：Offered 仍是“尚未发送”，Taken 也只说结果尚未确认。
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Queued {
                ticket: batch.ticket
            }
        );
        sink.mark(batch.ticket, OwnedBatchState::Offered);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Offered {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        sink.mark(batch.ticket, OwnedBatchState::Taken);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Taken {
                ticket: batch.ticket
            }
        );
        assert_eq!(
            host.phase(),
            HandoffPhase::Taken {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_TAKEN);
        assert!(host.status_text().contains("尚未确认"));
        assert!(!host.status_text().contains("已发送"));
        assert!(!host.status_text().contains("成功"));
        assert_eq!(sink.calls.len(), 1);
    }

    #[test]
    fn toggle_retry_cancel_send_cancel_and_close_never_enqueue_or_delete() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(3, connected());
        let round = host.stage(vec![p("source.bin")], None, &lifecycle).unwrap();
        let key_a = SessionKey::new("device-A");

        assert_eq!(
            host.handle_intent(
                PickerIntent::Toggle {
                    round,
                    key: key_a.clone()
                },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::ChoiceChanged {
                round,
                key: key_a.clone(),
                selected: true,
            })
        );
        assert_eq!(
            host.handle_intent(
                PickerIntent::Retry { round },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Retry { round })
        );
        assert_eq!(
            host.handle_intent(
                PickerIntent::CancelSend { round },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::NotApplicable { round })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });

        assert_eq!(
            host.handle_intent(
                PickerIntent::Cancel { round },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Dismissed { round })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(sink.withdraw_calls, 0);
        assert_eq!(host.phase(), HandoffPhase::Idle);
        assert!(host.status_text().contains("未入队"));
        assert!(!host.status_text().contains("已发送"));
        // 关闭后重放同样不入队，也不再要求 sink 撤回（从未入过队）。
        assert_eq!(
            host.handle_intent(
                PickerIntent::Cancel { round },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Refused(HandoffRefusal::NoDraft)
        );
        assert!(sink.calls.is_empty());

        let second = host.stage(vec![p("other.bin")], None, &lifecycle).unwrap();
        assert_eq!(second, round + 1);
        assert_eq!(
            host.handle_intent(
                PickerIntent::Close { round: second },
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Dismissed { round: second })
        );
        assert!(sink.calls.is_empty());
    }

    #[test]
    fn multi_target_selection_is_never_downgraded_or_partially_enqueued() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = two_devices(5);
        let round = host.stage(vec![p("multi.bin")], None, &lifecycle).unwrap();
        let a = SessionKey::new("device-A");
        let b = SessionKey::new("device-B");
        let outcome = host.handle_intent(
            PickerIntent::SendSelected {
                round,
                keys: vec![a.clone(), b],
            },
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        assert_eq!(
            outcome,
            HandoffOutcome::Draft(DraftOutcome::MultiTargetUnsupported { round, count: 2 })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        assert!(host.status_text().contains("暂不支持同时发送到多台"));

        // 多目标拒绝后草稿仍原样保留，可改成明确单目标；只入队一次给那一台。
        let outcome = host.handle_intent(
            PickerIntent::SendSelected {
                round,
                keys: vec![a],
            },
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        let batch = match outcome {
            HandoffOutcome::Enqueued(batch) => batch,
            other => panic!("expected single-target enqueue, got {other:?}"),
        };
        assert_eq!(batch.target, "device-A");
        assert_eq!(sink.calls.len(), 1);
        assert_eq!(sink.calls[0].1, "device-A");
    }

    #[test]
    fn stale_round_disconnected_stopped_and_changed_generation_never_enqueue() {
        let lifecycle = one_device(7, connected());
        let waiting = one_device(7, EngineState::Waiting("连接中".to_owned()));

        // 错误 round 原样报 StaleRound，草稿仍打开。
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let round = host.stage(vec![p("stale.bin")], None, &lifecycle).unwrap();
        assert_eq!(
            host.handle_intent(
                send_one(round + 9, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::StaleRound {
                expected: round,
                got: round + 9
            })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        // 目标不在 Connected 时既有草稿拒绝且保持打开。
        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &waiting,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Refused {
                round,
                reason: ConfirmRefusal::TargetNotConnected {
                    key: SessionKey::new("device-A"),
                },
            })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        let accepted = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        assert!(matches!(accepted, HandoffOutcome::Enqueued(_)));
        assert_eq!(sink.calls.len(), 1);

        // Running 同键 Connected 但 generation 已换代：绑定旧代的草稿永久过期，不入队。
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let round = host
            .stage(vec![p("generation.bin")], None, &lifecycle)
            .unwrap();
        let next_generation = one_device(8, connected());
        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &next_generation,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Expired {
                round,
                bound_generation: 7
            })
        );
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Expired { round });
        assert_eq!(host.status_text(), NOTICE_EXPIRED);
        assert!(host.status_text().contains("未入队"));
        // 过期不可复活：即使再拿回旧代快照也不能入队。
        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Draft(DraftOutcome::Expired {
                round,
                bound_generation: 7
            })
        );
        assert!(sink.calls.is_empty());

        // Stopped 只能得到未绑定的可见草稿；确认被拒，之后绑定真实运行代且满足条件才可入队。
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let round = host
            .stage(vec![p("stopped.bin")], None, &stopped())
            .unwrap();
        let refused = host.handle_intent(
            send_one(round, "device-A"),
            &stopped(),
            idle(),
            &mut ok,
            &mut sink,
        );
        assert!(matches!(
            refused,
            HandoffOutcome::Draft(DraftOutcome::Refused {
                round: got,
                reason: ConfirmRefusal::LifecycleNotRunning { phase: LifecyclePhase::Stopped },
            }) if got == round
        ));
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
    }

    #[test]
    fn active_receive_or_send_is_refused_before_the_one_shot_draft_is_consumed() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(4, connected());
        let round = host.stage(vec![p("busy.bin")], None, &lifecycle).unwrap();

        for facts in [
            SendControlFacts {
                receiving: true,
                sending: false,
            },
            SendControlFacts {
                receiving: false,
                sending: true,
            },
            SendControlFacts {
                receiving: true,
                sending: true,
            },
        ] {
            assert_eq!(
                host.handle_intent(
                    send_one(round, "device-A"),
                    &lifecycle,
                    facts,
                    &mut ok,
                    &mut sink
                ),
                HandoffOutcome::Refused(HandoffRefusal::ActiveTransfer {
                    receiving: facts.receiving,
                    sending: facts.sending,
                })
            );
            assert!(sink.calls.is_empty());
            assert_eq!(host.phase(), HandoffPhase::Choosing { round });
            assert!(host.status_text().contains("尚未入队"));
        }

        // 预检拒绝没有消费草稿；并发清空后同一份草稿仍可被用户显式确认一次。
        let accepted = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        assert!(matches!(accepted, HandoffOutcome::Enqueued(_)));
        assert_eq!(sink.calls.len(), 1);
        assert_eq!(host.status_text(), NOTICE_QUEUED);
    }

    #[test]
    fn rejected_source_admission_keeps_draft_open_and_never_enqueues() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(2, connected());
        let first = p("admit-one.bin");
        let second = p("admit-two.bin");
        let round = host
            .stage(vec![first.clone(), second.clone()], None, &lifecycle)
            .unwrap();
        let mut checked = Vec::new();
        let mut reject_second = |path: &Path| {
            checked.push(path.to_path_buf());
            if path == second.as_path() {
                Err("文件当前不可读".to_owned())
            } else {
                Ok(())
            }
        };
        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut reject_second,
                &mut sink,
            ),
            HandoffOutcome::Refused(HandoffRefusal::PathRejected {
                index: 1,
                path: second.clone(),
                reason: "文件当前不可读".to_owned(),
            })
        );
        assert_eq!(checked, vec![first.clone(), second.clone()]);
        assert!(sink.calls.is_empty());
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        assert!(host.status_text().contains("尚未入队"));
        assert!(!host.status_text().contains("已发送"));

        let accepted = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        );
        assert!(matches!(accepted, HandoffOutcome::Enqueued(_)));
        assert_eq!(sink.calls.len(), 1);
    }

    #[test]
    fn one_pending_batch_and_sink_failure_never_retry_or_report_success() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(11, connected());
        let first = host
            .stage(vec![p("batch-one.bin")], None, &lifecycle)
            .unwrap();
        let HandoffOutcome::Enqueued(batch) = host.handle_intent(
            send_one(first, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("first explicit confirm must enqueue");
        };
        assert_eq!(
            host.stage(vec![p("batch-two.bin")], None, &lifecycle),
            Err(StageError::PendingBatchActive {
                ticket: batch.ticket
            })
        );
        assert_eq!(sink.calls.len(), 1);
        assert_eq!(
            host.phase(),
            HandoffPhase::Queued {
                ticket: batch.ticket
            }
        );

        // 核心撤回后不再活跃，可开下一轮；旧票据保留 Withdrawn 历史但由阶段清理。
        sink.mark(batch.ticket, OwnedBatchState::Withdrawn);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Withdrawn {
                ticket: batch.ticket
            }
        );
        assert!(!host.has_pending_batch());
        let second = host
            .stage(vec![p("batch-two.bin")], None, &lifecycle)
            .unwrap();
        assert_eq!(second, first + 1);
        let HandoffOutcome::Enqueued(batch_two) = host.handle_intent(
            send_one(second, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("second explicit confirm must enqueue a new ticket");
        };
        assert_ne!(batch_two.ticket, batch.ticket);
        assert_eq!(sink.calls.len(), 2);
        sink.mark(batch_two.ticket, OwnedBatchState::Offered);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Offered {
                ticket: batch_two.ticket
            }
        );
        assert_eq!(
            host.stage(vec![p("batch-three.bin")], None, &lifecycle),
            Err(StageError::PendingBatchActive {
                ticket: batch_two.ticket
            })
        );
        // Offered 之后即使手机只是取走列表（Taken）也不再是 pending 活跃批次；
        // 但仍需宿主传入的当前 control 事实空闲，且没有权威结果可言。
        sink.mark(batch_two.ticket, OwnedBatchState::Taken);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Taken {
                ticket: batch_two.ticket
            }
        );
        assert!(!host.has_pending_batch());
        let third = host
            .stage(vec![p("batch-three.bin")], None, &lifecycle)
            .unwrap();
        assert_eq!(third, second + 1);
        let busy = SendControlFacts {
            receiving: false,
            sending: true,
        };
        assert_eq!(
            host.handle_intent(
                send_one(third, "device-A"),
                &lifecycle,
                busy,
                &mut ok,
                &mut sink
            ),
            HandoffOutcome::Refused(HandoffRefusal::ActiveTransfer {
                receiving: false,
                sending: true
            })
        );
        assert_eq!(sink.calls.len(), 2);

        // 真实 sink 拒绝：草稿已经一次性确认，不重试、不成功，只给出未发送失败提示。
        let mut failing_host = PilotSend::new();
        let mut failing_sink = FakeSink::new();
        failing_sink.fail_next = Some(OwnedEnqueueError::LegacyQueueNotEmpty { items: 1 });
        let round = failing_host
            .stage(vec![p("fail.bin")], None, &lifecycle)
            .unwrap();
        assert_eq!(
            failing_host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut failing_sink,
            ),
            HandoffOutcome::EnqueueFailed(OwnedEnqueueError::LegacyQueueNotEmpty { items: 1 })
        );
        assert_eq!(failing_sink.calls.len(), 1);
        assert_eq!(failing_host.phase(), HandoffPhase::Idle);
        assert!(failing_host.batch().is_none());
        assert!(failing_host.status_text().contains("加入待发送列表失败"));
        assert!(failing_host.status_text().contains("尚未发送"));
        assert!(!failing_host.status_text().contains("已发送"));
        assert!(!failing_host.status_text().contains("成功"));
        assert_eq!(
            failing_host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut failing_sink,
            ),
            HandoffOutcome::Refused(HandoffRefusal::NoDraft)
        );
        assert_eq!(failing_sink.calls.len(), 1);
    }

    #[test]
    fn withdraw_only_before_offer_and_only_changes_queue_status() {
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();
        let lifecycle = one_device(21, connected());
        let round = host
            .stage(vec![p("withdraw.bin")], None, &lifecycle)
            .unwrap();
        let HandoffOutcome::Enqueued(batch) = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("must enqueue before withdraw");
        };
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::Withdrawn {
                ticket: batch.ticket,
                files: 1
            })
        );
        assert_eq!(sink.withdraw_calls, 1);
        assert_eq!(
            host.phase(),
            HandoffPhase::Withdrawn {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_WITHDRAWN);
        assert!(host.status_text().contains("尚未发送"));
        assert!(!host.status_text().contains("已发送"));
        assert!(!host.status_text().contains("取消"));
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::AlreadyWithdrawn {
                ticket: batch.ticket
            })
        );
        assert_eq!(sink.withdraw_calls, 2);

        // 第二次批次一旦 Offered，真实核心拒绝撤回；宿主保持 Offered 且文本仍是待发送。
        let next = host
            .stage(vec![p("withdraw-two.bin")], None, &lifecycle)
            .unwrap();
        let HandoffOutcome::Enqueued(batch_two) = host.handle_intent(
            send_one(next, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("must enqueue second batch");
        };
        sink.mark(batch_two.ticket, OwnedBatchState::Offered);
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::AlreadyOffered {
                ticket: batch_two.ticket,
                files: 1
            })
        );
        assert_eq!(sink.withdraw_calls, 3);
        assert_eq!(
            host.phase(),
            HandoffPhase::Offered {
                ticket: batch_two.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        sink.mark(batch_two.ticket, OwnedBatchState::Taken);
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::AlreadyTaken {
                ticket: batch_two.ticket
            })
        );
        assert_eq!(sink.withdraw_calls, 4);
        assert_eq!(
            host.phase(),
            HandoffPhase::Taken {
                ticket: batch_two.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_TAKEN);
    }

    #[test]
    fn refresh_draft_is_read_only_and_reports_expiry_neutrally() {
        let lifecycle = one_device(31, connected());
        let mut host = PilotSend::new();
        let round = host.stage(vec![p("view.bin")], None, &lifecycle).unwrap();
        let shown = host.refresh_draft(&lifecycle).unwrap();
        assert_eq!(shown.round, round);
        assert_eq!(host.phase(), HandoffPhase::Choosing { round });
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        let expired = host.refresh_draft(&stopped()).unwrap();
        assert_eq!(expired.round, round);
        assert_eq!(host.phase(), HandoffPhase::Expired { round });
        assert_eq!(host.status_text(), NOTICE_EXPIRED);
        assert_eq!(MAX_STAGED_PATHS, 4096);
    }

    // ---- 以下测试不再使用 FakeSink：直接经过生产 GlobalPendingSink 操作真实进程内 pending。
    // 这些用例共享全局队列，用独立互斥量串行；每个用例前后都排空测试专用设备，避免相互污染。

    use hfx_receiver::pending;

    static REAL_PENDING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn drain_real_pending() {
        for device in ["device-A", "device-B"] {
            let _ = pending::take_for(device);
        }
        pending::clear_hold();
        if pending::is_empty() && !hfx_receiver::control::sending() {
            hfx_receiver::control::set_send_target(None);
        }
    }

    struct RealPendingGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl RealPendingGuard {
        fn acquire() -> Self {
            let lock = REAL_PENDING_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drain_real_pending();
            Self { _lock: lock }
        }
    }

    impl Drop for RealPendingGuard {
        fn drop(&mut self) {
            drain_real_pending();
        }
    }

    #[test]
    fn real_global_pending_sink_handoff_is_exact_target_isolated_and_neutral() {
        let _real = RealPendingGuard::acquire();
        let mut host = PilotSend::new();
        let mut sink = GlobalPendingSink::default();
        let lifecycle = two_devices(77);
        let first = p("real-owned-one.bin");
        let second = p("real-owned-two.bin");
        let round = host
            .stage(vec![first.clone(), second.clone()], None, &lifecycle)
            .unwrap();
        let HandoffOutcome::Enqueued(batch) = host.handle_intent(
            send_one(round, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("real GlobalPendingSink must accept a clean single-target handoff");
        };
        assert_eq!(batch.target, "device-A");
        assert_eq!(batch.paths, vec![first.clone(), second.clone()]);
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Queued)
        );
        assert_eq!(pending::totals().0, 2);
        assert_eq!(pending::totals_for("device-A").0, 2);
        assert_eq!(pending::totals_for("device-B"), (0, 0));
        assert_eq!(pending::totals_for(""), (0, 0));
        assert_eq!(pending::sole_target(), Some("device-A".to_owned()));
        assert!(!pending::needs_target());
        assert_eq!(
            host.phase(),
            HandoffPhase::Queued {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        assert!(host.status_text().contains("尚未发送"));
        assert!(!host.status_text().contains("已发送"));

        // 真实队列上的回归：owned 活跃期间，legacy 点名/未点名推送都不得插入、置 HOLD 或抢目标。
        let generation = pending::generation();
        assert!(hfx_receiver::control::send_target_is("device-A"));
        assert!(!hfx_receiver::control::send_target_is("device-B"));
        pending::push_with_target(vec![p("real-legacy-intruder-held.bin")], None);
        pending::push_with_target(
            vec![p("real-legacy-intruder-b.bin")],
            Some("device-B".to_owned()),
        );
        assert_eq!(pending::generation(), generation);
        assert_eq!(pending::totals().0, 2);
        assert_eq!(pending::sole_target(), Some("device-A".to_owned()));
        assert!(!pending::needs_target());
        assert!(hfx_receiver::control::send_target_is("device-A"));
        assert!(!hfx_receiver::control::send_target_is("device-B"));
        pending::assign_to(&["device-B".to_owned(), "device-A".to_owned()]);
        pending::assign_all("device-B");
        pending::release_targets();
        assert_eq!(pending::totals_for("device-B"), (0, 0));
        assert!(pending::snapshot_for("device-B").is_empty());
        assert!(pending::snapshot_for("").is_empty());
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Queued)
        );

        // 只有完整精确键 A 能提供、取走整批；真实核心标 Offered/Taken，不改变文案承诺。
        let shown: Vec<PathBuf> = pending::snapshot_for("device-A")
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(shown, vec![first.clone(), second.clone()]);
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Offered)
        );
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Offered {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        assert!(!host.status_text().contains("已发送"));
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::AlreadyOffered {
                ticket: batch.ticket,
                files: 2
            })
        );
        assert_eq!(pending::totals_for("device-A").0, 2);
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Offered)
        );
        assert_eq!(pending::take_for("device-B"), Vec::<PathBuf>::new());
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Offered)
        );
        assert_eq!(pending::take_for("device-A"), vec![first, second]);
        assert!(pending::is_empty());
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Taken)
        );
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Taken {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_TAKEN);
        assert!(host.status_text().contains("尚未确认"));
        assert!(!host.status_text().contains("已发送"));
        assert!(!host.status_text().contains("成功"));

        // 已结清的 T1 不再阻塞下一轮；第二轮经同一真实 sink 入队并可在 Offered 前整批撤回。
        let third = p("real-owned-three.bin");
        let next = host.stage(vec![third], None, &lifecycle).unwrap();
        assert_eq!(next, round + 1);
        let HandoffOutcome::Enqueued(batch_two) = host.handle_intent(
            send_one(next, "device-B"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("second real batch must enqueue after the first one was taken");
        };
        assert_ne!(batch_two.ticket, batch.ticket);
        assert_eq!(
            pending::owned_state(batch_two.ticket),
            Some(OwnedBatchState::Queued)
        );
        assert!(pending::snapshot_for("device-A").is_empty());
        assert_eq!(
            host.withdraw_unoffered(&mut sink),
            Some(OwnedWithdrawal::Withdrawn {
                ticket: batch_two.ticket,
                files: 1
            })
        );
        assert_eq!(
            pending::owned_state(batch_two.ticket),
            Some(OwnedBatchState::Withdrawn)
        );
        assert_eq!(
            pending::owned_state(batch.ticket),
            Some(OwnedBatchState::Taken)
        );
        assert!(pending::is_empty());
        assert!(pending::snapshot_for("device-B").is_empty());
        assert_eq!(
            host.phase(),
            HandoffPhase::Withdrawn {
                ticket: batch_two.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_WITHDRAWN);
    }

    #[test]
    fn real_global_pending_sink_enqueue_failure_leaves_legacy_queue_and_draft_consumed_once() {
        let _real = RealPendingGuard::acquire();
        let mut host = PilotSend::new();
        let mut sink = GlobalPendingSink::default();
        let lifecycle = one_device(41, connected());
        let round = host
            .stage(vec![p("real-conflict.bin")], None, &lifecycle)
            .unwrap();
        let legacy = p("real-legacy-existing.bin");
        pending::push_with_target(vec![legacy.clone()], Some("device-B".to_owned()));
        let generation = pending::generation();
        assert_eq!(pending::totals().0, 1);
        assert_eq!(pending::sole_target(), Some("device-B".to_owned()));
        assert!(!hfx_receiver::control::send_target_is("device-A"));
        assert!(hfx_receiver::control::send_target_is("device-B"));

        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::EnqueueFailed(OwnedEnqueueError::LegacyQueueNotEmpty { items: 1 })
        );
        assert_eq!(pending::generation(), generation);
        assert_eq!(pending::totals().0, 1);
        assert_eq!(pending::sole_target(), Some("device-B".to_owned()));
        assert!(!hfx_receiver::control::send_target_is("device-A"));
        assert!(hfx_receiver::control::send_target_is("device-B"));
        assert!(pending::snapshot_for("device-A").is_empty());
        let shown = pending::snapshot_for("device-B");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, legacy);
        assert_eq!(host.phase(), HandoffPhase::Idle);
        assert!(host.batch().is_none());
        assert!(host.status_text().contains("加入待发送列表失败"));
        assert!(host.status_text().contains("尚未发送"));
        assert!(!host.status_text().contains("已发送"));
        assert!(!host.status_text().contains("成功"));

        // 真实 sink 拒绝后草稿已一次性消费：重放不重试、不替换 legacy，队列保持原样。
        assert_eq!(
            host.handle_intent(
                send_one(round, "device-A"),
                &lifecycle,
                idle(),
                &mut ok,
                &mut sink,
            ),
            HandoffOutcome::Refused(HandoffRefusal::NoDraft)
        );
        assert_eq!(pending::generation(), generation);
        assert_eq!(pending::totals().0, 1);
        assert_eq!(pending::sole_target(), Some("device-B".to_owned()));
        assert!(host.status_text().contains("没有待确认的发送选择"));
    }

    #[test]
    fn discard_unconfirmed_draft_clears_only_the_draft_never_calls_sink_or_drops_an_owned_batch() {
        let lifecycle = one_device(41, connected());
        let mut host = PilotSend::new();
        let mut sink = FakeSink::new();

        // Open Choosing draft: teardown clears it without a Confirm/Cancel
        // intent and without any sink call.
        let first = host.stage(vec![p("hidden.bin")], None, &lifecycle).unwrap();
        assert_eq!(host.phase(), HandoffPhase::Choosing { round: first });
        assert!(host.discard_unconfirmed_draft());
        assert_eq!(host.phase(), HandoffPhase::Idle);
        assert_eq!(host.status_text(), NOTICE_NO_DRAFT);
        assert!(host.refresh_draft(&lifecycle).is_none());
        assert!(host.batch().is_none());
        assert!(sink.calls.is_empty());
        assert_eq!(sink.withdraw_calls, 0);
        assert!(
            !host.discard_unconfirmed_draft(),
            "second teardown is inert"
        );

        // A bound draft that already expired is residue too; cleanup must not
        // revive it or let it rebind to the still-running generation.
        let expired = host
            .stage(vec![p("expired.bin")], None, &lifecycle)
            .unwrap();
        let _ = host.refresh_draft(&stopped());
        assert_eq!(host.phase(), HandoffPhase::Expired { round: expired });
        assert!(host.discard_unconfirmed_draft());
        assert_eq!(host.phase(), HandoffPhase::Idle);
        assert!(host.refresh_draft(&lifecycle).is_none());
        assert!(sink.calls.is_empty());
        assert_eq!(sink.withdraw_calls, 0);

        // Cleanup keeps the round counter monotonic for a later fresh
        // explicit delivery; nothing staged before was enqueued.
        let next = host.stage(vec![p("fresh.bin")], None, &lifecycle).unwrap();
        assert_eq!(next, expired + 1);
        assert_eq!(sink.calls.len(), 0);

        // A real explicit confirm enqueues once; teardown afterwards must
        // keep that owned batch and its read-only ticket tracking intact.
        let HandoffOutcome::Enqueued(batch) = host.handle_intent(
            send_one(next, "device-A"),
            &lifecycle,
            idle(),
            &mut ok,
            &mut sink,
        ) else {
            panic!("explicit confirm must enqueue once");
        };
        assert_eq!(sink.calls.len(), 1);
        assert!(!host.discard_unconfirmed_draft());
        assert!(host.batch().is_some());
        assert_eq!(
            host.phase(),
            HandoffPhase::Queued {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_QUEUED);
        assert_eq!(sink.calls.len(), 1, "teardown never enqueues again");
        assert_eq!(sink.withdraw_calls, 0);
        sink.mark(batch.ticket, OwnedBatchState::Taken);
        assert_eq!(
            host.refresh_batch(&mut sink),
            HandoffPhase::Taken {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_TAKEN);
        assert!(
            !host.discard_unconfirmed_draft(),
            "a tracked batch is not a draft"
        );
        assert_eq!(
            host.phase(),
            HandoffPhase::Taken {
                ticket: batch.ticket
            }
        );
        assert_eq!(host.status_text(), NOTICE_TAKEN);
        assert_eq!(sink.calls.len(), 1);
        assert_eq!(sink.withdraw_calls, 0);
    }
}
