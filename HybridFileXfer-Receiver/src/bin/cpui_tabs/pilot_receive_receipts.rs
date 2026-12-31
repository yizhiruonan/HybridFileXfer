//! Read-only terminal-receipt projection for the CPUI receive bridge.
//!
//! This module consumes [`hfx_receiver::receive_terminal`] batches and keeps a
//! bounded, display-only view of the receipts that belong to the current engine
//! generation. It owns no engine, window, timer, worker, channel, file, network,
//! protocol, queue, progress or action state. Nothing here joins synthetic
//! progress bars to delivery evidence: only a publisher-issued
//! `Finished(Outcome::Completed)` for the exact same device and operation as an
//! accepted `Started` can ever project `ReceiptState::Finished(Completed)`.
//! Bytes on disk, percentages, stopping the engine, dropping a receipt and
//! losing the stream are never treated as success.
//!
//! Host contract (staged bridge)
//! ------------------------------
//! * Treat a generation as live only while the real lifecycle snapshot says
//!   `LifecyclePhase::Running`. Bind via [`live_generation`] (or exactly the
//!   same rule): it returns the lifecycle's actual `generation` only when
//!   `phase == Running`, and returns `None` for `Stopping` and `Stopped`.
//!   A `Stopping` snapshot may still carry a raw `Some(generation)` until its
//!   worker is joined; never pass `snapshot.generation` directly to the
//!   projection. When stop is requested or observed, `Stopping`/`Stopped`
//!   must retire it with `set_generation(None)` immediately, before ingesting
//!   any more batches for that tick. Do not wait for `Stopped` to retire.
//! * Call [`ReceiptProjection::set_generation`] with that live value whenever
//!   the lifecycle starts, changes, begins stopping or is lost, before
//!   ingesting batches for that tick. Then call
//!   `ingest(subscription.drain())` for the receive-terminal subscription
//!   explicitly injected into that particular engine generation.
//! * Call [`ReceiptProjection::frame`] with the same [`live_generation`] value
//!   to get the read-only rows for display. It is defensive as well: without a
//!   matching live generation it omits finished rows and only offers neutral
//!   uncertainty for incomplete ones. `set_generation` is still the operation
//!   that latches generation loss irreversibly.
//! * [`ReceiptProjection::dismiss`] is a local view action only. It removes one
//!   visible row (in progress, finished or neutral-uncertain) matching the
//!   exact generation, full device key and operation. It sends no
//!   acknowledgement, cancellation, deletion or other command to the engine or
//!   publisher.
//! * `InProgress`, `Uncertain` and even `Finished(Outcome::Unconfirmed)` are
//!   not delivery proof. Only `Finished(Outcome::Completed)` is an explicit
//!   publisher completion outcome; every other outcome is shown as reported.
//!
//! Receipt rules
//! -------------
//! * Device keys are nonempty and otherwise opaque: compared byte-for-byte as
//!   Rust strings; never trimmed, lower-cased, split or parsed. A receipt row
//!   contains only the existing full device key, generation, operation and
//!   state. No payload, path, peer name or other event data is kept.
//! * One channel exists per generation. `sequence` and `operation` are positive;
//!   accepted clean batches must continue the sequence exactly (`+1`, starting
//!   at 1) and a `Started` operation must be strictly greater than every earlier
//!   accepted `Started` operation in the generation.
//! * A clean batch is applied atomically. A non-contiguous, reordered, zero or
//!   wrapped sequence, an event carrying another generation, a regressing or
//!   zero `Started`, a `Finished` for a device with no receipt or for an
//!   operation beyond that device's latest start, or exceeding the bounded
//!   device table rejects the entire batch. Every visible row (in progress or
//!   finished) becomes a neutral `Uncertain` row; no outcome, prefix or partial
//!   row from the rejected batch is shown. Because rows are latest-per-device,
//!   a rejected or lossy batch may have omitted a newer start for the same
//!   device, so an earlier finish is no longer trusted as the current row's
//!   outcome; already-neutral rows keep their neutral reason.
//! * A `Finished` that does not name the device's latest still-open operation
//!   is non-authoritative and ignored: it may be a late finish for an operation
//!   superseded by a newer start, a duplicate finish, or a finish for a
//!   dismissed/neutralized operation. It never reopens, overwrites or upgrades
//!   a row. A new `Started` for the same device supersedes the old row
//!   (including an unfinished or undismissed one); only the newer operation is
//!   then visible.
//! * A different-generation batch is ignored without touching cursor, rows or
//!   integrity (an old subscription cannot poison a newer valid generation).
//!   Events arriving before any generation is bound, or while the current
//!   generation is lost, are ignored.
//!
//! Loss and recovery
//! -----------------
//! * A batch with `loss == true` is quarantined as evidence: no `Finished` in it
//!   is applied. Every visible row (in progress or finished) becomes
//!   `Uncertain(StreamLoss)`. `Started` events in that batch (current
//!   generation only, positive and strictly increasing operation, within the
//!   device bound) may only create or
//!   supersede a row as neutral `Uncertain(StreamLoss)`, so a later finish for
//!   such an operation is ignored instead of becoming an unknown-ID failure.
//!   The sequence cursor still advances over the observed current-generation
//!   events. The terminal channel allocates sequences only for enqueued events,
//!   so a refused `begin` or a dropped enqueue consumes no sequence and the next
//!   clean contiguous batch continues at that cursor.
//! * An empty clean batch is a no-op and is not stream end (the terminal
//!   channel's nonblocking drain may return one while a producer briefly holds
//!   its lock). Just drain again on a later tick.
//! * After a rejected or lossy batch, the next clean batch that continues
//!   exactly at the resynchronized cursor is evaluated normally: new operations
//!   can open and finish with their exact outcomes. A neutral `Uncertain` row
//!   is never upgraded by a later finish; it needs a new `Started` operation.
//!   Sequence exhaustion at `u64::MAX` sets the cursor to exhausted permanently;
//!   it never wraps to zero or reopens recovery.
//! * Generation numbers are strictly increasing. `set_generation(Some(g))`
//!   binds a fresh, live projection only when `g` is greater than every
//!   generation value ever bound; calling it with the same value is a no-op,
//!   and an older numeric value is ignored completely (it cannot reset rows,
//!   cursor or active state). There is no wrap recovery: once `u64::MAX` is
//!   bound no greater value exists, and a lower value is ignored; the host may
//!   drop this projection and construct a fresh instance for a genuinely new
//!   epoch after a wrap.
//! * Generation loss (`set_generation(None)`) latches: every open row becomes
//!   `Uncertain(GenerationEnded)`, previously finished rows are cleared, and
//!   late batches are ignored. That numeric generation is permanently retired:
//!   reporting the same value again does not reattach, keeps the projection
//!   inactive and accepts no new start/finish, so an old receipt can never be
//!   resurrected. Binding a strictly greater generation starts a fresh
//!   projection and clears all old rows. Already-neutral rows of a retired
//!   generation may still be dismissed locally by exact generation id.
//!
//! State bound
//! -----------
//! State consists of one cursor (`Option<u64>`), one started-operation
//! high-water mark, one highest-bound-generation value and at most
//! [`MAX_TRACKED_DEVICES`] map entries, each holding
//! one opaque device key plus its latest started operation and optional state.
//! There is no per-event, per-outcome or per-operation history. A dismissed or
//! generation-cleared entry keeps only a tombstone (`last_started`, no visible
//! state) so late duplicates stay harmless; closed tombstones are reclaimed
//! when a new device needs a slot. Exceeding the live-device bound rejects the
//! batch atomically with `Uncertain(CapacityExceeded)`. Epoch state is cleared
//! when the host binds a strictly greater generation (the highest-generation
//! value itself is retained so retired and older values stay rejected). There
//! are no globals and no platform or native-window dependencies; all behavior
//! is deterministic and testable with synthetic batches.

use std::collections::{BTreeMap, BTreeSet};

use hfx_receiver::receive_terminal::{Batch, CancelDisposition, Event, Kind, Outcome};

use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::transfer::{OpState, OperationId, TransferOp, TransferSegment, TransferSnapshot};

/// Returns the only generation a receipt host may bind for `snapshot`.
///
/// The raw `LifecycleSnapshot::generation` stays `Some(g)` while a worker is
/// stopping until it is joined. That is not a live receipt epoch. Only a
/// `Running` snapshot exposes its actual lifecycle generation here;
/// `Stopping` and `Stopped` return `None` so the projection retires
/// immediately. This helper is pure and performs no I/O or local side effects.
pub(super) fn live_generation(snapshot: &LifecycleSnapshot) -> Option<u64> {
    match snapshot.phase {
        LifecyclePhase::Running => snapshot.generation,
        LifecyclePhase::Stopping | LifecyclePhase::Stopped => None,
    }
}

/// Hard bound on distinct device keys remembered within one generation.
pub(super) const MAX_TRACKED_DEVICES: usize = 1024;

/// Why a receipt is displayed as neutral uncertainty rather than an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UncertainReason {
    /// The channel reported omitted events (capacity, contention or overflow);
    /// no outcome from a lossy batch is accepted.
    StreamLoss,
    /// The clean batch broke event ordering, generation, identity or operation
    /// rules, or carried a wrapped/exhausted sequence.
    StreamIntegrity,
    /// The engine generation ended or was lost while this receipt was open.
    GenerationEnded,
    /// Tracking a new device would exceed the bounded per-generation table.
    CapacityExceeded,
}

/// State of one currently visible receipt row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReceiptState {
    /// A publisher `Started` was observed; no authoritative finish is known.
    InProgress,
    /// Exact `Started` followed by the matching `Finished` outcome.
    Finished(Outcome),
    /// Incomplete, superseded/omitted or rejected evidence; never success.
    Uncertain(UncertainReason),
}

/// One display-only receipt row. The device key is the exact opaque key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProjectedReceipt {
    pub generation: u64,
    pub device: String,
    pub operation: u64,
    pub state: ReceiptState,
}

/// Read-only rows for the current generation, ordered by opaque device key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReceiptFrame {
    /// The generation supplied by the host when requesting this frame.
    pub generation: Option<u64>,
    pub receipts: Vec<ProjectedReceipt>,
}

#[derive(Clone, Copy, Debug)]
struct DeviceEntry {
    /// Latest started operation for this device (always positive once present).
    last_started: u64,
    /// `None` means no visible row: dismissed, or finished row cleared by
    /// generation loss. The entry remains as a tombstone while it has a slot.
    state: Option<ReceiptState>,
}

#[derive(Clone, Debug)]
struct EpochState {
    generation: u64,
    /// Expected next contiguous event sequence; `None` means permanently
    /// exhausted after `u64::MAX`, never wrapped.
    next_sequence: Option<u64>,
    /// Highest `Started` operation accepted in this generation, including
    /// rejected-by-loss neutral starts; operations are unique and increasing.
    last_started_operation: u64,
    entries: BTreeMap<String, DeviceEntry>,
}

impl EpochState {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            next_sequence: Some(1),
            last_started_operation: 0,
            entries: BTreeMap::new(),
        }
    }

    /// Rows are the latest state per device. A lossy or rejected stream may
    /// have omitted a newer start for any device, so no visible row (including
    /// a previously finished one) is trusted as the current latest outcome:
    /// every non-neutral visible row is retracted to neutral uncertainty.
    /// Rows already neutral keep their original neutral reason.
    fn neutralize_visible(&mut self, reason: UncertainReason) {
        for entry in self.entries.values_mut() {
            match entry.state {
                Some(ReceiptState::InProgress) | Some(ReceiptState::Finished(_)) => {
                    entry.state = Some(ReceiptState::Uncertain(reason));
                }
                _ => {}
            }
        }
    }

    /// Generation loss is irreversible: open rows stay visible only as neutral
    /// uncertainty, while already-finished rows are cleared (their entries
    /// remain only as tombstones against late duplicates under the same id).
    fn mark_generation_ended(&mut self) {
        for entry in self.entries.values_mut() {
            entry.state = match entry.state {
                Some(ReceiptState::InProgress) => {
                    Some(ReceiptState::Uncertain(UncertainReason::GenerationEnded))
                }
                Some(ReceiptState::Finished(_)) => None,
                other => other,
            };
        }
    }

    fn reserve_device_slot(&mut self, device: &str, max_devices: usize) -> bool {
        if self.entries.contains_key(device) {
            return true;
        }
        if self.entries.len() < max_devices {
            return true;
        }
        self.entries.retain(|_, entry| entry.state.is_some());
        self.entries.len() < max_devices
    }

    /// Move the cursor forward over observed sequences without ever moving it
    /// backwards or re-enabling an exhausted (wrapped) cursor.
    fn advance_cursor_to(&mut self, observed_max: u64) {
        let candidate = observed_max.checked_add(1);
        self.next_sequence = match (self.next_sequence, candidate) {
            (None, _) => None,
            (Some(_), None) => None,
            (Some(current), Some(candidate)) => Some(current.max(candidate)),
        };
    }

    fn reject_clean(&mut self, observed_max: Option<u64>, reason: UncertainReason) {
        self.neutralize_visible(reason);
        if let Some(max_sequence) = observed_max {
            self.advance_cursor_to(max_sequence);
        }
    }

    fn apply_clean_event(
        &mut self,
        operation: u64,
        device: String,
        kind: Kind,
        max_devices: usize,
    ) -> Result<(), UncertainReason> {
        if operation == 0 || device.is_empty() {
            return Err(UncertainReason::StreamIntegrity);
        }
        match kind {
            Kind::Started => {
                if operation <= self.last_started_operation {
                    return Err(UncertainReason::StreamIntegrity);
                }
                if !self.reserve_device_slot(&device, max_devices) {
                    return Err(UncertainReason::CapacityExceeded);
                }
                self.last_started_operation = operation;
                let entry = self.entries.entry(device).or_insert(DeviceEntry {
                    last_started: 0,
                    state: None,
                });
                entry.last_started = operation;
                // A newer start supersedes any previous row for this device,
                // whether in progress, neutral or an undismissed terminal row.
                entry.state = Some(ReceiptState::InProgress);
                Ok(())
            }
            Kind::Finished(outcome) => {
                let Some(entry) = self.entries.get_mut(&device) else {
                    return Err(UncertainReason::StreamIntegrity);
                };
                if operation > entry.last_started {
                    return Err(UncertainReason::StreamIntegrity);
                }
                // Only the exact latest still-open operation can receive an
                // outcome. Older, duplicate, dismissed and neutral rows are
                // non-authoritative here and are never reopened or upgraded.
                if operation == entry.last_started && entry.state == Some(ReceiptState::InProgress)
                {
                    entry.state = Some(ReceiptState::Finished(outcome));
                }
                Ok(())
            }
        }
    }

    /// Clean (`loss == false`) non-empty batch: validate and stage everything
    /// atomically. On any violation discard the staged prefix, neutralize all
    /// visible rows and resynchronize the cursor for the next clean batch.
    fn ingest_clean(&mut self, batch: Batch, max_devices: usize) {
        if batch.events.is_empty() {
            return;
        }
        let observed_max = batch
            .events
            .iter()
            .filter(|event| event.generation == self.generation && event.sequence > 0)
            .map(|event| event.sequence)
            .max();
        let mut staged = self.clone();
        for event in batch.events {
            let Event {
                generation,
                sequence,
                operation,
                device,
                kind,
            } = event;
            if generation != staged.generation
                || sequence == 0
                || staged.next_sequence != Some(sequence)
            {
                self.reject_clean(observed_max, UncertainReason::StreamIntegrity);
                return;
            }
            if let Err(reason) = staged.apply_clean_event(operation, device, kind, max_devices) {
                self.reject_clean(observed_max, reason);
                return;
            }
            staged.next_sequence = sequence.checked_add(1);
        }
        *self = staged;
    }

    /// Lossy batch: quarantine every outcome, neutralize every visible row
    /// (including prior finishes) and advance the cursor over observed events.
    fn ingest_lossy(&mut self, batch: Batch, max_devices: usize) {
        self.neutralize_visible(UncertainReason::StreamLoss);
        let mut observed_max = 0u64;
        for event in batch.events {
            let Event {
                generation,
                sequence,
                operation,
                device,
                kind,
            } = event;
            if generation != self.generation {
                continue;
            }
            if sequence > observed_max {
                observed_max = sequence;
            }
            if !matches!(kind, Kind::Started) {
                // No finish outcome is ever taken from a lossy batch.
                continue;
            }
            if operation == 0 || operation <= self.last_started_operation || device.is_empty() {
                continue;
            }
            if !self.reserve_device_slot(&device, max_devices) {
                continue;
            }
            self.last_started_operation = operation;
            let entry = self.entries.entry(device).or_insert(DeviceEntry {
                last_started: 0,
                state: None,
            });
            entry.last_started = operation;
            entry.state = Some(ReceiptState::Uncertain(UncertainReason::StreamLoss));
        }
        if observed_max > 0 {
            self.advance_cursor_to(observed_max);
        }
    }
}

/// Display-only projection of terminal receipt events for one engine generation.
#[derive(Clone, Debug)]
pub(super) struct ReceiptProjection {
    max_devices: usize,
    /// Last or current generation's epoch. Kept after generation loss so the
    /// loss is latched and late events cannot resurrect a receipt; replaced
    /// only when a strictly greater numeric generation is bound.
    epoch: Option<EpochState>,
    /// Whether this epoch's generation is still live. Set to `false` by
    /// `set_generation(None)` and never set back to `true` for the same value.
    active: bool,
    /// Greatest generation value ever bound, live or retired. Smaller or equal
    /// values reported later are ignored, so numeric regression and wrap fail
    /// closed instead of reactivating an old epoch.
    highest_generation: Option<u64>,
}

impl ReceiptProjection {
    pub(super) fn new() -> Self {
        Self {
            max_devices: MAX_TRACKED_DEVICES,
            epoch: None,
            active: false,
            highest_generation: None,
        }
    }

    #[cfg(test)]
    fn with_device_limit(max_devices: usize) -> Self {
        Self {
            max_devices,
            ..Self::new()
        }
    }

    /// Report the lifecycle's current engine generation, or `None` when no
    /// generation is live. Only a `Some(g)` strictly greater than every value
    /// bound before starts a fresh view and becomes active. Re-reporting the
    /// current live value is a no-op; an older value is ignored; and a value
    /// retired by `None` stays permanently inactive (it cannot reattach or
    /// accept new receipts). `None` latches generation loss for the last epoch.
    pub(super) fn set_generation(&mut self, generation: Option<u64>) {
        match generation {
            Some(generation) => {
                if let Some(highest) = self.highest_generation {
                    if generation <= highest {
                        // Same live value, retired value, or numeric regression:
                        // never reset, reactivate or accept it as a new epoch.
                        return;
                    }
                }
                self.epoch = Some(EpochState::new(generation));
                self.highest_generation = Some(generation);
                self.active = true;
            }
            None => {
                self.active = false;
                if let Some(epoch) = self.epoch.as_mut() {
                    epoch.mark_generation_ended();
                }
            }
        }
    }

    /// Consume one drained batch. Batches for another generation, or any batch
    /// while this projection has no live generation, are ignored completely.
    pub(super) fn ingest(&mut self, batch: Batch) {
        if !self.active {
            return;
        }
        let max_devices = self.max_devices;
        let Some(epoch) = self.epoch.as_mut() else {
            return;
        };
        if batch.generation != epoch.generation {
            return;
        }
        if batch.loss {
            epoch.ingest_lossy(batch, max_devices);
        } else {
            epoch.ingest_clean(batch, max_devices);
        }
    }

    /// Local view dismissal of one visible row (in progress, finished or
    /// neutral uncertain) matching the exact generation, opaque device key and
    /// operation. Requiring the generation means a click from a finished or
    /// retired window cannot dismiss the same device/operation id in a fresh
    /// epoch. Returns `false` for unknown targets, another generation and
    /// already-dismissed rows. Dismissing an in-progress row before its finish
    /// leaves a tombstone: the later finish is ignored and cannot reopen it,
    /// while a new started operation can still open normally.
    pub(super) fn dismiss(&mut self, generation: u64, device: &str, operation: u64) -> bool {
        let Some(epoch) = self.epoch.as_mut() else {
            return false;
        };
        if epoch.generation != generation {
            return false;
        }
        let Some(entry) = epoch.entries.get_mut(device) else {
            return false;
        };
        if entry.last_started != operation || entry.state.is_none() {
            return false;
        }
        entry.state = None;
        true
    }

    /// Read-only rows for display. Without a matching live generation only
    /// neutral uncertainty for incomplete receipts is offered: finished rows
    /// are omitted and `InProgress` is projected as `GenerationEnded` without
    /// mutating stored state. Call `set_generation` to latch that transition.
    pub(super) fn frame(&self, current_generation: Option<u64>) -> ReceiptFrame {
        let mut receipts = Vec::new();
        if let Some(epoch) = &self.epoch {
            match current_generation {
                Some(generation) if generation == epoch.generation => {
                    for (device, entry) in &epoch.entries {
                        let Some(state) = entry.state else {
                            continue;
                        };
                        let projected_state = if self.active {
                            state
                        } else {
                            match state {
                                ReceiptState::InProgress => {
                                    ReceiptState::Uncertain(UncertainReason::GenerationEnded)
                                }
                                ReceiptState::Uncertain(_) => state,
                                ReceiptState::Finished(_) => continue,
                            }
                        };
                        receipts.push(ProjectedReceipt {
                            generation,
                            device: device.clone(),
                            operation: entry.last_started,
                            state: projected_state,
                        });
                    }
                }
                None => {
                    for (device, entry) in &epoch.entries {
                        let Some(state) = entry.state else {
                            continue;
                        };
                        let neutral = match state {
                            ReceiptState::InProgress => {
                                ReceiptState::Uncertain(UncertainReason::GenerationEnded)
                            }
                            ReceiptState::Uncertain(_) => state,
                            ReceiptState::Finished(_) => continue,
                        };
                        receipts.push(ProjectedReceipt {
                            generation: epoch.generation,
                            device: device.clone(),
                            operation: entry.last_started,
                            state: neutral,
                        });
                    }
                }
                _ => {}
            }
        }
        ReceiptFrame {
            generation: current_generation,
            receipts,
        }
    }
}

impl Default for ReceiptProjection {
    fn default() -> Self {
        Self::new()
    }
}

/// Stable display identity for one authoritative receive receipt. It includes
/// the real generation, the complete opaque device key and the publisher's
/// operation, so it can never collide with telemetry-inferred round ids.
fn receipt_operation_id(generation: u64, device: &str, operation: u64) -> OperationId {
    OperationId::new(format!("receipt/{generation}/{operation}/{device}"))
}

fn empty_terminal_op(id: OperationId, device: &str) -> TransferOp {
    TransferOp {
        id,
        state: OpState::Uncertain,
        action_text: "接收结果未确认".to_owned(),
        percent: 0,
        detail_text: "接收结果未确认".to_owned(),
        file_name: device.to_owned(),
        eta_text: "—".to_owned(),
        remain_text: "0".to_owned(),
        speed_text: "速度: 已结束".to_owned(),
        fail_text: "接收结果未确认".to_owned(),
        chart_fill: 0.0,
        flow: 0.0,
        flow_on: false,
        segments: Vec::new(),
        curve: Vec::new(),
        guide_y: 0.0,
        rows: Vec::new(),
    }
}

/// User-facing, non-success note for an explicit cancellation. Each wording
/// sticks to what the core actually reported as the local wrap-up disposition.
fn cancelled_note(disposition: CancelDisposition) -> &'static str {
    match disposition {
        CancelDisposition::IncompleteKept => "未完成部分已保留，下次可以继续传",
        CancelDisposition::IncompleteDiscarded => "已按「不保留」收尾，未完成文件不保留",
        CancelDisposition::ArrivedFilesKept => "数据已收全后取消，收到的文件保留（未完成校验）",
        CancelDisposition::Acknowledged => "本轮已停止接收",
    }
}

/// Pure display mapping for an authoritative projected receipt.
///
/// `InProgress` returns `None`: it never terminalizes live telemetry. Only an
/// exact publisher `Finished` (or a neutralized/retired receipt) produces a
/// terminal snapshot. `Completed` is the sole state that sets `done` or 100%.
/// All other outcomes are explicitly failed, interrupted, cancelled (with only
/// the locally established disposition) or neutral uncertain.
pub(super) fn terminal_snapshot(
    receipt: &ProjectedReceipt,
    base: Option<&TransferSnapshot>,
) -> Option<TransferSnapshot> {
    #[derive(Clone, Copy)]
    enum Visual {
        Done,
        Failed,
        Interrupted,
        Unconfirmed,
        Cancelled,
    }
    let (visual, note) = match receipt.state {
        ReceiptState::InProgress => return None,
        ReceiptState::Finished(Outcome::Completed) => (Visual::Done, String::new()),
        ReceiptState::Finished(Outcome::LocalFailure) => {
            (Visual::Failed, "本机接收失败，详见日志".to_owned())
        }
        ReceiptState::Finished(Outcome::PeerRejected) => {
            (Visual::Failed, "手机报告接收或校验失败".to_owned())
        }
        ReceiptState::Finished(Outcome::Interrupted) => {
            (Visual::Interrupted, "接收已中断：未确认远端状态".to_owned())
        }
        ReceiptState::Finished(Outcome::Cancelled(disposition)) => {
            (Visual::Cancelled, cancelled_note(disposition).to_owned())
        }
        ReceiptState::Finished(Outcome::Unconfirmed) => (
            Visual::Unconfirmed,
            "接收结果未确认：没有取得可信终态".to_owned(),
        ),
        ReceiptState::Uncertain(reason) => {
            let detail = match reason {
                UncertainReason::StreamLoss => "回执事件丢失，接收结果未确认",
                UncertainReason::StreamIntegrity => "回执顺序或身份异常，接收结果未确认",
                UncertainReason::GenerationEnded => "接收引擎已停止，未确认本轮结果",
                UncertainReason::CapacityExceeded => "回执跟踪超出上限，接收结果未确认",
            };
            (Visual::Unconfirmed, detail.to_owned())
        }
    };

    let mut snapshot = base.cloned().unwrap_or_default();
    let details = base.is_some_and(|snapshot| snapshot.details);
    let screen_h = base.map_or(0, |snapshot| snapshot.screen_h);
    snapshot.ops.truncate(1);
    let id = receipt_operation_id(receipt.generation, &receipt.device, receipt.operation);
    if snapshot.ops.is_empty() {
        snapshot
            .ops
            .push(empty_terminal_op(id.clone(), &receipt.device));
    }
    let op = &mut snapshot.ops[0];
    op.id = id;
    op.state = match visual {
        Visual::Done => OpState::Done,
        Visual::Failed => OpState::Failed,
        Visual::Interrupted => OpState::Interrupted,
        Visual::Unconfirmed => OpState::Uncertain,
        Visual::Cancelled => OpState::Cancelled,
    };
    op.flow = 0.0;
    op.flow_on = false;
    op.eta_text = "—".to_owned();
    op.remain_text = "0".to_owned();
    op.speed_text = "速度: 已结束".to_owned();
    op.fail_text = note.clone();
    // A cancellation is an explicit terminal state: never leave the previous
    // "正在接收..." action title on the final row just because telemetry cached it.
    if matches!(visual, Visual::Cancelled) {
        op.action_text = "已取消接收".to_owned();
    }
    if op.action_text.trim().is_empty() || op.file_name.trim().is_empty() {
        op.action_text = match visual {
            Visual::Done => "接收完成".to_owned(),
            Visual::Failed => "接收失败".to_owned(),
            Visual::Interrupted => "接收已中断".to_owned(),
            Visual::Unconfirmed => "接收结果未确认".to_owned(),
            Visual::Cancelled => "已取消接收".to_owned(),
        };
        op.file_name = receipt.device.clone();
    }
    let (done, failed, interrupted, unconfirmed, detail) = match visual {
        Visual::Done => {
            op.percent = 100;
            op.chart_fill = 1.0;
            if op.segments.is_empty() {
                op.segments.push(TransferSegment {
                    start: 0.0,
                    span: 1.0,
                    filled: 1.0,
                });
            } else {
                for segment in &mut op.segments {
                    segment.filled = 1.0;
                }
            }
            (
                true,
                false,
                false,
                false,
                "接收完成 · 手机已确认接收结果".to_owned(),
            )
        }
        Visual::Failed => (false, true, false, false, "接收失败 · 未完成".to_owned()),
        Visual::Interrupted => (false, false, true, false, "接收已中断".to_owned()),
        Visual::Unconfirmed => (false, false, false, true, "接收结果未确认".to_owned()),
        Visual::Cancelled => (false, false, false, false, "已取消接收".to_owned()),
    };
    op.detail_text = detail.clone();
    snapshot.title_suffix = format!(" · {}", receipt.device);
    snapshot.details = details;
    snapshot.failed = failed;
    snapshot.done = done;
    snapshot.interrupted = interrupted;
    snapshot.unconfirmed = unconfirmed;
    // Cancelled is neither success, failure nor uncertainty: the host title is
    // "已取消" and the note states only what the local wrap-up actually did.
    snapshot.ended_by_cancel = matches!(visual, Visual::Cancelled);
    snapshot.sending_now = false;
    snapshot.cancelling = false;
    snapshot.summary_text = detail;
    snapshot.screen_h = screen_h;
    Some(snapshot)
}

/// Host-side owner of the single live receipt projection and its bounded
/// presentation state. It performs no I/O, never sends commands to the engine
/// and only answers whether a local window was dismissed.
#[derive(Debug, Default)]
pub(super) struct ReceiptHost {
    projection: ReceiptProjection,
    frame: ReceiptFrame,
    last_live_generation: Option<u64>,
    /// Last real telemetry snapshots, used only to decorate a terminal row
    /// after byte telemetry has cleared. Cleared on a new live generation.
    presentation_cache: BTreeMap<String, TransferSnapshot>,
    /// Locally dismissed receipt operations, keyed by exact device. While
    /// this operation is still latest they keep even raw-complete telemetry
    /// from reopening the hidden window; a newer Started clears suppression.
    suppressed: BTreeMap<String, (u64, u64)>,
}

impl ReceiptHost {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Bind using only the real Running lifecycle generation, then ingest the
    /// non-blocking batch drained by that generation in the same poll. Returns
    /// the read-only frame for tests/diagnostics; stale or stopped batches can
    /// never project `Finished(Completed)`.
    pub(super) fn apply_poll(
        &mut self,
        snapshot: &LifecycleSnapshot,
        batch: Option<Batch>,
    ) -> ReceiptFrame {
        let live = live_generation(snapshot);
        if let Some(generation) = live {
            if self.last_live_generation != Some(generation) {
                self.last_live_generation = Some(generation);
                self.presentation_cache.clear();
                self.suppressed.clear();
            }
        }
        self.projection.set_generation(live);
        if let Some(batch) = batch {
            self.projection.ingest(batch);
        }
        self.frame = self.projection.frame(live);
        self.frame.clone()
    }

    /// Latest projected rows for the bound generation (or neutral incomplete
    /// uncertainty after that generation ended).
    pub(super) fn frame(&self) -> &ReceiptFrame {
        &self.frame
    }

    /// Local dismissal of an exact visible receipt row. No cancellation, ACK
    /// or deletion is sent; the projection keeps only a tombstone so a late
    /// finish or surviving raw-complete telemetry cannot reopen this round.
    pub(super) fn dismiss_receipt(
        &mut self,
        generation: u64,
        device: &str,
        operation: u64,
    ) -> bool {
        if !self.projection.dismiss(generation, device, operation) {
            return false;
        }
        self.suppressed
            .insert(device.to_owned(), (generation, operation));
        let current = self.frame.generation;
        self.frame = self.projection.frame(current);
        true
    }

    /// A receive window was closed locally. Only its exact current panel key
    /// reaches this call; if that key has a visible receipt row, dismiss that
    /// exact (generation, full device, operation). A window for an already
    /// retired/unknown row returns false and keeps the old local hide rule.
    pub(super) fn note_window_dismissed(&mut self, device: &str, _op: &OperationId) -> bool {
        let Some(row) = self
            .frame
            .receipts
            .iter()
            .find(|receipt| receipt.device == device)
        else {
            return false;
        };
        self.dismiss_receipt(row.generation, device, row.operation)
    }

    /// Authoritative success closes its transfer window automatically.
    ///
    /// Only an exact projected `Finished(Outcome::Completed)` row for the live
    /// generation is dismissed/suppressed here; it never affects failures,
    /// cancellations or unconfirmed results (those stay visible for the user).
    /// Returns the number of completed windows auto-closed this call.
    pub(super) fn auto_close_completed(&mut self) -> usize {
        let completed: Vec<(u64, String, u64)> = self
            .frame
            .receipts
            .iter()
            .filter(|receipt| matches!(receipt.state, ReceiptState::Finished(Outcome::Completed)))
            .filter(|receipt| match self.suppressed.get(&receipt.device) {
                Some(&(generation, operation)) => {
                    generation != receipt.generation || operation != receipt.operation
                }
                None => true,
            })
            .map(|receipt| {
                (
                    receipt.generation,
                    receipt.device.clone(),
                    receipt.operation,
                )
            })
            .collect();
        let mut closed = 0;
        for (generation, device, operation) in completed {
            if self.dismiss_receipt(generation, &device, operation) {
                closed += 1;
            }
        }
        closed
    }

    /// Overlay authoritative terminal receipt rows onto this tick's live
    /// telemetry map. `InProgress` leaves telemetry untouched. A previously
    /// finished row is replaced in place when it becomes neutral uncertainty.
    /// Hidden/dismissed operations suppress stale raw-complete telemetry until
    /// a genuinely newer Started operation appears for the same exact key.
    pub(super) fn present(&mut self, active: &mut BTreeMap<String, TransferSnapshot>) {
        self.suppressed.retain(|device, (generation, operation)| {
            !self.frame.receipts.iter().any(|receipt| {
                &receipt.device == device
                    && (receipt.generation != *generation || receipt.operation > *operation)
            })
        });
        let keep: BTreeSet<String> = active
            .keys()
            .chain(self.frame.receipts.iter().map(|receipt| &receipt.device))
            .cloned()
            .collect();
        self.presentation_cache
            .retain(|device, _| keep.contains(device));
        for (device, snapshot) in active.iter() {
            self.presentation_cache
                .insert(device.clone(), snapshot.clone());
        }
        for device in self.suppressed.keys() {
            active.remove(device);
        }
        let overlay: Vec<(String, TransferSnapshot)> = self
            .frame
            .receipts
            .iter()
            .filter(|receipt| !self.suppressed.contains_key(&receipt.device))
            .filter_map(|receipt| {
                let base = active
                    .get(&receipt.device)
                    .or_else(|| self.presentation_cache.get(&receipt.device));
                terminal_snapshot(receipt, base).map(|snapshot| (receipt.device.clone(), snapshot))
            })
            .collect();
        for (device, snapshot) in overlay {
            active.insert(device, snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hfx_receiver::receive_terminal::channel;

    fn event(generation: u64, sequence: u64, operation: u64, device: &str, kind: Kind) -> Event {
        Event {
            generation,
            sequence,
            operation,
            device: device.to_owned(),
            kind,
        }
    }

    fn started(generation: u64, sequence: u64, operation: u64, device: &str) -> Event {
        event(generation, sequence, operation, device, Kind::Started)
    }

    fn finished(
        generation: u64,
        sequence: u64,
        operation: u64,
        device: &str,
        outcome: Outcome,
    ) -> Event {
        event(
            generation,
            sequence,
            operation,
            device,
            Kind::Finished(outcome),
        )
    }

    fn batch(generation: u64, loss: bool, events: Vec<Event>) -> Batch {
        Batch {
            generation,
            loss,
            events,
        }
    }

    fn live_projection(generation: u64) -> ReceiptProjection {
        let mut projection = ReceiptProjection::new();
        projection.set_generation(Some(generation));
        projection
    }

    fn row<'a>(frame: &'a ReceiptFrame, device: &str) -> Option<&'a ProjectedReceipt> {
        frame
            .receipts
            .iter()
            .find(|receipt| receipt.device.as_str() == device)
    }

    fn lifecycle_snapshot(phase: LifecyclePhase, generation: Option<u64>) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation,
            sessions: Default::default(),
        }
    }

    #[test]
    fn live_generation_requires_running_phase_and_never_uses_stopping_raw_generation() {
        const GEN: u64 = 41;
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        assert_eq!(live_generation(&running), Some(GEN));
        assert_eq!(
            live_generation(&lifecycle_snapshot(LifecyclePhase::Running, None)),
            None
        );
        for phase in [LifecyclePhase::Stopping, LifecyclePhase::Stopped] {
            let retiring = lifecycle_snapshot(phase, Some(GEN));
            assert_eq!(
                retiring.generation,
                Some(GEN),
                "the raw lifecycle snapshot still exposes its last generation"
            );
            assert_eq!(
                live_generation(&retiring),
                None,
                "{phase:?} must retire the receipt epoch immediately"
            );
        }
        assert_eq!(
            live_generation(&lifecycle_snapshot(LifecyclePhase::Stopped, None)),
            None
        );
    }

    #[test]
    fn running_real_generation_projects_a_real_completed_receipt() {
        const GEN: u64 = 29;
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 8);
        let mut projection = ReceiptProjection::new();
        let live = live_generation(&running);
        assert_eq!(live, Some(GEN));
        projection.set_generation(live);

        let receipt = publisher
            .begin("running-real-device")
            .expect("running channel accepts a real receipt");
        receipt.finish(Outcome::Completed);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, GEN);
        assert_eq!(batch.events.len(), 2);
        projection.ingest(batch);

        let frame = projection.frame(live_generation(&running));
        assert_eq!(frame.generation, Some(GEN));
        let shown = row(&frame, "running-real-device").expect("running receipt is visible");
        assert_eq!(shown.generation, GEN);
        assert_eq!(shown.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn stopping_real_generation_retires_rows_and_never_shows_queued_or_late_completion() {
        const GEN: u64 = 73;
        const QUEUED_BEFORE_STOP: &str = "already-completed-before-host-saw-stopping";
        const LATE_AFTER_STOP: &str = "completed-after-retirement";
        const SHOWN_WHILE_RUNNING: &str = "completed-while-running";
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 16);
        let mut projection = ReceiptProjection::new();
        let live = live_generation(&running);
        assert_eq!(live, Some(GEN));
        projection.set_generation(live);

        let queued_before_stop = publisher
            .begin(QUEUED_BEFORE_STOP)
            .expect("real publisher accepts queued-before-stop device");
        let late_after_stop = publisher
            .begin(LATE_AFTER_STOP)
            .expect("real publisher accepts late-after-stop device");
        let shown_completed = publisher
            .begin(SHOWN_WHILE_RUNNING)
            .expect("real publisher accepts already-running device");
        let started = subscription.drain();
        assert!(!started.loss);
        assert_eq!(started.events.len(), 3);
        projection.ingest(started);

        // While the real lifecycle is Running, an explicit completion is green-eligible.
        shown_completed.finish(Outcome::Completed);
        let shown_batch = subscription.drain();
        assert!(!shown_batch.loss);
        assert_eq!(shown_batch.events.len(), 1);
        projection.ingest(shown_batch);
        let running_frame = projection.frame(live_generation(&running));
        assert_eq!(
            row(&running_frame, SHOWN_WHILE_RUNNING)
                .expect("completed row is visible while running")
                .state,
            ReceiptState::Finished(Outcome::Completed)
        );
        assert_eq!(
            row(&running_frame, QUEUED_BEFORE_STOP)
                .expect("queued device is open while running")
                .state,
            ReceiptState::InProgress
        );
        assert_eq!(
            row(&running_frame, LATE_AFTER_STOP)
                .expect("late device is open while running")
                .state,
            ReceiptState::InProgress
        );

        // The publisher emits this explicit completion before the host observes
        // Stopping, but the host has not ingested that batch yet.
        queued_before_stop.finish(Outcome::Completed);
        // A real Stopping snapshot still has raw generation Some(GEN); only phase decides.
        assert_eq!(stopping.generation, Some(GEN));
        let retiring = live_generation(&stopping);
        assert_eq!(retiring, None);
        projection.set_generation(retiring);

        // This explicit completion is physically emitted only after retirement.
        late_after_stop.finish(Outcome::Completed);
        let late = subscription.drain();
        assert!(!late.loss);
        assert_eq!(late.events.len(), 2);
        assert!(late
            .events
            .iter()
            .all(|event| matches!(event.kind, Kind::Finished(Outcome::Completed))));
        projection.ingest(late);

        let stopped_frame = projection.frame(live_generation(&stopping));
        assert_eq!(stopped_frame.generation, None);
        assert!(
            row(&stopped_frame, SHOWN_WHILE_RUNNING).is_none(),
            "retirement clears a row that was finished while running"
        );
        assert_eq!(stopped_frame.receipts.len(), 2);
        for device in [QUEUED_BEFORE_STOP, LATE_AFTER_STOP] {
            let shown =
                row(&stopped_frame, device).expect("open row remains as neutral uncertainty");
            assert_eq!(shown.generation, GEN);
            assert_eq!(
                shown.state,
                ReceiptState::Uncertain(UncertainReason::GenerationEnded)
            );
        }
        assert!(stopped_frame
            .receipts
            .iter()
            .all(|receipt| { !matches!(receipt.state, ReceiptState::Finished(_)) }));
        // Even re-reporting the raw retired id cannot reactivate or upgrade a row.
        projection.set_generation(Some(GEN));
        let after_raw_rebind = projection.frame(Some(GEN));
        assert_eq!(after_raw_rebind.receipts.len(), 2);
        assert!(after_raw_rebind.receipts.iter().all(|receipt| {
            matches!(
                receipt.state,
                ReceiptState::Uncertain(UncertainReason::GenerationEnded)
            )
        }));
    }

    fn telemetry_base() -> TransferSnapshot {
        TransferSnapshot {
            title_suffix: " · telemetry-key".to_owned(),
            ops: vec![TransferOp {
                id: OperationId::new("telemetry-round"),
                state: OpState::Running,
                action_text: "movie.bin（10 MB）".to_owned(),
                percent: 42,
                detail_text: "4.2 MB / 10 MB · 2 MB/s".to_owned(),
                file_name: "movie.bin".to_owned(),
                eta_text: "3 秒".to_owned(),
                remain_text: "1 (5.8 MB)".to_owned(),
                speed_text: "速度: 2 MB/s".to_owned(),
                fail_text: String::new(),
                chart_fill: 0.42,
                flow: 0.2,
                flow_on: true,
                segments: vec![TransferSegment {
                    start: 0.0,
                    span: 1.0,
                    filled: 0.42,
                }],
                curve: vec![(0.0, 70.0), (420.0, 30.0)],
                guide_y: 30.0,
                rows: Vec::new(),
            }],
            screen_h: 900,
            ..TransferSnapshot::default()
        }
    }

    fn projected(
        generation: u64,
        device: &str,
        operation: u64,
        state: ReceiptState,
    ) -> ProjectedReceipt {
        ProjectedReceipt {
            generation,
            device: device.to_owned(),
            operation,
            state,
        }
    }

    #[test]
    fn terminal_snapshot_maps_only_completed_to_done_and_never_green_others() {
        const GEN: u64 = 7;
        const DEV: &str = "authoritative-device";
        let base = telemetry_base();
        let open = projected(GEN, DEV, 3, ReceiptState::InProgress);
        assert!(terminal_snapshot(&open, Some(&base)).is_none());

        let cases = [
            (
                ReceiptState::Finished(Outcome::Completed),
                OpState::Done,
                true,
                false,
                false,
                false,
                "已完成",
            ),
            (
                ReceiptState::Finished(Outcome::LocalFailure),
                OpState::Failed,
                false,
                true,
                false,
                false,
                "接收失败",
            ),
            (
                ReceiptState::Finished(Outcome::PeerRejected),
                OpState::Failed,
                false,
                true,
                false,
                false,
                "接收失败",
            ),
            (
                ReceiptState::Finished(Outcome::Interrupted),
                OpState::Interrupted,
                false,
                false,
                true,
                false,
                "已中断",
            ),
            (
                ReceiptState::Finished(Outcome::Unconfirmed),
                OpState::Uncertain,
                false,
                false,
                false,
                true,
                "结果未确认",
            ),
            (
                ReceiptState::Uncertain(UncertainReason::StreamLoss),
                OpState::Uncertain,
                false,
                false,
                false,
                true,
                "结果未确认",
            ),
            (
                ReceiptState::Uncertain(UncertainReason::StreamIntegrity),
                OpState::Uncertain,
                false,
                false,
                false,
                true,
                "结果未确认",
            ),
            (
                ReceiptState::Uncertain(UncertainReason::GenerationEnded),
                OpState::Uncertain,
                false,
                false,
                false,
                true,
                "结果未确认",
            ),
            (
                ReceiptState::Uncertain(UncertainReason::CapacityExceeded),
                OpState::Uncertain,
                false,
                false,
                false,
                true,
                "结果未确认",
            ),
        ];
        for (state, op_state, done, failed, interrupted, unconfirmed, title) in cases {
            let receipt = projected(GEN, DEV, 3, state);
            let snapshot = terminal_snapshot(&receipt, Some(&base)).expect("terminal receipt maps");
            let op = &snapshot.ops[0];
            assert_eq!(snapshot.ops.len(), 1);
            assert_eq!(op.id, receipt_operation_id(GEN, DEV, 3));
            assert_eq!(op.state, op_state, "{state:?}");
            assert_eq!(snapshot.done, done, "{state:?}");
            assert_eq!(snapshot.failed, failed, "{state:?}");
            assert_eq!(snapshot.interrupted, interrupted, "{state:?}");
            assert_eq!(snapshot.unconfirmed, unconfirmed, "{state:?}");
            assert!(!snapshot.ended_by_cancel && !snapshot.sending_now && !snapshot.cancelling);
            assert!(!op.flow_on && op.flow == 0.0);
            assert_eq!(op.action_text, "movie.bin（10 MB）");
            assert_eq!(op.file_name, "movie.bin");
            assert!(
                snapshot.title().starts_with(title),
                "{} for {state:?}",
                snapshot.title()
            );
            assert!(snapshot.title().ends_with(" · authoritative-device"));
            if done {
                assert_eq!(op.percent, 100);
                assert_eq!(op.chart_fill, 1.0);
                assert!(op.segments.iter().all(|segment| segment.filled == 1.0));
                assert!(op.fail_text.is_empty());
                assert!(op.detail_text.contains("接收完成"));
            } else {
                assert_ne!(op.state, OpState::Done, "{state:?} must never be success");
                assert_eq!(
                    op.percent, 42,
                    "non-success keeps real telemetry percent only"
                );
                assert!(
                    !op.fail_text.is_empty(),
                    "{state:?} needs a visible truthful note"
                );
                assert_ne!(op.detail_text, "接收完成 · 手机已确认接收结果");
            }
        }

        // With no telemetry base, only explicit Completed fabricates the full bar.
        let done = terminal_snapshot(
            &projected(GEN, DEV, 1, ReceiptState::Finished(Outcome::Completed)),
            None,
        )
        .unwrap();
        assert_eq!(done.ops[0].state, OpState::Done);
        assert_eq!(done.ops[0].segments[0].filled, 1.0);
        for state in [
            ReceiptState::Finished(Outcome::LocalFailure),
            ReceiptState::Finished(Outcome::PeerRejected),
            ReceiptState::Finished(Outcome::Interrupted),
            ReceiptState::Finished(Outcome::Unconfirmed),
            ReceiptState::Finished(Outcome::Cancelled(CancelDisposition::IncompleteKept)),
            ReceiptState::Finished(Outcome::Cancelled(CancelDisposition::IncompleteDiscarded)),
            ReceiptState::Finished(Outcome::Cancelled(CancelDisposition::ArrivedFilesKept)),
            ReceiptState::Finished(Outcome::Cancelled(CancelDisposition::Acknowledged)),
            ReceiptState::Uncertain(UncertainReason::StreamLoss),
            ReceiptState::Uncertain(UncertainReason::GenerationEnded),
        ] {
            let neutral = terminal_snapshot(&projected(GEN, DEV, 1, state), None).unwrap();
            assert_eq!(neutral.ops[0].percent, 0);
            assert!(neutral.ops[0].segments.is_empty());
            assert!(!neutral.done);
        }
    }

    #[test]
    fn explicit_cancelled_receipt_is_definite_non_success_and_states_only_local_disposition() {
        const GEN: u64 = 7;
        const DEV: &str = "authoritative-device";
        let base = telemetry_base();
        let cases = [
            (
                CancelDisposition::IncompleteKept,
                "未完成部分已保留，下次可以继续传",
            ),
            (
                CancelDisposition::IncompleteDiscarded,
                "已按「不保留」收尾，未完成文件不保留",
            ),
            (
                CancelDisposition::ArrivedFilesKept,
                "数据已收全后取消，收到的文件保留（未完成校验）",
            ),
            (CancelDisposition::Acknowledged, "本轮已停止接收"),
        ];
        for (disposition, note) in cases {
            let receipt = projected(
                GEN,
                DEV,
                3,
                ReceiptState::Finished(Outcome::Cancelled(disposition)),
            );
            let snapshot = terminal_snapshot(&receipt, Some(&base)).expect("cancel maps");
            let op = &snapshot.ops[0];
            assert_eq!(op.state, OpState::Cancelled, "{disposition:?}");
            assert!(snapshot.ended_by_cancel, "{disposition:?}");
            assert!(!snapshot.done && !snapshot.failed);
            assert!(!snapshot.interrupted && !snapshot.unconfirmed);
            assert!(!snapshot.sending_now && !snapshot.cancelling);
            // It stays an explicit amber cancellation row, never the old
            // "结果未确认" fallback left by an uncommitted receipt's Drop.
            assert_eq!(snapshot.title(), "已取消 · authoritative-device");
            assert_eq!(op.action_text, "已取消接收");
            assert_eq!(op.detail_text, "已取消接收");
            assert_eq!(op.fail_text, note);
            assert!(!op.fail_text.contains("未确认") && !op.fail_text.contains("结果"));
            assert_eq!(op.file_name, "movie.bin");
            assert_eq!(op.percent, 42, "only real telemetry progress is retained");
            assert_eq!(op.chart_fill, 0.42);
            assert_eq!(op.segments[0].filled, 0.42);
            assert!(!op.flow_on && op.flow == 0.0);
            assert_eq!(snapshot.notice_ops(), 1);
            assert_eq!(snapshot.failed_ops(), 0);
        }
        // Same rule from a clean channel: the carried cancellation disposition
        // is copied verbatim through Finished and reaches the host as Cancelled.
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 8);
        let mut host = ReceiptHost::new();
        let ticket = publisher.begin(DEV).expect("start");
        host.apply_poll(&running, Some(subscription.drain()));
        ticket.finish(Outcome::Cancelled(CancelDisposition::IncompleteDiscarded));
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Finished(Outcome::Cancelled(CancelDisposition::IncompleteDiscarded))
        );
        let mut active = BTreeMap::new();
        active.insert(DEV.to_owned(), base);
        host.present(&mut active);
        assert_eq!(active[DEV].ops[0].state, OpState::Cancelled);
        assert!(active[DEV].ended_by_cancel && !active[DEV].unconfirmed);
    }

    #[test]
    fn receipt_host_applies_real_running_batch_and_loss_or_stop_never_stays_green() {
        const GEN: u64 = 91;
        const DEV: &str = "real-window-device";
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 8);
        let mut host = ReceiptHost::new();
        let receipt = publisher.begin(DEV).expect("real channel accepts start");
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(frame.generation, Some(GEN));
        assert_eq!(row(&frame, DEV).unwrap().state, ReceiptState::InProgress);

        // Started alone never terminalizes or invents a window over empty telemetry.
        let mut active = BTreeMap::new();
        host.present(&mut active);
        assert!(active.is_empty());
        // With live telemetry, InProgress leaves the real running snapshot intact.
        active.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut active);
        assert_eq!(active[DEV].ops[0].state, OpState::Running);
        assert!(!active[DEV].done);

        receipt.finish(Outcome::Completed);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        let mut still_raw_complete = BTreeMap::new();
        still_raw_complete.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut still_raw_complete);
        let done = &still_raw_complete[DEV];
        assert_eq!(done.ops[0].state, OpState::Done);
        assert!(done.done && !done.failed && !done.interrupted && !done.unconfirmed);
        assert_eq!(done.ops[0].percent, 100);
        assert_eq!(done.ops[0].id, receipt_operation_id(GEN, DEV, 1));
        assert!(done.title().starts_with("已完成"));

        // Lossy evidence retracts the previous Completed row, including its green.
        let loss = Batch {
            generation: GEN,
            loss: true,
            events: vec![],
        };
        let frame = host.apply_poll(&running, Some(loss));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        let mut downgraded = BTreeMap::new();
        downgraded.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut downgraded);
        let neutral = &downgraded[DEV];
        assert_eq!(neutral.ops[0].state, OpState::Uncertain);
        assert!(neutral.unconfirmed && !neutral.done && !neutral.failed);
        assert_eq!(neutral.ops[0].id, receipt_operation_id(GEN, DEV, 1));
        assert!(neutral.title().starts_with("结果未确认"));

        // Stopping immediately retires; no neutral row can reappear as Completed.
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let frame = host.apply_poll(&stopping, None);
        assert_eq!(frame.generation, None);
        assert!(frame
            .receipts
            .iter()
            .all(|row| matches!(row.state, ReceiptState::Uncertain(_))));
        let mut after_stop = BTreeMap::new();
        host.present(&mut after_stop);
        assert_eq!(after_stop[DEV].ops[0].state, OpState::Uncertain);
        assert!(!after_stop[DEV].done);
    }

    #[test]
    fn receipt_host_dismissal_uses_exact_identity_blocks_telemetry_reopen_and_allows_only_new_op() {
        const GEN: u64 = 101;
        const DEV: &str = "dismiss-real-device";
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 8);
        let mut host = ReceiptHost::new();
        let first = publisher.begin(DEV).expect("first real operation");
        host.apply_poll(&running, Some(subscription.drain()));
        let mut warm = BTreeMap::new();
        warm.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut warm);
        first.finish(Outcome::Completed);
        host.apply_poll(&running, Some(subscription.drain()));
        let mut shown = BTreeMap::new();
        shown.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut shown);
        let first_id = shown[DEV].ops[0].id.clone();
        assert_eq!(first_id, receipt_operation_id(GEN, DEV, 1));
        assert_eq!(shown[DEV].ops[0].state, OpState::Done);

        // Wrong operation or generation never dismisses the visible receipt.
        assert!(!host.dismiss_receipt(GEN, DEV, 999));
        assert!(!host.dismiss_receipt(GEN + 1, DEV, 1));
        assert!(!host.dismiss_receipt(GEN, "another-device", 1));
        assert!(row(host.frame(), DEV).is_some());
        // Closing the actual panel names its exact key/id and tombstones operation one.
        assert!(host.note_window_dismissed(DEV, &first_id));
        assert!(row(host.frame(), DEV).is_none());
        assert!(
            !host.note_window_dismissed(DEV, &first_id),
            "already dismissed"
        );
        for _ in 0..3 {
            let mut residual_raw_complete = BTreeMap::new();
            residual_raw_complete.insert(DEV.to_owned(), telemetry_base());
            host.present(&mut residual_raw_complete);
            assert!(
                residual_raw_complete.is_empty(),
                "same raw-complete telemetry must not reopen the dismissed round"
            );
        }

        // A genuinely newer Started operation clears suppression and may open a new panel.
        let second = publisher.begin(DEV).expect("second real operation");
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        let row2 = row(&frame, DEV).expect("newer operation visible");
        assert_eq!(row2.operation, 2);
        assert_eq!(row2.state, ReceiptState::InProgress);
        let mut reopened = BTreeMap::new();
        reopened.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut reopened);
        assert_eq!(reopened[DEV].ops[0].state, OpState::Running);
        assert_ne!(reopened[DEV].ops[0].id, first_id);
        assert!(!reopened[DEV].done);

        second.finish(Outcome::LocalFailure);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Finished(Outcome::LocalFailure)
        );
        let mut failed_window = BTreeMap::new();
        host.present(&mut failed_window);
        let failed = &failed_window[DEV];
        assert_eq!(failed.ops[0].state, OpState::Failed);
        assert_eq!(failed.ops[0].id, receipt_operation_id(GEN, DEV, 2));
        assert_ne!(failed.ops[0].id, first_id);
        assert!(failed.failed && !failed.done && !failed.unconfirmed);
        assert!(failed.title().starts_with("接收失败"));
    }

    #[test]
    fn exact_started_then_finished_projects_each_outcome() {
        let outcomes = [
            Outcome::Completed,
            Outcome::LocalFailure,
            Outcome::PeerRejected,
            Outcome::Interrupted,
            Outcome::Unconfirmed,
            Outcome::Cancelled(CancelDisposition::IncompleteKept),
            Outcome::Cancelled(CancelDisposition::IncompleteDiscarded),
            Outcome::Cancelled(CancelDisposition::ArrivedFilesKept),
            Outcome::Cancelled(CancelDisposition::Acknowledged),
        ];
        let mut projection = live_projection(7);
        let mut sequence = 1u64;
        let mut operation = 1u64;
        for (index, outcome) in outcomes.into_iter().enumerate() {
            let device = format!("opaque-device-{index}");
            projection.ingest(batch(
                7,
                false,
                vec![started(7, sequence, operation, &device)],
            ));
            let frame = projection.frame(Some(7));
            assert_eq!(frame.generation, Some(7));
            assert_eq!(frame.receipts.len(), index + 1);
            let open = row(&frame, &device).expect("started receipt is visible");
            assert_eq!(open.generation, 7);
            assert_eq!(open.operation, operation);
            assert_eq!(open.state, ReceiptState::InProgress);
            sequence += 1;
            projection.ingest(batch(
                7,
                false,
                vec![finished(7, sequence, operation, &device, outcome)],
            ));
            sequence += 1;
            let frame = projection.frame(Some(7));
            let closed = row(&frame, &device).expect("finished receipt stays visible");
            assert_eq!(closed.operation, operation);
            assert_eq!(closed.state, ReceiptState::Finished(outcome));
            // A report of any outcome other than Completed is never promoted.
            if outcome != Outcome::Completed {
                assert_ne!(closed.state, ReceiptState::Finished(Outcome::Completed));
            }
            operation += 1;
        }
        assert_eq!(projection.frame(Some(7)).receipts.len(), outcomes.len());
    }

    #[test]
    fn empty_device_key_can_never_display_a_receipt() {
        for loss in [false, true] {
            let mut projection = live_projection(14);
            projection.ingest(batch(
                14,
                loss,
                vec![
                    started(14, 1, 1, ""),
                    finished(14, 2, 1, "", Outcome::Completed),
                ],
            ));
            assert!(projection.frame(Some(14)).receipts.is_empty());
            projection.ingest(batch(
                14,
                false,
                vec![
                    started(14, 3, 2, "actual-session"),
                    finished(14, 4, 2, "actual-session", Outcome::Completed),
                ],
            ));
            assert_eq!(
                row(&projection.frame(Some(14)), "actual-session")
                    .unwrap()
                    .state,
                ReceiptState::Finished(Outcome::Completed)
            );
        }
    }

    #[test]
    fn device_key_is_exact_full_and_opaque() {
        let mut projection = live_projection(3);
        let trailing_space = "ADB-SERIAL-usb:1 ";
        let plain = "ADB-SERIAL-usb:1";
        let network = "192.168.3.117:5740";
        projection.ingest(batch(
            3,
            false,
            vec![
                started(3, 1, 1, trailing_space),
                started(3, 2, 2, plain),
                started(3, 3, 3, network),
            ],
        ));
        let frame = projection.frame(Some(3));
        assert_eq!(frame.receipts.len(), 3);
        for device in [trailing_space, plain, network] {
            let receipt = row(&frame, device).expect("full key present");
            assert_eq!(receipt.device.as_str(), device);
            assert_eq!(receipt.state, ReceiptState::InProgress);
        }
        assert!(row(&frame, "ADB-SERIAL-usb:1  ").is_none());
        assert!(row(&frame, "adb-serial-usb:1").is_none());
        assert!(row(&frame, "ADB-SERIAL-usb:1").is_some_and(|r| r.operation == 2));
        projection.ingest(batch(
            3,
            false,
            vec![finished(3, 4, 2, plain, Outcome::PeerRejected)],
        ));
        let frame = projection.frame(Some(3));
        assert_eq!(
            row(&frame, plain).unwrap().state,
            ReceiptState::Finished(Outcome::PeerRejected)
        );
        assert_eq!(
            row(&frame, trailing_space).unwrap().state,
            ReceiptState::InProgress
        );
        assert_eq!(
            row(&frame, network).unwrap().state,
            ReceiptState::InProgress
        );
    }

    #[test]
    fn finished_without_started_or_for_unknown_operation_is_rejected_and_recovers() {
        let mut projection = live_projection(9);
        projection.ingest(batch(
            9,
            false,
            vec![finished(9, 1, 1, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(9));
        assert!(frame.receipts.is_empty());

        // The cursor resynchronizes over the observed sequence so a later clean
        // operation begins at sequence 2 with an operation of its own.
        projection.ingest(batch(9, false, vec![started(9, 2, 2, "dev-a")]));
        let frame = projection.frame(Some(9));
        let open = row(&frame, "dev-a").unwrap();
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, ReceiptState::InProgress);

        // Operation 3 was never started: reject the batch and neutralize open rows.
        projection.ingest(batch(
            9,
            false,
            vec![finished(9, 3, 3, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(9));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );

        // Its real late finish must not upgrade the neutralized receipt.
        projection.ingest(batch(
            9,
            false,
            vec![finished(9, 4, 2, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(9));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );

        // A fresh operation supersedes it and can be projected normally.
        projection.ingest(batch(
            9,
            false,
            vec![
                started(9, 5, 4, "dev-a"),
                finished(9, 6, 4, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(9));
        let receipt = row(&frame, "dev-a").unwrap();
        assert_eq!(receipt.operation, 4);
        assert_eq!(receipt.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn mismatched_device_or_operation_fails_closed_without_success() {
        let mut unknown_device = live_projection(4);
        unknown_device.ingest(batch(4, false, vec![started(4, 1, 1, "dev-a")]));
        unknown_device.ingest(batch(
            4,
            false,
            vec![finished(4, 2, 1, "dev-b", Outcome::Completed)],
        ));
        let frame = unknown_device.frame(Some(4));
        assert!(row(&frame, "dev-b").is_none());
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );

        // Operation 2 was started for dev-b, not for dev-a: the whole batch is
        // rejected and every open receipt becomes neutral uncertainty.
        let mut crossed = live_projection(4);
        crossed.ingest(batch(
            4,
            false,
            vec![started(4, 1, 1, "dev-a"), started(4, 2, 2, "dev-b")],
        ));
        crossed.ingest(batch(
            4,
            false,
            vec![finished(4, 3, 2, "dev-a", Outcome::Completed)],
        ));
        let frame = crossed.frame(Some(4));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));

        crossed.ingest(batch(
            4,
            false,
            vec![
                started(4, 4, 3, "dev-a"),
                finished(4, 5, 3, "dev-a", Outcome::LocalFailure),
                started(4, 6, 4, "dev-b"),
                finished(4, 7, 4, "dev-b", Outcome::Completed),
            ],
        ));
        let frame = crossed.frame(Some(4));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::LocalFailure)
        );
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
    }

    #[test]
    fn sequence_gap_or_reorder_rejects_batch_atomically_and_new_operations_recover() {
        let mut projection = live_projection(5);
        projection.ingest(batch(5, false, vec![started(5, 1, 1, "dev-a")]));
        // Sequence 2 was skipped: the finish is not accepted.
        projection.ingest(batch(
            5,
            false,
            vec![finished(5, 3, 1, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(5));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        // The cursor moved past the observed sequence 3; sequence 4 is contiguous.
        projection.ingest(batch(
            5,
            false,
            vec![
                started(5, 4, 2, "dev-a"),
                finished(5, 5, 2, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(5));
        let receipt = row(&frame, "dev-a").unwrap();
        assert_eq!(receipt.operation, 2);
        assert_eq!(receipt.state, ReceiptState::Finished(Outcome::Completed));

        // An internal gap rejects the batch atomically: no started prefix leaks.
        let mut internal = live_projection(5);
        internal.ingest(batch(
            5,
            false,
            vec![
                started(5, 1, 1, "dev-a"),
                finished(5, 3, 1, "dev-a", Outcome::Completed),
            ],
        ));
        assert!(internal.frame(Some(5)).receipts.is_empty());
        internal.ingest(batch(5, false, vec![started(5, 4, 2, "dev-a")]));
        assert_eq!(
            row(&internal.frame(Some(5)), "dev-a").unwrap().state,
            ReceiptState::InProgress
        );
        // Reordered sequences inside one batch are rejected as a whole.
        internal.ingest(batch(
            5,
            false,
            vec![
                started(5, 6, 3, "dev-a"),
                finished(5, 5, 3, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = internal.frame(Some(5));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        // Cursor is after the highest observed sequence 6, so 7/8 recover.
        internal.ingest(batch(
            5,
            false,
            vec![
                started(5, 7, 4, "dev-a"),
                finished(5, 8, 4, "dev-a", Outcome::Interrupted),
            ],
        ));
        let frame = internal.frame(Some(5));
        let receipt = row(&frame, "dev-a").unwrap();
        assert_eq!(receipt.operation, 4);
        assert_eq!(receipt.state, ReceiptState::Finished(Outcome::Interrupted));

        // Zero sequence and zero operation are never accepted.
        let mut zero = live_projection(6);
        zero.ingest(batch(6, false, vec![started(6, 0, 1, "dev-z")]));
        assert!(zero.frame(Some(6)).receipts.is_empty());
        zero.ingest(batch(6, false, vec![started(6, 1, 1, "dev-z")]));
        assert_eq!(
            row(&zero.frame(Some(6)), "dev-z").unwrap().state,
            ReceiptState::InProgress
        );
        zero.ingest(batch(
            6,
            false,
            vec![finished(6, 2, 0, "dev-z", Outcome::Completed)],
        ));
        let frame = zero.frame(Some(6));
        assert_eq!(
            row(&frame, "dev-z").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
    }

    #[test]
    fn exhausted_sequence_counter_never_wraps_into_success() {
        let mut projection = live_projection(11);
        // A lossy observation at the largest sequence consumes the counter.
        projection.ingest(batch(11, true, vec![started(11, u64::MAX, 1, "dev-a")]));
        let frame = projection.frame(Some(11));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        // Neither the same value nor a wrapped/small sequence can continue.
        projection.ingest(batch(
            11,
            false,
            vec![finished(11, u64::MAX, 1, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(11));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        projection.ingest(batch(11, false, vec![started(11, 1, 2, "dev-b")]));
        let frame = projection.frame(Some(11));
        assert!(row(&frame, "dev-b").is_none());
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        // The exhausted cursor stayed exhausted; a later low sequence also fails.
        projection.ingest(batch(11, false, vec![started(11, 2, 3, "dev-b")]));
        assert!(row(&projection.frame(Some(11)), "dev-b").is_none());
    }

    #[test]
    fn lossy_batch_is_quarantined_and_a_clean_followup_recovers() {
        let mut projection = live_projection(12);
        projection.ingest(batch(12, false, vec![started(12, 1, 1, "dev-a")]));
        // Contiguous, complete-looking pairs in a lossy batch are still not evidence.
        projection.ingest(batch(
            12,
            true,
            vec![
                finished(12, 2, 1, "dev-a", Outcome::Completed),
                started(12, 3, 2, "dev-b"),
                finished(12, 4, 2, "dev-b", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(12));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        let dev_b = row(&frame, "dev-b").unwrap();
        assert_eq!(dev_b.operation, 2);
        assert_eq!(
            dev_b.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));

        // The cursor advanced past sequence 4 to 5. A later clean finish for
        // the neutralized operation is non-authoritative and cannot upgrade it.
        projection.ingest(batch(
            12,
            false,
            vec![finished(12, 5, 2, "dev-b", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(12));
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );

        // A new operation supersedes it, then opens and completes normally.
        projection.ingest(batch(
            12,
            false,
            vec![
                started(12, 6, 3, "dev-b"),
                finished(12, 7, 3, "dev-b", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(12));
        let receipt = row(&frame, "dev-b").unwrap();
        assert_eq!(receipt.operation, 3);
        assert_eq!(receipt.state, ReceiptState::Finished(Outcome::Completed));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
    }

    #[test]
    fn empty_lossy_batch_keeps_the_cursor_and_next_clean_batch_recovers() {
        let mut projection = live_projection(12);
        projection.ingest(batch(12, false, vec![started(12, 1, 1, "dev-x")]));
        projection.ingest(batch(12, true, vec![]));
        let frame = projection.frame(Some(12));
        assert_eq!(
            row(&frame, "dev-x").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        // Refused attempts consumed no sequence: the clean batch still starts at 2.
        projection.ingest(batch(
            12,
            false,
            vec![
                started(12, 2, 2, "dev-x"),
                finished(12, 3, 2, "dev-x", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(12));
        let receipt = row(&frame, "dev-x").unwrap();
        assert_eq!(receipt.operation, 2);
        assert_eq!(receipt.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn new_started_operation_supersedes_old_pending_for_same_device() {
        let mut projection = live_projection(13);
        projection.ingest(batch(13, false, vec![started(13, 1, 1, "dev-a")]));
        projection.ingest(batch(13, false, vec![started(13, 2, 2, "dev-a")]));
        let frame = projection.frame(Some(13));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::InProgress);

        // The superseded operation finishing late never completes or replaces it.
        projection.ingest(batch(
            13,
            false,
            vec![finished(13, 3, 1, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(13));
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::InProgress);

        projection.ingest(batch(
            13,
            false,
            vec![finished(13, 4, 2, "dev-a", Outcome::PeerRejected)],
        ));
        // Even after the newer operation finishes, the old finish stays stale.
        projection.ingest(batch(
            13,
            false,
            vec![finished(13, 5, 1, "dev-a", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(13));
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::PeerRejected));

        // A newer start also supersedes an undismissed finished row.
        let mut fresh = live_projection(13);
        fresh.ingest(batch(
            13,
            false,
            vec![
                started(13, 1, 1, "dev-a"),
                finished(13, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        fresh.ingest(batch(13, false, vec![started(13, 3, 2, "dev-a")]));
        let frame = fresh.frame(Some(13));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::InProgress);
    }

    #[test]
    fn dismissed_fast_completion_is_not_reopened_and_a_new_operation_opens() {
        let mut projection = live_projection(21);
        // Fast completion: both events arrive together before any redraw.
        projection.ingest(batch(
            21,
            false,
            vec![
                started(21, 1, 1, "dev-a"),
                finished(21, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(21));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        assert!(projection.dismiss(21, "dev-a", 1));
        assert!(projection.frame(Some(21)).receipts.is_empty());
        assert!(!projection.dismiss(21, "dev-a", 1));
        assert!(!projection.dismiss(20, "dev-a", 1));

        // Duplicate old finishes and redraws never bring the dismissed op back.
        projection.ingest(batch(
            21,
            false,
            vec![finished(21, 3, 1, "dev-a", Outcome::Completed)],
        ));
        assert!(projection.frame(Some(21)).receipts.is_empty());
        assert!(projection.frame(Some(21)).receipts.is_empty());

        // Even in the same clean batch as a new operation, the stale old finish
        // is ignored and only the new operation is shown and completed.
        projection.ingest(batch(
            21,
            false,
            vec![
                started(21, 4, 2, "dev-a"),
                finished(21, 5, 1, "dev-a", Outcome::Completed),
                finished(21, 6, 2, "dev-a", Outcome::LocalFailure),
            ],
        ));
        let frame = projection.frame(Some(21));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::LocalFailure));

        // Dismiss the new one and open a third distinct operation.
        assert!(projection.dismiss(21, "dev-a", 2));
        projection.ingest(batch(21, false, vec![started(21, 7, 3, "dev-a")]));
        let frame = projection.frame(Some(21));
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 3);
        assert_eq!(current.state, ReceiptState::InProgress);

        // Closing an InProgress row is a local dismissal: its later finish must
        // not reopen it, while a subsequent new operation can still open.
        assert!(projection.dismiss(21, "dev-a", 3));
        assert!(projection.frame(Some(21)).receipts.is_empty());
        assert!(!projection.dismiss(21, "dev-a", 3));
        projection.ingest(batch(
            21,
            false,
            vec![finished(21, 8, 3, "dev-a", Outcome::Completed)],
        ));
        assert!(projection.frame(Some(21)).receipts.is_empty());
        projection.ingest(batch(21, false, vec![started(21, 9, 4, "dev-a")]));
        let frame = projection.frame(Some(21));
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 4);
        assert_eq!(current.state, ReceiptState::InProgress);
        assert!(!projection.dismiss(21, "dev-b", 1));
        assert!(!projection.dismiss(21, "dev-a", 3));

        // Replaying the old Started id is rejected and cannot reopen the tombstone.
        let mut replay = live_projection(22);
        replay.ingest(batch(
            22,
            false,
            vec![
                started(22, 1, 1, "dev-z"),
                finished(22, 2, 1, "dev-z", Outcome::Completed),
            ],
        ));
        assert!(replay.dismiss(22, "dev-z", 1));
        replay.ingest(batch(22, false, vec![started(22, 3, 1, "dev-z")]));
        assert!(replay.frame(Some(22)).receipts.is_empty());
        replay.ingest(batch(
            22,
            false,
            vec![
                started(22, 4, 2, "dev-z"),
                finished(22, 5, 2, "dev-z", Outcome::Completed),
            ],
        ));
        let frame = replay.frame(Some(22));
        let current = row(&frame, "dev-z").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn stale_or_foreign_generations_are_ignored_without_poisoning_current_state() {
        let mut projection = ReceiptProjection::new();
        // Nothing is projected before the host binds a live generation.
        projection.ingest(batch(
            1,
            false,
            vec![
                started(1, 1, 1, "dev-a"),
                finished(1, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        assert!(projection.frame(Some(1)).receipts.is_empty());
        assert!(projection.frame(None).receipts.is_empty());

        projection.set_generation(Some(2));
        projection.ingest(batch(
            2,
            false,
            vec![
                started(2, 1, 1, "dev-a"),
                finished(2, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        // Late old-generation batches, even lossy or with bogus ids, are ignored.
        projection.ingest(batch(1, true, vec![started(1, 777, 1, "dev-a")]));
        projection.ingest(batch(
            1,
            false,
            vec![finished(1, 778, 1, "dev-a", Outcome::PeerRejected)],
        ));
        let frame = projection.frame(Some(2));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 1);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::Completed));
        // A batch from an unbound future generation is ignored just as well.
        projection.ingest(batch(3, false, vec![started(3, 1, 1, "dev-a")]));
        assert_eq!(
            row(&projection.frame(Some(2)), "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );

        // A current-generation batch containing an event from another generation
        // is rejected atomically: both the newly open receipt and the earlier
        // finish become neutral (latest-per-device rows are no longer trusted).
        projection.ingest(batch(2, false, vec![started(2, 3, 2, "dev-b")]));
        assert_eq!(
            row(&projection.frame(Some(2)), "dev-b").unwrap().state,
            ReceiptState::InProgress
        );
        projection.ingest(batch(
            2,
            false,
            vec![
                finished(2, 4, 2, "dev-b", Outcome::Completed),
                started(1, 5, 3, "dev-c"),
            ],
        ));
        let frame = projection.frame(Some(2));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamIntegrity)
        );
        assert!(row(&frame, "dev-c").is_none());
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));

        // The cursor resynchronized over the current-generation sequence 4, so
        // the next clean contiguous batch opens and completes a new operation.
        projection.ingest(batch(
            2,
            false,
            vec![
                started(2, 5, 4, "dev-b"),
                finished(2, 6, 4, "dev-b", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(2));
        let current = row(&frame, "dev-b").unwrap();
        assert_eq!(current.operation, 4);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::Completed));

        // Binding a different generation clears every old row and starts at 1.
        projection.set_generation(Some(4));
        assert!(projection.frame(Some(4)).receipts.is_empty());
        assert!(projection.frame(Some(2)).receipts.is_empty());
        projection.ingest(batch(2, false, vec![started(2, 7, 5, "dev-b")]));
        assert!(projection.frame(Some(4)).receipts.is_empty());
        projection.ingest(batch(
            4,
            false,
            vec![
                started(4, 1, 1, "dev-b"),
                finished(4, 2, 1, "dev-b", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(4));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-b").unwrap();
        assert_eq!(current.generation, 4);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn generation_loss_neutralizes_incomplete_receipts_and_never_reopens_old() {
        let mut projection = live_projection(30);
        projection.ingest(batch(
            30,
            false,
            vec![
                started(30, 1, 1, "dev-open"),
                started(30, 2, 2, "dev-done"),
                finished(30, 3, 2, "dev-done", Outcome::Completed),
                started(30, 4, 3, "dev-open-two"),
            ],
        ));
        // Pure read with no current generation: only neutral uncertainty for
        // incomplete rows, never the finished row and never a Completed outcome.
        let frame = projection.frame(None);
        assert_eq!(frame.generation, None);
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-done").is_none());
        let open = row(&frame, "dev-open").unwrap();
        assert_eq!(open.generation, 30);
        assert_eq!(open.operation, 1);
        assert_eq!(
            open.state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert_eq!(
            row(&frame, "dev-open-two").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert!(projection.frame(Some(31)).receipts.is_empty());

        // Host now reports that the generation is lost: the transition latches.
        projection.set_generation(None);
        let frame = projection.frame(None);
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-done").is_none());
        for device in ["dev-open", "dev-open-two"] {
            assert_eq!(
                row(&frame, device).unwrap().state,
                ReceiptState::Uncertain(UncertainReason::GenerationEnded)
            );
        }
        // Even asking with the old numeric generation only exposes neutral rows.
        let frame = projection.frame(Some(30));
        assert_eq!(frame.receipts.len(), 2);
        assert!(frame
            .receipts
            .iter()
            .all(|receipt| matches!(receipt.state, ReceiptState::Uncertain(_))));

        // Late old-generation batches while dead are ignored.
        projection.ingest(batch(
            30,
            false,
            vec![finished(30, 5, 1, "dev-open", Outcome::Completed)],
        ));
        assert_eq!(
            row(&projection.frame(None), "dev-open").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );

        // Re-reporting the same numeric generation after loss is permanently
        // retired: it neither reattaches nor accepts new starts and finishes.
        projection.set_generation(Some(30));
        let frame = projection.frame(Some(30));
        assert_eq!(frame.receipts.len(), 2);
        assert!(frame
            .receipts
            .iter()
            .all(|receipt| matches!(receipt.state, ReceiptState::Uncertain(_))));
        assert_eq!(
            row(&frame, "dev-open").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert_eq!(
            row(&frame, "dev-open-two").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert!(row(&frame, "dev-done").is_none());
        projection.ingest(batch(
            30,
            false,
            vec![
                finished(30, 5, 1, "dev-open", Outcome::Completed),
                started(30, 6, 4, "dev-open"),
                finished(30, 7, 4, "dev-open", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(30));
        assert_eq!(frame.receipts.len(), 2);
        assert!(frame
            .receipts
            .iter()
            .all(|receipt| matches!(receipt.state, ReceiptState::Uncertain(_))));
        let still_neutral = row(&frame, "dev-open").unwrap();
        assert_eq!(still_neutral.operation, 1);
        assert_eq!(
            still_neutral.state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert!(row(&frame, "dev-done").is_none());

        // Neutral rows of the retired generation can still be closed locally
        // by exact generation id; a wrong generation cannot dismiss them.
        assert!(!projection.dismiss(31, "dev-open-two", 3));
        assert!(projection.dismiss(30, "dev-open-two", 3));
        let frame = projection.frame(Some(30));
        assert_eq!(frame.receipts.len(), 1);
        assert!(row(&frame, "dev-open-two").is_none());

        // Binding a genuinely newer generation clears all old rows, neutral ones too.
        projection.set_generation(Some(31));
        assert!(projection.frame(Some(31)).receipts.is_empty());
        projection.ingest(batch(31, false, vec![started(31, 1, 1, "dev-open")]));
        let frame = projection.frame(Some(31));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-open").unwrap();
        assert_eq!(current.generation, 31);
        assert_eq!(current.operation, 1);
        assert_eq!(current.state, ReceiptState::InProgress);
    }

    #[test]
    fn tracked_device_state_is_bounded_and_overflow_fails_closed_then_recovers() {
        let mut projection = ReceiptProjection::with_device_limit(2);
        projection.set_generation(Some(40));
        projection.ingest(batch(
            40,
            false,
            vec![started(40, 1, 1, "dev-a"), started(40, 2, 2, "dev-b")],
        ));
        assert_eq!(projection.frame(Some(40)).receipts.len(), 2);

        // A third distinct device exceeds the bound: reject atomically and
        // neutralize existing open rows; no partial third row is tracked.
        projection.ingest(batch(40, false, vec![started(40, 3, 3, "dev-c")]));
        let frame = projection.frame(Some(40));
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-c").is_none());
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::CapacityExceeded)
        );
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::CapacityExceeded)
        );

        // Dismissing a neutral row makes its closed tombstone reclaimable.
        assert!(projection.dismiss(40, "dev-a", 1));
        projection.ingest(batch(40, false, vec![started(40, 4, 4, "dev-c")]));
        let frame = projection.frame(Some(40));
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-a").is_none());
        let dev_c = row(&frame, "dev-c").unwrap();
        assert_eq!(dev_c.operation, 4);
        assert_eq!(dev_c.state, ReceiptState::InProgress);
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::CapacityExceeded)
        );

        // An already tracked device can still supersede its own row at the cap.
        projection.ingest(batch(40, false, vec![started(40, 5, 5, "dev-b")]));
        let frame = projection.frame(Some(40));
        assert_eq!(frame.receipts.len(), 2);
        let dev_b = row(&frame, "dev-b").unwrap();
        assert_eq!(dev_b.operation, 5);
        assert_eq!(dev_b.state, ReceiptState::InProgress);
        assert_eq!(
            row(&frame, "dev-c").unwrap().state,
            ReceiptState::InProgress
        );
    }

    #[test]
    fn real_publisher_batches_flow_through_projection_and_local_dismissal() {
        let (publisher, mut subscription) = channel(55, 16);
        let mut projection = ReceiptProjection::new();
        projection.set_generation(Some(55));

        let first = publisher.begin("usb:ADB123456:1").expect("queue has room");
        let second = publisher
            .begin("192.168.3.117:5740")
            .expect("queue has room");
        first.finish(Outcome::Completed);
        second.finish(Outcome::PeerRejected);
        let drained = subscription.drain();
        assert_eq!(drained.generation, 55);
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 4);
        projection.ingest(drained);

        let frame = projection.frame(Some(55));
        assert_eq!(frame.receipts.len(), 2);
        let first_row = row(&frame, "usb:ADB123456:1").unwrap();
        assert_eq!(first_row.operation, 1);
        assert_eq!(first_row.state, ReceiptState::Finished(Outcome::Completed));
        let second_row = row(&frame, "192.168.3.117:5740").unwrap();
        assert_eq!(second_row.operation, 2);
        assert_eq!(
            second_row.state,
            ReceiptState::Finished(Outcome::PeerRejected)
        );

        // Dismiss a fast completion and ensure redraws do not reopen it.
        assert!(projection.dismiss(55, "usb:ADB123456:1", 1));
        let third = publisher.begin("usb:ADB123456:1").expect("queue has room");
        third.finish(Outcome::LocalFailure);
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(55));
        let reopened = row(&frame, "usb:ADB123456:1").unwrap();
        assert_eq!(reopened.operation, 3);
        assert_eq!(
            reopened.state,
            ReceiptState::Finished(Outcome::LocalFailure)
        );
        assert!(projection.dismiss(55, "usb:ADB123456:1", 3));
        for _ in 0..2 {
            let frame = projection.frame(Some(55));
            assert_eq!(frame.receipts.len(), 1);
            assert!(row(&frame, "usb:ADB123456:1").is_none());
            assert_eq!(
                row(&frame, "192.168.3.117:5740").unwrap().state,
                ReceiptState::Finished(Outcome::PeerRejected)
            );
        }

        // A subsequent new operation on the same key opens normally.
        let fourth = publisher.begin("usb:ADB123456:1").expect("queue has room");
        fourth.finish(Outcome::Completed);
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(55));
        let next = row(&frame, "usb:ADB123456:1").unwrap();
        assert_eq!(next.operation, 4);
        assert_eq!(next.state, ReceiptState::Finished(Outcome::Completed));

        // Dropping a real unfinished receipt reports Unconfirmed, never Completed.
        let abandoned = publisher.begin("usb:ADB123456:1").expect("queue has room");
        drop(abandoned);
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(55));
        let dropped = row(&frame, "usb:ADB123456:1").unwrap();
        assert_eq!(dropped.operation, 5);
        assert_eq!(dropped.state, ReceiptState::Finished(Outcome::Unconfirmed));
        assert_ne!(dropped.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn real_contention_loss_is_never_projected_as_completion_and_recovers() {
        // Capacity one: Started fits, its Finished is dropped and reported as loss.
        let (publisher, mut subscription) = channel(77, 1);
        let mut projection = live_projection(77);
        let receipt = publisher
            .begin("dev-slow")
            .expect("empty queue accepts Started");
        receipt.finish(Outcome::Completed);
        let drained = subscription.drain();
        assert_eq!(drained.events.len(), 1);
        assert!(drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let lost = row(&frame, "dev-slow").unwrap();
        assert_eq!(lost.operation, 1);
        assert_eq!(
            lost.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        assert!(!matches!(lost.state, ReceiptState::Finished(_)));

        // The next operation is drained while open, then finished in a clean batch.
        let second = publisher.begin("dev-slow").expect("queue drained");
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let open = row(&frame, "dev-slow").unwrap();
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, ReceiptState::InProgress);
        second.finish(Outcome::PeerRejected);
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let finished = row(&frame, "dev-slow").unwrap();
        assert_eq!(finished.operation, 2);
        assert_eq!(
            finished.state,
            ReceiptState::Finished(Outcome::PeerRejected)
        );

        // A lost start for the same device makes the earlier finished row stale
        // as the latest-device row. The real channel reports that loss: prior
        // finished rows must be neutralized, not left displayed as current.
        let third = publisher.begin("dev-slow").expect("queue drained");
        // Capacity one is now full: this real refused begin sets loss.
        assert!(publisher.begin("dev-slow").is_none());
        let drained = subscription.drain();
        assert!(drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert_eq!(drained.events[0].kind, Kind::Started);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));
        let retracted = row(&frame, "dev-slow").unwrap();
        assert_eq!(retracted.operation, 3);
        assert_eq!(
            retracted.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );

        // Even the real later Completed for that loss-quarantined operation is
        // ignored: a neutral receipt never upgrades. A fresh operation recovers.
        third.finish(Outcome::Completed);
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert_eq!(drained.events[0].kind, Kind::Finished(Outcome::Completed));
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let still_neutral = row(&frame, "dev-slow").unwrap();
        assert_eq!(still_neutral.operation, 3);
        assert_eq!(
            still_neutral.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );

        let fourth = publisher.begin("dev-slow").expect("queue drained");
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let opened = row(&frame, "dev-slow").unwrap();
        assert_eq!(opened.operation, 4);
        assert_eq!(opened.state, ReceiptState::InProgress);
        fourth.finish(Outcome::Completed);
        let drained = subscription.drain();
        assert!(!drained.loss);
        projection.ingest(drained);
        let frame = projection.frame(Some(77));
        let recovered = row(&frame, "dev-slow").unwrap();
        assert_eq!(recovered.operation, 4);
        assert_eq!(recovered.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn loss_neutralizes_visible_finished_rows_because_rows_are_latest_per_device() {
        let mut projection = live_projection(14);
        projection.ingest(batch(
            14,
            false,
            vec![
                started(14, 1, 1, "dev-a"),
                finished(14, 2, 1, "dev-a", Outcome::Completed),
                started(14, 3, 2, "dev-b"),
                finished(14, 4, 2, "dev-b", Outcome::PeerRejected),
            ],
        ));
        let frame = projection.frame(Some(14));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Finished(Outcome::PeerRejected)
        );

        // The lossy batch mentions a new start only for dev-a, but a lost
        // start could have belonged to any device: every visible finish is
        // retracted to neutral uncertainty, including dev-b's.
        projection.ingest(batch(14, true, vec![started(14, 5, 3, "dev-a")]));
        let frame = projection.frame(Some(14));
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));
        let dev_a = row(&frame, "dev-a").unwrap();
        assert_eq!(dev_a.operation, 3);
        assert_eq!(
            dev_a.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
        let dev_b = row(&frame, "dev-b").unwrap();
        assert_eq!(dev_b.operation, 2);
        assert_eq!(
            dev_b.state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );

        // A clean later finish for the retracted dev-b operation is ignored.
        projection.ingest(batch(
            14,
            false,
            vec![finished(14, 6, 2, "dev-b", Outcome::Completed)],
        ));
        let frame = projection.frame(Some(14));
        assert_eq!(
            row(&frame, "dev-b").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );

        // Only a fresh operation for dev-b opens and finishes normally.
        projection.ingest(batch(
            14,
            false,
            vec![
                started(14, 7, 4, "dev-b"),
                finished(14, 8, 4, "dev-b", Outcome::LocalFailure),
            ],
        ));
        let frame = projection.frame(Some(14));
        let refreshed = row(&frame, "dev-b").unwrap();
        assert_eq!(refreshed.operation, 4);
        assert_eq!(
            refreshed.state,
            ReceiptState::Finished(Outcome::LocalFailure)
        );
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::StreamLoss)
        );
    }

    #[test]
    fn numeric_regression_is_ignored_and_retired_generation_never_reattaches() {
        let mut projection = live_projection(10);
        projection.ingest(batch(
            10,
            false,
            vec![
                started(10, 1, 1, "dev-a"),
                finished(10, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));

        // An older numeric generation cannot reset or deactivate the live one.
        projection.set_generation(Some(9));
        let frame = projection.frame(Some(10));
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        projection.ingest(batch(
            9,
            false,
            vec![
                started(9, 1, 1, "dev-a"),
                finished(9, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        assert_eq!(
            row(&projection.frame(Some(10)), "dev-a").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        // The current epoch is still live and accepts its next contiguous op.
        projection.ingest(batch(10, false, vec![started(10, 3, 2, "dev-a")]));
        let frame = projection.frame(Some(10));
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, ReceiptState::InProgress);

        // Loss retires numeric generation 10 permanently.
        projection.set_generation(None);
        let frame = projection.frame(Some(10));
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );

        // Calling with an older value first, then with the retired value itself,
        // never reactivates: late completions and new starts/finishes are ignored.
        projection.set_generation(Some(9));
        assert!(projection.frame(Some(9)).receipts.is_empty());
        assert_eq!(
            row(&projection.frame(Some(10)), "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        projection.set_generation(Some(10));
        projection.ingest(batch(
            10,
            false,
            vec![
                started(10, 4, 3, "dev-a"),
                finished(10, 5, 3, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(10));
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            row(&frame, "dev-a").unwrap().state,
            ReceiptState::Uncertain(UncertainReason::GenerationEnded)
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, ReceiptState::Finished(_))));

        // Only a strictly greater numeric generation starts fresh and clears old rows.
        projection.set_generation(Some(11));
        assert!(projection.frame(Some(11)).receipts.is_empty());
        assert!(projection.frame(Some(10)).receipts.is_empty());
        assert!(projection.frame(None).receipts.is_empty());
        projection.ingest(batch(
            11,
            false,
            vec![
                started(11, 1, 1, "dev-a"),
                finished(11, 2, 1, "dev-a", Outcome::Completed),
            ],
        ));
        let frame = projection.frame(Some(11));
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").unwrap();
        assert_eq!(current.generation, 11);
        assert_eq!(current.state, ReceiptState::Finished(Outcome::Completed));
    }

    #[test]
    fn generation_counter_wrap_fails_closed_and_needs_external_fresh_projection() {
        let mut projection = live_projection(u64::MAX);
        projection.ingest(batch(
            u64::MAX,
            false,
            vec![
                started(u64::MAX, 1, 1, "dev-wrap"),
                finished(u64::MAX, 2, 1, "dev-wrap", Outcome::Completed),
            ],
        ));
        assert_eq!(
            row(&projection.frame(Some(u64::MAX)), "dev-wrap")
                .unwrap()
                .state,
            ReceiptState::Finished(Outcome::Completed)
        );
        projection.set_generation(None);
        assert!(projection.frame(None).receipts.is_empty());

        // No numeric value is greater than the retired u64::MAX: zero, one, a
        // near-maximum value and MAX again are all ignored; nothing reattaches.
        for wrapped in [0u64, 1, u64::MAX - 1, u64::MAX] {
            projection.set_generation(Some(wrapped));
            projection.ingest(batch(
                wrapped,
                false,
                vec![
                    started(wrapped, 1, 1, "dev-wrap"),
                    finished(wrapped, 2, 1, "dev-wrap", Outcome::Completed),
                ],
            ));
            assert!(projection.frame(Some(wrapped)).receipts.is_empty());
            assert!(projection.frame(None).receipts.is_empty());
        }

        // Recovery from a genuine counter wrap is an externally dropped and
        // freshly constructed projection, never an in-place reset.
        let mut fresh = live_projection(0);
        fresh.ingest(batch(
            0,
            false,
            vec![
                started(0, 1, 1, "dev-wrap"),
                finished(0, 2, 1, "dev-wrap", Outcome::Completed),
            ],
        ));
        let frame = fresh.frame(Some(0));
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            row(&frame, "dev-wrap").unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
    }

    #[test]
    fn dismiss_requires_exact_generation_so_an_old_window_cannot_close_a_fresh_row() {
        let mut projection = live_projection(60);
        projection.ingest(batch(60, false, vec![started(60, 1, 1, "same-device")]));
        // Closing an in-progress row before its finish is a local dismissal.
        assert!(!projection.dismiss(59, "same-device", 1));
        assert!(projection.dismiss(60, "same-device", 1));
        assert!(projection.frame(Some(60)).receipts.is_empty());
        // Its later finish is ignored and cannot reopen the closed operation.
        projection.ingest(batch(
            60,
            false,
            vec![finished(60, 2, 1, "same-device", Outcome::Completed)],
        ));
        assert!(projection.frame(Some(60)).receipts.is_empty());

        // A fresh epoch restarts operation numbering; the old window click with
        // generation 60 must not dismiss the new epoch's row for the same id.
        projection.set_generation(Some(61));
        projection.ingest(batch(
            61,
            false,
            vec![
                started(61, 1, 1, "same-device"),
                finished(61, 2, 1, "same-device", Outcome::Completed),
            ],
        ));
        assert!(!projection.dismiss(60, "same-device", 1));
        assert!(!projection.dismiss(62, "same-device", 1));
        let frame = projection.frame(Some(61));
        let untouched = row(&frame, "same-device").unwrap();
        assert_eq!(untouched.generation, 61);
        assert_eq!(untouched.state, ReceiptState::Finished(Outcome::Completed));
        // Only the exact current generation closes it.
        assert!(projection.dismiss(61, "same-device", 1));
        assert!(projection.frame(Some(61)).receipts.is_empty());
    }

    #[test]
    fn completed_receipt_auto_closes_its_window_and_never_hides_failures() {
        const GEN: u64 = 818;
        const DEV: &str = "auto-close-device";
        let running = lifecycle_snapshot(LifecyclePhase::Running, Some(GEN));
        let (publisher, mut subscription) = channel(GEN, 8);
        let mut host = ReceiptHost::new();
        let ticket = publisher.begin(DEV).expect("real channel accepts start");
        host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(host.auto_close_completed(), 0, "in-progress must stay open");
        ticket.finish(Outcome::Completed);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Finished(Outcome::Completed)
        );
        assert_eq!(host.auto_close_completed(), 1);
        assert!(
            host.frame()
                .receipts
                .iter()
                .all(|receipt| receipt.device != DEV),
            "completed receipt is dismissed locally so its window closes"
        );
        assert_eq!(host.auto_close_completed(), 0, "idempotent after close");
        let mut active = BTreeMap::new();
        active.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut active);
        assert!(
            !active.contains_key(DEV),
            "stale raw-complete telemetry must not reopen the auto-closed window"
        );

        // A genuinely new round on the same device may show again.
        let ticket2 = publisher.begin(DEV).expect("new round start");
        host.apply_poll(&running, Some(subscription.drain()));
        let mut next_active = BTreeMap::new();
        next_active.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut next_active);
        assert_eq!(next_active[DEV].ops[0].state, OpState::Running);
        ticket2.finish(Outcome::PeerRejected);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(
            row(&frame, DEV).unwrap().state,
            ReceiptState::Finished(Outcome::PeerRejected)
        );
        assert_eq!(
            host.auto_close_completed(),
            0,
            "only confirmed Completed auto-closes; failures stay visible"
        );
        let mut failed_active = BTreeMap::new();
        failed_active.insert(DEV.to_owned(), telemetry_base());
        host.present(&mut failed_active);
        assert_eq!(failed_active[DEV].ops[0].state, OpState::Failed);
    }
}
