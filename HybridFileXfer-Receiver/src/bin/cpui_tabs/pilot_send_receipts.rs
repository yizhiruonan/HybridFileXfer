//! Read-only authoritative send-receipt projection for the CPUI host.
//!
//! This module is deliberately independent from the receive-receipt projection:
//! it has its own types, its own state machine and its own bounded tables. It
//! consumes only hfx_receiver::send_terminal batches (the computer-to-phone
//! direction) and never imports, aliases or shares receive terminals, receive
//! projections, transfer telemetry, UI, window, timer, worker, file or network
//! state.
//!
//! Verified is the sole positive outcome. It is never treated as a generic
//! completion: Outcome::Verified can be projected only from the exact send
//! terminal event Finished(Outcome::Verified) for the currently open operation
//! of that opaque device. Progress bytes, percentages, elapsed time, writing
//! the local RESULT, a public notice or any heuristic are never evidence.
//! Dropping a send receipt is reported by the channel as Unconfirmed and is
//! projected as such; it never becomes Verified.
//!
//! Host contract
//! -------------
//! * live_send_generation(snapshot) returns snapshot.generation only while the
//!   real lifecycle phase is Running and that field is Some. Stopping and
//!   Stopped return None even though a Stopping snapshot may still carry its
//!   raw Some(generation) until the worker is joined.
//! * Call SendReceiptHost::apply_poll once per real lifecycle poll with that
//!   tick's snapshot and LifecycleUpdate.send_batch. The host binds, ingests
//!   and returns the read-only frame in one deterministic step. A None batch
//!   is not stream end; an empty clean batch is not stream end either.
//! * frame() returns the frame produced by the latest apply_poll or dismiss.
//! * dismiss(generation, device, operation) is a purely local view action. It
//!   removes exactly one visible row matching that exact identity, updates the
//!   frame immediately and returns whether a row was removed. It sends no
//!   acknowledgement, cancellation, deletion or other command anywhere.
//! * send_notice is a pure mapping from one projected receipt to an optional
//!   display notice. InProgress yields None. Notices contain only static
//!   generic wording plus the already-public receipt identity; they never
//!   embed file paths, device/secret material or raw error strings.
//!
//! Send receipt rules
//! ------------------
//! * One channel exists per engine generation. Device keys are nonempty and
//!   otherwise opaque: they are compared byte-for-byte as Rust strings, never
//!   trimmed, lower-cased, split or parsed. A projected row contains only the
//!   exact key, generation, operation and state. Rows are ordered by device key.
//! * Only a Running snapshot with Some(generation) can bind. A strictly greater
//!   numeric generation starts a fresh active epoch and clears every old row.
//!   Re-reporting the same active generation is a no-op. Retired, older or
//!   regressed generation values are ignored and can never reactivate or reset
//!   the bound epoch.
//! * Clean batches are validated and staged atomically, then committed only if
//!   every event is valid. For the bound generation, sequence must be positive
//!   and continue the expected counter exactly (+1 from 1); a Started
//!   operation must be positive and strictly greater than every earlier
//!   accepted Started operation in the generation (no replay and no wrap at
//!   u64::MAX). A Finished must name a device whose current operation equals
//!   that operation and whose state is still InProgress.
//! * Any clean-batch violation rejects the whole batch: no staged prefix is
//!   shown. Every visible non-neutral row (InProgress or Finished) becomes
//!   neutral Uncertain(StreamIntegrity), except that exceeding the bounded
//!   device table uses Uncertain(CapacityExceeded). Already neutral rows keep
//!   their original neutral reason. The sequence cursor advances over the
//!   highest positive current-generation sequence observed in the rejected
//!   batch so a later clean contiguous batch can recover; it never moves
//!   backwards and never revives an exhausted counter.
//! * Non-authoritative late finishes are ignored without touching any row:
//!   an operation older than that device's latest started operation, or a
//!   finish for a dismissed or already-neutralized operation. They can never
//!   reopen, overwrite or upgrade a row. A new Started for the same device
//!   supersedes its old row, including a finished, dismissed or neutral one.
//! * A repeated or conflicting Finished for the device's current operation
//!   whose state is already Finished is an integrity violation: the whole
//!   clean batch is rejected and visible non-neutral rows become neutral
//!   Uncertain(StreamIntegrity). It never re-emits or strengthens success.
//! * Event generation must equal the bound generation. An event carrying a
//!   different generation inside a batch for the bound generation is an
//!   integrity violation. A whole batch whose batch.generation differs from
//!   the bound generation (old, foreign or future) is ignored completely and
//!   touches no cursor, row, integrity state or notice. Batches received
//!   before any binding or while the generation is inactive are ignored.
//!
//! Loss, exhaustion and generation end
//! -----------------------------------
//! * A batch with loss == true is quarantined as evidence. No outcome in it is
//!   trusted: every visible non-neutral row becomes Uncertain(StreamLoss)
//!   (already neutral rows keep their original reason). Started events for the
//!   bound generation may only open or supersede a row as neutral
//!   Uncertain(StreamLoss) when they are positive, strictly increasing and fit
//!   the bounded table. Finished events from a lossy batch are ignored. The
//!   cursor advances over the observed sequences of the bound generation.
//! * An empty lossy batch still neutralizes visible non-neutral rows and leaves
//!   the cursor unchanged. A clean batch may continue contiguously afterwards.
//!   A neutral row is never upgraded by a later finish; only a fresh Started
//!   operation (strictly greater operation) can open a new row normally.
//! * u64::MAX is a valid final sequence/operation, but the next allocation is
//!   exhausted, never wrapped to zero or one. An exhausted sequence cursor
//!   rejects every later event permanently. Once operation u64::MAX has been
//!   accepted no further Started can be accepted in that epoch.
//! * Generation end (live None: Stopping, Stopped, or Running without a
//!   generation) latches inactivity. Visible InProgress rows become
//!   Uncertain(GenerationEnded); Finished rows are removed entirely (leaving
//!   only hidden tombstones against late duplicates); rows that were already
//!   neutral keep their original reason. Late batches are ignored. Re-reporting
//!   the retired numeric generation never reattaches. A strictly newer
//!   generation starts clean and drops all old rows and tombstones. Binding
//!   u64::MAX then ending has no numeric successor; recovery from generation
//!   counter wrap requires a freshly constructed host.
//!
//! Bounds
//! ------
//! At most MAX_TRACKED_SEND_DEVICES distinct device keys are remembered in the
//! current generation. Each entry holds only its latest started operation and
//! at most one visible state. There is no per-event, per-operation or
//! per-notice history. Closed tombstones (dismissed or cleared) are reclaimed
//! when a new device needs a slot at the bound. A frame never contains more
//! than the device bound. Exceeding the bound rejects the clean batch
//! atomically with Uncertain(CapacityExceeded). There are no globals, clocks or
//! platform dependencies; every path is deterministic and unit-testable.

use std::collections::{BTreeMap, VecDeque};

use hfx_receiver::send_terminal::{Batch, Event, Kind, Outcome};

use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};

/// Returns the only generation a send receipt host may bind for snapshot.
///
/// Only a Running lifecycle snapshot with Some(generation) is live. Stopping
/// and Stopped always return None so the projection retires immediately and
/// never keeps trusting a raw generation that is still present before join.
pub(super) fn live_send_generation(snapshot: &LifecycleSnapshot) -> Option<u64> {
    match snapshot.phase {
        LifecyclePhase::Running => snapshot.generation,
        LifecyclePhase::Stopping | LifecyclePhase::Stopped => None,
    }
}

/// Hard bound on distinct send device keys remembered in one generation.
pub(super) const MAX_TRACKED_SEND_DEVICES: usize = 1024;

/// Hard bound on undelivered send notices retained in the host FIFO outbox.
/// When full, the oldest pending notices are preserved and the incoming
/// notice is refused (counted by dropped_notices), never overwritten.
pub(super) const MAX_PENDING_SEND_NOTICES: usize = 4096;

/// Why a send receipt is shown as neutral uncertainty instead of an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendUncertainReason {
    /// The send terminal channel reported omitted events (capacity, contention,
    /// exhaustion or overflow); no outcome from that batch is trusted.
    StreamLoss,
    /// A clean batch violated generation, ordering, identity, operation or
    /// completion rules.
    StreamIntegrity,
    /// The engine generation ended or was lost while this send was open.
    GenerationEnded,
    /// Tracking a new send device would exceed the bounded device table.
    CapacityExceeded,
}

/// State of one currently visible projected send receipt row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendReceiptState {
    /// A send-terminal Started was observed; no authoritative finish is known.
    InProgress,
    /// Exact Started then matching Finished(outcome) for this operation.
    /// Only Finished(Outcome::Verified) is positive; all other outcomes are
    /// reported as themselves and never promoted.
    Finished(Outcome),
    /// Incomplete, lost, rejected or ended evidence; never a positive outcome.
    Uncertain(SendUncertainReason),
}

/// One display-only projected send receipt. The device key is exact and opaque.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProjectedSendReceipt {
    pub generation: u64,
    pub device: String,
    pub operation: u64,
    pub state: SendReceiptState,
}

/// Read-only rows for one host poll, ordered by opaque device key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SendReceiptFrame {
    /// The live generation supplied by the host for this frame (None when no
    /// Running generation was live). Rows keep their own originating generation
    /// for neutral rows retained after that generation ended.
    pub generation: Option<u64>,
    pub receipts: Vec<ProjectedSendReceipt>,
}

/// Visual tone of one send notice. Only Verified is positive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendNoticeTone {
    Verified,
    Failure,
    Neutral,
}

/// Pure display notice derived from one projected send receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendNotice {
    pub generation: u64,
    pub operation: u64,
    pub device: String,
    pub tone: SendNoticeTone,
    pub text: &'static str,
}

const NOTICE_TEXT_VERIFIED: &str = "发送完成 · 手机已确认校验一致";
const NOTICE_TEXT_PEER_REJECTED: &str = "发送失败 · 手机明确报告失败";
const NOTICE_TEXT_VERIFICATION_FAILED: &str = "发送校验失败 · 文件指纹与本机不一致";
const NOTICE_TEXT_LOCAL_FAILURE: &str = "发送失败 · 本机发送或本地校验出错";
const NOTICE_TEXT_INTERRUPTED: &str = "发送已中断 · 未确认手机是否收到";
const NOTICE_TEXT_UNCONFIRMED: &str = "发送结果未确认 · 未取得手机可信校验结论";
const NOTICE_TEXT_LOSS: &str = "发送结果未确认 · 回执事件丢失";
const NOTICE_TEXT_INTEGRITY: &str = "发送结果未确认 · 回执顺序或身份异常";
const NOTICE_TEXT_GENERATION_ENDED: &str = "发送结果未确认 · 引擎代次已结束";
const NOTICE_TEXT_CAPACITY_EXCEEDED: &str = "发送结果未确认 · 跟踪设备数超出上限";

impl SendNotice {
    /// True only when this notice actually ends the send operation: any exact
    /// `Finished(outcome)` notice (including Interrupted/Unconfirmed) or a
    /// lifecycle-confirmed `GenerationEnded`. StreamLoss, StreamIntegrity and
    /// CapacityExceeded are integrity warnings about the receipt projection;
    /// the real Session may still be sending (and may be paused by this UI), so
    /// those notices must never retire a live progress window or its Resume
    /// entry. M3b still displays every notice as before.
    pub(super) fn ends_send_round(&self) -> bool {
        matches!(
            self.text,
            NOTICE_TEXT_VERIFIED
                | NOTICE_TEXT_PEER_REJECTED
                | NOTICE_TEXT_VERIFICATION_FAILED
                | NOTICE_TEXT_LOCAL_FAILURE
                | NOTICE_TEXT_INTERRUPTED
                | NOTICE_TEXT_UNCONFIRMED
                | NOTICE_TEXT_GENERATION_ENDED
        )
    }
}

fn uncertain_notice_text(reason: SendUncertainReason) -> &'static str {
    match reason {
        SendUncertainReason::StreamLoss => NOTICE_TEXT_LOSS,
        SendUncertainReason::StreamIntegrity => NOTICE_TEXT_INTEGRITY,
        SendUncertainReason::GenerationEnded => NOTICE_TEXT_GENERATION_ENDED,
        SendUncertainReason::CapacityExceeded => NOTICE_TEXT_CAPACITY_EXCEEDED,
    }
}

/// Pure mapping from one projected send receipt to an optional UI notice.
///
/// InProgress returns None. Only exact Finished(Outcome::Verified) produces
/// tone Verified and wording containing both 发送完成 and 手机已确认校验一致.
/// PeerRejected, VerificationFailed and LocalFailure are distinct Failure
/// notices. Interrupted, Unconfirmed and every Uncertain(reason) are Neutral
/// notices that never contain positive-completion wording. The four
/// uncertainty reasons have four distinct texts. The text is always a static
/// generic phrase: no path, key material or raw error string is included. The
/// receipt's exact opaque device key is carried only in the notice.device field.
pub(super) fn send_notice(receipt: &ProjectedSendReceipt) -> Option<SendNotice> {
    let (tone, text) = match receipt.state {
        SendReceiptState::InProgress => return None,
        SendReceiptState::Finished(Outcome::Verified) => {
            (SendNoticeTone::Verified, NOTICE_TEXT_VERIFIED)
        }
        SendReceiptState::Finished(Outcome::PeerRejected) => {
            (SendNoticeTone::Failure, NOTICE_TEXT_PEER_REJECTED)
        }
        SendReceiptState::Finished(Outcome::VerificationFailed) => {
            (SendNoticeTone::Failure, NOTICE_TEXT_VERIFICATION_FAILED)
        }
        SendReceiptState::Finished(Outcome::LocalFailure) => {
            (SendNoticeTone::Failure, NOTICE_TEXT_LOCAL_FAILURE)
        }
        SendReceiptState::Finished(Outcome::Interrupted) => {
            (SendNoticeTone::Neutral, NOTICE_TEXT_INTERRUPTED)
        }
        SendReceiptState::Finished(Outcome::Unconfirmed) => {
            (SendNoticeTone::Neutral, NOTICE_TEXT_UNCONFIRMED)
        }
        SendReceiptState::Uncertain(reason) => {
            (SendNoticeTone::Neutral, uncertain_notice_text(reason))
        }
    };
    Some(SendNotice {
        generation: receipt.generation,
        operation: receipt.operation,
        device: receipt.device.clone(),
        tone,
        text,
    })
}

/// Build a notice for a newly committed state transition. InProgress always
/// maps to None; every terminal or neutral projected state maps through the
/// unchanged pure send_notice function so wording and tone cannot diverge.
fn notice_for_state(
    generation: u64,
    device: &str,
    operation: u64,
    state: SendReceiptState,
) -> Option<SendNotice> {
    send_notice(&ProjectedSendReceipt {
        generation,
        device: device.to_owned(),
        operation,
        state,
    })
}

#[derive(Clone, Copy, Debug)]
struct SendDeviceEntry {
    /// Latest started operation for this device (positive once inserted).
    last_started: u64,
    /// None is a hidden tombstone: dismissed locally, or Finished cleared when
    /// the generation ended. The entry keeps last_started against late events.
    state: Option<SendReceiptState>,
}

#[derive(Clone, Debug)]
struct SendEpoch {
    generation: u64,
    /// Expected next contiguous event sequence; None means permanently
    /// exhausted at u64::MAX and is never wrapped back to a positive value.
    next_sequence: Option<u64>,
    /// Highest Started operation accepted in this generation, including
    /// neutral starts accepted from a lossy batch. Operations are unique and
    /// strictly increasing; u64::MAX is the final valid operation.
    last_started_operation: u64,
    entries: BTreeMap<String, SendDeviceEntry>,
}

impl SendEpoch {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            next_sequence: Some(1),
            last_started_operation: 0,
            entries: BTreeMap::new(),
        }
    }

    /// Rows are the latest state per device. A lossy or rejected batch may
    /// have omitted a newer Started for any device, so no visible non-neutral
    /// row (including a previously Finished one) can remain trusted. Already
    /// neutral rows keep their more specific original reason.
    fn neutralize_non_neutral(&mut self, reason: SendUncertainReason) -> Vec<SendNotice> {
        let generation = self.generation;
        let mut notices = Vec::new();
        for (device, entry) in self.entries.iter_mut() {
            let new_state = match entry.state {
                Some(SendReceiptState::InProgress) | Some(SendReceiptState::Finished(_)) => {
                    SendReceiptState::Uncertain(reason)
                }
                _ => continue,
            };
            entry.state = Some(new_state);
            if let Some(notice) =
                notice_for_state(generation, device, entry.last_started, new_state)
            {
                notices.push(notice);
            }
        }
        notices
    }

    /// Generation end is irreversible for this epoch: open rows become neutral
    /// GenerationEnded uncertainty, finished rows are removed entirely while
    /// keeping only their last_started tombstone, and already neutral rows are
    /// left as they were.
    fn mark_generation_ended(&mut self) -> Vec<SendNotice> {
        let generation = self.generation;
        let mut notices = Vec::new();
        for (device, entry) in self.entries.iter_mut() {
            match entry.state {
                Some(SendReceiptState::InProgress) => {
                    let new_state =
                        SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded);
                    entry.state = Some(new_state);
                    if let Some(notice) =
                        notice_for_state(generation, device, entry.last_started, new_state)
                    {
                        notices.push(notice);
                    }
                }
                // A finished notification was already queued when it was earned.
                // Clearing the finished row now must not emit a duplicate.
                Some(SendReceiptState::Finished(_)) => entry.state = None,
                // Already neutral rows are not notified again.
                _ => {}
            }
        }
        notices
    }

    /// Whether another distinct device can be remembered without exceeding the
    /// bound. Closed tombstones are reclaimed only when a new device needs a slot.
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

    /// Move the cursor past observed_max without ever moving backwards or
    /// re-enabling an exhausted (None) cursor.
    fn advance_cursor_to(&mut self, observed_max: u64) {
        let candidate = observed_max.checked_add(1);
        self.next_sequence = match (self.next_sequence, candidate) {
            (None, _) => None,
            (Some(_), None) => None,
            (Some(current), Some(candidate)) => Some(current.max(candidate)),
        };
    }

    /// Reject a clean batch atomically from the original state: neutralize all
    /// non-neutral visible rows for reason and resynchronize the cursor just
    /// past the highest positive current-generation sequence that was observed.
    fn reject_clean(
        &mut self,
        observed_max: Option<u64>,
        reason: SendUncertainReason,
    ) -> Vec<SendNotice> {
        let notices = self.neutralize_non_neutral(reason);
        if let Some(max_sequence) = observed_max {
            self.advance_cursor_to(max_sequence);
        }
        notices
    }

    /// Validate and stage one clean event on this (possibly staged) epoch.
    fn apply_clean_event(
        &mut self,
        operation: u64,
        device: String,
        kind: Kind,
        max_devices: usize,
    ) -> Result<Option<SendNotice>, SendUncertainReason> {
        if operation == 0 || device.is_empty() {
            return Err(SendUncertainReason::StreamIntegrity);
        }
        match kind {
            Kind::Started => {
                // Positive, strictly increasing, never replayed or wrapped.
                if operation <= self.last_started_operation {
                    return Err(SendUncertainReason::StreamIntegrity);
                }
                if !self.reserve_device_slot(&device, max_devices) {
                    return Err(SendUncertainReason::CapacityExceeded);
                }
                self.last_started_operation = operation;
                let entry = self.entries.entry(device).or_insert(SendDeviceEntry {
                    last_started: 0,
                    state: None,
                });
                entry.last_started = operation;
                // A newer start supersedes any previous row for this device,
                // whether in progress, neutral or an undismissed terminal row.
                entry.state = Some(SendReceiptState::InProgress);
                // Started / InProgress is not a terminal notification.
                Ok(None)
            }
            Kind::Finished(outcome) => {
                let generation = self.generation;
                let Some(entry) = self.entries.get_mut(&device) else {
                    // Finished without Started for this device.
                    return Err(SendUncertainReason::StreamIntegrity);
                };
                if operation > entry.last_started {
                    // Claims an operation that was never started for this device.
                    return Err(SendUncertainReason::StreamIntegrity);
                }
                if operation < entry.last_started {
                    // A late finish for an operation superseded by a newer start
                    // of this device is non-authoritative and cannot touch it.
                    return Ok(None);
                }
                match entry.state {
                    Some(SendReceiptState::InProgress) => {
                        let new_state = SendReceiptState::Finished(outcome);
                        entry.state = Some(new_state);
                        // This exact committed transition is the sole origin of
                        // a finished notice. It is returned to the caller even if
                        // a later event in the same staged batch supersedes this
                        // device's latest-row projection.
                        Ok(notice_for_state(generation, &device, operation, new_state))
                    }
                    Some(SendReceiptState::Finished(_)) => {
                        // Repeated or conflicting completion of the current op.
                        Err(SendUncertainReason::StreamIntegrity)
                    }
                    // Dismissed or already neutralized: a late finish can never
                    // reopen or upgrade the hidden/neutral current operation.
                    _ => Ok(None),
                }
            }
        }
    }

    /// Clean (loss == false) non-empty batch: validate and stage everything
    /// atomically, including notices for each staged InProgress -> Finished
    /// transition. On any violation discard both the staged epoch and its
    /// candidate notices, then reject from the original committed state so
    /// only notices for real changes of really committed rows are returned.
    fn ingest_clean(&mut self, batch: Batch, max_devices: usize) -> Vec<SendNotice> {
        if batch.events.is_empty() {
            // A nonblocking drain may legitimately return an empty clean batch
            // while a producer holds the lock, or simply because nothing is new.
            return Vec::new();
        }
        let observed_max = batch
            .events
            .iter()
            .filter(|event| event.generation == self.generation && event.sequence > 0)
            .map(|event| event.sequence)
            .max();
        let mut staged = self.clone();
        let mut staged_notices = Vec::new();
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
                // staged_notices (and the staged epoch) are dropped uncommitted.
                return self.reject_clean(observed_max, SendUncertainReason::StreamIntegrity);
            }
            match staged.apply_clean_event(operation, device, kind, max_devices) {
                Ok(Some(notice)) => staged_notices.push(notice),
                Ok(None) => {}
                Err(reason) => {
                    // No staged candidate, including a Verified/other Finished
                    // notice staged earlier in this batch, may leak.
                    return self.reject_clean(observed_max, reason);
                }
            }
            // u64::MAX is accepted once; its successor is exhausted (None).
            staged.next_sequence = sequence.checked_add(1);
        }
        *self = staged;
        // Event-order notices become deliverable only with the whole commit.
        staged_notices
    }

    /// Lossy batch: quarantine every outcome, neutralize every visible
    /// non-neutral row, and advance the cursor over observed current-generation
    /// events. Started events may only create/supersede neutral StreamLoss rows
    /// so a later finish for such an operation stays non-authoritative.
    /// Notices are emitted only for real state changes: each neutralized old
    /// non-neutral row (e.g. a neutral correction downgrading Finished) first,
    /// then each accepted lossy Started that opens a StreamLoss row.
    fn ingest_lossy(&mut self, batch: Batch, max_devices: usize) -> Vec<SendNotice> {
        let epoch_generation = self.generation;
        let mut notices = self.neutralize_non_neutral(SendUncertainReason::StreamLoss);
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
                // No Finished outcome is ever taken from a lossy batch.
                continue;
            }
            if operation == 0 || operation <= self.last_started_operation || device.is_empty() {
                continue;
            }
            if !self.reserve_device_slot(&device, max_devices) {
                continue;
            }
            self.last_started_operation = operation;
            let entry = self
                .entries
                .entry(device.clone())
                .or_insert(SendDeviceEntry {
                    last_started: 0,
                    state: None,
                });
            entry.last_started = operation;
            let new_state = SendReceiptState::Uncertain(SendUncertainReason::StreamLoss);
            entry.state = Some(new_state);
            if let Some(notice) = notice_for_state(epoch_generation, &device, operation, new_state)
            {
                notices.push(notice);
            }
        }
        if observed_max > 0 {
            self.advance_cursor_to(observed_max);
        }
        notices
    }
}

/// Host-side owner of the single send-receipt projection and its latest frame.
///
/// It performs no I/O, owns no timer/worker/UI state and sends no commands. It
/// only binds a live Running generation, ingests that generation's drained send
/// terminal batch, projects rows, queues authoritative notices and handles
/// local exact dismissal.
///
/// Persistent notice outbox
/// ------------------------
/// A projected frame keeps only the latest row per device, so a later Started
/// (in the same batch or a later poll) replaces an earlier Finished row before
/// the UI reads it. Every real terminal/neutral state transition therefore
/// enqueues its SendNotice into the bounded FIFO pending_notices at the moment
/// the transition is committed; notices are never reconstructed from the
/// latest-row frame. Order is real occurrence order: clean-batch Finished
/// notices in event order (only if the whole batch commits), neutralization
/// notices in opaque device-key order for each actually changed old row, then
/// accepted lossy Started notices in event order, and generation-ended notices
/// when an epoch is retired. take_notices drains all pending notices exactly
/// once in FIFO order; repeated calls do not replay. pending_notices holds at
/// most MAX_PENDING_SEND_NOTICES entries. When full, existing older notices
/// stay queued and the incoming notice is refused, never overwriting an older
/// one; dropped_notices returns the cumulative refused count so the host can
/// log it or raise a neutral warning (a dropped notice is never success).
/// Notices survive frame dismissal only until dismiss matches their exact
/// generation/device/operation, which removes that operation's not-yet-taken
/// notices; already taken notices cannot be retracted. A new generation never
/// clears undelivered notices from older generations.
#[derive(Debug)]
pub(super) struct SendReceiptHost {
    max_devices: usize,
    /// Greatest generation value ever bound, live or retired. Values less than
    /// or equal to it can never start another epoch or reactivate this host.
    highest_generation: Option<u64>,
    /// Current or last epoch. Kept after generation end so open rows remain
    /// visible as neutral GenerationEnded uncertainty and Finished rows stay
    /// cleared; replaced only by a strictly greater numeric generation.
    epoch: Option<SendEpoch>,
    /// Whether the current epoch's generation is still live. Set false when the
    /// live generation becomes None and never set true again for the same id.
    active: bool,
    frame: SendReceiptFrame,
    /// Undelivered authoritative notices, oldest first. This is persistent
    /// across polls and generations until take_notices or exact dismissal.
    pending_notices: VecDeque<SendNotice>,
    /// Cumulative count of notices refused because pending_notices was full.
    /// Saturating; never reset by take_notices or a new generation.
    dropped_notice_count: u64,
}

impl SendReceiptHost {
    pub(super) fn new() -> Self {
        Self {
            max_devices: MAX_TRACKED_SEND_DEVICES,
            highest_generation: None,
            epoch: None,
            active: false,
            frame: SendReceiptFrame::default(),
            pending_notices: VecDeque::new(),
            dropped_notice_count: 0,
        }
    }

    #[cfg(test)]
    fn with_device_limit(max_devices: usize) -> Self {
        let mut host = Self::new();
        host.max_devices = max_devices;
        host
    }

    /// Append notices to the bounded FIFO. Old pending notices are never
    /// overwritten or evicted; overflow refuses only the incoming notice and
    /// increments the cumulative dropped counter (saturating).
    fn enqueue_notices(&mut self, notices: impl IntoIterator<Item = SendNotice>) {
        for notice in notices {
            if self.pending_notices.len() >= MAX_PENDING_SEND_NOTICES {
                self.dropped_notice_count = self.dropped_notice_count.saturating_add(1);
            } else {
                self.pending_notices.push_back(notice);
            }
        }
    }

    /// Bind the live generation using the exact live_send_generation rule.
    /// A strictly greater Some(g) replaces any old epoch with a fresh active
    /// one. Same-active is a no-op. Older, retired, equal-retired or regressed
    /// values are ignored completely. None latches generation end. Whenever an
    /// active epoch is ended or directly replaced, its still-open InProgress
    /// rows emit one neutral GenerationEnded notice each; Finished rows were
    /// already notified when earned and are cleared silently; already-neutral
    /// rows are not notified again. Previously pending notices are retained.
    fn bind(&mut self, generation: Option<u64>) {
        match generation {
            Some(generation) => {
                if let Some(highest) = self.highest_generation {
                    if generation <= highest {
                        return;
                    }
                }
                // Direct switch from a live older epoch: its active open rows
                // really end now, before any events of the new generation.
                let ended = if self.active {
                    self.epoch
                        .as_mut()
                        .map(SendEpoch::mark_generation_ended)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                self.epoch = Some(SendEpoch::new(generation));
                self.highest_generation = Some(generation);
                self.active = true;
                self.enqueue_notices(ended);
            }
            None => {
                self.active = false;
                let ended = self
                    .epoch
                    .as_mut()
                    .map(SendEpoch::mark_generation_ended)
                    .unwrap_or_default();
                self.enqueue_notices(ended);
            }
        }
    }

    /// Consume one drained batch. Foreign/old/equal batches and batches while
    /// inactive are ignored completely. Only the bound generation is ingested.
    fn ingest(&mut self, batch: Batch) {
        if !self.active {
            return;
        }
        let max_devices = self.max_devices;
        let notices = {
            let Some(epoch) = self.epoch.as_mut() else {
                return;
            };
            if batch.generation != epoch.generation {
                return;
            }
            if batch.loss {
                epoch.ingest_lossy(batch, max_devices)
            } else {
                epoch.ingest_clean(batch, max_devices)
            }
        };
        // Only now, after the epoch transition committed, do its notices become
        // persistent deliverables in FIFO order.
        self.enqueue_notices(notices);
    }

    /// Render the read-only frame for the generation supplied by the host.
    /// Without a matching live generation, only neutral uncertainty for
    /// incomplete rows is defensively exposed: finished rows are omitted and
    /// InProgress is shown as GenerationEnded without mutating stored state.
    fn render_frame(&self, live: Option<u64>) -> SendReceiptFrame {
        let mut receipts = Vec::new();
        if let Some(epoch) = &self.epoch {
            match live {
                Some(generation) if generation == epoch.generation => {
                    for (device, entry) in &epoch.entries {
                        let Some(state) = entry.state else {
                            continue;
                        };
                        let projected_state = if self.active {
                            state
                        } else {
                            match state {
                                SendReceiptState::InProgress => SendReceiptState::Uncertain(
                                    SendUncertainReason::GenerationEnded,
                                ),
                                SendReceiptState::Uncertain(_) => state,
                                SendReceiptState::Finished(_) => continue,
                            }
                        };
                        receipts.push(ProjectedSendReceipt {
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
                            SendReceiptState::InProgress => {
                                SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded)
                            }
                            SendReceiptState::Uncertain(_) => state,
                            SendReceiptState::Finished(_) => continue,
                        };
                        receipts.push(ProjectedSendReceipt {
                            generation: epoch.generation,
                            device: device.clone(),
                            operation: entry.last_started,
                            state: neutral,
                        });
                    }
                }
                // Numeric regression/foreign live value: never show rows from a
                // different epoch under it.
                _ => {}
            }
        }
        SendReceiptFrame {
            generation: live,
            receipts,
        }
    }

    /// Bind the live Running generation, ingest this tick's optional drained
    /// send batch and return the readonly projected frame. A Stopping/Stopped
    /// snapshot immediately ends the epoch and ignores any batch passed with
    /// it, so late evidence can never be shown as success.
    pub(super) fn apply_poll(
        &mut self,
        snapshot: &LifecycleSnapshot,
        batch: Option<Batch>,
    ) -> SendReceiptFrame {
        let live = live_send_generation(snapshot);
        self.bind(live);
        if let Some(batch) = batch {
            self.ingest(batch);
        }
        self.frame = self.render_frame(live);
        self.frame.clone()
    }

    /// Latest projected frame produced by apply_poll or dismiss.
    pub(super) fn frame(&self) -> &SendReceiptFrame {
        &self.frame
    }

    /// Drain every notice queued since the previous take, in exact FIFO
    /// occurrence order. The outbox is emptied; calling again with no new
    /// transitions returns an empty vector (no replay). This never clears or
    /// changes the projected frame, and it does not reset dropped_notices.
    pub(super) fn take_notices(&mut self) -> Vec<SendNotice> {
        self.pending_notices.drain(..).collect()
    }

    /// Cumulative number of notices refused because pending_notices was full.
    /// Monotonic (saturating) for this host; suitable for host logging or a
    /// neutral warning. A non-zero delta is not a success or delivery proof.
    pub(super) fn dropped_notices(&self) -> u64 {
        self.dropped_notice_count
    }

    /// Locally dismiss exactly one visible row by exact generation, full opaque
    /// device key and operation. InProgress, Finished and derived neutral rows
    /// of the last/current epoch are dismissable; already hidden tombstones,
    /// other operations, other devices and other generations return false.
    /// Dismissing an InProgress row leaves a hidden tombstone so its late
    /// finish can never reopen it; only a strictly newer Started operation on
    /// that same exact device can open a new visible row. No engine or remote
    /// acknowledgement/cancellation/deletion is performed.
    pub(super) fn dismiss(&mut self, generation: u64, device: &str, operation: u64) -> bool {
        let dismissed = {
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
        };
        if dismissed {
            // Local close retracts every not-yet-taken notice for exactly this
            // operation (including a neutral correction for the same op).
            // Notices already returned by take_notices are outside the outbox
            // and cannot be retracted. Other operations/generations are untouched.
            self.pending_notices.retain(|notice| {
                !(notice.generation == generation
                    && notice.operation == operation
                    && notice.device.as_str() == device)
            });
            let live = self.frame.generation;
            self.frame = self.render_frame(live);
        }
        dismissed
    }
}

impl Default for SendReceiptHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hfx_receiver::send_terminal::channel;
    use std::collections::BTreeSet;

    const ALL_OUTCOMES: [Outcome; 6] = [
        Outcome::Verified,
        Outcome::PeerRejected,
        Outcome::VerificationFailed,
        Outcome::LocalFailure,
        Outcome::Interrupted,
        Outcome::Unconfirmed,
    ];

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

    fn lifecycle_snapshot(phase: LifecyclePhase, generation: Option<u64>) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation,
            sessions: Default::default(),
        }
    }

    fn running(generation: u64) -> LifecycleSnapshot {
        lifecycle_snapshot(LifecyclePhase::Running, Some(generation))
    }

    fn row<'a>(frame: &'a SendReceiptFrame, device: &str) -> Option<&'a ProjectedSendReceipt> {
        frame
            .receipts
            .iter()
            .find(|receipt| receipt.device.as_str() == device)
    }

    fn state_of(frame: &SendReceiptFrame, device: &str) -> Option<SendReceiptState> {
        row(frame, device).map(|receipt| receipt.state)
    }

    fn projected(
        generation: u64,
        device: &str,
        operation: u64,
        state: SendReceiptState,
    ) -> ProjectedSendReceipt {
        ProjectedSendReceipt {
            generation,
            device: device.to_owned(),
            operation,
            state,
        }
    }

    fn assert_no_positive_wording(text: &str, context: &str) {
        for forbidden in ["完成", "成功", "已发送"] {
            assert!(
                !text.contains(forbidden),
                "{context}: neutral wording must not contain {forbidden:?}: {text}"
            );
        }
    }

    #[test]
    fn live_send_generation_requires_running_phase_and_some_generation() {
        const GEN: u64 = 41;
        assert_eq!(live_send_generation(&running(GEN)), Some(GEN));
        assert_eq!(
            live_send_generation(&lifecycle_snapshot(LifecyclePhase::Running, None)),
            None
        );
        for phase in [LifecyclePhase::Stopping, LifecyclePhase::Stopped] {
            let raw = lifecycle_snapshot(phase, Some(GEN));
            assert_eq!(
                raw.generation,
                Some(GEN),
                "the raw lifecycle snapshot still carries its last generation"
            );
            assert_eq!(
                live_send_generation(&raw),
                None,
                "{phase:?} must retire the send receipt epoch immediately"
            );
        }
        assert_eq!(
            live_send_generation(&lifecycle_snapshot(LifecyclePhase::Stopped, None)),
            None
        );
    }

    #[test]
    fn new_host_is_empty_and_only_running_with_some_generation_binds() {
        let mut host = SendReceiptHost::new();
        assert_eq!(MAX_TRACKED_SEND_DEVICES, 1024);
        assert_eq!(host.max_devices, MAX_TRACKED_SEND_DEVICES);
        assert_eq!(
            host.frame(),
            &SendReceiptFrame {
                generation: None,
                receipts: Vec::new(),
            }
        );

        // No binding without a live numeric generation, even if a batch with a
        // plausible sequence and outcome is pushed in.
        let ignored = batch(
            5,
            false,
            vec![
                started(5, 1, 1, "ignored-before-bind"),
                finished(5, 2, 1, "ignored-before-bind", Outcome::Verified),
            ],
        );
        let frame = host.apply_poll(
            &lifecycle_snapshot(LifecyclePhase::Running, None),
            Some(ignored),
        );
        assert_eq!(frame.generation, None);
        assert!(frame.receipts.is_empty());
        for phase in [LifecyclePhase::Stopping, LifecyclePhase::Stopped] {
            let frame = host.apply_poll(
                &lifecycle_snapshot(phase, Some(5)),
                Some(batch(5, false, vec![started(5, 1, 1, "ignored-inactive")])),
            );
            assert_eq!(frame.generation, None);
            assert!(frame.receipts.is_empty());
        }
        assert_eq!(host.frame().generation, None);
        assert!(host.frame().receipts.is_empty());

        // The first real Running Some(5) binds fresh at sequence 1 / operation 1:
        // ignored batches above did not consume its cursor or operation space.
        let frame = host.apply_poll(
            &running(5),
            Some(batch(5, false, vec![started(5, 1, 1, "dev-a")])),
        );
        assert_eq!(frame.generation, Some(5));
        let open = row(&frame, "dev-a").expect("Running bound the first valid start");
        assert_eq!(open.generation, 5);
        assert_eq!(open.operation, 1);
        assert_eq!(open.state, SendReceiptState::InProgress);
        assert_eq!(host.frame(), &frame);

        // Running without Some(generation) is not live and ends the bound epoch.
        let frame = host.apply_poll(&lifecycle_snapshot(LifecyclePhase::Running, None), None);
        assert_eq!(frame.generation, None);
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );
        assert_eq!(host.frame(), &frame);
    }

    #[test]
    fn exact_started_then_finished_projects_each_of_six_outcomes_and_only_verified_is_positive() {
        const GEN: u64 = 7;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let mut sequence = 1u64;
        let mut operation = 1u64;
        for (index, outcome) in ALL_OUTCOMES.into_iter().enumerate() {
            let device = format!("opaque-device-{index}");
            let frame = host.apply_poll(
                &running,
                Some(batch(
                    GEN,
                    false,
                    vec![started(GEN, sequence, operation, &device)],
                )),
            );
            assert_eq!(frame.generation, Some(GEN));
            let open = row(&frame, &device).expect("exact Started is visible");
            assert_eq!(open.generation, GEN);
            assert_eq!(open.device, device);
            assert_eq!(open.operation, operation);
            assert_eq!(open.state, SendReceiptState::InProgress);
            assert!(send_notice(open).is_none(), "InProgress is not terminal");
            sequence += 1;

            let frame = host.apply_poll(
                &running,
                Some(batch(
                    GEN,
                    false,
                    vec![finished(GEN, sequence, operation, &device, outcome)],
                )),
            );
            let closed =
                row(&frame, &device).expect("finished receipt stays visible while Running");
            assert_eq!(closed.generation, GEN);
            assert_eq!(closed.device, device);
            assert_eq!(closed.operation, operation);
            assert_eq!(closed.state, SendReceiptState::Finished(outcome));
            if outcome == Outcome::Verified {
                assert!(matches!(
                    closed.state,
                    SendReceiptState::Finished(Outcome::Verified)
                ));
            } else {
                assert!(!matches!(
                    closed.state,
                    SendReceiptState::Finished(Outcome::Verified)
                ));
            }
            let notice = send_notice(closed).expect("explicit Finished has a notice");
            assert_eq!(
                notice.tone == SendNoticeTone::Verified,
                outcome == Outcome::Verified,
                "only exact Finished(Verified) may have positive tone"
            );
            sequence += 1;
            operation += 1;
        }
        assert_eq!(host.frame().receipts.len(), ALL_OUTCOMES.len());
        assert_eq!(host.frame().generation, Some(GEN));
    }

    #[test]
    fn send_notice_tones_texts_and_reasons_are_honest_and_never_embed_payload_strings() {
        let device = "opaque-device /private/secret-error raw error text 0xDEAD";
        let checks = [
            ("发送完成", "手机已确认校验一致"),
            ("发送失败", "手机明确报告失败"),
            ("校验失败", "指纹"),
            ("发送失败", "本机"),
            ("已中断", "未确认手机"),
            ("结果未确认", "可信校验结论"),
        ];
        let mut non_verified_texts = BTreeSet::new();
        for (outcome, (needle_a, needle_b)) in ALL_OUTCOMES.into_iter().zip(checks) {
            let receipt = projected(9, device, 42, SendReceiptState::Finished(outcome));
            let notice = send_notice(&receipt).expect("explicit Finished always yields notice");
            assert_eq!(notice.generation, 9);
            assert_eq!(notice.operation, 42);
            assert_eq!(
                notice.device, device,
                "device is carried separately and exactly"
            );
            assert!(!notice.text.contains(device));
            for fragment in ["/private", "secret-error", "0xDEAD", "raw error"] {
                assert!(!notice.text.contains(fragment), "{outcome:?}: {fragment}");
            }
            assert!(
                notice.text.contains(needle_a),
                "{outcome:?}: {}",
                notice.text
            );
            assert!(
                notice.text.contains(needle_b),
                "{outcome:?}: {}",
                notice.text
            );
            assert_eq!(notice.text.contains('\n'), false);
            match outcome {
                Outcome::Verified => {
                    assert_eq!(notice.tone, SendNoticeTone::Verified);
                    assert_eq!(notice.text, NOTICE_TEXT_VERIFIED);
                }
                Outcome::PeerRejected => {
                    assert_eq!(notice.tone, SendNoticeTone::Failure);
                    assert_eq!(notice.text, NOTICE_TEXT_PEER_REJECTED);
                    non_verified_texts.insert(notice.text);
                }
                Outcome::VerificationFailed => {
                    assert_eq!(notice.tone, SendNoticeTone::Failure);
                    assert_eq!(notice.text, NOTICE_TEXT_VERIFICATION_FAILED);
                    non_verified_texts.insert(notice.text);
                }
                Outcome::LocalFailure => {
                    assert_eq!(notice.tone, SendNoticeTone::Failure);
                    assert_eq!(notice.text, NOTICE_TEXT_LOCAL_FAILURE);
                    non_verified_texts.insert(notice.text);
                }
                Outcome::Interrupted => {
                    assert_eq!(notice.tone, SendNoticeTone::Neutral);
                    assert_eq!(notice.text, NOTICE_TEXT_INTERRUPTED);
                    assert_no_positive_wording(notice.text, "Interrupted");
                    non_verified_texts.insert(notice.text);
                }
                Outcome::Unconfirmed => {
                    assert_eq!(notice.tone, SendNoticeTone::Neutral);
                    assert_eq!(notice.text, NOTICE_TEXT_UNCONFIRMED);
                    assert_no_positive_wording(notice.text, "Unconfirmed");
                    non_verified_texts.insert(notice.text);
                }
            }
        }

        let uncertain_cases = [
            (SendUncertainReason::StreamLoss, "丢失", NOTICE_TEXT_LOSS),
            (
                SendUncertainReason::StreamIntegrity,
                "异常",
                NOTICE_TEXT_INTEGRITY,
            ),
            (
                SendUncertainReason::GenerationEnded,
                "引擎",
                NOTICE_TEXT_GENERATION_ENDED,
            ),
            (
                SendUncertainReason::CapacityExceeded,
                "上限",
                NOTICE_TEXT_CAPACITY_EXCEEDED,
            ),
        ];
        for (reason, needle, expected_text) in uncertain_cases {
            let receipt = projected(9, device, 43, SendReceiptState::Uncertain(reason));
            let notice = send_notice(&receipt).expect("Uncertain is a visible neutral notice");
            assert_eq!(notice.tone, SendNoticeTone::Neutral, "{reason:?}");
            assert_eq!(notice.text, expected_text, "{reason:?}");
            assert!(
                notice.text.contains("未确认"),
                "{reason:?}: {}",
                notice.text
            );
            assert!(notice.text.contains(needle), "{reason:?}: {}", notice.text);
            assert_no_positive_wording(notice.text, &format!("{reason:?}"));
            assert!(!notice.text.contains(device));
            assert_eq!(notice.device, device);
            assert_eq!(notice.generation, 9);
            assert_eq!(notice.operation, 43);
            non_verified_texts.insert(notice.text);
        }
        // PeerRejected / VerificationFailed / LocalFailure each have their own
        // wording; Interrupted / Unconfirmed / four reasons also differ. Every
        // non-Verified static text avoids positive-completion wording entirely.
        assert_eq!(non_verified_texts.len(), 9);
        for text in &non_verified_texts {
            assert_ne!(*text, NOTICE_TEXT_VERIFIED);
            for forbidden in ["完成", "成功", "已发送"] {
                assert!(!text.contains(forbidden), "{text}");
            }
        }

        // InProgress is not a notification at all.
        assert!(send_notice(&projected(9, device, 44, SendReceiptState::InProgress)).is_none());
    }

    #[test]
    fn only_actual_finished_or_generation_ended_notices_end_a_progress_round() {
        for outcome in ALL_OUTCOMES {
            let notice = send_notice(&projected(
                3,
                "exact-device",
                17,
                SendReceiptState::Finished(outcome),
            ))
            .expect("explicit Finished has a notice");
            assert!(
                notice.ends_send_round(),
                "exact Finished({outcome:?}) has really ended the operation"
            );
        }
        for reason in [
            SendUncertainReason::StreamLoss,
            SendUncertainReason::StreamIntegrity,
            SendUncertainReason::CapacityExceeded,
        ] {
            let warning = send_notice(&projected(
                3,
                "exact-device",
                17,
                SendReceiptState::Uncertain(reason),
            ))
            .expect("uncertainty warning remains visible to M3b");
            assert_eq!(warning.tone, SendNoticeTone::Neutral);
            assert!(
                !warning.ends_send_round(),
                "{reason:?} distrusts a receipt projection but does not prove the live send ended"
            );
        }
        let ended = send_notice(&projected(
            3,
            "exact-device",
            17,
            SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded),
        ))
        .expect("generation end notice");
        assert!(
            ended.ends_send_round(),
            "lifecycle-confirmed end closes the round"
        );
    }

    #[test]
    fn real_send_channel_batches_project_all_outcomes_and_drop_as_unconfirmed() {
        const GEN: u64 = 55;
        let running = running(GEN);
        let (publisher, mut subscription) = channel(GEN, 32);
        let mut host = SendReceiptHost::new();
        let devices: Vec<String> = (0..6).map(|i| format!("real-send-device-{i}")).collect();
        let receipts: Vec<_> = devices
            .iter()
            .map(|device| {
                publisher
                    .begin(device)
                    .expect("channel has room for starts")
            })
            .collect();
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(frame.generation, Some(GEN));
        assert_eq!(frame.receipts.len(), 6);
        for (index, device) in devices.iter().enumerate() {
            let open = row(&frame, device).expect("real Started is visible");
            assert_eq!(open.generation, GEN);
            assert_eq!(open.device, *device);
            assert_eq!(open.operation, index as u64 + 1);
            assert_eq!(open.state, SendReceiptState::InProgress);
            assert!(send_notice(open).is_none());
        }

        for (receipt, outcome) in receipts.into_iter().zip(ALL_OUTCOMES) {
            receipt.finish(outcome);
        }
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        assert_eq!(frame.receipts.len(), 6);
        for (index, (device, outcome)) in devices.iter().zip(ALL_OUTCOMES).enumerate() {
            let closed = row(&frame, device).expect("real Finished stays visible");
            assert_eq!(closed.operation, index as u64 + 1);
            assert_eq!(closed.state, SendReceiptState::Finished(outcome));
            let notice = send_notice(closed).expect("explicit outcome notice");
            assert_eq!(
                notice.tone == SendNoticeTone::Verified,
                outcome == Outcome::Verified
            );
        }

        // Dropping a real unfinished receipt emits Finished(Unconfirmed).
        let dropped = publisher
            .begin("real-dropped-device")
            .expect("channel has room after drain");
        drop(dropped);
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 2);
        assert!(matches!(drained.events[0].kind, Kind::Started));
        assert!(matches!(
            drained.events[1].kind,
            Kind::Finished(Outcome::Unconfirmed)
        ));
        let frame = host.apply_poll(&running, Some(drained));
        let dropped_row = row(&frame, "real-dropped-device").expect("dropped receipt visible");
        assert_eq!(dropped_row.operation, 7);
        assert_eq!(
            dropped_row.state,
            SendReceiptState::Finished(Outcome::Unconfirmed)
        );
        assert!(!matches!(
            dropped_row.state,
            SendReceiptState::Finished(Outcome::Verified)
        ));
        let dropped_notice = send_notice(dropped_row).expect("explicit Unconfirmed notice");
        assert_eq!(dropped_notice.tone, SendNoticeTone::Neutral);
        assert_no_positive_wording(dropped_notice.text, "real drop");

        // Local dismissal of the real Verified row and a fresh operation prove
        // that only a new operation can reopen, never a stale duplicate.
        assert!(host.dismiss(GEN, &devices[0], 1));
        assert!(row(host.frame(), &devices[0]).is_none());
        let next = publisher
            .begin(&devices[0])
            .expect("new operation after dismiss");
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        let reopened = row(&frame, &devices[0]).expect("new operation opens a new row");
        assert_eq!(reopened.operation, 8);
        assert_eq!(reopened.state, SendReceiptState::InProgress);
        next.finish(Outcome::Verified);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        let fresh = row(&frame, &devices[0]).expect("new Verified operation");
        assert_eq!(fresh.operation, 8);
        assert_eq!(fresh.state, SendReceiptState::Finished(Outcome::Verified));
        assert_eq!(
            send_notice(fresh).expect("Verified notice").tone,
            SendNoticeTone::Verified
        );
    }

    #[test]
    fn real_contention_loss_is_never_projected_as_success_and_clean_followup_recovers() {
        const GEN: u64 = 77;
        let running = running(GEN);
        let (publisher, mut subscription) = channel(GEN, 1);
        let mut host = SendReceiptHost::new();

        // Capacity one: Started fits, its explicit Verified finish is dropped
        // by the real channel and reported as loss.
        let first = publisher
            .begin("dev-slow")
            .expect("empty queue fits Started");
        first.finish(Outcome::Verified);
        let drained = subscription.drain();
        assert_eq!(drained.events.len(), 1);
        assert!(matches!(drained.events[0].kind, Kind::Started));
        assert!(drained.loss);
        let frame = host.apply_poll(&running, Some(drained));
        let lost = row(&frame, "dev-slow").expect("lossy Started is neutral only");
        assert_eq!(lost.operation, 1);
        assert_eq!(
            lost.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );
        assert!(!matches!(lost.state, SendReceiptState::Finished(_)));
        let notice = send_notice(lost).expect("neutral stream loss notice");
        assert_eq!(notice.tone, SendNoticeTone::Neutral);
        assert_no_positive_wording(notice.text, "real lossy finish");

        // Next real operation opens in a clean batch and reports PeerRejected.
        let second = publisher.begin("dev-slow").expect("queue drained");
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert_eq!(drained.events[0].sequence, 2);
        assert_eq!(drained.events[0].operation, 2);
        let frame = host.apply_poll(&running, Some(drained));
        let open = row(&frame, "dev-slow").expect("operation two open");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);
        second.finish(Outcome::PeerRejected);
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert!(matches!(
            drained.events[0].kind,
            Kind::Finished(Outcome::PeerRejected)
        ));
        let frame = host.apply_poll(&running, Some(drained));
        assert_eq!(
            row(&frame, "dev-slow").map(|receipt| receipt.state),
            Some(SendReceiptState::Finished(Outcome::PeerRejected))
        );

        // A lost newer start for the same device makes every prior non-neutral
        // row stale as latest-per-device state; it is retracted to neutral.
        let third = publisher.begin("dev-slow").expect("queue drained");
        assert!(
            publisher.begin("dev-slow").is_none(),
            "capacity one is full; refusal sets the real loss flag"
        );
        let drained = subscription.drain();
        assert!(drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert_eq!(drained.events[0].operation, 3);
        assert!(matches!(drained.events[0].kind, Kind::Started));
        let frame = host.apply_poll(&running, Some(drained));
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        let retracted = row(&frame, "dev-slow").expect("latest start is neutral");
        assert_eq!(retracted.operation, 3);
        assert_eq!(
            retracted.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );

        // Even the real later Verified finish for that quarantined operation
        // is ignored: neutral rows never upgrade. A fresh operation recovers.
        third.finish(Outcome::Verified);
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert!(matches!(
            drained.events[0].kind,
            Kind::Finished(Outcome::Verified)
        ));
        let frame = host.apply_poll(&running, Some(drained));
        let still_neutral = row(&frame, "dev-slow").expect("still visible neutral");
        assert_eq!(still_neutral.operation, 3);
        assert_eq!(
            still_neutral.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );

        let fourth = publisher.begin("dev-slow").expect("queue drained");
        let drained = subscription.drain();
        assert!(!drained.loss);
        let frame = host.apply_poll(&running, Some(drained));
        let reopened = row(&frame, "dev-slow").expect("fresh operation visible");
        assert_eq!(reopened.operation, 4);
        assert_eq!(reopened.state, SendReceiptState::InProgress);
        fourth.finish(Outcome::Verified);
        let frame = host.apply_poll(&running, Some(subscription.drain()));
        let recovered = row(&frame, "dev-slow").expect("fresh Verified operation");
        assert_eq!(recovered.operation, 4);
        assert_eq!(
            recovered.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
        assert_eq!(
            send_notice(recovered)
                .expect("recovered Verified notice")
                .tone,
            SendNoticeTone::Verified
        );
    }

    #[test]
    fn lossy_batch_is_quarantined_and_started_in_it_only_opens_neutral_rows_then_recovers() {
        const GEN: u64 = 12;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-a")])),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::InProgress)
        );

        // Complete-looking pairs in a lossy batch are not evidence.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                true,
                vec![
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                    started(GEN, 3, 2, "dev-b"),
                    finished(GEN, 4, 2, "dev-b", Outcome::Verified),
                ],
            )),
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        let dev_a = row(&frame, "dev-a").expect("prior open row neutralized");
        assert_eq!(dev_a.operation, 1);
        assert_eq!(
            dev_a.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );
        let dev_b = row(&frame, "dev-b").expect("lossy Started is visible only as neutral");
        assert_eq!(dev_b.operation, 2);
        assert_eq!(
            dev_b.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );
        for receipt in &frame.receipts {
            let notice = send_notice(receipt).expect("neutral notices");
            assert_eq!(notice.tone, SendNoticeTone::Neutral);
            assert_no_positive_wording(notice.text, "lossy projection");
        }

        // Cursor advanced past sequence 4 to 5. A clean late finish for the
        // neutralized op is non-authoritative and cannot upgrade it.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 5, 2, "dev-b", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );

        // Only a fresh operation supersedes it and can finish normally.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 6, 3, "dev-b"),
                    finished(GEN, 7, 3, "dev-b", Outcome::Verified),
                ],
            )),
        );
        let refreshed = row(&frame, "dev-b").expect("fresh op visible");
        assert_eq!(refreshed.operation, 3);
        assert_eq!(
            refreshed.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
    }

    #[test]
    fn loss_retracts_every_visible_finished_row_because_rows_are_latest_per_device() {
        const GEN: u64 = 14;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                    started(GEN, 3, 2, "dev-b"),
                    finished(GEN, 4, 2, "dev-b", Outcome::PeerRejected),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Finished(Outcome::PeerRejected))
        );

        // The lossy batch mentions a new start only for dev-a, but an omitted
        // start could belong to any device. Both finished rows are retracted.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, true, vec![started(GEN, 5, 3, "dev-a")])),
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        let dev_a = row(&frame, "dev-a").expect("new lossy start visible neutral");
        assert_eq!(dev_a.operation, 3);
        assert_eq!(
            dev_a.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );
        let dev_b = row(&frame, "dev-b").expect("previous finish retracted");
        assert_eq!(dev_b.operation, 2);
        assert_eq!(
            dev_b.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)
        );

        // A clean later Verified finish for retracted dev-b op2 is ignored.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 6, 2, "dev-b", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );

        // Only a genuinely fresh operation opens and finishes normally.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 7, 4, "dev-b"),
                    finished(GEN, 8, 4, "dev-b", Outcome::LocalFailure),
                ],
            )),
        );
        let refreshed = row(&frame, "dev-b").expect("fresh op visible");
        assert_eq!(refreshed.operation, 4);
        assert_eq!(
            refreshed.state,
            SendReceiptState::Finished(Outcome::LocalFailure)
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
    }

    #[test]
    fn empty_lossy_batch_neutralizes_and_keeps_cursor_for_clean_recovery() {
        const GEN: u64 = 15;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-x")])),
        );
        let frame = host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        assert_eq!(
            state_of(&frame, "dev-x"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        // Refused/lost attempts consumed no sequence here: the clean batch
        // still continues contiguously at sequence 2 with a fresh operation.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 2, 2, "dev-x"),
                    finished(GEN, 3, 2, "dev-x", Outcome::Verified),
                ],
            )),
        );
        let recovered = row(&frame, "dev-x").expect("fresh op recovered");
        assert_eq!(recovered.operation, 2);
        assert_eq!(
            recovered.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
    }

    #[test]
    fn empty_clean_batch_and_none_batch_are_noops_not_stream_end() {
        const GEN: u64 = 16;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-a")])),
        );
        let before = host.frame().clone();
        let frame = host.apply_poll(&running, Some(batch(GEN, false, Vec::new())));
        assert_eq!(frame, before, "empty clean batch is not a terminal event");
        let frame = host.apply_poll(&running, None);
        assert_eq!(frame, before, "no drained batch keeps current projection");
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 2, 1, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
    }

    #[test]
    fn finished_without_started_or_for_unstarted_operation_rejects_and_resynchronizes() {
        const GEN: u64 = 9;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 1, 1, "dev-a", Outcome::Verified)],
            )),
        );
        assert!(
            frame.receipts.is_empty(),
            "missing Started never fabricates a success row"
        );

        // Cursor resynchronized over observed sequence 1 to expected 2. A new
        // operation 2 may start even though rejected operation 1 never did.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 2, 2, "dev-a")])),
        );
        let open = row(&frame, "dev-a").expect("operation two started");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);

        // Operation 3 was never started: reject and neutralize visible op2.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 3, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );

        // Its real late Verified finish for operation 2 cannot upgrade neutral.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 4, 2, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );

        // A fresh operation 4 supersedes and projects its exact outcome.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 5, 4, "dev-a"),
                    finished(GEN, 6, 4, "dev-a", Outcome::LocalFailure),
                ],
            )),
        );
        let recovered = row(&frame, "dev-a").expect("fresh op visible");
        assert_eq!(recovered.operation, 4);
        assert_eq!(
            recovered.state,
            SendReceiptState::Finished(Outcome::LocalFailure)
        );
    }

    #[test]
    fn mismatched_device_or_operation_beyond_current_start_rejects_batch_atomically() {
        const GEN: u64 = 4;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-a")])),
        );
        // Finish names an unknown device (no Started for dev-b).
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 2, 1, "dev-b", Outcome::Verified)],
            )),
        );
        assert!(row(&frame, "dev-b").is_none());
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );

        // Operation 2 was started for dev-b, not dev-a.
        let mut crossed = SendReceiptHost::new();
        crossed.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![started(GEN, 1, 1, "dev-a"), started(GEN, 2, 2, "dev-b")],
            )),
        );
        let frame = crossed.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 2, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));

        // Cursor moved past observed sequence 3 to 4: both devices recover on
        // genuinely new operations and exact identities.
        let frame = crossed.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 4, 3, "dev-a"),
                    finished(GEN, 5, 3, "dev-a", Outcome::LocalFailure),
                    started(GEN, 6, 4, "dev-b"),
                    finished(GEN, 7, 4, "dev-b", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::LocalFailure))
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
    }

    #[test]
    fn sequence_gap_reorder_and_zero_values_reject_batch_atomically_and_recover() {
        let running5 = running(5);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running5,
            Some(batch(5, false, vec![started(5, 1, 1, "dev-a")])),
        );
        // Expected sequence 2 was skipped: this Verified finish is not accepted.
        let frame = host.apply_poll(
            &running5,
            Some(batch(
                5,
                false,
                vec![finished(5, 3, 1, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        // Cursor advanced past observed sequence 3; contiguous 4/5 recover.
        let frame = host.apply_poll(
            &running5,
            Some(batch(
                5,
                false,
                vec![
                    started(5, 4, 2, "dev-a"),
                    finished(5, 5, 2, "dev-a", Outcome::Verified),
                ],
            )),
        );
        let recovered = row(&frame, "dev-a").expect("new operation recovered");
        assert_eq!(recovered.operation, 2);
        assert_eq!(
            recovered.state,
            SendReceiptState::Finished(Outcome::Verified)
        );

        // Internal gap rejects the whole batch: no Started prefix leaks.
        let mut internal = SendReceiptHost::new();
        let frame = internal.apply_poll(
            &running5,
            Some(batch(
                5,
                false,
                vec![
                    started(5, 1, 1, "dev-a"),
                    finished(5, 3, 1, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert!(frame.receipts.is_empty(), "staged prefix must not leak");
        assert!(internal.frame().receipts.is_empty());
        let frame = internal.apply_poll(
            &running5,
            Some(batch(5, false, vec![started(5, 4, 2, "dev-a")])),
        );
        let open = row(&frame, "dev-a").expect("resynchronized start accepted");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);

        // Reordered sequences inside one batch (6 then 5) are rejected whole.
        let frame = internal.apply_poll(
            &running5,
            Some(batch(
                5,
                false,
                vec![
                    started(5, 6, 3, "dev-a"),
                    finished(5, 5, 3, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        // Cursor advanced past highest observed sequence 6, so 7/8 recover.
        let frame = internal.apply_poll(
            &running5,
            Some(batch(
                5,
                false,
                vec![
                    started(5, 7, 4, "dev-a"),
                    finished(5, 8, 4, "dev-a", Outcome::Interrupted),
                ],
            )),
        );
        let interrupted = row(&frame, "dev-a").expect("new op after reorder");
        assert_eq!(interrupted.operation, 4);
        assert_eq!(
            interrupted.state,
            SendReceiptState::Finished(Outcome::Interrupted)
        );

        // Zero sequence and zero operation are never accepted.
        let running6 = running(6);
        let mut zero = SendReceiptHost::new();
        let frame = zero.apply_poll(
            &running6,
            Some(batch(6, false, vec![started(6, 0, 1, "dev-z")])),
        );
        assert!(frame.receipts.is_empty());
        // observed_max ignores sequence zero, so the cursor stays at 1.
        let frame = zero.apply_poll(
            &running6,
            Some(batch(6, false, vec![started(6, 1, 1, "dev-z")])),
        );
        assert_eq!(
            state_of(&frame, "dev-z"),
            Some(SendReceiptState::InProgress)
        );
        let frame = zero.apply_poll(
            &running6,
            Some(batch(
                6,
                false,
                vec![finished(6, 2, 0, "dev-z", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-z"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        let frame = zero.apply_poll(
            &running6,
            Some(batch(6, false, vec![started(6, 3, 0, "dev-z")])),
        );
        assert_eq!(
            state_of(&frame, "dev-z"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        let frame = zero.apply_poll(
            &running6,
            Some(batch(
                6,
                false,
                vec![
                    started(6, 4, 2, "dev-z"),
                    finished(6, 5, 2, "dev-z", Outcome::Verified),
                ],
            )),
        );
        let final_row = row(&frame, "dev-z").expect("valid fresh op after zeroes");
        assert_eq!(final_row.operation, 2);
        assert_eq!(
            final_row.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
    }

    #[test]
    fn duplicate_or_conflicting_finish_for_current_operation_fails_closed_as_neutral() {
        const GEN: u64 = 8;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert_eq!(
            send_notice(row(&frame, "dev-a").unwrap())
                .expect("verified notice")
                .tone,
            SendNoticeTone::Verified
        );

        // Repeated completion of the current operation is an integrity fault:
        // the previously Verified row is retracted to neutral uncertainty.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 1, "dev-a", Outcome::Verified)],
            )),
        );
        let retracted = row(&frame, "dev-a").expect("row remains visible neutral");
        assert_eq!(retracted.operation, 1);
        assert_eq!(
            retracted.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity)
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        let neutral = send_notice(retracted).expect("neutral notice");
        assert_eq!(neutral.tone, SendNoticeTone::Neutral);
        assert_no_positive_wording(neutral.text, "duplicate finish");

        // A later conflicting outcome for the now-neutral op is non-authoritative.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 4, 1, "dev-a", Outcome::PeerRejected)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );

        // A conflicting finish on an authoritative row behaves like a duplicate.
        let mut conflict = SendReceiptHost::new();
        conflict.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-b"),
                    finished(GEN, 2, 1, "dev-b", Outcome::Verified),
                ],
            )),
        );
        let frame = conflict.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 1, "dev-b", Outcome::LocalFailure)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));

        // Duplicate inside one batch rejects the entire staged batch: neither
        // the Started nor the first Verified finish leaks into the frame.
        let mut atomic = SendReceiptHost::new();
        let frame = atomic.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-c"),
                    finished(GEN, 2, 1, "dev-c", Outcome::Verified),
                    finished(GEN, 3, 1, "dev-c", Outcome::Verified),
                ],
            )),
        );
        assert!(frame.receipts.is_empty());
        assert!(atomic.frame().receipts.is_empty());
        // Cursor moved past observed sequence 3: fresh op2 at 4/5 recovers.
        let frame = atomic.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 4, 2, "dev-c"),
                    finished(GEN, 5, 2, "dev-c", Outcome::Verified),
                ],
            )),
        );
        let recovered = row(&frame, "dev-c").expect("fresh op after duplicate batch");
        assert_eq!(recovered.operation, 2);
        assert_eq!(
            recovered.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
    }

    #[test]
    fn newer_started_supersedes_same_device_and_stale_finishes_never_touch_it() {
        const GEN: u64 = 13;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![started(GEN, 1, 1, "dev-a"), started(GEN, 2, 2, "dev-a")],
            )),
        );
        assert_eq!(frame.receipts.len(), 1, "latest row per device only");
        let current = row(&frame, "dev-a").expect("newer start visible");
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, SendReceiptState::InProgress);

        // Late Verified finish for superseded op1 is ignored, not applied to op2.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 1, "dev-a", Outcome::Verified)],
            )),
        );
        let current = row(&frame, "dev-a").expect("op2 still visible");
        assert_eq!(current.operation, 2);
        assert_eq!(current.state, SendReceiptState::InProgress);

        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 4, 2, "dev-a", Outcome::PeerRejected)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::PeerRejected))
        );

        // Even after op2 is finished, old op1 remains stale and cannot overwrite
        // it with a positive outcome.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 5, 1, "dev-a", Outcome::Verified)],
            )),
        );
        let current = row(&frame, "dev-a").expect("op2 unchanged");
        assert_eq!(current.operation, 2);
        assert_eq!(
            current.state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );

        // A newer start supersedes even an undismissed finished row.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 6, 3, "dev-a")])),
        );
        assert_eq!(frame.receipts.len(), 1);
        let current = row(&frame, "dev-a").expect("op3 visible");
        assert_eq!(current.operation, 3);
        assert_eq!(current.state, SendReceiptState::InProgress);
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 7, 3, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
    }

    #[test]
    fn sequence_counter_at_u64_max_is_valid_once_then_exhausts_without_wrap() {
        const GEN: u64 = 11;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        // A lossy observation at MAX-1 advances the cursor to MAX.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                true,
                vec![started(GEN, u64::MAX - 1, 1, "dev-a")],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        // Sequence MAX itself is accepted exactly once and consumes the cursor
        // (checked_add -> None). The outcome is ignored because the row is neutral.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, u64::MAX, 1, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert!(!matches!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(_))
        ));
        // Neither wrapped low values nor the same MAX can continue.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 2, "dev-b")])),
        );
        assert!(row(&frame, "dev-b").is_none());
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, u64::MAX, 3, "dev-c")])),
        );
        assert!(row(&frame, "dev-c").is_none());
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        // Even a clean-looking complete pair at low wrapped sequences fails.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 2, 4, "dev-d"),
                    finished(GEN, 3, 4, "dev-d", Outcome::Verified),
                ],
            )),
        );
        assert!(row(&frame, "dev-d").is_none());
    }

    #[test]
    fn operation_counter_at_u64_max_is_valid_once_and_never_wraps_or_reenables() {
        const GEN: u64 = 12;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, u64::MAX, "dev-a")])),
        );
        let open = row(&frame, "dev-a").expect("u64::MAX operation is valid");
        assert_eq!(open.operation, u64::MAX);
        assert_eq!(open.state, SendReceiptState::InProgress);

        // Any lower operation (including 1) would wrap/regress and is rejected;
        // the visible non-neutral row is neutralized atomically.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 2, 1, "dev-b")])),
        );
        assert!(row(&frame, "dev-b").is_none());
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        // Reusing MAX for a new operation is equally rejected.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 3, u64::MAX, "dev-b")])),
        );
        assert!(row(&frame, "dev-b").is_none());
        // Late Verified for the neutralized MAX op can never upgrade it.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 4, u64::MAX, "dev-a", Outcome::Verified)],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        assert!(!matches!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(_))
        ));

        // u64::MAX itself can be explicitly Verified; afterwards no further
        // operation exists in the epoch, and a wrapped start retracts the row.
        let mut complete = SendReceiptHost::new();
        let frame = complete.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, u64::MAX, "dev-ok"),
                    finished(GEN, 2, u64::MAX, "dev-ok", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-ok"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        let frame = complete.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 3, 1, "dev-next")])),
        );
        assert!(row(&frame, "dev-next").is_none());
        assert_eq!(
            state_of(&frame, "dev-ok"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::StreamIntegrity
            ))
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
    }

    #[test]
    fn device_capacity_is_bounded_including_terminal_rows_and_dismissed_tombstone_reclaims() {
        const GEN: u64 = 40;
        let running = running(GEN);
        let mut host = SendReceiptHost::with_device_limit(2);
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                    started(GEN, 3, 2, "dev-b"),
                ],
            )),
        );
        assert_eq!(frame.receipts.len(), 2);
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::InProgress)
        );

        // A third distinct device exceeds the bound. Both existing visible rows
        // (including the finished terminal ticket) become neutral, and no third
        // row or partial prefix is tracked.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 4, 3, "dev-c")])),
        );
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-c").is_none());
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::CapacityExceeded
            ))
        );
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::CapacityExceeded
            ))
        );
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        for receipt in &frame.receipts {
            let notice = send_notice(receipt).expect("neutral capacity notice");
            assert_eq!(notice.tone, SendNoticeTone::Neutral);
            assert_eq!(notice.text, NOTICE_TEXT_CAPACITY_EXCEEDED);
            assert_no_positive_wording(notice.text, "capacity overflow");
        }

        // Dismissing a neutral row turns it into a reclaimable hidden tombstone.
        assert!(host.dismiss(GEN, "dev-a", 1));
        assert!(host.dismiss(GEN, "dev-a", 1) == false);
        let frame = host.frame().clone();
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::CapacityExceeded
            ))
        );
        // Cursor advanced past observed sequence 4 to 5. The new device now fits
        // by reclaiming dev-a's closed tombstone; dev-b stays visible neutral.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 5, 4, "dev-c")])),
        );
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-a").is_none());
        let dev_c = row(&frame, "dev-c").expect("reclaimed slot admitted dev-c");
        assert_eq!(dev_c.operation, 4);
        assert_eq!(dev_c.state, SendReceiptState::InProgress);
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::CapacityExceeded
            ))
        );

        // An already tracked device can still supersede its own row at the cap.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 6, 5, "dev-b")])),
        );
        assert_eq!(frame.receipts.len(), 2);
        let dev_b = row(&frame, "dev-b").expect("existing device supersedes");
        assert_eq!(dev_b.operation, 5);
        assert_eq!(dev_b.state, SendReceiptState::InProgress);
        assert_eq!(
            state_of(&frame, "dev-c"),
            Some(SendReceiptState::InProgress)
        );
    }

    #[test]
    fn stopping_and_stopped_retire_immediately_clear_finished_and_neutralize_open_rows() {
        const GEN: u64 = 73;
        let running = running(GEN);
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let stopped = lifecycle_snapshot(LifecyclePhase::Stopped, Some(GEN));
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-done"),
                    finished(GEN, 2, 1, "dev-done", Outcome::Verified),
                    started(GEN, 3, 2, "dev-rejected"),
                    finished(GEN, 4, 2, "dev-rejected", Outcome::PeerRejected),
                    started(GEN, 5, 3, "dev-local"),
                    finished(GEN, 6, 3, "dev-local", Outcome::LocalFailure),
                    started(GEN, 7, 4, "dev-open"),
                    started(GEN, 8, 5, "dev-open-two"),
                ],
            )),
        );
        assert_eq!(frame.receipts.len(), 5);
        assert_eq!(
            state_of(&frame, "dev-done"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert_eq!(
            state_of(&frame, "dev-rejected"),
            Some(SendReceiptState::Finished(Outcome::PeerRejected))
        );
        assert_eq!(
            state_of(&frame, "dev-local"),
            Some(SendReceiptState::Finished(Outcome::LocalFailure))
        );
        assert_eq!(
            state_of(&frame, "dev-open"),
            Some(SendReceiptState::InProgress)
        );
        assert_eq!(
            state_of(&frame, "dev-open-two"),
            Some(SendReceiptState::InProgress)
        );

        // A real Stopping snapshot still has raw Some(GEN); live is None.
        assert_eq!(stopping.generation, Some(GEN));
        // A late batch passed with the Stopping poll is ignored; retirement
        // clears every finished row even Verified and neutralizes open rows.
        let frame = host.apply_poll(
            &stopping,
            Some(batch(
                GEN,
                false,
                vec![
                    finished(GEN, 9, 4, "dev-open", Outcome::Verified),
                    started(GEN, 10, 6, "late-new"),
                ],
            )),
        );
        assert_eq!(frame.generation, None);
        assert_eq!(frame.receipts.len(), 2);
        for (device, operation) in [("dev-open", 4u64), ("dev-open-two", 5u64)] {
            let receipt = row(&frame, device).expect("open row remains as neutral uncertainty");
            assert_eq!(receipt.generation, GEN);
            assert_eq!(receipt.operation, operation);
            assert_eq!(
                receipt.state,
                SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded)
            );
            let notice = send_notice(receipt).expect("neutral generation-ended notice");
            assert_eq!(notice.tone, SendNoticeTone::Neutral);
            assert_eq!(notice.text, NOTICE_TEXT_GENERATION_ENDED);
            assert_no_positive_wording(notice.text, "generation ended");
        }
        for cleared in ["dev-done", "dev-rejected", "dev-local", "late-new"] {
            assert!(
                row(&frame, cleared).is_none(),
                "{cleared} must not remain after generation end"
            );
        }
        assert!(!frame
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));
        assert_eq!(host.frame(), &frame);

        let stopped_frame = host.apply_poll(&stopped, None);
        assert_eq!(stopped_frame.generation, None);
        assert_eq!(stopped_frame.receipts, frame.receipts);

        // Re-reporting the retired numeric generation cannot reattach. Even a
        // raw Running snapshot with that old id and a plausible late batch is
        // ignored; only the neutral open rows remain as warning, never Verified.
        let rebind = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    finished(GEN, 9, 4, "dev-open", Outcome::Verified),
                    started(GEN, 10, 6, "late-new"),
                ],
            )),
        );
        assert_eq!(rebind.generation, Some(GEN));
        assert_eq!(rebind.receipts.len(), 2);
        assert!(rebind.receipts.iter().all(|receipt| receipt.state
            == SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded)));
        assert!(row(&rebind, "late-new").is_none());
        assert!(row(&rebind, "dev-done").is_none());

        // A strictly newer generation binds clean and clears every old row.
        let newer = self::running(74);
        let frame = host.apply_poll(
            &newer,
            Some(batch(74, false, vec![started(74, 1, 1, "dev-new")])),
        );
        assert_eq!(frame.generation, Some(74));
        assert_eq!(frame.receipts.len(), 1);
        let fresh = row(&frame, "dev-new").expect("new generation row");
        assert_eq!(fresh.generation, 74);
        assert_eq!(fresh.operation, 1);
        assert_eq!(fresh.state, SendReceiptState::InProgress);
        assert!(row(&frame, "dev-open").is_none());
        assert!(row(&frame, "dev-done").is_none());

        // A late batch for the retired old generation cannot poison the new one.
        let frame = host.apply_poll(
            &newer,
            Some(batch(
                GEN,
                true,
                vec![
                    started(GEN, 11, 7, "dev-late"),
                    finished(GEN, 12, 7, "dev-late", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(frame.generation, Some(74));
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            state_of(&frame, "dev-new"),
            Some(SendReceiptState::InProgress)
        );
        assert!(row(&frame, "dev-late").is_none());
    }

    #[test]
    fn generation_end_preserves_existing_neutral_reasons_and_turns_only_open_rows_into_ended() {
        const GEN: u64 = 75;
        let running = running(GEN);
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-open")])),
        );
        host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 2, 2, "dev-open-two")])),
        );
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 3, 3, "dev-done"),
                    finished(GEN, 4, 3, "dev-done", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-open"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert_eq!(
            state_of(&frame, "dev-open-two"),
            Some(SendReceiptState::InProgress)
        );
        assert_eq!(
            state_of(&frame, "dev-done"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );

        let frame = host.apply_poll(&stopping, None);
        assert_eq!(frame.generation, None);
        assert_eq!(frame.receipts.len(), 2);
        assert_eq!(
            state_of(&frame, "dev-open"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss)),
            "an already neutral row keeps its original reason"
        );
        assert_eq!(
            state_of(&frame, "dev-open-two"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );
        assert!(
            row(&frame, "dev-done").is_none(),
            "finished rows are cleared on generation end"
        );
    }

    #[test]
    fn real_old_generation_late_verified_batch_never_revives_after_retirement_or_new_epoch() {
        const OLD: u64 = 30;
        let old_running = running(OLD);
        let (publisher, mut subscription) = channel(OLD, 16);
        let mut host = SendReceiptHost::new();
        let old = publisher
            .begin("dev-old")
            .expect("old channel accepts start");
        let frame = host.apply_poll(&old_running, Some(subscription.drain()));
        assert_eq!(
            state_of(&frame, "dev-old"),
            Some(SendReceiptState::InProgress)
        );

        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(OLD));
        let frame = host.apply_poll(&stopping, None);
        assert_eq!(frame.generation, None);
        assert_eq!(
            state_of(&frame, "dev-old"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );

        // A real explicit Verified event arrives only after retirement.
        old.finish(Outcome::Verified);
        let late = subscription.drain();
        assert!(!late.loss);
        assert_eq!(late.generation, OLD);
        assert_eq!(late.events.len(), 1);
        assert!(matches!(
            late.events[0].kind,
            Kind::Finished(Outcome::Verified)
        ));
        let frame = host.apply_poll(&stopping, Some(late));
        assert_eq!(frame.generation, None);
        assert_eq!(frame.receipts.len(), 1);
        let retired = row(&frame, "dev-old").expect("neutral old row remains");
        assert_eq!(retired.operation, 1);
        assert_eq!(
            retired.state,
            SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded)
        );
        assert!(!matches!(retired.state, SendReceiptState::Finished(_)));
        assert_eq!(
            send_notice(retired).expect("neutral old notice").tone,
            SendNoticeTone::Neutral
        );

        // Bind a fresh newer generation; old rows are gone.
        let new_running = running(OLD + 1);
        let frame = host.apply_poll(&new_running, None);
        assert_eq!(frame.generation, Some(OLD + 1));
        assert!(frame.receipts.is_empty());

        // Old subscription can still physically emit a complete Verified pair
        // for the old epoch. Passing it while the new epoch is live is ignored.
        let stale = publisher
            .begin("dev-late")
            .expect("old subscription still alive");
        stale.finish(Outcome::Verified);
        let stale_batch = subscription.drain();
        assert!(!stale_batch.loss);
        assert_eq!(stale_batch.events.len(), 2);
        assert!(stale_batch
            .events
            .iter()
            .all(|event| event.generation == OLD));
        let frame = host.apply_poll(&new_running, Some(stale_batch));
        assert_eq!(frame.generation, Some(OLD + 1));
        assert!(
            frame.receipts.is_empty(),
            "old Verified never enters new epoch"
        );

        // A real current-generation-shaped batch (here synthetic for the fresh
        // subscription contract) projects normally and alone.
        let frame = host.apply_poll(
            &new_running,
            Some(batch(
                OLD + 1,
                false,
                vec![
                    started(OLD + 1, 1, 1, "dev-current"),
                    finished(OLD + 1, 2, 1, "dev-current", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(
            state_of(&frame, "dev-current"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert!(row(&frame, "dev-old").is_none());
        assert!(row(&frame, "dev-late").is_none());
    }

    #[test]
    fn numeric_generation_regression_is_ignored_and_retired_generation_never_reattaches() {
        const GEN: u64 = 10;
        let running10 = running(GEN);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running10,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(host.frame(), "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );

        // An older numeric generation cannot reset or deactivate the live one.
        let regressed = host.apply_poll(
            &running(GEN - 1),
            Some(batch(
                GEN - 1,
                false,
                vec![
                    started(GEN - 1, 1, 1, "dev-a"),
                    finished(GEN - 1, 2, 1, "dev-a", Outcome::PeerRejected),
                ],
            )),
        );
        assert_eq!(regressed.generation, Some(GEN - 1));
        assert!(
            regressed.receipts.is_empty(),
            "rows of the bound epoch are never shown under a regressed live value"
        );
        // Returning to the real live generation finds it live and untouched.
        let restored = host.apply_poll(&running10, None);
        assert_eq!(restored.generation, Some(GEN));
        assert_eq!(
            state_of(&restored, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        // Its contiguous cursor continues at sequence 3; old batch changed nothing.
        let frame = host.apply_poll(
            &running10,
            Some(batch(GEN, false, vec![started(GEN, 3, 2, "dev-a")])),
        );
        let open = row(&frame, "dev-a").expect("next contiguous op accepted");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);

        // Loss retires numeric generation 10 permanently.
        host.apply_poll(
            &lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN)),
            None,
        );
        assert_eq!(
            state_of(host.frame(), "dev-a"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );

        // Older value first, then the retired value itself: neither reattaches.
        let older = host.apply_poll(&running(GEN - 1), None);
        assert_eq!(older.generation, Some(GEN - 1));
        assert!(older.receipts.is_empty());
        let rebind = host.apply_poll(
            &running10,
            Some(batch(
                GEN,
                false,
                vec![
                    finished(GEN, 4, 2, "dev-a", Outcome::Verified),
                    started(GEN, 5, 3, "dev-a"),
                    finished(GEN, 6, 3, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(rebind.generation, Some(GEN));
        assert_eq!(rebind.receipts.len(), 1);
        let still_neutral = row(&rebind, "dev-a").expect("retired neutral row remains");
        assert_eq!(still_neutral.operation, 2);
        assert_eq!(
            still_neutral.state,
            SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded)
        );
        assert!(!rebind
            .receipts
            .iter()
            .any(|receipt| matches!(receipt.state, SendReceiptState::Finished(_))));

        // Only a strictly greater numeric generation starts fresh and clears old rows.
        let newer = running(GEN + 1);
        let frame = host.apply_poll(
            &newer,
            Some(batch(
                GEN + 1,
                false,
                vec![
                    started(GEN + 1, 1, 1, "dev-new"),
                    finished(GEN + 1, 2, 1, "dev-new", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(frame.generation, Some(GEN + 1));
        assert_eq!(frame.receipts.len(), 1);
        let fresh = row(&frame, "dev-new").expect("new epoch row");
        assert_eq!(fresh.generation, GEN + 1);
        assert_eq!(fresh.operation, 1);
        assert_eq!(fresh.state, SendReceiptState::Finished(Outcome::Verified));
        assert!(row(&frame, "dev-a").is_none());
    }

    #[test]
    fn generation_u64_max_wrap_fails_closed_and_needs_a_fresh_host() {
        let max_snapshot = running(u64::MAX);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &max_snapshot,
            Some(batch(
                u64::MAX,
                false,
                vec![
                    started(u64::MAX, 1, 1, "wrap-dev"),
                    finished(u64::MAX, 2, 1, "wrap-dev", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "wrap-dev"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        let stopped = host.apply_poll(
            &lifecycle_snapshot(LifecyclePhase::Stopping, Some(u64::MAX)),
            None,
        );
        assert_eq!(stopped.generation, None);
        assert!(
            stopped.receipts.is_empty(),
            "finished row cleared at generation end"
        );

        // No numeric value is greater than retired u64::MAX: zero, one, MAX-1,
        // and MAX again are all ignored and never reactivate or accept rows.
        for wrapped in [0u64, 1, u64::MAX - 1, u64::MAX] {
            let frame = host.apply_poll(
                &running(wrapped),
                Some(batch(
                    wrapped,
                    false,
                    vec![
                        started(wrapped, 1, 1, "wrap-dev"),
                        finished(wrapped, 2, 1, "wrap-dev", Outcome::Verified),
                    ],
                )),
            );
            assert_eq!(frame.generation, Some(wrapped));
            assert!(
                frame.receipts.is_empty(),
                "generation {wrapped} must not bind after MAX: {frame:?}"
            );
            assert!(host.frame().receipts.is_empty());
        }

        // A genuinely fresh host is the only recovery from a counter wrap.
        let mut fresh = SendReceiptHost::new();
        let frame = fresh.apply_poll(
            &running(0),
            Some(batch(
                0,
                false,
                vec![
                    started(0, 1, 1, "wrap-dev"),
                    finished(0, 2, 1, "wrap-dev", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "wrap-dev"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
    }

    #[test]
    fn dismiss_requires_exact_identity_and_late_finish_never_reopens_a_dismissed_operation() {
        const GEN: u64 = 21;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            send_notice(row(&frame, "dev-a").unwrap()).unwrap().tone,
            SendNoticeTone::Verified
        );

        // Wrong generation, operation, device, spacing or case changes nothing.
        assert!(!host.dismiss(GEN - 1, "dev-a", 1));
        assert!(!host.dismiss(GEN, "dev-a", 999));
        assert!(!host.dismiss(GEN, "dev-b", 1));
        assert!(!host.dismiss(GEN, "dev-a ", 1));
        assert!(!host.dismiss(GEN, "DEV-A", 1));
        assert!(!host.dismiss(GEN, "", 1));
        assert_eq!(
            state_of(host.frame(), "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        // Exact identity dismisses; frame() is updated immediately and once.
        assert!(host.dismiss(GEN, "dev-a", 1));
        assert!(row(host.frame(), "dev-a").is_none());
        assert!(!host.dismiss(GEN, "dev-a", 1));

        // A duplicate old finish is late for a hidden tombstone: ignored, never reopened.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 3, 1, "dev-a", Outcome::Verified)],
            )),
        );
        assert!(frame.receipts.is_empty());
        assert!(host.frame().receipts.is_empty());

        // A genuinely new operation 2 opens normally.
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 4, 2, "dev-a")])),
        );
        let reopened = row(&frame, "dev-a").expect("new operation opens after dismiss");
        assert_eq!(reopened.operation, 2);
        assert_eq!(reopened.state, SendReceiptState::InProgress);

        // Dismissing an in-progress row hides it; its later Unconfirmed finish
        // cannot reopen it. A subsequent operation can.
        assert!(host.dismiss(GEN, "dev-a", 2));
        assert!(host.frame().receipts.is_empty());
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 5, 2, "dev-a", Outcome::Unconfirmed)],
            )),
        );
        assert!(frame.receipts.is_empty());
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 6, 3, "dev-a"),
                    finished(GEN, 7, 3, "dev-a", Outcome::PeerRejected),
                ],
            )),
        );
        let visible = row(&frame, "dev-a").expect("third operation visible");
        assert_eq!(visible.operation, 3);
        assert_eq!(
            visible.state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );
        assert_ne!(send_notice(visible).unwrap().tone, SendNoticeTone::Verified);
        assert!(!host.dismiss(GEN, "dev-b", 1));
        assert!(!host.dismiss(GEN, "dev-a", 2));

        // Replaying a dismissed operation id as Started is rejected by the
        // monotonic operation rule and cannot reopen its tombstone.
        let mut replay = SendReceiptHost::new();
        replay.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-z"),
                    finished(GEN, 2, 1, "dev-z", Outcome::Verified),
                ],
            )),
        );
        assert!(replay.dismiss(GEN, "dev-z", 1));
        let frame = replay.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 3, 1, "dev-z")])),
        );
        assert!(frame.receipts.is_empty());
        assert!(!replay.dismiss(GEN, "dev-z", 1));
        // Cursor resynchronized past sequence 3: fresh op2 at 4/5 recovers.
        let frame = replay.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 4, 2, "dev-z"),
                    finished(GEN, 5, 2, "dev-z", Outcome::Verified),
                ],
            )),
        );
        let fresh = row(&frame, "dev-z").expect("fresh op after replay rejection");
        assert_eq!(fresh.operation, 2);
        assert_eq!(fresh.state, SendReceiptState::Finished(Outcome::Verified));
    }

    #[test]
    fn dismiss_requires_exact_generation_so_old_window_never_closes_fresh_epoch_operation() {
        let running60 = running(60);
        let running61 = running(61);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running60,
            Some(batch(60, false, vec![started(60, 1, 1, "same-device")])),
        );
        assert!(!host.dismiss(59, "same-device", 1));
        assert!(!host.dismiss(62, "same-device", 1));
        assert!(host.dismiss(60, "same-device", 1));
        assert!(host.frame().receipts.is_empty());
        // Its late Verified finish is ignored; tombstone stays hidden.
        let frame = host.apply_poll(
            &running60,
            Some(batch(
                60,
                false,
                vec![finished(60, 2, 1, "same-device", Outcome::Verified)],
            )),
        );
        assert!(frame.receipts.is_empty());

        // Fresh epoch restarts operation numbering at 1 for the same device key.
        let frame = host.apply_poll(
            &running61,
            Some(batch(
                61,
                false,
                vec![
                    started(61, 1, 1, "same-device"),
                    finished(61, 2, 1, "same-device", Outcome::Verified),
                ],
            )),
        );
        let fresh = row(&frame, "same-device").expect("fresh epoch row");
        assert_eq!(fresh.generation, 61);
        assert_eq!(fresh.operation, 1);
        assert_eq!(fresh.state, SendReceiptState::Finished(Outcome::Verified));
        // Old generation window click cannot dismiss new epoch's identical device/op.
        assert!(!host.dismiss(60, "same-device", 1));
        assert!(!host.dismiss(62, "same-device", 1));
        assert!(!host.dismiss(61, "same-device", 2));
        let untouched = row(host.frame(), "same-device").expect("fresh row untouched");
        assert_eq!(untouched.generation, 61);
        assert_eq!(
            untouched.state,
            SendReceiptState::Finished(Outcome::Verified)
        );
        assert!(host.dismiss(61, "same-device", 1));
        assert!(host.frame().receipts.is_empty());
    }

    #[test]
    fn dismiss_after_generation_end_uses_original_generation_for_neutral_rows_only() {
        const GEN: u64 = 30;
        let running = running(GEN);
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-open"),
                    started(GEN, 2, 2, "dev-finished"),
                    finished(GEN, 3, 2, "dev-finished", Outcome::Verified),
                ],
            )),
        );
        let frame = host.apply_poll(&stopping, None);
        assert_eq!(frame.generation, None);
        assert_eq!(
            state_of(&frame, "dev-open"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );
        assert!(row(&frame, "dev-finished").is_none());
        // Wrong generation cannot close old neutral row; exact original id can.
        assert!(!host.dismiss(29, "dev-open", 1));
        assert!(!host.dismiss(31, "dev-open", 1));
        assert!(!host.dismiss(30, "dev-finished", 2));
        assert!(host.dismiss(30, "dev-open", 1));
        assert!(host.frame().receipts.is_empty());
        assert!(!host.dismiss(30, "dev-open", 1));
        // Purely local: no new engine observation can resurrect it.
        let stopped = host.apply_poll(
            &lifecycle_snapshot(LifecyclePhase::Stopped, Some(GEN)),
            None,
        );
        assert!(stopped.receipts.is_empty());
    }

    #[test]
    fn send_and_receive_channel_evidence_never_share_projection_state() {
        const GEN: u64 = 56;
        let running = running(GEN);
        // Local receive channel is used only inside this test to prove isolation.
        let (receive_publisher, mut receive_subscription) =
            hfx_receiver::receive_terminal::channel(GEN, 8);
        let (send_publisher, mut send_subscription) = hfx_receiver::send_terminal::channel(GEN, 8);

        let received = receive_publisher
            .begin("shared-opaque-device")
            .expect("local receive channel has room");
        received.finish(hfx_receiver::receive_terminal::Outcome::Completed);
        let receive_batch = receive_subscription.drain();
        assert!(!receive_batch.loss);
        assert_eq!(receive_batch.events.len(), 2);
        assert!(matches!(
            receive_batch.events[1].kind,
            hfx_receiver::receive_terminal::Kind::Finished(
                hfx_receiver::receive_terminal::Outcome::Completed
            )
        ));

        let sent = send_publisher
            .begin("shared-opaque-device")
            .expect("send channel has room");
        let send_batch = send_subscription.drain();
        assert!(!send_batch.loss);
        assert_eq!(send_batch.events.len(), 1);
        assert!(send_batch
            .events
            .iter()
            .all(|event| event.device == "shared-opaque-device"));

        // Only the send batch is admissible to SendReceiptHost. The local
        // receive Completed evidence for the same generation/device is not
        // visible to it in any form: the send operation is still InProgress.
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(&running, Some(send_batch));
        assert_eq!(frame.receipts.len(), 1);
        let open = row(&frame, "shared-opaque-device").expect("send row only");
        assert_eq!(open.operation, 1);
        assert_eq!(open.state, SendReceiptState::InProgress);
        assert!(send_notice(open).is_none());

        // Explicit send PeerRejected is projected as failure even though the
        // local receive channel reported its own positive outcome.
        sent.finish(Outcome::PeerRejected);
        let frame = host.apply_poll(&running, Some(send_subscription.drain()));
        let closed = row(&frame, "shared-opaque-device").expect("send row still visible");
        assert_eq!(
            closed.state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );
        let notice = send_notice(closed).expect("failure notice");
        assert_eq!(notice.tone, SendNoticeTone::Failure);
        assert_ne!(notice.tone, SendNoticeTone::Verified);
        assert!(!notice.text.contains("发送完成"));
        assert_no_positive_wording(notice.text, "send peer rejected with receive positive");

        // Draining the independent receive channel again neither changes the
        // host frame nor manufactures any send event.
        let before = host.frame().clone();
        let idle_receive = receive_subscription.drain();
        assert!(idle_receive.events.is_empty());
        assert!(!idle_receive.loss);
        assert_eq!(host.frame(), &before);
        assert_eq!(host.frame().receipts.len(), 1);
        assert_eq!(
            host.frame().receipts[0].state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );
    }

    #[test]
    fn device_keys_are_exact_full_and_opaque_and_frame_rows_are_ordered_by_key() {
        const GEN: u64 = 3;
        let running = running(GEN);
        let trailing = "ADB-SERIAL-usb:1 ";
        let plain = "ADB-SERIAL-usb:1";
        let mixed = "adb-serial-usb:1";
        let network = "192.168.3.117:5740";
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, trailing),
                    started(GEN, 2, 2, plain),
                    started(GEN, 3, 3, mixed),
                    started(GEN, 4, 4, network),
                ],
            )),
        );
        assert_eq!(
            frame.receipts.len(),
            4,
            "case/space variants are distinct opaque keys"
        );
        for device in [trailing, plain, mixed, network] {
            let receipt = row(&frame, device).expect("exact full key present");
            assert_eq!(receipt.device, device);
            assert_eq!(receipt.state, SendReceiptState::InProgress);
        }
        assert!(row(&frame, "ADB-SERIAL-usb:1  ").is_none());
        assert!(row(&frame, "adb-serial-usb:1 ").is_none());
        assert_eq!(row(&frame, trailing).unwrap().operation, 1);
        assert_eq!(row(&frame, plain).unwrap().operation, 2);
        assert_eq!(row(&frame, mixed).unwrap().operation, 3);
        assert_eq!(row(&frame, network).unwrap().operation, 4);
        let rendered: Vec<&str> = frame.receipts.iter().map(|r| r.device.as_str()).collect();
        let mut expected = vec![trailing, plain, mixed, network];
        expected.sort_unstable();
        assert_eq!(rendered, expected, "rows are ordered by opaque device key");

        // Finishing just one exact key never touches its case/space neighbours.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 5, 2, plain, Outcome::PeerRejected)],
            )),
        );
        assert_eq!(
            state_of(&frame, plain),
            Some(SendReceiptState::Finished(Outcome::PeerRejected))
        );
        for untouched in [trailing, mixed, network] {
            assert_eq!(
                state_of(&frame, untouched),
                Some(SendReceiptState::InProgress),
                "{untouched:?}"
            );
        }
    }

    fn expected_notice(
        generation: u64,
        operation: u64,
        device: &str,
        tone: SendNoticeTone,
        text: &'static str,
    ) -> SendNotice {
        SendNotice {
            generation,
            operation,
            device: device.to_owned(),
            tone,
            text,
        }
    }

    #[test]
    fn clean_batch_keeps_finished_notice_even_when_later_started_overwrites_frame_row() {
        const GEN: u64 = 101;
        const DEV: &str = "dev-overwrite";
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        assert_eq!(host.dropped_notices(), 0);
        assert!(host.take_notices().is_empty());

        // The whole real history is one clean batch: op1 reaches Verified, then
        // op2 starts for the same device before the UI takes anything. The
        // latest-row frame can only show op2, but op1's Verified notice was
        // already persisted when that committed transition happened.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, DEV),
                    finished(GEN, 2, 1, DEV, Outcome::Verified),
                    started(GEN, 3, 2, DEV),
                ],
            )),
        );
        assert_eq!(frame.generation, Some(GEN));
        assert_eq!(
            frame.receipts.len(),
            1,
            "frame keeps latest row per device only"
        );
        let open = row(&frame, DEV).expect("op2 row visible");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);
        assert!(send_notice(open).is_none());

        // A later poll before the UI takes must neither lose nor duplicate op1.
        let next = host.apply_poll(&running, None);
        assert_eq!(next, frame);
        assert_eq!(host.frame().receipts.len(), 1);
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                1,
                DEV,
                SendNoticeTone::Verified,
                NOTICE_TEXT_VERIFIED
            )]
        );
        assert!(host.take_notices().is_empty(), "take does not replay");
        host.apply_poll(&running, None);
        assert!(
            host.take_notices().is_empty(),
            "idle polls never reconstruct notices from the latest frame"
        );
        assert_eq!(host.dropped_notices(), 0);

        // op2's own later outcome is a new real transition with one new notice.
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![finished(GEN, 4, 2, DEV, Outcome::PeerRejected)],
            )),
        );
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                2,
                DEV,
                SendNoticeTone::Failure,
                NOTICE_TEXT_PEER_REJECTED
            )]
        );
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn clean_batch_emits_all_completions_in_event_order_even_when_rows_are_superseded() {
        const GEN: u64 = 102;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        // Finish events are deliberately out of operation order, and op1/op3
        // are superseded by later Started events in this very same batch.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                    started(GEN, 3, 2, "dev-a"),
                    started(GEN, 4, 3, "dev-b"),
                    finished(GEN, 5, 3, "dev-b", Outcome::LocalFailure),
                    finished(GEN, 6, 2, "dev-a", Outcome::PeerRejected),
                    started(GEN, 7, 4, "dev-b"),
                    started(GEN, 8, 5, "dev-c"),
                    finished(GEN, 9, 5, "dev-c", Outcome::VerificationFailed),
                ],
            )),
        );
        // Frame shows only the latest row for each device.
        assert_eq!(frame.receipts.len(), 3);
        let dev_a = row(&frame, "dev-a").expect("latest dev-a row");
        assert_eq!(dev_a.operation, 2);
        assert_eq!(
            dev_a.state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );
        let dev_b = row(&frame, "dev-b").expect("latest dev-b row");
        assert_eq!(dev_b.operation, 4);
        assert_eq!(dev_b.state, SendReceiptState::InProgress);
        let dev_c = row(&frame, "dev-c").expect("latest dev-c row");
        assert_eq!(dev_c.operation, 5);
        assert_eq!(
            dev_c.state,
            SendReceiptState::Finished(Outcome::VerificationFailed)
        );

        // All four real completions survive in exact event occurrence order,
        // including op1/op3 whose rows were overwritten within the same batch.
        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(
                    GEN,
                    1,
                    "dev-a",
                    SendNoticeTone::Verified,
                    NOTICE_TEXT_VERIFIED
                ),
                expected_notice(
                    GEN,
                    3,
                    "dev-b",
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_LOCAL_FAILURE
                ),
                expected_notice(
                    GEN,
                    2,
                    "dev-a",
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_PEER_REJECTED
                ),
                expected_notice(
                    GEN,
                    5,
                    "dev-c",
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_VERIFICATION_FAILED
                ),
            ]
        );
        assert!(host.take_notices().is_empty());
        assert_eq!(host.dropped_notices(), 0);
    }

    #[test]
    fn sequential_same_device_operations_accumulate_every_terminal_notice_until_taken() {
        const GEN: u64 = 103;
        const DEV: &str = "dev-accumulate";
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let mut sequence = 1u64;
        let mut expected = Vec::new();
        for (index, outcome) in ALL_OUTCOMES.into_iter().enumerate() {
            let operation = index as u64 + 1;
            let frame = host.apply_poll(
                &running,
                Some(batch(
                    GEN,
                    false,
                    vec![
                        started(GEN, sequence, operation, DEV),
                        finished(GEN, sequence + 1, operation, DEV, outcome),
                    ],
                )),
            );
            sequence += 2;
            let current = row(&frame, DEV).expect("latest operation visible");
            assert_eq!(current.operation, operation);
            assert_eq!(current.state, SendReceiptState::Finished(outcome));
            let (tone, text) = match outcome {
                Outcome::Verified => (SendNoticeTone::Verified, NOTICE_TEXT_VERIFIED),
                Outcome::PeerRejected => (SendNoticeTone::Failure, NOTICE_TEXT_PEER_REJECTED),
                Outcome::VerificationFailed => {
                    (SendNoticeTone::Failure, NOTICE_TEXT_VERIFICATION_FAILED)
                }
                Outcome::LocalFailure => (SendNoticeTone::Failure, NOTICE_TEXT_LOCAL_FAILURE),
                Outcome::Interrupted => (SendNoticeTone::Neutral, NOTICE_TEXT_INTERRUPTED),
                Outcome::Unconfirmed => (SendNoticeTone::Neutral, NOTICE_TEXT_UNCONFIRMED),
            };
            expected.push(expected_notice(GEN, operation, DEV, tone, text));
            assert_eq!(host.dropped_notices(), 0);
            // Deliberately do not take between polls: the next Started will
            // overwrite this Finished row in the frame.
        }
        let frame = host.frame().clone();
        assert_eq!(frame.receipts.len(), 1);
        assert_eq!(frame.receipts[0].operation, 6);
        assert_eq!(
            frame.receipts[0].state,
            SendReceiptState::Finished(Outcome::Unconfirmed)
        );
        assert_eq!(host.take_notices(), expected);
        assert_eq!(host.take_notices(), Vec::<SendNotice>::new());
        host.apply_poll(&running, None);
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn lossy_after_finished_emits_original_result_then_neutral_correction_and_lossy_starts_notify()
    {
        const GEN: u64 = 104;
        const DEV: &str = "dev-downgrade";
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, DEV),
                    finished(GEN, 2, 1, DEV, Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, DEV),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );

        // Lossy evidence retracts the Finished row. The original real Verified
        // notice remains first; a new neutral correction is appended after it.
        let frame = host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        assert_eq!(
            state_of(&frame, DEV),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(GEN, 1, DEV, SendNoticeTone::Verified, NOTICE_TEXT_VERIFIED),
                expected_notice(GEN, 1, DEV, SendNoticeTone::Neutral, NOTICE_TEXT_LOSS),
            ]
        );
        assert!(host.take_notices().is_empty());

        // Repeating a lossy batch against an already-neutral row is not a new
        // state change and emits no duplicate correction.
        host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        assert!(host.take_notices().is_empty());

        // A fresh operation can still finish explicitly; its original Failure
        // notice precedes later lossy corrections, and accepted lossy Started
        // events open only neutral StreamLoss rows that each notify once.
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 3, 2, DEV),
                    finished(GEN, 4, 2, DEV, Outcome::PeerRejected),
                ],
            )),
        );
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, true, vec![started(GEN, 5, 3, DEV)])),
        );
        assert_eq!(
            state_of(&frame, DEV),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(
                    GEN,
                    2,
                    DEV,
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_PEER_REJECTED
                ),
                expected_notice(GEN, 2, DEV, SendNoticeTone::Neutral, NOTICE_TEXT_LOSS),
                expected_notice(GEN, 3, DEV, SendNoticeTone::Neutral, NOTICE_TEXT_LOSS),
            ]
        );
        assert!(host.take_notices().is_empty());
        assert_eq!(host.dropped_notices(), 0);
    }

    #[test]
    fn rejected_clean_batch_drops_staged_notices_and_only_neutralizes_real_committed_rows() {
        const GEN: u64 = 105;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        let frame = host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 1, 1, "dev-a")])),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::InProgress)
        );
        assert!(
            host.take_notices().is_empty(),
            "normal Started is not a notice"
        );

        // Staged prefix looks valid: op1 Finished(Verified) then op2 Started.
        // The final event claims unstarted op3 and rejects the whole batch.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                    started(GEN, 3, 2, "dev-a"),
                    finished(GEN, 4, 3, "dev-a", Outcome::Verified),
                ],
            )),
        );
        // No staged row/op or staged Verified notice leaks. Only the actual
        // previously committed InProgress row is neutralized.
        assert_eq!(frame.receipts.len(), 1);
        let row_a = row(&frame, "dev-a").expect("actual old row remains");
        assert_eq!(row_a.operation, 1, "staged op2 was not committed");
        assert_eq!(
            row_a.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity)
        );
        let notices = host.take_notices();
        assert_eq!(
            notices,
            vec![expected_notice(
                GEN,
                1,
                "dev-a",
                SendNoticeTone::Neutral,
                NOTICE_TEXT_INTEGRITY
            )]
        );
        assert!(notices
            .iter()
            .all(|notice| notice.tone != SendNoticeTone::Verified));

        // Cursor resynchronized past observed sequence 4. Fresh op2 recovers.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 5, 2, "dev-a"),
                    finished(GEN, 6, 2, "dev-a", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                2,
                "dev-a",
                SendNoticeTone::Verified,
                NOTICE_TEXT_VERIFIED
            )]
        );

        // Now downgrade an actually committed Finished row via rejection. The
        // staged new device never commits and produces no notice of its own;
        // only the real old Finished row receives one neutral correction.
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 7, 3, "dev-staged-only"),
                    finished(GEN, 8, 3, "dev-other", Outcome::Verified),
                ],
            )),
        );
        assert!(row(&frame, "dev-staged-only").is_none());
        let corrected = row(&frame, "dev-a").expect("old finished row corrected");
        assert_eq!(corrected.operation, 2);
        assert_eq!(
            corrected.state,
            SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity)
        );
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                2,
                "dev-a",
                SendNoticeTone::Neutral,
                NOTICE_TEXT_INTEGRITY
            )]
        );
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn generation_end_notifies_only_real_open_rows_and_clears_finished_without_reemitting() {
        const GEN: u64 = 106;
        let running = running(GEN);
        let stopping = lifecycle_snapshot(LifecyclePhase::Stopping, Some(GEN));
        let stopped = lifecycle_snapshot(LifecyclePhase::Stopped, Some(GEN));
        let mut host = SendReceiptHost::new();
        // op1 opens, then is neutralized by an empty lossy batch (one real
        // neutral notice). It stays Uncertain(StreamLoss).
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![started(GEN, 1, 1, "dev-neutral-open")],
            )),
        );
        host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        // op2 opens and remains open.
        host.apply_poll(
            &running,
            Some(batch(GEN, false, vec![started(GEN, 2, 2, "dev-open")])),
        );
        // op3 finishes explicitly Verified (one Finished notice).
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 3, 3, "dev-done"),
                    finished(GEN, 4, 3, "dev-done", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(frame.receipts.len(), 3);

        // Stopping ends the active epoch: only InProgress dev-open changes (to
        // GenerationEnded). dev-done Finished is cleared silently; already
        // neutral dev-neutral-open is not notified again.
        let frame = host.apply_poll(&stopping, None);
        assert_eq!(frame.generation, None);
        assert_eq!(frame.receipts.len(), 2);
        assert!(row(&frame, "dev-done").is_none());
        assert_eq!(
            state_of(&frame, "dev-neutral-open"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert_eq!(
            state_of(&frame, "dev-open"),
            Some(SendReceiptState::Uncertain(
                SendUncertainReason::GenerationEnded
            ))
        );
        // Repeating the ended/stopped ticks is idempotent and adds nothing.
        let repeated = host.apply_poll(&stopped, None);
        assert_eq!(repeated.receipts, frame.receipts);
        host.apply_poll(&stopped, None);

        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(
                    GEN,
                    1,
                    "dev-neutral-open",
                    SendNoticeTone::Neutral,
                    NOTICE_TEXT_LOSS
                ),
                expected_notice(
                    GEN,
                    3,
                    "dev-done",
                    SendNoticeTone::Verified,
                    NOTICE_TEXT_VERIFIED
                ),
                expected_notice(
                    GEN,
                    2,
                    "dev-open",
                    SendNoticeTone::Neutral,
                    NOTICE_TEXT_GENERATION_ENDED
                ),
            ]
        );
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn direct_bind_to_newer_generation_ends_old_open_rows_before_new_generation_notices() {
        const OLD: u64 = 110;
        const NEW: u64 = 111;
        let old_running = running(OLD);
        let new_running = running(NEW);
        let mut host = SendReceiptHost::new();
        let old_frame = host.apply_poll(
            &old_running,
            Some(batch(
                OLD,
                false,
                vec![
                    started(OLD, 1, 1, "dev-open-in-old"),
                    started(OLD, 2, 2, "dev-old-done"),
                    finished(OLD, 3, 2, "dev-old-done", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(old_frame.receipts.len(), 2);
        assert_eq!(
            state_of(&old_frame, "dev-open-in-old"),
            Some(SendReceiptState::InProgress)
        );
        assert_eq!(
            state_of(&old_frame, "dev-old-done"),
            Some(SendReceiptState::Finished(Outcome::Verified))
        );

        // No Stopping tick intervenes: the very next poll is the newer Running
        // generation with its own batch. The old active epoch is retired first.
        let new_frame = host.apply_poll(
            &new_running,
            Some(batch(
                NEW,
                false,
                vec![
                    started(NEW, 1, 1, "dev-new-a"),
                    finished(NEW, 2, 1, "dev-new-a", Outcome::LocalFailure),
                    started(NEW, 3, 2, "dev-new-b"),
                ],
            )),
        );
        assert_eq!(new_frame.generation, Some(NEW));
        assert_eq!(new_frame.receipts.len(), 2);
        assert!(row(&new_frame, "dev-open-in-old").is_none());
        assert!(row(&new_frame, "dev-old-done").is_none());
        let new_a = row(&new_frame, "dev-new-a").expect("new finished row");
        assert_eq!(new_a.generation, NEW);
        assert_eq!(new_a.operation, 1);
        assert_eq!(
            new_a.state,
            SendReceiptState::Finished(Outcome::LocalFailure)
        );
        let new_b = row(&new_frame, "dev-new-b").expect("new open row");
        assert_eq!(new_b.operation, 2);
        assert_eq!(new_b.state, SendReceiptState::InProgress);

        // Occurrence order: old Finished notice (earned earlier), old open row's
        // GenerationEnded notice (retired by direct bind), then new-gen notice.
        // The old Finished row is cleared silently and emits no neutral notice.
        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(
                    OLD,
                    2,
                    "dev-old-done",
                    SendNoticeTone::Verified,
                    NOTICE_TEXT_VERIFIED
                ),
                expected_notice(
                    OLD,
                    1,
                    "dev-open-in-old",
                    SendNoticeTone::Neutral,
                    NOTICE_TEXT_GENERATION_ENDED
                ),
                expected_notice(
                    NEW,
                    1,
                    "dev-new-a",
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_LOCAL_FAILURE
                ),
            ]
        );
        assert!(host.take_notices().is_empty());
        assert_eq!(host.dropped_notices(), 0);
    }

    #[test]
    fn dismiss_removes_exact_untaken_op_notices_including_corrections_but_not_taken_ones() {
        const GEN: u64 = 120;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        // op1 dev-a finishes Verified; its notice must remain pending even after
        // op2 supersedes the row.
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 1, 1, "dev-a"),
                    finished(GEN, 2, 1, "dev-a", Outcome::Verified),
                ],
            )),
        );
        // op2 dev-a finishes LocalFailure, then a lossy empty batch retracts it
        // to Uncertain(StreamLoss), producing a neutral correction.
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 3, 2, "dev-a"),
                    finished(GEN, 4, 2, "dev-a", Outcome::LocalFailure),
                ],
            )),
        );
        let frame = host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        assert_eq!(
            state_of(&frame, "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        // Pending now: [Verified op1, Failure op2, neutral correction op2].
        // Wrong generation/device/operation must not retract anything.
        assert!(!host.dismiss(GEN - 1, "dev-a", 2));
        assert!(!host.dismiss(GEN, "dev-b", 2));
        assert!(!host.dismiss(GEN, "dev-a", 1));
        assert!(!host.dismiss(GEN, "dev-a ", 2));
        assert_eq!(
            state_of(host.frame(), "dev-a"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        // Exact dismiss removes every untaken notice for op2 (original Failure
        // and its neutral correction) while op1's earlier pending notice stays.
        assert!(host.dismiss(GEN, "dev-a", 2));
        assert!(row(host.frame(), "dev-a").is_none());
        assert!(!host.dismiss(GEN, "dev-a", 2));
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                1,
                "dev-a",
                SendNoticeTone::Verified,
                NOTICE_TEXT_VERIFIED
            )]
        );
        assert!(host.take_notices().is_empty());

        // Phase B: deliver op3 dev-b Verified first, then lossy downgrades the
        // row and queues a new neutral correction. Dismiss retracts only the
        // still-pending correction; the already delivered notice is immutable.
        host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, 5, 3, "dev-b"),
                    finished(GEN, 6, 3, "dev-b", Outcome::Verified),
                ],
            )),
        );
        let delivered = host.take_notices();
        let original = expected_notice(
            GEN,
            3,
            "dev-b",
            SendNoticeTone::Verified,
            NOTICE_TEXT_VERIFIED,
        );
        assert_eq!(delivered, vec![original.clone()]);
        let frame = host.apply_poll(&running, Some(batch(GEN, true, Vec::new())));
        assert_eq!(
            state_of(&frame, "dev-b"),
            Some(SendReceiptState::Uncertain(SendUncertainReason::StreamLoss))
        );
        assert!(host.dismiss(GEN, "dev-b", 3));
        assert!(row(host.frame(), "dev-b").is_none());
        assert!(
            host.take_notices().is_empty(),
            "the untaken correction for the dismissed op is removed"
        );
        assert_eq!(
            delivered,
            vec![original],
            "taken notices cannot be retracted"
        );
        // Other exact identities do not reappear or get removed retroactively.
        assert!(!host.dismiss(GEN, "dev-b", 3));
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn new_generation_keeps_old_pending_notices_and_old_late_batches_add_none() {
        const OLD: u64 = 130;
        const NEW: u64 = 131;
        let old_running = running(OLD);
        let new_running = running(NEW);
        let mut host = SendReceiptHost::new();
        host.apply_poll(
            &old_running,
            Some(batch(
                OLD,
                false,
                vec![
                    started(OLD, 1, 1, "dev-old"),
                    finished(OLD, 2, 1, "dev-old", Outcome::Verified),
                ],
            )),
        );
        // Do not take yet. Switching to a newer generation clears the old
        // Finished frame row but never discards its undelivered Verified notice.
        let swapped = host.apply_poll(&new_running, None);
        assert_eq!(swapped.generation, Some(NEW));
        assert!(swapped.receipts.is_empty());
        let current = host.apply_poll(
            &new_running,
            Some(batch(
                NEW,
                false,
                vec![
                    started(NEW, 1, 1, "dev-new"),
                    finished(NEW, 2, 1, "dev-new", Outcome::LocalFailure),
                ],
            )),
        );
        assert_eq!(current.generation, Some(NEW));
        assert_eq!(current.receipts.len(), 1);
        assert_eq!(
            state_of(&current, "dev-new"),
            Some(SendReceiptState::Finished(Outcome::LocalFailure))
        );

        // Late old clean Verified and old lossy batches are ignored completely:
        // they alter neither the new-generation frame nor its notice outbox.
        let stale_clean = host.apply_poll(
            &new_running,
            Some(batch(
                OLD,
                false,
                vec![
                    started(OLD, 3, 2, "dev-late"),
                    finished(OLD, 4, 2, "dev-late", Outcome::Verified),
                ],
            )),
        );
        assert_eq!(stale_clean, current);
        let stale_lossy = host.apply_poll(
            &new_running,
            Some(batch(OLD, true, vec![started(OLD, 5, 3, "dev-late-2")])),
        );
        assert_eq!(stale_lossy, current);

        assert_eq!(
            host.take_notices(),
            vec![
                expected_notice(
                    OLD,
                    1,
                    "dev-old",
                    SendNoticeTone::Verified,
                    NOTICE_TEXT_VERIFIED
                ),
                expected_notice(
                    NEW,
                    1,
                    "dev-new",
                    SendNoticeTone::Failure,
                    NOTICE_TEXT_LOCAL_FAILURE
                ),
            ]
        );
        assert!(host.take_notices().is_empty());
        assert_eq!(host.dropped_notices(), 0);
    }

    #[test]
    fn pending_notice_outbox_is_bounded_preserves_oldest_and_counts_dropped() {
        const GEN: u64 = 140;
        let running = running(GEN);
        let mut host = SendReceiptHost::new();
        assert_eq!(MAX_PENDING_SEND_NOTICES, 4096);
        assert_eq!(host.dropped_notices(), 0);
        let total = MAX_PENDING_SEND_NOTICES + 3;
        let mut events = Vec::with_capacity(total * 2);
        let mut sequence = 1u64;
        for operation in 1..=total as u64 {
            events.push(started(GEN, sequence, operation, "dev-flood"));
            sequence += 1;
            events.push(finished(
                GEN,
                sequence,
                operation,
                "dev-flood",
                Outcome::Verified,
            ));
            sequence += 1;
        }
        let frame = host.apply_poll(&running, Some(batch(GEN, false, events)));
        let last = row(&frame, "dev-flood").expect("latest operation row");
        assert_eq!(last.operation, total as u64);
        assert_eq!(last.state, SendReceiptState::Finished(Outcome::Verified));
        assert_eq!(
            host.dropped_notices(),
            3,
            "only the three newest incoming notices were refused"
        );

        let notices = host.take_notices();
        assert_eq!(notices.len(), MAX_PENDING_SEND_NOTICES);
        for (index, notice) in notices.iter().enumerate() {
            assert_eq!(notice.generation, GEN);
            assert_eq!(
                notice.operation,
                index as u64 + 1,
                "oldest notices preserved FIFO"
            );
            assert_eq!(notice.device, "dev-flood");
            assert_eq!(notice.tone, SendNoticeTone::Verified);
            assert_eq!(notice.text, NOTICE_TEXT_VERIFIED);
        }
        // Taking empties the queue but never resets the cumulative drop counter.
        assert!(host.take_notices().is_empty());
        assert_eq!(host.dropped_notices(), 3);
        assert_eq!(host.dropped_notices(), 3);

        // With room again, a new real outcome is accepted normally while the
        // cumulative dropped counter persists.
        let next_operation = total as u64 + 1;
        let frame = host.apply_poll(
            &running,
            Some(batch(
                GEN,
                false,
                vec![
                    started(GEN, sequence, next_operation, "dev-flood"),
                    finished(
                        GEN,
                        sequence + 1,
                        next_operation,
                        "dev-flood",
                        Outcome::PeerRejected,
                    ),
                ],
            )),
        );
        let current = row(&frame, "dev-flood").expect("new operation visible");
        assert_eq!(current.operation, next_operation);
        assert_eq!(
            current.state,
            SendReceiptState::Finished(Outcome::PeerRejected)
        );
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                next_operation,
                "dev-flood",
                SendNoticeTone::Failure,
                NOTICE_TEXT_PEER_REJECTED
            )]
        );
        assert_eq!(host.dropped_notices(), 3);
        assert!(host.take_notices().is_empty());
    }

    #[test]
    fn real_channel_same_device_supersession_and_drop_deliver_every_notice_once() {
        const GEN: u64 = 150;
        const DEV: &str = "real-outbox-device";
        let running = running(GEN);
        let (publisher, mut subscription) = channel(GEN, 32);
        let mut host = SendReceiptHost::new();

        // op1 real Verified + op2 real Started are drained together before the
        // host first sees this device. The frame shows only op2, while op1's
        // real terminal notice is retained in the persistent outbox.
        let first = publisher.begin(DEV).expect("channel has room for op1");
        first.finish(Outcome::Verified);
        let second = publisher.begin(DEV).expect("channel has room for op2");
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 3);
        assert!(matches!(drained.events[0].kind, Kind::Started));
        assert!(matches!(
            drained.events[1].kind,
            Kind::Finished(Outcome::Verified)
        ));
        assert!(matches!(drained.events[2].kind, Kind::Started));
        let frame = host.apply_poll(&running, Some(drained));
        assert_eq!(frame.receipts.len(), 1);
        let open = row(&frame, DEV).expect("latest op2 row only");
        assert_eq!(open.operation, 2);
        assert_eq!(open.state, SendReceiptState::InProgress);
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                1,
                DEV,
                SendNoticeTone::Verified,
                NOTICE_TEXT_VERIFIED
            )]
        );
        assert!(host.take_notices().is_empty());

        // op2 real LocalFailure + op3 real Started arrive together. op2 keeps
        // its own Failure notice even though op3 immediately supersedes the row.
        second.finish(Outcome::LocalFailure);
        let third = publisher.begin(DEV).expect("channel has room for op3");
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 2);
        assert!(matches!(
            drained.events[0].kind,
            Kind::Finished(Outcome::LocalFailure)
        ));
        assert!(matches!(drained.events[1].kind, Kind::Started));
        let frame = host.apply_poll(&running, Some(drained));
        let open = row(&frame, DEV).expect("op3 row visible");
        assert_eq!(open.operation, 3);
        assert_eq!(open.state, SendReceiptState::InProgress);
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                2,
                DEV,
                SendNoticeTone::Failure,
                NOTICE_TEXT_LOCAL_FAILURE
            )]
        );
        assert!(host.take_notices().is_empty());

        // Dropping the real unfinished op3 receipt emits Unconfirmed, never
        // Verified, and is delivered exactly once as a neutral notice.
        drop(third);
        let drained = subscription.drain();
        assert!(!drained.loss);
        assert_eq!(drained.events.len(), 1);
        assert!(matches!(
            drained.events[0].kind,
            Kind::Finished(Outcome::Unconfirmed)
        ));
        let frame = host.apply_poll(&running, Some(drained));
        let closed = row(&frame, DEV).expect("op3 Finished(Unconfirmed) visible");
        assert_eq!(closed.operation, 3);
        assert_eq!(
            closed.state,
            SendReceiptState::Finished(Outcome::Unconfirmed)
        );
        assert_eq!(
            host.take_notices(),
            vec![expected_notice(
                GEN,
                3,
                DEV,
                SendNoticeTone::Neutral,
                NOTICE_TEXT_UNCONFIRMED
            )]
        );
        assert!(host.take_notices().is_empty());
        host.apply_poll(&running, None);
        assert!(host.take_notices().is_empty(), "idle poll does not replay");
        assert_eq!(host.dropped_notices(), 0);
    }
}
