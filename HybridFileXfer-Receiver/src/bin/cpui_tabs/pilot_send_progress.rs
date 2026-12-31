//! Pure CPUI projection for per-round computer-to-phone progress telemetry plus
//! its controlled native-window adapter (read-only progress; pause/resume and
//! M4c cancel-confirm/one-shot cancel are explicit guarded intents only).
//!
//! The monitor section below is deliberately UI-neutral and side-effect free: it
//! performs no I/O, reads no real control flag, owns no thread/timer and never
//! touches the legacy process-global receiver::PROGRESS or control::SEND_TARGET.
//! The adapter appended at the end projects active snapshots into the existing
//! TransferView and manages independent local windows. Pause/resume and cancel
//! are independent typed intents offered only when their separate pure guards
//! allow the exact unique active send round. Cancel only opens an independent
//! one-shot confirmation; after acceptance all controls are withdrawn into a
//! neutral non-terminal interrupting status. It never directly changes control
//! flags and never creates a terminal outcome. The caller
//! injects the lifecycle snapshot and paused; paused must be sampled on every
//! poll, including polls with no batch, so that pause/resume baseline changes
//! are observed even when no Progress event arrives in that tick.
//!
//! The only input is the real hfx_receiver::send_progress::Batch drained from
//! one engine generation. Each real round is stored under its own positive
//! round_id with its immutable Started plan, latest cumulative sample and
//! independent speed state. written_bytes means bytes this PC wrote/flushed to
//! the local socket, never proof of phone disk contents or verification.
//! resumed_bytes is the phone's pre-existing baseline and is displayed only as
//! a separate completion credit. Raw bytes reaching/crossing the plan and a
//! neutral telemetry Stopped are never success or failure; authoritative
//! terminal outcomes remain the M3b send_terminal notices.
//!
//! ## Loss and integrity
//! * A matching-generation batch with loss == true makes every active round
//!   loss_uncertain. Real cumulative samples in that batch are still applied
//!   (they contain all bytes written so far), but no completeness is claimed.
//! * The next clean, valid Progress for a round clears that round's uncertainty
//!   because a cumulative clean sample subsumes omitted earlier samples. A
//!   clean Started/Stopped does not clear another round's flag.
//! * An unknown round in a lossy batch is ignored: its Started may have been
//!   the dropped event. Unknown rounds in a clean batch are integrity errors.
//! * Clean batches must be contiguous in sequence. After a reported loss the
//!   next observed sequence may have one gap, then contiguity is required
//!   again. A malformed batch is rejected atomically; every active round is
//!   marked uncertain and the sequence cursor resynchronizes past the highest
//!   positive current-generation sequence observed, so a later clean cumulative
//!   Progress can recover. A final Stopped lost to loss cannot be inferred:
//!   the host calls retire_round/retire_all when control::sending() ends.
//!
//! ## Authority terminal tombstones (M4d)
//! Only explicit caller retirement of real authority terminals records
//! bounded tombstones: SendProgressMonitor::retire_round (the per-round path
//! used by the real end-of-operation notices) and retire_all for the
//! still-active rows it actually retires. A tombstone is keyed by the exact
//! (round_id, device) identity inside the current generation epoch and is
//! never a send result or a visible row. It does not require the round's
//! telemetry to have been seen yet: if the authority terminal arrives before
//! the round's Started is drained, a later Started for that exact identity is
//! ignored neutrally, so it can neither create nor resurrect a RoundRecord and
//! never appears in frame.rounds or active_snapshots. Late Progress/Stopped
//! (clean or lossy) for the exact tombstone are neutral too and never rewrite
//! a preserved neutral end marker. A real, structurally valid event for the
//! exact tombstone still consumes its sequence like other neutral late events.
//! A wrong device, an illegal generation/sequence or a malformed Started plan
//! is still rejected atomically. A telemetry Stopped is not an authority
//! terminal and never buries a tombstone.
//!
//! Each epoch keeps at most SEND_PROGRESS_TOMBSTONE_CAPACITY (1024) exact
//! tombstones in burial order. Re-burying a remembered key is idempotent and
//! keeps its position. When full, burying a new distinct key evicts the
//! oldest tombstone, so the most recently buried 1024 identities are kept;
//! normal generations have far fewer rounds. An evicted identity that still
//! has a retained RoundRecord keeps that record and its duplicate Started is
//! rejected as before; an evicted unseen identity falls back to the pre-M4d
//! behavior. A strictly newer generation binding or reset clears all
//! tombstones, and leaving Running never revives old late batches.
//!
//! ## Generation / round isolation
//! * Only Running with Some(generation) is live. A strictly newer live
//!   generation discards old rounds entirely; re-reporting a retired or older
//!   generation never reactivates or redraws them. Leaving Running marks all
//!   still-active rounds with neutral GenerationEnded and ignores late batches.
//!   There is no numeric successor after u64::MAX; use reset.
//! * round_id is unique within a generation. Back-to-back or interleaved rounds
//!   on the same device are independent even when their plans match. Speed,
//!   byte baselines and curves are never inherited from another round.
//!
//! ## Speed
//! Speed is computed only from differences of real cumulative written_bytes
//! over the real monotonic Event::at timestamps. It is never derived from
//! guesses or invented bytes. The first usable sample establishes a baseline
//! (speed remains zero); later samples use the instantaneous delta divided by
//! elapsed time and deterministic EMA with new-sample weight SPEED_NEW_WEIGHT.
//! While paused the last measured speed is frozen even if in-flight bytes
//! increase the displayed cumulative total. On resume the speed and baseline are
//! reset; the first new sample re-establishes the baseline without charging the
//! paused duration, and the following measured interval produces the new speed.
//! Zero-duration samples update totals but leave the previous baseline pending
//! until time actually advances.
//!
//! ## Per-channel speed (M5b)
//! Each channel id carried by a real accepted Progress sample keeps its own
//! measured rate state, following exactly the same rule independently: the
//! first non-paused observation only establishes that channel's baseline; a
//! later non-paused sample with elapsed time uses delta/elapsed and the same
//! SPEED_NEW_WEIGHT EMA (first measured rate is the instantaneous one, never
//! inherited from another round). Same-timestamp cumulative growth is folded
//! into that channel's pending baseline, so it is neither lost nor counted
//! twice. A channel missing from a sample never gets invented bytes or rate:
//! the snapshot exposes rates only for channels present in the latest real
//! sample, and an unobserved/zero rate stays a placeholder. Pause freezes all
//! channel rates with in-flight totals still applied; resume resets every
//! channel baseline and rate, so the paused duration never enters a
//! denominator. Ending a round (Stopped/retire/generation end) clears channel
//! rates and baselines. These are smoothed local telemetry measurements, not
//! evidence that the phone landed or verified anything; the sum of channel
//! rates is not required to equal the overall EMA (the overall and channel
//! histories can differ under loss or missing channel observations).
//!
//! ## Send-progress curve history (causal, per round)
//! Each RoundRecord owns an independent, bounded curve history appended only
//! from real accepted Progress measurements of that exact round. The first
//! usable sample only establishes the speed baseline: it never produces a
//! curve point. A point is appended only after the existing EMA was updated
//! from a real elapsed interval and the resulting smoothed rate is finite and
//! positive; zero-rate, missing, short-window, lossy-omitted and synthetic
//! samples never invent a point or a zero placeholder.
//! * x maps the round's real completed credit (planned_bytes clamped
//!   resumed_bytes + written_bytes) over planned_bytes onto 0..=1000, the
//!   fixed chart viewbox width. planned_bytes == 0 has no curve points. x is
//!   monotonically non-decreasing; a measurement landing on the same integer
//!   x as the latest point is skipped, never inserted or reordered.
//! * y maps the smoothed rate onto 0..=76, the fixed chart viewbox height
//!   (y grows downward, so faster is higher). The full-scale rate is the fixed
//!   locked constant SEND_CURVE_FULL_SCALE_BYTES_PER_SEC with a square-root
//!   response; rates at or above it saturate at y == 0. There is no adaptive
//!   or sample-dependent rescaling, so stored points never move or get
//!   reprojected when later samples arrive.
//! * At most SEND_CURVE_CAPACITY points are retained; when full, the oldest
//!   point is evicted and the retained points keep their exact coordinates
//!   and order.
//! * Pause freezes speed and appends nothing even if in-flight bytes arrive;
//!   resume clears speed/baseline but keeps the curve, so the paused duration
//!   never enters a rate and no point is produced until a fresh measured
//!   interval after resume. The new point then uses the real current x and
//!   may jump forward naturally. Stopped, caller retirement, generation end,
//!   tombstones and reset never append again; points already recorded stay
//!   as static history of that round. Other rounds never inherit or share it.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use cpui::{AppControl, Options, Ui, Window};
use hfx_receiver::control;
use hfx_receiver::receiver::human_bytes;
use hfx_receiver::send_progress::{
    Batch, ChannelWritten, Event, EventKind, RoundPlan, RoundSample,
};

use super::cancel;
use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::pilot_send_close::{SendCloseBackground, SendCloseDecision};
use super::transfer::{
    ChannelRow, OpState, OperationId, TransferAction, TransferControls, TransferOp,
    TransferSegment, TransferSnapshot, TransferTheme, TransferView, TRANSFER_WINDOW_WIDTH,
};

/// Weight given to a newly measured instantaneous rate in the deterministic
/// exponential moving average. Existing speed keeps the remaining weight.
pub(super) const SPEED_NEW_WEIGHT: f64 = 0.4;
/// Minimum real observation window before a new rate sample is accepted.
/// Telemetry emits one event per written block; on fast links consecutive
/// timestamps can be only a few milliseconds apart, so dividing a single
/// block by that tiny spacing reports socket-buffer bursts as impossible
/// GB/s figures. Waiting for at least this much real elapsed time measures
/// the accumulated real bytes over a usable interval instead. Existing
/// tests use >=100 ms steps; shorter real gaps stay folded in the baseline.
pub(super) const SPEED_MIN_WINDOW: Duration = Duration::from_millis(100);

/// Maximum number of exact authority-terminal tombstones retained per
/// generation epoch. The count is strictly bounded (FIFO eviction of the
/// oldest burial when full; no unbounded growth and no arithmetic on u64).
/// Each entry owns only the real round_id and device identity it remembers.
pub(super) const SEND_PROGRESS_TOMBSTONE_CAPACITY: usize = 1024;

/// Maximum number of causal measured curve points retained per round. When
/// full, appending a newer real point evicts the oldest one; retained points
/// are never reordered, moved or reprojected.
pub(super) const SEND_CURVE_CAPACITY: usize = 200;
/// Fixed chart viewbox width used by transfer.rs (x in 0..=1000).
pub(super) const SEND_CURVE_VIEW_WIDTH: f32 = 1000.0;
/// Fixed chart viewbox bottom used by transfer.rs (CHART_BOTTOM, y down).
/// The model draws no curve below this bottom edge and no point above y == 0.
pub(super) const SEND_CURVE_VIEW_BOTTOM: f32 = 76.0;
/// Fixed, locked full-scale rate for the curve's y axis: 128 MiB/s. This is
/// a render scale only, never a speed claim. Smoothed rates at or above it
/// saturate at the top (y == 0). Because the scale is a constant and never
/// adapts to samples, stored points are immutable once appended.
pub(super) const SEND_CURVE_FULL_SCALE_BYTES_PER_SEC: f64 = 128.0 * 1024.0 * 1024.0;

/// Deterministic y for one real smoothed rate in the fixed chart viewbox.
/// Faster real rates map nearer to the top (smaller y). The square root keeps
/// low-rate links visibly above the bottom while still reaching the full
/// 0..=76 height before saturation.
fn send_curve_y(bytes_per_second: f64) -> f32 {
    let normalized = (bytes_per_second / SEND_CURVE_FULL_SCALE_BYTES_PER_SEC).clamp(0.0, 1.0);
    (f64::from(SEND_CURVE_VIEW_BOTTOM) * (1.0 - normalized.sqrt())) as f32
}

/// Only a real Running lifecycle with a concrete generation is live telemetry.
pub(super) fn live_send_progress_generation(snapshot: &LifecycleSnapshot) -> Option<u64> {
    match snapshot.phase {
        LifecyclePhase::Running => snapshot.generation,
        LifecyclePhase::Stopping | LifecyclePhase::Stopped => None,
    }
}

/// Neutral reason a round is no longer active. None of these is a send result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendProgressEnd {
    /// Real send_progress::EventKind::Stopped: telemetry ended neutrally.
    TelemetryStopped,
    /// Host called retire_round/retire_all (for example sending became false).
    /// Explicit caller retirement also buries an exact authority tombstone for
    /// the retained row; it stays a neutral local view end, never a send result.
    RetiredByCaller,
    /// Lifecycle left Running (Stopping/Stopped/missing generation).
    GenerationEnded,
}

/// Read-only UI-neutral projection of one real send round.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SendProgressSnapshot {
    pub generation: u64,
    pub round_id: u64,
    pub device: String,
    pub plan: RoundPlan,
    /// Latest real cumulative sample (all-zero derived initial sample before the
    /// first Progress). Carries local socket-written bytes only.
    pub sample: RoundSample,
    /// Timestamp of the latest accepted Progress sample, if any.
    pub last_progress_at: Option<Instant>,
    /// Caller-injected pause state currently applied to this active round.
    pub paused: bool,
    /// Batch loss or stream integrity failure means this round's view may be
    /// incomplete. Only a later clean cumulative Progress on this round clears it.
    pub loss_uncertain: bool,
    /// Neutral non-terminal end marker; None means still active telemetry.
    pub end: Option<SendProgressEnd>,
    /// Deterministic smoothed bytes/second from real written deltas. Frozen
    /// while paused, zero after an active round ends.
    pub speed_bytes_per_sec: f64,
    /// Smoothed real measured bytes/second per channel id, sorted by channel
    /// id, for channels present in the latest real accepted Progress sample.
    /// Empty before the first real sample (and for paused-only samples).
    /// Frozen while paused; zeroed when the round ends neutrally. Missing or
    /// zero-rate channels stay neutral (placeholder in the adapter). These
    /// are local telemetry measurements, never phone-landing evidence, and
    /// their sum need not equal speed_bytes_per_sec.
    pub channel_rates: Vec<(u8, f64)>,
    /// Display credit: min(planned_bytes, resumed_bytes + written_bytes).
    /// Includes the phone's pre-existing resume baseline; never send evidence.
    pub completed_bytes: u64,
    /// planned_bytes - completed_bytes, saturating.
    pub remaining_bytes: u64,
    /// Read-only causal speed history of this round in the fixed chart viewbox
    /// (x 0..=1000 over real completed credit, y 0..=76 with faster higher).
    /// Cloned from the round's bounded record; empty until real measured
    /// intervals have produced a positive smoothed rate. Frozen while paused,
    /// preserved (not extended) after a neutral end. Never shared across rounds.
    pub curve: Vec<(f32, f32)>,
}

impl SendProgressSnapshot {
    pub(super) fn is_active(&self) -> bool {
        self.end.is_none()
    }

    /// Read-only smoothed per-channel rates `(channel_id, bytes_per_second)`
    /// for channels carried by the latest real sample. Never contains
    /// fabricated entries for missing channels.
    pub(super) fn channel_rates(&self) -> &[(u8, f64)] {
        &self.channel_rates
    }

    /// Smoothed real measured bytes/second for one real channel id, or None
    /// when that channel has no measured state (missing/unobserved -> the
    /// caller renders a neutral placeholder). Zero is also a placeholder.
    pub(super) fn channel_rate_for(&self, channel: u8) -> Option<f64> {
        self.channel_rates()
            .iter()
            .find(|(id, _)| *id == channel)
            .map(|(_, rate)| *rate)
    }
}

/// Deterministic read-only frame for a poll or local retire action.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SendProgressFrame {
    /// Current live generation while an epoch is actively matched; None after retirement.
    pub generation: Option<u64>,
    /// Every retained round of the current epoch ordered by numeric round id,
    /// including neutral ended rows. Old generations and authority tombstones
    /// are never included; a tombstone alone never materializes a row.
    pub rounds: Vec<SendProgressSnapshot>,
}

#[derive(Clone, Debug)]
struct ChannelRateState {
    /// Smoothed bytes/second from real per-channel cumulative deltas.
    speed_bytes_per_sec: f64,
    /// (cumulative channel written bytes, real timestamp) of the pending
    /// per-channel baseline; None until the first non-paused observation or
    /// after resume/stop.
    baseline: Option<(u64, Instant)>,
}

#[derive(Clone, Debug)]
struct RoundRecord {
    device: String,
    plan: RoundPlan,
    sample: RoundSample,
    last_progress_at: Option<Instant>,
    paused: bool,
    loss_uncertain: bool,
    end: Option<SendProgressEnd>,
    speed_bytes_per_sec: f64,
    /// (cumulative written bytes, real timestamp) of the pending speed baseline.
    speed_baseline: Option<(u64, Instant)>,
    /// Per-channel measured rate state keyed by real channel id. Only channels
    /// observed in accepted real Progress samples of this round get an entry.
    channel_rates: BTreeMap<u8, ChannelRateState>,
    /// Bounded causal curve points of this round only. Stored coordinates are
    /// final when appended: there is no rescale/reprojection pass anywhere.
    curve: VecDeque<(f32, f32)>,
}

impl RoundRecord {
    fn new(device: String, plan: RoundPlan, paused: bool, lossy: bool) -> Self {
        let channels = plan
            .channels
            .iter()
            .enumerate()
            .map(|(index, _)| ChannelWritten {
                channel: index as u8,
                written_bytes: 0,
                blocks_written: 0,
            })
            .collect();
        Self {
            device,
            plan,
            sample: RoundSample {
                written_bytes: 0,
                blocks_written: 0,
                channels,
                current_file: None,
            },
            last_progress_at: None,
            paused,
            loss_uncertain: lossy,
            end: None,
            speed_bytes_per_sec: 0.0,
            speed_baseline: None,
            channel_rates: BTreeMap::new(),
            curve: VecDeque::new(),
        }
    }

    /// Real completed credit shared by the snapshot and the curve x axis.
    fn completed_bytes(&self) -> u64 {
        self.plan
            .resumed_bytes
            .saturating_add(self.sample.written_bytes)
            .min(self.plan.planned_bytes)
    }

    /// Append one point for a just-updated real EMA rate. Called only from the
    /// accepted non-paused Progress measurement path of this active round after
    /// the EMA update. It never fabricates a baseline, zero placeholder or
    /// sample for missing telemetry, and only ever pushes at the back.
    fn record_curve_measurement(&mut self) {
        if self.end.is_some() || self.paused || self.plan.planned_bytes == 0 {
            return;
        }
        let rate = self.speed_bytes_per_sec;
        if !rate.is_finite() || rate <= 0.0 {
            return;
        }
        let completed = self.completed_bytes();
        let planned = self.plan.planned_bytes;
        // Integer floor of the real completed fraction times the fixed viewbox
        // width: monotone in completed and exactly bounded to 0..=1000.
        let width = SEND_CURVE_VIEW_WIDTH as u128;
        let x_units = ((u128::from(completed) * width) / u128::from(planned)).min(width);
        let x = x_units as f32;
        if let Some(&(last_x, _)) = self.curve.back() {
            if x <= last_x {
                // Same (or, defensively, never smaller) x: skip rather than
                // replacing, inserting or reordering any stored point.
                return;
            }
        }
        let y = send_curve_y(rate);
        if self.curve.len() >= SEND_CURVE_CAPACITY {
            // Bounded: evict only the oldest point. Every retained point keeps
            // its stored coordinates and relative order forever.
            self.curve.pop_front();
        }
        self.curve.push_back((x, y));
    }

    fn stop(&mut self, end: SendProgressEnd) {
        self.end = Some(end);
        self.paused = false;
        self.speed_bytes_per_sec = 0.0;
        self.speed_baseline = None;
        // Ended rounds keep no live channel rate or baseline; late Progress is
        // ignored before reaching the update logic, so nothing can resume.
        for channel in self.channel_rates.values_mut() {
            channel.speed_bytes_per_sec = 0.0;
            channel.baseline = None;
        }
    }

    fn snapshot(&self, generation: u64, round_id: u64) -> SendProgressSnapshot {
        let completed_bytes = self.completed_bytes();
        // Expose only channels present in the latest real sample: a channel
        // missing from it has no displayed cumulative value and must stay a
        // neutral placeholder rather than show a stale rate.
        let channel_rates = self
            .channel_rates
            .iter()
            .filter(|(id, _)| {
                self.sample
                    .channels
                    .iter()
                    .any(|observed| observed.channel == **id)
            })
            .map(|(id, state)| (*id, state.speed_bytes_per_sec))
            .collect();
        SendProgressSnapshot {
            generation,
            round_id,
            device: self.device.clone(),
            plan: self.plan.clone(),
            sample: self.sample.clone(),
            last_progress_at: self.last_progress_at,
            paused: self.paused,
            loss_uncertain: self.loss_uncertain,
            end: self.end,
            speed_bytes_per_sec: self.speed_bytes_per_sec,
            channel_rates,
            completed_bytes,
            remaining_bytes: self.plan.planned_bytes.saturating_sub(completed_bytes),
            curve: self.curve.iter().copied().collect(),
        }
    }
}

/// Exact authority-terminal identity remembered inside one generation epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RoundTombstone {
    round_id: u64,
    device: String,
}

#[derive(Clone, Debug)]
struct SendEpoch {
    generation: u64,
    rounds: BTreeMap<u64, RoundRecord>,
    /// Authority-terminal tombstones of this generation in burial order.
    /// Bounded by SEND_PROGRESS_TOMBSTONE_CAPACITY; never contributes rows.
    tombstones: VecDeque<RoundTombstone>,
    /// Highest accepted/observed positive sequence of this generation.
    last_sequence: u64,
    /// The channel's sequence counter ended at u64::MAX; never wrap.
    sequence_exhausted: bool,
    /// A reported loss permits a later gap before contiguity resumes.
    gap_allowed: bool,
    paused: bool,
}

impl SendEpoch {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            rounds: BTreeMap::new(),
            tombstones: VecDeque::new(),
            last_sequence: 0,
            sequence_exhausted: false,
            gap_allowed: false,
            paused: false,
        }
    }

    /// Exact identity lookup: both round_id and device must match.
    fn is_tombstoned(&self, round_id: u64, device: &str) -> bool {
        self.tombstones
            .iter()
            .any(|tombstone| tombstone.round_id == round_id && tombstone.device == device)
    }

    /// True when this round_id has an authority tombstone for any device.
    fn round_id_has_tombstone(&self, round_id: u64) -> bool {
        self.tombstones
            .iter()
            .any(|tombstone| tombstone.round_id == round_id)
    }

    /// Bury one exact authority-terminal identity in this epoch. Idempotent
    /// for an already remembered key (its position is unchanged). At capacity
    /// the oldest burial is evicted before the newest is admitted; the count
    /// never exceeds SEND_PROGRESS_TOMBSTONE_CAPACITY and never panics.
    fn bury_round_tombstone(&mut self, round_id: u64, device: &str) {
        if self.is_tombstoned(round_id, device) {
            return;
        }
        if self.tombstones.len() >= SEND_PROGRESS_TOMBSTONE_CAPACITY {
            self.tombstones.pop_front();
        }
        self.tombstones.push_back(RoundTombstone {
            round_id,
            device: device.to_owned(),
        });
    }

    fn mark_active_uncertain(&mut self) {
        for round in self.rounds.values_mut() {
            if round.end.is_none() {
                round.loss_uncertain = true;
            }
        }
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        for round in self.rounds.values_mut() {
            if round.end.is_some() {
                continue;
            }
            if paused {
                // Keep the last measured speed frozen; baseline is unused until resume.
                round.paused = true;
            } else if round.paused {
                round.paused = false;
                round.speed_bytes_per_sec = 0.0;
                round.speed_baseline = None;
                // Channel rates freeze like the overall speed while paused and
                // restart from a fresh baseline after resume, so paused time
                // never enters any channel denominator and nothing carries over.
                for channel in round.channel_rates.values_mut() {
                    channel.speed_bytes_per_sec = 0.0;
                    channel.baseline = None;
                }
            }
        }
    }

    fn end_all(&mut self, end: SendProgressEnd) {
        for round in self.rounds.values_mut() {
            if round.end.is_none() {
                round.stop(end);
            }
        }
    }

    fn reject_integrity(&mut self, observed_max: Option<u64>) {
        self.mark_active_uncertain();
        if let Some(max_sequence) = observed_max {
            if max_sequence > self.last_sequence || max_sequence == u64::MAX {
                self.last_sequence = max_sequence;
                self.sequence_exhausted = max_sequence == u64::MAX;
            }
        }
        self.gap_allowed = false;
    }

    /// Apply one event to this (possibly staged) epoch. Any Err rejects the
    /// entire batch atomically at the caller.
    fn apply_event(&mut self, event: Event, lossy: bool) -> Result<(), ()> {
        let Event {
            generation,
            sequence,
            round_id,
            device,
            at,
            kind,
        } = event;
        if generation != self.generation || sequence == 0 || self.sequence_exhausted {
            return Err(());
        }
        let contiguous = self.last_sequence.checked_add(1) == Some(sequence);
        if !contiguous && !((lossy || self.gap_allowed) && sequence > self.last_sequence) {
            return Err(());
        }
        if round_id == 0 || device.is_empty() {
            return Err(());
        }
        // Authority tombstones are exact (round_id, device) identities of this
        // generation. They are computed before borrowing any RoundRecord.
        let exact_tombstone = self.is_tombstoned(round_id, &device);
        let round_id_tombstoned = self.round_id_has_tombstone(round_id);

        match kind {
            EventKind::Started(plan) => {
                if plan.channels.len() > u8::MAX as usize + 1 {
                    return Err(());
                }
                // Structural validation above always runs first, even when
                // the exact identity is tombstoned. When exact_tombstone
                // holds, authority already ended this exact round before its
                // Started was drained: never create or resurrect a row and
                // never reset a retained retired one; the real, structurally
                // valid event only consumes its sequence below, exactly like
                // other neutral late events.
                if !exact_tombstone {
                    if self.rounds.contains_key(&round_id) || round_id_tombstoned {
                        // Replay/duplicate round identity can never reset a
                        // round: still reject for normal active rounds,
                        // telemetry-stopped records, and a round_id tombstoned
                        // for a different device.
                        return Err(());
                    }
                    let record = RoundRecord::new(device, plan, self.paused, lossy);
                    self.rounds.insert(round_id, record);
                }
            }
            EventKind::Progress(sample) => {
                let Some(round) = self.rounds.get_mut(&round_id) else {
                    if exact_tombstone {
                        // The authority terminal for this exact round was
                        // observed before its telemetry was drained. Late
                        // Progress is neutral: no record is created or
                        // changed and only the real sequence is consumed.
                        self.last_sequence = sequence;
                        self.sequence_exhausted = sequence == u64::MAX;
                        self.gap_allowed = false;
                        return Ok(());
                    }
                    if round_id_tombstoned {
                        // This round_id is tombstoned for another device:
                        // fail closed, never treat it as an unknown round.
                        return Err(());
                    }
                    if lossy {
                        // Its Started may have been the omitted event. The
                        // sequence is still real and is accounted for below.
                        self.last_sequence = sequence;
                        self.sequence_exhausted = sequence == u64::MAX;
                        self.gap_allowed = false;
                        return Ok(());
                    }
                    return Err(());
                };
                if round.device != device {
                    return Err(());
                }
                if round.end.is_some() {
                    // A locally retired/stopped round stays neutral; late
                    // progress can never reopen it or alter its final sample.
                    self.last_sequence = sequence;
                    self.sequence_exhausted = sequence == u64::MAX;
                    self.gap_allowed = false;
                    return Ok(());
                }
                if round.last_progress_at.is_some_and(|previous| at < previous) {
                    return Err(());
                }
                // Cumulative counters must be monotonic. Rollback is rejected
                // rather than clamped or treated as a new round.
                if sample.written_bytes < round.sample.written_bytes
                    || sample.blocks_written < round.sample.blocks_written
                {
                    return Err(());
                }
                for channel in &sample.channels {
                    if let Some(previous) = round
                        .sample
                        .channels
                        .iter()
                        .find(|prior| prior.channel == channel.channel)
                    {
                        if channel.written_bytes < previous.written_bytes
                            || channel.blocks_written < previous.blocks_written
                        {
                            return Err(());
                        }
                    }
                }

                round.sample = sample.clone();
                round.last_progress_at = Some(at);
                if lossy {
                    round.loss_uncertain = true;
                } else {
                    // A clean cumulative sample subsumes all omitted samples.
                    round.loss_uncertain = false;
                }
                if !round.paused {
                    match round.speed_baseline {
                        None => {
                            // First usable sample after start/resume only
                            // establishes a baseline; no rate is invented.
                            round.speed_baseline = Some((sample.written_bytes, at));
                        }
                        Some((previous_bytes, previous_at)) => {
                            let elapsed = at
                                .checked_duration_since(previous_at)
                                .map(|duration| duration.as_secs_f64())
                                .unwrap_or(0.0);
                            if elapsed >= SPEED_MIN_WINDOW.as_secs_f64() {
                                let delta =
                                    sample.written_bytes.saturating_sub(previous_bytes) as f64;
                                let instantaneous = delta / elapsed;
                                round.speed_bytes_per_sec = if round.speed_bytes_per_sec <= 0.0 {
                                    instantaneous
                                } else {
                                    round.speed_bytes_per_sec * (1.0 - SPEED_NEW_WEIGHT)
                                        + instantaneous * SPEED_NEW_WEIGHT
                                };
                                round.speed_baseline = Some((sample.written_bytes, at));
                                // A real measured interval just updated the
                                // smoothed rate: record its causal curve point
                                // for this round. Baseline-only, short-window,
                                // paused and zero-rate samples return without
                                // appending anything.
                                round.record_curve_measurement();
                            } else {
                                // Shorter than the minimum real window: keep the
                                // original baseline (bytes and timestamp). All
                                // real cumulative growth stays pending and is
                                // counted once in the next usable interval; it is
                                // never divided by a tiny/zero time gap.
                            }
                        }
                    }
                    // Per-channel rates: same real-sample rule independently
                    // per channel id. Only channels actually carried by this
                    // accepted sample are observed; a missing channel's state
                    // is left untouched (never treated as zero cumulative).
                    // Duplicate ids inside one sample follow the first real
                    // entry, matching what the adapter displays as cumulative.
                    for (index, observed) in sample.channels.iter().enumerate() {
                        if sample.channels[..index]
                            .iter()
                            .any(|earlier| earlier.channel == observed.channel)
                        {
                            continue;
                        }
                        let state = round.channel_rates.entry(observed.channel).or_insert(
                            ChannelRateState {
                                speed_bytes_per_sec: 0.0,
                                baseline: None,
                            },
                        );
                        match state.baseline {
                            None => {
                                // First usable observation of this channel (or
                                // first after resume) only sets its baseline.
                                state.baseline = Some((observed.written_bytes, at));
                            }
                            Some((previous_bytes, previous_at)) => {
                                if observed.written_bytes < previous_bytes {
                                    // Defensive: a channel counter that went
                                    // backwards is not a measurable interval.
                                    // Stay neutral and wait for a fresh baseline
                                    // instead of fabricating a zero-rate sample.
                                    state.speed_bytes_per_sec = 0.0;
                                    state.baseline = None;
                                    continue;
                                }
                                let elapsed = at
                                    .checked_duration_since(previous_at)
                                    .map(|duration| duration.as_secs_f64())
                                    .unwrap_or(0.0);
                                if elapsed >= SPEED_MIN_WINDOW.as_secs_f64() {
                                    let delta =
                                        observed.written_bytes.saturating_sub(previous_bytes)
                                            as f64;
                                    let instantaneous = delta / elapsed;
                                    state.speed_bytes_per_sec = if state.speed_bytes_per_sec <= 0.0
                                    {
                                        instantaneous
                                    } else {
                                        state.speed_bytes_per_sec * (1.0 - SPEED_NEW_WEIGHT)
                                            + instantaneous * SPEED_NEW_WEIGHT
                                    };
                                    state.baseline = Some((observed.written_bytes, at));
                                } else {
                                    // Shorter than the minimum real window: keep
                                    // this channel's original baseline so all its
                                    // cumulative growth is measured once later,
                                    // never divided by a tiny/zero time gap.
                                }
                            }
                        }
                    }
                }
                // While paused totals update but speed and baseline are frozen.
            }
            EventKind::Stopped => {
                let Some(round) = self.rounds.get_mut(&round_id) else {
                    if exact_tombstone {
                        // Late telemetry Stopped for an authority-tombstoned
                        // unseen round is neutral. It cannot create a ghost
                        // row or a send result and only consumes its sequence.
                        self.last_sequence = sequence;
                        self.sequence_exhausted = sequence == u64::MAX;
                        self.gap_allowed = false;
                        return Ok(());
                    }
                    if round_id_tombstoned {
                        // Wrong device for a tombstoned round_id: fail closed.
                        return Err(());
                    }
                    if lossy {
                        self.last_sequence = sequence;
                        self.sequence_exhausted = sequence == u64::MAX;
                        self.gap_allowed = false;
                        return Ok(());
                    }
                    return Err(());
                };
                if round.device != device {
                    return Err(());
                }
                if round.end.is_none() {
                    round.stop(SendProgressEnd::TelemetryStopped);
                }
            }
        }

        self.last_sequence = sequence;
        self.sequence_exhausted = sequence == u64::MAX;
        self.gap_allowed = false;
        Ok(())
    }

    fn ingest_batch(&mut self, batch: Batch) {
        if batch.generation != self.generation {
            return;
        }
        let lossy = batch.loss;
        let observed_max = batch
            .events
            .iter()
            .filter(|event| event.generation == self.generation && event.sequence > 0)
            .map(|event| event.sequence)
            .max();
        let mut staged = self.clone();
        if lossy {
            staged.mark_active_uncertain();
        }
        for event in batch.events {
            if staged.apply_event(event, lossy).is_err() {
                // staged candidates are dropped; only real changes of the
                // original committed epoch are marked uncertain.
                self.reject_integrity(observed_max);
                return;
            }
        }
        if lossy {
            // The flag may cover omitted events before/between/after this
            // batch, so allow the next clean observed sequence to have a gap.
            staged.gap_allowed = true;
        }
        *self = staged;
    }
}

/// Pure per-generation, per-round CPUI send progress projection.
#[derive(Debug, Default)]
pub(super) struct SendProgressMonitor {
    highest_generation: Option<u64>,
    epoch: Option<SendEpoch>,
    active_epoch: bool,
    paused: bool,
    last_live: Option<u64>,
}

impl SendProgressMonitor {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn bind(&mut self, live: Option<u64>) {
        match live {
            Some(generation) => {
                if let Some(highest) = self.highest_generation {
                    if generation <= highest {
                        // Same active generation is handled by the matched check;
                        // retired/older/regressed values never reattach.
                        return;
                    }
                }
                // A strictly newer generation replaces and forgets all old rows.
                self.epoch = Some(SendEpoch::new(generation));
                self.highest_generation = Some(generation);
                self.active_epoch = true;
            }
            None => {
                self.active_epoch = false;
                if let Some(epoch) = self.epoch.as_mut() {
                    epoch.end_all(SendProgressEnd::GenerationEnded);
                }
            }
        }
    }

    /// Bind/retire with the real lifecycle and ingest one drained telemetry
    /// batch. paused is injected by the caller and applied even when batch is
    /// None; call once per real poll. Foreign/stale batches are ignored.
    pub(super) fn apply_poll(
        &mut self,
        snapshot: &LifecycleSnapshot,
        batch: Option<Batch>,
        paused: bool,
    ) -> SendProgressFrame {
        let live = live_send_progress_generation(snapshot);
        self.paused = paused;
        self.bind(live);
        let matched = self.active_epoch
            && live.is_some()
            && live == self.epoch.as_ref().map(|epoch| epoch.generation);
        if matched {
            if let Some(epoch) = self.epoch.as_mut() {
                epoch.set_paused(paused);
                if let Some(batch) = batch {
                    epoch.ingest_batch(batch);
                }
            }
            self.last_live = live;
        } else {
            self.last_live = None;
        }
        self.frame()
    }

    /// Latest read-only frame, rebuilt deterministically from retained state.
    pub(super) fn frame(&self) -> SendProgressFrame {
        let rounds = self
            .epoch
            .as_ref()
            .map(|epoch| {
                epoch
                    .rounds
                    .iter()
                    .map(|(round_id, round)| round.snapshot(epoch.generation, *round_id))
                    .collect()
            })
            .unwrap_or_default();
        SendProgressFrame {
            generation: self.last_live,
            rounds,
        }
    }

    /// Active rounds only, ordered by numeric round id.
    pub(super) fn active_snapshots(&self) -> Vec<SendProgressSnapshot> {
        self.frame()
            .rounds
            .into_iter()
            .filter(SendProgressSnapshot::is_active)
            .collect()
    }

    /// Exact read-only lookup of a retained round of the current epoch.
    pub(super) fn snapshot(&self, generation: u64, round_id: u64) -> Option<SendProgressSnapshot> {
        let epoch = self.epoch.as_ref()?;
        if epoch.generation != generation {
            return None;
        }
        epoch
            .rounds
            .get(&round_id)
            .map(|round| round.snapshot(generation, round_id))
    }

    /// Explicitly end one exact active round neutrally. Returns true only when
    /// a matching active round changed. No observation/command is sent anywhere.
    ///
    /// This is the per-round path a real authority terminal notice uses.
    /// Whenever the epoch is live and matches generation and the identity is
    /// well formed (positive round_id, non-empty device), the call records a
    /// bounded exact (round_id, device) tombstone even if no RoundRecord
    /// exists yet or the retained record already ended neutrally. Recording a
    /// tombstone changes no retained row, so the return stays false unless an
    /// active round was actually stopped as RetiredByCaller. A wrong
    /// generation or device, an inactive epoch, or a malformed identity
    /// records nothing. See the module docs for tombstone semantics and the
    /// bounded eviction policy.
    pub(super) fn retire_round(&mut self, generation: u64, round_id: u64, device: &str) -> bool {
        if !self.active_epoch {
            return false;
        }
        let Some(epoch) = self.epoch.as_mut() else {
            return false;
        };
        if epoch.generation != generation || round_id == 0 || device.is_empty() {
            return false;
        }
        if !epoch.rounds.contains_key(&round_id) {
            // Authority terminal arrived before this monitor ever saw the
            // round's Started/Progress. Remember the exact identity so its
            // late telemetry is neutral and can never ghost-open a row. No
            // active round changed, so the return stays false.
            epoch.bury_round_tombstone(round_id, device);
            return false;
        }
        let Some(round) = epoch.rounds.get_mut(&round_id) else {
            return false;
        };
        if round.device != device {
            // Wrong device never retires and never buries a tombstone.
            return false;
        }
        let changed = if round.end.is_none() {
            round.stop(SendProgressEnd::RetiredByCaller);
            true
        } else {
            // Already ended neutrally (telemetry Stopped or earlier caller
            // retirement): keep that preserved end marker and sample.
            false
        };
        // A real authority terminal was observed for the exact retained row.
        // Burying is idempotent and never rewrites the row, so a later
        // duplicate Started for this exact identity becomes neutral instead
        // of rejecting a whole batch.
        epoch.bury_round_tombstone(round_id, device);
        changed
    }

    /// Explicit neutral retirement of every still-active round (for example
    /// when the host observes control::sending() ended but Stopped was lost).
    /// Each round actually retired here also gets its exact authority
    /// tombstone, so a late duplicate Started for it is neutral and cannot
    /// reset the preserved retired snapshot. Already ended rows are untouched
    /// and are not newly tombstoned by this bulk call. Returns how many active
    /// rounds changed.
    pub(super) fn retire_all(&mut self) -> usize {
        let Some(epoch) = self.epoch.as_mut() else {
            return 0;
        };
        let mut changed = 0usize;
        let mut retired = Vec::new();
        for (round_id, round) in epoch.rounds.iter_mut() {
            if round.end.is_none() {
                round.stop(SendProgressEnd::RetiredByCaller);
                changed += 1;
                retired.push((*round_id, round.device.clone()));
            }
        }
        for (round_id, device) in retired {
            epoch.bury_round_tombstone(round_id, &device);
        }
        changed
    }

    /// Forget all telemetry and generation binding. Never affects any real
    /// transfer or terminal receipt; old numeric generations may bind again
    /// only after an explicit reset of this consumer.
    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }

    pub(super) fn injected_paused(&self) -> bool {
        self.paused
    }
}

// ---------------------------------------------------------------------------
// Read-only CPUI progress-window adapter (M4a host wiring).
//
// Everything below only projects an already-real SendProgressSnapshot into the
// existing TransferView (ReadOnly by default, PauseOnly only when guarded) and
// manages independent native windows. SendingPauseFacts only snapshots existing
// control flags for PilotApp; this adapter never writes control, never calls
// pause/cancel itself, never calls the queue/pending APIs and never creates a
// terminal outcome. Authority for final success/failure remains M3b.
// ---------------------------------------------------------------------------

/// Native window title for every independent send-progress window.
#[cfg(feature = "formal-release")]
pub(super) const SEND_PROGRESS_WINDOW_TITLE: &str = "正在发送";
#[cfg(not(feature = "formal-release"))]
pub(super) const SEND_PROGRESS_WINDOW_TITLE: &str = "正在发送 · CPUI 试用";
const SEND_PROGRESS_MIN_HEIGHT: f32 = 128.0;
const SEND_PROGRESS_RATE_PLACEHOLDER: &str = "—";

fn send_progress_operation_id(generation: u64, round_id: u64) -> OperationId {
    OperationId::new(format!("send-progress:{generation}:{round_id}"))
}

fn format_send_rate(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return SEND_PROGRESS_RATE_PLACEHOLDER.to_owned();
    }
    const KIB: f64 = 1024.0;
    if bytes_per_second >= KIB * KIB * KIB {
        format!("{:.2} GB/s", bytes_per_second / (KIB * KIB * KIB))
    } else if bytes_per_second >= KIB * KIB {
        format!("{:.1} MB/s", bytes_per_second / (KIB * KIB))
    } else if bytes_per_second >= KIB {
        format!("{:.0} KB/s", bytes_per_second / KIB)
    } else {
        format!("{bytes_per_second:.0} B/s")
    }
}

/// Conservative rounded-up ETA from the real remaining bytes and real measured
/// speed only. Unknown/zero/negative speed is rendered as a placeholder.
fn format_send_eta(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return SEND_PROGRESS_RATE_PLACEHOLDER.to_owned();
    }
    let seconds = seconds.ceil() as u64;
    if seconds >= 3600 {
        format!("{} 小时 {} 分", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{} 分 {} 秒", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} 秒")
    }
}

fn send_progress_current_file_name(sample: &RoundSample) -> String {
    let Some(file) = &sample.current_file else {
        return SEND_PROGRESS_RATE_PLACEHOLDER.to_owned();
    };
    let short = file
        .dest
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(file.dest.as_str());
    if short.is_empty() {
        SEND_PROGRESS_RATE_PLACEHOLDER.to_owned()
    } else {
        short.to_owned()
    }
}

/// Per-channel rows come only from the immutable real plan names and the real
/// cumulative ChannelWritten values of the latest sample, plus the monitor's
/// smoothed per-channel rate measured only from real accepted Progress
/// samples (never fabricated, interpolated or inherited). A channel with no
/// positive measured rate (missing, not yet measured, zero or ended) keeps
/// the neutral placeholder. These are local telemetry rates, not evidence of
/// phone landing, and the sum of channel rates need not equal the overall
/// EMA. Plan order is preserved and no row is added or reordered. Percent is
/// the channel's share of real local bytes already written this round (0 when
/// nothing has been written yet).
fn send_progress_channel_rows(snapshot: &SendProgressSnapshot) -> Vec<ChannelRow> {
    let total_written = snapshot.sample.written_bytes;
    snapshot
        .plan
        .channels
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let written = snapshot
                .sample
                .channels
                .iter()
                .find(|channel| usize::from(channel.channel) == index)
                .map_or(0, |channel| channel.written_bytes);
            let percent = if total_written > 0 {
                (((written as u128) * 100) / (total_written as u128)).min(100) as u8
            } else {
                0
            };
            ChannelRow {
                name: name.clone(),
                amount: human_bytes(written),
                // Plan index is the real channel id (validated to fit u8). No
                // entry or a non-positive rate formats as the neutral placeholder.
                rate: format_send_rate(
                    u8::try_from(index)
                        .ok()
                        .and_then(|channel| snapshot.channel_rate_for(channel))
                        .unwrap_or(0.0),
                ),
                percent,
            }
        })
        .collect()
}

/// Pure read-only projection of one active real send round into the existing
/// transfer view model. `details` is only the local expanded/collapsed UI flag.
///
/// * OpState is only Running or Paused (from snapshot.paused). Never Done,
///   Failed, Interrupted or Uncertain; raw-full bytes still stay live and say
///   "等待手机确认".
/// * detail text always distinguishes local socket writes from phone landing
///   and from the phone's resumed baseline. `written_bytes` is never labelled
///   as delivered/landed/verified.
/// * Speed comes only from snapshot.speed_bytes_per_sec; while paused the
///   monitor's frozen speed is rendered unchanged and the ETA wording is a
///   fixed "已暂停". No measured speed means the placeholder, never a made-up
///   value. Running ETA divides real remaining bytes by real measured speed.
/// * Channel rows keep plan order and use plan.channels/sample.channels
///   cumulative bytes for amount/percent. rate renders only the snapshot's
///   smoothed per-channel rate measured from real samples (placeholder when
///   missing/non-positive); it is local telemetry, not phone-landing evidence,
///   and channel rates need not sum to the overall EMA. The bar uses one
///   honest overall segment from completed/planned credit.
/// * The chart receives exactly the snapshot's causal measured curve history
///   (cloned, never synthesized or smoothed here); a snapshot without real
///   measured history stays empty so nothing is drawn. The paused projection
///   keeps the same static points; transfer.rs colours them as warning.
///   chart_fill remains the real completed fraction. guide_y stays the fixed
///   speed guide at 60 in the stable layout, flow is off.
pub(super) fn project_send_progress_snapshot(
    snapshot: &SendProgressSnapshot,
    details: bool,
) -> TransferSnapshot {
    let plan = &snapshot.plan;
    let sample = &snapshot.sample;
    let planned = plan.planned_bytes;
    let completed = snapshot.completed_bytes.min(planned);
    let remaining = snapshot.remaining_bytes;
    let fraction = if planned > 0 {
        (completed as f64 / planned as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let percent = if planned > 0 {
        (((completed as u128) * 100) / (planned as u128)).min(100) as u8
    } else {
        0
    };
    let paused = snapshot.paused;
    let speed_text = format!("速度: {}", format_send_rate(snapshot.speed_bytes_per_sec));
    // Completed credit reaching the plan is only raw local progress. It is
    // never serialized as Done/Failed and the wording asks the user to wait.
    let raw_complete = remaining == 0;
    let eta_text = if paused {
        "已暂停".to_owned()
    } else if raw_complete {
        "等待手机确认".to_owned()
    } else if snapshot.speed_bytes_per_sec.is_finite() && snapshot.speed_bytes_per_sec > 0.0 {
        format_send_eta(remaining as f64 / snapshot.speed_bytes_per_sec)
    } else {
        SEND_PROGRESS_RATE_PLACEHOLDER.to_owned()
    };
    let written_text = human_bytes(sample.written_bytes);
    let baseline_text = human_bytes(plan.resumed_bytes);
    let detail_text = if paused {
        if raw_complete {
            format!(
                "已暂停 · 本机已写出 {written_text} ≠ 手机已落盘 · 续传基线 {baseline_text} · 等待手机确认"
            )
        } else {
            format!(
                "已暂停 · 本机已写出 {written_text} ≠ 手机已落盘 · 续传基线 {baseline_text} · {speed_text}"
            )
        }
    } else if raw_complete {
        format!("本机已写出 {written_text} ≠ 手机已落盘 · 续传基线 {baseline_text} · 等待手机确认")
    } else {
        format!(
            "本机已写出 {written_text} ≠ 手机已落盘 · 续传基线 {baseline_text} · {speed_text} · 剩余 {eta_text}"
        )
    };
    let remain_text = if raw_complete {
        "等待手机确认".to_owned()
    } else {
        format!("待发送 {}", human_bytes(remaining))
    };
    let device = snapshot.device.as_str();
    let action_text = if device.is_empty() {
        format!("正在发送 {} 个文件", plan.planned_files)
    } else {
        format!("正在发送到 {device} · {} 个文件", plan.planned_files)
    };
    let id = send_progress_operation_id(snapshot.generation, snapshot.round_id);
    let op = TransferOp {
        id,
        state: if paused {
            OpState::Paused
        } else {
            OpState::Running
        },
        action_text,
        percent,
        detail_text: detail_text.clone(),
        file_name: send_progress_current_file_name(sample),
        eta_text,
        remain_text,
        speed_text,
        fail_text: String::new(),
        chart_fill: fraction,
        flow: 0.0,
        flow_on: false,
        segments: vec![TransferSegment {
            start: 0.0,
            span: 1.0,
            filled: fraction,
        }],
        // Causal real history only: copied from this round's snapshot. Empty
        // until it holds measured points (paint_chart then draws nothing for
        // it); never filled with synthetic or zero placeholders here.
        curve: snapshot.curve.clone(),
        guide_y: 60.0,
        rows: send_progress_channel_rows(snapshot),
    };
    TransferSnapshot {
        title_suffix: if device.is_empty() {
            String::new()
        } else {
            format!(" · {device}")
        },
        ops: vec![op],
        details,
        failed: false,
        done: false,
        ended_by_cancel: false,
        interrupted: false,
        unconfirmed: false,
        sending_now: true,
        cancelling: false,
        summary_text: detail_text,
        screen_h: 0,
    }
}

fn send_progress_visible_height(snapshot: &TransferSnapshot) -> f32 {
    snapshot.window_height().max(SEND_PROGRESS_MIN_HEIGHT)
}

/// The only control this read-only-first progress UI may ever request: pause
/// or resume the unique owned active send. Cancel is deliberately absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendPauseAction {
    Pause,
    Resume,
}

impl SendPauseAction {
    /// The single value to pass to the existing control::pause(bool).
    pub(super) fn desired_paused(self) -> bool {
        match self {
            Self::Pause => true,
            Self::Resume => false,
        }
    }
}

/// Snapshot of the real process facts relevant to offering a send pause/resume
/// chip. `capture` only reads existing atomics/lifecycle; pure tests construct
/// the fields directly without touching any global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SendingPauseFacts {
    pub lifecycle_running: bool,
    pub lifecycle_generation: Option<u64>,
    pub sending: bool,
    pub receiving: bool,
    pub cancelled: bool,
    pub cancel_requested: bool,
    pub paused: bool,
}

impl SendingPauseFacts {
    pub(super) fn capture(lifecycle: &LifecycleSnapshot) -> Self {
        Self {
            lifecycle_running: lifecycle.is_running(),
            lifecycle_generation: lifecycle.generation,
            sending: control::sending(),
            receiving: control::receiving(),
            cancelled: control::cancelled(),
            cancel_requested: control::cancel_requested(),
            paused: control::paused(),
        }
    }
}

/// Exact identity of one send progress window/round used by the pause guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendProgressTarget {
    pub generation: u64,
    pub round_id: u64,
    pub device: String,
    pub operation: OperationId,
}

/// Typed intent returned by the send progress view. It carries the exact
/// window and round ownership evidence; it never mutates control by itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendProgressIntent {
    pub window: Window,
    pub generation: u64,
    pub round_id: u64,
    pub device: String,
    pub operation: OperationId,
    pub action: SendPauseAction,
}

/// Neutral in-window status after one-shot cancellation was accepted or real
/// core flags report cancellation in progress. It is never a terminal state.
pub(super) const SEND_INTERRUPTING_TEXT: &str = "正在中断发送，等待收尾…";
#[cfg(feature = "formal-release")]
const SEND_INTERRUPTING_WINDOW_TITLE: &str = "正在中断发送";
#[cfg(not(feature = "formal-release"))]
const SEND_INTERRUPTING_WINDOW_TITLE: &str = "正在中断发送 · CPUI 试用";

/// Fixed independent native window name for the PC-sender cancel confirmation.
/// Deliberately distinct from the receive cancel-ask window so the two dialogs
/// can never alias, close each other or share tokens.
pub(super) fn send_cancel_ask_window() -> Window {
    Window::named("cpui-send-cancel-ask")
}

/// Fixed independent native window name for the “关闭发送进度窗口？” confirmation.
/// Distinct from both the send progress panels and the send/receive cancel dialogs;
/// closing it only returns to the progress window.
pub(super) fn send_close_ask_window() -> Window {
    Window::named("cpui-send-close-ask")
}

/// One-shot title-bar close question bound to the exact progress window/round.
/// It records only that the operator asked to close; it never hides, pauses or
/// cancels anything until the operator chooses one of the two answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendClosePending {
    pub target: SendProgressTarget,
    pub origin: Window,
}

/// What a title-bar × on a mounted send progress window should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendTitleCloseOutcome {
    /// Bound one close confirmation. The progress window stays visible until answered.
    Ask,
    /// A close question or the cancel confirmation is already pending; nothing changes.
    AlreadyPending,
    /// No confirmation applies (already interrupting/cancelling or the exact
    /// target is no longer a live active send of this generation): hide only the
    /// local view through the existing rule.
    DismissNow,
}

/// Facts the confirmation view renders from: what the background side will do,
/// and whether the “取消传输…” side can still enter the existing cancel confirm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SendCloseAskView {
    pub background: SendCloseBackground,
    pub cancel_available: bool,
}

/// Result of answering the close question once. Only CancelConfirmationOpened
/// binds the existing one-shot cancel pending; it still never calls the core.
/// DismissInBackground only names the local panel to hide after the host has
/// applied the existing owned-pause restore rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SendCloseResolution {
    DismissInBackground { origin: Window },
    CancelConfirmationOpened { target: SendProgressTarget },
    CancelUnavailable(SendCancelRefusal),
    Stale(SendCancelRefusal),
}

/// Typed cancel request emitted by one exact send progress window. It is only
/// a request to ask the operator; constructing or handling it never calls any
/// control flag and never pauses/cancels the send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendCancelIntent {
    pub window: Window,
    pub generation: u64,
    pub round_id: u64,
    pub device: String,
    pub operation: OperationId,
}

/// One UI event from an interruptible send progress window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SendProgressAction {
    Pause(SendProgressIntent),
    Cancel(SendCancelIntent),
}

/// Explicit reasons a send cancel request, confirmation or commit is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendCancelRefusal {
    NoPending,
    UnknownWindow,
    TargetMismatch,
    AlreadyPending,
    AlreadyResolved,
    CoreRejected,
    LifecycleNotRunning,
    GenerationMismatch,
    NotSending,
    ReceiveConcurrent,
    AlreadyCancelling,
    NotUniqueActive,
    RoundEnded,
    OriginClosed,
}

/// One-shot confirmation bound to the exact progress window/round/device/op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SendCancelPending {
    pub target: SendProgressTarget,
    pub origin: Window,
}

/// Result of resolving the independent send cancel confirmation. Only
/// Accepted/RejectedByCore mean the one-shot closure was invoked exactly once;
/// Continue and Stale never touch control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SendCancelOutcome {
    Continue,
    Stale(SendCancelRefusal),
    RejectedByCore {
        target: SendProgressTarget,
        discard: bool,
    },
    Accepted {
        target: SendProgressTarget,
        discard: bool,
    },
}

/// Pure cancel-capability guard. Only the one exact unique live send round may
/// be cancelled: Running lifecycle with matching generation, real sending=true,
/// no concurrent receive, not already cancelled/requested cancelled, and the
/// monitor's only active snapshot must equal the target. Paused, raw-bytes-full
/// and loss-uncertain rounds remain cancellable: those do not remove the real
/// ability to request interruption. Pause capability is deliberately separate.
pub(super) fn sending_cancel_permission(
    facts: &SendingPauseFacts,
    active: &[SendProgressSnapshot],
    target: &SendProgressTarget,
) -> Result<(), SendCancelRefusal> {
    if !facts.lifecycle_running {
        return Err(SendCancelRefusal::LifecycleNotRunning);
    }
    if facts.lifecycle_generation.is_none() || facts.lifecycle_generation != Some(target.generation)
    {
        return Err(SendCancelRefusal::GenerationMismatch);
    }
    if !facts.sending {
        return Err(SendCancelRefusal::NotSending);
    }
    if facts.receiving {
        return Err(SendCancelRefusal::ReceiveConcurrent);
    }
    if facts.cancelled || facts.cancel_requested {
        return Err(SendCancelRefusal::AlreadyCancelling);
    }
    if active.len() != 1 {
        return Err(SendCancelRefusal::NotUniqueActive);
    }
    if !active[0].is_active() {
        return Err(SendCancelRefusal::RoundEnded);
    }
    if unique_active_target(active, target).is_none() {
        return Err(SendCancelRefusal::TargetMismatch);
    }
    Ok(())
}

/// The monitor slice must contain exactly one still-active round and it must
/// match the target window's exact generation/round/device/operation identity.
fn unique_active_target<'a>(
    active: &'a [SendProgressSnapshot],
    target: &SendProgressTarget,
) -> Option<&'a SendProgressSnapshot> {
    if active.len() != 1 {
        return None;
    }
    let only = &active[0];
    if !only.is_active() {
        return None;
    }
    if only.generation != target.generation
        || only.round_id != target.round_id
        || only.device != target.device
    {
        return None;
    }
    if send_progress_operation_id(only.generation, only.round_id) != target.operation {
        return None;
    }
    Some(only)
}

/// True only when the active map (already filtered to is_active snapshots)
/// contains exactly `target` as its single live round with the same exact
/// generation/round/device/operation identity.
fn target_is_unique_in_map(
    active_map: &BTreeMap<(u64, u64), &SendProgressSnapshot>,
    target: &SendProgressTarget,
) -> bool {
    active_map.len() == 1
        && active_map
            .get(&(target.generation, target.round_id))
            .is_some_and(|snapshot| {
                snapshot.is_active()
                    && snapshot.device == target.device
                    && send_progress_operation_id(snapshot.generation, snapshot.round_id)
                        == target.operation
            })
}

/// Pure control-visibility guard. A pause/resume chip may be offered only for
/// the one unique, owned, live, non-ended send round while no receive/cancel
/// shares the process control flags. Paused always offers Resume — even when
/// raw bytes are already full OR telemetry is lossy (resuming an already
/// paused send does not need complete progress evidence). Only an unpaused
/// request for a NEW Pause additionally requires non-lossy telemetry and
/// positive real remaining bytes. Everything else returns None.
pub(super) fn sending_pause_action(
    facts: &SendingPauseFacts,
    active: &[SendProgressSnapshot],
    target: &SendProgressTarget,
) -> Option<SendPauseAction> {
    if !facts.lifecycle_running {
        return None;
    }
    if facts.lifecycle_generation.is_none() || facts.lifecycle_generation != Some(target.generation)
    {
        return None;
    }
    if !facts.sending || facts.receiving || facts.cancelled || facts.cancel_requested {
        return None;
    }
    let only = unique_active_target(active, target)?;
    if facts.paused {
        // Explicit operator Resume may override a remote pause or resume our
        // own pause, and must stay reachable even if loss_uncertain means the
        // progress bytes can no longer be trusted/cleaned.
        Some(SendPauseAction::Resume)
    } else if only.loss_uncertain {
        // Never offer a new Pause from untrustworthy/missing progress.
        None
    } else if only.remaining_bytes > 0 {
        Some(SendPauseAction::Pause)
    } else {
        None
    }
}

/// True only while `owned` still identifies the exact unique active send round
/// and the live lifecycle generation still owns it. Any retirement, generation
/// change, stopped sending flag or ambiguous/mismatched active row clears
/// ownership forever (no later auto-resume from a stale provenance).
fn owned_pause_is_live(
    facts: &SendingPauseFacts,
    active: &[SendProgressSnapshot],
    owned: &SendProgressTarget,
) -> bool {
    if !facts.lifecycle_running
        || facts.lifecycle_generation.is_none()
        || facts.lifecycle_generation != Some(owned.generation)
    {
        return false;
    }
    if !facts.sending || facts.cancelled || facts.cancel_requested {
        return false;
    }
    unique_active_target(active, owned).is_some()
}

/// Closing a paused progress window would remove the only visible continue
/// entry. Automatic restore is permitted ONLY when this window itself
/// initiated the pause (owned exact Target == this window's target and still
/// live/unique), the process is actually paused, sending owns the controls with
/// no concurrent receive/cancel, and the live lifecycle generation matches.
/// A phone/remote-originated pause has owned=None and closing only hides the
/// window; the operator may still explicitly click Continue to override it.
/// Telemetry loss does not remove this recovery for an owned pause because
/// controls are hidden and closing is the remaining safety route.
pub(super) fn sending_dismiss_requires_resume(
    facts: &SendingPauseFacts,
    active: &[SendProgressSnapshot],
    target: &SendProgressTarget,
    owned: Option<&SendProgressTarget>,
) -> bool {
    if !facts.paused
        || !facts.sending
        || facts.receiving
        || facts.cancelled
        || facts.cancel_requested
    {
        return false;
    }
    if !facts.lifecycle_running
        || facts.lifecycle_generation.is_none()
        || facts.lifecycle_generation != Some(target.generation)
    {
        return false;
    }
    let Some(owned) = owned else {
        return false;
    };
    if owned != target {
        return false;
    }
    unique_active_target(active, target).is_some()
}

/// A title-bar close question stays meaningful only while its exact target is
/// still a live, active send of the running generation and no cancel is in
/// progress. Paused (owned or remote), raw-full and loss-uncertain rounds still
/// qualify. Uniqueness is required only for the cancel side; a future fan-out
/// keeps the background/hide option on every real active round.
fn close_ask_live(
    facts: &SendingPauseFacts,
    active: &[SendProgressSnapshot],
    target: &SendProgressTarget,
) -> Result<(), SendCancelRefusal> {
    if !facts.lifecycle_running {
        return Err(SendCancelRefusal::LifecycleNotRunning);
    }
    if facts.lifecycle_generation.is_none() || facts.lifecycle_generation != Some(target.generation)
    {
        return Err(SendCancelRefusal::GenerationMismatch);
    }
    if !facts.sending {
        return Err(SendCancelRefusal::NotSending);
    }
    if facts.cancelled || facts.cancel_requested {
        return Err(SendCancelRefusal::AlreadyCancelling);
    }
    let exact_target_is_active = active.iter().any(|snapshot| {
        snapshot.is_active()
            && snapshot.generation == target.generation
            && snapshot.round_id == target.round_id
            && snapshot.device == target.device
            && send_progress_operation_id(snapshot.generation, snapshot.round_id)
                == target.operation
    });
    if !exact_target_is_active {
        return Err(SendCancelRefusal::RoundEnded);
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum SendProgressWindowChange {
    Open { window: Window, height: f32 },
    Close(Window),
}

struct SendProgressPanel {
    window: Window,
    device: String,
    snapshot: TransferSnapshot,
    view: TransferView,
    height: f32,
}

/// Independent per-round send progress windows. Keyed by exact
/// (generation, round_id); never shares keys, panels, tokens or control routes
/// with ReceiveWindows. Closing a window only hides that local round view and
/// never directly pauses/cancels the real send (it only returns typed intents).
/// A new round gets a fresh window even
/// when an earlier round was dismissed.
#[derive(Default)]
pub(super) struct SendProgressWindows {
    panels: BTreeMap<(u64, u64), SendProgressPanel>,
    /// Locally dismissed active rounds: exact device + OperationId identity.
    dismissed: BTreeMap<(u64, u64), (String, OperationId)>,
    /// In-memory provenance of a pause that THIS window initiated through the
    /// guarded Pause button. Only this exact owned pause may be auto-restored
    /// when its window is closed. A phone/remote pause has owned=None and is
    /// never resumed automatically. Cleared on explicit Resume, observed
    /// paused=false, or loss of the exact live/unique round identity.
    pause_owned: Option<SendProgressTarget>,
    /// One-shot send cancel confirmation waiting for operator choice. It never
    /// pauses anything and is bound to the exact target + originating window.
    cancel_pending: Option<SendCancelPending>,
    /// Exact round for which real control::cancel_send returned true. While the
    /// round stays visibly active the window shows neutral interrupting status
    /// with every control withdrawn. Cleared only when that round retires or a
    /// different round replaces the unique active set.
    cancel_accepted: Option<SendProgressTarget>,
    /// Exact round whose one-shot core commit returned false. No further cancel
    /// is offered for this same round (never retried / second call).
    cancel_blocked: Option<SendProgressTarget>,
    /// Title-bar close question waiting for an explicit answer (background vs
    /// cancel). Independent of cancel_pending; at most one of the two is ever
    /// pending, and neither hides the progress panel by itself.
    close_pending: Option<SendClosePending>,
}

impl SendProgressWindows {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn has_live_panels(&self) -> bool {
        !self.panels.is_empty()
    }

    pub(super) fn contains_window(&self, window: Window) -> bool {
        self.panels.values().any(|panel| panel.window == window)
    }

    /// Remember that THIS progress window initiated control::pause(true).
    /// Called by the controlled host handler only AFTER authorize_pause gave
    /// Pause and the real control call happened. Resume intents never record.
    pub(super) fn note_owned_pause(&mut self, intent: &SendProgressIntent) {
        if intent.action != SendPauseAction::Pause {
            return;
        }
        self.pause_owned = Some(SendProgressTarget {
            generation: intent.generation,
            round_id: intent.round_id,
            device: intent.device.clone(),
            operation: intent.operation.clone(),
        });
    }

    /// Explicit Resume was actually applied (or app teardown superseded it):
    /// forget pause provenance so nothing can later auto-resume on its behalf.
    pub(super) fn clear_owned_pause(&mut self) {
        self.pause_owned = None;
    }

    /// Observe freshly sampled facts + active rounds. Clear ownership when the
    /// process is observed paused=false (any external/phone/terminal recovery)
    /// or when the owned exact target no longer matches the unique live active
    /// send round (retired, generation changed, sending stopped, ambiguous).
    /// Clearing is irreversible until another authorized Pause button call; a
    /// wrongly/early cleared ownership can never trigger automatic resume.
    pub(super) fn observe_pause_facts(
        &mut self,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) {
        let Some(owned) = self.pause_owned.as_ref() else {
            return;
        };
        if !facts.paused || !owned_pause_is_live(facts, active, owned) {
            self.pause_owned = None;
        }
    }

    fn target_for(&self, window: Window) -> Option<SendProgressTarget> {
        self.panels
            .iter()
            .find_map(|(&(generation, round_id), panel)| {
                if panel.window != window {
                    return None;
                }
                let operation = panel
                    .snapshot
                    .ops
                    .first()
                    .map(|op| op.id.clone())
                    .unwrap_or_else(|| OperationId::new(""));
                Some(SendProgressTarget {
                    generation,
                    round_id,
                    device: panel.device.clone(),
                    operation,
                })
            })
    }

    /// Pure pause/resume capability + typed intent for one exact window, using
    /// caller-supplied real facts/monitor snapshots. Returns None whenever the
    /// guard says controls must stay hidden/disabled.
    pub(super) fn pause_intent_for(
        &self,
        window: Window,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendProgressIntent> {
        let target = self.target_for(window)?;
        if self.window_is_interrupting(&target, facts, active) {
            return None;
        }
        let action = sending_pause_action(facts, active, &target)?;
        Some(SendProgressIntent {
            window,
            generation: target.generation,
            round_id: target.round_id,
            device: target.device,
            operation: target.operation,
            action,
        })
    }

    /// Host-side second validation before touching control::pause. The intent
    /// must still equal a freshly computed allowed intent for the same exact
    /// window/round/device/operation/action under current facts and monitor.
    pub(super) fn authorize_pause(
        &self,
        intent: &SendProgressIntent,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendPauseAction> {
        let fresh = self.pause_intent_for(intent.window, facts, active)?;
        if fresh != *intent {
            return None;
        }
        Some(fresh.action)
    }

    /// Whether this exact window's round must render only the neutral
    /// interrupting status with no pause/resume/cancel controls. True once real
    /// core flags report cancel in progress or this host recorded an accepted
    /// cancel for the exact target, while that target is still the unique
    /// active send snapshot of the live Running generation. It remains non-
    /// terminal: telemetry Stopped / M3b authority notice / generation end
    /// retire the round and close the window.
    fn window_is_interrupting(
        &self,
        target: &SendProgressTarget,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> bool {
        if !facts.lifecycle_running || facts.lifecycle_generation != Some(target.generation) {
            return false;
        }
        let flagged = self.cancel_accepted.as_ref() == Some(target)
            || facts.cancel_requested
            || facts.cancelled;
        flagged && unique_active_target(active, target).is_some()
    }

    /// Pure cancel capability + typed request intent for one exact window.
    /// Returns None while a confirmation is already pending, after this round
    /// was accepted/refused, or whenever the real guard denies cancellation.
    pub(super) fn cancel_intent_for(
        &self,
        window: Window,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendCancelIntent> {
        let target = self.target_for(window)?;
        if self.cancel_pending.is_some() {
            return None;
        }
        if self.cancel_accepted.is_some() || self.cancel_blocked.as_ref() == Some(&target) {
            return None;
        }
        sending_cancel_permission(facts, active, &target).ok()?;
        Some(SendCancelIntent {
            window,
            generation: target.generation,
            round_id: target.round_id,
            device: target.device,
            operation: target.operation,
        })
    }

    /// First click on 取消发送: revalidate the typed request against fresh
    /// facts/active state and bind at most one pending confirmation. This only
    /// records UI state; it never calls control::cancel_send or control::pause.
    pub(super) fn request_cancel(
        &mut self,
        intent: &SendCancelIntent,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Result<(), SendCancelRefusal> {
        if self.cancel_pending.is_some() {
            return Err(SendCancelRefusal::AlreadyPending);
        }
        if self.cancel_accepted.is_some() {
            return Err(SendCancelRefusal::AlreadyResolved);
        }
        let Some(target) = self.target_for(intent.window) else {
            return Err(SendCancelRefusal::UnknownWindow);
        };
        if intent.generation != target.generation
            || intent.round_id != target.round_id
            || intent.device != target.device
            || intent.operation != target.operation
        {
            return Err(SendCancelRefusal::TargetMismatch);
        }
        if self.cancel_blocked.as_ref() == Some(&target) {
            return Err(SendCancelRefusal::CoreRejected);
        }
        if self.window_is_interrupting(&target, facts, active) {
            return Err(SendCancelRefusal::AlreadyCancelling);
        }
        sending_cancel_permission(facts, active, &target)?;
        self.cancel_pending = Some(SendCancelPending {
            target,
            origin: intent.window,
        });
        // Starting the real cancel confirmation supersedes any still-open title-
        // bar close question: only one confirmation is ever pending.
        self.close_pending = None;
        Ok(())
    }

    pub(super) fn pending_cancel(&self) -> Option<&SendCancelPending> {
        self.cancel_pending.as_ref()
    }

    pub(super) fn close_pending(&self) -> Option<&SendClosePending> {
        self.close_pending.as_ref()
    }

    /// Title-bar × on a mounted send progress window. For an exact live active
    /// send of the running generation it only binds a one-shot close question:
    /// the panel stays mounted, nothing is hidden, paused, resumed or cancelled
    /// yet. If a cancel or close confirmation is already pending, repeated/other
    /// clicks change nothing. Already accepted/requested cancellation keeps the
    /// old local-only hide.
    pub(super) fn request_title_close(
        &mut self,
        window: Window,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> SendTitleCloseOutcome {
        self.observe_pause_facts(facts, active);
        let Some(target) = self.target_for(window) else {
            return SendTitleCloseOutcome::DismissNow;
        };
        if self.close_pending.is_some() || self.cancel_pending.is_some() {
            return SendTitleCloseOutcome::AlreadyPending;
        }
        if self.cancel_accepted.as_ref() == Some(&target)
            || self.window_is_interrupting(&target, facts, active)
            || close_ask_live(facts, active, &target).is_err()
        {
            return SendTitleCloseOutcome::DismissNow;
        }
        self.close_pending = Some(SendClosePending {
            target,
            origin: window,
        });
        SendTitleCloseOutcome::Ask
    }

    /// Forget a pending close question without hiding anything. Used by Escape,
    /// the confirmation title-bar close, app quit and superseding actions.
    pub(super) fn abandon_close_ask(&mut self) -> bool {
        self.close_pending.take().is_some()
    }

    /// Periodic revalidation of the still-open close question. It is consumed
    /// without any action when its origin panel is gone, the bound round is no
    /// longer a live active send of this generation, or cancellation has
    /// started/accepted. Returns the refusal reason for neutral logging.
    pub(super) fn expire_close_ask(
        &mut self,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendCancelRefusal> {
        let pending = self.close_pending.as_ref()?;
        let reason = if self.cancel_pending.is_some() {
            Some(SendCancelRefusal::AlreadyPending)
        } else if !self.panels.values().any(|panel| {
            panel.window == pending.origin
                && self.target_for(panel.window) == Some(pending.target.clone())
        }) {
            Some(SendCancelRefusal::OriginClosed)
        } else if self.cancel_accepted.as_ref() == Some(&pending.target) {
            Some(SendCancelRefusal::AlreadyCancelling)
        } else {
            close_ask_live(facts, active, &pending.target).err()
        };
        if reason.is_some() {
            self.close_pending = None;
        }
        reason
    }

    /// Accurate view facts for the open close question: what the background
    /// side does (continue running / resume this window’s owned pause / keep a
    /// remote pause) and whether “取消传输…” may enter the existing cancel
    /// confirmation. Never mutates control flags or ownership beyond the
    /// defensive observation already used by every frame.
    pub(super) fn close_ask_view(
        &mut self,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendCloseAskView> {
        self.observe_pause_facts(facts, active);
        let pending = self.close_pending.clone()?;
        if self.target_for(pending.origin)? != pending.target {
            return None;
        }
        let background = if facts.paused {
            if sending_dismiss_requires_resume(
                facts,
                active,
                &pending.target,
                self.pause_owned.as_ref(),
            ) {
                SendCloseBackground::ResumeOwnedPause
            } else {
                SendCloseBackground::KeepPaused
            }
        } else {
            SendCloseBackground::ContinueRunning
        };
        let cancel_available = self.cancel_blocked.as_ref() != Some(&pending.target)
            && self.cancel_pending.is_none()
            && !self.window_is_interrupting(&pending.target, facts, active)
            && sending_cancel_permission(facts, active, &pending.target).is_ok();
        Some(SendCloseAskView {
            background,
            cancel_available,
        })
    }

    /// Answer the one-shot close question. The pending ask is consumed first
    /// for every outcome. ContinueInBackground only authorizes the host to hide
    /// the origin panel (after the existing owned-pause restore check); it
    /// never touches control flags itself. CancelTransfer never calls the core:
    /// it only binds the existing independent cancel confirmation, which still
    /// requires its own Keep/Discard confirmation. A blocked or stale cancel
    /// leaves the progress panel mounted and unchanged.
    pub(super) fn resolve_close_ask(
        &mut self,
        decision: SendCloseDecision,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> SendCloseResolution {
        self.observe_pause_facts(facts, active);
        let Some(pending) = self.close_pending.take() else {
            return SendCloseResolution::Stale(SendCancelRefusal::NoPending);
        };
        let origin_alive = self
            .panels
            .values()
            .any(|panel| panel.window == pending.origin)
            && self.target_for(pending.origin) == Some(pending.target.clone());
        if !origin_alive {
            return SendCloseResolution::Stale(SendCancelRefusal::OriginClosed);
        }
        match decision {
            SendCloseDecision::ContinueInBackground => {
                if self.cancel_accepted.as_ref() == Some(&pending.target) {
                    return SendCloseResolution::Stale(SendCancelRefusal::AlreadyCancelling);
                }
                match close_ask_live(facts, active, &pending.target) {
                    Ok(()) => SendCloseResolution::DismissInBackground {
                        origin: pending.origin,
                    },
                    Err(reason) => SendCloseResolution::Stale(reason),
                }
            }
            SendCloseDecision::CancelTransfer => {
                if self.cancel_pending.is_some() {
                    return SendCloseResolution::Stale(SendCancelRefusal::AlreadyPending);
                }
                if self.cancel_blocked.as_ref() == Some(&pending.target) {
                    return SendCloseResolution::CancelUnavailable(SendCancelRefusal::CoreRejected);
                }
                if self.cancel_accepted.as_ref() == Some(&pending.target)
                    || self.window_is_interrupting(&pending.target, facts, active)
                {
                    return SendCloseResolution::Stale(SendCancelRefusal::AlreadyCancelling);
                }
                match sending_cancel_permission(facts, active, &pending.target) {
                    Ok(()) => {
                        let target = pending.target;
                        self.cancel_pending = Some(SendCancelPending {
                            target: target.clone(),
                            origin: pending.origin,
                        });
                        SendCloseResolution::CancelConfirmationOpened { target }
                    }
                    Err(reason) => SendCloseResolution::CancelUnavailable(reason),
                }
            }
        }
    }

    /// Close a pending confirmation without any control call (Continue/Escape/
    /// title-bar close/app quit/receiver-concurrency takeover). Returns whether
    /// one was pending. One-shot: a later Keep/Discard has nothing to consume.
    pub(super) fn abandon_cancel_ask(&mut self) -> bool {
        self.cancel_pending.take().is_some()
    }

    /// Periodic revalidation of a still-open confirmation against fresh facts/
    /// active snapshots and the originating progress window. On mismatch the
    /// pending ask is consumed without submitting anything.
    pub(super) fn expire_cancel_ask(
        &mut self,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendCancelRefusal> {
        let pending = self.cancel_pending.as_ref()?;
        let reason = if !self
            .panels
            .values()
            .any(|panel| panel.window == pending.origin)
        {
            Some(SendCancelRefusal::OriginClosed)
        } else {
            sending_cancel_permission(facts, active, &pending.target).err()
        };
        if reason.is_some() {
            self.cancel_pending = None;
        }
        reason
    }

    /// Resolve the one-shot confirmation. The pending token is consumed first
    /// for every outcome. Continue never calls `commit`. KeepProgress commits
    /// discard=false; DiscardPartial commits discard=true. Keep/Discard first
    /// revalidate the latest caller-supplied facts/active snapshots and origin
    /// window; only then is `commit` invoked exactly once. Its bool is the real
    /// control::cancel_send return: true records accepted and withdraws all
    /// controls into neutral interrupting status; false records a blocked
    /// round and is never retried or followed by a second choice. No PC file is
    /// touched here or by the closure.
    pub(super) fn resolve_cancel_ask<F>(
        &mut self,
        choice: cancel::Choice,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
        commit: F,
    ) -> SendCancelOutcome
    where
        F: FnOnce(bool) -> bool,
    {
        let Some(pending) = self.cancel_pending.take() else {
            return SendCancelOutcome::Stale(SendCancelRefusal::NoPending);
        };
        if choice == cancel::Choice::Continue {
            return SendCancelOutcome::Continue;
        }
        let discard = choice == cancel::Choice::DiscardPartial;
        if !self
            .panels
            .values()
            .any(|panel| panel.window == pending.origin)
        {
            return SendCancelOutcome::Stale(SendCancelRefusal::OriginClosed);
        }
        if let Err(reason) = sending_cancel_permission(facts, active, &pending.target) {
            return SendCancelOutcome::Stale(reason);
        }
        if commit(discard) {
            self.cancel_accepted = Some(pending.target.clone());
            SendCancelOutcome::Accepted {
                target: pending.target,
                discard,
            }
        } else {
            self.cancel_blocked = Some(pending.target.clone());
            SendCancelOutcome::RejectedByCore {
                target: pending.target,
                discard,
            }
        }
    }

    /// Closing this local window must first call control::pause(false) only
    /// under the exact unique-owned-paused-send rule above; never for a phone/
    /// remote pause (owned=None), multi-round, non-paused, receive-concurrent,
    /// cancelled, stale-generation or foreign window. Observations are applied
    /// defensively first so stale provenance can never authorize a resume.
    pub(super) fn dismiss_requires_resume(
        &mut self,
        window: Window,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> bool {
        self.observe_pause_facts(facts, active);
        let Some(target) = self.target_for(window) else {
            return false;
        };
        sending_dismiss_requires_resume(facts, active, &target, self.pause_owned.as_ref())
    }

    /// Reconcile windows with the currently active real rounds. Retired rounds
    /// (including snapshot.end Some for Stopped/Retired/GenerationEnded) are
    /// simply absent/ignored and only produce a local Close change; no terminal
    /// UI state or message is ever created here.
    fn reconcile(&mut self, active: &[SendProgressSnapshot]) -> Vec<SendProgressWindowChange> {
        let active_map: BTreeMap<(u64, u64), &SendProgressSnapshot> = active
            .iter()
            .filter(|snapshot| snapshot.is_active())
            .map(|snapshot| ((snapshot.generation, snapshot.round_id), snapshot))
            .collect();
        // A retired/changed/ambiguous active set invalidates pause provenance.
        if let Some(owned) = self.pause_owned.as_ref() {
            let still_live = active_map.len() == 1
                && active_map
                    .get(&(owned.generation, owned.round_id))
                    .is_some_and(|snapshot| {
                        snapshot.is_active()
                            && snapshot.device == owned.device
                            && send_progress_operation_id(snapshot.generation, snapshot.round_id)
                                == owned.operation
                    });
            if !still_live {
                self.pause_owned = None;
            }
        }
        // Cancel provenance is valid only for the exact unique active round.
        // A retired round (real Stopped/authority/generation end) or a new
        // round clears accepted/blocked/pending state without terminal UI.
        if self
            .cancel_accepted
            .as_ref()
            .is_some_and(|target| !target_is_unique_in_map(&active_map, target))
        {
            self.cancel_accepted = None;
        }
        if self
            .cancel_blocked
            .as_ref()
            .is_some_and(|target| !target_is_unique_in_map(&active_map, target))
        {
            self.cancel_blocked = None;
        }
        if self
            .cancel_pending
            .as_ref()
            .is_some_and(|pending| !target_is_unique_in_map(&active_map, &pending.target))
        {
            self.cancel_pending = None;
        }
        if self
            .close_pending
            .as_ref()
            .is_some_and(|pending| !target_is_unique_in_map(&active_map, &pending.target))
        {
            self.close_pending = None;
        }
        let mut changes = Vec::new();
        self.dismissed.retain(|key, (device, id)| {
            active_map.get(key).is_some_and(|snapshot| {
                snapshot.generation == key.0
                    && snapshot.round_id == key.1
                    && snapshot.device == *device
                    && send_progress_operation_id(key.0, key.1) == *id
            })
        });
        let mut closing = Vec::new();
        for (key, panel) in &self.panels {
            if !active_map.contains_key(key) || self.dismissed.contains_key(key) {
                changes.push(SendProgressWindowChange::Close(panel.window));
                closing.push(*key);
            }
        }
        for key in closing {
            self.panels.remove(&key);
        }
        // An auto-retired/dismissed origin can no longer own a close question.
        if self.close_pending.as_ref().is_some_and(|pending| {
            !self
                .panels
                .values()
                .any(|panel| panel.window == pending.origin)
        }) {
            self.close_pending = None;
        }
        for (key, snapshot) in active_map {
            if self.dismissed.contains_key(&key) {
                continue;
            }
            if let Some(panel) = self.panels.get_mut(&key) {
                let details = panel.snapshot.details;
                panel.device = snapshot.device.clone();
                panel.snapshot = project_send_progress_snapshot(snapshot, details);
            } else {
                let window = Window::named(("cpui-send-progress", key.0, key.1));
                let projected = project_send_progress_snapshot(snapshot, false);
                let height = send_progress_visible_height(&projected);
                changes.push(SendProgressWindowChange::Open { window, height });
                self.panels.insert(
                    key,
                    SendProgressPanel {
                        window,
                        device: snapshot.device.clone(),
                        snapshot: projected,
                        view: TransferView::new(),
                        height,
                    },
                );
            }
        }
        changes
    }

    /// Reconcile and apply only native window open/close requests. Opening is
    /// once per active round, does not focus or steal input, and never opens
    /// duplicate windows on later ticks.
    pub(super) fn update(&mut self, app: &mut AppControl<'_>, active: &[SendProgressSnapshot]) {
        for change in self.reconcile(active) {
            match change {
                SendProgressWindowChange::Open { window, height } => {
                    app.open_window(
                        window,
                        Options::new(SEND_PROGRESS_WINDOW_TITLE)
                            .size(TRANSFER_WINDOW_WIDTH, height)
                            .min_size(TRANSFER_WINDOW_WIDTH, SEND_PROGRESS_MIN_HEIGHT)
                            .always_on_top(true)
                            .focused(false),
                    );
                }
                SendProgressWindowChange::Close(window) => app.close_window(window),
            }
        }
    }

    /// Local title-bar close of one progress window. Hides only this exact
    /// round view and never pauses/cancels/retires the real transfer.
    pub(super) fn dismiss(&mut self, window: Window) -> bool {
        let Some((&key, panel)) = self.panels.iter().find(|(_, panel)| panel.window == window)
        else {
            return false;
        };
        let identity = (
            panel.device.clone(),
            send_progress_operation_id(key.0, key.1),
        );
        self.panels.remove(&key);
        self.dismissed.insert(key, identity);
        // Closing the originating progress window invalidates any unconfirmed
        // send cancel ask bound to it (equivalent to Continue, no control call).
        if self
            .cancel_pending
            .as_ref()
            .is_some_and(|pending| pending.origin == window)
        {
            self.cancel_pending = None;
        }
        // This local window is gone; it can no longer auto-restore anything.
        // Clearing provenance is always safe (a cleared ownership never
        // triggers automatic resume; only a fresh authorized Pause can re-arm).
        if self
            .pause_owned
            .as_ref()
            .is_some_and(|owned| owned.generation == key.0 && owned.round_id == key.1)
        {
            self.pause_owned = None;
        }
        // A hidden origin cannot keep a close question alive; the confirmation
        // window closes on the next sync and nothing else is touched.
        if self
            .close_pending
            .as_ref()
            .is_some_and(|pending| pending.origin == window)
        {
            self.close_pending = None;
        }
        true
    }

    /// App-quit local cleanup: close only our local windows. The real send and
    /// all telemetry/terminal machinery are deliberately untouched.
    pub(super) fn close_all_local(&mut self, app: &mut AppControl<'_>) {
        self.pause_owned = None;
        self.cancel_pending = None;
        self.close_pending = None;
        self.cancel_accepted = None;
        self.cancel_blocked = None;
        for panel in std::mem::take(&mut self.panels).into_values() {
            app.close_window(panel.window);
        }
    }

    /// Legacy pause-only entry (kept for compatibility). It renders the
    /// pause/resume chip when that pure guard allows and returns only the typed
    /// pause intent. Production uses `show_with_cancel` for both independent
    /// controls and neutral interrupting status. Only local details toggling is
    /// handled here; control flags and real transfer state are never mutated.
    pub(super) fn show(
        &mut self,
        ui: &mut Ui<'_>,
        dark: bool,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendProgressIntent> {
        let window = ui.window();
        let theme = TransferTheme::for_dark(dark);
        // Defensive observation before rendering: stale ownership is cleared
        // immediately on paused=false or any identity/lifecycle mismatch.
        self.observe_pause_facts(facts, active);
        let allowed = self.pause_intent_for(window, facts, active);
        let Some(panel) = self
            .panels
            .values_mut()
            .find(|panel| panel.window == window)
        else {
            return None;
        };
        ui.set_title(SEND_PROGRESS_WINDOW_TITLE);
        // Render from the freshest active snapshot under the caller's current
        // paused fact while controls are offered, so a phone/remote pause, a
        // button click before the next poll, or raw-full paused state always
        // shows the matching 继续/暂停 label immediately.
        let render_snapshot = if let Some(allowed_intent) = &allowed {
            let live = active.iter().find(|snapshot| {
                snapshot.is_active()
                    && snapshot.generation == allowed_intent.generation
                    && snapshot.round_id == allowed_intent.round_id
                    && snapshot.device == allowed_intent.device
            });
            match live {
                Some(snapshot) => {
                    let mut adjusted = snapshot.clone();
                    adjusted.paused = facts.paused;
                    project_send_progress_snapshot(&adjusted, panel.snapshot.details)
                }
                None => panel.snapshot.clone(),
            }
        } else {
            panel.snapshot.clone()
        };
        let controls = if allowed.is_some() {
            TransferControls::PauseOnly
        } else {
            TransferControls::ReadOnly
        };
        let action = panel
            .view
            .show_with_controls(ui, &render_snapshot, &theme, controls);
        let mut intent = None;
        match action {
            Some(TransferAction::ToggleDetails) => {
                panel.snapshot.details = !panel.snapshot.details;
                ui.request_repaint();
            }
            Some(TransferAction::TogglePause { op }) => {
                if let Some(allowed_intent) = allowed {
                    if allowed_intent.operation == op {
                        intent = Some(allowed_intent);
                    }
                }
            }
            // Cancel/Close are never offered by PauseOnly/ReadOnly for our live
            // Running/Paused mapping; ignore them defensively.
            _ => {}
        }
        let height = send_progress_visible_height(&panel.snapshot);
        if (height - panel.height).abs() > 0.5 {
            panel.height = height;
            ui.set_window_size(ui.window_size().0.max(TRANSFER_WINDOW_WIDTH), height);
        }
        intent
    }

    /// Interruptible production entry for one send progress window. It keeps
    /// the existing pause/resume guard and adds the independent cancel
    /// capability from `sending_cancel_permission`. After cancel acceptance or
    /// real cancel flags it renders a neutral non-terminal interrupting status
    /// with ReadOnly controls (no pause/resume/cancel chips). All outputs are
    /// typed intents; this method never mutates control flags or files.
    pub(super) fn show_with_cancel(
        &mut self,
        ui: &mut Ui<'_>,
        dark: bool,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
    ) -> Option<SendProgressAction> {
        let window = ui.window();
        let theme = TransferTheme::for_dark(dark);
        self.observe_pause_facts(facts, active);
        let pause_allowed = self.pause_intent_for(window, facts, active);
        let cancel_allowed = self.cancel_intent_for(window, facts, active);
        let target = self.target_for(window);
        let interrupting = target
            .as_ref()
            .is_some_and(|target| self.window_is_interrupting(target, facts, active));
        let Some(panel) = self
            .panels
            .values_mut()
            .find(|panel| panel.window == window)
        else {
            return None;
        };
        ui.set_title(if interrupting {
            SEND_INTERRUPTING_WINDOW_TITLE
        } else {
            SEND_PROGRESS_WINDOW_TITLE
        });
        let details = panel.snapshot.details;
        let live_for = |intent_generation: u64, intent_round: u64, intent_device: &str| {
            active.iter().find(|snapshot| {
                snapshot.is_active()
                    && snapshot.generation == intent_generation
                    && snapshot.round_id == intent_round
                    && snapshot.device == intent_device
            })
        };
        let render_snapshot = if interrupting {
            let base = match live_for(
                target.as_ref().map(|t| t.generation).unwrap_or(0),
                target.as_ref().map(|t| t.round_id).unwrap_or(0),
                target.as_ref().map(|t| t.device.as_str()).unwrap_or(""),
            ) {
                Some(snapshot) => {
                    let mut adjusted = snapshot.clone();
                    // Interrupting is not the paused control state; never render
                    // a stale 暂停/继续 cue or 已暂停 wording under this status.
                    adjusted.paused = false;
                    project_send_progress_snapshot(&adjusted, details)
                }
                None => panel.snapshot.clone(),
            };
            mark_send_interrupting(base)
        } else if let Some((generation, round_id, device, paused_flag)) = pause_allowed
            .as_ref()
            .map(|intent| {
                (
                    intent.generation,
                    intent.round_id,
                    intent.device.as_str(),
                    facts.paused,
                )
            })
            .or_else(|| {
                cancel_allowed.as_ref().map(|intent| {
                    (
                        intent.generation,
                        intent.round_id,
                        intent.device.as_str(),
                        facts.paused,
                    )
                })
            })
        {
            match live_for(generation, round_id, device) {
                Some(snapshot) => {
                    let mut adjusted = snapshot.clone();
                    adjusted.paused = paused_flag;
                    project_send_progress_snapshot(&adjusted, details)
                }
                None => panel.snapshot.clone(),
            }
        } else {
            panel.snapshot.clone()
        };
        let controls = if interrupting {
            TransferControls::ReadOnly
        } else {
            TransferControls::Send {
                pause: pause_allowed.is_some(),
                cancel: cancel_allowed.is_some(),
            }
        };
        let action = panel
            .view
            .show_with_controls(ui, &render_snapshot, &theme, controls);
        let mut result = None;
        match action {
            Some(TransferAction::ToggleDetails) => {
                panel.snapshot.details = !panel.snapshot.details;
                ui.request_repaint();
            }
            Some(TransferAction::TogglePause { op }) => {
                if let Some(intent) = pause_allowed {
                    if intent.operation == op {
                        result = Some(SendProgressAction::Pause(intent));
                    }
                }
            }
            Some(TransferAction::Cancel { op, sending }) => {
                if let Some(intent) = cancel_allowed {
                    if sending && intent.operation == op {
                        result = Some(SendProgressAction::Cancel(intent));
                    }
                }
            }
            _ => {}
        }
        let height = send_progress_visible_height(&panel.snapshot);
        if (height - panel.height).abs() > 0.5 {
            panel.height = height;
            ui.set_window_size(ui.window_size().0.max(TRANSFER_WINDOW_WIDTH), height);
        }
        result
    }
}

/// Neutral interruption projection: keeps real byte progress visible but
/// replaces the action headline, status, rate and ETA wording with the fixed
/// waiting text. The old "正在发送到 …" headline must not contradict the
/// interrupting title/status. No flag is marked done/failed/cancelled/
/// uncertain and no success wording is invented.
fn mark_send_interrupting(mut snapshot: TransferSnapshot) -> TransferSnapshot {
    snapshot.cancelling = true;
    snapshot.summary_text = SEND_INTERRUPTING_TEXT.to_owned();
    for op in &mut snapshot.ops {
        op.action_text = SEND_INTERRUPTING_TEXT.to_owned();
        op.detail_text = SEND_INTERRUPTING_TEXT.to_owned();
        op.eta_text = "—".to_owned();
        op.remain_text = "—".to_owned();
        op.speed_text = "速度: —".to_owned();
        op.flow_on = false;
        op.fail_text.clear();
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn plan(files: u64, bytes: u64, resumed: u64, channels: &[&str]) -> RoundPlan {
        RoundPlan {
            planned_files: files,
            planned_bytes: bytes,
            resumed_bytes: resumed,
            channels: channels.iter().map(|name| (*name).to_owned()).collect(),
            source_paths: Vec::new(),
        }
    }

    fn sample(written: u64, blocks: u64, channel_bytes: u64) -> RoundSample {
        RoundSample {
            written_bytes: written,
            blocks_written: blocks,
            channels: vec![ChannelWritten {
                channel: 0,
                written_bytes: channel_bytes,
                blocks_written: blocks,
            }],
            current_file: None,
        }
    }

    fn sample_channels(written: u64, blocks: u64, channels: &[(u8, u64, u64)]) -> RoundSample {
        RoundSample {
            written_bytes: written,
            blocks_written: blocks,
            channels: channels
                .iter()
                .map(|&(channel, written_bytes, blocks_written)| ChannelWritten {
                    channel,
                    written_bytes,
                    blocks_written,
                })
                .collect(),
            current_file: None,
        }
    }

    fn running(generation: u64) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(generation),
            sessions: BTreeMap::new(),
        }
    }

    fn retiring(generation: u64, phase: LifecyclePhase) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation: Some(generation),
            sessions: BTreeMap::new(),
        }
    }

    fn stopped() -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: LifecyclePhase::Stopped,
            generation: None,
            sessions: BTreeMap::new(),
        }
    }

    fn event(
        generation: u64,
        sequence: u64,
        round_id: u64,
        device: &str,
        at: Instant,
        kind: EventKind,
    ) -> Event {
        Event {
            generation,
            sequence,
            round_id,
            device: device.to_owned(),
            at,
            kind,
        }
    }

    fn batch(generation: u64, loss: bool, events: Vec<Event>) -> Batch {
        Batch {
            generation,
            loss,
            events,
        }
    }

    fn started(
        generation: u64,
        sequence: u64,
        round_id: u64,
        device: &str,
        at: Instant,
        plan: RoundPlan,
    ) -> Event {
        event(
            generation,
            sequence,
            round_id,
            device,
            at,
            EventKind::Started(plan),
        )
    }

    fn progress(
        generation: u64,
        sequence: u64,
        round_id: u64,
        device: &str,
        at: Instant,
        sample: RoundSample,
    ) -> Event {
        event(
            generation,
            sequence,
            round_id,
            device,
            at,
            EventKind::Progress(sample),
        )
    }

    fn stopped_event(
        generation: u64,
        sequence: u64,
        round_id: u64,
        device: &str,
        at: Instant,
    ) -> Event {
        event(
            generation,
            sequence,
            round_id,
            device,
            at,
            EventKind::Stopped,
        )
    }

    #[test]
    fn synthetic_started_progress_accumulates_real_speed_and_credit() {
        let generation = 7;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    11,
                    "device-A",
                    t0,
                    plan(1, 1_000, 100, &["wlan0"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        let initial = &frame.rounds[0];
        assert_eq!(initial.round_id, 11);
        assert_eq!(initial.device, "device-A");
        assert_eq!(initial.sample.written_bytes, 0);
        assert_eq!(initial.completed_bytes, 100);
        assert_eq!(initial.remaining_bytes, 900);
        assert_eq!(initial.speed_bytes_per_sec, 0.0);
        assert!(initial.is_active());

        // First sample only establishes the baseline; bytes are real immediately.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    2,
                    11,
                    "device-A",
                    t0 + Duration::from_millis(100),
                    sample(100, 1, 100),
                )],
            )),
            false,
        );
        let first = &frame.rounds[0];
        assert_eq!(first.sample.written_bytes, 100);
        assert_eq!(first.completed_bytes, 200);
        assert_eq!(first.speed_bytes_per_sec, 0.0);
        assert_eq!(
            first.last_progress_at,
            Some(t0 + Duration::from_millis(100))
        );

        // 200 more bytes over 200 ms = 1000 B/s; first measured rate is not smoothed from zero.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    11,
                    "device-A",
                    t0 + Duration::from_millis(300),
                    sample(300, 3, 300),
                )],
            )),
            false,
        );
        let measured = &frame.rounds[0];
        assert_eq!(measured.sample.written_bytes, 300);
        assert!((measured.speed_bytes_per_sec - 1000.0).abs() < 1e-6);
        assert_eq!(measured.completed_bytes, 400);

        // Next usable interval (>=100 ms) adds 250 B over 100 ms = 2500 B/s:
        // EMA = 0.6*1000 + 0.4*2500 = 1600.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    11,
                    "device-A",
                    t0 + Duration::from_millis(400),
                    sample(550, 6, 550),
                )],
            )),
            false,
        );
        let smoothed = &frame.rounds[0];
        assert_eq!(smoothed.sample.written_bytes, 550);
        assert!((smoothed.speed_bytes_per_sec - 1600.0).abs() < 1e-6);
        assert_eq!(smoothed.completed_bytes, 650);
        assert!(smoothed.is_active());

        // Same timestamp with more bytes: totals update, baseline waits for elapsed time.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    11,
                    "device-A",
                    t0 + Duration::from_millis(400),
                    sample(650, 7, 650),
                )],
            )),
            false,
        );
        let same_time = monitor.snapshot(generation, 11).unwrap();
        assert_eq!(same_time.sample.written_bytes, 650);
        assert!((same_time.speed_bytes_per_sec - 1600.0).abs() < 1e-6);
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    6,
                    11,
                    "device-A",
                    t0 + Duration::from_millis(500),
                    sample(750, 8, 750),
                )],
            )),
            false,
        );
        // The zero-dt 100 B stays pending in the original 550-byte baseline:
        // at +500ms delta is 200 B over 100 ms = 2000 B/s; EMA = 0.6*1600 +
        // 0.4*2000 = 1760. No earlier bytes were lost to a tiny/zero gap.
        let after_zero_dt = monitor.snapshot(generation, 11).unwrap();
        assert!((after_zero_dt.speed_bytes_per_sec - 1760.0).abs() < 1e-6);
    }

    #[test]
    fn two_rounds_same_device_interleaved_and_back_to_back_never_share_state() {
        let generation = 9;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        1,
                        "same-phone",
                        t0,
                        plan(1, 1_000, 0, &["lan0"]),
                    ),
                    started(
                        generation,
                        2,
                        2,
                        "same-phone",
                        t0,
                        plan(1, 4_000, 0, &["lan0"]),
                    ),
                    progress(
                        generation,
                        3,
                        1,
                        "same-phone",
                        t0 + Duration::from_millis(100),
                        sample(100, 1, 100),
                    ),
                    progress(
                        generation,
                        4,
                        2,
                        "same-phone",
                        t0 + Duration::from_millis(100),
                        sample(1_000, 10, 1_000),
                    ),
                    progress(
                        generation,
                        5,
                        1,
                        "same-phone",
                        t0 + Duration::from_millis(300),
                        sample(300, 3, 300),
                    ),
                    progress(
                        generation,
                        6,
                        2,
                        "same-phone",
                        t0 + Duration::from_millis(300),
                        sample(2_000, 20, 2_000),
                    ),
                ],
            )),
            false,
        );
        let frame = monitor.frame();
        assert_eq!(frame.rounds.len(), 2);
        let first = monitor.snapshot(generation, 1).unwrap();
        let second = monitor.snapshot(generation, 2).unwrap();
        assert_eq!(first.sample.written_bytes, 300);
        assert_eq!(first.plan.planned_bytes, 1_000);
        assert!((first.speed_bytes_per_sec - 1_000.0).abs() < 1e-6);
        assert_eq!(first.completed_bytes, 300);
        assert_eq!(second.sample.written_bytes, 2_000);
        assert_eq!(second.plan.planned_bytes, 4_000);
        // 1000 B over 200 ms = 5000 B/s, completely independent of round 1.
        assert!((second.speed_bytes_per_sec - 5_000.0).abs() < 1e-6);
        assert_eq!(second.completed_bytes, 2_000);

        // Round 1 stops; round 2 continues independently.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    stopped_event(
                        generation,
                        7,
                        1,
                        "same-phone",
                        t0 + Duration::from_millis(350),
                    ),
                    progress(
                        generation,
                        8,
                        2,
                        "same-phone",
                        t0 + Duration::from_millis(500),
                        sample(3_000, 30, 3_000),
                    ),
                ],
            )),
            false,
        );
        let first = monitor.snapshot(generation, 1).unwrap();
        assert_eq!(first.end, Some(SendProgressEnd::TelemetryStopped));
        assert_eq!(first.sample.written_bytes, 300);
        assert_eq!(first.speed_bytes_per_sec, 0.0);
        let second = monitor.snapshot(generation, 2).unwrap();
        assert_eq!(second.sample.written_bytes, 3_000);
        assert!((second.speed_bytes_per_sec - 5_000.0).abs() < 1e-6);
        assert!(second.is_active());

        // Back-to-back round 3 on the same device starts at zero with its own plan/speed.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    9,
                    3,
                    "same-phone",
                    t0 + Duration::from_millis(550),
                    plan(2, 900, 50, &["wifi"]),
                )],
            )),
            false,
        );
        let third = monitor.snapshot(generation, 3).unwrap();
        assert_eq!(third.sample.written_bytes, 0);
        assert_eq!(third.sample.blocks_written, 0);
        assert!(third.sample.current_file.is_none());
        assert_eq!(third.speed_bytes_per_sec, 0.0);
        assert_eq!(third.plan, plan(2, 900, 50, &["wifi"]));
        assert_eq!(third.completed_bytes, 50);
        assert_eq!(third.remaining_bytes, 850);
        assert_eq!(
            frame.rounds.iter().map(|r| r.round_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            monitor
                .active_snapshots()
                .iter()
                .map(|r| r.round_id)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
    }

    #[test]
    fn multiple_devices_and_generations_are_isolated_and_old_rows_never_return() {
        let generation = 20;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 8, "device-B", t0, plan(1, 800, 0, &["eth0"])),
                    started(
                        generation,
                        2,
                        3,
                        "device-A",
                        t0,
                        plan(1, 300, 0, &["wlan0", "wlan1"]),
                    ),
                    progress(
                        generation,
                        3,
                        8,
                        "device-B",
                        t0 + Duration::from_millis(100),
                        sample(80, 1, 80),
                    ),
                    progress(
                        generation,
                        4,
                        3,
                        "device-A",
                        t0 + Duration::from_millis(100),
                        sample(30, 1, 30),
                    ),
                ],
            )),
            false,
        );
        let frame = monitor.frame();
        assert_eq!(
            frame.rounds.iter().map(|r| r.round_id).collect::<Vec<_>>(),
            vec![3, 8]
        );
        assert_eq!(monitor.snapshot(generation, 3).unwrap().device, "device-A");
        assert_eq!(monitor.snapshot(generation, 8).unwrap().device, "device-B");
        assert_eq!(
            monitor
                .snapshot(generation, 3)
                .unwrap()
                .sample
                .written_bytes,
            30
        );
        assert_eq!(
            monitor
                .snapshot(generation, 8)
                .unwrap()
                .sample
                .written_bytes,
            80
        );

        // Wrong device for an existing round is an integrity error, not attribution to another row.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    8,
                    "device-A",
                    t0 + Duration::from_millis(200),
                    sample(1, 1, 1),
                )],
            )),
            false,
        );
        assert_eq!(
            monitor
                .snapshot(generation, 8)
                .unwrap()
                .sample
                .written_bytes,
            80
        );
        assert!(monitor.snapshot(generation, 8).unwrap().loss_uncertain);
        assert!(monitor.snapshot(generation, 3).unwrap().loss_uncertain);

        // Stopping retires visible rounds neutrally; no old row is shown as active.
        let frame =
            monitor.apply_poll(&retiring(generation, LifecyclePhase::Stopping), None, false);
        assert_eq!(frame.generation, None);
        assert!(monitor.active_snapshots().is_empty());
        assert!(frame
            .rounds
            .iter()
            .all(|r| r.end == Some(SendProgressEnd::GenerationEnded)));
        assert_eq!(
            monitor
                .snapshot(generation, 3)
                .unwrap()
                .sample
                .written_bytes,
            30
        );
        let frozen = frame.clone();
        assert!(monitor.apply_poll(&stopped(), None, false).rounds == frozen.rounds);

        // Re-reporting the retired numeric generation never reattaches old rows.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    6,
                    3,
                    "device-A",
                    t0 + Duration::from_millis(300),
                    sample(50, 2, 50),
                )],
            )),
            false,
        );
        assert_eq!(frame.rounds, frozen.rounds);
        assert_eq!(frame.generation, None);
        assert!(monitor.active_snapshots().is_empty());

        // A strictly newer generation clears the old epoch entirely and restarts round ids.
        let newer = generation + 1;
        let frame = monitor.apply_poll(
            &running(newer),
            Some(batch(
                newer,
                false,
                vec![started(
                    newer,
                    1,
                    3,
                    "device-A",
                    t0 + Duration::from_secs(1),
                    plan(1, 100, 0, &["new"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(newer));
        assert_eq!(frame.rounds.len(), 1);
        assert_eq!(frame.rounds[0].generation, newer);
        assert_eq!(frame.rounds[0].plan.channels, vec!["new".to_owned()]);
        assert_eq!(frame.rounds[0].sample.written_bytes, 0);
        assert!(monitor.snapshot(generation, 3).is_none());

        // Regressed/older generation snapshots and batches are ignored completely.
        let before = monitor.frame();
        let regressed = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                true,
                vec![progress(
                    generation,
                    2,
                    8,
                    "device-B",
                    t0 + Duration::from_secs(2),
                    sample(900, 9, 900),
                )],
            )),
            false,
        );
        assert_eq!(
            regressed,
            SendProgressFrame {
                generation: None,
                rounds: before.rounds.clone(),
            }
        );
        assert!(!monitor.snapshot(newer, 3).unwrap().loss_uncertain);

        monitor.reset();
        assert_eq!(monitor.frame(), SendProgressFrame::default());
    }

    #[test]
    fn paused_freezes_speed_keeps_real_inflight_bytes_and_resume_rebaselines_without_spike() {
        let generation = 31;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 4, "phone", t0, plan(1, 10_000, 0, &["wlan"])),
                    progress(
                        generation,
                        2,
                        4,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample(100, 1, 100),
                    ),
                    progress(
                        generation,
                        3,
                        4,
                        "phone",
                        t0 + Duration::from_millis(300),
                        sample(400, 4, 400),
                    ),
                ],
            )),
            false,
        );
        assert!(
            (monitor.snapshot(generation, 4).unwrap().speed_bytes_per_sec - 1_500.0).abs() < 1e-6
        );

        // Pause with no event freezes the last measured rate.
        let frozen = monitor.apply_poll(&running(generation), None, true);
        assert!(frozen.rounds[0].paused);
        assert_eq!(frozen.rounds[0].speed_bytes_per_sec, 1_500.0);

        // An in-flight block is still real cumulative progress; totals update but speed does not.
        let paused_progress = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    4,
                    "phone",
                    t0 + Duration::from_millis(500),
                    sample(500, 5, 500),
                )],
            )),
            true,
        );
        let row = &paused_progress.rounds[0];
        assert_eq!(row.sample.written_bytes, 500);
        assert_eq!(row.speed_bytes_per_sec, 1_500.0);
        assert!(row.paused);
        assert_eq!(row.completed_bytes, 500);

        // Resume resets speed/baseline. The first later sample only re-baselines even after a long pause.
        let resumed = monitor.apply_poll(&running(generation), None, false);
        assert!(!resumed.rounds[0].paused);
        assert_eq!(resumed.rounds[0].speed_bytes_per_sec, 0.0);
        let first_after = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    4,
                    "phone",
                    t0 + Duration::from_millis(10_000),
                    sample(500, 5, 500),
                )],
            )),
            false,
        );
        let row = &first_after.rounds[0];
        assert_eq!(row.sample.written_bytes, 500);
        assert_eq!(row.speed_bytes_per_sec, 0.0);

        // 100 B over the real 200 ms after resume = 500 B/s; paused 9.5s never enters the denominator.
        let measured = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    6,
                    4,
                    "phone",
                    t0 + Duration::from_millis(10_200),
                    sample(600, 6, 600),
                )],
            )),
            false,
        );
        let row = &measured.rounds[0];
        assert_eq!(row.sample.written_bytes, 600);
        assert!((row.speed_bytes_per_sec - 500.0).abs() < 1e-6);
        assert!(row.speed_bytes_per_sec < 1_000.0, "no pause-duration spike");
        assert_eq!(row.completed_bytes, 600);
    }

    #[test]
    fn raw_written_full_or_excess_is_only_progress_and_stopped_stays_neutral() {
        let generation = 32;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        5,
                        "phone",
                        t0,
                        plan(2, 1_000, 300, &["wlan"]),
                    ),
                    progress(
                        generation,
                        2,
                        5,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample(600, 1, 600),
                    ),
                ],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.sample.written_bytes, 600);
        assert_eq!(row.completed_bytes, 900);
        assert_eq!(row.remaining_bytes, 100);
        assert!(row.is_active());

        // Raw written reaches the whole plan even though 300 bytes were resume baseline.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    5,
                    "phone",
                    t0 + Duration::from_millis(300),
                    sample(1_000, 2, 1_000),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.sample.written_bytes, 1_000);
        assert_eq!(
            row.completed_bytes, 1_000,
            "display credit is capped at plan"
        );
        assert_eq!(row.remaining_bytes, 0);
        assert!(row.is_active(), "raw full is not a terminal outcome");
        assert!(row.end.is_none());

        // Excess raw bytes are not clamped in the raw sample, but display credit stays capped.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    5,
                    "phone",
                    t0 + Duration::from_millis(500),
                    sample(1_500, 3, 1_500),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.sample.written_bytes, 1_500);
        assert_eq!(row.completed_bytes, 1_000);
        assert!(row.is_active());

        // Stopped is telemetry end only: neutral marker, no success/failure verdict.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![stopped_event(
                    generation,
                    5,
                    5,
                    "phone",
                    t0 + Duration::from_millis(600),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.end, Some(SendProgressEnd::TelemetryStopped));
        assert!(!row.is_active());
        assert_eq!(row.speed_bytes_per_sec, 0.0);
        assert_eq!(row.completed_bytes, 1_000);
        assert!(monitor.active_snapshots().is_empty());
        assert_eq!(
            monitor.frame().rounds.len(),
            1,
            "neutral stopped row remains visible in frame"
        );
    }

    #[test]
    fn loss_is_conservative_real_samples_still_apply_and_clean_progress_recovers() {
        let generation = 40;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 1, "dev-a", t0, plan(1, 2_000, 0, &["lan"])),
                    started(generation, 2, 2, "dev-b", t0, plan(1, 3_000, 0, &["lan"])),
                    progress(
                        generation,
                        3,
                        1,
                        "dev-a",
                        t0 + Duration::from_millis(100),
                        sample(100, 1, 100),
                    ),
                ],
            )),
            false,
        );
        assert!(!monitor.snapshot(generation, 1).unwrap().loss_uncertain);
        assert!(!monitor.snapshot(generation, 2).unwrap().loss_uncertain);

        // Lossy batch may omit events (sequence jumps), yet its cumulative sample is real.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                true,
                vec![progress(
                    generation,
                    9,
                    1,
                    "dev-a",
                    t0 + Duration::from_millis(400),
                    sample(700, 7, 700),
                )],
            )),
            false,
        );
        let a = monitor.snapshot(generation, 1).unwrap();
        assert!(a.loss_uncertain);
        assert_eq!(a.sample.written_bytes, 700);
        assert!(a.is_active());
        assert!(monitor.snapshot(generation, 2).unwrap().loss_uncertain);
        assert_eq!(frame.rounds.len(), 2);

        // Next clean cumulative Progress for A is the recovery confirmation; it also absorbs
        // the sequence gap left by the reported loss. B remains uncertain until its own clean sample.
        let clean_after_loss = batch(
            generation,
            false,
            vec![progress(
                generation,
                12,
                1,
                "dev-a",
                t0 + Duration::from_millis(800),
                sample(1_100, 11, 1_100),
            )],
        );
        let _ = monitor.apply_poll(&running(generation), Some(clean_after_loss), false);
        let a = monitor.snapshot(generation, 1).unwrap();
        assert!(!a.loss_uncertain);
        assert_eq!(a.sample.written_bytes, 1_100);
        assert!(monitor.snapshot(generation, 2).unwrap().loss_uncertain);

        // Empty lossy batch still marks all active rounds uncertain and does not move the cursor.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(generation, true, vec![])),
            false,
        );
        assert!(monitor.snapshot(generation, 1).unwrap().loss_uncertain);
        assert!(monitor.snapshot(generation, 2).unwrap().loss_uncertain);
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    progress(
                        generation,
                        13,
                        1,
                        "dev-a",
                        t0 + Duration::from_millis(900),
                        sample(1_200, 12, 1_200),
                    ),
                    stopped_event(generation, 14, 1, "dev-a", t0 + Duration::from_millis(950)),
                ],
            )),
            false,
        );
        let a = monitor.snapshot(generation, 1).unwrap();
        assert!(!a.loss_uncertain);
        assert_eq!(a.end, Some(SendProgressEnd::TelemetryStopped));
        assert!(monitor.snapshot(generation, 2).unwrap().loss_uncertain);
    }

    #[test]
    fn lossy_unknown_round_is_ignored_and_lost_stopped_is_closed_only_by_neutral_retire() {
        let generation = 41;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    5,
                    "dev",
                    t0,
                    plan(1, 500, 0, &["lan"]),
                )],
            )),
            false,
        );
        // Round 99's Started was omitted by loss: its real Progress/Stopped must not create a ghost row.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                true,
                vec![
                    progress(
                        generation,
                        8,
                        99,
                        "dev",
                        t0 + Duration::from_millis(100),
                        sample(250, 1, 250),
                    ),
                    stopped_event(generation, 9, 99, "dev", t0 + Duration::from_millis(150)),
                ],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 1);
        assert!(monitor.snapshot(generation, 99).is_none());
        let row = monitor.snapshot(generation, 5).unwrap();
        assert!(row.loss_uncertain);
        assert_eq!(row.sample.written_bytes, 0);
        assert!(row.is_active());

        // Lost Stopped cannot be inferred: explicit exact-identity retire ends it neutrally.
        assert!(!monitor.retire_round(generation, 5, "wrong-device"));
        assert!(!monitor.retire_round(generation + 1, 5, "dev"));
        assert!(monitor.retire_round(generation, 5, "dev"));
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.end, Some(SendProgressEnd::RetiredByCaller));
        assert!(
            row.loss_uncertain,
            "retire is neutral and does not claim completeness"
        );
        assert!(monitor.active_snapshots().is_empty());
        assert_eq!(monitor.retire_all(), 0);
        assert!(!monitor.retire_round(generation, 5, "dev"));

        // A late Progress cannot reopen a retired row. The next contiguous clean event is accepted.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    10,
                    5,
                    "dev",
                    t0 + Duration::from_millis(200),
                    sample(300, 1, 300),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(row.sample.written_bytes, 0);
        assert_eq!(row.end, Some(SendProgressEnd::RetiredByCaller));
        assert!(!monitor.retire_round(generation, 5, "dev"));
    }

    #[test]
    fn retiring_one_round_by_terminal_identity_keeps_concurrent_round_progress_live() {
        let generation = 51;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 5, "dev-A", t0, plan(1, 1_000, 0, &["lan"])),
                    started(generation, 2, 6, "dev-B", t0, plan(1, 1_000, 0, &["lan"])),
                ],
            )),
            false,
        );
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    6,
                    "dev-B",
                    t0 + Duration::from_millis(100),
                    sample(300, 1, 300),
                )],
            )),
            false,
        );
        assert!(monitor.snapshot(generation, 5).unwrap().is_active());
        assert_eq!(
            monitor
                .snapshot(generation, 6)
                .unwrap()
                .sample
                .written_bytes,
            300
        );

        // Round 5's authority terminal retires only exact (gen, round, device).
        assert!(monitor.retire_round(generation, 5, "dev-A"));
        assert_eq!(
            monitor.snapshot(generation, 5).unwrap().end,
            Some(SendProgressEnd::RetiredByCaller)
        );
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 6);
        assert_eq!(live[0].device, "dev-B");
        assert!(live[0].end.is_none());

        // The other round still accepts real cumulative progress after A ended.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    6,
                    "dev-B",
                    t0 + Duration::from_millis(200),
                    sample(600, 2, 600),
                )],
            )),
            false,
        );
        let still = monitor.snapshot(generation, 6).unwrap();
        assert!(still.is_active());
        assert_eq!(still.end, None);
        assert_eq!(still.sample.written_bytes, 600);
        assert!((still.speed_bytes_per_sec - 3000.0).abs() < 1e-6);
        assert!(!monitor.retire_round(generation, 5, "dev-A"));
        assert!(!monitor.retire_round(generation, 6, "dev-A"));
        assert!(monitor.retire_round(generation, 6, "dev-B"));
        assert!(monitor.active_snapshots().is_empty());
    }

    #[test]
    fn authority_retire_on_unseen_round_neutralizes_late_started_and_keeps_clean_sequence() {
        let generation = 71;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(&running(generation), None, false);
        assert_eq!(frame.generation, Some(generation));
        assert!(frame.rounds.is_empty());

        // The authority terminal arrived before this monitor ever saw the
        // round's Started or any telemetry. No active row changes, so the
        // return stays false, but the exact identity is now tombstoned.
        assert!(!monitor.retire_round(generation, 5, "dev-A"));
        {
            let epoch = monitor
                .epoch
                .as_ref()
                .expect("running generation bound an epoch");
            assert_eq!(epoch.tombstones.len(), 1);
            assert!(epoch.is_tombstoned(5, "dev-A"));
        }
        assert!(monitor.active_snapshots().is_empty());

        // The real Started arrives late. It is ignored neutrally, never creates
        // a ghost row, and its real sequence is consumed.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    5,
                    "dev-A",
                    t0,
                    plan(1, 500, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert!(frame.rounds.is_empty());
        assert!(monitor.active_snapshots().is_empty());
        assert!(monitor.snapshot(generation, 5).is_none());
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 1);
            assert!(!epoch.sequence_exhausted);
            assert!(!epoch.gap_allowed);
        }

        // In the same clean batch, more late telemetry for the tombstoned round
        // is neutral while another real round is accepted and its later clean
        // Progress is contiguous instead of being rolled back as uncertain.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 2, 6, "dev-B", t0, plan(1, 1_000, 0, &["lan"])),
                    progress(
                        generation,
                        3,
                        6,
                        "dev-B",
                        t0 + Duration::from_millis(50),
                        sample(300, 1, 300),
                    ),
                    progress(
                        generation,
                        4,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(60),
                        sample(450, 3, 450),
                    ),
                    stopped_event(generation, 5, 5, "dev-A", t0 + Duration::from_millis(70)),
                    progress(
                        generation,
                        6,
                        6,
                        "dev-B",
                        t0 + Duration::from_millis(150),
                        sample(600, 2, 600),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![6]
        );
        assert!(monitor.snapshot(generation, 5).is_none());
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 6);
        assert_eq!(live[0].sample.written_bytes, 600);
        assert_eq!(live[0].sample.blocks_written, 2);
        assert!(!live[0].loss_uncertain);
        assert_eq!(live[0].end, None);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 6);
            assert!(!epoch.sequence_exhausted);
            assert!(!epoch.gap_allowed);
            assert_eq!(epoch.tombstones.len(), 1);
        }

        // The next clean cumulative Progress for the real round stays
        // contiguous after the consumed neutral sequences.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    7,
                    6,
                    "dev-B",
                    t0 + Duration::from_millis(250),
                    sample(900, 3, 900),
                )],
            )),
            false,
        );
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![6]
        );
        let row = monitor.snapshot(generation, 6).unwrap();
        assert!(row.is_active());
        assert_eq!(row.sample.written_bytes, 900);
        assert_eq!(row.sample.blocks_written, 3);
        assert!(!row.loss_uncertain);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 7);
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 6);
    }

    #[test]
    fn unseen_authority_tombstone_ignores_late_clean_progress_and_stopped_but_rejects_wrong_device()
    {
        let generation = 72;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 5, "dev-A", t0, plan(1, 1_000, 0, &["lan"])),
                    started(generation, 2, 6, "dev-B", t0, plan(1, 1_000, 0, &["lan"])),
                ],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 2);
        assert!(!monitor.retire_round(generation, 7, "dev-A"));

        // Late clean Progress and clean Stopped for the exact tombstone are
        // neutral, consume their sequences, and never reject or mark the real
        // rounds uncertain.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    progress(
                        generation,
                        3,
                        7,
                        "dev-A",
                        t0 + Duration::from_millis(50),
                        sample(500, 2, 500),
                    ),
                    stopped_event(generation, 4, 7, "dev-A", t0 + Duration::from_millis(60)),
                    progress(
                        generation,
                        5,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(100),
                        sample(100, 1, 100),
                    ),
                    progress(
                        generation,
                        6,
                        6,
                        "dev-B",
                        t0 + Duration::from_millis(100),
                        sample(200, 1, 200),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![5, 6]
        );
        let five = monitor.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 100);
        assert!(!five.loss_uncertain);
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 200);
        assert!(!six.loss_uncertain);
        assert!(monitor.snapshot(generation, 7).is_none());
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 6);
            assert!(!epoch.sequence_exhausted);
            assert!(!epoch.gap_allowed);
            assert!(epoch.is_tombstoned(7, "dev-A"));
        }
        // The next clean Progress is contiguous.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    7,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(200),
                    sample(300, 2, 300),
                )],
            )),
            false,
        );
        let five = monitor.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 300);
        assert!(!five.loss_uncertain);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 7);

        // Wrong device for a tombstoned round_id is still an integrity error:
        // it is never mistaken for the exact tombstoned identity or for a
        // lossy unknown round, and it marks surviving active rounds uncertain.
        let mut wrong = SendProgressMonitor::new();
        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    5,
                    "dev-A",
                    t0,
                    plan(1, 1_000, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert!(!wrong.retire_round(generation, 7, "dev-A"));

        let frame = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    2,
                    7,
                    "dev-INTRUDER",
                    t0 + Duration::from_millis(50),
                    sample(500, 2, 500),
                )],
            )),
            false,
        );
        assert!(frame.rounds.iter().all(|row| row.round_id == 5));
        assert!(wrong.snapshot(generation, 7).is_none());
        let five = wrong.snapshot(generation, 5).unwrap();
        assert_eq!(five.sample.written_bytes, 0, "rejected batch is atomic");
        assert!(five.loss_uncertain);
        assert!(five.is_active());
        {
            let epoch = wrong.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 2);
            assert_eq!(epoch.tombstones.len(), 1);
        }

        // A clean cumulative Progress recovers and clears uncertainty.
        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(100),
                    sample(50, 1, 50),
                )],
            )),
            false,
        );
        let five = wrong.snapshot(generation, 5).unwrap();
        assert_eq!(five.sample.written_bytes, 50);
        assert!(!five.loss_uncertain);

        // Wrong-device Stopped is likewise rejected and re-marks uncertainty.
        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![stopped_event(
                    generation,
                    4,
                    7,
                    "dev-INTRUDER",
                    t0 + Duration::from_millis(150),
                )],
            )),
            false,
        );
        let five = wrong.snapshot(generation, 5).unwrap();
        assert_eq!(five.sample.written_bytes, 50);
        assert!(five.loss_uncertain);
        assert!(five.is_active());
        assert!(wrong.snapshot(generation, 7).is_none());
        assert_eq!(wrong.epoch.as_ref().unwrap().last_sequence, 4);

        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(200),
                    sample(100, 2, 100),
                )],
            )),
            false,
        );
        let five = wrong.snapshot(generation, 5).unwrap();
        assert_eq!(five.sample.written_bytes, 100);
        assert!(!five.loss_uncertain);

        // A wrong-device Started naming the tombstoned round_id is also
        // rejected atomically instead of creating a second identity.
        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    6,
                    7,
                    "dev-INTRUDER",
                    t0 + Duration::from_millis(250),
                    plan(1, 1_000, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert!(wrong.snapshot(generation, 7).is_none());
        let five = wrong.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 100);
        assert!(five.loss_uncertain);
        {
            let epoch = wrong.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 6);
            assert_eq!(epoch.tombstones.len(), 1);
            assert!(epoch.is_tombstoned(7, "dev-A"));
        }
        // Recovery remains contiguous after every rejected batch.
        let _ = wrong.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    7,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(300),
                    sample(150, 3, 150),
                )],
            )),
            false,
        );
        let five = wrong.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 150);
        assert!(!five.loss_uncertain);
        assert_eq!(wrong.epoch.as_ref().unwrap().last_sequence, 7);
    }

    #[test]
    fn retiring_existing_active_round_neutralizes_late_duplicate_started_and_preserves_retired_snapshot(
    ) {
        let generation = 74;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 5, "dev-A", t0, plan(1, 1_000, 0, &["lan"])),
                    progress(
                        generation,
                        2,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(100),
                        sample(400, 2, 400),
                    ),
                    progress(
                        generation,
                        3,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(200),
                        sample(600, 3, 600),
                    ),
                    started(generation, 4, 6, "dev-B", t0, plan(1, 800, 0, &["lan"])),
                    progress(
                        generation,
                        5,
                        6,
                        "dev-B",
                        t0 + Duration::from_millis(100),
                        sample(300, 1, 300),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 2);
        let active_five = monitor.snapshot(generation, 5).unwrap();
        assert!(active_five.is_active());
        assert_eq!(active_five.sample.written_bytes, 600);
        assert_eq!(active_five.sample.blocks_written, 3);
        assert_eq!(active_five.completed_bytes, 600);
        assert_eq!(active_five.remaining_bytes, 400);
        assert!((active_five.speed_bytes_per_sec - 2000.0).abs() < 1e-6);
        let six_before = monitor.snapshot(generation, 6).unwrap();
        assert!(six_before.is_active());
        assert_eq!(six_before.sample.written_bytes, 300);

        // Authority terminal retires the existing active round and buries an
        // exact tombstone for it.
        assert!(monitor.retire_round(generation, 5, "dev-A"));
        let retired = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(retired.end, Some(SendProgressEnd::RetiredByCaller));
        assert_eq!(retired.sample.written_bytes, 600);
        assert_eq!(retired.sample.blocks_written, 3);
        assert_eq!(retired.sample.channels[0].written_bytes, 600);
        assert_eq!(
            retired.last_progress_at,
            Some(t0 + Duration::from_millis(200))
        );
        assert_eq!(retired.speed_bytes_per_sec, 0.0);
        assert_eq!(retired.completed_bytes, 600);
        assert_eq!(retired.remaining_bytes, 400);
        assert_eq!(retired.plan, plan(1, 1_000, 0, &["lan"]));
        assert!(!retired.is_active());
        assert!(monitor
            .active_snapshots()
            .iter()
            .all(|row| row.round_id == 6));

        // Late clean telemetry for the exact retired round: a duplicate Started
        // with a different plan would reset a new record, late Progress and a
        // late Stopped would alter a live one. All are ignored neutrally and
        // only consume their real sequences; the preserved retired snapshot is
        // unchanged and the other round keeps progressing.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        6,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(300),
                        plan(9, 9_999, 0, &["lan", "wifi", "usb"]),
                    ),
                    progress(
                        generation,
                        7,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(310),
                        sample(900, 9, 900),
                    ),
                    stopped_event(generation, 8, 5, "dev-A", t0 + Duration::from_millis(320)),
                    progress(
                        generation,
                        9,
                        6,
                        "dev-B",
                        t0 + Duration::from_millis(200),
                        sample(600, 2, 500),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![5, 6]
        );
        assert_eq!(monitor.snapshot(generation, 5).unwrap(), retired);
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.end, None);
        assert_eq!(six.sample.written_bytes, 600);
        assert_eq!(six.sample.blocks_written, 2);
        assert!(!six.loss_uncertain);
        assert!((six.speed_bytes_per_sec - 3000.0).abs() < 1e-6);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 9);
            assert!(!epoch.sequence_exhausted);
            assert!(!epoch.gap_allowed);
            assert_eq!(epoch.tombstones.len(), 1);
            assert!(epoch.is_tombstoned(5, "dev-A"));
        }

        // The next clean Progress on the other round is contiguous and the
        // retired row remains exactly as preserved.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    10,
                    6,
                    "dev-B",
                    t0 + Duration::from_millis(300),
                    sample(800, 3, 600),
                )],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 2);
        assert_eq!(monitor.snapshot(generation, 5).unwrap(), retired);
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 800);
        assert_eq!(six.sample.blocks_written, 3);
        assert!(!six.loss_uncertain);
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 6);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 10);
    }

    #[test]
    fn telemetry_stopped_is_not_an_authority_tombstone_and_existing_duplicate_started_still_rejects(
    ) {
        let generation = 75;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 5, "dev-A", t0, plan(1, 1_000, 0, &["lan"])),
                    progress(
                        generation,
                        2,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(50),
                        sample(200, 1, 200),
                    ),
                    stopped_event(generation, 3, 5, "dev-A", t0 + Duration::from_millis(100)),
                    started(generation, 4, 6, "dev-A", t0, plan(1, 500, 0, &["lan"])),
                    progress(
                        generation,
                        5,
                        6,
                        "dev-A",
                        t0 + Duration::from_millis(50),
                        sample(300, 1, 300),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![5, 6]
        );
        let five = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(five.end, Some(SendProgressEnd::TelemetryStopped));
        assert_eq!(five.sample.written_bytes, 200);
        assert!(!five.is_active());
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 300);
        assert!(!six.loss_uncertain);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert!(epoch.tombstones.is_empty());
            assert!(!epoch.is_tombstoned(5, "dev-A"));
            assert_eq!(epoch.last_sequence, 5);
        }

        // A new round with a different id after the telemetry Stopped is fine
        // (round 6 above). A same-id duplicate Started for the telemetry-stopped
        // record is still rejected as before: telemetry Stopped never buries a
        // tombstone.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    6,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(150),
                    plan(2, 2_000, 0, &["lan", "wifi"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        let five = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(five.end, Some(SendProgressEnd::TelemetryStopped));
        assert_eq!(five.sample.written_bytes, 200);
        assert_eq!(five.plan, plan(1, 1_000, 0, &["lan"]));
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 300, "rejected batch is atomic");
        assert!(
            six.loss_uncertain,
            "rejected clean batch marks active rows uncertain"
        );
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 6);
            assert!(epoch.tombstones.is_empty());
        }

        // Clean recovery. A duplicate Started for the still-active round also
        // follows the old reject path.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    7,
                    6,
                    "dev-A",
                    t0 + Duration::from_millis(100),
                    sample(600, 2, 600),
                )],
            )),
            false,
        );
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 600);
        assert!(!six.loss_uncertain);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 7);

        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    8,
                    6,
                    "dev-A",
                    t0 + Duration::from_millis(120),
                    plan(1, 500, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 2);
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 600);
        assert!(six.loss_uncertain);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 8);
            assert!(epoch.tombstones.is_empty());
        }

        // Only a real authority terminal buries a tombstone. It may arrive
        // after telemetry already ended the retained row: no active row
        // changes (false), the neutral TelemetryStopped marker is preserved,
        // and only now does a duplicate Started become neutral.
        assert!(!monitor.retire_round(generation, 5, "dev-A"));
        let five_after_terminal = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(
            five_after_terminal.end,
            Some(SendProgressEnd::TelemetryStopped)
        );
        assert_eq!(five_after_terminal.sample.written_bytes, 200);
        assert_eq!(five_after_terminal.plan, plan(1, 1_000, 0, &["lan"]));
        assert!(monitor.epoch.as_ref().unwrap().is_tombstoned(5, "dev-A"));

        // Recover round 6 first so its uncertainty is cleared.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    9,
                    6,
                    "dev-A",
                    t0 + Duration::from_millis(150),
                    sample(900, 3, 900),
                )],
            )),
            false,
        );
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 900);
        assert!(!six.loss_uncertain);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 9);

        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    10,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(200),
                    plan(7, 7_777, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 2);
        assert_eq!(
            monitor.snapshot(generation, 5).unwrap(),
            five_after_terminal
        );
        let six = monitor.snapshot(generation, 6).unwrap();
        assert!(six.is_active());
        assert_eq!(six.sample.written_bytes, 900);
        assert!(!six.loss_uncertain);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 10);
    }

    #[test]
    fn newer_generation_and_reset_clear_tombstones_without_harming_same_round_id_in_new_epoch() {
        let generation = 76;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(&running(generation), None, false);
        assert!(!monitor.retire_round(generation, 5, "dev-A"));
        assert!(monitor.epoch.as_ref().unwrap().is_tombstoned(5, "dev-A"));

        // Strictly newer generation installs a fresh epoch with no tombstones.
        let next = generation + 1;
        let frame = monitor.apply_poll(
            &running(next),
            Some(batch(
                next,
                false,
                vec![started(next, 1, 5, "dev-A", t0, plan(1, 200, 0, &["lan"]))],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(next));
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![5]
        );
        let fresh = monitor.snapshot(next, 5).unwrap();
        assert_eq!(fresh.generation, next);
        assert!(fresh.is_active());
        assert_eq!(fresh.sample.written_bytes, 0);
        assert!(!fresh.loss_uncertain);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.generation, next);
            assert!(epoch.tombstones.is_empty());
            assert_eq!(epoch.last_sequence, 1);
        }

        // Retire it for real in the new generation, then reset: reset forgets
        // telemetry, binding and tombstones, so even the same numeric
        // generation/round_id can bind again explicitly and start fresh.
        assert!(monitor.retire_round(next, 5, "dev-A"));
        assert_eq!(
            monitor.snapshot(next, 5).unwrap().end,
            Some(SendProgressEnd::RetiredByCaller)
        );
        assert!(monitor.epoch.as_ref().unwrap().is_tombstoned(5, "dev-A"));
        monitor.reset();
        assert!(monitor.epoch.is_none());
        let frame = monitor.frame();
        assert_eq!(frame.generation, None);
        assert!(frame.rounds.is_empty());
        assert!(monitor.active_snapshots().is_empty());

        let frame = monitor.apply_poll(
            &running(next),
            Some(batch(
                next,
                false,
                vec![started(next, 1, 5, "dev-A", t0, plan(1, 300, 0, &["lan"]))],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(next));
        let reborn = monitor.snapshot(next, 5).unwrap();
        assert!(reborn.is_active());
        assert_eq!(reborn.end, None);
        assert_eq!(reborn.sample.written_bytes, 0);
        assert!(!reborn.loss_uncertain);
        assert_eq!(reborn.plan, plan(1, 300, 0, &["lan"]));
        let epoch = monitor.epoch.as_ref().unwrap();
        assert!(epoch.tombstones.is_empty());
        assert_eq!(epoch.last_sequence, 1);
        assert_eq!(monitor.active_snapshots().len(), 1);
    }

    #[test]
    fn generation_ended_old_late_batches_never_revive_tombstoned_or_real_rounds() {
        let generation = 78;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    5,
                    "dev-A",
                    t0,
                    plan(1, 500, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert!(!monitor.retire_round(generation, 7, "dev-A"));
        assert!(monitor.retire_round(generation, 5, "dev-A"));
        assert_eq!(monitor.epoch.as_ref().unwrap().tombstones.len(), 2);

        // Lifecycle leaves Running: the authority-retired row keeps its original
        // neutral RetiredByCaller end (end_all never rewrites an ended row);
        // tombstones do not become rows.
        let frame =
            monitor.apply_poll(&retiring(generation, LifecyclePhase::Stopping), None, false);
        assert_eq!(frame.generation, None);
        let five = monitor.snapshot(generation, 5).unwrap();
        assert_eq!(five.end, Some(SendProgressEnd::RetiredByCaller));
        assert!(!five.is_active());
        assert!(monitor.snapshot(generation, 7).is_none());
        assert!(monitor.active_snapshots().is_empty());

        // Old late batches (even with Running re-observed for the retired
        // generation) are ignored entirely: no tombstoned ghost, no new real
        // round, no sequence or uncertainty change.
        let before = monitor.snapshot(generation, 5).unwrap();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 2, 7, "dev-A", t0, plan(1, 500, 0, &["lan"])),
                    started(generation, 3, 8, "dev-A", t0, plan(1, 500, 0, &["lan"])),
                    progress(
                        generation,
                        4,
                        5,
                        "dev-A",
                        t0 + Duration::from_millis(50),
                        sample(100, 1, 100),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.generation, None);
        assert!(monitor.snapshot(generation, 7).is_none());
        assert!(monitor.snapshot(generation, 8).is_none());
        assert_eq!(monitor.snapshot(generation, 5).unwrap(), before);
        assert!(monitor.active_snapshots().is_empty());
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert!(
                !epoch.tombstones.is_empty(),
                "ended epoch is retained but unreachable"
            );
            assert_eq!(epoch.last_sequence, 1);
            assert_eq!(epoch.rounds.len(), 1);
        }

        // A strictly newer generation binds a fresh epoch, accepts the same
        // round_id that was tombstoned in the old generation, and old rows are
        // gone for good.
        let next = generation + 1;
        let frame = monitor.apply_poll(
            &running(next),
            Some(batch(
                next,
                false,
                vec![started(next, 1, 7, "dev-A", t0, plan(1, 500, 0, &["lan"]))],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(next));
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![7]
        );
        let row = monitor.snapshot(next, 7).unwrap();
        assert!(row.is_active());
        assert_eq!(row.sample.written_bytes, 0);
        assert!(monitor.snapshot(generation, 5).is_none());
        let epoch = monitor.epoch.as_ref().unwrap();
        assert_eq!(epoch.generation, next);
        assert!(epoch.tombstones.is_empty());
        assert_eq!(epoch.rounds.len(), 1);
        assert_eq!(epoch.last_sequence, 1);
    }

    #[test]
    fn tombstoned_started_still_validates_channels_before_neutral_ignore() {
        let generation = 80;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    5,
                    "dev-A",
                    t0,
                    plan(1, 500, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert!(!monitor.retire_round(generation, 7, "dev-A"));

        // 257 channels exceeds the real u8 channel-index bound. Structural
        // validation runs before the exact tombstone is considered, so this
        // malformed Started is still rejected atomically and marks the live
        // round uncertain.
        let too_many_channels: Vec<String> = (0..=u8::MAX as usize + 1)
            .map(|index| format!("chan-{index}"))
            .collect();
        assert_eq!(too_many_channels.len(), u8::MAX as usize + 2);
        let malformed = RoundPlan {
            planned_files: 1,
            planned_bytes: 500,
            resumed_bytes: 0,
            channels: too_many_channels,
            source_paths: Vec::new(),
        };
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(generation, 2, 7, "dev-A", t0, malformed)],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert!(frame.rounds.iter().all(|row| row.round_id == 5));
        assert!(monitor.snapshot(generation, 7).is_none());
        let five = monitor.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 0);
        assert!(five.loss_uncertain);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 2);
            assert_eq!(epoch.tombstones.len(), 1);
            assert!(epoch.is_tombstoned(7, "dev-A"));
        }

        // Clean recovery is contiguous and clears uncertainty.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    5,
                    "dev-A",
                    t0 + Duration::from_millis(100),
                    sample(50, 1, 50),
                )],
            )),
            false,
        );
        let five = monitor.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert_eq!(five.sample.written_bytes, 50);
        assert!(!five.loss_uncertain);

        // Exactly 256 channels (the largest representable channel index set)
        // passes structural validation and is then neutralized by the
        // tombstone without creating a row.
        let max_channels: Vec<String> = (0..=u8::MAX as usize)
            .map(|index| format!("chan-{index}"))
            .collect();
        assert_eq!(max_channels.len(), u8::MAX as usize + 1);
        let boundary_plan = RoundPlan {
            planned_files: 1,
            planned_bytes: 500,
            resumed_bytes: 0,
            channels: max_channels,
            source_paths: Vec::new(),
        };
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(generation, 4, 7, "dev-A", t0, boundary_plan)],
            )),
            false,
        );
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![5]
        );
        assert!(monitor.snapshot(generation, 7).is_none());
        let five = monitor.snapshot(generation, 5).unwrap();
        assert!(five.is_active());
        assert!(!five.loss_uncertain);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 4);
            assert_eq!(epoch.tombstones.len(), 1);
        }
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 5);
    }

    #[test]
    fn tombstone_capacity_is_bounded_idempotent_fifo_and_overflow_is_documented() {
        let generation = 81;
        let t0 = Instant::now();
        let capacity = SEND_PROGRESS_TOMBSTONE_CAPACITY;
        assert!(capacity > 0);
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(&running(generation), None, false);

        // Fill the epoch to its documented bound with distinct unseen exact
        // authority terminals; none creates a row or panics.
        for round_id in 1..=capacity as u64 {
            assert!(!monitor.retire_round(generation, round_id, "dev"));
        }
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.tombstones.len(), capacity);
            assert!(epoch.is_tombstoned(1, "dev"));
            assert!(epoch.is_tombstoned(capacity as u64, "dev"));
            assert_eq!(epoch.tombstones.front().map(|t| t.round_id), Some(1));
            assert_eq!(
                epoch.tombstones.back().map(|t| t.round_id),
                Some(capacity as u64)
            );
        }
        assert!(monitor.frame().rounds.is_empty());
        assert!(monitor.active_snapshots().is_empty());

        // Re-burying an already remembered identity is idempotent: it neither
        // grows the set nor refreshes its oldest position.
        assert!(!monitor.retire_round(generation, 1, "dev"));
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.tombstones.len(), capacity);
            assert_eq!(epoch.tombstones.front().map(|t| t.round_id), Some(1));
            assert_eq!(
                epoch.tombstones.back().map(|t| t.round_id),
                Some(capacity as u64)
            );
        }

        // A new distinct identity at capacity is admitted newest-first by
        // evicting exactly the oldest tombstone. Memory stays bounded.
        let overflow = capacity as u64 + 1;
        assert!(!monitor.retire_round(generation, overflow, "dev"));
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.tombstones.len(), capacity);
            assert!(!epoch.is_tombstoned(1, "dev"));
            assert!(epoch.is_tombstoned(2, "dev"));
            assert!(epoch.is_tombstoned(overflow, "dev"));
            assert_eq!(epoch.tombstones.front().map(|t| t.round_id), Some(2));
            assert_eq!(epoch.tombstones.back().map(|t| t.round_id), Some(overflow));
            assert!(epoch.rounds.is_empty());
        }
        assert!(monitor.frame().rounds.is_empty());

        // The retained newest tombstone is still fully effective: late clean
        // Started consumes sequence 1 neutrally and creates no row.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    overflow,
                    "dev",
                    t0,
                    plan(1, 100, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert!(frame.rounds.is_empty());
        assert!(monitor.active_snapshots().is_empty());
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.last_sequence, 1);
            assert_eq!(epoch.tombstones.len(), capacity);
        }

        // Honest overflow residual: the evicted oldest unseen identity is no
        // longer remembered, so its late Started falls back to the pre-M4d
        // behavior and opens a real active row until later telemetry/retire.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    2,
                    1,
                    "dev",
                    t0 + Duration::from_millis(10),
                    plan(1, 100, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        let fallback = monitor.snapshot(generation, 1).unwrap();
        assert!(fallback.is_active());
        assert_eq!(fallback.sample.written_bytes, 0);
        assert!(!fallback.loss_uncertain);
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 1);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 2);
        assert_eq!(monitor.epoch.as_ref().unwrap().tombstones.len(), capacity);
    }

    #[test]
    fn retire_all_buries_exact_tombstones_only_for_the_active_rounds_it_retires() {
        let generation = 82;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 1, "dev-A", t0, plan(1, 100, 0, &["lan"])),
                    started(generation, 2, 2, "dev-B", t0, plan(1, 200, 0, &["lan"])),
                    started(generation, 3, 3, "dev-C", t0, plan(1, 300, 0, &["lan"])),
                ],
            )),
            false,
        );
        let one_before = monitor.snapshot(generation, 1).unwrap();
        let two_before = monitor.snapshot(generation, 2).unwrap();
        let three_before = monitor.snapshot(generation, 3).unwrap();
        assert_eq!(monitor.retire_all(), 3);
        assert_eq!(monitor.retire_all(), 0);
        {
            let epoch = monitor.epoch.as_ref().unwrap();
            assert_eq!(epoch.tombstones.len(), 3);
            assert!(epoch.is_tombstoned(1, "dev-A"));
            assert!(epoch.is_tombstoned(2, "dev-B"));
            assert!(epoch.is_tombstoned(3, "dev-C"));
            assert!(!epoch.is_tombstoned(1, "dev-B"));
        }
        for (round_id, before) in [(1, one_before), (2, two_before), (3, three_before)] {
            let ended = monitor.snapshot(generation, round_id).unwrap();
            assert_eq!(ended.end, Some(SendProgressEnd::RetiredByCaller));
            assert_eq!(ended.sample, before.sample);
            assert_eq!(ended.plan, before.plan);
            assert!(!ended.is_active());
        }
        assert!(monitor.active_snapshots().is_empty());

        // Late duplicate Started for a round retired by retire_all is neutral
        // and cannot reset its preserved retired snapshot.
        let one_retired = monitor.snapshot(generation, 1).unwrap();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    4,
                    1,
                    "dev-A",
                    t0 + Duration::from_millis(10),
                    plan(9, 999, 0, &["lan", "wifi"]),
                )],
            )),
            false,
        );
        assert_eq!(frame.rounds.len(), 3);
        assert_eq!(monitor.snapshot(generation, 1).unwrap(), one_retired);
        assert!(monitor.active_snapshots().is_empty());
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 4);

        // A genuinely new round_id is still accepted normally afterwards.
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    5,
                    4,
                    "dev-A",
                    t0 + Duration::from_millis(20),
                    plan(1, 400, 0, &["lan"]),
                )],
            )),
            false,
        );
        assert_eq!(
            frame
                .rounds
                .iter()
                .map(|row| row.round_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        let live = monitor.active_snapshots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].round_id, 4);
        assert_eq!(monitor.epoch.as_ref().unwrap().last_sequence, 5);
    }

    #[test]
    fn malformed_clean_events_reject_atomically_mark_uncertain_and_allow_clean_recovery() {
        let generation = 50;
        let t0 = Instant::now();
        let seed = |monitor: &mut SendProgressMonitor| {
            let _ = monitor.apply_poll(
                &running(generation),
                Some(batch(
                    generation,
                    false,
                    vec![
                        started(generation, 1, 1, "dev", t0, plan(1, 1_000, 0, &["lan"])),
                        progress(
                            generation,
                            2,
                            1,
                            "dev",
                            t0 + Duration::from_millis(100),
                            sample(200, 2, 200),
                        ),
                        progress(
                            generation,
                            3,
                            1,
                            "dev",
                            t0 + Duration::from_millis(200),
                            sample(400, 4, 400),
                        ),
                    ],
                )),
                false,
            );
        };

        // Valid prefix written=500 followed by a device mismatch must not leak partial update.
        let mut monitor = SendProgressMonitor::new();
        seed(&mut monitor);
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    progress(
                        generation,
                        4,
                        1,
                        "dev",
                        t0 + Duration::from_millis(300),
                        sample(500, 5, 500),
                    ),
                    progress(
                        generation,
                        5,
                        1,
                        "other-device",
                        t0 + Duration::from_millis(400),
                        sample(600, 6, 600),
                    ),
                ],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 1).unwrap();
        assert_eq!(
            row.sample.written_bytes, 400,
            "valid staged prefix rolled back atomically"
        );
        assert_eq!(row.sample.blocks_written, 4);
        assert!(row.loss_uncertain);
        // Cursor resynced past observed seq 5, so clean contiguous seq 6 recovers.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    6,
                    1,
                    "dev",
                    t0 + Duration::from_millis(500),
                    sample(600, 6, 600),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 1).unwrap();
        assert_eq!(row.sample.written_bytes, 600);
        assert!(!row.loss_uncertain);

        // Numeric rollback on a clean event is rejected, never clamped upward or split into a round.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    7,
                    1,
                    "dev",
                    t0 + Duration::from_millis(600),
                    sample(500, 7, 500),
                )],
            )),
            false,
        );
        let row = monitor.snapshot(generation, 1).unwrap();
        assert_eq!(row.sample.written_bytes, 600);
        assert_eq!(row.sample.blocks_written, 6);
        assert!(row.loss_uncertain);

        let cases: Vec<(Vec<Event>, u64)> = vec![
            (
                vec![event(
                    generation + 1,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    EventKind::Progress(sample(800, 8, 800)),
                )],
                4,
            ),
            (
                vec![progress(
                    generation,
                    0,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    sample(800, 8, 800),
                )],
                4,
            ),
            (
                vec![progress(
                    generation,
                    50,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    sample(800, 8, 800),
                )],
                51,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    0,
                    "dev",
                    t0 + Duration::from_millis(800),
                    sample(800, 8, 800),
                )],
                10,
            ),
            (
                vec![started(
                    generation,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    plan(1, 1, 0, &["lan"]),
                )],
                10,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    777,
                    "dev",
                    t0 + Duration::from_millis(800),
                    sample(800, 8, 800),
                )],
                10,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    sample(800, 8, 100),
                )],
                10,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    RoundSample {
                        written_bytes: 800,
                        blocks_written: 8,
                        channels: vec![ChannelWritten {
                            channel: 0,
                            written_bytes: 100,
                            blocks_written: 8,
                        }],
                        current_file: None,
                    },
                )],
                10,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(100),
                    sample(800, 8, 800),
                )],
                10,
            ),
            (
                vec![event(
                    generation,
                    9,
                    1,
                    "",
                    t0 + Duration::from_millis(800),
                    EventKind::Progress(sample(800, 8, 800)),
                )],
                10,
            ),
            (
                vec![progress(
                    generation,
                    9,
                    1,
                    "dev",
                    t0 + Duration::from_millis(800),
                    RoundSample {
                        written_bytes: 800,
                        blocks_written: 3,
                        channels: vec![ChannelWritten {
                            channel: 0,
                            written_bytes: 800,
                            blocks_written: 8,
                        }],
                        current_file: None,
                    },
                )],
                10,
            ),
        ];
        for (events, recovery_sequence) in cases {
            let mut fresh = SendProgressMonitor::new();
            seed(&mut fresh);
            let _ = fresh.apply_poll(
                &running(generation),
                Some(batch(generation, false, events)),
                false,
            );
            let row = fresh.snapshot(generation, 1).unwrap();
            assert_eq!(row.sample.written_bytes, 400);
            assert_eq!(row.sample.blocks_written, 4);
            assert!(row.loss_uncertain);
            let _ = fresh.apply_poll(
                &running(generation),
                Some(batch(
                    generation,
                    false,
                    vec![progress(
                        generation,
                        recovery_sequence,
                        1,
                        "dev",
                        t0 + Duration::from_millis(900),
                        sample(800, 8, 800),
                    )],
                )),
                false,
            );
            let row = fresh.snapshot(generation, 1).unwrap();
            assert_eq!(row.sample.written_bytes, 800);
            assert_eq!(row.sample.blocks_written, 8);
            assert!(!row.loss_uncertain);
        }
    }

    #[test]
    fn zero_plan_resume_only_directories_and_exhausted_sequence_are_boundary_neutral() {
        let generation = 60;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(generation, 1, 1, "dirs", t0, plan(0, 0, 0, &[])),
                    progress(
                        generation,
                        2,
                        1,
                        "dirs",
                        t0 + Duration::from_millis(10),
                        RoundSample {
                            written_bytes: 0,
                            blocks_written: 0,
                            channels: Vec::new(),
                            current_file: None,
                        },
                    ),
                    started(generation, 3, 2, "zero-byte", t0, plan(1, 0, 0, &["lan"])),
                    started(
                        generation,
                        4,
                        3,
                        "all-resume",
                        t0,
                        plan(2, 100, 100, &["lan"]),
                    ),
                    progress(
                        generation,
                        5,
                        2,
                        "zero-byte",
                        t0 + Duration::from_millis(10),
                        sample(0, 1, 0),
                    ),
                ],
            )),
            false,
        );
        let dirs = monitor.snapshot(generation, 1).unwrap();
        assert_eq!(dirs.plan.planned_files, 0);
        assert_eq!(dirs.plan.planned_bytes, 0);
        assert_eq!(dirs.sample.written_bytes, 0);
        assert_eq!(dirs.completed_bytes, 0);
        assert_eq!(dirs.remaining_bytes, 0);
        assert!(dirs.is_active());
        let zero = monitor.snapshot(generation, 2).unwrap();
        assert_eq!(zero.plan.planned_bytes, 0);
        assert_eq!(zero.sample.written_bytes, 0);
        assert_eq!(zero.completed_bytes, 0);
        assert!(zero.is_active());
        let resume = monitor.snapshot(generation, 3).unwrap();
        assert_eq!(resume.sample.written_bytes, 0);
        assert_eq!(resume.completed_bytes, 100);
        assert_eq!(resume.remaining_bytes, 0);
        assert!(
            resume.is_active(),
            "all bytes already on phone is not terminal"
        );
        assert_eq!(monitor.retire_all(), 3);
        assert_eq!(monitor.retire_all(), 0);
        assert!(monitor.active_snapshots().is_empty());

        // u64::MAX sequence is accepted once; exhaustion never wraps back to one.
        let mut exhausted = SendProgressMonitor::new();
        let _ = exhausted.apply_poll(&running(generation), None, false);
        exhausted
            .epoch
            .as_mut()
            .expect("running generation bound a fresh epoch")
            .last_sequence = u64::MAX - 2;
        let _ = exhausted.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        u64::MAX - 1,
                        1,
                        "edge",
                        t0,
                        plan(1, 10, 0, &["lan"]),
                    ),
                    started(
                        generation,
                        u64::MAX,
                        2,
                        "edge",
                        t0,
                        plan(1, 10, 0, &["lan"]),
                    ),
                ],
            )),
            false,
        );
        assert!(exhausted.snapshot(generation, 1).unwrap().is_active());
        assert!(exhausted.snapshot(generation, 2).unwrap().is_active());
        let _ = exhausted.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    1,
                    1,
                    "edge",
                    t0 + Duration::from_millis(1),
                    sample(5, 1, 5),
                )],
            )),
            false,
        );
        let row = exhausted.snapshot(generation, 1).unwrap();
        assert_eq!(row.sample.written_bytes, 0);
        assert!(row.loss_uncertain);
    }

    #[test]
    fn real_send_progress_channel_is_consumed_read_only_and_stopped_is_neutral() {
        use hfx_receiver::send_progress as core_progress;

        let generation = 77;
        let (publisher, mut subscription) = core_progress::channel(generation, 16);
        let guard = publisher
            .begin_round(
                5,
                "USB-REAL/exact key",
                plan(2, 1_000, 100, &["wlan0", "wlan1"]),
            )
            .expect("real channel accepts round");
        let reporter = guard.reporter();
        assert_eq!(reporter.round_id(), 5);
        assert_eq!(reporter.device(), "USB-REAL/exact key");
        reporter.record_written(0, "/phone/one.bin", 300, 200);
        reporter.record_written(1, "/phone/one.bin", 300, 100);
        drop(guard);
        // Late reporter after the primary guard is gone is ignored by core.
        reporter.record_written(0, "/phone/one.bin", 300, 999);

        let batch = subscription.drain();
        assert_eq!(batch.generation, generation);
        assert!(!batch.loss);
        assert_eq!(batch.events.len(), 4);
        assert!(matches!(&batch.events[0].kind, EventKind::Started(_)));
        assert!(matches!(&batch.events[1].kind, EventKind::Progress(_)));
        assert!(matches!(&batch.events[2].kind, EventKind::Progress(_)));
        assert_eq!(batch.events[3].kind, EventKind::Stopped);

        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(&running(generation), Some(batch), false);
        assert_eq!(frame.generation, Some(generation));
        assert_eq!(frame.rounds.len(), 1);
        let row = &frame.rounds[0];
        assert_eq!(row.generation, generation);
        assert_eq!(row.round_id, 5);
        assert_eq!(row.device, "USB-REAL/exact key");
        assert_eq!(row.plan.planned_files, 2);
        assert_eq!(row.plan.planned_bytes, 1_000);
        assert_eq!(row.plan.resumed_bytes, 100);
        assert_eq!(
            row.plan.channels,
            vec!["wlan0".to_owned(), "wlan1".to_owned()]
        );
        assert_eq!(row.sample.written_bytes, 300);
        assert_eq!(row.sample.blocks_written, 2);
        assert_eq!(row.sample.channels[0].written_bytes, 200);
        assert_eq!(row.sample.channels[1].written_bytes, 100);
        assert_eq!(row.completed_bytes, 400);
        assert_eq!(row.remaining_bytes, 600);
        assert!(row.speed_bytes_per_sec.is_finite());
        assert!(row.speed_bytes_per_sec >= 0.0);
        assert_eq!(row.end, Some(SendProgressEnd::TelemetryStopped));
        assert!(!row.is_active());
        assert!(!row.loss_uncertain);
        assert!(monitor.active_snapshots().is_empty());
        assert!(subscription.drain().events.is_empty());
    }

    // ---------------- read-only progress-window adapter tests ----------------

    #[test]
    fn channel_rates_measure_distinct_real_growth_ema_and_leave_missing_or_zero_neutral() {
        let generation = 70;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![started(
                    generation,
                    1,
                    21,
                    "phone",
                    t0,
                    plan(2, 100_000, 0, &["wlan0", "usb0", "eth0", "bt0"]),
                )],
            )),
            false,
        );
        // Started's derived all-zero sample is not a real Progress observation.
        assert_eq!(frame.rounds[0].sample.channels.len(), 4);
        assert!(frame.rounds[0].channel_rates().is_empty());
        assert_eq!(frame.rounds[0].channel_rate_for(0), None);

        // First real sample: only baselines. Channels 0, 1 and zero-growth 3
        // are present; channel 2 is missing from the real sample entirely.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    2,
                    21,
                    "phone",
                    t0 + Duration::from_millis(100),
                    sample_channels(1_200, 6, &[(0, 1_000, 5), (1, 200, 1), (3, 0, 0)]),
                )],
            )),
            false,
        );
        let baseline = monitor.snapshot(generation, 21).unwrap();
        assert_eq!(baseline.speed_bytes_per_sec, 0.0);
        assert_eq!(baseline.channel_rate_for(0), Some(0.0));
        assert_eq!(baseline.channel_rate_for(1), Some(0.0));
        assert_eq!(baseline.channel_rate_for(2), None);
        assert_eq!(baseline.channel_rate_for(3), Some(0.0));
        assert_eq!(baseline.channel_rates(), &[(0, 0.0), (1, 0.0), (3, 0.0)]);

        // 1.0 s later: ch0 +1000 B -> 1000 B/s; ch1 +200 B -> 200 B/s.
        // Overall total +1200 B -> 1200 B/s. First measured values are direct.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    3,
                    21,
                    "phone",
                    t0 + Duration::from_millis(1_100),
                    sample_channels(2_400, 12, &[(0, 2_000, 10), (1, 400, 2), (3, 0, 0)]),
                )],
            )),
            false,
        );
        let first = monitor.snapshot(generation, 21).unwrap();
        assert!((first.speed_bytes_per_sec - 1200.0).abs() < 1e-6);
        assert!((first.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        assert!((first.channel_rate_for(1).unwrap() - 200.0).abs() < 1e-6);
        assert_eq!(first.channel_rate_for(2), None);
        assert_eq!(first.channel_rate_for(3), Some(0.0));

        // Next 0.5 s: ch0 +3000 B -> instant 6000 B/s, EMA 0.6*1000 + 0.4*6000 = 3000.
        // ch1 +50 B -> instant 100 B/s, EMA 0.6*200 + 0.4*100 = 160.
        // Overall total +3050 B -> instant 6100, EMA 0.6*1200 + 0.4*6100 = 3160.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    21,
                    "phone",
                    t0 + Duration::from_millis(1_600),
                    sample_channels(5_450, 27, &[(0, 5_000, 25), (1, 450, 2), (3, 0, 0)]),
                )],
            )),
            false,
        );
        let smoothed = monitor.snapshot(generation, 21).unwrap();
        assert!((smoothed.speed_bytes_per_sec - 3160.0).abs() < 1e-6);
        assert!((smoothed.channel_rate_for(0).unwrap() - 3000.0).abs() < 1e-6);
        assert!((smoothed.channel_rate_for(1).unwrap() - 160.0).abs() < 1e-6);
        assert_eq!(smoothed.channel_rate_for(2), None);
        assert_eq!(smoothed.channel_rate_for(3), Some(0.0));
        assert_eq!(smoothed.channel_rates().len(), 3);
        assert_eq!(smoothed.sample.written_bytes, 5_450);
        assert_eq!(
            smoothed.sample.channels.len(),
            3,
            "missing channel not invented"
        );
        // Existing total/credit regressions stay untouched.
        assert_eq!(smoothed.completed_bytes, 5_450);
        assert_eq!(smoothed.remaining_bytes, 100_000 - 5_450);
        assert!(smoothed.is_active());

        // Adapter formats only real positive measured rates: 3000 B/s -> 3 KB/s,
        // 160 B/s -> 160 B/s. Missing eth0 and zero-growth bt0 stay neutral.
        let mapped = project_send_progress_snapshot(&smoothed, false);
        let op = &mapped.ops[0];
        assert_eq!(op.rows.len(), 4);
        assert_eq!(
            op.rows
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["wlan0", "usb0", "eth0", "bt0"]
        );
        assert_eq!(
            op.rows
                .iter()
                .map(|row| row.rate.as_str())
                .collect::<Vec<_>>(),
            vec!["3 KB/s", "160 B/s", "—", "—"]
        );
        assert_eq!(op.rows[0].amount, human_bytes(5_000));
        assert_eq!(op.rows[1].amount, human_bytes(450));
        assert_eq!(op.rows[2].amount, human_bytes(0));
        assert_eq!(op.rows[3].amount, human_bytes(0));
        assert_eq!(
            op.rows.iter().map(|row| row.percent).collect::<Vec<_>>(),
            vec![91, 8, 0, 0]
        );
    }

    #[test]
    fn short_interval_channel_growth_stays_in_original_baseline_until_measured() {
        let generation = 71;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        22,
                        "phone",
                        t0,
                        plan(1, 10_000, 0, &["wlan0", "usb0"]),
                    ),
                    // t+100ms: first real sample only baselines every channel.
                    progress(
                        generation,
                        2,
                        22,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample_channels(150, 6, &[(0, 100, 4), (1, 50, 2)]),
                    ),
                    // t+300ms: 200 ms later, ch0 +200 -> 1000 B/s, ch1 +40 -> 200 B/s.
                    progress(
                        generation,
                        3,
                        22,
                        "phone",
                        t0 + Duration::from_millis(300),
                        sample_channels(390, 12, &[(0, 300, 8), (1, 90, 4)]),
                    ),
                    // Same timestamp with real growth: totals update, rates freeze,
                    // and the original baseline is retained so growth is not lost.
                    progress(
                        generation,
                        4,
                        22,
                        "phone",
                        t0 + Duration::from_millis(300),
                        sample_channels(620, 20, &[(0, 500, 12), (1, 120, 8)]),
                    ),
                ],
            )),
            false,
        );
        let same_time = monitor.snapshot(generation, 22).unwrap();
        assert_eq!(same_time.sample.written_bytes, 620);
        assert_eq!(same_time.completed_bytes, 620);
        assert_eq!(same_time.remaining_bytes, 9_380);
        assert!((same_time.speed_bytes_per_sec - 1200.0).abs() < 1e-6);
        assert!((same_time.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        assert!((same_time.channel_rate_for(1).unwrap() - 200.0).abs() < 1e-6);

        // t+500ms: retained baselines are t300/390 bytes and ch0=300,ch1=90.
        // ch0 300 -> 800 delta 500 over 200 ms = 2500 B/s instant;
        // EMA = 0.6*1000 + 0.4*2500 = 1600.
        // ch1 90 -> 180 delta 90 over 200 ms = 450 B/s instant;
        // EMA = 0.6*200 + 0.4*450 = 300.
        // Overall 390 -> 980 delta 590 over 200 ms = 2950 B/s instant;
        // overall EMA = 0.6*1200 + 0.4*2950 = 1900. Nothing lost or double-counted.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    22,
                    "phone",
                    t0 + Duration::from_millis(500),
                    sample_channels(980, 30, &[(0, 800, 18), (1, 180, 12)]),
                )],
            )),
            false,
        );
        let after_zero_dt = monitor.snapshot(generation, 22).unwrap();
        assert_eq!(after_zero_dt.sample.written_bytes, 980);
        assert_eq!(after_zero_dt.completed_bytes, 980);
        assert_eq!(after_zero_dt.remaining_bytes, 9_020);
        assert!((after_zero_dt.speed_bytes_per_sec - 1900.0).abs() < 1e-6);
        assert!((after_zero_dt.channel_rate_for(0).unwrap() - 1600.0).abs() < 1e-6);
        assert!((after_zero_dt.channel_rate_for(1).unwrap() - 300.0).abs() < 1e-6);
    }

    #[test]
    fn paused_freezes_every_channel_rate_and_resume_rebaselines_without_inheritance_or_spike() {
        let generation = 72;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        6,
                        "phone",
                        t0,
                        plan(2, 100_000, 0, &["wlan0", "usb0"]),
                    ),
                    progress(
                        generation,
                        2,
                        6,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample_channels(1_200, 6, &[(0, 1_000, 5), (1, 200, 1)]),
                    ),
                    progress(
                        generation,
                        3,
                        6,
                        "phone",
                        t0 + Duration::from_millis(1_100),
                        sample_channels(2_400, 12, &[(0, 2_000, 10), (1, 400, 2)]),
                    ),
                ],
            )),
            false,
        );
        let measured = monitor.snapshot(generation, 6).unwrap();
        assert!((measured.speed_bytes_per_sec - 1200.0).abs() < 1e-6);
        assert!((measured.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        assert!((measured.channel_rate_for(1).unwrap() - 200.0).abs() < 1e-6);

        // Pause with no batch: every channel rate is frozen like overall speed.
        let frozen = monitor.apply_poll(&running(generation), None, true);
        assert!(frozen.rounds[0].paused);
        assert_eq!(frozen.rounds[0].speed_bytes_per_sec, 1200.0);
        assert_eq!(frozen.rounds[0].channel_rate_for(0), Some(1000.0));
        assert_eq!(frozen.rounds[0].channel_rate_for(1), Some(200.0));

        // Real in-flight growth arrives while paused: totals update, but no
        // channel rate changes even though time and cumulative bytes advanced.
        let paused_progress = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    4,
                    6,
                    "phone",
                    t0 + Duration::from_millis(2_100),
                    sample_channels(3_600, 18, &[(0, 3_000, 15), (1, 600, 3)]),
                )],
            )),
            true,
        );
        let paused_row = &paused_progress.rounds[0];
        assert!(paused_row.paused);
        assert_eq!(paused_row.sample.written_bytes, 3_600);
        assert_eq!(paused_row.completed_bytes, 3_600);
        assert_eq!(paused_row.remaining_bytes, 100_000 - 3_600);
        assert_eq!(paused_row.speed_bytes_per_sec, 1200.0);
        assert_eq!(paused_row.channel_rate_for(0), Some(1000.0));
        assert_eq!(paused_row.channel_rate_for(1), Some(200.0));

        // Resume resets overall and every channel rate/baseline to neutral.
        let resumed = monitor.apply_poll(&running(generation), None, false);
        let resumed_row = &resumed.rounds[0];
        assert!(!resumed_row.paused);
        assert_eq!(resumed_row.speed_bytes_per_sec, 0.0);
        assert_eq!(resumed_row.channel_rate_for(0), Some(0.0));
        assert_eq!(resumed_row.channel_rate_for(1), Some(0.0));

        // First later sample only re-establishes every channel baseline; the
        // 10 s pause is never charged to any denominator and old rates vanish.
        let first_after = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    6,
                    "phone",
                    t0 + Duration::from_millis(12_100),
                    sample_channels(3_600, 18, &[(0, 3_000, 15), (1, 600, 3)]),
                )],
            )),
            false,
        );
        let row = &first_after.rounds[0];
        assert_eq!(row.speed_bytes_per_sec, 0.0);
        assert_eq!(row.channel_rate_for(0), Some(0.0));
        assert_eq!(row.channel_rate_for(1), Some(0.0));

        // 300 ms of real post-resume growth: ch0 +600 -> 2000 B/s directly,
        // ch1 +180 -> 600 B/s directly, overall +780 -> 2600 B/s directly.
        // Inheriting old pause-era rates would give 1400/360/... instead.
        let warmed = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    6,
                    6,
                    "phone",
                    t0 + Duration::from_millis(12_400),
                    sample_channels(4_380, 22, &[(0, 3_600, 18), (1, 780, 4)]),
                )],
            )),
            false,
        );
        let row = &warmed.rounds[0];
        assert_eq!(row.sample.written_bytes, 4_380);
        assert_eq!(row.completed_bytes, 4_380);
        assert_eq!(row.remaining_bytes, 100_000 - 4_380);
        assert!((row.speed_bytes_per_sec - 2600.0).abs() < 1e-6);
        assert!((row.channel_rate_for(0).unwrap() - 2000.0).abs() < 1e-6);
        assert!((row.channel_rate_for(1).unwrap() - 600.0).abs() < 1e-6);
        assert!(
            row.channel_rate_for(0).unwrap() < 2500.0,
            "no pause-duration spike"
        );
        assert!(
            row.channel_rate_for(1).unwrap() < 1000.0,
            "no pause-duration spike"
        );
    }

    #[test]
    fn channel_rates_are_independent_per_round_and_new_round_never_inherits() {
        let generation = 73;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let frame = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        10,
                        "phone",
                        t0,
                        plan(2, 100_000, 0, &["wlan0", "usb0"]),
                    ),
                    // Round 10 baselines at t+100ms, then measures at t+1100ms:
                    // overall 1200 B/s, wlan0 1000 B/s, usb0 200 B/s.
                    progress(
                        generation,
                        2,
                        10,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample_channels(1_200, 6, &[(0, 1_000, 5), (1, 200, 1)]),
                    ),
                    progress(
                        generation,
                        3,
                        10,
                        "phone",
                        t0 + Duration::from_millis(1_100),
                        sample_channels(2_400, 12, &[(0, 2_000, 10), (1, 400, 2)]),
                    ),
                    // A second round on the same device starts with no rate state.
                    started(
                        generation,
                        4,
                        11,
                        "phone",
                        t0 + Duration::from_millis(1_100),
                        plan(2, 200_000, 0, &["wlan0", "usb0"]),
                    ),
                    // Round 11 first real sample only baselines its own channels.
                    progress(
                        generation,
                        5,
                        11,
                        "phone",
                        t0 + Duration::from_millis(1_200),
                        sample_channels(5_000, 25, &[(0, 4_000, 20), (1, 1_000, 5)]),
                    ),
                    // Interleaved round 10 over 1.0 s: total +900 -> 900 B/s instant,
                    // overall EMA 0.6*1200 + 0.4*900 = 1080; wlan0 +600 -> 600 B/s
                    // instant, EMA 0.6*1000 + 0.4*600 = 840; usb0 +300 -> 300 B/s
                    // instant, EMA 0.6*200 + 0.4*300 = 240.
                    progress(
                        generation,
                        6,
                        10,
                        "phone",
                        t0 + Duration::from_millis(2_100),
                        sample_channels(3_300, 27, &[(0, 2_600, 22), (1, 700, 5)]),
                    ),
                    // Round 11 over its own 0.5 s: total +550 -> 1100 B/s, wlan0
                    // +400 -> 800 B/s, usb0 +150 -> 300 B/s. All are first measured
                    // values, directly instantaneous and never inherited/EMA'd from
                    // round 10's 1080/840/240.
                    progress(
                        generation,
                        7,
                        11,
                        "phone",
                        t0 + Duration::from_millis(1_700),
                        sample_channels(5_550, 27, &[(0, 4_400, 22), (1, 1_150, 5)]),
                    ),
                ],
            )),
            false,
        );
        assert_eq!(frame.generation, Some(generation));
        assert_eq!(
            frame.rounds.iter().map(|r| r.round_id).collect::<Vec<_>>(),
            vec![10, 11]
        );
        let round_ten = monitor.snapshot(generation, 10).unwrap();
        assert_eq!(round_ten.sample.written_bytes, 3_300);
        assert_eq!(round_ten.completed_bytes, 3_300);
        assert_eq!(round_ten.remaining_bytes, 100_000 - 3_300);
        assert!((round_ten.speed_bytes_per_sec - 1080.0).abs() < 1e-6);
        assert!((round_ten.channel_rate_for(0).unwrap() - 840.0).abs() < 1e-6);
        assert!((round_ten.channel_rate_for(1).unwrap() - 240.0).abs() < 1e-6);
        let round_eleven = monitor.snapshot(generation, 11).unwrap();
        assert_eq!(round_eleven.sample.written_bytes, 5_550);
        assert_eq!(round_eleven.completed_bytes, 5_550);
        assert_eq!(round_eleven.remaining_bytes, 200_000 - 5_550);
        assert!((round_eleven.speed_bytes_per_sec - 1100.0).abs() < 1e-6);
        assert!((round_eleven.channel_rate_for(0).unwrap() - 800.0).abs() < 1e-6);
        assert!((round_eleven.channel_rate_for(1).unwrap() - 300.0).abs() < 1e-6);
        assert!(round_ten.is_active() && round_eleven.is_active());
    }

    #[test]
    fn new_generation_and_reset_channel_rates_start_fresh() {
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        // Generation 74 measured wlan0 at 15000 B/s overall and per channel.
        let _ = monitor.apply_poll(
            &running(74),
            Some(batch(
                74,
                false,
                vec![
                    started(74, 1, 20, "old", t0, plan(1, 100_000, 0, &["wlan0"])),
                    progress(
                        74,
                        2,
                        20,
                        "old",
                        t0 + Duration::from_millis(100),
                        sample_channels(9_000, 90, &[(0, 9_000, 90)]),
                    ),
                    progress(
                        74,
                        3,
                        20,
                        "old",
                        t0 + Duration::from_millis(300),
                        sample_channels(12_000, 120, &[(0, 12_000, 120)]),
                    ),
                ],
            )),
            false,
        );
        let old = monitor.snapshot(74, 20).unwrap();
        assert!((old.speed_bytes_per_sec - 15_000.0).abs() < 1e-6);
        assert!((old.channel_rate_for(0).unwrap() - 15_000.0).abs() < 1e-6);

        // A strictly newer live generation discards old rounds completely.
        let fresh = monitor.apply_poll(
            &running(75),
            Some(batch(
                75,
                false,
                vec![started(
                    75,
                    1,
                    1,
                    "new",
                    t0 + Duration::from_millis(500),
                    plan(1, 100_000, 0, &["cell0", "wlan0"]),
                )],
            )),
            false,
        );
        assert_eq!(fresh.generation, Some(75));
        assert_eq!(fresh.rounds.len(), 1);
        assert_eq!(fresh.rounds[0].round_id, 1);
        assert!(fresh.rounds[0].channel_rates().is_empty());
        assert_eq!(monitor.snapshot(74, 20), None);

        // Gen 75: first sample baselines, second (300 ms later) first-measures.
        let _ = monitor.apply_poll(
            &running(75),
            Some(batch(
                75,
                false,
                vec![
                    progress(
                        75,
                        2,
                        1,
                        "new",
                        t0 + Duration::from_millis(600),
                        sample_channels(6_000, 30, &[(0, 3_000, 20), (1, 3_000, 10)]),
                    ),
                    progress(
                        75,
                        3,
                        1,
                        "new",
                        t0 + Duration::from_millis(900),
                        sample_channels(6_900, 35, &[(0, 3_600, 24), (1, 3_300, 11)]),
                    ),
                ],
            )),
            false,
        );
        let measured = monitor.snapshot(75, 1).unwrap();
        assert!(
            (measured.speed_bytes_per_sec - 3000.0).abs() < 1e-6,
            "overall measured={} sample={:?} rates={:?}",
            measured.speed_bytes_per_sec,
            measured.sample,
            measured.channel_rates
        );
        assert!((measured.channel_rate_for(0).unwrap() - 2000.0).abs() < 1e-6);
        assert!((measured.channel_rate_for(1).unwrap() - 1000.0).abs() < 1e-6);

        // Explicit reset forgets everything; the same numeric generation may
        // bind again only after reset and starts from empty channel state.
        monitor.reset();
        let cleared = monitor.frame();
        assert_eq!(cleared.generation, None);
        assert!(cleared.rounds.is_empty());
        assert!(monitor.active_snapshots().is_empty());
        assert_eq!(monitor.snapshot(75, 1), None);
        let _ = monitor.apply_poll(
            &running(75),
            Some(batch(
                75,
                false,
                vec![
                    started(
                        75,
                        1,
                        1,
                        "new",
                        t0 + Duration::from_millis(2_000),
                        plan(1, 100_000, 0, &["cell0", "wlan0"]),
                    ),
                    // First post-reset sample only establishes fresh baselines.
                    progress(
                        75,
                        2,
                        1,
                        "new",
                        t0 + Duration::from_millis(2_100),
                        sample_channels(6_900, 35, &[(0, 3_600, 24), (1, 3_300, 11)]),
                    ),
                ],
            )),
            false,
        );
        let rebaselined = monitor.snapshot(75, 1).unwrap();
        assert_eq!(rebaselined.speed_bytes_per_sec, 0.0);
        assert_eq!(rebaselined.channel_rate_for(0), Some(0.0));
        assert_eq!(rebaselined.channel_rate_for(1), Some(0.0));
        // 0.5 s later: cell0 +500 -> 1000 B/s, wlan0 +750 -> 1500 B/s,
        // overall +1250 -> 2500 B/s. Each is the direct first measured rate;
        // pre-reset 3000/2000/1000 would smooth to 2800/1600/1200 if leaked.
        let _ = monitor.apply_poll(
            &running(75),
            Some(batch(
                75,
                false,
                vec![progress(
                    75,
                    3,
                    1,
                    "new",
                    t0 + Duration::from_millis(2_600),
                    sample_channels(8_150, 42, &[(0, 4_100, 28), (1, 4_050, 14)]),
                )],
            )),
            false,
        );
        let fresh_measured = monitor.snapshot(75, 1).unwrap();
        assert_eq!(fresh_measured.sample.written_bytes, 8_150);
        assert_eq!(fresh_measured.completed_bytes, 8_150);
        assert_eq!(fresh_measured.remaining_bytes, 100_000 - 8_150);
        assert!((fresh_measured.speed_bytes_per_sec - 2500.0).abs() < 1e-6);
        assert!((fresh_measured.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        assert!((fresh_measured.channel_rate_for(1).unwrap() - 1500.0).abs() < 1e-6);
    }

    #[test]
    fn stopped_retired_and_generation_ended_rounds_never_update_channel_rates_again() {
        let generation = 75;
        let t0 = Instant::now();
        let mut monitor = SendProgressMonitor::new();
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        1,
                        30,
                        "phone",
                        t0,
                        plan(2, 100_000, 0, &["wlan0", "usb0"]),
                    ),
                    progress(
                        generation,
                        2,
                        30,
                        "phone",
                        t0 + Duration::from_millis(100),
                        sample_channels(1_200, 6, &[(0, 1_000, 5), (1, 200, 1)]),
                    ),
                    progress(
                        generation,
                        3,
                        30,
                        "phone",
                        t0 + Duration::from_millis(1_100),
                        sample_channels(2_400, 12, &[(0, 2_000, 10), (1, 400, 2)]),
                    ),
                ],
            )),
            false,
        );
        let live = monitor.snapshot(generation, 30).unwrap();
        assert!((live.speed_bytes_per_sec - 1200.0).abs() < 1e-6);
        assert!((live.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        assert!((live.channel_rate_for(1).unwrap() - 200.0).abs() < 1e-6);

        // Real telemetry Stopped zeroes overall and every channel rate/baseline
        // exactly like the existing overall neutral-end behavior.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![stopped_event(
                    generation,
                    4,
                    30,
                    "phone",
                    t0 + Duration::from_millis(1_200),
                )],
            )),
            false,
        );
        let stopped = monitor.snapshot(generation, 30).unwrap();
        assert_eq!(stopped.end, Some(SendProgressEnd::TelemetryStopped));
        assert_eq!(stopped.speed_bytes_per_sec, 0.0);
        assert_eq!(stopped.channel_rate_for(0), Some(0.0));
        assert_eq!(stopped.channel_rate_for(1), Some(0.0));
        assert_eq!(stopped.sample.written_bytes, 2_400);

        // Late real-looking Progress after Stopped is consumed neutrally and
        // cannot update sample totals or revive any channel rate.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    5,
                    30,
                    "phone",
                    t0 + Duration::from_millis(1_500),
                    sample_channels(6_000, 30, &[(0, 5_000, 25), (1, 1_000, 5)]),
                )],
            )),
            false,
        );
        let still_stopped = monitor.snapshot(generation, 30).unwrap();
        assert_eq!(still_stopped.end, Some(SendProgressEnd::TelemetryStopped));
        assert_eq!(still_stopped.sample.written_bytes, 2_400);
        assert_eq!(still_stopped.speed_bytes_per_sec, 0.0);
        assert_eq!(still_stopped.channel_rate_for(0), Some(0.0));
        assert_eq!(still_stopped.channel_rate_for(1), Some(0.0));

        // A separate round 31 is measured at 2000 B/s, then retired neutrally.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        6,
                        31,
                        "phone",
                        t0 + Duration::from_millis(1_600),
                        plan(1, 100_000, 0, &["usb0"]),
                    ),
                    progress(
                        generation,
                        7,
                        31,
                        "phone",
                        t0 + Duration::from_millis(1_700),
                        sample_channels(1_000, 2, &[(0, 1_000, 2)]),
                    ),
                    progress(
                        generation,
                        8,
                        31,
                        "phone",
                        t0 + Duration::from_millis(2_700),
                        sample_channels(3_000, 6, &[(0, 3_000, 6)]),
                    ),
                ],
            )),
            false,
        );
        let before_retire = monitor.snapshot(generation, 31).unwrap();
        assert!((before_retire.speed_bytes_per_sec - 2000.0).abs() < 1e-6);
        assert!((before_retire.channel_rate_for(0).unwrap() - 2000.0).abs() < 1e-6);
        assert!(monitor.retire_round(generation, 31, "phone"));
        let retired = monitor.snapshot(generation, 31).unwrap();
        assert_eq!(retired.end, Some(SendProgressEnd::RetiredByCaller));
        assert_eq!(retired.speed_bytes_per_sec, 0.0);
        assert_eq!(retired.channel_rate_for(0), Some(0.0));
        assert_eq!(retired.sample.written_bytes, 3_000);
        // Late Progress after retirement (also tombstoned now) never updates.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    9,
                    31,
                    "phone",
                    t0 + Duration::from_millis(3_700),
                    sample_channels(9_000, 18, &[(0, 9_000, 18)]),
                )],
            )),
            false,
        );
        let after_late = monitor.snapshot(generation, 31).unwrap();
        assert_eq!(after_late.end, Some(SendProgressEnd::RetiredByCaller));
        assert_eq!(after_late.sample.written_bytes, 3_000);
        assert_eq!(after_late.channel_rate_for(0), Some(0.0));
        assert_eq!(after_late.speed_bytes_per_sec, 0.0);

        // Round 32 measures 1000 B/s, then lifecycle leaves Running.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![
                    started(
                        generation,
                        10,
                        32,
                        "phone",
                        t0 + Duration::from_millis(3_800),
                        plan(1, 100_000, 0, &["eth0"]),
                    ),
                    progress(
                        generation,
                        11,
                        32,
                        "phone",
                        t0 + Duration::from_millis(3_900),
                        sample_channels(500, 1, &[(0, 500, 1)]),
                    ),
                    progress(
                        generation,
                        12,
                        32,
                        "phone",
                        t0 + Duration::from_millis(4_900),
                        sample_channels(1_500, 3, &[(0, 1_500, 3)]),
                    ),
                ],
            )),
            false,
        );
        let ending_live = monitor.snapshot(generation, 32).unwrap();
        assert!((ending_live.channel_rate_for(0).unwrap() - 1000.0).abs() < 1e-6);
        let _ = monitor.apply_poll(&retiring(generation, LifecyclePhase::Stopping), None, false);
        let ended = monitor.snapshot(generation, 32).unwrap();
        assert_eq!(ended.end, Some(SendProgressEnd::GenerationEnded));
        assert_eq!(ended.speed_bytes_per_sec, 0.0);
        assert_eq!(ended.channel_rate_for(0), Some(0.0));
        // Re-reporting the retired generation and another real-looking late
        // sample cannot reattach this epoch or update rates.
        let _ = monitor.apply_poll(
            &running(generation),
            Some(batch(
                generation,
                false,
                vec![progress(
                    generation,
                    13,
                    32,
                    "phone",
                    t0 + Duration::from_millis(5_900),
                    sample_channels(2_500, 5, &[(0, 2_500, 5)]),
                )],
            )),
            false,
        );
        let still_ended = monitor.snapshot(generation, 32).unwrap();
        assert_eq!(still_ended.end, Some(SendProgressEnd::GenerationEnded));
        assert_eq!(still_ended.sample.written_bytes, 1_500);
        assert_eq!(still_ended.speed_bytes_per_sec, 0.0);
        assert_eq!(still_ended.channel_rate_for(0), Some(0.0));
        assert_eq!(monitor.active_snapshots().len(), 0);
        // Earlier neutral rows stay as they were, with no positive rates left.
        assert_eq!(
            monitor
                .snapshot(generation, 30)
                .unwrap()
                .channel_rate_for(0),
            Some(0.0)
        );
    }

    // ---------------- read-only progress-window adapter tests ----------------
    // ---------------- read-only progress-window adapter tests ----------------

    const ADAPTER_MIB: u64 = 1024 * 1024;
    const ADAPTER_SPEED: f64 = 2.0 * 1024.0 * 1024.0;

    fn adapter_fixture(generation: u64, round_id: u64) -> SendProgressSnapshot {
        SendProgressSnapshot {
            generation,
            round_id,
            device: "R5CT12345ABCDEFG/session-0001".to_owned(),
            plan: RoundPlan {
                planned_files: 4,
                planned_bytes: 10 * ADAPTER_MIB,
                resumed_bytes: 2 * ADAPTER_MIB,
                channels: vec!["wlan0".to_owned(), "usb0".to_owned()],
                source_paths: Vec::new(),
            },
            sample: RoundSample {
                written_bytes: 4 * ADAPTER_MIB,
                blocks_written: 400,
                channels: vec![
                    ChannelWritten {
                        channel: 0,
                        written_bytes: 3 * ADAPTER_MIB,
                        blocks_written: 300,
                    },
                    ChannelWritten {
                        channel: 1,
                        written_bytes: ADAPTER_MIB,
                        blocks_written: 100,
                    },
                ],
                current_file: Some(hfx_receiver::send_progress::FileWritten {
                    dest: "C:/下载/报告.bin".to_owned(),
                    done_bytes: ADAPTER_MIB,
                    total_bytes: 2 * ADAPTER_MIB,
                    done_blocks: 100,
                    total_blocks: 200,
                }),
            },
            last_progress_at: Some(Instant::now()),
            paused: false,
            loss_uncertain: false,
            end: None,
            speed_bytes_per_sec: ADAPTER_SPEED,
            channel_rates: vec![(0, 3.0 * 1024.0 * 1024.0), (1, 640.0 * 1024.0)],
            completed_bytes: 6 * ADAPTER_MIB,
            remaining_bytes: 4 * ADAPTER_MIB,
            // Synthetic adapter fixture has no measured curve history.
            curve: Vec::new(),
        }
    }

    #[test]
    fn adapter_maps_real_running_fields_credit_channels_and_local_written_warning() {
        let source = adapter_fixture(7, 3);
        let mapped = project_send_progress_snapshot(&source, false);
        assert_eq!(mapped.ops.len(), 1);
        assert_eq!(mapped.title_suffix, " · R5CT12345ABCDEFG/session-0001");
        assert_eq!(mapped.title(), "正在传输 · R5CT12345ABCDEFG/session-0001");
        assert!(mapped.sending_now, "send direction, never receive");
        assert!(!mapped.details);
        assert!(!mapped.cancelling);
        assert!(!mapped.failed);
        assert!(!mapped.done);
        assert!(!mapped.ended_by_cancel);
        assert!(!mapped.interrupted);
        assert!(!mapped.unconfirmed);
        assert_eq!(mapped.screen_h, 0);
        assert_eq!(mapped.summary_text, mapped.ops[0].detail_text);

        let op = &mapped.ops[0];
        assert_eq!(op.id, OperationId::new("send-progress:7:3"));
        assert_eq!(op.state, OpState::Running);
        assert_eq!(op.percent, 60);
        assert!((op.chart_fill - 0.6).abs() < 1e-6);
        assert_eq!(op.segments.len(), 1, "one honest overall bar segment");
        assert_eq!(op.segments[0].start, 0.0);
        assert_eq!(op.segments[0].span, 1.0);
        assert!((op.segments[0].filled - 0.6).abs() < 1e-6);
        assert!(!op.flow_on);
        assert_eq!(op.flow, 0.0);
        assert!(op.curve.is_empty(), "no fabricated chart samples");
        assert!(op.guide_y.is_finite());
        assert_eq!(op.fail_text, "");
        assert!(op
            .action_text
            .contains("正在发送到 R5CT12345ABCDEFG/session-0001"));
        assert!(op.action_text.contains("4 个文件"));
        assert_eq!(op.speed_text, "速度: 2.0 MB/s");
        assert_eq!(op.eta_text, "2 秒");
        assert_eq!(op.remain_text, "待发送 4.0 MB");
        assert_eq!(op.file_name, "报告.bin");
        assert!(op.detail_text.contains("本机已写出 4.0 MB ≠ 手机已落盘"));
        assert!(op.detail_text.contains("续传基线 2.0 MB"));
        assert!(op.detail_text.contains("速度: 2.0 MB/s"));
        assert!(op.detail_text.contains("剩余 2 秒"));
        for forbidden in ["已完成", "发送完成", "发送失败", "成功", "已发送"] {
            assert!(!op.detail_text.contains(forbidden));
        }

        assert_eq!(op.rows.len(), 2);
        assert_eq!(
            op.rows[0],
            ChannelRow {
                name: "wlan0".to_owned(),
                amount: "3.0 MB".to_owned(),
                rate: "3.0 MB/s".to_owned(),
                percent: 75
            }
        );
        assert_eq!(
            op.rows[1],
            ChannelRow {
                name: "usb0".to_owned(),
                amount: "1.0 MB".to_owned(),
                rate: "640 KB/s".to_owned(),
                percent: 25
            }
        );
        // Real smoothed rates are rendered per channel in plan order; the
        // fixture's zero overall placeholder path is covered separately and
        // must never make these real channel rates disappear.
        assert_eq!(
            source.channel_rates(),
            &[(0, 3.0 * 1024.0 * 1024.0), (1, 640.0 * 1024.0)],
        );
        // Details is only the local expand flag and never changes data/state.
        let expanded = project_send_progress_snapshot(&source, true);
        assert!(expanded.details);
        assert_eq!(expanded.ops[0].state, OpState::Running);
        assert_eq!(expanded.ops[0].percent, 60);
    }

    #[test]
    fn adapter_paused_freezes_speed_text_and_eta_while_real_no_speed_stays_placeholder() {
        let mut source = adapter_fixture(8, 1);
        let running = project_send_progress_snapshot(&source, false);
        let frozen_speed_text = running.ops[0].speed_text.clone();
        assert_eq!(frozen_speed_text, "速度: 2.0 MB/s");
        assert_eq!(running.ops[0].eta_text, "2 秒");
        assert_eq!(running.ops[0].state, OpState::Running);

        // Monitor freezes measured speed while paused; in-flight bytes may
        // still raise real written/completed totals. Adapter renders the same
        // speed text and fixed paused ETA wording, never a ticking estimate.
        source.paused = true;
        source.sample.written_bytes += ADAPTER_MIB / 2;
        source.sample.channels[0].written_bytes += ADAPTER_MIB / 2;
        source.sample.blocks_written += 10;
        source.completed_bytes += ADAPTER_MIB / 2;
        source.remaining_bytes -= ADAPTER_MIB / 2;
        let paused = project_send_progress_snapshot(&source, false);
        let op = &paused.ops[0];
        assert_eq!(op.state, OpState::Paused);
        assert_eq!(
            op.speed_text, frozen_speed_text,
            "paused speed text is frozen"
        );
        // Per-channel rates are equally frozen while paused; real in-flight
        // bytes only move amount/share, never the rendered rate text.
        assert_eq!(op.rows[0].rate, "3.0 MB/s");
        assert_eq!(op.rows[1].rate, "640 KB/s");
        assert_eq!(op.rows[0].amount, "3.5 MB");
        assert_eq!(op.rows[0].percent, 77);
        assert_eq!(op.rows[1].amount, "1.0 MB");
        assert_eq!(op.rows[1].percent, 22);
        assert_eq!(op.eta_text, "已暂停");
        assert!(op.detail_text.starts_with("已暂停 · "));
        assert!(op.detail_text.contains("本机已写出 4.5 MB ≠ 手机已落盘"));
        assert!(op.detail_text.contains("续传基线 2.0 MB"));
        assert!(op.detail_text.contains("速度: 2.0 MB/s"));
        assert!(!op.detail_text.contains("剩余"));
        assert_eq!(op.percent, 65, "real in-flight credit still reflected");
        assert!(paused.sending_now && !paused.done && !paused.failed);

        // Even when real remaining changes again while paused, ETA wording
        // stays the fixed frozen paused label.
        source.sample.written_bytes = 8 * ADAPTER_MIB;
        source.completed_bytes = 2 * ADAPTER_MIB + source.sample.written_bytes;
        source.remaining_bytes = 0;
        let paused_full = project_send_progress_snapshot(&source, false);
        assert_eq!(paused_full.ops[0].state, OpState::Paused);
        assert_eq!(paused_full.ops[0].eta_text, "已暂停");
        assert_eq!(paused_full.ops[0].speed_text, frozen_speed_text);
        assert!(paused_full.ops[0].detail_text.contains("等待手机确认"));
        assert!(paused_full.done == false && paused_full.failed == false);

        // Unknown/zero speed is not turned into fabricated numeric traffic.
        for bogus in [0.0_f64, -1.0, f64::NAN, f64::INFINITY] {
            let mut no_speed = adapter_fixture(8, 2);
            no_speed.speed_bytes_per_sec = bogus;
            let mapped = project_send_progress_snapshot(&no_speed, false);
            let op = &mapped.ops[0];
            assert_eq!(op.speed_text, "速度: —", "no measured speed for {bogus}");
            assert_eq!(op.eta_text, "—");
            assert_eq!(op.state, OpState::Running);
            assert!(!op.detail_text.contains("MB/s"));
            assert!(!op.detail_text.contains("KB/s"));
            assert!(!op.detail_text.contains("B/s"));
            assert!(op.detail_text.contains("速度: —"));
            assert_eq!(op.remain_text, "待发送 4.0 MB");
        }
    }

    #[test]
    fn adapter_channel_rows_render_real_rates_by_channel_id_and_keep_zero_or_missing_placeholder() {
        let mut source = adapter_fixture(8, 3);
        // Channel state order is irrelevant: mapping follows real channel ids
        // and plan order stays wlan0, usb0 with unchanged cumulative amounts.
        source.channel_rates = vec![(1, 2.5 * 1024.0 * 1024.0), (0, 1024.0 * 1024.0)];
        let mapped = project_send_progress_snapshot(&source, false);
        let rows = &mapped.ops[0].rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "wlan0");
        assert_eq!(rows[0].rate, "1.0 MB/s");
        assert_eq!(rows[0].amount, "3.0 MB");
        assert_eq!(rows[0].percent, 75);
        assert_eq!(rows[1].name, "usb0");
        assert_eq!(rows[1].rate, "2.5 MB/s");
        assert_eq!(rows[1].amount, "1.0 MB");
        assert_eq!(rows[1].percent, 25);

        // A missing channel entry is a neutral placeholder; the observed other
        // channel still shows its real rate and cumulative share.
        source.channel_rates = vec![(1, 15_360.0)];
        let partial = project_send_progress_snapshot(&source, false);
        let rows = &partial.ops[0].rows;
        assert_eq!(rows[0].rate, "—", "missing wlan0 rate is not invented");
        assert_eq!(rows[1].rate, "15 KB/s");
        assert_eq!(rows[0].amount, "3.0 MB");
        assert_eq!(rows[1].amount, "1.0 MB");
        assert_eq!((rows[0].percent, rows[1].percent), (75, 25));

        // No channel samples at all: every row stays placeholder, even when
        // real cumulative bytes (amount/percent) exist.
        source.channel_rates.clear();
        let none = project_send_progress_snapshot(&source, false);
        for row in &none.ops[0].rows {
            assert_eq!(row.rate, "—");
        }
        assert_eq!(none.ops[0].rows[0].amount, "3.0 MB");
        assert_eq!(none.ops[0].rows[1].amount, "1.0 MB");
        assert_eq!(none.ops[0].rows[0].percent, 75);
        assert_eq!(none.ops[0].rows[1].percent, 25);

        // Unknown channel ids never map onto a plan row, and zero/negative/
        // non-finite rates format as placeholder.
        for bogus in [0.0_f64, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            source.channel_rates = vec![(0, bogus), (1, bogus), (7, 9.0 * 1024.0 * 1024.0)];
            let mapped = project_send_progress_snapshot(&source, false);
            let rows = &mapped.ops[0].rows;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].rate, "—", "no fabricated rate for {bogus}");
            assert_eq!(rows[1].rate, "—", "no fabricated rate for {bogus}");
            assert_eq!((rows[0].percent, rows[1].percent), (75, 25));
        }

        // Channel rates stay real even when overall speed is not yet measured;
        // overall detail/ETA neutrality is unchanged by this feature.
        source.channel_rates = vec![(0, 1024.0 * 1024.0), (1, 0.0)];
        source.speed_bytes_per_sec = 0.0;
        let overall_unknown = project_send_progress_snapshot(&source, false);
        let op = &overall_unknown.ops[0];
        assert_eq!(op.rows[0].rate, "1.0 MB/s");
        assert_eq!(op.rows[1].rate, "—");
        assert_eq!(op.speed_text, "速度: —");
        assert_eq!(op.eta_text, "—");
        assert_eq!(op.remain_text, "待发送 4.0 MB");
        assert!(op.detail_text.contains("本机已写出 4.0 MB ≠ 手机已落盘"));
        assert!(op.detail_text.contains("续传基线 2.0 MB"));
        assert!(!overall_unknown.done && !overall_unknown.failed);
    }

    #[test]
    fn adapter_raw_full_or_overwritten_bytes_stay_live_waiting_for_phone_confirmation() {
        let mut source = adapter_fixture(9, 5);
        // Local writes exceed the raw planned bytes; resumed baseline stays
        // a separate credit and is never called this round's local writes.
        source.sample.written_bytes = 8 * ADAPTER_MIB + 123;
        source.completed_bytes = 10 * ADAPTER_MIB;
        source.remaining_bytes = 0;
        let mapped = project_send_progress_snapshot(&source, false);
        let op = &mapped.ops[0];
        assert_eq!(op.state, OpState::Running, "raw full is not terminal");
        assert_eq!(op.percent, 100);
        assert_eq!(op.eta_text, "等待手机确认");
        assert_eq!(op.remain_text, "等待手机确认");
        assert!(op.detail_text.contains("等待手机确认"));
        assert!(op.detail_text.contains("本机已写出 8.0 MB ≠ 手机已落盘"));
        assert!(op.detail_text.contains("续传基线 2.0 MB"));
        assert_eq!(op.fail_text, "");
        assert!(mapped.sending_now && !mapped.done && !mapped.failed);
        assert!(!mapped.ended_by_cancel && !mapped.interrupted && !mapped.unconfirmed);
        for forbidden in [
            "已完成",
            "发送完成",
            "成功",
            "已发送",
            "发送失败",
            "已取消",
            "已中断",
        ] {
            assert!(!mapped.title().contains(forbidden));
            assert!(!op.detail_text.contains(forbidden));
            assert!(!op.fail_text.contains(forbidden));
        }

        // Paused raw-full is still only live Paused; no terminal is invented.
        source.paused = true;
        let paused = project_send_progress_snapshot(&source, false);
        assert_eq!(paused.ops[0].state, OpState::Paused);
        assert_eq!(paused.ops[0].percent, 100);
        assert_eq!(paused.ops[0].eta_text, "已暂停");
        assert_eq!(paused.ops[0].remain_text, "等待手机确认");
        assert!(paused.ops[0].detail_text.contains("等待手机确认"));
        assert!(!paused.done && !paused.failed && paused.sending_now);

        // Neutral telemetry end markers never become terminal view states.
        for end in [
            SendProgressEnd::TelemetryStopped,
            SendProgressEnd::RetiredByCaller,
            SendProgressEnd::GenerationEnded,
        ] {
            let mut ended = adapter_fixture(9, 6);
            ended.end = Some(end);
            let shot = project_send_progress_snapshot(&ended, false);
            assert!(matches!(
                shot.ops[0].state,
                OpState::Running | OpState::Paused
            ));
            assert!(!shot.done && !shot.failed && !shot.ended_by_cancel);
            assert!(!shot.interrupted && !shot.unconfirmed && shot.sending_now);
        }
    }

    #[test]
    fn registry_opens_each_active_round_once_updates_in_place_and_closes_neutrally() {
        let active = vec![adapter_fixture(11, 1), adapter_fixture(11, 2)];
        let mut windows = SendProgressWindows::default();
        let opened = windows.reconcile(&active);
        let win_one = Window::named(("cpui-send-progress", 11u64, 1u64));
        let win_two = Window::named(("cpui-send-progress", 11u64, 2u64));
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        assert_eq!(
            opened,
            vec![
                SendProgressWindowChange::Open {
                    window: win_one,
                    height
                },
                SendProgressWindowChange::Open {
                    window: win_two,
                    height
                },
            ]
        );
        assert!(windows.has_live_panels());
        assert_eq!(windows.panels.len(), 2);
        assert!(windows.contains_window(win_one) && windows.contains_window(win_two));
        assert_ne!(win_one, win_two);
        assert_ne!(
            win_one,
            Window::named(("cpui-live-receive", "R5CT12345ABCDEFG/session-0001"))
        );

        // Same active rounds again: no duplicate open, no close, no focus action.
        assert!(windows.reconcile(&active).is_empty());
        assert_eq!(windows.panels.len(), 2);

        // Real cumulative progress updates same panel in place and preserves
        // the user's local details toggle.
        windows.panels.get_mut(&(11, 1)).unwrap().snapshot.details = true;
        let mut progressed = active.clone();
        progressed[0].sample.written_bytes = 5 * ADAPTER_MIB;
        progressed[0].sample.channels[0].written_bytes = 4 * ADAPTER_MIB;
        progressed[0].completed_bytes = 7 * ADAPTER_MIB;
        progressed[0].remaining_bytes = 3 * ADAPTER_MIB;
        assert!(windows.reconcile(&progressed).is_empty());
        let panel = windows.panels.get(&(11, 1)).unwrap();
        assert_eq!(panel.window, win_one);
        assert_eq!(panel.snapshot.ops[0].state, OpState::Running);
        assert_eq!(panel.snapshot.ops[0].percent, 70);
        assert!(
            panel.snapshot.details,
            "local expanded flag survives update"
        );
        assert!(panel.snapshot.ops[0]
            .detail_text
            .contains("本机已写出 5.0 MB"));
        assert_eq!(panel.snapshot.ops[0].eta_text, "2 秒");
        assert!(windows.reconcile(&progressed).is_empty());
    }

    #[test]
    fn registry_stopped_retired_generation_ended_only_close_without_terminal_state() {
        for end in [
            SendProgressEnd::TelemetryStopped,
            SendProgressEnd::RetiredByCaller,
            SendProgressEnd::GenerationEnded,
        ] {
            let active = vec![adapter_fixture(20, 7)];
            let mut windows = SendProgressWindows::default();
            let opened = windows.reconcile(&active);
            assert_eq!(opened.len(), 1);
            let win = Window::named(("cpui-send-progress", 20u64, 7u64));
            assert!(windows.contains_window(win));
            let mut ended = active.clone();
            ended[0].end = Some(end);
            let changes = windows.reconcile(&ended);
            assert_eq!(changes, vec![SendProgressWindowChange::Close(win)]);
            assert!(!windows.has_live_panels());
            assert!(!windows.contains_window(win));
            assert!(windows.reconcile(&ended).is_empty());
            assert!(windows.panels.is_empty());
        }
    }

    #[test]
    fn registry_dismiss_hides_only_that_round_and_new_round_or_generation_opens_again() {
        let gen7_round3 = adapter_fixture(7, 3);
        let mut windows = SendProgressWindows::default();
        let win_a = Window::named(("cpui-send-progress", 7u64, 3u64));
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&gen7_round3, false));
        assert_eq!(
            windows.reconcile(std::slice::from_ref(&gen7_round3)),
            vec![SendProgressWindowChange::Open {
                window: win_a,
                height
            }]
        );

        // Title-bar close hides only this local round view.
        assert!(windows.dismiss(win_a));
        assert!(!windows.dismiss(win_a), "second dismiss is inert");
        assert!(!windows.has_live_panels());
        assert!(windows
            .reconcile(std::slice::from_ref(&gen7_round3))
            .is_empty());
        assert!(
            !windows.contains_window(win_a),
            "dismissed round never reopens"
        );
        assert!(windows.dismissed.contains_key(&(7, 3)));

        // New round on the same generation opens a fresh independent window.
        let gen7_round4 = adapter_fixture(7, 4);
        let win_b = Window::named(("cpui-send-progress", 7u64, 4u64));
        let height_b =
            send_progress_visible_height(&project_send_progress_snapshot(&gen7_round4, false));
        let changes = windows.reconcile(&[gen7_round3, gen7_round4]);
        assert_eq!(
            changes,
            vec![SendProgressWindowChange::Open {
                window: win_b,
                height: height_b
            }]
        );
        assert_ne!(win_a, win_b);
        assert!(windows.contains_window(win_b));
        assert!(!windows.contains_window(win_a));
        assert_eq!(windows.panels.len(), 1);
        assert!(windows.dismiss(win_b));

        // New generation reusing the same round id also opens again; old
        // generation's dismissed record is pruned once it is no longer active.
        let gen8_round3 = adapter_fixture(8, 3);
        let win_c = Window::named(("cpui-send-progress", 8u64, 3u64));
        let height_c =
            send_progress_visible_height(&project_send_progress_snapshot(&gen8_round3, false));
        let changes = windows.reconcile(&[gen8_round3]);
        assert_eq!(
            changes,
            vec![SendProgressWindowChange::Open {
                window: win_c,
                height: height_c
            }]
        );
        assert_ne!(win_c, win_a);
        assert_ne!(win_c, win_b);
        assert!(windows.contains_window(win_c));
        assert!(windows.dismissed.is_empty());
        assert_eq!(windows.panels.len(), 1);
    }

    struct SendProgressRenderHarness {
        view: TransferView,
        snapshot: TransferSnapshot,
        theme: TransferTheme,
        action: Option<TransferAction>,
    }

    impl cpui::App for SendProgressRenderHarness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            self.action = self.view.show_with_controls(
                ui,
                &self.snapshot,
                &self.theme,
                TransferControls::ReadOnly,
            );
        }
    }

    fn render_send_progress_readonly(
        snapshot: TransferSnapshot,
    ) -> (SendProgressRenderHarness, String) {
        let height = send_progress_visible_height(&snapshot);
        let mut target = cpui::Offscreen::new(TRANSFER_WINDOW_WIDTH, height, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = SendProgressRenderHarness {
            view: TransferView::new(),
            snapshot,
            theme: TransferTheme::light(),
            action: None,
        };
        ctx.frame(&mut target, &mut app);
        let text = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                node.label()
                    .map(str::to_owned)
                    .or_else(|| node.value().map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n");
        (app, text)
    }

    #[test]
    fn offscreen_readonly_send_progress_renders_real_fields_and_never_offers_pause_or_cancel() {
        for (paused, expected_state) in [(false, OpState::Running), (true, OpState::Paused)] {
            let mut source = adapter_fixture(12, 6);
            source.paused = paused;
            let mapped = project_send_progress_snapshot(&source, false);
            let (app, text) = render_send_progress_readonly(mapped);
            assert_eq!(
                app.action, None,
                "ReadOnly yields no pause/cancel/close intent"
            );
            assert!(
                app.view.probes.pause.is_empty(),
                "pause chip must not be drawn"
            );
            assert!(
                app.view.probes.cancel.is_empty(),
                "cancel chip must not be drawn"
            );
            assert!(app.view.probes.close.is_empty());
            assert!(
                app.view.probes.details.is_some(),
                "local details toggle remains"
            );
            assert_eq!(app.snapshot.ops[0].state, expected_state);
            assert!(text.contains("正在发送到 R5CT12345ABCDEFG/session-0001"));
            assert!(text.contains("60%"));
            assert!(text.contains("本机已写出 4.0 MB ≠ 手机已落盘"));
            assert!(text.contains("续传基线 2.0 MB"));
            assert!(text.contains("详细信息"));
            for forbidden in ["暂停", "继续", "取消发送", "取消接收"] {
                assert!(
                    !text.lines().any(|line| line == forbidden),
                    "ReadOnly must not expose control label {forbidden}: {text}"
                );
            }
            if paused {
                assert!(text.contains("已暂停"));
                assert!(text.contains("速度: 2.0 MB/s"));
            } else {
                assert!(text.contains("速度: 2.0 MB/s"));
                assert!(text.contains("剩余 2 秒"));
            }
        }

        // Raw-full still renders as a live progress window waiting for phone
        // confirmation; no terminal success/failure language or Close control.
        let mut full = adapter_fixture(12, 7);
        full.completed_bytes = 10 * ADAPTER_MIB;
        full.remaining_bytes = 0;
        let mapped_full = project_send_progress_snapshot(&full, false);
        assert_eq!(mapped_full.ops[0].state, OpState::Running);
        let (app, text) = render_send_progress_readonly(mapped_full);
        assert_eq!(app.action, None);
        assert!(app.view.probes.pause.is_empty());
        assert!(app.view.probes.cancel.is_empty());
        assert!(app.view.probes.close.is_empty());
        assert!(text.contains("100%"));
        assert!(text.contains("等待手机确认"));
        for forbidden in ["已完成", "发送完成", "发送失败", "已发送"] {
            assert!(
                !text.contains(forbidden),
                "raw full must stay neutral: {text}"
            );
        }
    }

    // ---------------- M4b unique-send pause/resume guard tests ----------------

    fn test_pause_facts(generation: u64, paused: bool) -> SendingPauseFacts {
        SendingPauseFacts {
            lifecycle_running: true,
            lifecycle_generation: Some(generation),
            sending: true,
            receiving: false,
            cancelled: false,
            cancel_requested: false,
            paused,
        }
    }

    fn windows_with_active(active: &[SendProgressSnapshot]) -> SendProgressWindows {
        let mut windows = SendProgressWindows::default();
        let changes = windows.reconcile(active);
        assert_eq!(changes.len(), active.len());
        windows
    }

    /// Pure injected stand-in for PilotApp's controlled call site: increments
    /// the invocation counter and records desired_paused only after authorize.
    fn invoke_pure_pause(
        windows: &SendProgressWindows,
        intent: &SendProgressIntent,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
        calls: &mut usize,
        applied: &mut Vec<bool>,
    ) {
        if let Some(action) = windows.authorize_pause(intent, facts, active) {
            *calls += 1;
            applied.push(action.desired_paused());
        }
    }

    #[test]
    fn pause_guard_allows_only_unique_owned_send_and_handles_rawfull_paused_state() {
        let active = vec![adapter_fixture(11, 1)];
        let windows = windows_with_active(&active);
        let win = Window::named(("cpui-send-progress", 11u64, 1u64));
        let running = test_pause_facts(11, false);

        let intent = windows
            .pause_intent_for(win, &running, &active)
            .expect("unique live running send remaining>0 offers pause");
        assert_eq!(intent.window, win);
        assert_eq!(intent.generation, 11);
        assert_eq!(intent.round_id, 1);
        assert_eq!(intent.device, "R5CT12345ABCDEFG/session-0001");
        assert_eq!(intent.operation, OperationId::new("send-progress:11:1"));
        assert_eq!(intent.action, SendPauseAction::Pause);
        assert!(intent.action.desired_paused());
        assert_eq!(
            windows.authorize_pause(&intent, &running, &active),
            Some(SendPauseAction::Pause)
        );

        // Paused fact offers Resume even when the monitor's last snapshot was
        // taken before a remote/phone pause changed control::paused().
        let paused = test_pause_facts(11, true);
        assert!(
            !active[0].paused,
            "snapshot pause flag is deliberately stale here"
        );
        let resume = windows
            .pause_intent_for(win, &paused, &active)
            .expect("paused unique send always offers continue");
        assert_eq!(resume.action, SendPauseAction::Resume);
        assert!(!resume.action.desired_paused());
        assert_eq!(
            windows.authorize_pause(&resume, &paused, &active),
            Some(SendPauseAction::Resume)
        );

        // Running raw-full (waiting for phone confirmation) offers no pause.
        let mut full = active.clone();
        full[0].completed_bytes = full[0].plan.planned_bytes;
        full[0].remaining_bytes = 0;
        assert!(
            windows.pause_intent_for(win, &running, &full).is_none(),
            "unpaused raw-full/100% hides pointless pause"
        );
        // But if genuinely paused (even raw-full), Continue is still offered.
        let paused_full = windows
            .pause_intent_for(win, &paused, &full)
            .expect("paused raw-full still needs a visible continue entry");
        assert_eq!(paused_full.action, SendPauseAction::Resume);
        assert_eq!(
            windows.authorize_pause(&paused_full, &paused, &full),
            Some(SendPauseAction::Resume)
        );
    }

    #[test]
    fn pause_guard_rejects_concurrency_wrong_ownership_lifecycle_and_ended_but_allows_paused_loss_resume(
    ) {
        let active = vec![adapter_fixture(11, 1)];
        let windows = windows_with_active(&active);
        let win = Window::named(("cpui-send-progress", 11u64, 1u64));
        let base = test_pause_facts(11, false);
        let paused = test_pause_facts(11, true);
        assert!(windows.pause_intent_for(win, &base, &active).is_some());
        assert!(windows.pause_intent_for(win, &paused, &active).is_some());

        let rejected_facts = [
            (
                "receiving concurrently",
                SendingPauseFacts {
                    receiving: true,
                    ..base
                },
            ),
            (
                "sending flag off",
                SendingPauseFacts {
                    sending: false,
                    ..base
                },
            ),
            (
                "cancelled",
                SendingPauseFacts {
                    cancelled: true,
                    ..base
                },
            ),
            (
                "cancel requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..base
                },
            ),
            (
                "lifecycle not running",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..base
                },
            ),
            (
                "lifecycle generation missing",
                SendingPauseFacts {
                    lifecycle_generation: None,
                    ..base
                },
            ),
            (
                "lifecycle generation changed",
                SendingPauseFacts {
                    lifecycle_generation: Some(12),
                    ..base
                },
            ),
        ];
        for (label, facts) in rejected_facts {
            assert!(
                windows.pause_intent_for(win, &facts, &active).is_none(),
                "must hide controls for {label}"
            );
            let paused_variant = SendingPauseFacts {
                paused: true,
                ..facts
            };
            assert!(
                windows
                    .pause_intent_for(win, &paused_variant, &active)
                    .is_none(),
                "must also hide continue for {label}"
            );
        }

        // Two active rounds (even duplicates) or any wrong active identity.
        let two = vec![adapter_fixture(11, 1), adapter_fixture(11, 2)];
        let two_windows = windows_with_active(&two);
        assert!(two_windows.pause_intent_for(win, &base, &two).is_none());
        assert!(two_windows.pause_intent_for(win, &paused, &two).is_none());
        let duplicate = vec![adapter_fixture(11, 1), adapter_fixture(11, 1)];
        assert!(windows.pause_intent_for(win, &base, &duplicate).is_none());
        let mut wrong_round = active.clone();
        wrong_round[0].round_id = 2;
        assert!(windows.pause_intent_for(win, &base, &wrong_round).is_none());
        let mut wrong_device = active.clone();
        wrong_device[0].device = "other-device".to_owned();
        assert!(windows
            .pause_intent_for(win, &base, &wrong_device)
            .is_none());
        let mut wrong_generation = active.clone();
        wrong_generation[0].generation = 12;
        assert!(windows
            .pause_intent_for(win, &base, &wrong_generation)
            .is_none());
        let other_window = Window::named("cpui-send-progress-other");
        assert!(windows
            .pause_intent_for(other_window, &base, &active)
            .is_none());
        assert!(windows
            .pause_intent_for(Window::MAIN, &base, &active)
            .is_none());

        // Telemetry loss hides a NEW Pause request, but an already-paused
        // unique send must still expose explicit Resume: pausing can stop the
        // stream between blocks so no later clean Progress clears loss flag.
        let mut lossy = active.clone();
        lossy[0].loss_uncertain = true;
        assert!(
            windows.pause_intent_for(win, &base, &lossy).is_none(),
            "unpaused lossy progress must not offer new pause"
        );
        let paused_loss_resume = windows
            .pause_intent_for(win, &paused, &lossy)
            .expect("already paused + loss_uncertain must still allow explicit resume");
        assert_eq!(paused_loss_resume.action, SendPauseAction::Resume);
        assert_eq!(
            windows.authorize_pause(&paused_loss_resume, &paused, &lossy),
            Some(SendPauseAction::Resume)
        );
        // Even if the monitor snapshot itself says paused=false (stale after a
        // local/phone pause), the injected real paused fact decides Resume.
        assert!(!lossy[0].paused);
        for end in [
            SendProgressEnd::TelemetryStopped,
            SendProgressEnd::RetiredByCaller,
            SendProgressEnd::GenerationEnded,
        ] {
            let mut ended = active.clone();
            ended[0].end = Some(end);
            assert!(windows.pause_intent_for(win, &base, &ended).is_none());
            assert!(windows.pause_intent_for(win, &paused, &ended).is_none());
        }

        // Host authorization rejects stale/tampered identity or action.
        let valid = windows
            .pause_intent_for(win, &base, &active)
            .expect("valid pause intent");
        let mut stale = valid.clone();
        stale.window = other_window;
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let mut stale = valid.clone();
        stale.generation = 12;
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let mut stale = valid.clone();
        stale.round_id = 2;
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let mut stale = valid.clone();
        stale.device = "other-device".to_owned();
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let mut stale = valid.clone();
        stale.operation = OperationId::new("send-progress:11:99");
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let mut stale = valid.clone();
        stale.action = SendPauseAction::Resume;
        assert!(windows.authorize_pause(&stale, &base, &active).is_none());
        let resume = windows
            .pause_intent_for(win, &paused, &active)
            .expect("valid resume intent");
        let mut stale = resume.clone();
        stale.action = SendPauseAction::Pause;
        assert!(windows.authorize_pause(&stale, &paused, &active).is_none());
    }

    #[test]
    fn authorized_pause_intent_applies_desired_value_once_and_only_through_guard() {
        let active = vec![adapter_fixture(11, 1)];
        let windows = windows_with_active(&active);
        let win = Window::named(("cpui-send-progress", 11u64, 1u64));
        let running = test_pause_facts(11, false);
        let paused = test_pause_facts(11, true);
        let pause_intent = windows
            .pause_intent_for(win, &running, &active)
            .expect("pause allowed");
        let resume_intent = windows
            .pause_intent_for(win, &paused, &active)
            .expect("resume allowed");

        // Pure injected invocation counter instead of touching real control.
        let mut calls = 0usize;
        let mut applied: Vec<bool> = Vec::new();
        invoke_pure_pause(
            &windows,
            &pause_intent,
            &running,
            &active,
            &mut calls,
            &mut applied,
        );
        assert_eq!(calls, 1);
        assert_eq!(
            applied,
            vec![true],
            "pause requests desired paused=true once"
        );
        invoke_pure_pause(
            &windows,
            &resume_intent,
            &paused,
            &active,
            &mut calls,
            &mut applied,
        );
        assert_eq!(calls, 2);
        assert_eq!(
            applied,
            vec![true, false],
            "resume requests desired paused=false once"
        );

        let before = calls;
        let receiving = SendingPauseFacts {
            receiving: true,
            ..running
        };
        invoke_pure_pause(
            &windows,
            &pause_intent,
            &receiving,
            &active,
            &mut calls,
            &mut applied,
        );
        invoke_pure_pause(
            &windows,
            &resume_intent,
            &receiving,
            &active,
            &mut calls,
            &mut applied,
        );
        assert_eq!(calls, before, "concurrent receive never reaches control");
        let mut stale = pause_intent.clone();
        stale.action = SendPauseAction::Resume;
        invoke_pure_pause(
            &windows,
            &stale,
            &running,
            &active,
            &mut calls,
            &mut applied,
        );
        assert_eq!(calls, before, "stale action never reaches control");
        let mut full = active.clone();
        full[0].completed_bytes = full[0].plan.planned_bytes;
        full[0].remaining_bytes = 0;
        invoke_pure_pause(
            &windows,
            &pause_intent,
            &running,
            &full,
            &mut calls,
            &mut applied,
        );
        assert_eq!(
            calls, before,
            "raw-full hides pause and rejects stale intent"
        );
        invoke_pure_pause(
            &windows,
            &resume_intent,
            &paused,
            &full,
            &mut calls,
            &mut applied,
        );
        assert_eq!(
            calls,
            before + 1,
            "paused raw-full may still resume exactly once"
        );
        assert_eq!(applied, vec![true, false, false]);

        // Lossy telemetry: new Pause is denied, but explicit Resume of an
        // already-paused send is authorized and requests desired=false once.
        let loss_before = calls;
        let mut lossy = active.clone();
        lossy[0].loss_uncertain = true;
        invoke_pure_pause(
            &windows,
            &pause_intent,
            &running,
            &lossy,
            &mut calls,
            &mut applied,
        );
        assert_eq!(
            calls, loss_before,
            "lossy progress never authorizes new pause"
        );
        invoke_pure_pause(
            &windows,
            &resume_intent,
            &paused,
            &lossy,
            &mut calls,
            &mut applied,
        );
        assert_eq!(
            calls,
            loss_before + 1,
            "paused lossy send may explicitly resume exactly once"
        );
        assert_eq!(applied, vec![true, false, false, false]);
    }

    fn assert_owned_pause_cleared(
        registry: &mut SendProgressWindows,
        pause_intent: &SendProgressIntent,
        facts: &SendingPauseFacts,
        active: &[SendProgressSnapshot],
        label: &str,
    ) {
        registry.note_owned_pause(pause_intent);
        assert!(
            registry.pause_owned.is_some(),
            "precondition owned for {label}"
        );
        registry.observe_pause_facts(facts, active);
        assert!(
            registry.pause_owned.is_none(),
            "pause ownership must clear for {label}"
        );
    }

    #[test]
    fn pause_ownership_records_only_authorized_pause_and_clears_on_resume_false_or_identity_loss() {
        let active = vec![adapter_fixture(21, 1)];
        let win = Window::named(("cpui-send-progress", 21u64, 1u64));
        let running = test_pause_facts(21, false);
        let paused = test_pause_facts(21, true);
        let mut windows = windows_with_active(&active);
        assert!(windows.pause_owned.is_none());
        let pause_intent = windows
            .pause_intent_for(win, &running, &active)
            .expect("authorized pause intent");
        let resume_intent = windows
            .pause_intent_for(win, &paused, &active)
            .expect("explicit resume intent");

        // A Resume intent never records ownership; only an actual authorized
        // Pause action (after control::pause(true)) may arm it.
        windows.note_owned_pause(&resume_intent);
        assert!(windows.pause_owned.is_none());
        windows.observe_pause_facts(&paused, &active);
        assert!(windows.pause_owned.is_none());
        assert_eq!(
            windows.authorize_pause(&pause_intent, &running, &active),
            Some(SendPauseAction::Pause)
        );
        windows.note_owned_pause(&pause_intent);
        let owned = windows.pause_owned.as_ref().expect("owned pause recorded");
        assert_eq!(owned.generation, pause_intent.generation);
        assert_eq!(owned.round_id, pause_intent.round_id);
        assert_eq!(owned.device, pause_intent.device);
        assert_eq!(owned.operation, pause_intent.operation);
        assert_eq!(
            owned,
            &SendProgressTarget {
                generation: 21,
                round_id: 1,
                device: "R5CT12345ABCDEFG/session-0001".to_owned(),
                operation: OperationId::new("send-progress:21:1"),
            }
        );

        // Still paused + exact unique live round keeps provenance, even under
        // telemetry loss (loss only hides new Pause; Resume/ownership remain).
        windows.observe_pause_facts(&paused, &active);
        assert!(windows.pause_owned.is_some());
        let mut lossy = active.clone();
        lossy[0].loss_uncertain = true;
        windows.observe_pause_facts(&paused, &lossy);
        assert!(windows.pause_owned.is_some());
        // Concurrent receive hides/denies automatic restore but is not an
        // identity invalidation; after receive ends our owned pause survives.
        let receiving = SendingPauseFacts {
            receiving: true,
            ..paused
        };
        windows.observe_pause_facts(&receiving, &active);
        assert!(windows.pause_owned.is_some());
        assert!(!windows.dismiss_requires_resume(win, &receiving, &active));
        assert!(windows.pause_owned.is_some());

        // Explicit Resume can override even a remote pause and clears owned
        // after the real control::pause(false) call.
        assert_eq!(
            windows.authorize_pause(&resume_intent, &paused, &active),
            Some(SendPauseAction::Resume)
        );
        windows.clear_owned_pause();
        assert!(windows.pause_owned.is_none());
        assert!(
            !windows.dismiss_requires_resume(win, &paused, &active),
            "explicit Resume cleared ownership; later close must not resume again"
        );

        // Observing the real flag false (phone/remote/manual/terminal/core)
        // clears ownership permanently.
        windows.note_owned_pause(&pause_intent);
        assert!(windows.pause_owned.is_some());
        windows.observe_pause_facts(&running, &active);
        assert!(windows.pause_owned.is_none());
        windows.observe_pause_facts(&paused, &active);
        assert!(
            windows.pause_owned.is_none(),
            "observed false must not re-arm ownership when paused later"
        );

        // Any active identity mismatch, ambiguity, retirement or loss of live
        // sending/lifecycle provenance clears ownership.
        let mut wrong_round = active.clone();
        wrong_round[0].round_id = 2;
        assert_owned_pause_cleared(
            &mut windows,
            &pause_intent,
            &paused,
            &wrong_round,
            "wrong active round",
        );
        let mut wrong_device = active.clone();
        wrong_device[0].device = "other-device".to_owned();
        assert_owned_pause_cleared(
            &mut windows,
            &pause_intent,
            &paused,
            &wrong_device,
            "wrong active device",
        );
        let mut wrong_generation = active.clone();
        wrong_generation[0].generation = 22;
        assert_owned_pause_cleared(
            &mut windows,
            &pause_intent,
            &paused,
            &wrong_generation,
            "wrong active generation",
        );
        let two = vec![adapter_fixture(21, 1), adapter_fixture(21, 2)];
        assert_owned_pause_cleared(
            &mut windows,
            &pause_intent,
            &paused,
            &two,
            "multiple active rounds",
        );
        let ended = vec![{
            let mut snapshot = adapter_fixture(21, 1);
            snapshot.end = Some(SendProgressEnd::TelemetryStopped);
            snapshot
        }];
        assert_owned_pause_cleared(
            &mut windows,
            &pause_intent,
            &paused,
            &ended,
            "ended active row",
        );
        assert_owned_pause_cleared(&mut windows, &pause_intent, &paused, &[], "no active round");
        let facts_cases = [
            (
                "sending flag off",
                SendingPauseFacts {
                    sending: false,
                    ..paused
                },
            ),
            (
                "lifecycle not running",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..paused
                },
            ),
            (
                "lifecycle generation missing",
                SendingPauseFacts {
                    lifecycle_generation: None,
                    ..paused
                },
            ),
            (
                "lifecycle generation changed",
                SendingPauseFacts {
                    lifecycle_generation: Some(22),
                    ..paused
                },
            ),
            (
                "cancelled",
                SendingPauseFacts {
                    cancelled: true,
                    ..paused
                },
            ),
            (
                "cancel requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..paused
                },
            ),
        ];
        for (label, facts) in facts_cases {
            assert_owned_pause_cleared(&mut windows, &pause_intent, &facts, &active, label);
        }

        // A wrongly/early cleared ownership can never auto-resume later even if
        // the original exact round appears valid again.
        windows.note_owned_pause(&pause_intent);
        windows.observe_pause_facts(&paused, &wrong_round);
        assert!(windows.pause_owned.is_none());
        assert!(
            !windows.dismiss_requires_resume(win, &paused, &active),
            "cleared provenance must never auto-resume on a later close"
        );

        // Reconcile also drops provenance immediately for retirement/ambiguity.
        let mut retired = windows_with_active(&active);
        retired.note_owned_pause(&pause_intent);
        let _ = retired.reconcile(&ended);
        assert!(retired.pause_owned.is_none());
        let mut ambiguous = windows_with_active(&active);
        ambiguous.note_owned_pause(&pause_intent);
        let _ = ambiguous.reconcile(&two);
        assert!(ambiguous.pause_owned.is_none());
    }

    #[test]
    fn dismiss_auto_resume_only_for_owned_paused_send_and_never_phone_remote_pause() {
        let active = vec![adapter_fixture(11, 1)];
        let win = Window::named(("cpui-send-progress", 11u64, 1u64));
        let running = test_pause_facts(11, false);
        let paused = test_pause_facts(11, true);

        // Pure phone/remote-initiated pause: facts.paused=true but this window
        // owns no pause provenance, so closing only hides and never resumes.
        let mut remote_windows = windows_with_active(&active);
        assert!(remote_windows.pause_owned.is_none());
        assert!(
            !remote_windows.dismiss_requires_resume(win, &paused, &active),
            "remote/phone pause must not be auto-resumed by local close"
        );
        assert!(remote_windows.has_live_panels());
        // Explicit operator Resume still works for a remote pause (allowed by
        // guard, not owned) and leaves ownership None.
        let remote_resume = remote_windows
            .pause_intent_for(win, &paused, &active)
            .expect("operator may explicitly continue a remote pause");
        assert_eq!(remote_resume.action, SendPauseAction::Resume);
        assert_eq!(
            remote_windows.authorize_pause(&remote_resume, &paused, &active),
            Some(SendPauseAction::Resume)
        );
        remote_windows.clear_owned_pause();
        assert!(remote_windows.pause_owned.is_none());

        // Simulate this window's authorized Pause + real control::pause(true).
        let mut windows = windows_with_active(&active);
        let pause_intent = windows
            .pause_intent_for(win, &running, &active)
            .expect("pause intent");
        assert_eq!(
            windows.authorize_pause(&pause_intent, &running, &active),
            Some(SendPauseAction::Pause)
        );
        windows.note_owned_pause(&pause_intent);
        assert!(windows.dismiss_requires_resume(win, &paused, &active));
        let mut restore_calls = 0usize;
        let mut applied = None;
        if windows.dismiss_requires_resume(win, &paused, &active) {
            restore_calls += 1;
            applied = Some(SendPauseAction::Resume.desired_paused());
            windows.clear_owned_pause();
            assert!(windows.dismiss(win));
        }
        assert_eq!(restore_calls, 1, "owned paused close restores exactly once");
        assert_eq!(applied, Some(false), "restore uses existing paused=false");
        assert!(windows.pause_owned.is_none());
        assert!(!windows.has_live_panels());

        let denied = [
            ("not paused", running),
            (
                "receiving concurrently",
                SendingPauseFacts {
                    receiving: true,
                    ..paused
                },
            ),
            (
                "sending flag off",
                SendingPauseFacts {
                    sending: false,
                    ..paused
                },
            ),
            (
                "lifecycle not running",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..paused
                },
            ),
            (
                "generation changed",
                SendingPauseFacts {
                    lifecycle_generation: Some(12),
                    ..paused
                },
            ),
            (
                "cancelled",
                SendingPauseFacts {
                    cancelled: true,
                    ..paused
                },
            ),
            (
                "cancel requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..paused
                },
            ),
        ];
        for (label, facts) in denied {
            let mut registry = windows_with_active(&active);
            registry.note_owned_pause(&pause_intent);
            assert!(
                !registry.dismiss_requires_resume(win, &facts, &active),
                "owned pause must not auto-restore for {label}"
            );
        }
        let foreign = Window::named("other-progress-window");
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        assert!(!registry.dismiss_requires_resume(foreign, &paused, &active));

        // Ownership must equal the closing window's exact target.
        let mut registry = windows_with_active(&active);
        registry.pause_owned = Some(SendProgressTarget {
            generation: 11,
            round_id: 2,
            device: "R5CT12345ABCDEFG/session-0001".to_owned(),
            operation: OperationId::new("send-progress:11:2"),
        });
        assert!(!registry.dismiss_requires_resume(win, &paused, &active));
        assert!(
            registry.pause_owned.is_none(),
            "mismatched provenance cleared"
        );

        let two = vec![adapter_fixture(11, 1), adapter_fixture(11, 2)];
        let mut registry = windows_with_active(&two);
        registry.note_owned_pause(&pause_intent);
        assert!(
            !registry.dismiss_requires_resume(win, &paused, &two),
            "multiple active rounds must never auto-restore"
        );
        assert!(registry.pause_owned.is_none());

        // Retired/stale active identity and seen-false clear ownership, so a
        // later close on the original-looking facts cannot resume.
        let mut wrong = active.clone();
        wrong[0].round_id = 2;
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        assert!(!registry.dismiss_requires_resume(win, &paused, &wrong));
        assert!(registry.pause_owned.is_none());
        assert!(!registry.dismiss_requires_resume(win, &paused, &active));
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        registry.observe_pause_facts(&running, &active);
        assert!(registry.pause_owned.is_none());
        assert!(!registry.dismiss_requires_resume(win, &paused, &active));
        let mut ended = active.clone();
        ended[0].end = Some(SendProgressEnd::GenerationEnded);
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        assert!(!registry.dismiss_requires_resume(win, &paused, &ended));
        assert!(registry.pause_owned.is_none());

        // An owned pause still resumes on close when telemetry loss hides
        // controls or raw bytes are full while paused.
        let mut lossy = active.clone();
        lossy[0].loss_uncertain = true;
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        assert!(registry.dismiss_requires_resume(win, &paused, &lossy));
        let mut full = active.clone();
        full[0].completed_bytes = full[0].plan.planned_bytes;
        full[0].remaining_bytes = 0;
        full[0].paused = true;
        let mut registry = windows_with_active(&active);
        registry.note_owned_pause(&pause_intent);
        assert!(registry.dismiss_requires_resume(win, &paused, &full));
    }

    struct SendProgressControlHarness {
        windows: SendProgressWindows,
        facts: SendingPauseFacts,
        active: Vec<SendProgressSnapshot>,
        dark: bool,
        intents: Vec<SendProgressIntent>,
        cancel_intents: Vec<SendCancelIntent>,
    }

    impl cpui::App for SendProgressControlHarness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            if let Some(action) =
                self.windows
                    .show_with_cancel(ui, self.dark, &self.facts, &self.active)
            {
                match action {
                    SendProgressAction::Pause(intent) => self.intents.push(intent),
                    SendProgressAction::Cancel(intent) => self.cancel_intents.push(intent),
                }
            }
        }
    }

    fn control_harness(
        active: Vec<SendProgressSnapshot>,
        facts: SendingPauseFacts,
    ) -> SendProgressControlHarness {
        let mut windows = SendProgressWindows::default();
        let opened = windows.reconcile(&active);
        assert_eq!(opened.len(), 1);
        let key = (active[0].generation, active[0].round_id);
        // CPUI Offscreen's root window is Window::MAIN; point this one test
        // panel at it so production SendProgressWindows::show finds the panel.
        windows.panels.get_mut(&key).unwrap().window = Window::MAIN;
        SendProgressControlHarness {
            windows,
            facts,
            active,
            dark: false,
            intents: Vec::new(),
            cancel_intents: Vec::new(),
        }
    }

    fn progress_offscreen(height: f32) -> (cpui::Context, cpui::Offscreen) {
        let target = cpui::Offscreen::new(TRANSFER_WINDOW_WIDTH, height, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        (cpui::Context::new(cpui::Theme::light()), target)
    }

    fn progress_accessibility_text(ctx: &cpui::Context) -> String {
        ctx.accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                node.label()
                    .map(str::to_owned)
                    .or_else(|| node.value().map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn click_progress_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut SendProgressControlHarness,
        at: (f32, f32),
    ) -> Option<SendProgressIntent> {
        app.intents.clear();
        app.cancel_intents.clear();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert!(
            app.intents.is_empty(),
            "press alone must not emit an intent"
        );
        assert!(app.cancel_intents.is_empty());
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        ctx.frame(target, app);
        assert!(
            app.intents.len() <= 1,
            "one click yields at most one typed intent"
        );
        app.intents.pop()
    }

    fn click_progress_cancel_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut SendProgressControlHarness,
        at: (f32, f32),
    ) -> Option<SendCancelIntent> {
        app.intents.clear();
        app.cancel_intents.clear();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert!(app.intents.is_empty() && app.cancel_intents.is_empty());
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        ctx.frame(target, app);
        assert!(app.intents.is_empty());
        assert!(app.cancel_intents.len() <= 1);
        app.cancel_intents.pop()
    }

    fn rect_center(rect: cpui::Rect) -> (f32, f32) {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    #[test]
    fn offscreen_unique_send_click_emits_typed_pause_intent_with_independent_cancel_chip() {
        let active = vec![adapter_fixture(13, 2)];
        let facts = test_pause_facts(13, false);
        let mut app = control_harness(active.clone(), facts);
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        let (mut ctx, mut target) = progress_offscreen(height);
        ctx.frame(&mut target, &mut app);
        let key = (13u64, 2u64);
        let probes = &app.windows.panels.get(&key).unwrap().view.probes;
        assert_eq!(
            probes.pause.len(),
            1,
            "unique send shows exactly one pause chip"
        );
        assert_eq!(
            probes.cancel.len(),
            1,
            "unique live send offers its independent cancel chip"
        );
        let text = progress_accessibility_text(&ctx);
        assert!(text.lines().any(|line| line == "暂停"));
        assert!(!text.lines().any(|line| line == "继续"));
        assert!(text.lines().any(|line| line == "取消发送"));
        assert!(!text.contains("取消接收"));
        let at = rect_center(probes.pause[0].1);
        let intent = click_progress_at(&mut ctx, &mut target, &mut app, at)
            .expect("clicking pause emits one typed intent");
        assert_eq!(intent.window, Window::MAIN);
        assert_eq!(intent.generation, 13);
        assert_eq!(intent.round_id, 2);
        assert_eq!(intent.device, "R5CT12345ABCDEFG/session-0001");
        assert_eq!(intent.operation, OperationId::new("send-progress:13:2"));
        assert_eq!(intent.action, SendPauseAction::Pause);
        assert_eq!(
            app.windows.authorize_pause(&intent, &facts, &active),
            Some(SendPauseAction::Pause)
        );
        assert!(
            app.intents.is_empty() && app.cancel_intents.is_empty(),
            "typed intent is returned once, no direct control"
        );
    }

    #[test]
    fn offscreen_paused_rawfull_offers_continue_and_cancel_then_click_is_typed_resume() {
        // Deliberately stale snapshot.paused=false + raw-full, but the real
        // injected control::paused fact is true (e.g. phone/remote paused).
        let mut active = vec![adapter_fixture(13, 3)];
        active[0].paused = false;
        active[0].completed_bytes = active[0].plan.planned_bytes;
        active[0].remaining_bytes = 0;
        let facts = test_pause_facts(13, true);
        let mut app = control_harness(active.clone(), facts);
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        let (mut ctx, mut target) = progress_offscreen(height);
        ctx.frame(&mut target, &mut app);
        let key = (13u64, 3u64);
        let probes = &app.windows.panels.get(&key).unwrap().view.probes;
        assert_eq!(
            probes.pause.len(),
            1,
            "paused raw-full still shows continue"
        );
        assert_eq!(probes.cancel.len(), 1, "paused send still offers cancel");
        let text = progress_accessibility_text(&ctx);
        assert!(text.lines().any(|line| line == "继续"));
        assert!(!text.lines().any(|line| line == "暂停"));
        assert!(text.lines().any(|line| line == "取消发送"));
        assert!(text.contains("已暂停"));
        assert!(text.contains("等待手机确认"));
        let at = rect_center(probes.pause[0].1);
        let intent = click_progress_at(&mut ctx, &mut target, &mut app, at)
            .expect("clicking continue emits one typed intent");
        assert_eq!(intent.window, Window::MAIN);
        assert_eq!(intent.generation, 13);
        assert_eq!(intent.round_id, 3);
        assert_eq!(intent.operation, OperationId::new("send-progress:13:3"));
        assert_eq!(intent.action, SendPauseAction::Resume);
        assert!(!intent.action.desired_paused());
        assert_eq!(
            app.windows.authorize_pause(&intent, &facts, &active),
            Some(SendPauseAction::Resume)
        );
        assert!(
            app.intents.is_empty() && app.cancel_intents.is_empty(),
            "clicking continue emits only typed resume"
        );
    }

    #[test]
    fn offscreen_unpaused_rawfull_hides_pause_but_still_offers_cancel() {
        let mut active = vec![adapter_fixture(13, 4)];
        active[0].completed_bytes = active[0].plan.planned_bytes;
        active[0].remaining_bytes = 0;
        let facts = test_pause_facts(13, false);
        let mut app = control_harness(active.clone(), facts);
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        let (mut ctx, mut target) = progress_offscreen(height);
        ctx.frame(&mut target, &mut app);
        let key = (13u64, 4u64);
        let probes = &app.windows.panels.get(&key).unwrap().view.probes;
        assert!(
            probes.pause.is_empty(),
            "raw-full running offers no pause chip"
        );
        assert_eq!(
            probes.cancel.len(),
            1,
            "raw-full is not terminal; cancel stays reachable"
        );
        let text = progress_accessibility_text(&ctx);
        assert!(!text.lines().any(|line| line == "暂停" || line == "继续"));
        assert!(text.lines().any(|line| line == "取消发送"));
        assert!(text.contains("等待手机确认"));
        assert!(app.intents.is_empty() && app.cancel_intents.is_empty());
    }

    #[test]
    fn offscreen_paused_loss_uncertain_offers_resume_and_cancel_with_typed_resume_click() {
        // Paused send with telemetry loss: a new Pause would be unsafe/unknown,
        // but the operator must still be able to continue explicitly.
        let mut active = vec![adapter_fixture(13, 5)];
        active[0].paused = true;
        active[0].loss_uncertain = true;
        let facts = test_pause_facts(13, true);
        let mut app = control_harness(active.clone(), facts);
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        let (mut ctx, mut target) = progress_offscreen(height);
        ctx.frame(&mut target, &mut app);
        let key = (13u64, 5u64);
        let probes = &app.windows.panels.get(&key).unwrap().view.probes;
        assert_eq!(
            probes.pause.len(),
            1,
            "paused lossy send must still show one continue chip"
        );
        assert_eq!(
            probes.cancel.len(),
            1,
            "lossy paused send still offers cancel"
        );
        let text = progress_accessibility_text(&ctx);
        assert!(text.lines().any(|line| line == "继续"));
        assert!(!text.lines().any(|line| line == "暂停"));
        assert!(text.contains("已暂停"));
        assert!(text.lines().any(|line| line == "取消发送"));
        assert!(!text.contains("取消接收"));
        let at = rect_center(probes.pause[0].1);
        let intent = click_progress_at(&mut ctx, &mut target, &mut app, at)
            .expect("paused lossy resume click emits one typed intent");
        assert_eq!(intent.generation, 13);
        assert_eq!(intent.round_id, 5);
        assert_eq!(intent.device, "R5CT12345ABCDEFG/session-0001");
        assert_eq!(intent.operation, OperationId::new("send-progress:13:5"));
        assert_eq!(intent.action, SendPauseAction::Resume);
        assert!(!intent.action.desired_paused());
        assert_eq!(
            app.windows.authorize_pause(&intent, &facts, &active),
            Some(SendPauseAction::Resume)
        );
        assert!(app.intents.is_empty() && app.cancel_intents.is_empty());
    }

    // ---------------- M4c PC send cancel capability / one-shot guard tests ----------------

    fn cancel_window_for(active: &[SendProgressSnapshot]) -> Window {
        Window::named((
            "cpui-send-progress",
            active[0].generation,
            active[0].round_id,
        ))
    }

    fn pending_cancel_fixture(
        active: &[SendProgressSnapshot],
        facts: &SendingPauseFacts,
    ) -> (SendProgressWindows, Window, SendCancelIntent) {
        let mut windows = windows_with_active(active);
        let win = cancel_window_for(active);
        let intent = windows
            .cancel_intent_for(win, facts, active)
            .expect("capability allows first cancel request");
        windows
            .request_cancel(&intent, facts, active)
            .expect("valid first cancel request opens one pending ask");
        (windows, win, intent)
    }

    #[test]
    fn send_cancel_guard_allows_only_unique_live_send_including_paused_rawfull_and_lossy() {
        let base = vec![adapter_fixture(21, 1)];
        let win = cancel_window_for(&base);
        let windows = windows_with_active(&base);
        let target = windows.target_for(win).expect("window target");
        let normal = test_pause_facts(21, false);
        assert_eq!(sending_cancel_permission(&normal, &base, &target), Ok(()));
        let intent = windows
            .cancel_intent_for(win, &normal, &base)
            .expect("unique live send is cancellable");
        assert_eq!(intent.window, win);
        assert_eq!(intent.generation, 21);
        assert_eq!(intent.round_id, 1);
        assert_eq!(intent.operation, target.operation);
        assert_eq!(intent.device, target.device);

        // Paused, raw-byte-full and telemetry-lossy rounds remain real active sends.
        let paused = test_pause_facts(21, true);
        assert_eq!(sending_cancel_permission(&paused, &base, &target), Ok(()));
        let mut raw_full = base.clone();
        raw_full[0].completed_bytes = raw_full[0].plan.planned_bytes;
        raw_full[0].remaining_bytes = 0;
        assert_eq!(
            sending_cancel_permission(&normal, &raw_full, &target),
            Ok(())
        );
        assert!(windows.cancel_intent_for(win, &normal, &raw_full).is_some());
        let mut lossy = base.clone();
        lossy[0].loss_uncertain = true;
        lossy[0].paused = true;
        assert_eq!(sending_cancel_permission(&paused, &lossy, &target), Ok(()));
        assert!(windows.cancel_intent_for(win, &paused, &lossy).is_some());

        let denied = [
            (
                "lifecycle stopped",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..normal
                },
                SendCancelRefusal::LifecycleNotRunning,
            ),
            (
                "generation changed",
                SendingPauseFacts {
                    lifecycle_generation: Some(22),
                    ..normal
                },
                SendCancelRefusal::GenerationMismatch,
            ),
            (
                "generation absent",
                SendingPauseFacts {
                    lifecycle_generation: None,
                    ..normal
                },
                SendCancelRefusal::GenerationMismatch,
            ),
            (
                "not actually sending",
                SendingPauseFacts {
                    sending: false,
                    ..normal
                },
                SendCancelRefusal::NotSending,
            ),
            (
                "receive concurrent",
                SendingPauseFacts {
                    receiving: true,
                    ..normal
                },
                SendCancelRefusal::ReceiveConcurrent,
            ),
            (
                "already cancelled",
                SendingPauseFacts {
                    cancelled: true,
                    ..normal
                },
                SendCancelRefusal::AlreadyCancelling,
            ),
            (
                "cancel already requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..normal
                },
                SendCancelRefusal::AlreadyCancelling,
            ),
        ];
        for (label, facts, expected) in denied {
            assert_eq!(
                sending_cancel_permission(&facts, &base, &target),
                Err(expected),
                "{label}"
            );
            assert!(
                windows.cancel_intent_for(win, &facts, &base).is_none(),
                "{label}"
            );
        }
        // No active round, multiple active rounds, wrong identity and ended rows.
        assert!(matches!(
            sending_cancel_permission(&normal, &[], &target),
            Err(SendCancelRefusal::NotUniqueActive)
        ));
        let two = vec![adapter_fixture(21, 1), adapter_fixture(21, 2)];
        assert!(matches!(
            sending_cancel_permission(&normal, &two, &target),
            Err(SendCancelRefusal::NotUniqueActive)
        ));
        let mut wrong_round = base.clone();
        wrong_round[0].round_id = 2;
        assert_eq!(
            sending_cancel_permission(&normal, &wrong_round, &target),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut wrong_device = base.clone();
        wrong_device[0].device.push_str("-other");
        assert_eq!(
            sending_cancel_permission(&normal, &wrong_device, &target),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut wrong_generation = base.clone();
        wrong_generation[0].generation = 20;
        assert_eq!(
            sending_cancel_permission(&normal, &wrong_generation, &target),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut ended = base.clone();
        ended[0].end = Some(SendProgressEnd::TelemetryStopped);
        assert_eq!(
            sending_cancel_permission(&normal, &ended, &target),
            Err(SendCancelRefusal::RoundEnded)
        );
    }

    #[test]
    fn first_cancel_click_only_binds_one_exact_pending_intent_and_rejects_forgeries_or_duplicates()
    {
        let active = vec![adapter_fixture(31, 4)];
        let facts = test_pause_facts(31, false);
        let (mut windows, win, intent) = pending_cancel_fixture(&active, &facts);
        let pending = windows.pending_cancel().expect("one pending confirmation");
        assert_eq!(pending.origin, win);
        assert_eq!(pending.target.generation, 31);
        assert_eq!(pending.target.round_id, 4);
        assert_eq!(
            pending.target.operation,
            OperationId::new("send-progress:31:4")
        );
        assert_eq!(pending.target.device, "R5CT12345ABCDEFG/session-0001");
        // Pending hides duplicate buttons and rejects repeated requests.
        assert!(windows.cancel_intent_for(win, &facts, &active).is_none());
        assert_eq!(
            windows.request_cancel(&intent, &facts, &active),
            Err(SendCancelRefusal::AlreadyPending)
        );
        assert!(windows.pause_owned.is_none(), "cancel never auto-pauses");
        assert!(windows.cancel_accepted.is_none());

        // Forged/stale typed intents on fresh registries never open a dialog.
        let fresh = || windows_with_active(&active);
        let mut bad_generation = intent.clone();
        bad_generation.generation += 1;
        let mut registry = fresh();
        assert_eq!(
            registry.request_cancel(&bad_generation, &facts, &active),
            Err(SendCancelRefusal::TargetMismatch)
        );
        assert!(registry.pending_cancel().is_none());
        let mut bad_round = intent.clone();
        bad_round.round_id += 1;
        assert_eq!(
            registry.request_cancel(&bad_round, &facts, &active),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut bad_device = intent.clone();
        bad_device.device.push_str("-forged");
        assert_eq!(
            registry.request_cancel(&bad_device, &facts, &active),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut bad_operation = intent.clone();
        bad_operation.operation = OperationId::new("send-progress:31:999");
        assert_eq!(
            registry.request_cancel(&bad_operation, &facts, &active),
            Err(SendCancelRefusal::TargetMismatch)
        );
        let mut foreign_window = intent.clone();
        foreign_window.window = Window::named("foreign-progress-window");
        assert_eq!(
            registry.request_cancel(&foreign_window, &facts, &active),
            Err(SendCancelRefusal::UnknownWindow)
        );
        assert!(registry.pending_cancel().is_none());

        // Stale latest facts reject a correctly shaped intent.
        for (label, stale) in [
            (
                "receiving",
                SendingPauseFacts {
                    receiving: true,
                    ..facts
                },
            ),
            (
                "not sending",
                SendingPauseFacts {
                    sending: false,
                    ..facts
                },
            ),
            (
                "cancelled",
                SendingPauseFacts {
                    cancelled: true,
                    ..facts
                },
            ),
            (
                "requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..facts
                },
            ),
            (
                "generation",
                SendingPauseFacts {
                    lifecycle_generation: Some(32),
                    ..facts
                },
            ),
            (
                "not running",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..facts
                },
            ),
        ] {
            let mut registry = fresh();
            assert!(
                registry.request_cancel(&intent, &stale, &active).is_err(),
                "{label}"
            );
            assert!(registry.pending_cancel().is_none(), "{label}");
        }
        let mut registry = fresh();
        assert_eq!(
            registry.request_cancel(&intent, &facts, &[adapter_fixture(31, 5)]),
            Err(SendCancelRefusal::TargetMismatch)
        );
        assert!(registry.pending_cancel().is_none());
    }

    #[test]
    fn continue_escape_title_close_and_abandon_never_call_commit_and_keep_paused_send_paused() {
        let active = vec![adapter_fixture(41, 2)];
        let paused = test_pause_facts(41, true);
        // cancel::show maps both Escape and the native title-bar close to
        // Continue; closing_choice() is the same value.
        for (label, closing) in [
            ("Continue", cancel::Choice::Continue),
            ("title close", cancel::closing_choice()),
        ] {
            let (mut windows, _win, intent) = pending_cancel_fixture(&active, &paused);
            assert_eq!(cancel::closing_choice(), cancel::Choice::Continue);
            let mut calls = 0usize;
            let outcome = windows.resolve_cancel_ask(closing, &paused, &active, |_discard| {
                calls += 1;
                true
            });
            assert_eq!(outcome, SendCancelOutcome::Continue, "{label}");
            assert_eq!(calls, 0, "{label} must never call commit/cancel_send");
            assert!(windows.pending_cancel().is_none(), "{label}");
            assert!(windows.cancel_accepted.is_none());
            assert!(windows.pause_owned.is_none());
            assert!(paused.paused, "real paused fact is unchanged by {label}");
            // The pause/resume control remains exactly as before the dialog:
            // a paused send still offers explicit Resume.
            assert_eq!(
                windows
                    .pause_intent_for(cancel_window_for(&active), &paused, &active)
                    .map(|i| i.action),
                Some(SendPauseAction::Resume),
                "{label}"
            );
            // Consumed one-shot token: a later Keep cannot commit.
            let outcome =
                windows.resolve_cancel_ask(cancel::Choice::KeepProgress, &paused, &active, |_| {
                    calls += 1;
                    true
                });
            assert_eq!(
                outcome,
                SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
            );
            assert_eq!(calls, 0);
            let _ = intent;
        }
        // Direct abandon/title-close path is identical: no commit, no pause change.
        let (mut windows, _win, _intent) = pending_cancel_fixture(&active, &paused);
        assert!(windows.abandon_cancel_ask());
        assert!(!windows.abandon_cancel_ask());
        let mut calls = 0usize;
        assert_eq!(
            windows.resolve_cancel_ask(cancel::Choice::DiscardPartial, &paused, &active, |_| {
                calls += 1;
                true
            }),
            SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
        );
        assert_eq!(calls, 0);
        assert!(paused.paused);
    }

    #[test]
    fn valid_keep_commits_exactly_once_false_and_valid_discard_once_true() {
        let active = vec![adapter_fixture(42, 3)];
        let facts = test_pause_facts(42, false);
        // KeepProgress => discard=false, exactly one invocation.
        let (mut keep_windows, win, _intent) = pending_cancel_fixture(&active, &facts);
        let mut calls = Vec::new();
        let outcome = keep_windows.resolve_cancel_ask(
            cancel::Choice::KeepProgress,
            &facts,
            &active,
            |discard| {
                calls.push(discard);
                true
            },
        );
        let target = SendProgressTarget {
            generation: 42,
            round_id: 3,
            device: "R5CT12345ABCDEFG/session-0001".to_owned(),
            operation: OperationId::new("send-progress:42:3"),
        };
        assert_eq!(
            outcome,
            SendCancelOutcome::Accepted {
                target: target.clone(),
                discard: false
            }
        );
        assert_eq!(
            calls,
            vec![false],
            "Keep maps to CancelChoice::Keep only once"
        );
        assert!(keep_windows.pending_cancel().is_none());
        assert_eq!(keep_windows.cancel_accepted.as_ref(), Some(&target));
        assert!(keep_windows.cancel_blocked.is_none());
        // Accepted: no pause/resume/cancel control can revive or double-submit.
        assert!(keep_windows
            .pause_intent_for(win, &facts, &active)
            .is_none());
        assert!(keep_windows
            .cancel_intent_for(win, &facts, &active)
            .is_none());
        let again = keep_windows.resolve_cancel_ask(
            cancel::Choice::DiscardPartial,
            &facts,
            &active,
            |discard| {
                calls.push(discard);
                true
            },
        );
        assert_eq!(
            again,
            SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
        );
        assert_eq!(calls, vec![false], "second choice is never invoked");

        // DiscardPartial => discard=true, exactly one invocation; fresh round.
        let active = vec![adapter_fixture(42, 4)];
        let (mut discard_windows, _win, _intent) = pending_cancel_fixture(&active, &facts);
        let mut calls = Vec::new();
        let outcome = discard_windows.resolve_cancel_ask(
            cancel::Choice::DiscardPartial,
            &facts,
            &active,
            |discard| {
                calls.push(discard);
                true
            },
        );
        assert!(matches!(
            outcome,
            SendCancelOutcome::Accepted { discard: true, .. }
        ));
        assert_eq!(
            calls,
            vec![true],
            "Discard maps to CancelChoice::Discard only once"
        );
    }

    #[test]
    fn core_reject_returns_false_without_retry_second_choice_or_future_cancel() {
        let active = vec![adapter_fixture(43, 1)];
        let facts = test_pause_facts(43, false);
        let (mut windows, win, intent) = pending_cancel_fixture(&active, &facts);
        let mut calls = Vec::new();
        let outcome =
            windows.resolve_cancel_ask(cancel::Choice::KeepProgress, &facts, &active, |discard| {
                calls.push(discard);
                false
            });
        assert!(matches!(
            outcome,
            SendCancelOutcome::RejectedByCore { discard: false, .. }
        ));
        assert_eq!(
            calls,
            vec![false],
            "false is not retried with another choice"
        );
        assert!(windows.cancel_accepted.is_none());
        assert!(windows.cancel_blocked.is_some());
        assert!(windows.cancel_intent_for(win, &facts, &active).is_none());
        assert_eq!(
            windows.request_cancel(&intent, &facts, &active),
            Err(SendCancelRefusal::CoreRejected)
        );
        let again = windows.resolve_cancel_ask(
            cancel::Choice::DiscardPartial,
            &facts,
            &active,
            |discard| {
                calls.push(discard);
                true
            },
        );
        assert_eq!(
            again,
            SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
        );
        assert_eq!(calls, vec![false], "no second core call");
    }

    #[test]
    fn stale_confirmation_and_lost_origin_consume_token_without_calling_commit() {
        let active = vec![adapter_fixture(44, 1)];
        let facts = test_pause_facts(44, false);
        let stale_variants = [
            (
                "receiving",
                SendingPauseFacts {
                    receiving: true,
                    ..facts
                },
                SendCancelRefusal::ReceiveConcurrent,
            ),
            (
                "generation",
                SendingPauseFacts {
                    lifecycle_generation: Some(45),
                    ..facts
                },
                SendCancelRefusal::GenerationMismatch,
            ),
            (
                "stopped",
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..facts
                },
                SendCancelRefusal::LifecycleNotRunning,
            ),
            (
                "not sending",
                SendingPauseFacts {
                    sending: false,
                    ..facts
                },
                SendCancelRefusal::NotSending,
            ),
            (
                "cancel requested",
                SendingPauseFacts {
                    cancel_requested: true,
                    ..facts
                },
                SendCancelRefusal::AlreadyCancelling,
            ),
        ];
        for (label, stale, expected) in stale_variants {
            let (mut windows, _win, _intent) = pending_cancel_fixture(&active, &facts);
            let mut calls = 0usize;
            let outcome =
                windows.resolve_cancel_ask(cancel::Choice::DiscardPartial, &stale, &active, |_| {
                    calls += 1;
                    true
                });
            assert_eq!(outcome, SendCancelOutcome::Stale(expected), "{label}");
            assert_eq!(calls, 0, "{label}");
            assert!(windows.pending_cancel().is_none(), "{label}");
            // Even fresh facts afterwards cannot reuse the consumed one-shot token.
            let second =
                windows.resolve_cancel_ask(cancel::Choice::DiscardPartial, &facts, &active, |_| {
                    calls += 1;
                    true
                });
            assert_eq!(
                second,
                SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
            );
            assert_eq!(calls, 0);
        }
        // Origin progress window disappearing expires the pending ask.
        let (mut windows, win, _intent) = pending_cancel_fixture(&active, &facts);
        assert!(windows.dismiss(win));
        assert!(
            windows.pending_cancel().is_none(),
            "dismiss clears bound ask"
        );
        let (mut windows, _win, _intent) = pending_cancel_fixture(&active, &facts);
        windows.panels.clear();
        assert_eq!(
            windows.expire_cancel_ask(&facts, &active),
            Some(SendCancelRefusal::OriginClosed)
        );
        assert!(windows.pending_cancel().is_none());
        let mut calls = 0usize;
        assert_eq!(
            windows.resolve_cancel_ask(cancel::Choice::KeepProgress, &facts, &active, |_| {
                calls += 1;
                true
            }),
            SendCancelOutcome::Stale(SendCancelRefusal::NoPending)
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn accepted_and_real_cancel_flags_withdraw_all_controls_into_neutral_interrupting_status() {
        let active = vec![adapter_fixture(13, 6)];
        let facts = test_pause_facts(13, false);
        let mut app = control_harness(active.clone(), facts);
        let height =
            send_progress_visible_height(&project_send_progress_snapshot(&active[0], false));
        let (mut ctx, mut target) = progress_offscreen(height);
        ctx.frame(&mut target, &mut app);
        let cancel_rect = app
            .windows
            .panels
            .get(&(13u64, 6))
            .unwrap()
            .view
            .probes
            .cancel[0]
            .1;
        let intent =
            click_progress_cancel_at(&mut ctx, &mut target, &mut app, rect_center(cancel_rect))
                .expect("cancel click emits typed SendCancelIntent only");
        assert_eq!(intent.window, Window::MAIN);
        assert_eq!(intent.generation, 13);
        assert_eq!(intent.round_id, 6);
        assert_eq!(intent.device, "R5CT12345ABCDEFG/session-0001");
        assert_eq!(intent.operation, OperationId::new("send-progress:13:6"));
        assert!(
            app.intents.is_empty(),
            "cancel click never emits a pause intent"
        );
        // Host opens only a pending ask; controls are not toggled here.
        assert_eq!(app.windows.request_cancel(&intent, &facts, &active), Ok(()));
        assert!(app.windows.pending_cancel().is_some());
        ctx.frame(&mut target, &mut app);
        let probes = &app.windows.panels.get(&(13u64, 6)).unwrap().view.probes;
        assert_eq!(
            probes.pause.len(),
            1,
            "transmission continues while confirmation is open"
        );
        assert!(
            probes.cancel.is_empty(),
            "duplicate cancel chip hidden while pending"
        );

        // Operator picks Keep; real commit closure returns true => accepted.
        let mut calls = Vec::new();
        let outcome = app.windows.resolve_cancel_ask(
            cancel::Choice::KeepProgress,
            &facts,
            &active,
            |discard| {
                calls.push(discard);
                true
            },
        );
        assert!(matches!(
            outcome,
            SendCancelOutcome::Accepted { discard: false, .. }
        ));
        assert_eq!(calls, vec![false]);

        // Even with stale/unflagged facts, accepted provenance immediately
        // withdraws pause/resume/cancel and renders only neutral waiting text.
        ctx.frame(&mut target, &mut app);
        let probes = &app.windows.panels.get(&(13u64, 6)).unwrap().view.probes;
        assert!(probes.pause.is_empty(), "no pause/resume after acceptance");
        assert!(probes.cancel.is_empty(), "no cancel after acceptance");
        assert!(
            probes.close.is_empty(),
            "interrupting is not a failed/terminal panel"
        );
        let text = progress_accessibility_text(&ctx);
        assert!(text.contains(SEND_INTERRUPTING_TEXT), "{text}");
        for forbidden in [
            "取消发送",
            "暂停",
            "继续",
            "已完成",
            "发送完成",
            "发送失败",
            "已取消",
            "成功",
            "正在发送",
        ] {
            assert!(
                !text.contains(forbidden),
                "interrupting text must stay neutral: {forbidden:?} in {text}"
            );
        }
        // Real flags without local provenance (e.g. phone/core cancellation)
        // also suppress every control and show the same neutral status.
        let real_flags = SendingPauseFacts {
            cancelled: true,
            cancel_requested: true,
            ..facts
        };
        let registry = windows_with_active(&active);
        let win = cancel_window_for(&active);
        assert!(registry
            .pause_intent_for(win, &real_flags, &active)
            .is_none());
        assert!(registry
            .cancel_intent_for(win, &real_flags, &active)
            .is_none());

        // Real retirement (Stopped/terminal active list empty) closes/clears.
        let changes = app.windows.reconcile(&[]);
        assert_eq!(changes.len(), 1, "real retirement closes progress window");
        assert!(app.windows.cancel_accepted.is_none());
    }

    #[test]
    fn cancel_provenance_never_leaks_to_a_new_round_or_same_target_back_to_back() {
        let first = vec![adapter_fixture(51, 1)];
        let facts = test_pause_facts(51, false);
        let (mut windows, _win, _intent) = pending_cancel_fixture(&first, &facts);
        let outcome =
            windows.resolve_cancel_ask(cancel::Choice::DiscardPartial, &facts, &first, |discard| {
                discard
            });
        assert!(matches!(
            outcome,
            SendCancelOutcome::Accepted { discard: true, .. }
        ));
        assert!(windows.cancel_accepted.is_some());

        // Same device, back-to-back new round id: old accepted provenance must
        // not hide controls or mark the new real round as interrupting.
        let second = vec![adapter_fixture(51, 2)];
        let win2 = cancel_window_for(&second);
        let _ = windows.reconcile(&second);
        assert!(windows.cancel_accepted.is_none());
        assert!(windows.pause_intent_for(win2, &facts, &second).is_some());
        let intent = windows
            .cancel_intent_for(win2, &facts, &second)
            .expect("fresh round can be cancelled independently");
        assert_eq!(intent.round_id, 2);
        assert_eq!(intent.operation, OperationId::new("send-progress:51:2"));

        // Multiple active rounds retire cancel controls/provenance entirely.
        let two = vec![adapter_fixture(52, 1), adapter_fixture(52, 2)];
        let registry = windows_with_active(&two);
        let facts52 = test_pause_facts(52, false);
        assert!(registry
            .cancel_intent_for(cancel_window_for(&two), &facts52, &two)
            .is_none());
    }

    #[test]
    fn pc_source_file_is_untouched_by_keep_or_discard_resolution() {
        let dir = std::env::temp_dir().join(format!("hfx-m4c-pure-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("isolated test temp dir");
        let source = dir.join("source-original.bin");
        let bytes = b"pc source bytes must survive both phone choices".to_vec();
        std::fs::write(&source, &bytes).expect("seed isolated source");
        for (choice, expected_discard) in [
            (cancel::Choice::KeepProgress, false),
            (cancel::Choice::DiscardPartial, true),
        ] {
            let active = vec![adapter_fixture(61, if expected_discard { 2 } else { 1 })];
            let facts = test_pause_facts(61, false);
            let (mut windows, _win, _intent) = pending_cancel_fixture(&active, &facts);
            let mut calls = Vec::new();
            let outcome = windows.resolve_cancel_ask(choice, &facts, &active, |discard| {
                calls.push(discard);
                true
            });
            assert!(matches!(outcome, SendCancelOutcome::Accepted { .. }));
            assert_eq!(calls, vec![expected_discard]);
            assert_eq!(
                std::fs::read(&source).expect("PC source still readable"),
                bytes
            );
            assert!(source.exists(), "PC source file is never deleted by cancel");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r24_send_curve_uses_only_real_measured_points_and_projects_them() {
        let (gen, rid, dev) = (77, 21, "curve-phone");
        let t0 = Instant::now();
        let mut m = SendProgressMonitor::new();
        let initial = m.apply_poll(
            &running(gen),
            Some(batch(
                gen,
                false,
                vec![started(gen, 1, rid, dev, t0, plan(1, 1_000, 0, &["wlan0"]))],
            )),
            false,
        );
        assert!(
            initial.rounds[0].curve.is_empty(),
            "Started alone invents no curve sample"
        );
        let baseline = m.apply_poll(
            &running(gen),
            Some(batch(
                gen,
                false,
                vec![progress(gen, 2, rid, dev, t0, sample(0, 0, 0))],
            )),
            false,
        );
        assert!(
            baseline.rounds[0].curve.is_empty(),
            "first cumulative sample is only a baseline"
        );
        let one = m
            .apply_poll(
                &running(gen),
                Some(batch(
                    gen,
                    false,
                    vec![progress(
                        gen,
                        3,
                        rid,
                        dev,
                        t0 + Duration::from_millis(100),
                        sample(100, 1, 100),
                    )],
                )),
                false,
            )
            .rounds[0]
            .clone();
        let p1 = one.curve[0];
        assert_eq!((p1.0, p1.1), (100.0, send_curve_y(1000.0)));
        assert!(p1.0.is_finite() && p1.1.is_finite() && (0.0..=76.0).contains(&p1.1));
        let two = m
            .apply_poll(
                &running(gen),
                Some(batch(
                    gen,
                    false,
                    vec![progress(
                        gen,
                        4,
                        rid,
                        dev,
                        t0 + Duration::from_millis(200),
                        sample(300, 3, 300),
                    )],
                )),
                false,
            )
            .rounds[0]
            .clone();
        assert_eq!(two.curve.len(), 2);
        assert_eq!(
            two.curve[0], p1,
            "existing point is immutable after later samples"
        );
        assert!(two.curve[1].0 > p1.0 && two.curve[1].0 <= 1000.0);
        assert!((two.speed_bytes_per_sec - 1400.0).abs() < 1e-6);
        assert_eq!(two.curve[1].1, send_curve_y(two.speed_bytes_per_sec));
        let op = project_send_progress_snapshot(&two, false).ops.remove(0);
        assert_eq!(
            op.curve, two.curve,
            "real measured history reaches the existing painter"
        );
        assert_eq!(op.state, OpState::Running);
        assert!((op.chart_fill - 0.3).abs() < 1e-6);
    }

    #[test]
    fn r24_send_curve_freezes_on_pause_and_resume_waits_for_new_measurement() {
        let (gen, rid, dev) = (78, 22, "curve-phone");
        let t0 = Instant::now();
        let mut m = SendProgressMonitor::new();
        let mut seq = 1;
        let mut feed = |at, written, paused, m: &mut SendProgressMonitor| {
            seq += 1;
            m.apply_poll(
                &running(gen),
                Some(batch(
                    gen,
                    false,
                    vec![progress(
                        gen,
                        seq,
                        rid,
                        dev,
                        at,
                        sample(written, written / 100, written),
                    )],
                )),
                paused,
            )
            .rounds[0]
                .clone()
        };
        let _ = m.apply_poll(
            &running(gen),
            Some(batch(
                gen,
                false,
                vec![started(
                    gen,
                    1,
                    rid,
                    dev,
                    t0,
                    plan(1, 10_000, 0, &["wlan0"]),
                )],
            )),
            false,
        );
        let _ = feed(t0, 0, false, &mut m);
        let first = feed(t0 + Duration::from_millis(100), 100, false, &mut m);
        assert_eq!(first.curve.len(), 1);
        let frozen = feed(t0 + Duration::from_millis(200), 300, true, &mut m);
        assert!(frozen.paused);
        assert_eq!(
            frozen.curve, first.curve,
            "in-flight growth during pause invents no curve point"
        );
        let resumed = m.apply_poll(&running(gen), None, false).rounds[0].clone();
        assert!(!resumed.paused && resumed.speed_bytes_per_sec == 0.0);
        assert_eq!(
            resumed.curve, first.curve,
            "resume keeps old points and adds no fake zero baseline"
        );
        let rebased = feed(t0 + Duration::from_millis(10_200), 300, false, &mut m);
        assert_eq!(rebased.speed_bytes_per_sec, 0.0);
        assert_eq!(
            rebased.curve, first.curve,
            "first post-resume sample only re-arms baseline"
        );
        let second = feed(t0 + Duration::from_millis(10_300), 500, false, &mut m);
        assert_eq!(second.curve.len(), 2);
        assert_eq!(second.curve[0], first.curve[0]);
        assert!(second.curve[1].0 > first.curve[0].0);
        assert_eq!(second.curve[1].1, send_curve_y(second.speed_bytes_per_sec));
        let paused_again = m.apply_poll(&running(gen), None, true).rounds[0].clone();
        assert_eq!(paused_again.curve, second.curve);
        let projected = project_send_progress_snapshot(&paused_again, false)
            .ops
            .remove(0);
        assert_eq!(projected.state, OpState::Paused);
        assert_eq!(
            projected.curve, second.curve,
            "paused view keeps a static amber history"
        );
    }

    #[test]
    fn r24_send_curve_is_bounded_frozen_after_stop_and_isolated_per_round() {
        let (gen, rid, dev) = (79, 23, "curve-phone");
        let t0 = Instant::now();
        let mut m = SendProgressMonitor::new();
        let _ = m.apply_poll(
            &running(gen),
            Some(batch(
                gen,
                false,
                vec![started(
                    gen,
                    1,
                    rid,
                    dev,
                    t0,
                    plan(1, 10_000_000, 0, &["wlan0"]),
                )],
            )),
            false,
        );
        let mut seq = 1;
        let mut last = m
            .apply_poll(
                &running(gen),
                Some(batch(
                    gen,
                    false,
                    vec![progress(gen, 2, rid, dev, t0, sample(0, 0, 0))],
                )),
                false,
            )
            .rounds[0]
            .clone();
        seq += 1;
        for i in 1..=260u64 {
            seq += 1;
            last = m
                .apply_poll(
                    &running(gen),
                    Some(batch(
                        gen,
                        false,
                        vec![progress(
                            gen,
                            seq,
                            rid,
                            dev,
                            t0 + Duration::from_millis(100 * i),
                            sample(i * 10_000, i, i * 10_000),
                        )],
                    )),
                    false,
                )
                .rounds[0]
                .clone();
        }
        assert_eq!(last.curve.len(), SEND_CURVE_CAPACITY);
        assert!(last.curve.iter().all(|p| p.0.is_finite()
            && p.1.is_finite()
            && (0.0..=1000.0).contains(&p.0)
            && (0.0..=76.0).contains(&p.1)));
        assert!(
            last.curve.windows(2).all(|w| w[0].0 < w[1].0),
            "ties skipped, retained x strictly increases"
        );
        assert_eq!(last.curve[0].0, 61.0, "only oldest points were evicted");
        assert_eq!(last.curve[SEND_CURVE_CAPACITY - 1].0, 260.0);
        seq += 1;
        let ended = m
            .apply_poll(
                &running(gen),
                Some(batch(
                    gen,
                    false,
                    vec![stopped_event(
                        gen,
                        seq,
                        rid,
                        dev,
                        t0 + Duration::from_millis(30_000),
                    )],
                )),
                false,
            )
            .rounds[0]
            .clone();
        assert!(!ended.is_active() && ended.speed_bytes_per_sec == 0.0);
        assert_eq!(
            ended.curve, last.curve,
            "stop zeroes live rate but keeps static real history"
        );
        // A later round in the same generation never inherits another round's curve.
        seq += 1;
        let other = m.apply_poll(
            &running(gen),
            Some(batch(
                gen,
                false,
                vec![started(
                    gen,
                    seq,
                    24,
                    "other-phone",
                    t0 + Duration::from_millis(30_100),
                    plan(1, 1_000, 0, &["wlan0"]),
                )],
            )),
            false,
        );
        let row = other.rounds.iter().find(|r| r.round_id == 24).unwrap();
        assert!(
            row.curve.is_empty(),
            "new round starts with no fabricated or inherited samples"
        );
    }

    #[test]
    fn r25_title_close_asks_first_shows_no_effect_and_background_only_hides_once_resolved() {
        let active = vec![adapter_fixture(11, 1)];
        let win = cancel_window_for(&active);
        let running = test_pause_facts(11, false);
        let mut windows = windows_with_active(&active);
        assert_eq!(windows.panels.len(), 1);
        // Title-bar × only binds one question. Nothing is hidden yet, no cancel
        // or pause state is touched, and the panel is still mounted/visible.
        assert_eq!(
            windows.request_title_close(win, &running, &active),
            SendTitleCloseOutcome::Ask
        );
        let pending = windows.close_pending().cloned().expect("one close ask");
        assert_eq!(pending.origin, win);
        assert_eq!(pending.target.round_id, 1);
        assert_eq!(pending.target.generation, 11);
        assert!(windows.contains_window(win));
        assert!(windows.has_live_panels());
        assert!(windows.dismissed.is_empty());
        assert!(windows.pending_cancel().is_none());
        assert!(windows.pause_owned.is_none());
        // Immediate view facts: running send, background keeps running, cancel
        // can still enter its own confirmation.
        let view = windows.close_ask_view(&running, &active).expect("ask view");
        assert_eq!(view.background, SendCloseBackground::ContinueRunning);
        assert!(view.cancel_available);
        // Repeated × while asking changes nothing.
        assert_eq!(
            windows.request_title_close(win, &running, &active),
            SendTitleCloseOutcome::AlreadyPending
        );
        assert_eq!(windows.close_pending(), Some(&pending));
        assert!(windows.contains_window(win));
        // Escape / confirmation title-bar close: abandon only, panel still there.
        assert!(windows.abandon_close_ask());
        assert!(!windows.abandon_close_ask());
        assert!(windows.close_pending().is_none());
        assert!(windows.contains_window(win));
        assert!(windows.dismissed.is_empty());
        assert!(windows.pending_cancel().is_none());
        // Ask again, then explicitly choose background: only now is it dismissed.
        assert_eq!(
            windows.request_title_close(win, &running, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::ContinueInBackground, &running, &active),
            SendCloseResolution::DismissInBackground { origin: win }
        );
        // The resolution only authorizes hiding; the host immediately applies the
        // local hide (after the existing owned-pause check) to this exact origin.
        assert!(windows.dismiss(win));
        assert!(!windows.contains_window(win));
        assert!(windows.dismissed.contains_key(&(11, 1)));
        assert!(windows.close_pending().is_none());
        assert!(windows.pending_cancel().is_none());
        assert!(windows.cancel_accepted.is_none() && windows.cancel_blocked.is_none());
        // One-shot: neither answer can be replayed after consumption.
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::ContinueInBackground, &running, &active),
            SendCloseResolution::Stale(SendCancelRefusal::NoPending)
        );
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::CancelTransfer, &running, &active),
            SendCloseResolution::Stale(SendCancelRefusal::NoPending)
        );
        assert!(windows.pending_cancel().is_none());
        // A brand-new round still opens a fresh panel after the old one was hidden.
        let next = vec![adapter_fixture(11, 2)];
        assert_eq!(windows.reconcile(&next).len(), 1);
        assert!(windows.has_live_panels());
    }

    #[test]
    fn r25_close_ask_cancel_answer_only_opens_existing_keep_discard_confirmation() {
        for (choice, expected_discard) in [
            (cancel::Choice::KeepProgress, false),
            (cancel::Choice::DiscardPartial, true),
        ] {
            let active = vec![adapter_fixture(21, 1)];
            let facts = test_pause_facts(21, false);
            let win = cancel_window_for(&active);
            let mut windows = windows_with_active(&active);
            assert_eq!(
                windows.request_title_close(win, &facts, &active),
                SendTitleCloseOutcome::Ask
            );
            let opened =
                windows.resolve_close_ask(SendCloseDecision::CancelTransfer, &facts, &active);
            let SendCloseResolution::CancelConfirmationOpened { target } = opened else {
                panic!(
                    "cancel answer must hand over to the existing cancel confirmation: {opened:?}"
                );
            };
            assert_eq!(target.round_id, 1);
            // First answer alone cancels nothing: no core commit, no accepted/blocked
            // provenance, and the real progress panel is still mounted and live.
            assert!(windows.cancel_accepted.is_none());
            assert!(windows.cancel_blocked.is_none());
            assert!(windows.contains_window(win));
            assert!(windows.close_pending().is_none());
            let pending = windows.pending_cancel().expect("existing cancel ask bound");
            assert_eq!(pending.origin, win);
            assert_eq!(pending.target.round_id, 1);
            // While that confirmation is pending, × again is ignored and never hides.
            assert_eq!(
                windows.request_title_close(win, &facts, &active),
                SendTitleCloseOutcome::AlreadyPending
            );
            assert!(windows.contains_window(win));
            // Only the existing Keep/Discard confirmation calls the real closure, once.
            let mut calls = Vec::new();
            let outcome = windows.resolve_cancel_ask(choice, &facts, &active, |discard| {
                calls.push(discard);
                true
            });
            assert!(matches!(
                outcome,
                SendCancelOutcome::Accepted { discard, .. } if discard == expected_discard
            ));
            assert_eq!(calls, vec![expected_discard], "exactly one core call");
            assert!(windows.cancel_accepted.is_some());
            assert!(windows.pending_cancel().is_none());
            // Still no local hide/cancel by the close question: the panel retires
            // only from real telemetry/authority/generation lifecycle.
            assert!(windows.contains_window(win));
        }
    }

    #[test]
    fn r25_background_answer_respects_owned_pause_resume_and_never_resumes_remote_pause() {
        let active = vec![adapter_fixture(31, 2)];
        let win = cancel_window_for(&active);
        let running = test_pause_facts(31, false);
        let paused = test_pause_facts(31, true);

        // (a) This window initiated the pause. Asking changes nothing; the
        // existing owned-pause rule still restores exactly once before hiding.
        let mut owned = windows_with_active(&active);
        let intent = owned
            .pause_intent_for(win, &running, &active)
            .expect("pause intent");
        assert_eq!(intent.action, SendPauseAction::Pause);
        owned.note_owned_pause(&intent);
        assert_eq!(
            owned.request_title_close(win, &paused, &active),
            SendTitleCloseOutcome::Ask
        );
        assert!(
            owned.pause_owned.is_some(),
            "asking must not resume or clear ownership"
        );
        assert!(owned.contains_window(win));
        let view = owned.close_ask_view(&paused, &active).expect("view");
        assert_eq!(view.background, SendCloseBackground::ResumeOwnedPause);
        assert!(view.cancel_available);
        assert_eq!(
            owned.resolve_close_ask(SendCloseDecision::ContinueInBackground, &paused, &active),
            SendCloseResolution::DismissInBackground { origin: win }
        );
        assert!(owned.pause_owned.is_some());
        assert!(owned.dismiss_requires_resume(win, &paused, &active));
        // The host calls the existing rule again at hide time; simulate its single restore.
        let mut restored = 0usize;
        if owned.dismiss_requires_resume(win, &paused, &active) {
            restored += 1;
            owned.clear_owned_pause();
        }
        assert_eq!(restored, 1);
        assert!(owned.dismiss(win));
        assert!(owned.pause_owned.is_none());
        assert!(!owned.has_live_panels());
        assert!(owned.pending_cancel().is_none());

        // (b) Phone/remote pause is not owned by this window: background hides only.
        let mut remote = windows_with_active(&active);
        assert!(remote.pause_owned.is_none());
        assert_eq!(
            remote.request_title_close(win, &paused, &active),
            SendTitleCloseOutcome::Ask
        );
        let view = remote.close_ask_view(&paused, &active).expect("view");
        assert_eq!(view.background, SendCloseBackground::KeepPaused);
        assert!(
            view.cancel_available,
            "remote-paused send is still cancellable"
        );
        assert_eq!(
            remote.resolve_close_ask(SendCloseDecision::ContinueInBackground, &paused, &active),
            SendCloseResolution::DismissInBackground { origin: win }
        );
        assert!(!remote.dismiss_requires_resume(win, &paused, &active));
        assert!(remote.dismiss(win));
        assert!(remote.pause_owned.is_none());
        assert!(!remote.has_live_panels());

        // (c) Owned pause was recovered externally while the question was open.
        let mut recovered = windows_with_active(&active);
        recovered.note_owned_pause(&intent);
        assert_eq!(
            recovered.request_title_close(win, &paused, &active),
            SendTitleCloseOutcome::Ask
        );
        let view = recovered.close_ask_view(&running, &active).expect("view");
        assert_eq!(view.background, SendCloseBackground::ContinueRunning);
        assert!(
            recovered.pause_owned.is_none(),
            "seen-false ownership cleared"
        );
        assert_eq!(
            recovered.resolve_close_ask(SendCloseDecision::ContinueInBackground, &running, &active),
            SendCloseResolution::DismissInBackground { origin: win }
        );
        assert!(!recovered.dismiss_requires_resume(win, &running, &active));
        assert!(recovered.dismiss(win));
        assert!(recovered.pause_owned.is_none());

        // (d) Stale ownership can never authorize a resume while receive/cancel
        // facts forbid it; the view honestly says the pause will be kept.
        let blocked = SendingPauseFacts {
            receiving: true,
            ..paused
        };
        let mut guarded = windows_with_active(&active);
        guarded.note_owned_pause(&intent);
        assert_eq!(
            guarded.request_title_close(win, &blocked, &active),
            SendTitleCloseOutcome::Ask
        );
        let view = guarded.close_ask_view(&blocked, &active).expect("view");
        assert_eq!(view.background, SendCloseBackground::KeepPaused);
        assert!(!guarded.dismiss_requires_resume(win, &blocked, &active));
        guarded.observe_pause_facts(&blocked, &active);
        assert!(
            guarded.pause_owned.is_some(),
            "paused live ownership is not cleared by receive concurrency alone"
        );
        assert!(
            !guarded.dismiss_requires_resume(win, &blocked, &active),
            "receiving concurrently must refuse auto-resume even with stale owned provenance"
        );
        assert!(guarded.dismiss(win));
        assert!(guarded.pause_owned.is_none());
        assert!(!guarded.has_live_panels());
    }

    #[test]
    fn r25_close_ask_expires_without_action_on_retirement_stop_generation_or_cancel() {
        let active = vec![adapter_fixture(41, 7)];
        let win = cancel_window_for(&active);
        let facts = test_pause_facts(41, false);

        // Origin panel was hidden through another path.
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert!(windows.dismiss(win));
        assert!(windows.close_pending().is_none());
        assert!(!windows.has_live_panels());
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        windows.panels.clear();
        assert_eq!(
            windows.expire_close_ask(&facts, &active),
            Some(SendCancelRefusal::OriginClosed)
        );
        assert!(windows.close_pending().is_none());

        // Round is no longer active.
        let mut ended = active.clone();
        ended[0].end = Some(SendProgressEnd::TelemetryStopped);
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            windows.expire_close_ask(&facts, &ended),
            Some(SendCancelRefusal::RoundEnded)
        );
        assert!(windows.close_pending().is_none());
        assert!(
            windows.contains_window(win),
            "expiry only withdraws the question"
        );

        // A different/missing active round cannot answer for the bound target.
        let other = vec![adapter_fixture(41, 8)];
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            windows.expire_close_ask(&facts, &other),
            Some(SendCancelRefusal::RoundEnded)
        );
        assert!(windows.close_pending().is_none());

        // Lifecycle, generation, sending and cancellation facts each revoke it.
        let cases = [
            (
                SendingPauseFacts {
                    lifecycle_running: false,
                    ..facts
                },
                SendCancelRefusal::LifecycleNotRunning,
            ),
            (
                SendingPauseFacts {
                    lifecycle_generation: Some(42),
                    ..facts
                },
                SendCancelRefusal::GenerationMismatch,
            ),
            (
                SendingPauseFacts {
                    sending: false,
                    ..facts
                },
                SendCancelRefusal::NotSending,
            ),
            (
                SendingPauseFacts {
                    cancel_requested: true,
                    ..facts
                },
                SendCancelRefusal::AlreadyCancelling,
            ),
            (
                SendingPauseFacts {
                    cancelled: true,
                    ..facts
                },
                SendCancelRefusal::AlreadyCancelling,
            ),
        ];
        for (stale, expected) in cases {
            let mut windows = windows_with_active(&active);
            assert_eq!(
                windows.request_title_close(win, &facts, &active),
                SendTitleCloseOutcome::Ask
            );
            assert_eq!(windows.expire_close_ask(&stale, &active), Some(expected));
            assert!(windows.close_pending().is_none(), "{expected:?}");
            assert!(
                windows.resolve_close_ask(SendCloseDecision::ContinueInBackground, &facts, &active)
                    == SendCloseResolution::Stale(SendCancelRefusal::NoPending)
            );
        }

        // Already cancelling: × no longer asks, it is just the old local hide.
        for cancel_facts in [
            SendingPauseFacts {
                cancel_requested: true,
                ..facts
            },
            SendingPauseFacts {
                cancelled: true,
                ..facts
            },
        ] {
            let mut windows = windows_with_active(&active);
            assert_eq!(
                windows.request_title_close(win, &cancel_facts, &active),
                SendTitleCloseOutcome::DismissNow
            );
            assert!(windows.close_pending().is_none());
            assert!(windows.pending_cancel().is_none());
        }
        // Unknown/foreign windows never bind anything.
        let foreign = Window::named("not-a-send-progress-window");
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(foreign, &facts, &active),
            SendTitleCloseOutcome::DismissNow
        );
        assert!(windows.close_pending().is_none());
        assert!(windows.contains_window(win));
        // Reconcile with real retirement auto-clears the pending question.
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        let changes = windows.reconcile(&ended);
        assert_eq!(changes, vec![SendProgressWindowChange::Close(win)]);
        assert!(windows.close_pending().is_none());
        assert!(!windows.has_live_panels());
        // Accepted cancel provenance also revokes/ignores the close question.
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        windows.cancel_accepted = Some(windows.target_for(win).unwrap());
        assert_eq!(
            windows.expire_close_ask(&facts, &active),
            Some(SendCancelRefusal::AlreadyCancelling)
        );
        assert!(windows.close_pending().is_none());
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::DismissNow
        );
        assert!(windows.close_pending().is_none());
    }

    #[test]
    fn r25_close_ask_and_cancel_ask_supersede_each_other_and_blocked_cancel_stays_safe() {
        let active = vec![adapter_fixture(51, 3)];
        let facts = test_pause_facts(51, false);
        let win = cancel_window_for(&active);
        // Opening the real cancel confirmation (chip path) supersedes an open close ask.
        let mut windows = windows_with_active(&active);
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        let intent = windows
            .cancel_intent_for(win, &facts, &active)
            .expect("cancel chip intent");
        assert_eq!(windows.request_cancel(&intent, &facts, &active), Ok(()));
        assert!(
            windows.close_pending().is_none(),
            "only one confirmation may be pending"
        );
        assert!(windows.pending_cancel().is_some());
        assert!(windows.contains_window(win));
        // Its Continue consumes only the cancel ask; no close ask resurrects.
        assert_eq!(
            windows.resolve_cancel_ask(
                cancel::Choice::Continue,
                &facts,
                &active,
                |_| unreachable!()
            ),
            SendCancelOutcome::Continue
        );
        assert!(windows.pending_cancel().is_none() && windows.close_pending().is_none());
        assert!(windows.contains_window(win));

        // Core refused cancel: the round is blocked from cancelling but still live.
        let (mut blocked, win, _intent) = pending_cancel_fixture(&active, &facts);
        let outcome =
            blocked.resolve_cancel_ask(cancel::Choice::KeepProgress, &facts, &active, |_| false);
        assert!(matches!(outcome, SendCancelOutcome::RejectedByCore { .. }));
        assert!(blocked.cancel_blocked.is_some());
        assert!(blocked.contains_window(win));
        // × still asks, but the cancel side is unavailable and does nothing.
        assert_eq!(
            blocked.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        let view = blocked.close_ask_view(&facts, &active).expect("view");
        assert!(!view.cancel_available);
        assert_eq!(view.background, SendCloseBackground::ContinueRunning);
        assert_eq!(
            blocked.resolve_close_ask(SendCloseDecision::CancelTransfer, &facts, &active),
            SendCloseResolution::CancelUnavailable(SendCancelRefusal::CoreRejected)
        );
        assert!(blocked.close_pending().is_none());
        assert!(blocked.pending_cancel().is_none());
        assert!(blocked.cancel_accepted.is_none());
        assert!(blocked.cancel_blocked.is_some());
        assert!(
            blocked.contains_window(win),
            "unavailable cancel never hides the panel"
        );
        // Even a forged/replayed cancel decision cannot retry the blocked core call.
        assert_eq!(
            blocked.resolve_close_ask(SendCloseDecision::CancelTransfer, &facts, &active),
            SendCloseResolution::Stale(SendCancelRefusal::NoPending)
        );
        assert!(blocked.pending_cancel().is_none());
        // The background choice still safely hides only the local view.
        assert_eq!(
            blocked.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            blocked.resolve_close_ask(SendCloseDecision::ContinueInBackground, &facts, &active),
            SendCloseResolution::DismissInBackground { origin: win }
        );
        assert!(blocked.dismiss(win));
        assert!(!blocked.contains_window(win));
        assert!(blocked.pending_cancel().is_none());
    }

    #[test]
    fn r25_multi_active_rounds_keep_background_hide_per_window_and_never_authorize_cancel() {
        let active = vec![adapter_fixture(61, 1), adapter_fixture(61, 2)];
        let facts = test_pause_facts(61, false);
        let win_one = Window::named(("cpui-send-progress", 61u64, 1u64));
        let win_two = Window::named(("cpui-send-progress", 61u64, 2u64));
        let mut windows = windows_with_active(&active);
        assert_eq!(windows.panels.len(), 2);
        assert!(windows.contains_window(win_one) && windows.contains_window(win_two));
        // Future fan-out / overlapping rounds: × on a real active round still asks
        // instead of silently skipping confirmation. Only one question is held at
        // a time; a second window’s × is ignored without hiding anything.
        assert_eq!(
            windows.request_title_close(win_two, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            windows.request_title_close(win_one, &facts, &active),
            SendTitleCloseOutcome::AlreadyPending
        );
        assert!(windows.contains_window(win_one) && windows.contains_window(win_two));
        let view = windows.close_ask_view(&facts, &active).expect("view");
        assert_eq!(view.background, SendCloseBackground::ContinueRunning);
        assert!(
            !view.cancel_available,
            "cancel needs the unique active round"
        );
        // Cancel side cannot act on ambiguous ownership; it neither calls nor hides.
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::CancelTransfer, &facts, &active),
            SendCloseResolution::CancelUnavailable(SendCancelRefusal::NotUniqueActive)
        );
        assert!(windows.pending_cancel().is_none());
        assert!(windows.contains_window(win_one) && windows.contains_window(win_two));
        // Background answer on the asked exact window hides only that one.
        assert_eq!(
            windows.request_title_close(win_two, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::ContinueInBackground, &facts, &active),
            SendCloseResolution::DismissInBackground { origin: win_two }
        );
        assert!(windows.dismiss(win_two));
        assert!(!windows.contains_window(win_two));
        assert!(windows.contains_window(win_one));
        assert!(windows.pause_owned.is_none());
        // The remaining round gets its own independent question.
        assert_eq!(
            windows.request_title_close(win_one, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        let pending = windows.close_pending().expect("second ask");
        assert_eq!(pending.origin, win_one);
        assert_eq!(pending.target.round_id, 1);
        assert!(
            !windows
                .close_ask_view(&facts, &active)
                .unwrap()
                .cancel_available
        );
        assert_eq!(
            windows.resolve_close_ask(SendCloseDecision::ContinueInBackground, &facts, &active),
            SendCloseResolution::DismissInBackground { origin: win_one }
        );
        assert!(windows.dismiss(win_one));
        assert!(!windows.has_live_panels());
        assert!(windows.pending_cancel().is_none() && windows.pause_owned.is_none());
        // The remaining live round still exists in the real facts; hiding one
        // view never dismissed, paused or cancelled the real transfer.
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(SendProgressSnapshot::is_active));
    }

    #[test]
    fn r25_cpui_child_first_parent_close_probe_keeps_open_confirmations_and_panels_intact() {
        // CPUI asks a parent’s children before the parent when the progress window
        // itself is being closed. The dialog close handlers therefore only agree
        // to native close without mutating model state; the parent probe below
        // must then see the still-pending confirmation and refuse native close.
        let active = vec![adapter_fixture(71, 1)];
        let facts = test_pause_facts(71, false);
        let win = cancel_window_for(&active);
        let mut windows = windows_with_active(&active);

        // Case 1: the “取消传输 / 后台继续传输” confirmation is open.
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
        let before = windows.close_pending().cloned().expect("close ask pending");
        // Deferred child handler agreed to native close, state untouched. Then the
        // parent × probe runs request_title_close and must be refused (false).
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::AlreadyPending
        );
        assert_eq!(
            windows.close_pending(),
            Some(&before),
            "pending ask unchanged"
        );
        assert!(windows.contains_window(win), "progress panel never hidden");
        assert!(windows.pending_cancel().is_none() && windows.cancel_accepted.is_none());
        assert!(windows.pause_owned.is_none());
        // A real own-titlebar × of only the dialog lets CPUI remove it; update
        // sees the still-pending ask but no native window and calls this abandon.
        assert!(windows.abandon_close_ask());
        assert!(windows.contains_window(win));
        assert!(windows.cancel_accepted.is_none() && windows.cancel_blocked.is_none());

        // Case 2: the existing Keep/Discard cancel confirmation is open.
        let intent = windows
            .cancel_intent_for(win, &facts, &active)
            .expect("cancel chip intent");
        assert_eq!(windows.request_cancel(&intent, &facts, &active), Ok(()));
        let before = windows
            .pending_cancel()
            .cloned()
            .expect("cancel ask pending");
        // Parent × while this child is open: child probe returns true deferred;
        // parent sees AlreadyPending and refuses native close.
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::AlreadyPending
        );
        assert_eq!(windows.pending_cancel(), Some(&before));
        assert!(
            windows.close_pending().is_none(),
            "no second confirmation opened"
        );
        assert!(windows.contains_window(win));
        assert!(windows.cancel_accepted.is_none() && windows.pause_owned.is_none());
        // Real own-titlebar × of only the cancel dialog: runner removes it, then
        // sync_send_cancel_dialog consumes the ask exactly like Continue (abandon
        // only: no control call, no accepted/blocked provenance, pause untouched).
        assert!(windows.abandon_cancel_ask());
        assert!(windows.pending_cancel().is_none());
        assert!(windows.contains_window(win));
        assert!(windows.cancel_accepted.is_none() && windows.cancel_blocked.is_none());
        // The round remains fully live and can still open a fresh question later.
        assert_eq!(
            windows.request_title_close(win, &facts, &active),
            SendTitleCloseOutcome::Ask
        );
    }
}
