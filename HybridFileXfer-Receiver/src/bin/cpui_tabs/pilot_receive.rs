//! Read-only receive-window runtime adapter for the locked tabbed baseline.
//!
//! This module turns existing per-session receiver telemetry into one
//! super::transfer::TransferSnapshot per active receive round. It owns no engine,
//! window, timer, network, protocol, queue or control state. It never cancels,
//! pauses, resumes, acknowledges or deletes anything, and it never touches
//! pending/send state or the control/cancel flags.
//!
//! Identity
//! --------
//! * A window belongs to the exact session key supplied by EngineLifecycle
//!   (ADB serial, ip:port, ...). Keys are never trimmed, lowercased or shortened.
//! * Every key has its own operation-round counter. The public OperationId is
//!   OperationId::from_parts(session_key, round); a late record or a new round
//!   can therefore never reuse an older visible operation id.
//! * Rounds are recovered read-only from cumulative telemetry regression. The
//!   engine exposes no round generation on ProgressState, so an unobservable
//!   reset that produces an identical/non-regressed stamp cannot be told apart
//!   from a continuation. This adapter then conservatively keeps the old id; it
//!   never invents a completed round or a success.
//!
//! What is projected
//! -----------------
//! Only existing receiver::progress_for(key) receive telemetry is read in
//! production: ProgressState::snapshot(), received_bytes(), and segments().
//! The display snapshot contains file name/total, byte progress capped at 99%,
//! normalized real segment widths/fills (or one overall segment when the
//! telemetry has no segment breakdown yet), and presentation-only speed data:
//! * r11 unified display speed: the real receiver increments received_bytes
//!   only on whole 1 MiB block completion, so per-frame/short-window rates are
//!   bursty. One causal EMA (tau=350ms) of real byte throughput over an
//!   1800ms-or-older rolling anchor now drives the header overall speed,
//!   curve_speed/speed_text/ETA, the black guide and each sampled point's
//!   height in the live receive rate history. It is presentation-only
//!   smoothing from the caller's monotonic Instant; raw bytes/progress/rows are
//!   never altered, interpolated into telemetry, or extrapolated. Block-gap
//!   stall grace is 1250ms (still far below the 4s hard-zero bound).
//! * Collapsed-bar flow is presentation-only. While the round is Running, its
//!   bytes are not stalled, the file is not raw-complete and real overall_speed
//!   is strictly above 0.5 B/s, flow_on is true and flow advances from the
//!   caller's monotonic dt: locked Slint/WPF geometry of a 100px band moving at
//!   200px/s from outside the left edge to outside the right edge of the
//!   actually filled bar, then a 1s pause before repeating. The first sample,
//!   stalls, zero/slow speed and raw completeness emit flow_on=false, flow=0
//!   and never fabricate a lit band. Flow never changes rates, ETA, percent or
//!   terminal state.
//! * The expanded RECEIVE speed chart is a live rate history, never a progress
//!   fill: a bounded list of causal points sampled about every 40ms from the
//!   same robust display rate. X is a fixed 30s rolling active-transfer clock
//!   (it grows left to right, then scrolls); paused wall time never advances
//!   it. Y uses one fixed render scale for the whole round: 64 MiB/s full
//!   scale with a square-root response into the drawable band. Nothing is
//!   auto-scaled or locked to a warm-up/later peak, so the same real rate
//!   always has the same height and a drop from an early high rate to a low
//!   limited rate stays clearly above the baseline. This is presentation only:
//!   no speed claim and no change to bytes/progress/rows.
//! * A point is appended only after a real measurable byte window has updated
//!   the causal display rate (never before, on a pause, or after raw
//!   completion). During a stall the already-established curve records the
//!   display speed actually falling to zero; no new zero history is invented
//!   before the first real rate exists. Pause freezes the curve, its clock and
//!   all retained points exactly; only the guide returns to baseline and the
//!   view paints the paused area in warning colour. Resume appends nothing
//!   until post-resume bytes are measurable again.
//! * The black guide line/text follows the same robust display rate (rounded
//!   for display). Before the first real measured rate it stays at baseline.
//!   The chart never reads byte progress as a speed height, and completing a
//!   file appends no synthetic final point.
//! * Detail/header text and speed_text both format the same robust display
//!   rate; ETA uses it and is unknown while warming up, stalled, paused, or
//!   raw-complete without receipt. Per-owner rows remain independent ~900ms
//!   cumulative deltas so an idle channel stays 0 KB/s and active rows sum to
//!   the same real aggregate throughput in steady state.
//! * After received_bytes has not advanced for SPEED_STALL_AFTER, curve speed is
//!   zero, the display guide returns to baseline, ETA is unknown and overall
//!   speed decays exponentially with SPEED_STALL_DECAY_TAU. At
//!   SPEED_STALL_ZERO_AFTER since last real growth the tail is hard-zeroed.
//!   Already recorded samples keep their measured height and only scroll out
//!   by age; while the curve is established, new samples record the lower
//!   decaying display rate. Real growth resumes cleanly.
//! * Speed/area are presentation of one aggregate session/round rolling rate;
//!   detail rows below are the separately attributed per-owner bytes/rates.
//!   No channel speed, row, or fake telemetry sample is fabricated here.
//!   Pause/failure/tunnel details otherwise remain outside this adapter.
//! * Detail rows are per real channel owner, never per layout run. Production
//!   reads the additive ProgressState::owner_block_progress(): raw owners[]
//!   runs, unknown gaps backfilled by neighbour, same-owner runs compressed,
//!   then cumulative blocks/bytes per responsibility owner BEFORE adjacent
//!   completed runs merge into a mixed u8::MAX segment. Each physical channel
//!   (and OWNER_RESUMED=254) therefore gets one cumulative row across all its
//!   disjoint responsibility runs, including completed runs the interval bar
//!   has already merged. The bar still uses segments() unchanged, where
//!   u8::MAX is only geometry for unowned space or merged completed runs.
//!   Truly unowned u8::MAX space is excluded from every row and never split or
//!   copied into physical rows, so rows never exceed overall total/done.
//!   Legacy injected samples without that responsibility table fall back to
//!   summing their visible attributable segments by owner once; production
//!   reads always use the core cumulative table.
//!
//! Delivery is NOT inferred
//! ------------------------
//! * A percent, byte total, full progress bar or chart fill never sets Done,
//!   Failed, ended_by_cancel or any success text. Every emitted block is
//!   OpState::Running with percent at most UNVERIFIED_PERCENT_CAP.
//! * Lifecycle Stopping/Stopped, a non-Connected EngineState, a telemetry reset,
//!   or an observed new-round regression retires the window with only an
//!   explicit RetireReason. Retirement is not success. This telemetry monitor
//!   never produces a verified receipt: authoritative terminal snapshots are
//!   overlaid by the host through `pilot_receive_receipts::ReceiptHost`, using
//!   only the real generation's publisher events.
//! * While Running/Connected, raw bytes reaching the total remain displayed as
//!   Running at 99% until telemetry clears or the round is retired. That lets a
//!   verification phase keep the panel up without claiming delivery.
//!
//! Stale/late records
//! ------------------
//! PROGRESS_MAP is process-global and its per-device entries outlive rounds.
//! The monitor therefore keeps a fingerprint baseline for every key it has seen.
//! A baseline is refreshed on every non-Connected/Stopping/Stopped sample and
//! when a worker generation changes. Data only opens a window after a valid
//! stamp differs from that baseline (or after an observed reset); the first-ever
//! valid observation is treated as a baseline, not proof of a new round. Late
//! mutations while Stopping/Stopped are ignored and absorbed into the baseline,
//! so a restart cannot replay them. A freshly started process shows normal
//! moving progress from the next changed sample onward.
//!
//! Host contract
//! -------------
//! Call sample on the UI tick (it uses Instant::now()). sample_at accepts a
//! host monotonic Instant; sample_with keeps its previous injected-telemetry
//! signature; sample_with_at adds injected time for deterministic tests, with
//! no sleeping or clock reads. A backward timestamp is clamped to the newest
//! observed Instant. Display returned active snapshots and close windows named
//! in retired. A host may copy a snapshot and adjust presentation-only details /
//! title_suffix / screen_h; it must keep session_key, round and operation_id as
//! the window identity. The production sample uses progress_for, which lazily
//! creates an empty ProgressState entry for a new key; nothing in the telemetry
//! itself is written or reset by this module.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use hfx_receiver::engine::EngineState;
use hfx_receiver::receiver::{self, OwnerBlockProgress, XferSeg};

use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::transfer::{
    ChannelRow, OpState, OperationId, TransferOp, TransferSegment, TransferSnapshot,
};

/// Highest displayed percentage while no authoritative success evidence exists.
pub const UNVERIFIED_PERCENT_CAP: u8 = 99;

/// r10/r11: real receiver telemetry advances only when a whole 1 MiB block is
/// written. At a few MB/s one block per active channel can be ~1s apart, so a
/// 300ms byte anchor aliases blocks into dense 0 <-> burst needles. Both the
/// header overall speed and the curve/guide/area display now use one causal
/// delivery estimate over a much longer byte window (at least this old).
pub const SPEED_CURVE_ANCHOR_AGE: Duration = Duration::from_millis(1800);
/// Time constant of the causal display EMA applied to that long-window real
/// byte throughput. It damps residual burst/subsampling ripple while still
/// showing real per-device limit changes within roughly two seconds. This is
/// presentation smoothing only: raw received_bytes, progress, percentages and
/// per-owner cumulative rows are never altered or extrapolated.
pub const SPEED_DISPLAY_TAU: Duration = Duration::from_millis(350);
/// Old samples older than this are dropped from the short-term rolling window.
pub const SPEED_CURVE_HISTORY: Duration = Duration::from_secs(2);
/// Minimum interval between speed-curve bin publications.
pub const SPEED_CURVE_INTERVAL: Duration = Duration::from_millis(40);
/// Once real received bytes have not advanced for longer than this, the
/// default policy treats the transfer as stalled: displayed curve speed falls
/// to zero, ETA becomes unknown, and the overall speed decays exponentially.
/// r11: must cover the normal gap between whole-block completions of active
/// channels (r10: three active channels at ~1.1 MiB/s each, ~0.91s between
/// clustered bursts). A 500ms grace falsely stalled inside every burst gap
/// and drove guide/area toward zero between bursts; 1250ms still reacts to a
/// genuine stall while leaving the 4s hard-zero bound below unchanged.
pub const SPEED_STALL_AFTER: Duration = Duration::from_millis(1250);
/// Exponential time constant for overall-speed decay after SPEED_STALL_AFTER.
pub const SPEED_STALL_DECAY_TAU: Duration = Duration::from_millis(350);
/// Hard upper bound, measured from the last real received-byte growth, after
/// which overall speed is reported as exactly zero. Exponential decay is only
/// an estimate and approaches zero asymptotically; without this cutoff a very
/// stale tail could still round to a few fabricated B/s in the detail line.
pub const SPEED_STALL_ZERO_AFTER: Duration = Duration::from_secs(4);
/// Minimum overall speed (bytes/s) kept before snapping the decayed value to zero.
pub const SPEED_DECAY_FLOOR: f64 = 0.5;

/// Locked Slint per-channel rate refresh cadence (gui_slint.rs:1861-1889).
const ROW_RATE_SAMPLE_INTERVAL: Duration = Duration::from_millis(900);
/// Locked lower bound for the measured interval between two row rate samples.
const ROW_RATE_MIN_DT_SECS: f32 = 0.2;
/// Locked display floor: at or below 0.05 B/s a row reads "0 KB/s".
const ROW_RATE_ZERO_FLOOR_BPS: f32 = 0.05;
/// Locked completion threshold for a channel row's rate text (filled >= .999).
const ROW_DONE_FILLED: f32 = 0.999;
/// Visible time span of the live receive rate chart. Fixed for the round: the
/// newest sample at the right edge is always the live measured rate.
pub const SPEED_CURVE_WINDOW: Duration = Duration::from_secs(30);
/// Hard upper bound on retained receive rate samples. At the 40ms publish
/// cadence a 30s window holds at most 750; the cap is a defensive memory bound.
const RECEIVE_CURVE_MAX_POINTS: usize = 768;
/// Hard upper bound on retained progress-positioned rate samples for the
/// displayed receive chart. Unlike the rolling 30s time history above, the
/// progress curve keeps the whole round's measured speed profile (one sample
/// per publish cadence) so the green area spans completed progress from the
/// start up to the real current fraction; a 2 GiB/s round can run minutes, 2048
/// points covers ~80s at 40ms cadence and stays small and bounded.
const RECEIVE_PROGRESS_CURVE_MAX_POINTS: usize = 2048;
/// Fixed full-scale receive rate of the chart, a render scale only (never a
/// speed claim or an adaptive maximum). 64 MiB/s covers typical multi-channel
/// phone receive rates; higher real rates saturate at the top of the band and
/// are still shown honestly by the speed text/rows. The square-root response
/// keeps low real rates visibly above the baseline after a fast start.
pub const RECEIVE_CURVE_FULL_SCALE_BPS: f32 = 64.0 * 1024.0 * 1024.0;

/// Width of the collapsed-bar glow band in logical pixels (locked Slint
/// XferOperation `band-w`, copied from WPF PART_GlowRect).
pub const FLOW_BAND_PX: f32 = 100.0;
/// Clockwise sweep speed of that band, logical px per second.
pub const FLOW_SPEED_PX_S: f32 = 200.0;
/// Idle pause after one complete sweep before the band starts again.
pub const FLOW_PAUSE_S: f32 = 1.0;
/// Inner logical width of the CPUI collapsed bar: 460px window - 2*26px
/// padding - 2*1px border. Flow is normalized against this track.
pub const FLOW_BAR_PX: f32 = 406.0;
/// Locked Slint OpTrack::frame lights the band only when displayed overall
/// speed is strictly greater than 0.5 B/s (and again requires real growth).
pub const FLOW_MIN_SPEED_BPS: f64 = 0.5;

const CURVE_VIEW_WIDTH: f32 = 1000.0;
const CURVE_BODY_HEIGHT: f32 = 76.0;
/// Idle/not-yet-measured guide baseline (one pixel above bottom).
const CHART_BASELINE_Y: f32 = CURVE_BODY_HEIGHT - 1.0;
/// Highest drawable speed height of the receive chart band.
const CHART_TOP_Y: f32 = 24.0;
const SPEED_READY_BYTES_PER_SEC: f32 = 1024.0;

/// Plain read-only sample of one session's existing receive telemetry.
///
/// The production reader fills every field from ProgressState. Tests can build
/// samples directly without creating global progress entries or real receivers.
/// session_bytes is ProgressState.snapshot().3 (includes the resumed baseline);
/// received_bytes is ProgressState::received_bytes() (new bytes only).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReceiveSample {
    pub path: String,
    pub done: u64,
    pub total: u64,
    pub session_bytes: u64,
    pub received_bytes: u64,
    pub files_started: u64,
    pub segments: Vec<XferSeg>,
    /// Read-only channel names indexed by receiver channel number (owner),
    /// captured from ProgressState::channel_name(i). A missing/None/empty
    /// entry is shown as the fallback "通道 N"; it never creates a row by
    /// itself. Rows come only from real attributable owners in
    /// `owner_progress`; u8::MAX aggregate/unassigned blocks are never rows.
    pub channel_names: Vec<Option<String>>,
    /// Authoritative read-only responsibility-run totals from
    /// ProgressState::owner_block_progress() for the same primary/fallback
    /// file as `segments`: one entry per real responsible owner, sorted by
    /// owner, disjoint filled+unfilled blocks/bytes, excluding truly unowned
    /// 255. Production always fills Some (possibly empty for all-unowned or the
    /// MAX_RUNS fallback). None means an injected legacy sample supplied no
    /// cumulative table; rows then aggregate visible attributable segments by
    /// owner once as a conservative fallback.
    pub owner_progress: Option<Vec<OwnerBlockProgress>>,
    /// Real effective pause state at read time (receiver::control::paused(),
    /// which also carries a synced phone-side pause). Pure tests default false.
    pub paused: bool,
}

impl ReceiveSample {
    /// A sample can be displayed only when it names a file with positive size.
    /// Zero bytes done is readable (round just registered); path empty or total
    /// zero is not active progress.
    pub fn is_readable(&self) -> bool {
        !self.path.is_empty() && self.total > 0
    }
}

/// Why a previously active receive window stopped being emitted.
/// None of these reasons means the files were delivered or verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetireReason {
    /// Receiver telemetry became empty/reset, or the injected source disappeared.
    TelemetryCleared,
    /// The lifecycle is Running but this key is absent or not EngineState::Connected.
    ConnectionLost,
    /// Lifecycle is Stopping or Stopped. Late records are ignored, not success.
    LifecycleNotRunning,
    /// A different engine worker generation appeared without an observed retire.
    GenerationChanged,
    /// Cumulative counters regressed, revealing a new receive round on this key.
    NewRoundObserved,
}

/// One active window projection. operation_id is also snapshot.ops[0].id.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveReceive {
    pub session_key: String,
    pub round: u64,
    pub operation_id: OperationId,
    pub snapshot: TransferSnapshot,
}

/// One window retired during this sample. The host should close/hide it without
/// showing a success terminal state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredReceive {
    pub session_key: String,
    pub round: u64,
    pub operation_id: OperationId,
    pub reason: RetireReason,
}

/// Result of one monitor sample. active is sorted by exact session key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReceiveFrame {
    pub active: Vec<ActiveReceive>,
    pub retired: Vec<RetiredReceive>,
}

impl ReceiveFrame {
    pub fn active_for(&self, session_key: &str) -> Option<&ActiveReceive> {
        self.active.iter().find(|a| a.session_key == session_key)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TelemetryStamp {
    path: String,
    done: u64,
    total: u64,
    session_bytes: u64,
    received_bytes: u64,
    files_started: u64,
}

impl TelemetryStamp {
    fn from_sample(sample: &ReceiveSample) -> Self {
        Self {
            path: sample.path.clone(),
            done: sample.done,
            total: sample.total,
            session_bytes: sample.session_bytes,
            received_bytes: sample.received_bytes,
            files_started: sample.files_started,
        }
    }

    /// Within one receive round these cumulative counters never decrease. done
    /// alone is not used: the primary file may switch inside the same round.
    fn regressed_from(&self, previous: &Self) -> bool {
        self.session_bytes < previous.session_bytes
            || self.received_bytes < previous.received_bytes
            || self.files_started < previous.files_started
    }
}

struct Motion {
    overall_speed: f64,
    curve_speed: f32,
    stalled: bool,
    guide_y: f32,
    /// Visible live receive rate history in the 1000x76 viewbox, x = fixed
    /// rolling active-time window, y = fixed render scale of measured rate.
    curve: Vec<(f32, f32)>,
    /// Collapsed-bar glow gate and normalized centre for this sample.
    flow_on: bool,
    flow: f32,
}

/// One immutable causal receive-rate sample. `clock` is active transfer time
/// in seconds since this meter (or its last severe-rollback reset) started;
/// paused wall time never advances it. `y` is the fixed-scale chart height of
/// the display rate at that real measurement. X is derived from the clock
/// against the rolling window, so older points scroll left but their heights
/// are never rewritten or auto-rescaled.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RatePoint {
    clock: f32,
    y: f32,
}

/// Stable semantic identity of one displayed channel row for rate sampling.
/// `owner` identifies the physical channel (or OWNER_RESUMED) whose disjoint
/// segments are aggregated into that one row. File position is deliberately
/// not part of the key: when the same owner's segments are split or merged
/// again, its aggregate completed-byte growth still belongs to this same row,
/// while a different owner can never charge or inherit that growth. u8::MAX is
/// never a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RowRateKey {
    owner: u8,
}

impl RowRateKey {
    fn new(owner: u8) -> Self {
        debug_assert!(
            is_channel_row_owner(owner),
            "u8::MAX aggregate/unassigned segments are not channel rows"
        );
        Self { owner }
    }
}

/// Presentation-only speed/curve history for one active receive round. Time is
/// always supplied by the caller; nothing here sleeps, reads a clock or writes
/// telemetry. A new round gets a new meter, so old rates/history never leak in.
#[derive(Debug)]
struct SpeedMeter {
    last_received: u64,
    last_growth_at: Instant,
    last_frame_at: Option<Instant>,
    overall_speed: f64,
    curve_window: Vec<(Instant, u64)>,
    curve_last_publish: Option<Instant>,
    /// Actual progress seen on the previous frame (for severe rollback reset).
    curve_last_progress: f32,
    /// Active transfer time of the receive chart clock in seconds. It advances
    /// only on running, non-complete frames by the clamped monotonic frame
    /// delta; pause and raw completion freeze it exactly.
    curve_clock: f32,
    /// True once a real measurable positive display rate has produced the
    /// first point. Before that the chart stays empty/baseline.
    curve_started: bool,
    /// Bounded immutable causal rate samples of this round (rolling time window,
    /// retained for diagnostics/live-rate history and existing speed tests).
    curve_points: VecDeque<RatePoint>,
    /// Measured rate history positioned by real completed progress (x =
    /// fraction * 1000, y = fixed-scale speed), never by elapsed time. The
    /// displayed receive chart uses this curve so the solid area and backdrop
    /// can never look 100% full while bytes are still missing.
    curve_progress: VecDeque<(f32, f32)>,
    /// Seconds into the current sweep + pause cycle of the collapsed-bar
    /// glow. Presentation only; a new round gets a new meter at zero.
    flow_phase: f32,
    /// True while the newest observed frame was projected as paused.
    paused_frame: bool,
    /// Per-row rate sampler: path whose layout the samples describe.
    row_path: String,
    /// Aggregated completed bytes of displayed rows at the previous ~0.9s
    /// sample, keyed by owner. One entry per displayed row; u8::MAX absent.
    row_rate_prev: BTreeMap<RowRateKey, u64>,
    /// Most recently measured real bytes/s of each displayed owner's total
    /// completed bytes (absent/zero when it did not grow).
    row_rates: BTreeMap<RowRateKey, f32>,
    /// Monotonic time of the previous row-rate sample.
    row_rate_at: Option<Instant>,
}

impl SpeedMeter {
    fn new(now: Instant, received: u64) -> Self {
        Self {
            last_received: received,
            last_growth_at: now,
            last_frame_at: None,
            overall_speed: 0.0,
            curve_window: Vec::new(),
            curve_last_publish: None,
            curve_last_progress: 0.0,
            curve_clock: 0.0,
            curve_started: false,
            curve_points: VecDeque::new(),
            curve_progress: VecDeque::new(),
            flow_phase: 0.0,
            paused_frame: false,
            row_path: String::new(),
            row_rate_prev: BTreeMap::new(),
            row_rates: BTreeMap::new(),
            row_rate_at: None,
        }
    }

    /// Severe rollback only (or defensive counter regression): the sampled rate
    /// history, its clock and row-rate baselines all belong to the discarded
    /// history and are cleared. A normal low rate/stall/pause never calls this.
    fn reset_curve_history(&mut self) {
        self.curve_window.clear();
        self.curve_last_publish = None;
        self.curve_last_progress = 0.0;
        self.curve_clock = 0.0;
        self.curve_started = false;
        self.curve_points.clear();
        self.curve_progress.clear();
        self.row_path.clear();
        self.row_rate_prev.clear();
        self.row_rates.clear();
        self.row_rate_at = None;
    }

    /// Consumes one already-accepted, readable telemetry sample of this round.
    /// received is ProgressState::received_bytes (new bytes; never the resumed
    /// baseline), so speed reflects actual newly received payload only.
    /// bar_fill is the same sum(span * filled) the collapsed bar draws (0..=1);
    /// it only sizes the presentation-only glow sweep. `paused` is the real
    /// effective pause state; a paused frame freezes presentation and never
    /// samples, decays, expands/shrinks the range, or turns into a terminal.
    fn observe(
        &mut self,
        now: Instant,
        received: u64,
        fraction: f32,
        bar_fill: f32,
        raw_complete: bool,
        paused: bool,
    ) -> Motion {
        // Monotonic clock guard: an injected timestamp older than the newest one
        // already observed is clamped to it. Elapsed time can be zero, never
        // negative, and a backward tick cannot poison the next forward delta.
        let now = self.last_frame_at.map_or(now, |previous| previous.max(now));
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut dt_frame = self.last_frame_at.map_or(Duration::ZERO, |previous| {
            now.saturating_duration_since(previous)
        });
        self.last_frame_at = Some(now);

        // Defensive monotonic-byte fallback. The monitor normally allocates a
        // fresh meter when cumulative telemetry regresses (new round).
        if received < self.last_received {
            self.last_received = received;
            self.last_growth_at = now;
            self.overall_speed = 0.0;
            self.reset_curve_history();
        }

        // Coming back from one or more paused frames: the pause wall time is
        // not transfer idle time and not transfer elapsed time. Re-anchor both
        // the rate windows and the stall grace at the resume boundary while
        // keeping the frozen real overall speed. Paused time therefore can
        // never cause a >4s stall hard-zero, a decayed dip, or a catch-up spike.
        let resumed_from_pause = self.paused_frame && !paused;
        if resumed_from_pause {
            self.paused_frame = false;
            dt_frame = Duration::ZERO;
            self.last_received = received;
            self.last_growth_at = now;
            self.curve_window.clear();
            self.curve_last_publish = Some(now);
            // Row rates restart their ~0.9s measurement window at the resume
            // boundary; the previous byte baseline came from pause frames.
            self.row_rate_at = Some(now);
        }

        // Severe same-round progress rollback (for example the primary file
        // changes from a nearly complete one to a new small one) discards the
        // old curve history, as the locked Slint sampler does. Round counter
        // regression is handled earlier by the monitor with a fresh meter.
        // This is evaluated on paused frames too: it is the only thing besides
        // a new round that may unlock/reset the committed history.
        if self.curve_last_progress - fraction > 0.25 && fraction < 0.10 {
            self.reset_curve_history();
        }
        self.curve_last_progress = fraction;

        if paused {
            self.paused_frame = true;
            // Absorb whatever value the read-only counter currently holds into
            // the measurement anchors. No byte received before/during the pause
            // boundary is credited as a new rate sample.
            self.last_received = received;
            self.last_growth_at = now;
            // overall_speed is deliberately frozen: no EMA update and no stall
            // decay/zero (a pause is not a stall).
            self.curve_window.clear();
            // Cadence marker only: the first resumed sample must wait for real
            // post-resume elapsed time, never count paused wall time. The
            // chart's active clock, retained points and last publish time do
            // not otherwise change: a paused frame is a complete chart freeze
            // and never appends a point or a horizontal closure column.
            self.curve_last_publish = Some(now);
            // Only the current-rate guide/label drops to the idle baseline;
            // the recorded rate history stays exactly as measured.
            let guide_y = chart_rate_y(0.0);
            let curve = self.visible_curve();
            return Motion {
                overall_speed: self.overall_speed,
                curve_speed: 0.0,
                stalled: false,
                guide_y,
                curve,
                flow_on: false,
                flow: 0.0,
            };
        }

        let resumed_after_stall =
            now.saturating_duration_since(self.last_growth_at) > SPEED_STALL_AFTER;
        let grew = received > self.last_received;
        if grew {
            self.last_growth_at = now;
            if resumed_after_stall {
                // Restart from the real resume point: do not blend bytes from
                // before the stall with the idle interval just elapsed. The
                // first measurable post-stall window initializes the display
                // estimate directly from real new bytes.
                self.overall_speed = 0.0;
                self.curve_window.clear();
            }
        }
        self.last_received = received;
        let stalled_for = now.saturating_duration_since(self.last_growth_at);
        let stalled = stalled_for > SPEED_STALL_AFTER;

        // Long-window causal delivery rate from the real monotonic byte
        // counter. Newest sample at least SPEED_CURVE_ANCHOR_AGE old (1800ms),
        // or the oldest available sample while still warming up. Unlike the
        // old ~300ms anchor this spans several whole-block completions, so
        // clustered/bursty 1 MiB arrivals no longer alias into 0 <-> spike.
        self.curve_window.push((now, received));
        while self
            .curve_window
            .first()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > SPEED_CURVE_HISTORY)
        {
            self.curve_window.remove(0);
        }
        let anchor = self
            .curve_window
            .iter()
            .rev()
            .find(|(t, _)| now.saturating_duration_since(*t) >= SPEED_CURVE_ANCHOR_AGE)
            .copied()
            .unwrap_or_else(|| *self.curve_window.first().unwrap_or(&(now, received)));
        let curve_elapsed = now.saturating_duration_since(anchor.0).as_secs_f64();
        // Real elapsed time is required before a sample is publishable; a
        // zero-elapsed/just-resumed tick never creates a fake zero or spike.
        let curve_measurable = curve_elapsed > 0.05;
        let raw_window_rate = if curve_measurable {
            (received.saturating_sub(anchor.1) as f64 / curve_elapsed).max(0.0)
        } else {
            0.0
        };

        // One robust display speed drives header detail, black guide/label,
        // ETA, collapsed flow, the guide and the live sampled receive history. It is a causal
        // EMA of the long-window real throughput above (tau=350ms).
        //  * First real positive measurement initializes directly (no slow
        //    ramp from zero at transfer start or after a hard reset/stall).
        //  * Zero windows during normal block gaps pull it only gradually;
        //    with the 1250ms grace they never zero it inside a burst gap.
        //  * Paused frames returned earlier and never reach this code; the
        //    preserved estimate resumes from its real pre-pause value.
        //  * Raw received_bytes/progress/rows are untouched by this filtering.
        if curve_measurable && !stalled {
            if self.overall_speed <= 0.0 {
                if raw_window_rate > 0.0 {
                    self.overall_speed = raw_window_rate;
                }
            } else {
                let tau = SPEED_DISPLAY_TAU.as_secs_f64();
                let alpha = if tau > 0.0 {
                    1.0 - (-dt_frame.as_secs_f64() / tau).exp()
                } else {
                    1.0
                };
                self.overall_speed += alpha * (raw_window_rate - self.overall_speed);
                if self.overall_speed < SPEED_DECAY_FLOOR {
                    self.overall_speed = 0.0;
                }
            }
        }
        if stalled {
            if stalled_for >= SPEED_STALL_ZERO_AFTER {
                // Reliable wall-time bound: no real payload growth for this long
                // means the decayed tail is no longer a displayed estimate.
                self.overall_speed = 0.0;
            } else {
                let tau = SPEED_STALL_DECAY_TAU.as_secs_f64();
                let decay = if tau > 0.0 {
                    (-dt_frame.as_secs_f64() / tau).exp()
                } else {
                    0.0
                };
                self.overall_speed *= decay;
                if self.overall_speed < SPEED_DECAY_FLOOR {
                    self.overall_speed = 0.0;
                }
            }
        }
        // The same robust current-display speed is published as curve_speed:
        // header, guide line/text and the newest sampled rate tip can no longer disagree.
        let curve_speed = if stalled {
            0.0
        } else {
            self.overall_speed.max(0.0) as f32
        };

        // The chart clock is active transfer time: it advances only on a
        // running, non-complete frame by the already-clamped monotonic frame
        // delta. Paused frames returned above and raw-complete frames never
        // move it, so their recorded history stays fixed on screen.
        let dt_secs = dt_frame.as_secs_f32().max(0.0);
        if !raw_complete {
            self.curve_clock += dt_secs;
            if !self.curve_clock.is_finite() {
                self.curve_clock = 0.0;
            }
        }
        let window_secs = SPEED_CURVE_WINDOW.as_secs_f32();
        let window_start = (self.curve_clock - window_secs).max(0.0);
        while self
            .curve_points
            .front()
            .is_some_and(|point| point.clock < window_start)
        {
            self.curve_points.pop_front();
        }

        // Sample the live display rate at a bounded cadence. A point requires
        // a real measurable byte window that has already updated the causal
        // rate; the first point also needs a meaningful non-zero rate. Once
        // started, later samples may show the established curve falling to the
        // baseline while no bytes arrive. No point is appended before that,
        // during pause, after raw completion, or from byte progress/percent.
        let due = self.curve_last_publish.map_or(true, |previous| {
            now.saturating_duration_since(previous) >= SPEED_CURVE_INTERVAL
        });
        if due {
            self.curve_last_publish = Some(now);
            let value = if curve_speed.is_finite() {
                curve_speed.max(0.0)
            } else {
                0.0
            };
            let ready =
                curve_measurable && (self.curve_started || value >= SPEED_READY_BYTES_PER_SEC);
            if !raw_complete && ready {
                self.curve_started = true;
                if self.curve_points.len() >= RECEIVE_CURVE_MAX_POINTS {
                    self.curve_points.pop_front();
                }
                let y = chart_rate_y(value);
                self.curve_points.push_back(RatePoint {
                    clock: self.curve_clock,
                    y,
                });
                // Same real measured sample, positioned on true completed
                // progress for display. Progress is monotone within a round;
                // defensive max keeps duplicate/stalled ticks from moving left.
                let last_x = self.curve_progress.back().map_or(0.0, |&(x, _)| x);
                let x = (fraction * CURVE_VIEW_WIDTH)
                    .clamp(0.0, CURVE_VIEW_WIDTH)
                    .max(last_x);
                if self.curve_progress.len() >= RECEIVE_PROGRESS_CURVE_MAX_POINTS {
                    self.curve_progress.pop_front();
                }
                self.curve_progress.push_back((x, y));
            }
        }

        // Current-rate guide and the freshly sampled tip share one display
        // rate and one fixed render scale. Before any real measurement (or on
        // the first not-yet-measurable resumed tick) the guide is at baseline;
        // the recorded curve itself is never pulled there by resume.
        let guide_y = if self.curve_started && curve_measurable {
            chart_rate_y(curve_speed)
        } else {
            CHART_BASELINE_Y
        }
        .round()
        .clamp(CHART_TOP_Y, CHART_BASELINE_Y);
        let curve = self.visible_curve();

        // Collapsed-bar flow, presentation only. Gate and geometry mirror the
        // locked Slint OpTrack::frame / XferOperation band: it lights only for
        // an active, non-finished, non-paused transfer whose real displayed
        // overall speed is strictly over 0.5 B/s. Here "active" additionally
        // means real received_bytes are still growing (not stalled) and the
        // raw file is not complete; those states switch the light off rather
        // than leaving a sweeping highlight over frozen or finished data.
        let flow_on =
            !paused && !raw_complete && !stalled && self.overall_speed > FLOW_MIN_SPEED_BPS;
        let mut flow = 0.0_f32;
        if flow_on {
            let fill = if bar_fill.is_finite() {
                bar_fill.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let fill_px = (FLOW_BAR_PX * fill).max(1.0);
            // WPF/Slint travel: from one full band-width left of the filled
            // region to one band-width past its right edge, then pause 1s.
            let travel_px = fill_px + 2.0 * FLOW_BAND_PX;
            let sweep_s = travel_px / FLOW_SPEED_PX_S;
            let cycle_s = sweep_s + FLOW_PAUSE_S;
            if sweep_s > 0.0 && cycle_s > 0.0 {
                // Real monotonic time drives the phase (dt_frame is already
                // clamped to zero for duplicate/backward caller timestamps).
                self.flow_phase += dt_frame.as_secs_f32();
                if !self.flow_phase.is_finite() || self.flow_phase < 0.0 {
                    self.flow_phase = 0.0;
                }
                if self.flow_phase >= cycle_s {
                    self.flow_phase %= cycle_s;
                }
                let t = (self.flow_phase / sweep_s).clamp(0.0, 1.0);
                let x_px = -FLOW_BAND_PX + travel_px * t;
                flow = (x_px + FLOW_BAND_PX / 2.0) / FLOW_BAR_PX;
            }
        }

        Motion {
            overall_speed: self.overall_speed,
            curve_speed,
            stalled,
            guide_y,
            curve,
            flow_on,
            flow,
        }
    }

    /// Displayed receive rate curve positioned by real completed progress:
    /// x = completed fraction at the moment the rate was measured (0..1000),
    /// y = that sample's immutable fixed-scale measured rate. No point is ever
    /// placed beyond the bytes actually completed, so the chart cannot appear
    /// full before the transfer really is. Paused/completed frames stop adding
    /// samples and keep the previously measured shape frozen.
    fn visible_progress_curve(&self) -> Vec<(f32, f32)> {
        self.curve_progress
            .iter()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .map(|&(x, y)| (x.clamp(0.0, CURVE_VIEW_WIDTH), sanitize_area_y(y)))
            .collect()
    }

    /// Projects the retained causal samples into the visible rolling window.
    /// X is active transfer time against the fixed window (starts at the left
    /// and grows across, then scrolls); y is each sample's own immutable
    /// fixed-scale height. No point is synthesized, moved between samples,
    /// resampled, interpolated into telemetry, or rescaled.
    fn visible_curve(&self) -> Vec<(f32, f32)> {
        let span = SPEED_CURVE_WINDOW.as_secs_f32();
        if span <= 0.0 || self.curve_points.is_empty() {
            return Vec::new();
        }
        let start = (self.curve_clock - span).max(0.0);
        let mut points = Vec::with_capacity(self.curve_points.len());
        for point in &self.curve_points {
            if !point.clock.is_finite() || !point.y.is_finite() {
                continue;
            }
            if point.clock < start || point.clock > self.curve_clock {
                continue;
            }
            let x = ((point.clock - start) / span * CURVE_VIEW_WIDTH).clamp(0.0, CURVE_VIEW_WIDTH);
            points.push((x, sanitize_area_y(point.y)));
        }
        points
    }

    /// Builds exactly one row per real attributable receiver owner.
    ///
    /// Preferred source is `owner_progress` from
    /// ProgressState::owner_block_progress(): per-owner responsibility runs
    /// after raw owners[] runs + neighbour backfill + same-owner compression,
    /// but BEFORE adjacent completed different owners merge into u8::MAX.
    /// It is independent of run splitting, mixed-prefix merging and
    /// MAX_SEGMENTS fallbacks: completed blocks in a merged 255 prefix stay
    /// attributed to their real owner, including several disjoint runs of the
    /// same owner. Truly unowned u8::MAX space is absent from the table and is
    /// never split, copied or estimated into any row.
    ///
    /// Only when an injected legacy sample supplies no cumulative table does
    /// this fall back to summing its visible attributable segments by owner
    /// once. That fallback still excludes u8::MAX, can only show bytes still
    /// attributable in segments(), and never invents rows from names alone.
    ///
    /// Amounts and rates use each owner's disjoint responsibility bytes.
    /// Authoritative `done_bytes` counts only completed blocks in that owner's
    /// responsibility runs; `total_bytes` counts all of them (filled plus
    /// gap-filled unfilled), so an active owner honestly shows done < total.
    /// Every responsibility block is counted once and the partial last block
    /// uses its real byte length. In the fallback, each segment keeps the
    /// locked formula
    ///   seg_total = (total * span) as u64
    ///   seg_done  = (seg_total * filled) as u64
    /// summed once per owner. Progress is the owner's byte/block-weighted
    /// completion, never an average of row percentages. A row reads
    /// "已完成" only when the authoritative table says every responsibility
    /// block of that owner is done (fallback: every one of its segments reached
    /// the locked completion threshold); a completed small segment plus an
    /// active partial segment therefore stays incomplete. Rows are sorted by
    /// numeric owner
    /// (physical channels ascending, then OWNER_RESUMED=254) and numbered
    /// consecutively. Rates are sampled about once every 900ms from growth of
    /// the owner's aggregate completed bytes, keyed by owner alone: splitting
    /// or merging that owner's layout again neither loses nor duplicates its
    /// real growth and cannot charge another owner. u8::MAX never enters rows
    /// or rate state. Paused frames measure nothing: incomplete rows read
    /// 0 KB/s, genuinely completed rows stay "已完成". Missing names never
    /// create rows or samples: each displayed row gets a non-empty real name or
    /// the "通道 N" fallback. When no attributable owner remains, rows are
    /// empty and row-rate state is cleared so no stale rate leaks later.
    fn channel_rows(
        &mut self,
        path: &str,
        total: u64,
        real: &[ProjectedSegment],
        owner_progress: Option<&[OwnerBlockProgress]>,
        channel_names: &[Option<String>],
        paused: bool,
        now: Instant,
    ) -> Vec<ChannelRow> {
        // One entry per displayed owner, already in stable numeric owner order.
        #[derive(Clone, Copy)]
        struct RowTotals {
            total_bytes: u64,
            done_bytes: u64,
            weighted_total: f64,
            weighted_done: f64,
            all_complete: bool,
        }
        let mut by_owner: BTreeMap<u8, RowTotals> = BTreeMap::new();
        if let Some(progress) = owner_progress {
            // Production: the core already summed backfilled responsibility
            // runs per owner before mixed-merge. channel_names only labels.
            for entry in progress {
                if !is_channel_row_owner(entry.owner) || entry.total_blocks == 0 {
                    continue;
                }
                let slot = by_owner.entry(entry.owner).or_insert(RowTotals {
                    total_bytes: 0,
                    done_bytes: 0,
                    weighted_total: 0.0,
                    weighted_done: 0.0,
                    all_complete: true,
                });
                // Responsibility totals include both filled and unfilled
                // blocks the owner is responsible for; done counts only
                // completed ones. Truly unowned u8::MAX space is absent.
                slot.total_bytes = slot.total_bytes.saturating_add(entry.total_bytes);
                slot.done_bytes = slot.done_bytes.saturating_add(entry.done_bytes);
                slot.weighted_total += entry.total_blocks as f64;
                slot.weighted_done += entry.done_blocks.min(entry.total_blocks) as f64;
                slot.all_complete &= entry.done_blocks >= entry.total_blocks;
            }
        } else {
            // Legacy injected samples only: aggregate visible attributable
            // segments by owner. u8::MAX aggregate geometry is skipped before
            // amounts, rate keys or completion are computed.
            for segment in real {
                if !is_channel_row_owner(segment.owner) {
                    continue;
                }
                let span = if segment.span.is_finite() {
                    segment.span.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let filled = if segment.filled.is_finite() {
                    segment.filled.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let seg_total_b = (total as f64 * span as f64) as u64;
                let seg_done = (seg_total_b as f64 * filled as f64) as u64;
                let slot = by_owner.entry(segment.owner).or_insert(RowTotals {
                    total_bytes: 0,
                    done_bytes: 0,
                    weighted_total: 0.0,
                    weighted_done: 0.0,
                    all_complete: true,
                });
                slot.total_bytes = slot.total_bytes.saturating_add(seg_total_b);
                slot.done_bytes = slot.done_bytes.saturating_add(seg_done);
                slot.weighted_total += span as f64;
                slot.weighted_done += span as f64 * filled as f64;
                slot.all_complete &= filled >= ROW_DONE_FILLED;
            }
        }
        if by_owner.is_empty() {
            self.row_path.clear();
            self.row_rate_prev.clear();
            self.row_rates.clear();
            self.row_rate_at = None;
            return Vec::new();
        }
        let now = self.last_frame_at.unwrap_or(now);
        if self.row_path != path {
            self.row_path.clear();
            self.row_path.push_str(path);
            self.row_rate_prev.clear();
            self.row_rates.clear();
            self.row_rate_at = None;
        }
        let current: BTreeMap<RowRateKey, u64> = by_owner
            .iter()
            .map(|(&owner, totals)| (RowRateKey::new(owner), totals.done_bytes))
            .collect();

        if paused {
            // Freeze display at 0 for incomplete rows and restart the row-rate
            // baseline at the real pause boundary. Completed rows stay
            // "已完成" from their real cumulative completion evidence.
            self.row_rates.clear();
            self.row_rate_prev = current;
            self.row_rate_at = Some(now);
        } else {
            let due = self.row_rate_at.map_or(true, |previous| {
                now.saturating_duration_since(previous) >= ROW_RATE_SAMPLE_INTERVAL
            });
            if due {
                if let Some(previous_at) = self.row_rate_at {
                    let dt = now
                        .saturating_duration_since(previous_at)
                        .as_secs_f32()
                        .max(ROW_RATE_MIN_DT_SECS);
                    let mut rates: BTreeMap<RowRateKey, f32> = BTreeMap::new();
                    for (key, done) in &current {
                        // A newly appearing owner has no earlier real sample:
                        // its rate starts at zero, never at preexisting bytes.
                        let previous = self.row_rate_prev.get(key).copied().unwrap_or(*done);
                        let rate = if *done >= previous && dt > 0.0 {
                            (*done - previous) as f32 / dt
                        } else {
                            0.0
                        };
                        if rate.is_finite() && rate > 0.0 {
                            rates.insert(*key, rate);
                        }
                    }
                    self.row_rates = rates;
                } else {
                    // First sample only establishes the cumulative byte baseline.
                    self.row_rates.clear();
                }
                self.row_rate_prev = current;
                self.row_rate_at = Some(now);
            }
        }

        let mut sorted: Vec<ChannelRow> = Vec::with_capacity(by_owner.len());
        for (new_i, (&owner, totals)) in by_owner.iter().enumerate() {
            let filled = if totals.weighted_total > 0.0 {
                (totals.weighted_done / totals.weighted_total).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let rate = self
                .row_rates
                .get(&RowRateKey::new(owner))
                .copied()
                .unwrap_or(0.0);
            let rate_text = if totals.all_complete {
                "已完成".to_owned()
            } else if paused || rate <= ROW_RATE_ZERO_FLOOR_BPS {
                "0 KB/s".to_owned()
            } else {
                human_speed(rate as f64)
            };
            let percent = ((filled * 100.0).round() as i32).clamp(0, 100) as u8;
            sorted.push(ChannelRow {
                name: format!("{}. {}", new_i + 1, channel_label(owner, channel_names)),
                amount: format!(
                    "{} / {}",
                    receiver::human_bytes(totals.done_bytes),
                    receiver::human_bytes(totals.total_bytes)
                ),
                rate: rate_text,
                percent,
            });
        }
        sorted
    }
}

/// One real segment after the same span normalization/clamp the progress bar
/// uses. start/span/filled are relative to the whole file (0..=1); owner is
/// the unmodified receiver XferSeg::owner (channel number, OWNER_RESUMED or
/// u8::MAX aggregate/unassigned).
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProjectedSegment {
    start: f32,
    span: f32,
    filled: f32,
    owner: u8,
}

/// Whether a receiver owner identifies a responsible party for one detail row.
/// u8::MAX is reserved by FileProgress::segments() for unassigned regions and
/// merged/mixed completed segments, so it is aggregate geometry rather than a
/// channel and never becomes a row or a row-rate key.
fn is_channel_row_owner(owner: u8) -> bool {
    owner != u8::MAX
}

/// Resolves an attributable receiver owner to its non-empty row label.
/// channel_rows filters out u8::MAX before calling this. OWNER_RESUMED (254)
/// is real resume bookkeeping and keeps "续传". A missing, empty or
/// whitespace-only channel name falls back to "通道 N"; channel_names alone
/// never produces a row and no displayed row is ever blank.
fn channel_label(owner: u8, channel_names: &[Option<String>]) -> String {
    debug_assert!(
        is_channel_row_owner(owner),
        "u8::MAX aggregate/unassigned segments are not channel rows"
    );
    if owner == receiver::OWNER_RESUMED {
        "续传".to_owned()
    } else {
        match channel_names
            .get(owner as usize)
            .and_then(|name| name.as_deref())
        {
            Some(name) if !name.trim().is_empty() => name.to_owned(),
            _ => format!("通道 {}", owner as u32 + 1),
        }
    }
}

/// Sanitizes one receive-chart height to the drawable [top, baseline] band.
/// Non-finite values fall back to the idle baseline and never escape geometry.
fn sanitize_area_y(y: f32) -> f32 {
    if y.is_finite() {
        y.clamp(CHART_TOP_Y, CHART_BASELINE_Y)
    } else {
        CHART_BASELINE_Y
    }
}

/// Vertical mapping shared by every live receive rate sample and the guide.
/// One fixed render scale for the whole round: zero maps to the idle baseline,
/// `RECEIVE_CURVE_FULL_SCALE_BPS` maps to the top of the drawable band, and a
/// square-root response gives low real rates a visible height above baseline.
/// It never reads progress, a warm-up peak, a later peak or any adaptive max,
/// so the same real rate always has the same height and sampled points never
/// move or get reprojected when real speed rises or a limit is applied.
fn chart_rate_y(speed: f32) -> f32 {
    if !speed.is_finite() || speed <= 0.0 {
        return CHART_BASELINE_Y;
    }
    let normalized = (speed / RECEIVE_CURVE_FULL_SCALE_BPS).clamp(0.0, 1.0);
    let height = (CHART_BASELINE_Y - CHART_TOP_Y) * normalized.sqrt();
    sanitize_area_y(CHART_BASELINE_Y - height)
}

fn human_speed(bytes_per_second: f64) -> String {
    let mb = bytes_per_second / (1024.0 * 1024.0);
    if bytes_per_second <= 0.0 {
        "0 KB/s".to_owned()
    } else if mb >= 1.0 {
        format!("{mb:.1} MB/s")
    } else if bytes_per_second >= 1024.0 {
        format!("{:.0} KB/s", bytes_per_second / 1024.0)
    } else {
        format!("{bytes_per_second:.0} B/s")
    }
}

/// Rounded-up ETA: never advertise a zero-second finish while bytes remain.
fn human_eta_conservative(seconds: f64) -> String {
    let seconds = if seconds.is_finite() && seconds > 0.0 {
        seconds.ceil() as u64
    } else {
        0
    };
    if seconds >= 3600 {
        format!("{} 小时 {} 分", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{} 分 {} 秒", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} 秒")
    }
}

#[derive(Debug)]
struct ActiveRound {
    round: u64,
    last_stamp: TelemetryStamp,
    meter: SpeedMeter,
}

#[derive(Debug, Default)]
struct KeyState {
    baseline: Option<TelemetryStamp>,
    active: Option<ActiveRound>,
    next_round: u64,
}

/// Read-only monitor; the only mutable state is local bookkeeping needed to
/// assign stable ids and reject stale records. Nothing here is sent anywhere.
#[derive(Debug, Default)]
pub struct ReceiveMonitor {
    keys: BTreeMap<String, KeyState>,
    last_generation: Option<u64>,
    screen_h: i32,
}

impl ReceiveMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Initial logical screen height carried into emitted TransferSnapshots for
    /// the view height cap. Zero keeps the view fallback (720 logical pixels).
    pub fn with_screen_h(screen_h: i32) -> Self {
        Self {
            screen_h,
            ..Self::default()
        }
    }

    pub fn set_screen_h(&mut self, screen_h: i32) {
        self.screen_h = screen_h;
    }

    /// Production sample: reads only receiver::progress_for(key) and the
    /// read-only effective pause flag control::paused() (local button plus a
    /// synced phone-side pause). Nothing here writes pause/control state.
    pub fn sample(&mut self, snapshot: &LifecycleSnapshot) -> ReceiveFrame {
        self.sample_at(snapshot, Instant::now())
    }

    /// Production rules with an injected monotonic timestamp; paused is read
    /// once, read-only, from control::paused(). Hosts with their own tick
    /// clock and an already captured pause value should call sample_at_paused.
    pub fn sample_at(&mut self, snapshot: &LifecycleSnapshot, now: Instant) -> ReceiveFrame {
        let paused = hfx_receiver::control::paused();
        self.sample_at_paused(snapshot, now, paused)
    }

    /// Paused-aware production entry. The host passes the one effective pause
    /// value it read from control::paused() for this tick. Existing active
    /// windows keep their session_key/round/operation_id; paused frames project
    /// OpState::Paused (never a terminal), and resuming with false continues the
    /// same round as OpState::Running. Telemetry is still read-only while paused.
    pub fn sample_at_paused(
        &mut self,
        snapshot: &LifecycleSnapshot,
        now: Instant,
        paused: bool,
    ) -> ReceiveFrame {
        self.sample_with_at_paused(snapshot, now, paused, |key| {
            Some(read_runtime_telemetry(key, paused))
        })
    }

    /// Same rules with injected read-only telemetry and default paused=false.
    /// Timestamps come from Instant::now(); use sample_with_at for deterministic
    /// elapsed-time tests, or sample_with_at_paused to inject paused directly.
    pub fn sample_with<F>(&mut self, snapshot: &LifecycleSnapshot, read: F) -> ReceiveFrame
    where
        F: FnMut(&str) -> Option<ReceiveSample>,
    {
        self.sample_with_at(snapshot, Instant::now(), read)
    }

    /// Full deterministic entry point with default paused=false. If an
    /// injected ReceiveSample carries paused=true, that real sample-level flag
    /// is honored as well. The closure is called at most once per key per
    /// sample; None means the source had no record. Time going backwards for a
    /// key is saturated to zero elapsed, never a negative or fabricated rate.
    pub fn sample_with_at<F>(
        &mut self,
        snapshot: &LifecycleSnapshot,
        now: Instant,
        read: F,
    ) -> ReceiveFrame
    where
        F: FnMut(&str) -> Option<ReceiveSample>,
    {
        self.sample_with_at_paused(snapshot, now, false, read)
    }

    /// Deterministic paused-aware entry for tests/hosts with injected
    /// telemetry: effective paused = passed paused || sample.paused. Passing
    /// true projects every active window as paused without retiring it or
    /// changing its identity; passing false resumes the same round.
    pub fn sample_with_at_paused<F>(
        &mut self,
        snapshot: &LifecycleSnapshot,
        now: Instant,
        paused: bool,
        mut read: F,
    ) -> ReceiveFrame
    where
        F: FnMut(&str) -> Option<ReceiveSample>,
    {
        let mut frame = ReceiveFrame::default();
        let mut keys: BTreeSet<String> = self.keys.keys().cloned().collect();
        keys.extend(snapshot.sessions.keys().cloned());

        // Only a transition between two present worker generations is a worker
        // replacement. Some(_) -> None is an ordinary stop and retires as
        // LifecycleNotRunning below. None -> Some(_) is the first running worker.
        let generation_changed = matches!(
            (self.last_generation, snapshot.generation),
            (Some(old), Some(new)) if old != new
        );
        self.last_generation = snapshot.generation;
        if generation_changed {
            self.retire_all(&mut frame.retired, RetireReason::GenerationChanged);
        }
        let running = snapshot.phase == LifecyclePhase::Running;

        for key in keys {
            let current = read(&key);
            let current_stamp = current
                .as_ref()
                .map(TelemetryStamp::from_sample)
                .unwrap_or_default();
            let state = self.keys.entry(key.clone()).or_default();

            // A new worker may have inherited mutable process-global telemetry
            // from the previous worker if the host missed intermediate samples.
            // Absorb what is visible now as baseline and wait for a real change.
            if generation_changed {
                state.baseline = Some(current_stamp);
                continue;
            }

            let connected =
                running && matches!(snapshot.sessions.get(&key), Some(EngineState::Connected(_)));
            if !connected {
                if let Some(active) = state.active.take() {
                    frame.retired.push(retired(
                        &key,
                        active.round,
                        if running {
                            RetireReason::ConnectionLost
                        } else {
                            RetireReason::LifecycleNotRunning
                        },
                    ));
                }
                // Includes late mutations while Stopping/Stopped: absorb, never emit.
                state.baseline = Some(current_stamp);
                continue;
            }

            let Some(sample) = current else {
                if let Some(active) = state.active.take() {
                    frame
                        .retired
                        .push(retired(&key, active.round, RetireReason::TelemetryCleared));
                }
                state.baseline = Some(current_stamp);
                continue;
            };
            if !sample.is_readable() {
                if let Some(active) = state.active.take() {
                    frame
                        .retired
                        .push(retired(&key, active.round, RetireReason::TelemetryCleared));
                }
                state.baseline = Some(current_stamp);
                continue;
            }

            // Effective pause = explicit host/read pause OR a sample-level
            // paused flag. Paused is presentation only: it is not part of
            // TelemetryStamp, never opens/retires a round and never changes id.
            let paused_now = paused || sample.paused;
            let mut start_new_round = false;
            if let Some(active) = state.active.as_ref() {
                if current_stamp.regressed_from(&active.last_stamp) {
                    let old = state.active.take().expect("active checked just above");
                    frame
                        .retired
                        .push(retired(&key, old.round, RetireReason::NewRoundObserved));
                    start_new_round = true;
                } else {
                    let active = state.active.as_mut().expect("active checked just above");
                    active.last_stamp = current_stamp;
                    let snapshot = project_receive(
                        &key,
                        active.round,
                        &sample,
                        self.screen_h,
                        now,
                        &mut active.meter,
                        paused_now,
                    );
                    let operation_id = snapshot.ops[0].id.clone();
                    frame.active.push(ActiveReceive {
                        session_key: key,
                        round: active.round,
                        operation_id,
                        snapshot,
                    });
                    continue;
                }
            }

            let changed_since_baseline = state
                .baseline
                .as_ref()
                .is_some_and(|baseline| baseline != &current_stamp);
            if start_new_round || changed_since_baseline {
                state.next_round = state.next_round.saturating_add(1).max(1);
                let round = state.next_round;
                state.active = Some(ActiveRound {
                    round,
                    last_stamp: current_stamp,
                    meter: SpeedMeter::new(now, sample.received_bytes),
                });
                let active = state.active.as_mut().expect("active just installed");
                let snapshot = project_receive(
                    &key,
                    round,
                    &sample,
                    self.screen_h,
                    now,
                    &mut active.meter,
                    paused_now,
                );
                let operation_id = snapshot.ops[0].id.clone();
                frame.active.push(ActiveReceive {
                    session_key: key,
                    round,
                    operation_id,
                    snapshot,
                });
            } else {
                // First-ever valid observation, or unchanged record from an older
                // round: establish/reinforce baseline and do not open a window.
                state.baseline = Some(current_stamp);
            }
        }
        frame
    }

    fn retire_all(&mut self, out: &mut Vec<RetiredReceive>, reason: RetireReason) {
        for (key, state) in self.keys.iter_mut() {
            if let Some(active) = state.active.take() {
                out.push(retired(key, active.round, reason));
            }
        }
    }
}

fn retired(session_key: &str, round: u64, reason: RetireReason) -> RetiredReceive {
    RetiredReceive {
        session_key: session_key.to_owned(),
        round,
        operation_id: OperationId::from_parts(session_key, round),
        reason,
    }
}

/// Production telemetry read. progress_for is the receive-side per-device map
/// (sending marks only the global PROGRESS, not this per-device object).
/// Everything is read-only: snapshot, received bytes, real segments,
/// responsibility-run per-owner cumulative totals and the real channel-name table
/// (ProgressState::channel_name(index) for each registered channel number).
/// Names are only labels for real owners; a missing registration stays None
/// and is shown as "通道 N".
fn read_runtime_telemetry(session_key: &str, paused: bool) -> ReceiveSample {
    let progress = receiver::progress_for(session_key);
    let (path, done, total, session_bytes, files_started) = progress.snapshot();
    let segments = progress.segments();
    let owner_progress = progress.owner_block_progress();
    // Owner is u8; u8::MAX is reserved for unassigned/mixed and is never
    // looked up. Cap at 256 so every index cast below is lossless.
    let registered = progress.channel_count().min(u8::MAX as usize + 1);
    let mut channel_names: Vec<Option<String>> = Vec::with_capacity(registered);
    for index in 0..registered {
        channel_names.push(progress.channel_name(index as u8));
    }
    ReceiveSample {
        path,
        done,
        total,
        session_bytes,
        received_bytes: progress.received_bytes(),
        files_started,
        segments,
        channel_names,
        owner_progress: Some(owner_progress),
        paused,
    }
}

/// Pure projection of one readable real receive sample into the transfer model.
/// Never chooses a terminal state and never writes back to telemetry.
fn project_receive(
    session_key: &str,
    round: u64,
    sample: &ReceiveSample,
    screen_h: i32,
    now: Instant,
    meter: &mut SpeedMeter,
    paused: bool,
) -> TransferSnapshot {
    let total = sample.total;
    let done = sample.done.min(total);
    let remaining = total.saturating_sub(done);
    let fraction = if total > 0 {
        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    // Floor integer percentage, then never show 100% without verified evidence.
    let whole_percent = if total > 0 {
        ((done as u128) * 100 / (total as u128)).min(100) as u8
    } else {
        0
    };
    let percent = whole_percent.min(UNVERIFIED_PERCENT_CAP);
    // Raw byte completeness is only a presentation choice for the chart edge;
    // it is never promoted to OpState::Done or snapshot.done here.
    let raw_complete = total > 0 && sample.done >= total;
    // A raw-complete round is in its verification/finish phase: it must never
    // keep showing the live Paused state or a "继续" affordance just because a
    // stale effective pause flag is still set. Pause projection, wording and
    // flow only apply while real bytes remain. It still never becomes Done.
    let paused = paused && !raw_complete;

    let raw_span: f32 = sample
        .segments
        .iter()
        .filter(|s| s.span.is_finite() && s.span > 0.0)
        .map(|s| s.span)
        .sum();
    let divisor = raw_span.max(1.0);
    // Real normalized segments keep their real owner; these are the only
    // input to the channel table, where channel_rows keeps attributable
    // owners only (u8::MAX aggregate/unassigned segments stay bar geometry).
    // The aggregate fallback below is bar geometry only and must never become
    // a row.
    let mut real: Vec<ProjectedSegment> = Vec::with_capacity(sample.segments.len());
    let mut segments: Vec<TransferSegment> = Vec::with_capacity(sample.segments.len());
    let mut cursor = 0.0_f32;
    if raw_span > 0.0 {
        for raw in &sample.segments {
            if !raw.span.is_finite() || raw.span <= 0.0 {
                continue;
            }
            let span = (raw.span / divisor).clamp(0.0, 1.0);
            let filled = if raw.filled.is_finite() {
                raw.filled.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if span <= 0.0 {
                continue;
            }
            segments.push(TransferSegment {
                start: cursor,
                span,
                filled,
            });
            real.push(ProjectedSegment {
                start: cursor,
                span,
                filled,
                owner: raw.owner,
            });
            cursor = (cursor + span).min(1.0);
        }
    }
    if segments.is_empty() {
        // No channel breakdown yet: one honest overall segment from real bytes.
        segments.push(TransferSegment {
            start: 0.0,
            span: 1.0,
            filled: fraction,
        });
    }
    // Same filled-area fraction the locked Slint segmented bar draws
    // (sum of normalized span * clamped filled). Used only to size the glow
    // sweep; it is not progress or terminal evidence.
    let bar_fill = segments
        .iter()
        .map(|segment| segment.span * segment.filled)
        .sum::<f32>()
        .clamp(0.0, 1.0);
    let motion = meter.observe(
        now,
        sample.received_bytes,
        fraction,
        bar_fill,
        raw_complete,
        paused,
    );
    // Rows use the per-owner responsibility cumulative table (recovering
    // owners whose completed runs segments() merged into u8::MAX) and never
    // redistribute truly unowned 255 space. Only injected samples without
    // that table fall back to aggregating visible attributable segments by
    // owner. The chart has
    // already updated its monotonic read-only time anchor above.
    let rows = meter.channel_rows(
        &sample.path,
        total,
        &real,
        sample.owner_progress.as_deref(),
        &sample.channel_names,
        paused,
        now,
    );

    let short = sample
        .path
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(sample.path.as_str())
        .to_owned();
    let total_text = receiver::human_bytes(total);
    let done_text = receiver::human_bytes(done);
    // Paused wording mirrors locked Slint: the detail line ends in "已暂停",
    // the curve caption reads "速度: 已暂停", ETA falls back to calculating,
    // and the measured overall speed numeric stays frozen underneath so a
    // later resume continues without a zero/decayed dip or a catch-up spike.
    let detail_text = if paused {
        format!("{done_text} / {total_text} · 已暂停")
    } else {
        format!(
            "{done_text} / {total_text} · {}",
            human_speed(motion.overall_speed)
        )
    };
    let speed_text = if paused {
        "速度: 已暂停".to_owned()
    } else {
        format!(
            "速度: {}",
            human_speed(motion.curve_speed as f64).replace("/s", "/秒")
        )
    };
    // Conservative ETA: never faster than either observed estimate; unknown
    // while paused/stalled, at zero/negligible speed or after all bytes
    // arrived (no verified receipt is available here).
    let eta_speed = motion.overall_speed.min(motion.curve_speed as f64);
    let eta_text = if !paused && remaining > 0 && !motion.stalled && eta_speed > 0.5 {
        human_eta_conservative(remaining as f64 / eta_speed)
    } else {
        "正在计算...".to_owned()
    };
    let remain_count = if remaining > 0 { 1 } else { 0 };
    let operation_id = OperationId::from_parts(session_key, round);

    let op = TransferOp {
        id: operation_id,
        // Paused is a live non-terminal state only, and never once raw bytes
        // are complete (paused was already gated by !raw_complete); neither
        // paused nor raw-complete bytes ever produce Done/Failed/cancel here.
        state: if paused {
            OpState::Paused
        } else {
            OpState::Running
        },
        action_text: format!("{short}（{total_text}）"),
        percent,
        detail_text: detail_text.clone(),
        file_name: short,
        eta_text,
        remain_text: format!("{remain_count} ({})", receiver::human_bytes(remaining)),
        speed_text,
        fail_text: String::new(),
        // Real completed fraction only (host parity with the collapsed bar).
        // The receive chart/guide/area never render this as a speed or as a
        // progress-coloured background.
        chart_fill: fraction,
        flow: motion.flow,
        flow_on: motion.flow_on,
        segments,
        // Receive display uses the same completed-progress x-axis semantics
        // as sending, with the real measured speed at each progress position.
        curve: meter.visible_progress_curve(),
        guide_y: motion.guide_y,
        rows,
    };

    TransferSnapshot {
        title_suffix: format!(" · {session_key}"),
        ops: vec![op],
        details: false,
        failed: false,
        done: false,
        ended_by_cancel: false,
        interrupted: false,
        unconfirmed: false,
        sending_now: false,
        cancelling: false,
        summary_text: detail_text,
        screen_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const ADB: &str = "R5CT123ABC";
    const LAN: &str = "192.168.3.117:5740";

    fn connected(keys: &[&str]) -> BTreeMap<String, EngineState> {
        keys.iter()
            .map(|key| {
                (
                    (*key).to_owned(),
                    EngineState::Connected(vec!["wlan0#1".to_owned()]),
                )
            })
            .collect()
    }

    fn running(generation: u64, keys: &[&str]) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(generation),
            sessions: connected(keys),
        }
    }

    fn blank(path: &str, total: u64) -> ReceiveSample {
        ReceiveSample {
            path: path.to_owned(),
            total,
            ..ReceiveSample::default()
        }
    }

    fn sample(path: &str, done: u64, total: u64, received: u64) -> ReceiveSample {
        ReceiveSample {
            path: path.to_owned(),
            done,
            total,
            session_bytes: received,
            received_bytes: received,
            files_started: 1,
            segments: vec![
                XferSeg {
                    span: 2.0,
                    filled: done as f32 / total as f32,
                    owner: 0,
                },
                XferSeg {
                    span: 2.0,
                    filled: 0.0,
                    owner: 1,
                },
            ],
            ..ReceiveSample::default()
        }
    }

    fn read_from(
        fake: &BTreeMap<String, ReceiveSample>,
    ) -> impl FnMut(&str) -> Option<ReceiveSample> + '_ {
        |key| fake.get(key).cloned()
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn feed_at(
        monitor: &mut ReceiveMonitor,
        snapshot: &LifecycleSnapshot,
        fake: &BTreeMap<String, ReceiveSample>,
        base: Instant,
        millis: u64,
    ) -> ReceiveFrame {
        monitor.sample_with_at(snapshot, at(base, millis), |key| fake.get(key).cloned())
    }

    fn put_receive(
        fake: &mut BTreeMap<String, ReceiveSample>,
        path: &str,
        done: u64,
        total: u64,
        received: u64,
    ) {
        fake.insert(ADB.to_owned(), sample(path, done, total, received));
    }

    const TEST_TOTAL: u64 = 10_000_000;
    const TEST_RATE_BPS: u64 = 2_000_000;
    const TEST_PATH: &str = "/recv/movie.bin";

    fn steady_received(millis: u64) -> u64 {
        if millis <= 100 {
            0
        } else {
            TEST_RATE_BPS * (millis - 100) / 1000
        }
    }

    /// Inject real-looking per-session telemetry growing at 2 MB/s from 100ms
    /// through 400ms after baseline. No sleeping: every timestamp is synthetic.
    fn drive_steady_to_400(
        monitor: &mut ReceiveMonitor,
        snapshot: &LifecycleSnapshot,
        fake: &mut BTreeMap<String, ReceiveSample>,
        base: Instant,
    ) -> ReceiveFrame {
        fake.insert(ADB.to_owned(), blank("", 0));
        let idle = feed_at(monitor, snapshot, fake, base, 0);
        assert!(
            idle.active.is_empty(),
            "empty baseline has no window or rate"
        );
        put_receive(fake, TEST_PATH, 0, TEST_TOTAL, 0);
        let opened = feed_at(monitor, snapshot, fake, base, 100);
        assert_eq!(opened.active.len(), 1);
        assert_eq!(opened.active[0].snapshot.ops[0].speed_text, "速度: 0 KB/秒");
        let mut last = opened;
        for millis in (150..=400).step_by(50) {
            let received = steady_received(millis);
            put_receive(fake, TEST_PATH, received, TEST_TOTAL, received);
            last = feed_at(monitor, snapshot, fake, base, millis);
        }
        last
    }

    #[test]
    fn running_connected_real_progress_is_projected_readably() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let first = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert!(
            first.active.is_empty(),
            "empty telemetry is not an active window"
        );
        assert!(first.retired.is_empty());

        fake.insert(ADB.to_owned(), sample("/recv/photo.jpg", 250, 1000, 250));
        let frame = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert!(frame.retired.is_empty());
        assert_eq!(frame.active.len(), 1);
        let active = &frame.active[0];
        assert_eq!(active.session_key, ADB);
        assert_eq!(active.round, 1);
        assert_eq!(active.operation_id, OperationId::from_parts(ADB, 1));
        let snap = &active.snapshot;
        assert_eq!(snap.title(), format!("正在传输 · {ADB}"));
        assert!(!snap.done && !snap.failed && !snap.ended_by_cancel);
        assert!(!snap.sending_now && !snap.cancelling && !snap.details);
        assert_eq!(snap.ops.len(), 1);
        let op = &snap.ops[0];
        assert_eq!(op.id, active.operation_id);
        assert_eq!(op.state, OpState::Running);
        assert_eq!(op.action_text, "photo.jpg（1000 B）");
        assert_eq!(op.file_name, "photo.jpg");
        assert_eq!(op.percent, 25);
        assert_eq!(op.detail_text, "250 B / 1000 B · 0 KB/s");
        assert_eq!(op.eta_text, "正在计算...");
        assert_eq!(op.remain_text, "1 (750 B)");
        assert_eq!(op.speed_text, "速度: 0 KB/秒");
        assert!(op.fail_text.is_empty());
        assert_eq!(op.chart_fill, 0.25);
        assert!(!op.flow_on && op.flow == 0.0);
        // These are two real receiver segments (owners 0 and 1), so the
        // detailed rows are real immediately even before the first rate
        // sample (0 KB/s) and even though the test registers no channel names.
        assert_eq!(
            op.rows,
            vec![
                ChannelRow {
                    name: "1. 通道 1".to_owned(),
                    amount: "125 B / 500 B".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "2. 通道 2".to_owned(),
                    amount: "0 B / 500 B".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 0,
                },
            ],
            "real segments must produce real named/numbered rows"
        );
        // First observation has no real elapsed measurement yet: the live
        // rate history is empty (no fabricated point) and the guide is idle.
        // chart_fill above is only the real completed fraction for parity.
        assert_eq!(op.curve, Vec::<(f32, f32)>::new());
        assert_eq!(op.guide_y, CHART_BASELINE_Y);
        assert_eq!(op.segments.len(), 2);
        assert_eq!(
            op.segments[0],
            TransferSegment {
                start: 0.0,
                span: 0.5,
                filled: 0.25
            }
        );
        assert_eq!(
            op.segments[1],
            TransferSegment {
                start: 0.5,
                span: 0.5,
                filled: 0.0
            }
        );
        assert_eq!(snap.summary_text, "250 B / 1000 B · 0 KB/s");
        assert_eq!(snap.window_height(), 156.0);
    }

    #[test]
    fn readable_zero_done_and_missing_segments_fall_back_to_real_bytes() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));

        let mut registered = blank("C:\\drop\\empty-first.bin", 1000);
        registered.received_bytes = 0;
        registered.session_bytes = 0;
        fake.insert(ADB.to_owned(), registered.clone());
        let frame = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(
            frame.active.len(),
            1,
            "planned file with zero bytes is readable"
        );
        let op = &frame.active[0].snapshot.ops[0];
        assert_eq!(op.action_text, "empty-first.bin（1000 B）");
        assert_eq!(op.percent, 0);
        assert_eq!(op.detail_text, "0 B / 1000 B · 0 KB/s");
        assert_eq!(
            op.segments,
            vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 0.0
            }]
        );
        assert_eq!(op.chart_fill, 0.0);
        assert!(op.curve.is_empty(), "zero-width frontier draws no curve");

        registered.done = 250;
        registered.received_bytes = 250;
        registered.session_bytes = 250;
        fake.insert(ADB.to_owned(), registered);
        let frame = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let op = &frame.active[0].snapshot.ops[0];
        assert_eq!(op.percent, 25);
        assert_eq!(
            op.segments,
            vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 0.25
            }]
        );
    }

    #[test]
    fn percent_is_capped_at_99_and_full_bytes_or_stop_never_means_done() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));

        fake.insert(
            ADB.to_owned(),
            sample("/recv/done-raw.bin", 1000, 1000, 1000),
        );
        let frame = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(frame.active.len(), 1);
        let snap = &frame.active[0].snapshot;
        let op = &snap.ops[0];
        assert_eq!(
            op.state,
            OpState::Running,
            "full bytes are not verified success"
        );
        assert_eq!(op.percent, 99, "unverified display never reaches 100%");
        assert_eq!(op.chart_fill, 1.0, "fill is presentation only");
        assert!(!snap.done && !snap.failed && !snap.ended_by_cancel);
        assert_eq!(snap.title(), format!("正在传输 · {ADB}"));
        assert_eq!(op.remain_text, "0 (0 B)");
        assert_eq!(
            op.eta_text, "正在计算...",
            "raw full bytes are not a verified ETA of zero"
        );
        assert_eq!(op.detail_text, "1000 B / 1000 B · 0 KB/s");

        // Raw-complete telemetry still present while Stopping: retire, never Done.
        let stopping = LifecycleSnapshot {
            phase: LifecyclePhase::Stopping,
            generation: Some(1),
            sessions: BTreeMap::new(),
        };
        let frame = monitor.sample_with(&stopping, read_from(&fake));
        assert!(frame.active.is_empty());
        assert_eq!(
            frame.retired,
            vec![RetiredReceive {
                session_key: ADB.to_owned(),
                round: 1,
                operation_id: OperationId::from_parts(ADB, 1),
                reason: RetireReason::LifecycleNotRunning,
            }]
        );
        // A drained late record can still mutate while Stopping/Stopped; it is
        // absorbed as baseline and never emits or turns into a success.
        fake.get_mut(ADB).unwrap().received_bytes = 1001; // late/bogus mutation, still nonrunning
        let frame = monitor.sample_with(
            &LifecycleSnapshot {
                phase: LifecyclePhase::Stopped,
                generation: None,
                sessions: BTreeMap::new(),
            },
            read_from(&fake),
        );
        assert!(frame.active.is_empty() && frame.retired.is_empty());
    }

    #[test]
    fn late_record_cannot_reopen_after_stop_or_on_new_generation() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 100, 1000, 100));
        let first = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(first.active[0].round, 1);

        let stopping = LifecycleSnapshot {
            phase: LifecyclePhase::Stopping,
            generation: Some(1),
            sessions: BTreeMap::new(),
        };
        // Late progress changes during drain. Monitor must ignore, not emit Done.
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 600, 1000, 600));
        let f = monitor.sample_with(&stopping, read_from(&fake));
        assert_eq!(f.retired.len(), 1);
        assert_eq!(f.retired[0].reason, RetireReason::LifecycleNotRunning);
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 1000, 1000, 1000));
        let f = monitor.sample_with(&stopping, read_from(&fake));
        assert!(f.active.is_empty() && f.retired.is_empty());
        let f = monitor.sample_with(
            &LifecycleSnapshot {
                phase: LifecyclePhase::Stopped,
                generation: None,
                sessions: BTreeMap::new(),
            },
            read_from(&fake),
        );
        assert!(f.active.is_empty() && f.retired.is_empty());

        // New worker, but only the old full record is visible: unchanged baseline.
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert!(
            f.active.is_empty() && f.retired.is_empty(),
            "stale full record must not reopen"
        );
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert!(f.active.is_empty());

        // A real new round must regress/reset the stale stamp; then it opens with new id.
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 20, 1000, 20));
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert_eq!(f.active.len(), 1);
        assert_eq!(f.active[0].round, 2);
        assert_eq!(f.active[0].operation_id, OperationId::from_parts(ADB, 2));
        assert_eq!(f.active[0].snapshot.ops[0].percent, 2);
        assert!(!f.active[0].snapshot.done);
    }

    #[test]
    fn first_ever_valid_record_is_only_baseline_until_real_progress_changes() {
        let mut fake = BTreeMap::new();
        // Cold monitor first sees what could be a leftover completed record.
        fake.insert(LAN.to_owned(), sample("/recv/old.bin", 1000, 1000, 1000));
        let mut monitor = ReceiveMonitor::new();
        let f = monitor.sample_with(&running(7, &[LAN]), read_from(&fake));
        assert!(f.active.is_empty() && f.retired.is_empty());
        let f = monitor.sample_with(&running(7, &[LAN]), read_from(&fake));
        assert!(f.active.is_empty(), "unchanged unknown record stays hidden");
        // Only an observed change proves new receive activity.
        fake.insert(LAN.to_owned(), sample("/recv/new.bin", 0, 2000, 0));
        let f = monitor.sample_with(&running(7, &[LAN]), read_from(&fake));
        assert_eq!(f.active.len(), 1);
        assert_eq!(f.active[0].operation_id, OperationId::from_parts(LAN, 1));
        assert_eq!(f.active[0].snapshot.ops[0].file_name, "new.bin");
    }

    #[test]
    fn full_session_key_and_per_key_round_identity_never_collide() {
        let mut fake = BTreeMap::new();
        for key in ["R5CT", "R5CT2", LAN, "192.168.3.117:5741"] {
            fake.insert(key.to_owned(), blank("", 0));
        }
        let keys = ["R5CT", "R5CT2", LAN, "192.168.3.117:5741"];
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &keys), read_from(&fake));

        for key in keys {
            fake.insert(
                key.to_owned(),
                sample("/recv/shared-name.bin", 10, 1000, 10),
            );
        }
        let frame = monitor.sample_with(&running(1, &keys), read_from(&fake));
        assert_eq!(frame.active.len(), 4);
        let ids: Vec<_> = frame
            .active
            .iter()
            .map(|a| a.operation_id.clone())
            .collect();
        let mut sorted_keys = keys;
        sorted_keys.sort();
        assert_eq!(
            ids,
            sorted_keys
                .iter()
                .map(|key| OperationId::from_parts(key, 1))
                .collect::<Vec<_>>()
        );
        for active in &frame.active {
            assert_eq!(active.snapshot.ops[0].id, active.operation_id);
            assert_eq!(
                active.operation_id,
                OperationId::from_parts(active.session_key.as_str(), active.round)
            );
            assert!(active
                .snapshot
                .title()
                .ends_with(active.session_key.as_str()));
        }

        // Normal progress on one key updates the same round and only that key.
        fake.insert(
            "R5CT2".to_owned(),
            sample("/recv/shared-name.bin", 30, 1000, 30),
        );
        let frame = monitor.sample_with(&running(1, &keys), read_from(&fake));
        let updated = frame.active_for("R5CT2").expect("exact key R5CT2");
        assert_eq!(updated.round, 1);
        assert_eq!(updated.snapshot.ops[0].percent, 3);
        assert_eq!(frame.active_for("R5CT").unwrap().snapshot.ops[0].percent, 1);

        // Only LAN regresses into a new round: only LAN gets round 2/new id.
        fake.insert(LAN.to_owned(), sample("/recv/shared-name.bin", 4, 2000, 4));
        let frame = monitor.sample_with(&running(1, &keys), read_from(&fake));
        assert_eq!(
            frame.retired,
            vec![RetiredReceive {
                session_key: LAN.to_owned(),
                round: 1,
                operation_id: OperationId::from_parts(LAN, 1),
                reason: RetireReason::NewRoundObserved,
            }]
        );
        assert_eq!(frame.active.len(), 4);
        let lan = frame.active_for(LAN).unwrap();
        assert_eq!(lan.round, 2);
        assert_eq!(lan.operation_id, OperationId::from_parts(LAN, 2));
        assert_eq!(lan.snapshot.ops[0].percent, 0);
        assert_ne!(
            lan.operation_id,
            OperationId::from_parts("192.168.3.117:5741", 1)
        );
        for key in ["R5CT", "R5CT2", "192.168.3.117:5741"] {
            let other = frame.active_for(key).unwrap();
            assert_eq!(other.round, 1);
            assert_ne!(other.operation_id, lan.operation_id);
        }
    }

    #[test]
    fn observed_counter_regression_rolls_round_without_success() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 400, 1000, 400));
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let id1 = f.active[0].operation_id.clone();
        assert_eq!(f.active[0].round, 1);
        // Next file in the same multi-file round: primary done falls, cumulative
        // received/session/files do not regress -> same window and id.
        let mut next_file = sample("/recv/b.bin", 50, 500, 450);
        next_file.files_started = 2;
        fake.insert(ADB.to_owned(), next_file);
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert!(f.retired.is_empty());
        assert_eq!(f.active[0].operation_id, id1);
        assert_eq!(f.active[0].snapshot.ops[0].file_name, "b.bin");
        assert_eq!(f.active[0].snapshot.ops[0].percent, 10);
        // A new round reset cumulative received/files below the old values.
        fake.insert(ADB.to_owned(), sample("/recv/c.bin", 100, 1000, 100));
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(f.retired.len(), 1);
        assert_eq!(f.retired[0].operation_id, id1);
        assert_eq!(f.retired[0].reason, RetireReason::NewRoundObserved);
        assert_eq!(f.active.len(), 1);
        assert_eq!(f.active[0].round, 2);
        assert_ne!(f.active[0].operation_id, id1);
        assert_eq!(f.active[0].snapshot.ops[0].state, OpState::Running);
        assert!(!f.active[0].snapshot.done);
    }

    #[test]
    fn nonconnected_states_retire_and_stale_record_needs_real_change_to_reopen() {
        for state in [
            EngineState::Waiting("连接中".to_owned()),
            EngineState::Retrying("重试".to_owned()),
            EngineState::Blocked("未配对".to_owned()),
            EngineState::Stopped,
        ] {
            let mut fake = BTreeMap::new();
            fake.insert(ADB.to_owned(), blank("", 0));
            let mut monitor = ReceiveMonitor::new();
            let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
            fake.insert(ADB.to_owned(), sample("/recv/a.bin", 300, 1000, 300));
            let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
            let old_id = f.active[0].operation_id.clone();
            let mut sessions = BTreeMap::new();
            sessions.insert(ADB.to_owned(), state.clone());
            let snap = LifecycleSnapshot {
                phase: LifecyclePhase::Running,
                generation: Some(1),
                sessions,
            };
            fake.insert(ADB.to_owned(), sample("/recv/a.bin", 1000, 1000, 1000));
            let f = monitor.sample_with(&snap, read_from(&fake));
            assert!(
                f.active.is_empty(),
                "non-connected {state:?} must not show a window"
            );
            assert_eq!(f.retired.len(), 1);
            assert_eq!(f.retired[0].operation_id, old_id);
            assert_eq!(f.retired[0].reason, RetireReason::ConnectionLost);
            // Reconnected with only stale full record: no reopen.
            let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
            assert!(f.active.is_empty() && f.retired.is_empty());
            // Real new round resets cumulative counters and opens a new round id.
            fake.insert(ADB.to_owned(), sample("/recv/a.bin", 10, 1000, 10));
            let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
            assert_eq!(f.active.len(), 1);
            assert_eq!(f.active[0].round, 2);
            assert_ne!(f.active[0].operation_id, old_id);
        }
    }

    #[test]
    fn telemetry_reset_or_disappearing_source_retires_without_done() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 900, 1000, 900));
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let old_id = f.active[0].operation_id.clone();
        // Session receiver.progress.reset(): empty path/total counters while still connected.
        fake.insert(ADB.to_owned(), ReceiveSample::default());
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert!(f.active.is_empty());
        assert_eq!(f.retired.len(), 1);
        assert_eq!(f.retired[0].operation_id, old_id);
        assert_eq!(f.retired[0].reason, RetireReason::TelemetryCleared);

        // Reappearance after a reset is fresh because the empty reset became baseline.
        fake.insert(ADB.to_owned(), sample("/recv/b.bin", 1, 1000, 1));
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(f.active.len(), 1);
        assert_eq!(f.active[0].round, 2);
        // Injected source disappearing behaves as cleared telemetry.
        fake.remove(ADB);
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert!(f.active.is_empty());
        assert_eq!(f.retired[0].reason, RetireReason::TelemetryCleared);
    }

    #[test]
    fn direct_stopped_sample_retires_as_lifecycle_not_running() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 200, 1000, 200));
        let active = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let id = active.active[0].operation_id.clone();
        let stopped = LifecycleSnapshot {
            phase: LifecyclePhase::Stopped,
            generation: None,
            sessions: BTreeMap::new(),
        };
        // Some(1) -> None is an ordinary stop even if Stopping was not sampled.
        let f = monitor.sample_with(&stopped, read_from(&fake));
        assert!(f.active.is_empty());
        assert_eq!(
            f.retired,
            vec![RetiredReceive {
                session_key: ADB.to_owned(),
                round: 1,
                operation_id: id,
                reason: RetireReason::LifecycleNotRunning,
            }]
        );
        let f = monitor.sample_with(&stopped, read_from(&fake));
        assert!(f.active.is_empty() && f.retired.is_empty());
    }

    #[test]
    fn generation_jump_retires_and_absorbs_telemetry_before_next_change() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::new();
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 100, 1000, 100));
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let old_id = f.active[0].operation_id.clone();
        // Host missed Stopping/Stopped and jumps straight to generation 2 with
        // the old record still present. Retire old id, absorb current, no reopen.
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 1000, 1000, 1000));
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert!(f.active.is_empty());
        assert_eq!(
            f.retired,
            vec![RetiredReceive {
                session_key: ADB.to_owned(),
                round: 1,
                operation_id: old_id,
                reason: RetireReason::GenerationChanged,
            }]
        );
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert!(f.active.is_empty() && f.retired.is_empty());
        fake.insert(ADB.to_owned(), sample("/recv/a.bin", 2, 1000, 2));
        let f = monitor.sample_with(&running(2, &[ADB]), read_from(&fake));
        assert_eq!(f.active.len(), 1);
        assert_eq!(f.active[0].round, 2);
    }

    #[test]
    fn configured_screen_height_and_defensive_clamps_reach_only_presentation() {
        let mut fake = BTreeMap::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let mut monitor = ReceiveMonitor::with_screen_h(700);
        let _ = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let mut weird = sample("/recv/a.bin", 1500, 1000, 1500);
        weird.files_started = 3;
        weird.segments = vec![
            XferSeg {
                span: f32::NAN,
                filled: 1.0,
                owner: 0,
            },
            XferSeg {
                span: -2.0,
                filled: 1.0,
                owner: 1,
            },
            XferSeg {
                span: 8.0,
                filled: 2.0,
                owner: 2,
            },
        ];
        fake.insert(ADB.to_owned(), weird);
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        let snap = &f.active[0].snapshot;
        assert_eq!(snap.screen_h, 700);
        assert_eq!(snap.window_height(), 156.0, "156 content below 540 cap");
        assert!(!snap.done);
        let op = &snap.ops[0];
        assert_eq!(
            op.percent, 99,
            "done above total clamps, still never 100 unverified"
        );
        assert_eq!(op.detail_text, "1000 B / 1000 B · 0 KB/s");
        assert_eq!(op.chart_fill, 1.0);
        assert_eq!(
            op.segments,
            vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 1.0
            }]
        );
        monitor.set_screen_h(500);
        let f = monitor.sample_with(&running(1, &[ADB]), read_from(&fake));
        assert_eq!(f.active[0].snapshot.screen_h, 500);
        assert_eq!(f.active[0].snapshot.window_height(), 156.0);
    }

    #[test]
    fn chart_math_uses_one_fixed_sqrt_render_scale_never_an_adaptive_max() {
        let close = |actual: f32, expected: f32| {
            assert!(
                (actual - expected).abs() < 0.0001,
                "got {actual}, want {expected}"
            );
        };
        let mib = 1024.0_f32 * 1024.0;
        let expected =
            |rate: f32| 75.0 - 51.0 * (rate / RECEIVE_CURVE_FULL_SCALE_BPS).clamp(0.0, 1.0).sqrt();
        // Idle/zero/negative are exactly the baseline; the drawable band is
        // the fixed [24, 75] viewbox band shared with every sample and guide.
        assert_eq!(chart_rate_y(0.0), CHART_BASELINE_Y);
        assert_eq!(chart_rate_y(-5.0), CHART_BASELINE_Y);
        assert_eq!(chart_rate_y(f32::NAN), CHART_BASELINE_Y);
        assert_eq!(chart_rate_y(f32::NEG_INFINITY), CHART_BASELINE_Y);
        assert_eq!(chart_rate_y(RECEIVE_CURVE_FULL_SCALE_BPS), CHART_TOP_Y);
        assert_eq!(chart_rate_y(128.0 * mib), CHART_TOP_Y);
        assert_eq!(chart_rate_y(10_000.0 * mib), CHART_TOP_Y);
        // Fixed square-root scale: half full scale is not half height but
        // sqrt(1/2) of the band, and low real rates stay visibly above idle.
        close(chart_rate_y(32.0 * mib), 75.0 - 51.0 * 0.5_f32.sqrt());
        close(chart_rate_y(16.0 * mib), 49.5);
        close(chart_rate_y(1.0 * mib), 68.625);
        close(chart_rate_y(10.0 * mib), expected(10.0 * mib));
        let rates = [1.0_f32, 16.0, 0.25, 64.0, 4.0, 32.0, 0.5].map(|rate| rate * mib);
        let ys = rates.map(chart_rate_y);
        for &y in &ys {
            assert!(y.is_finite() && (CHART_TOP_Y..=CHART_BASELINE_Y).contains(&y));
        }
        // Strictly monotone in real rate inside the fixed full scale; the
        // mapping takes only the rate argument, so identical real rates have
        // identical heights regardless of earlier peaks or elapsed history.
        for (low, high) in [
            (0.25, 0.5),
            (0.5, 1.0),
            (1.0, 4.0),
            (4.0, 16.0),
            (16.0, 32.0),
            (32.0, 64.0),
        ] {
            assert!(
                chart_rate_y(high * mib) < chart_rate_y(low * mib),
                "{low} MiB/s -> {} must sit lower than {high} MiB/s -> {}",
                chart_rate_y(low * mib),
                chart_rate_y(high * mib)
            );
        }
        // Visible low-rate floor: 1 MiB/s keeps ~6px above the baseline and
        // 0.5 MiB/s ~4px; they are not flattened onto the baseline by an
        // early high-speed peak or a warm-up range.
        assert!(CHART_BASELINE_Y - chart_rate_y(1.0 * mib) > 6.0);
        assert!(CHART_BASELINE_Y - chart_rate_y(0.5 * mib) > 4.0);
        // Sanitization only maps non-finite/out-of-band values into the band.
        assert_eq!(sanitize_area_y(f32::NAN), CHART_BASELINE_Y);
        assert_eq!(sanitize_area_y(-1.0), CHART_TOP_Y);
        assert_eq!(sanitize_area_y(999.0), CHART_BASELINE_Y);
    }

    #[test]
    fn real_short_window_speed_curve_frontier_stay_stable_then_stall_decays() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let frame400 = drive_steady_to_400(&mut monitor, &snapshot, &mut fake, base);
        let op400 = &frame400.active[0].snapshot.ops[0];
        let actual_fraction = steady_received(400) as f32 / TEST_TOTAL as f32;
        assert_eq!(op400.percent, 6);
        assert_eq!(op400.state, OpState::Running);
        assert_eq!(op400.speed_text, "速度: 1.9 MB/秒");
        assert!(
            op400.detail_text.ends_with(" · 1.9 MB/s"),
            "overall EMA speed in detail: {}",
            op400.detail_text
        );
        assert_eq!(op400.eta_text, "5 秒");
        // Rows still come only from the two real receiver segments of the
        // sample helper; the aggregate speed itself never creates a row.
        assert_eq!(op400.rows.len(), 2, "one row per real segment");
        assert_eq!(op400.rows[0].name, "1. 通道 1");
        assert_eq!(op400.rows[1].name, "2. 通道 2");
        assert_eq!(op400.rows[0].percent, 6);
        assert_eq!(op400.rows[1].percent, 0);
        assert_eq!(
            op400.rows[0].rate, "0 KB/s",
            "first 0.9s sample not due yet"
        );
        assert_eq!(op400.rows[1].rate, "0 KB/s");
        assert!(op400.rows[0].amount.ends_with(" / 4.8 MB"));
        assert_eq!(op400.rows[1].amount, "0 B / 4.8 MB");
        // chart_fill is only the real completed fraction for host parity; the
        // receive chart itself is sampled rate history on a time X axis.
        assert_eq!(op400.chart_fill, actual_fraction);
        let live_speed = monitor.keys[ADB]
            .active
            .as_ref()
            .unwrap()
            .meter
            .overall_speed as f32;
        let expected_guide = chart_rate_y(live_speed).round();
        assert_eq!(op400.guide_y, expected_guide);
        assert!(
            (CHART_TOP_Y + 5.0..CHART_BASELINE_Y - 4.0).contains(&op400.guide_y),
            "~1.9 MB/s must sit visibly inside the fixed band, got {}",
            op400.guide_y
        );
        assert!(
            op400.curve.len() > 3,
            "real measured rate history has several causal samples"
        );
        let mut previous_curve = op400.curve.clone();
        for pair in previous_curve.windows(2) {
            assert!(pair[0].0 <= pair[1].0, "X is monotone active time");
            assert!(
                (CHART_TOP_Y..=CHART_BASELINE_Y).contains(&pair[0].1),
                "sample heights stay in the fixed drawable band"
            );
        }
        let tip_y_at_400 = previous_curve.last().unwrap().1;
        let (tip_x_at_400, _) = *previous_curve.last().unwrap();
        assert!(tip_x_at_400 > 0.0 && tip_x_at_400 < 100.0);
        assert!(
            tip_y_at_400 < CHART_BASELINE_Y - 4.0,
            "live frontier is visibly above baseline: {tip_y_at_400}"
        );

        // More steady growth: every previously emitted sample keeps its exact
        // height and active-time X (the window has not started scrolling yet);
        // new samples are only appended to the right.
        for millis in (450..=550).step_by(50) {
            let received = steady_received(millis);
            put_receive(&mut fake, TEST_PATH, received, TEST_TOTAL, received);
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            let op = &frame.active[0].snapshot.ops[0];
            assert_eq!(op.chart_fill, received as f32 / TEST_TOTAL as f32);
            assert!(
                op.curve.len() >= previous_curve.len(),
                "history only grows at millis={millis}"
            );
            assert_eq!(
                &op.curve[..previous_curve.len()],
                previous_curve.as_slice(),
                "a retained measured sample was rewritten at millis={millis}"
            );
            for &(x, y) in &op.curve {
                assert!(x.is_finite() && (0.0..=CURVE_VIEW_WIDTH).contains(&x));
                assert!(y.is_finite() && (CHART_TOP_Y..=CHART_BASELINE_Y).contains(&y));
            }
            assert!(op.curve.len() <= RECEIVE_CURVE_MAX_POINTS);
            previous_curve = op.curve.clone();
        }
        let stalled_bytes = steady_received(550);
        let samples_before_stall = previous_curve.len();
        let boundary_len: usize;

        // No more real received bytes after 550ms. r11 stall grace is 1250ms
        // (must cover normal gaps between whole 1 MiB block completions).
        // Through t=1800ms the gap is exactly 1250ms and is NOT yet stalled;
        // the unified causal display speed is still positive and smoothly
        // decaying toward the real zero long-window rate, so black label/ETA
        // do not flicker to a fake zero inside the grace period.
        let mut boundary = None;
        for millis in (600..=1800).step_by(50) {
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            let op = &frame.active[0].snapshot.ops[0];
            assert_eq!(
                op.percent, 9,
                "bytes stay at {stalled_bytes}, not completed"
            );
            assert!(op.curve.windows(2).all(|pair| pair[0].0 <= pair[1].0));
            assert!(op.curve.len() <= RECEIVE_CURVE_MAX_POINTS);
            if millis == 1800 {
                boundary = Some(frame);
            }
        }
        let boundary = boundary.expect("boundary frame");
        let op_boundary = &boundary.active[0].snapshot.ops[0];
        boundary_len = op_boundary.curve.len();
        let before_decay = monitor.keys[ADB]
            .active
            .as_ref()
            .expect("still active during unverified stall")
            .meter
            .overall_speed;
        // Deterministic real run yields ~712,240.6 B/s at the 1250ms grace
        // boundary (within 1% of the long-window estimate). Keep a bounded
        // numerical expectation rather than the retired 500ms-window value.
        assert!(
            (before_decay - 712_240.62).abs() < 2_000.0,
            "causal long-window EMA still positive at grace boundary: {before_decay}"
        );
        assert!(before_decay > 500_000.0 && before_decay < 1_000_000.0);
        // Header and black label share the same still-positive smoothed rate;
        // the live frontier/guide follow that same rate on the fixed scale.
        let expected_boundary_speed = format!(
            "速度: {}",
            human_speed(before_decay as f32 as f64).replace("/s", "/秒")
        );
        assert_eq!(op_boundary.speed_text, expected_boundary_speed);
        assert_ne!(op_boundary.speed_text, "速度: 0 KB/秒");
        assert_ne!(op_boundary.eta_text, "正在计算...");
        assert!(op_boundary.eta_text.ends_with('秒'));
        assert!(op_boundary.detail_text.ends_with(" KB/s"));
        assert!(!op_boundary.detail_text.ends_with(" · 0 KB/s"));
        assert_eq!(
            op_boundary.guide_y,
            chart_rate_y(before_decay as f32).round()
        );
        assert_eq!(
            op_boundary.curve.last().copied(),
            Some((
                op_boundary.curve.last().unwrap().0,
                chart_rate_y(before_decay as f32)
            )),
            "newest sample is the real still-positive display rate"
        );
        assert!(op_boundary.curve.len() > samples_before_stall);
        assert_eq!(op_boundary.state, OpState::Running);
        assert!(!boundary.active[0].snapshot.done);

        // One millisecond past the grace boundary switches on explicit decay.
        // curve_speed is forced to zero (guide returns to baseline), while the
        // header overall speed decays from the same positive smoothed value.
        let after_grace = feed_at(&mut monitor, &snapshot, &fake, base, 1801);
        let op_after = &after_grace.active[0].snapshot.ops[0];
        let just_after = monitor.keys[ADB]
            .active
            .as_ref()
            .expect("active")
            .meter
            .overall_speed;
        assert!(just_after < before_decay && just_after > before_decay * 0.99);
        assert_eq!(op_after.guide_y, CHART_BASELINE_Y);
        assert_eq!(op_after.speed_text, "速度: 0 KB/秒");
        assert_eq!(
            op_after.eta_text, "正在计算...",
            "stalled ETA is unknown, not optimistic"
        );
        assert_eq!(op_after.state, OpState::Running);

        let mut final_frame = None;
        for millis in (1801..=2051).step_by(50) {
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            final_frame = Some(frame);
        }
        let final_frame = final_frame.expect("decay frames");
        let final_op = &final_frame.active[0].snapshot.ops[0];
        let decayed = monitor.keys[ADB]
            .active
            .as_ref()
            .expect("still only reporting, never terminal")
            .meter
            .overall_speed;
        assert!(
            decayed < before_decay * 0.5,
            "exponential stall decay: {decayed} vs {before_decay}"
        );
        assert_eq!(final_op.state, OpState::Running);
        assert_eq!(final_op.percent, 9);
        assert_eq!(final_op.speed_text, "速度: 0 KB/秒");
        assert_eq!(final_op.eta_text, "正在计算...");
        assert_eq!(
            final_op.curve.last().unwrap().1,
            CHART_BASELINE_Y,
            "once stalled the established curve records display speed zero"
        );
        assert!(final_op.curve.len() > op_boundary.curve.len());
        assert!(!final_frame.active[0].snapshot.done);

        // A huge monotonic gap is still finite. At base+5000ms the last real
        // growth (base+550ms) is 4450ms old, past the explicit 4000ms hard-zero
        // bound. Exponential decay alone would still be an asymptotically tiny
        // residual here; the wall-time cutoff guarantees an honest exact zero.
        assert_eq!(SPEED_STALL_ZERO_AFTER, Duration::from_secs(4));
        let before_gap_len = final_op.curve.len();
        let long_gap = feed_at(&mut monitor, &snapshot, &fake, base, 5000);
        let gap_op = &long_gap.active[0].snapshot.ops[0];
        let gap_meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(gap_meter.overall_speed, 0.0);
        assert!(
            gap_op.detail_text.ends_with(" · 0 KB/s"),
            "stale decay must not round to a fake B/s rate: {}",
            gap_op.detail_text
        );
        assert_eq!(
            (gap_op.speed_text.as_str(), gap_op.eta_text.as_str()),
            ("速度: 0 KB/秒", "正在计算...")
        );
        // The unmeasurable single-tick gap appends nothing: no synthetic
        // sample, every already shown sample stays at its fixed baseline
        // height, and the current-rate guide returns to idle separately.
        assert_eq!(gap_op.curve.len(), before_gap_len, "gap invented no point");
        assert_eq!(
            gap_op.curve.last().unwrap().1,
            CHART_BASELINE_Y,
            "the newest recorded display rate is zero after the stall"
        );
        assert!(gap_op
            .curve
            .iter()
            .skip(boundary_len)
            .all(|&(_, y)| y == CHART_BASELINE_Y));
        assert_eq!(gap_op.guide_y, CHART_BASELINE_Y);
        assert!(gap_op.curve.len() <= RECEIVE_CURVE_MAX_POINTS);
        assert_eq!(gap_op.state, OpState::Running);
    }

    #[test]
    fn observed_new_round_resets_speed_and_curve_before_next_round_rates() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let old = drive_steady_to_400(&mut monitor, &snapshot, &mut fake, base);
        let old_id = old.active[0].operation_id.clone();
        let old_op = &old.active[0].snapshot.ops[0];
        assert_eq!(old_op.speed_text, "速度: 1.9 MB/秒");
        assert!(old_op.curve.len() > 3);
        assert!(
            monitor.keys[ADB]
                .active
                .as_ref()
                .unwrap()
                .meter
                .overall_speed
                > 1_000_000.0
        );

        // Restart telemetry on the same key: cumulative received bytes regress.
        put_receive(&mut fake, "/recv/restart.bin", 100_000, 5_000_000, 100_000);
        let restarted = feed_at(&mut monitor, &snapshot, &fake, base, 450);
        assert_eq!(restarted.retired.len(), 1);
        assert_eq!(restarted.retired[0].operation_id, old_id);
        assert_eq!(restarted.retired[0].reason, RetireReason::NewRoundObserved);
        let active = &restarted.active[0];
        assert_eq!(active.round, 2);
        assert_ne!(active.operation_id, old_id);
        let fresh = &active.snapshot.ops[0];
        assert_eq!(fresh.percent, 2);
        assert_eq!(fresh.state, OpState::Running);
        assert_eq!(fresh.speed_text, "速度: 0 KB/秒");
        assert!(fresh.detail_text.ends_with(" · 0 KB/s"));
        assert_eq!(fresh.eta_text, "正在计算...");
        // Fraction .02 is only real completed progress for host parity; the
        // new round's rate chart starts empty at baseline with no inherited
        // measured samples or clock from the retired round.
        assert_eq!(fresh.chart_fill, 0.02);
        assert_eq!(fresh.curve, Vec::<(f32, f32)>::new());
        assert_eq!(fresh.guide_y, CHART_BASELINE_Y);
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(meter.overall_speed, 0.0);
        assert_eq!(meter.curve_clock, 0.0);
        assert!(!meter.curve_started);
        assert!(meter.curve_points.is_empty());
        assert_eq!(meter.curve_last_progress, 0.02);
        assert!(!active.snapshot.done);
    }

    #[test]
    fn worker_generation_jump_drops_rate_history_and_new_worker_starts_cold() {
        let base = Instant::now();
        let gen1 = running(1, &[ADB]);
        let gen2 = running(2, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let old = drive_steady_to_400(&mut monitor, &gen1, &mut fake, base);
        let old_id = old.active[0].operation_id.clone();
        assert_eq!(old.active[0].snapshot.ops[0].speed_text, "速度: 1.9 MB/秒");

        // Abrupt generation replacement while stale final telemetry remains.
        put_receive(&mut fake, TEST_PATH, TEST_TOTAL, TEST_TOTAL, TEST_TOTAL);
        let jumped = feed_at(&mut monitor, &gen2, &fake, base, 450);
        assert!(jumped.active.is_empty());
        assert_eq!(
            jumped.retired,
            vec![RetiredReceive {
                session_key: ADB.to_owned(),
                round: 1,
                operation_id: old_id.clone(),
                reason: RetireReason::GenerationChanged,
            }]
        );
        assert!(monitor.keys[ADB].active.is_none());
        let unchanged = feed_at(&mut monitor, &gen2, &fake, base, 500);
        assert!(unchanged.active.is_empty() && unchanged.retired.is_empty());

        // Real new generation resets cumulative telemetry: fresh id and meter.
        put_receive(&mut fake, "/recv/fresh.bin", 100_000, 5_000_000, 100_000);
        let fresh_frame = feed_at(&mut monitor, &gen2, &fake, base, 550);
        let fresh_active = &fresh_frame.active[0];
        assert_eq!(fresh_active.round, 2);
        assert_ne!(fresh_active.operation_id, old_id);
        let fresh = &fresh_active.snapshot.ops[0];
        assert_eq!(fresh.speed_text, "速度: 0 KB/秒");
        assert_eq!(fresh.eta_text, "正在计算...");
        assert_eq!(fresh.chart_fill, 0.02);
        assert_eq!(
            fresh.curve,
            Vec::<(f32, f32)>::new(),
            "new worker starts from an empty idle rate chart, no inherited samples"
        );
        assert_eq!(fresh.guide_y, CHART_BASELINE_Y);
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(meter.overall_speed, 0.0);
        assert_eq!(meter.curve_clock, 0.0);
        assert!(!meter.curve_started);
        assert!(meter.curve_points.is_empty());
        assert!(fresh_frame.retired.is_empty());
    }

    #[test]
    fn backward_or_duplicate_injected_time_is_clamped_and_never_negative() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let steady = drive_steady_to_400(&mut monitor, &snapshot, &mut fake, base);
        let steady_op = &steady.active[0].snapshot.ops[0];
        assert_eq!(steady_op.speed_text, "速度: 1.9 MB/秒");
        let effective_high_water = at(base, 400);

        // Same bytes, timestamp replayed 50ms backwards: zero elapsed, no panic,
        // no negative rate and the internal high-water mark is not rewound.
        let backwards = monitor.sample_with_at(&snapshot, at(base, 350), read_from(&fake));
        let op = &backwards.active[0].snapshot.ops[0];
        assert_eq!(op.speed_text, "速度: 1.9 MB/秒");
        assert_eq!(op.eta_text, "5 秒");
        assert_eq!(op.chart_fill, steady_op.chart_fill);
        // Zero clamped elapsed time: the active clock did not move backwards
        // and no sample with a rewound/duplicate X was appended.
        assert_eq!(op.curve, steady_op.curve);
        assert_eq!(op.guide_y, steady_op.guide_y);
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(meter.last_frame_at, Some(effective_high_water));
        assert!(meter.overall_speed.is_finite() && meter.overall_speed >= 0.0);
        assert!(meter
            .curve_points
            .iter()
            .all(|point| point.clock.is_finite()
                && point.clock >= 0.0
                && point.clock <= meter.curve_clock
                && point.y.is_finite()
                && (CHART_TOP_Y..=CHART_BASELINE_Y).contains(&point.y)));

        // Identical timestamp and identical counters is a harmless duplicate.
        let duplicate = monitor.sample_with_at(&snapshot, at(base, 400), read_from(&fake));
        let op_dup = &duplicate.active[0].snapshot.ops[0];
        assert_eq!(op_dup.speed_text, "速度: 1.9 MB/秒");
        assert_eq!(op_dup.detail_text, op.detail_text);
        assert_eq!(op_dup.curve, steady_op.curve);

        // Moving forward again measures from the high-water mark (50ms), not
        // from the stale backward timestamp (which would have doubled dt).
        let received = steady_received(450);
        put_receive(&mut fake, TEST_PATH, received, TEST_TOTAL, received);
        let forward = monitor.sample_with_at(&snapshot, at(base, 450), read_from(&fake));
        let op_forward = &forward.active[0].snapshot.ops[0];
        assert_eq!(op_forward.speed_text, "速度: 1.9 MB/秒");
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(meter.last_frame_at, Some(at(base, 450)));
        assert!(meter.overall_speed.is_finite() && meter.overall_speed > 0.0);
        assert_eq!(
            meter.curve_window.last().copied(),
            Some((at(base, 450), received))
        );
    }

    fn close_speed(actual: f32, expected: f32, what: &str) {
        assert!(
            (actual - expected).abs() < 0.0002,
            "{what}: {actual} != {expected}"
        );
    }

    #[test]
    fn collapsed_flow_lights_from_real_rate_and_advances_only_with_monotonic_time() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        assert!(feed_at(&mut monitor, &snapshot, &fake, base, 0)
            .active
            .is_empty());

        put_receive(&mut fake, TEST_PATH, 0, TEST_TOTAL, 0);
        let mut lit = Vec::new();
        for millis in [100_u64, 150, 200, 250, 300, 350, 400] {
            if millis != 100 {
                let received = steady_received(millis);
                put_receive(&mut fake, TEST_PATH, received, TEST_TOTAL, received);
            }
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            assert!(frame.retired.is_empty());
            let active = frame.active.first().expect("steady receive is active");
            let op = &active.snapshot.ops[0];
            assert_eq!(op.state, OpState::Running);
            assert!(!active.snapshot.done);
            if millis < 200 {
                // Opening frame and first 100ms warm-up: real elapsed window is
                // not measurable yet, so no displayed speed/band is fabricated.
                assert!(
                    !op.flow_on,
                    "no displayed speed yet at {millis}ms, flow must stay dark"
                );
                assert_eq!(op.flow, 0.0, "dark flow is exactly zero at {millis}ms");
            } else {
                assert!(
                    op.flow_on,
                    "real steady rate lights the flow at {millis}ms (speed={})",
                    monitor.keys[ADB]
                        .active
                        .as_ref()
                        .unwrap()
                        .meter
                        .overall_speed
                );
                // r11 unified display speed initializes directly on the first
                // measurable real positive sample at 200ms. That first lit frame
                // advances by the real 50ms since the 150ms dark sample.
                // During the sweep center = -50 + 200px/s * phase.
                let phase = (millis - 150) as f32 / 1000.0;
                let expected = (200.0 * phase - 50.0) / FLOW_BAR_PX;
                close_speed(op.flow, expected, "band centre from monotonic phase");
                lit.push(op.flow);
            }
        }
        assert_eq!(
            lit.len(),
            5,
            "lit samples are 200ms through 400ms every 50ms"
        );
        assert!(
            lit.windows(2).all(|pair| pair[0] < pair[1]),
            "band moves left to right as real monotonic time advances: {lit:?}"
        );
        // 200ms:-40/406, 250ms:-30/406, 300ms:-20/406, 350ms:-10/406, 400ms:0.
        close_speed(lit[0], -40.0 / 406.0, "200ms flow");
        close_speed(lit[1], -30.0 / 406.0, "250ms flow");
        close_speed(lit[2], -20.0 / 406.0, "300ms flow");
        close_speed(lit[3], -10.0 / 406.0, "350ms flow");
        close_speed(lit[4], 0.0, "400ms flow");
        let phase_at_400 = monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase;
        close_speed(phase_at_400, 0.25, "phase at 400ms");

        // A backward stamp is clamped to the high-water mark: zero dt, so the
        // band stays exactly where it was instead of moving backwards.
        let backwards = feed_at(&mut monitor, &snapshot, &fake, base, 350);
        let op_back = &backwards.active[0].snapshot.ops[0];
        assert!(op_back.flow_on);
        close_speed(op_back.flow, lit[4], "zero-dt flow position");
        assert_eq!(
            monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase,
            phase_at_400
        );

        // Real forward time moves it further right.
        let received_450 = steady_received(450);
        put_receive(&mut fake, TEST_PATH, received_450, TEST_TOTAL, received_450);
        let forward = feed_at(&mut monitor, &snapshot, &fake, base, 450);
        let op_forward = &forward.active[0].snapshot.ops[0];
        assert!(op_forward.flow_on);
        assert!(op_forward.flow > lit[4]);
        close_speed(
            monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase,
            0.30,
            "phase at 450ms",
        );

        // Real bytes stop at 700000 (7%). Through the r11 1250ms grace period
        // the light stays on and its phase advances with real time; percent and
        // done never change. Geometry has two intentional portions: the band
        // first moves linearly across the filled bar until phase == sweep_s,
        // then holds at the right outer plateau during the designed 1s idle
        // pause before a cycle repeat. r10's observed equality at 1300ms is
        // this plateau (phase 1.15 > sweep_s ~1.071), NOT a stall: flow_on is
        // still true and the phase below is still advancing. Do not demand
        // strict increase while the band is parked at its right-hand plateau.
        let fill_px = (FLOW_BAR_PX * 0.035_f32).max(1.0);
        let travel_px = fill_px + 2.0 * FLOW_BAND_PX;
        let sweep_s = travel_px / FLOW_SPEED_PX_S;
        let cycle_s = sweep_s + FLOW_PAUSE_S;
        assert!(sweep_s < 1.25 && 1.25 < cycle_s);
        let mut previous = op_forward.flow;
        let mut saw_advancing_sweep = false;
        let mut saw_right_idle_plateau = false;
        let mut plateau_flow: Option<f32> = None;
        for millis in (500..=1700).step_by(50) {
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            let op = &frame.active[0].snapshot.ops[0];
            assert_eq!(op.percent, 7);
            assert_eq!(op.state, OpState::Running);
            assert!(!frame.active[0].snapshot.done);
            let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            let phase = 0.30 + (millis - 450) as f32 / 1000.0;
            close_speed(meter.flow_phase, phase, "real-time phase during grace");
            assert!(op.flow_on, "still inside 1250ms stall grace at {millis}ms");
            let progress = (phase / sweep_s).clamp(0.0, 1.0);
            let expected_px = -FLOW_BAND_PX + travel_px * progress;
            let expected_flow = (expected_px + FLOW_BAND_PX / 2.0) / FLOW_BAR_PX;
            close_speed(op.flow, expected_flow, "flow geometry at millis");
            assert!(op.flow >= previous - 0.00001);
            if phase < sweep_s {
                assert!(
                    op.flow > previous,
                    "band advances with real time while sweeping at {millis}ms"
                );
                saw_advancing_sweep = true;
            } else {
                // Parked at the right plateau (t clamped to 1): constant normalized
                // centre, while stored flow_phase keeps advancing monotonically.
                // The first parked frame may still be infinitesimally right of
                // the last moving frame; every parked frame shares one value.
                let parked = *plateau_flow.get_or_insert(op.flow);
                assert_eq!(
                    op.flow, parked,
                    "right-hand idle plateau must be constant at {millis}ms"
                );
                saw_right_idle_plateau = true;
            }
            previous = op.flow;
        }
        assert!(saw_advancing_sweep && saw_right_idle_plateau);
        let phase_before_stall = monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase;
        // phase at450ms was0.30; +1250ms of real grace time =1.55, still below
        // this bar fill's sweep+pause cycle (~2.071s), so no wrap yet.
        close_speed(phase_before_stall, 1.55, "phase at grace boundary");
        let plateau_px = -FLOW_BAND_PX + travel_px;
        close_speed(
            previous,
            (plateau_px + FLOW_BAND_PX / 2.0) / FLOW_BAR_PX,
            "band parked at right plateau at grace boundary",
        );

        // One millisecond past the 1250ms grace boundary the transfer is
        // explicitly stalled. The displayed overall speed is still positive
        // and above 0.5 B/s (decayed from the smoothed value), yet the light
        // must switch off.
        let stalled = feed_at(&mut monitor, &snapshot, &fake, base, 1701);
        let op_stalled = &stalled.active[0].snapshot.ops[0];
        let speed_when_off = monitor.keys[ADB]
            .active
            .as_ref()
            .unwrap()
            .meter
            .overall_speed;
        assert!(
            speed_when_off > FLOW_MIN_SPEED_BPS,
            "flow stops on stall even while decayed speed is still {speed_when_off}"
        );
        assert!(!op_stalled.flow_on, "stalled flow is off");
        assert_eq!(op_stalled.flow, 0.0, "off flow is exactly zero");
        assert_eq!(op_stalled.percent, 7);
        assert_eq!(op_stalled.state, OpState::Running);
        assert!(!stalled.active[0].snapshot.done);
        assert_eq!(
            monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase,
            phase_before_stall,
            "dt while dark never advances the stored phase"
        );

        // Further stalled samples at ordinary cadence stay dark and keep the
        // phase frozen; a long gap hard-zeros speed and still stays dark.
        let stalled_later = feed_at(&mut monitor, &snapshot, &fake, base, 1800);
        let op_later = &stalled_later.active[0].snapshot.ops[0];
        assert!(!op_later.flow_on);
        assert_eq!(op_later.flow, 0.0);
        assert_eq!(op_later.percent, 7);
        assert_eq!(
            monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase,
            phase_before_stall
        );
        let long_gap = feed_at(&mut monitor, &snapshot, &fake, base, 5000);
        let op_long = &long_gap.active[0].snapshot.ops[0];
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(meter.overall_speed, 0.0, "long stall hard-zeros speed");
        assert!(!op_long.flow_on);
        assert_eq!(op_long.flow, 0.0);
        assert_eq!(meter.flow_phase, phase_before_stall);
        assert_eq!(op_long.state, OpState::Running);
        assert_eq!(op_long.percent, 7);
        assert!(!long_gap.active[0].snapshot.done);
    }

    #[test]
    fn collapsed_flow_is_dark_for_raw_complete_without_claiming_delivery() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let steady = drive_steady_to_400(&mut monitor, &snapshot, &mut fake, base);
        let flowing = &steady.active[0].snapshot.ops[0];
        assert!(flowing.flow_on, "control: steady growth lights the band");
        let lit_phase = monitor.keys[ADB].active.as_ref().unwrap().meter.flow_phase;
        assert!(lit_phase > 0.0);

        // All raw bytes arrive, but this adapter still has no verified receipt.
        put_receive(&mut fake, TEST_PATH, TEST_TOTAL, TEST_TOTAL, TEST_TOTAL);
        let frame = feed_at(&mut monitor, &snapshot, &fake, base, 450);
        let active = &frame.active[0];
        let op = &active.snapshot.ops[0];
        assert_eq!(op.percent, 99, "cap unchanged");
        assert_eq!(op.state, OpState::Running, "state unchanged");
        assert!(!active.snapshot.done, "still never claims delivery");
        assert!(!op.flow_on, "a raw-complete round is finished, not flowing");
        assert_eq!(op.flow, 0.0, "dark flow is exactly zero");
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert!(
            meter.overall_speed > FLOW_MIN_SPEED_BPS,
            "even with a positive displayed rate, completion turns flow off"
        );
        assert_eq!(
            meter.flow_phase, lit_phase,
            "raw completion does not advance or reset presentation phase"
        );
    }

    #[test]
    fn collapsed_flow_gate_is_strict_above_half_byte_per_second_and_zero_freezes_phase() {
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        // Exactly at the locked Slint threshold the band stays dark.
        meter.overall_speed = FLOW_MIN_SPEED_BPS;
        let threshold = meter.observe(at(base, 50), 0, 0.01, 0.01, false, false);
        assert!(
            !threshold.flow_on,
            "0.5 B/s is not strictly greater than 0.5"
        );
        assert_eq!(threshold.flow, 0.0);
        assert_eq!(meter.flow_phase, 0.0, "dark frames do not advance phase");

        // A hair above it, with real forward monotonic dt, lights and moves.
        meter.overall_speed = FLOW_MIN_SPEED_BPS + 0.000001;
        let moving = meter.observe(at(base, 100), 0, 0.01, 0.01, false, false);
        assert!(moving.flow_on);
        assert!(moving.flow.is_finite());
        let lit_phase = meter.flow_phase;
        assert!(lit_phase > 0.0);
        close_speed(lit_phase, 0.05, "first lit 50ms dt");

        // Back at exact zero: dark, zero flow, saved phase untouched.
        meter.overall_speed = 0.0;
        let zero = meter.observe(at(base, 150), 0, 0.01, 0.01, false, false);
        assert!(!zero.flow_on);
        assert_eq!(zero.flow, 0.0);
        assert_eq!(meter.flow_phase, lit_phase);

        // A fresh meter (what every new round gets) starts dark at zero.
        let mut fresh = SpeedMeter::new(base, 0);
        let opened = fresh.observe(at(base, 10), 0, 0.0, 0.0, false, false);
        assert!(!opened.flow_on);
        assert_eq!(opened.flow, 0.0);
        assert_eq!(fresh.flow_phase, 0.0);
    }

    /// Builds an injected real-shaped sample. channel_names is exactly the
    /// receiver's index -> Option<String> table (None = not registered); no
    /// channel is ever invented here.
    fn real_sample(
        path: &str,
        done: u64,
        total: u64,
        received: u64,
        segments: Vec<XferSeg>,
        names: Vec<Option<&str>>,
    ) -> ReceiveSample {
        ReceiveSample {
            path: path.to_owned(),
            done,
            total,
            session_bytes: received,
            received_bytes: received,
            files_started: 1,
            segments,
            channel_names: names
                .into_iter()
                .map(|name| name.map(|s| s.to_owned()))
                .collect(),
            owner_progress: None,
            paused: false,
        }
    }

    const R8_PATH: &str = "/recv/r8-encrypted-wlan.bin";
    const R8_MIB: u64 = 1024 * 1024;
    const R8_TOTAL: u64 = 32 * R8_MIB;
    const R8_PREFIX_BYTES: u64 = 8 * R8_MIB;
    const R8_TAIL_BLOCKS: u64 = 6;
    const R8_TAIL_BYTES: u64 = R8_TAIL_BLOCKS * R8_MIB;
    const R8_PREFIX_BLOCKS_PER_OWNER: u64 = 2;
    const R8_OWNER_TOTAL_BLOCKS: u64 = R8_PREFIX_BLOCKS_PER_OWNER + R8_TAIL_BLOCKS;
    const R8_CHANNEL_NAMES: [&str; 4] = ["wlan0", "wlan0#2", "wlan0#3", "wlan0#4"];

    /// r9-style r8 shape in real 1 MiB blocks. The 32-block file has 8 blocks
    /// completed by two full blocks of each physical owner. segments() merges
    /// those adjacent full runs into ONE u8::MAX mixed prefix segment (raw span
    /// 8) and can no longer name them. The remaining six blocks of each owner
    /// are visible unfinished tails (raw span 6 each) in deliberately
    /// non-numeric file order 3, 1, 2, 0. `tail_done_blocks[i]` is the real
    /// completed block count inside owner i's tail.
    ///
    /// owner_progress is the authoritative responsibility-run cumulative that
    /// ProgressState::owner_block_progress() exposes: each owner is responsible
    /// for its 2 completed prefix blocks plus its 6-block tail (8 blocks /
    /// 8 MiB total), of which 2 prefix blocks + completed tail blocks are done.
    /// The mixed 255 prefix has already merged these owners in segments(), but
    /// the pre-merge responsibility table still attributes them separately. The
    /// four rows recover the merged prefix once, sum completed bytes exactly to
    /// overall done and never exceed overall total.
    fn r8_mixed_prefix_sample(tail_done_blocks: [u64; 4]) -> ReceiveSample {
        let mut segments = vec![XferSeg {
            span: 8.0,
            filled: 1.0,
            owner: u8::MAX,
        }];
        for index in [3usize, 1, 2, 0] {
            let done_blocks = tail_done_blocks[index];
            assert!(
                done_blocks < R8_TAIL_BLOCKS,
                "tail must stay visibly partial"
            );
            segments.push(XferSeg {
                span: R8_TAIL_BLOCKS as f32,
                filled: done_blocks as f32 / R8_TAIL_BLOCKS as f32,
                owner: index as u8,
            });
        }
        let done = R8_PREFIX_BYTES + tail_done_blocks.iter().sum::<u64>() * R8_MIB;
        let owner_progress: Vec<OwnerBlockProgress> = R8_CHANNEL_NAMES
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let done_blocks = R8_PREFIX_BLOCKS_PER_OWNER + tail_done_blocks[index];
                OwnerBlockProgress {
                    owner: index as u8,
                    total_blocks: R8_OWNER_TOTAL_BLOCKS,
                    done_blocks,
                    total_bytes: R8_OWNER_TOTAL_BLOCKS * R8_MIB,
                    done_bytes: done_blocks * R8_MIB,
                }
            })
            .collect();
        assert_eq!(
            owner_progress
                .iter()
                .map(|entry| entry.done_bytes)
                .sum::<u64>(),
            done,
            "responsibility owner cumulative must sum to real overall done"
        );
        assert!(owner_progress.iter().all(|entry| {
            // Legal tail_done=0 gives done_blocks == prefix (still a
            // partial owner overall). The fixture-level assertion above
            // keeps every tail < R8_TAIL_BLOCKS, so each owner stays
            // partial; here only require the cumulative accounting to
            // include the completed prefix and never exceed ownership.
            entry.total_blocks == R8_OWNER_TOTAL_BLOCKS
                && entry.total_bytes == R8_OWNER_TOTAL_BLOCKS * R8_MIB
                && entry.done_blocks >= R8_PREFIX_BLOCKS_PER_OWNER
                && entry.done_blocks <= entry.total_blocks
                && entry.done_bytes <= entry.total_bytes
        }));
        assert_eq!(R8_TAIL_BYTES, 6 * R8_MIB);
        ReceiveSample {
            path: R8_PATH.to_owned(),
            done,
            total: R8_TOTAL,
            session_bytes: done,
            received_bytes: done,
            files_started: 1,
            segments,
            channel_names: R8_CHANNEL_NAMES
                .iter()
                .map(|name| Some((*name).to_owned()))
                .collect(),
            owner_progress: Some(owner_progress),
            paused: false,
        }
    }

    /// Real cumulative rows at baseline t0. Every owner already owns 8 MiB;
    /// the 2 MiB it completed inside the merged 255 prefix is attributed back
    /// to that real owner by owner_block_progress(), plus its completed tail
    /// blocks. Rates are still at their cold baseline 0 KB/s.
    fn r8_baseline_rows() -> Vec<ChannelRow> {
        vec![
            ChannelRow {
                name: "1. wlan0".to_owned(),
                amount: "3.0 MB / 8.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 38,
            },
            ChannelRow {
                name: "2. wlan0#2".to_owned(),
                amount: "4.0 MB / 8.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 50,
            },
            ChannelRow {
                name: "3. wlan0#3".to_owned(),
                amount: "2.0 MB / 8.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 25,
            },
            ChannelRow {
                name: "4. wlan0#4".to_owned(),
                amount: "5.0 MB / 8.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 63,
            },
        ]
    }

    /// Same four cumulative rows after one real second. Tail growth is
    /// 2/1/4/2 blocks (2/1/4/2 MiB) for owners 0..3, so each row's rate is its
    /// own aggregate completed-byte delta / second exactly once.
    fn r8_grown_rows() -> Vec<ChannelRow> {
        vec![
            ChannelRow {
                name: "1. wlan0".to_owned(),
                amount: "5.0 MB / 8.0 MB".to_owned(),
                rate: "2.0 MB/s".to_owned(),
                percent: 63,
            },
            ChannelRow {
                name: "2. wlan0#2".to_owned(),
                amount: "5.0 MB / 8.0 MB".to_owned(),
                rate: "1.0 MB/s".to_owned(),
                percent: 63,
            },
            ChannelRow {
                name: "3. wlan0#3".to_owned(),
                amount: "6.0 MB / 8.0 MB".to_owned(),
                rate: "4.0 MB/s".to_owned(),
                percent: 75,
            },
            ChannelRow {
                name: "4. wlan0#4".to_owned(),
                amount: "7.0 MB / 8.0 MB".to_owned(),
                rate: "2.0 MB/s".to_owned(),
                percent: 88,
            },
        ]
    }

    /// Completed blocks in each physical owner's 6-block visible tail.
    const R8_TAILS_AT_T0: [u64; 4] = [1, 2, 0, 3];
    const R8_TAILS_AT_T1: [u64; 4] = [3, 3, 4, 5];

    const R9_PATH: &str = "/recv/r9-ten-segments.bin";
    const R9_MIB: u64 = 1024 * 1024;
    const R9_TOTAL: u64 = 32 * R9_MIB;
    const R9_CHANNEL_NAMES: [&str; 4] = ["wlan0", "wlan0#2", "wlan0#3", "wlan0#4"];
    /// Ten raw visible segments = the r9 ten-row shape, in MiB-sized blocks.
    /// Owners deliberately recur non-adjacently, with completed small segments
    /// interspersed among active partial segments of the same physical owner.
    const R9_SEGMENT_SPANS: [u64; 10] = [2, 3, 4, 2, 2, 1, 2, 3, 4, 9];
    const R9_SEGMENT_OWNERS: [u8; 10] = [0, 1, 3, 0, 2, 1, 3, 0, 1, 3];
    /// Per raw segment completed blocks at t0: owner0 has a completed 2-block
    /// segment plus two active partials, owner1 a completed 1-block segment
    /// plus two partials, owner2 one partial, owner3 a completed 4-block
    /// segment plus two partials. Owner cumulative done = 5/3/1/9 blocks.
    const R9_T0_DONE_BLOCKS: [u64; 10] = [2, 1, 4, 1, 1, 1, 1, 2, 1, 4];
    /// +1000ms: real per-segment growth +1/+3/0/+4 blocks for owners 0..3.
    /// Owner cumulative done = 6/6/1/13 blocks; none is 100% complete.
    const R9_T1_DONE_BLOCKS: [u64; 10] = [2, 2, 4, 2, 1, 1, 2, 2, 3, 7];

    /// Builds r9-shaped injected telemetry directly from real per-segment
    /// completed blocks. The visible `segments` keep all ten physical runs.
    /// `owner_progress` is derived from those same raw per-block owners, exactly
    /// once per disjoint block, so it is what ProgressState's additive API
    /// reports independent of how segments() groups the runs.
    fn r9_ten_segment_sample(done_blocks: [u64; 10]) -> ReceiveSample {
        let mut segments = Vec::with_capacity(10);
        let mut per_owner: [OwnerBlockProgress; 4] =
            std::array::from_fn(|index| OwnerBlockProgress {
                owner: index as u8,
                ..OwnerBlockProgress::default()
            });
        let mut done_bytes = 0_u64;
        for index in 0..10 {
            let span_blocks = R9_SEGMENT_SPANS[index];
            let done = done_blocks[index];
            assert!(
                done <= span_blocks,
                "completed blocks cannot exceed owned blocks"
            );
            let owner = R9_SEGMENT_OWNERS[index];
            segments.push(XferSeg {
                span: span_blocks as f32,
                filled: done as f32 / span_blocks as f32,
                owner,
            });
            let slot = &mut per_owner[owner as usize];
            slot.total_blocks += span_blocks;
            slot.done_blocks += done;
            slot.total_bytes += span_blocks * R9_MIB;
            slot.done_bytes += done * R9_MIB;
            done_bytes += done * R9_MIB;
        }
        assert_eq!(
            per_owner.iter().map(|entry| entry.done_bytes).sum::<u64>(),
            done_bytes,
            "rows sum to overall done once per real block"
        );
        assert_eq!(
            per_owner.iter().map(|entry| entry.total_bytes).sum::<u64>(),
            R9_TOTAL
        );
        ReceiveSample {
            path: R9_PATH.to_owned(),
            done: done_bytes,
            total: R9_TOTAL,
            session_bytes: done_bytes,
            received_bytes: done_bytes,
            files_started: 1,
            segments,
            channel_names: R9_CHANNEL_NAMES
                .iter()
                .map(|name| Some((*name).to_owned()))
                .collect(),
            owner_progress: Some(per_owner.to_vec()),
            paused: false,
        }
    }

    /// Four real owner rows at t0. The ten visible runs collapse to exactly
    /// four rows; each includes its completed small segment plus active
    /// partial segments, and none may say 已完成.
    fn r9_baseline_rows() -> Vec<ChannelRow> {
        vec![
            ChannelRow {
                name: "1. wlan0".to_owned(),
                amount: "5.0 MB / 7.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 71,
            },
            ChannelRow {
                name: "2. wlan0#2".to_owned(),
                amount: "3.0 MB / 8.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 38,
            },
            ChannelRow {
                name: "3. wlan0#3".to_owned(),
                amount: "1.0 MB / 2.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 50,
            },
            ChannelRow {
                name: "4. wlan0#4".to_owned(),
                amount: "9.0 MB / 15.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 60,
            },
        ]
    }

    /// The same four rows after one real second of growth summed per owner.
    fn r9_grown_rows() -> Vec<ChannelRow> {
        vec![
            ChannelRow {
                name: "1. wlan0".to_owned(),
                amount: "6.0 MB / 7.0 MB".to_owned(),
                rate: "1.0 MB/s".to_owned(),
                percent: 86,
            },
            ChannelRow {
                name: "2. wlan0#2".to_owned(),
                amount: "6.0 MB / 8.0 MB".to_owned(),
                rate: "3.0 MB/s".to_owned(),
                percent: 75,
            },
            ChannelRow {
                name: "3. wlan0#3".to_owned(),
                amount: "1.0 MB / 2.0 MB".to_owned(),
                rate: "0 KB/s".to_owned(),
                percent: 50,
            },
            ChannelRow {
                name: "4. wlan0#4".to_owned(),
                amount: "13.0 MB / 15.0 MB".to_owned(),
                rate: "4.0 MB/s".to_owned(),
                percent: 87,
            },
        ]
    }

    fn r9_owner_baseline_done_bytes() -> Vec<(u8, u64)> {
        vec![
            (0, 5 * R9_MIB),
            (1, 3 * R9_MIB),
            (2, R9_MIB),
            (3, 9 * R9_MIB),
        ]
    }

    #[test]
    fn real_multi_channel_segments_project_named_sorted_numbered_rows_with_real_bytes() {
        // 10 MiB split by real raw spans 4:2:3:1 in file order for owners
        // 2, 0, 3, 1. Normalized spans are .4/.2/.3/.1, so each channel gets
        // an exact binary-friendly 4.0/2.0/3.0/1.0 MB slice.
        let total = 10 * 1024 * 1024_u64;
        let raw = vec![
            XferSeg {
                span: 4.0,
                filled: 0.5,
                owner: 2,
            },
            XferSeg {
                span: 2.0,
                filled: 1.0,
                owner: 0,
            },
            XferSeg {
                span: 3.0,
                filled: 0.25,
                owner: 3,
            },
            XferSeg {
                span: 1.0,
                filled: 0.0,
                owner: 1,
            },
        ];
        // Real completed bytes: owner2 2 MiB + owner0 2 MiB + owner3 768 KiB.
        let done = 2_097_152_u64 + 2_097_152_u64 + 786_432_u64;
        let sample = real_sample(
            "/recv/four.bin",
            done,
            total,
            done,
            raw,
            vec![
                Some("USB_ADB"),
                Some("wlan0#1"),
                Some("wlan0#2"),
                Some("wlan0#3"),
            ],
        );
        assert!(sample.is_readable());
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let snap = project_receive(ADB, 1, &sample, 720, base, &mut meter, false);
        let op = &snap.ops[0];
        assert_eq!(op.state, OpState::Running);
        assert!(!snap.done && !snap.failed && !snap.ended_by_cancel);
        // Raw segment order is file position (owner 2 first), but rows sort by
        // real channel number and are numbered only after that sort.
        assert_eq!(
            op.rows,
            vec![
                ChannelRow {
                    name: "1. USB_ADB".to_owned(),
                    amount: "2.0 MB / 2.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
                ChannelRow {
                    name: "2. wlan0#1".to_owned(),
                    amount: "0 B / 1.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 0,
                },
                ChannelRow {
                    name: "3. wlan0#2".to_owned(),
                    amount: "2.0 MB / 4.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "4. wlan0#3".to_owned(),
                    amount: "768 KB / 3.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
            ],
            "rows must come from the four real segments, not aggregate progress"
        );
        // No rate can be measured yet on the first sample: it is baseline only.
        assert!(meter.row_rates.is_empty());
        assert_eq!(meter.row_rate_prev.len(), 4);
    }

    #[test]
    fn missing_names_and_resume_fall_back_while_unknown_or_mixed_owner_is_not_a_row() {
        // Raw order is deliberately unsorted and includes every special owner:
        // real owners with missing/blank/out-of-table names, resume bookkeeping
        // and the u8::MAX unknown/merged aggregate.
        let total = 8 * 1024 * 1024_u64; // 8 MiB, raw span sum is 8
        let raw = vec![
            XferSeg {
                span: 1.0,
                filled: 1.0,
                owner: u8::MAX,
            },
            XferSeg {
                span: 1.0,
                filled: 0.25,
                owner: 1,
            },
            XferSeg {
                span: 2.0,
                filled: 1.0,
                owner: receiver::OWNER_RESUMED,
            },
            XferSeg {
                span: 1.0,
                filled: 0.75,
                owner: 0,
            },
            XferSeg {
                span: 1.0,
                filled: 0.0,
                owner: 5,
            },
            XferSeg {
                span: 2.0,
                filled: 0.5,
                owner: 2,
            },
        ];
        let done = 1_048_576_u64 + 262_144 + 2_097_152 + 786_432 + 1_048_576;
        // owner1 registered as None, owner2 registered with blank text, owner5
        // is beyond the table. All three real owners fall back to a non-empty
        // "通道 N" label. owner u8::MAX is the merged completed prefix: it stays
        // in overall done and bar geometry but is not a channel row.
        let sample = real_sample(
            "/recv/resumed.bin",
            done,
            total,
            done,
            raw,
            vec![Some("USB_ADB"), None, Some("   ")],
        );
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let snap = project_receive(ADB, 1, &sample, 720, base, &mut meter, false);
        assert_eq!(
            snap.ops[0].rows,
            vec![
                ChannelRow {
                    name: "1. USB_ADB".to_owned(),
                    amount: "768 KB / 1.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 75,
                },
                ChannelRow {
                    name: "2. 通道 2".to_owned(),
                    amount: "256 KB / 1.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "3. 通道 3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "4. 通道 6".to_owned(),
                    amount: "0 B / 1.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 0,
                },
                ChannelRow {
                    name: "5. 续传".to_owned(),
                    amount: "2.0 MB / 2.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
            ],
            "physical owners ascending, then resumed(254); the u8::MAX(255) aggregate must not become a pseudo-channel row"
        );
        // The hidden mixed segment's 1 MiB is still real completed progress and
        // still draws on the bar; it was neither deleted nor spread over rows.
        assert_eq!(done, 5 * 1024 * 1024);
        assert_eq!(snap.ops[0].segments.len(), 6);
        assert_eq!(meter.row_rate_prev.len(), 5);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert!(snap.ops[0].rows.iter().all(|row| {
            let label = row.name.split_once(". ").map_or("", |(_, label)| label);
            !label.trim().is_empty() && !row.name.contains("未分配")
        }));
        // An empty registered string takes the same non-empty fallback, as
        // does an owner beyond a shorter registered name table.
        assert_eq!(channel_label(0, &[Some(String::new())]), "通道 1");
        assert_eq!(channel_label(3, &[Some("wlan0".to_owned())]), "通道 4");
        assert_eq!(receiver::OWNER_RESUMED, u8::MAX - 1);
    }

    #[test]
    fn four_wlan_channels_keep_only_real_rows_when_completed_prefix_is_mixed_owner() {
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);

        // t0: segments() shows the merged completed prefix (8 MiB, u8::MAX)
        // plus four visible tails, while the pre-merge responsibility table
        // still knows the two completed prefix blocks of each physical channel.
        let t0 = r8_mixed_prefix_sample(R8_TAILS_AT_T0);
        assert_eq!(t0.done, 14 * R8_MIB, "14 MiB real overall progress");
        let first = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        let op0 = &first.ops[0];
        assert_eq!(op0.state, OpState::Running);
        assert!(!first.done && !first.failed && !first.ended_by_cancel);
        assert_eq!(
            op0.segments.len(),
            5,
            "bar keeps the mixed prefix plus four real tails"
        );
        assert_eq!(
            op0.segments[0],
            TransferSegment {
                start: 0.0,
                span: 0.25,
                filled: 1.0,
            },
            "the bar still shows the mixed completed prefix unchanged"
        );
        assert_eq!(
            op0.rows,
            r8_baseline_rows(),
            "four cumulative rows recover each owner's 2 MiB completed prefix plus its real tail once"
        );
        assert_eq!(
            op0.rows
                .iter()
                .map(|row| row.amount.as_str())
                .collect::<Vec<_>>(),
            vec![
                "3.0 MB / 8.0 MB",
                "4.0 MB / 8.0 MB",
                "2.0 MB / 8.0 MB",
                "5.0 MB / 8.0 MB",
            ],
            "wlan0#3 tail is cold at 0 blocks yet its recovered prefix is honestly shown"
        );
        assert!(meter.row_rates.is_empty(), "first sample is baseline only");
        assert_eq!(meter.row_rate_prev.len(), 4);
        assert_eq!(
            meter
                .row_rate_prev
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3],
            "the u8::MAX prefix never enters row-rate keys"
        );
        assert_eq!(meter.row_rate_at, Some(base));
        assert_eq!(meter.row_path, R8_PATH);

        // t1 (+1000ms): every tail grows by its own real blocks. Each row's
        // rate is the growth of its cumulative completed bytes, exactly once.
        let t1 = r8_mixed_prefix_sample(R8_TAILS_AT_T1);
        assert_eq!(t1.done, 23 * R8_MIB, "23 MiB real overall progress");
        let second = project_receive(ADB, 1, &t1, 720, at(base, 1000), &mut meter, false);
        let op1 = &second.ops[0];
        assert_eq!(op1.state, OpState::Running);
        assert_eq!(op1.percent, 71);
        assert_eq!(op1.segments.len(), 5);
        assert_eq!(op1.rows, r8_grown_rows());
        assert!(op1.rows.iter().all(|row| {
            !row.name.contains("未分配")
                && !row.name.trim().is_empty()
                && row.amount.ends_with(" / 8.0 MB")
        }));
        // Four cumulative rows cover the whole file: done totals 5+5+6+7 =
        // 23 MiB exactly equals real overall done (includes the 8 MiB merged
        // prefix once each, never an extra pseudo-row), and totals sum to
        // 32 MiB. Nothing is missing, duplicated or redistributed.
        let displayed_rows_done: u64 = [5_u64, 5, 6, 7].iter().sum::<u64>() * R8_MIB;
        assert_eq!(displayed_rows_done, t1.done);
        assert_eq!(4 * R8_OWNER_TOTAL_BLOCKS * R8_MIB, t1.total);
        assert_eq!(
            op1.rows
                .iter()
                .map(|row| row.amount.as_str())
                .collect::<Vec<_>>(),
            vec![
                "5.0 MB / 8.0 MB",
                "5.0 MB / 8.0 MB",
                "6.0 MB / 8.0 MB",
                "7.0 MB / 8.0 MB",
            ]
        );
        assert_eq!(
            op1.rows.iter().map(|row| row.percent).collect::<Vec<_>>(),
            vec![63, 63, 75, 88]
        );
        assert_eq!(
            op1.rows
                .iter()
                .map(|row| row.rate.as_str())
                .collect::<Vec<_>>(),
            vec!["2.0 MB/s", "1.0 MB/s", "4.0 MB/s", "2.0 MB/s"]
        );
        assert_eq!(meter.row_rates.len(), 4);
        assert_eq!(
            meter
                .row_rates
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(meter.row_rates.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_prev.len(), 4);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_at, Some(at(base, 1000)));
    }

    #[test]
    fn regrouping_same_owner_segments_preserves_owner_rate_and_never_charges_others() {
        // A real owner can be laid out as one run, split into several
        // non-adjacent runs, then merged back by later layout changes. Rows and
        // rates follow the physical owner's cumulative bytes, not run positions.
        const MIB: u64 = 1024 * 1024;
        let total = 10 * MIB; // 10 blocks; owner totals are 4 + 4 + 2
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let names = vec![Some("wlan0"), Some("wlan0#2"), Some("wlan0#3")];
        let raw_stats_t0 = vec![
            OwnerBlockProgress {
                owner: 0,
                total_blocks: 4,
                done_blocks: 1,
                total_bytes: 4 * MIB,
                done_bytes: MIB,
            },
            OwnerBlockProgress {
                owner: 1,
                total_blocks: 4,
                done_blocks: 1,
                total_bytes: 4 * MIB,
                done_bytes: MIB,
            },
            OwnerBlockProgress {
                owner: 2,
                total_blocks: 2,
                done_blocks: 1,
                total_bytes: 2 * MIB,
                done_bytes: MIB,
            },
        ];
        // t0: owner0 is one 4-block run with 1 completed block; owner1 likewise;
        // owner2 is a static 2-block run with 1 block done (50%, no growth).
        let mut t0 = real_sample(
            "/recv/regrouped-owner.bin",
            3 * MIB,
            total,
            3 * MIB,
            vec![
                XferSeg {
                    span: 4.0,
                    filled: 0.25,
                    owner: 0,
                },
                XferSeg {
                    span: 4.0,
                    filled: 0.25,
                    owner: 1,
                },
                XferSeg {
                    span: 2.0,
                    filled: 0.5,
                    owner: 2,
                },
            ],
            names.clone(),
        );
        t0.owner_progress = Some(raw_stats_t0.clone());
        let first = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        assert_eq!(
            first.ops[0].rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "1.0 MB / 4.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "1.0 MB / 4.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
            ]
        );
        assert!(meter.row_rates.is_empty());
        assert_eq!(
            meter
                .row_rate_prev
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![0, 1, 2],
            "one owner-keyed baseline entry per physical channel only"
        );

        // t1 (+1000ms): owner0 is now split into two non-adjacent 2-block runs,
        // each with 1 completed block (total 2, +1 MiB real growth). A per-run
        // rate would see the first run flat and the second as a new baseline,
        // losing the channel's real growth; per-owner cumulative sees +1 MiB/s.
        // owner1 stays one run and really grows by 2 MiB; owner2 stays static.
        let mut t1 = real_sample(
            "/recv/regrouped-owner.bin",
            6 * MIB,
            total,
            6 * MIB,
            vec![
                XferSeg {
                    span: 2.0,
                    filled: 0.5,
                    owner: 0,
                },
                XferSeg {
                    span: 4.0,
                    filled: 0.75,
                    owner: 1,
                },
                XferSeg {
                    span: 2.0,
                    filled: 0.5,
                    owner: 0,
                },
                XferSeg {
                    span: 2.0,
                    filled: 0.5,
                    owner: 2,
                },
            ],
            names.clone(),
        );
        t1.owner_progress = Some(vec![
            OwnerBlockProgress {
                owner: 0,
                total_blocks: 4,
                done_blocks: 2,
                total_bytes: 4 * MIB,
                done_bytes: 2 * MIB,
            },
            OwnerBlockProgress {
                owner: 1,
                total_blocks: 4,
                done_blocks: 3,
                total_bytes: 4 * MIB,
                done_bytes: 3 * MIB,
            },
            OwnerBlockProgress {
                owner: 2,
                total_blocks: 2,
                done_blocks: 1,
                total_bytes: 2 * MIB,
                done_bytes: MIB,
            },
        ]);
        let second = project_receive(ADB, 1, &t1, 720, at(base, 1000), &mut meter, false);
        assert_eq!(
            second.ops[0].rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "2.0 MB / 4.0 MB".to_owned(),
                    rate: "1.0 MB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "3.0 MB / 4.0 MB".to_owned(),
                    rate: "2.0 MB/s".to_owned(),
                    percent: 75,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
            ],
            "split wlan0 still one row with summed growth; owner1 rate stays its own; static owner2 stays"
        );
        assert_eq!(meter.row_rates.len(), 2);
        assert_eq!(
            meter
                .row_rates
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(meter.row_rates.keys().all(|key| key.owner != u8::MAX));

        // t2 (+900ms, a due row-rate sample): layout regroups back to owner0's
        // single 4-block run with the SAME cumulative completed bytes (2 MiB).
        // No new bytes arrived since t1, so the honest rate is 0 KB/s for every
        // incomplete row. Keying by (owner,start) would compare the new/old
        // first-run positions and could report a stale burst; owner totals
        // cancel exactly to zero and owner1's previous 2.0 MB/s is not reused.
        let mut t2 = real_sample(
            "/recv/regrouped-owner.bin",
            6 * MIB,
            total,
            6 * MIB,
            vec![
                XferSeg {
                    span: 4.0,
                    filled: 0.5,
                    owner: 0,
                },
                XferSeg {
                    span: 4.0,
                    filled: 0.75,
                    owner: 1,
                },
                XferSeg {
                    span: 2.0,
                    filled: 0.5,
                    owner: 2,
                },
            ],
            names,
        );
        t2.owner_progress = t1.owner_progress.clone();
        let third = project_receive(ADB, 1, &t2, 720, at(base, 1900), &mut meter, false);
        assert_eq!(
            third.ops[0].rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "2.0 MB / 4.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "3.0 MB / 4.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 75,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
            ],
            "merge-back with unchanged owner totals produces zero rates, never a regroup-only spike"
        );
        assert!(
            meter.row_rates.is_empty(),
            "no owner grew between t1 and t2, so no positive rate may survive regroup"
        );
        assert_eq!(meter.row_rate_prev.len(), 3);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_at, Some(at(base, 1900)));
    }

    #[test]
    fn r9_ten_visible_segments_collapse_to_four_true_owner_rows_without_double_counting() {
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let t0 = r9_ten_segment_sample(R9_T0_DONE_BLOCKS);
        assert_eq!(
            t0.segments.len(),
            10,
            "r9 shape really has ten visible runs"
        );
        assert_eq!(t0.done, 18 * R9_MIB);

        // t0: the interval bar keeps all ten runs, but statistics collapse to
        // four physical owners. Each owner includes its completed small
        // segment(s) AND its active partial segment(s), so none is 已完成.
        let first = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        let op0 = &first.ops[0];
        assert_eq!(op0.state, OpState::Running);
        assert_eq!(
            op0.segments.len(),
            10,
            "bar geometry is intentionally unchanged"
        );
        assert_eq!(
            op0.rows,
            r9_baseline_rows(),
            "ten runs -> exactly four named wlan rows with summed real bytes and progress"
        );
        assert!(op0.rows.iter().all(|row| {
            !row.name.contains("未分配") && row.rate != "已完成" && !row.name.trim().is_empty()
        }));
        assert!(
            meter.row_rates.is_empty(),
            "first sample establishes baseline only"
        );
        let baseline0: Vec<(u8, u64)> = meter
            .row_rate_prev
            .iter()
            .map(|(key, done)| (key.owner, *done))
            .collect();
        assert_eq!(baseline0, r9_owner_baseline_done_bytes());
        assert_eq!(
            baseline0.len(),
            4,
            "one baseline per physical owner, never per run"
        );
        assert_eq!(
            baseline0.iter().map(|(_, done)| *done).sum::<u64>(),
            t0.done,
            "cumulative owner baselines partition overall done exactly"
        );
        assert_eq!(meter.row_rate_at, Some(base));
        assert_eq!(meter.row_path, R9_PATH);

        // t1 (+1000ms): per-segment real growth +1/+3/0/+4 MiB for owners
        // 0..3. Aggregate owner growth is the same 1/3/0/4 MiB (all within one
        // physical owner, disjoint blocks): rates 1/3/0/4 MB/s, not per-run
        // duplicates and not any other owner's throughput.
        let t1 = r9_ten_segment_sample(R9_T1_DONE_BLOCKS);
        assert_eq!(t1.done, 26 * R9_MIB);
        let second = project_receive(ADB, 1, &t1, 720, at(base, 1000), &mut meter, false);
        let op1 = &second.ops[0];
        assert_eq!(op1.state, OpState::Running);
        assert_eq!(op1.percent, 81);
        assert_eq!(op1.segments.len(), 10);
        assert_eq!(op1.rows, r9_grown_rows());
        assert!(
            op1.rows.iter().all(|row| row.rate != "已完成"),
            "completed small segments plus active segments must not be reported as a completed channel"
        );
        let rows_done: u64 = [6_u64, 6, 1, 13].iter().sum::<u64>() * R9_MIB;
        let rows_total: u64 = [7_u64, 8, 2, 15].iter().sum::<u64>() * R9_MIB;
        assert_eq!(
            rows_done, t1.done,
            "rows sum to overall done without double counting"
        );
        assert_eq!(rows_total, t1.total, "rows sum to whole file size once");
        assert!(rows_done <= t1.done && rows_total <= t1.total);
        assert_eq!(
            meter.row_rates.len(),
            3,
            "owners 0, 1 and 3 grew; static owner 2 has no positive rate"
        );
        assert_eq!(
            meter
                .row_rates
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![0, 1, 3]
        );
        let baseline1: Vec<(u8, u64)> = meter
            .row_rate_prev
            .iter()
            .map(|(key, done)| (key.owner, *done))
            .collect();
        assert_eq!(
            baseline1,
            vec![
                (0, 6 * R9_MIB),
                (1, 6 * R9_MIB),
                (2, R9_MIB),
                (3, 13 * R9_MIB),
            ]
        );
        assert_eq!(
            baseline1.iter().map(|(_, done)| *done).sum::<u64>(),
            t1.done
        );
        assert_eq!(meter.row_rate_at, Some(at(base, 1000)));

        // t2 (+1900ms, a due 900ms row-rate sample): identical telemetry is
        // sampled again. Every owner's cumulative delta is zero, so no old
        // 1/3/4 MB/s is held, doubled or re-added; all incomplete rows read
        // 0 KB/s and the byte baseline is unchanged.
        let repeated = project_receive(ADB, 1, &t1, 720, at(base, 1900), &mut meter, false);
        let op2 = &repeated.ops[0];
        let expected_flat: Vec<ChannelRow> = r9_grown_rows()
            .into_iter()
            .map(|mut row| {
                row.rate = "0 KB/s".to_owned();
                row
            })
            .collect();
        assert_eq!(
            op2.rows, expected_flat,
            "repeated sampling of unchanged cumulative bytes cannot repeat earlier growth"
        );
        assert!(
            meter.row_rates.is_empty(),
            "zero deltas produce no positive per-owner rates"
        );
        let baseline2: Vec<(u8, u64)> = meter
            .row_rate_prev
            .iter()
            .map(|(key, done)| (key.owner, *done))
            .collect();
        assert_eq!(
            baseline2, baseline1,
            "repeated sample keeps the same cumulative baseline"
        );
        assert_eq!(meter.row_rate_at, Some(at(base, 1900)));
    }

    #[test]
    fn all_unknown_owner_has_no_rows_and_selects_existing_transfer_placeholder() {
        let base = Instant::now();
        let total = 8 * 1024 * 1024_u64;
        let done = 1_048_576_u64;
        // Whole observable segment space is still u8::MAX: no channel owns an
        // attributable region yet. Registered names alone must not make rows.
        let mut unknown = real_sample(
            "/recv/all-unknown.bin",
            done,
            total,
            done,
            vec![XferSeg {
                span: 8.0,
                filled: 0.125,
                owner: u8::MAX,
            }],
            vec![
                Some("wlan0"),
                Some("wlan0#2"),
                Some("wlan0#3"),
                Some("wlan0#4"),
            ],
        );
        // Production always supplies Some(...); no block has a known owner or
        // responsibility run here, so the authoritative table is legitimately empty.
        unknown.owner_progress = Some(Vec::new());
        let mut meter = SpeedMeter::new(base, done);
        let snap = project_receive(ADB, 1, &unknown, 720, base, &mut meter, false);
        let op = &snap.ops[0];
        assert!(
            op.rows.is_empty(),
            "a u8::MAX aggregate is never a channel row, even when it is the only segment"
        );
        assert_eq!(op.state, OpState::Running);
        assert_eq!(op.percent, 12);
        assert!(!snap.done && !snap.failed && !snap.ended_by_cancel);
        assert_eq!(
            op.segments,
            vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 0.125,
            }],
            "the honest overall bar still reflects real bytes"
        );
        assert_eq!(
            snap.detail_rows(),
            1,
            "zero rows select transfer.rs's existing '这一轮还没有分通道数据' placeholder, which counts as one detail row"
        );
        assert!(meter.row_path.is_empty());
        assert!(meter.row_rate_prev.is_empty());
        assert!(meter.row_rates.is_empty());
        assert!(meter.row_rate_at.is_none());
    }

    #[test]
    fn completed_owners_survive_merged_segments_and_empty_authoritative_table_clears_stale_rows() {
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let t0 = r8_mixed_prefix_sample(R8_TAILS_AT_T0);
        let first = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        assert_eq!(first.ops[0].rows, r8_baseline_rows());
        let t1 = r8_mixed_prefix_sample(R8_TAILS_AT_T1);
        let second = project_receive(ADB, 1, &t1, 720, at(base, 1000), &mut meter, false);
        assert_eq!(second.ops[0].rows, r8_grown_rows());
        assert_eq!(meter.row_rates.len(), 4, "real row rates were sampled");
        assert_eq!(meter.row_rate_prev.len(), 4);

        // All 32 blocks are now complete. FileProgress::segments() folds every
        // run into ONE completed u8::MAX segment, but the pre-merge
        // responsibility runs still hold each physical channel's eight completed
        // blocks. The additive core API recovers all four completed rows instead
        // of losing them to the merge.
        let mut all_done = real_sample(
            R8_PATH,
            R8_TOTAL,
            R8_TOTAL,
            R8_TOTAL,
            vec![XferSeg {
                span: 32.0,
                filled: 1.0,
                owner: u8::MAX,
            }],
            R8_CHANNEL_NAMES.iter().copied().map(Some).collect(),
        );
        all_done.owner_progress = Some(
            (0..4_u8)
                .map(|owner| OwnerBlockProgress {
                    owner,
                    total_blocks: R8_OWNER_TOTAL_BLOCKS,
                    done_blocks: R8_OWNER_TOTAL_BLOCKS,
                    total_bytes: R8_OWNER_TOTAL_BLOCKS * R8_MIB,
                    done_bytes: R8_OWNER_TOTAL_BLOCKS * R8_MIB,
                })
                .collect(),
        );
        let third = project_receive(ADB, 1, &all_done, 720, at(base, 2000), &mut meter, false);
        let op = &third.ops[0];
        assert_eq!(op.state, OpState::Running);
        assert_eq!(op.percent, 99, "raw completion stays capped and unverified");
        assert!(!third.done && !third.failed && !third.ended_by_cancel);
        assert_eq!(
            op.segments,
            vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 1.0,
            }],
            "bar still shows only the merged geometry"
        );
        assert_eq!(
            op.rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "8.0 MB / 8.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "8.0 MB / 8.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "8.0 MB / 8.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
                ChannelRow {
                    name: "4. wlan0#4".to_owned(),
                    amount: "8.0 MB / 8.0 MB".to_owned(),
                    rate: "已完成".to_owned(),
                    percent: 100,
                },
            ],
            "all four owners are recovered as complete from responsibility cumulative blocks, never a 未分配 row"
        );
        assert_eq!(
            op.rows.iter().map(|row| row.percent).collect::<Vec<_>>(),
            vec![100, 100, 100, 100]
        );
        assert_eq!(meter.row_rate_prev.len(), 4);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));

        // If an authoritative table truly has no real responsible owner (only
        // unowned u8::MAX space / telemetry cleared attribution), rows must be empty and all
        // stale row-rate state cleared so the next frame cannot inherit it.
        let mut empty_table = real_sample(
            R8_PATH,
            R8_TOTAL,
            R8_TOTAL,
            R8_TOTAL,
            vec![XferSeg {
                span: 32.0,
                filled: 1.0,
                owner: u8::MAX,
            }],
            R8_CHANNEL_NAMES.iter().copied().map(Some).collect(),
        );
        empty_table.owner_progress = Some(Vec::new());
        let fourth = project_receive(ADB, 1, &empty_table, 720, at(base, 3000), &mut meter, false);
        let op = &fourth.ops[0];
        assert!(
            op.rows.is_empty(),
            "no real owner in the authoritative table: no stale or 未分配 row may remain"
        );
        assert_eq!(op.state, OpState::Running);
        assert_eq!(op.percent, 99);
        assert_eq!(fourth.detail_rows(), 1, "existing placeholder takes over");
        assert!(
            meter.row_rates.is_empty(),
            "rates measured for rows that are now gone must not linger"
        );
        assert!(meter.row_rate_prev.is_empty());
        assert!(meter.row_rate_at.is_none());
        assert!(meter.row_path.is_empty());
    }

    #[test]
    fn paused_r9_aggregated_owner_rows_freeze_and_resume_real_growth_once() {
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let t0 = r9_ten_segment_sample(R9_T0_DONE_BLOCKS);
        let _ = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        let t1 = r9_ten_segment_sample(R9_T1_DONE_BLOCKS);
        let running = project_receive(ADB, 1, &t1, 720, at(base, 1000), &mut meter, false);
        assert_eq!(running.ops[0].rows, r9_grown_rows());
        assert_eq!(meter.row_rates.len(), 3);

        // Pause from t=2000ms through t=3000ms with real telemetry static.
        // Ten visible runs still collapse to four frozen owner rows: amounts
        // and percentages stay at their aggregate values, every incomplete row
        // reads 0 KB/s, and the baseline stores each owner's cumulative bytes
        // once (6+6+1+13 = 26 MiB = overall done), never per-run copies.
        for millis in [2000_u64, 3000] {
            let paused = project_receive(ADB, 1, &t1, 720, at(base, millis), &mut meter, true);
            let op = &paused.ops[0];
            assert_eq!(op.state, OpState::Paused);
            let expected: Vec<ChannelRow> = r9_grown_rows()
                .into_iter()
                .map(|mut row| {
                    row.rate = "0 KB/s".to_owned();
                    row
                })
                .collect();
            assert_eq!(
                op.rows, expected,
                "paused at {millis}ms: aggregate names/amounts/percents freeze, incomplete rows read 0 KB/s"
            );
            assert!(op.rows.iter().all(|row| !row.name.contains("未分配")));
            assert!(meter.row_rates.is_empty());
            let baseline: Vec<(u8, u64)> = meter
                .row_rate_prev
                .iter()
                .map(|(key, done)| (key.owner, *done))
                .collect();
            assert_eq!(
                baseline,
                vec![
                    (0, 6 * R9_MIB),
                    (1, 6 * R9_MIB),
                    (2, R9_MIB),
                    (3, 13 * R9_MIB),
                ],
                "pause baseline at {millis}ms holds owner aggregate completed bytes only"
            );
            assert_eq!(baseline.iter().map(|(_, done)| *done).sum::<u64>(), t1.done);
            assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
            assert_eq!(meter.row_rate_at, Some(at(base, millis)));
        }

        // Resume at t=4000ms with real post-pause growth: owner1's third run
        // gains 1 block and owner3's long run gains 1 block (+2 MiB total).
        // The first tick restarts the rate window at the resume boundary, so
        // amounts/percentages update honestly while all incomplete rows read
        // 0 KB/s; the byte baseline is still the paused aggregate from t1.
        let t2 = r9_ten_segment_sample([2, 2, 4, 2, 1, 1, 2, 2, 4, 8]);
        assert_eq!(t2.done, 28 * R9_MIB);
        let resumed = project_receive(ADB, 1, &t2, 720, at(base, 4000), &mut meter, false);
        let op = &resumed.ops[0];
        assert_eq!(op.state, OpState::Running);
        assert_eq!(
            op.rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "6.0 MB / 7.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 86,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "7.0 MB / 8.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 88,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "4. wlan0#4".to_owned(),
                    amount: "14.0 MB / 15.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 93,
                },
            ],
            "first resumed tick shows real aggregate bytes/percent but waits for a real post-resume rate sample"
        );
        assert!(meter.row_rates.is_empty());
        let baseline_after_resume: Vec<(u8, u64)> = meter
            .row_rate_prev
            .iter()
            .map(|(key, done)| (key.owner, *done))
            .collect();
        assert_eq!(
            baseline_after_resume,
            vec![
                (0, 6 * R9_MIB),
                (1, 6 * R9_MIB),
                (2, R9_MIB),
                (3, 13 * R9_MIB),
            ]
        );
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_at, Some(at(base, 4000)));

        // t=5000ms: one real second after the resume boundary, still the same
        // cumulative t2 telemetry. The window measures each owner's growth
        // since the t1 paused baseline: owner1 +1 MiB and owner3 +1 MiB give
        // 1.0 MB/s each; owner0/owner2 did not grow and read 0 KB/s. Growth
        // that arrived on the unsampled first resumed tick is counted once,
        // and paused wall time contributes nothing.
        let grown = project_receive(ADB, 1, &t2, 720, at(base, 5000), &mut meter, false);
        let op = &grown.ops[0];
        assert_eq!(op.state, OpState::Running);
        assert_eq!(
            op.rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "6.0 MB / 7.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 86,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "7.0 MB / 8.0 MB".to_owned(),
                    rate: "1.0 MB/s".to_owned(),
                    percent: 88,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "1.0 MB / 2.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 50,
                },
                ChannelRow {
                    name: "4. wlan0#4".to_owned(),
                    amount: "14.0 MB / 15.0 MB".to_owned(),
                    rate: "1.0 MB/s".to_owned(),
                    percent: 93,
                },
            ]
        );
        assert_eq!(
            meter
                .row_rates
                .keys()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            vec![1, 3],
            "only owners with real aggregate growth get a positive rate"
        );
        assert_eq!(meter.row_rate_prev.len(), 4);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_at, Some(at(base, 5000)));
    }

    #[test]
    fn new_round_with_mixed_prefix_starts_with_cold_rates_and_no_stale_or_pseudo_rows() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let idle = feed_at(&mut monitor, &snapshot, &fake, base, 0);
        assert!(idle.active.is_empty());

        fake.insert(ADB.to_owned(), r8_mixed_prefix_sample(R8_TAILS_AT_T0));
        let first = feed_at(&mut monitor, &snapshot, &fake, base, 100);
        assert_eq!(first.active.len(), 1);
        assert_eq!(first.active[0].snapshot.ops[0].rows, r8_baseline_rows());

        fake.insert(ADB.to_owned(), r8_mixed_prefix_sample(R8_TAILS_AT_T1));
        let grown = feed_at(&mut monitor, &snapshot, &fake, base, 1100);
        let old_id = grown.active[0].operation_id.clone();
        assert_eq!(grown.active[0].round, 1);
        assert_eq!(grown.active[0].snapshot.ops[0].rows, r8_grown_rows());
        {
            let old_meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert_eq!(old_meter.row_rates.len(), 4);
            assert!(old_meter.row_rates.keys().all(|key| key.owner != u8::MAX));
            assert_eq!(old_meter.row_rate_prev.len(), 4);
        }

        // New round on the same key: cumulative counters regress. The fresh
        // round has the same merged-prefix shape but zero completed tail blocks.
        // Its responsibility runs contain each owner's two completed prefix
        // blocks plus its full six-block tail as pending capacity, so each fresh
        // row honestly starts at 2 MiB done / 8 MiB (25%) with cold 0 KB/s rates
        // (no old round's MB/s).
        fake.insert(ADB.to_owned(), r8_mixed_prefix_sample([0, 0, 0, 0]));
        let frame = feed_at(&mut monitor, &snapshot, &fake, base, 1200);
        assert_eq!(
            frame.retired,
            vec![RetiredReceive {
                session_key: ADB.to_owned(),
                round: 1,
                operation_id: old_id.clone(),
                reason: RetireReason::NewRoundObserved,
            }]
        );
        assert_eq!(frame.active.len(), 1);
        let active = &frame.active[0];
        assert_eq!(active.round, 2);
        assert_ne!(active.operation_id, old_id);
        let fresh = &active.snapshot.ops[0];
        assert_eq!(fresh.state, OpState::Running);
        assert_eq!(fresh.percent, 25);
        assert_eq!(
            fresh.rows,
            vec![
                ChannelRow {
                    name: "1. wlan0".to_owned(),
                    amount: "2.0 MB / 8.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "2. wlan0#2".to_owned(),
                    amount: "2.0 MB / 8.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "3. wlan0#3".to_owned(),
                    amount: "2.0 MB / 8.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
                ChannelRow {
                    name: "4. wlan0#4".to_owned(),
                    amount: "2.0 MB / 8.0 MB".to_owned(),
                    rate: "0 KB/s".to_owned(),
                    percent: 25,
                },
            ],
            "new round rows use only the new round's responsibility cumulative bytes, cold rates, four real channels"
        );
        assert!(fresh.rows.iter().all(|row| !row.name.contains("未分配")));
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert!(
            meter.row_rates.is_empty(),
            "no old per-row rate survives into the new round"
        );
        assert_eq!(meter.row_rate_prev.len(), 4);
        assert!(meter.row_rate_prev.keys().all(|key| key.owner != u8::MAX));
        assert_eq!(meter.row_rate_at, Some(at(base, 1200)));
        assert_eq!(meter.row_path, R8_PATH);
        assert_eq!(meter.overall_speed, 0.0);
    }

    #[test]
    fn names_or_aggregate_fallback_without_real_segments_never_invent_rows() {
        let base = Instant::now();
        // Names exist and bytes exist, but no real receiver segment breakdown.
        let sample = real_sample(
            "/recv/aggregate-only.bin",
            640,
            1000,
            640,
            Vec::new(),
            vec![Some("USB_ADB"), Some("wlan0#1"), Some("wlan0#2")],
        );
        let mut meter = SpeedMeter::new(base, 0);
        let snap = project_receive(ADB, 1, &sample, 720, base, &mut meter, false);
        let op = &snap.ops[0];
        assert!(
            op.rows.is_empty(),
            "registered names alone never create a channel row"
        );
        // The one segment is only the honest overall bar built from real bytes.
        assert_eq!(op.segments.len(), 1);
        assert_eq!(op.segments[0].start, 0.0);
        assert_eq!(op.segments[0].span, 1.0);
        assert!((op.segments[0].filled - 0.64).abs() < 0.0001);
        assert!(meter.row_rate_prev.is_empty() && meter.row_rates.is_empty());

        // Invalid spans are skipped rather than turned into fake zero rows.
        let invalid = real_sample(
            "/recv/invalid-only.bin",
            0,
            1000,
            0,
            vec![
                XferSeg {
                    span: f32::NAN,
                    filled: 1.0,
                    owner: 0,
                },
                XferSeg {
                    span: -3.0,
                    filled: 1.0,
                    owner: 1,
                },
            ],
            vec![Some("USB_ADB"), Some("wlan0#1")],
        );
        let mut meter = SpeedMeter::new(base, 0);
        let snap = project_receive(ADB, 1, &invalid, 720, base, &mut meter, false);
        assert!(snap.ops[0].rows.is_empty());
    }

    #[test]
    fn row_rates_follow_two_real_0_9s_byte_deltas_and_change_truthfully() {
        let total = 4 * 1024 * 1024_u64; // four 1 MiB channel slices
        let names = vec![
            Some("USB_ADB".to_owned()),
            Some("wlan0#1".to_owned()),
            Some("wlan0#2".to_owned()),
            Some("wlan0#3".to_owned()),
        ];
        let make = |fills: [f32; 4], received: u64| -> ReceiveSample {
            let mut segments = Vec::new();
            for (index, filled) in fills.into_iter().enumerate() {
                segments.push(XferSeg {
                    span: 1.0,
                    filled,
                    owner: index as u8,
                });
            }
            ReceiveSample {
                path: "/recv/per-channel.bin".to_owned(),
                done: received,
                total,
                session_bytes: received,
                received_bytes: received,
                files_started: 1,
                segments,
                channel_names: names.clone(),
                owner_progress: None,
                paused: false,
            }
        };
        let base = Instant::now();
        // t0: baseline only. Per-channel completed bytes are 256/128/512/64 KiB.
        let t0 = make([0.25, 0.125, 0.5, 0.0], 917_504);
        let mut meter = SpeedMeter::new(base, t0.received_bytes);
        let first = project_receive(ADB, 1, &t0, 720, base, &mut meter, false);
        assert_eq!(
            first.ops[0]
                .rows
                .iter()
                .map(|r| r.rate.as_str())
                .collect::<Vec<_>>(),
            vec!["0 KB/s", "0 KB/s", "0 KB/s", "0 KB/s"],
            "first sample is a baseline, not a fake burst"
        );
        assert!(meter.row_rates.is_empty());
        assert_eq!(meter.row_rate_at, Some(base));

        // +1000ms: every channel grew by a different real amount:
        // owner0 +256 KiB => 256 KB/s, owner1 +128 KiB => 128 KB/s,
        // owner2 +256 KiB => 256 KB/s, owner3 +64 KiB => 64 KB/s.
        let t1 = make([0.5, 0.25, 0.75, 0.0625], 1_638_400);
        let at1 = at(base, 1000);
        let second = project_receive(ADB, 1, &t1, 720, at1, &mut meter, false);
        let rows1 = &second.ops[0].rows;
        assert_eq!(rows1[0].amount, "512 KB / 1.0 MB");
        assert_eq!(rows1[0].rate, "256 KB/s");
        assert_eq!(rows1[1].rate, "128 KB/s");
        assert_eq!(rows1[2].rate, "256 KB/s");
        assert_eq!(rows1[3].rate, "64 KB/s");
        assert_eq!(
            rows1.iter().map(|r| r.percent).collect::<Vec<_>>(),
            vec![50, 25, 75, 6]
        );
        assert_eq!(meter.row_rate_at, Some(at1));
        assert_eq!(meter.row_rates.len(), 4);

        // +2000ms: real rates change. owner0 stops (0 KB/s), owner1 doubles
        // to 384 KB/s, owner2 slows to 64 KB/s, owner3 stops (0 KB/s).
        let t2 = make([0.5, 0.625, 0.8125, 0.0625], 2_097_152);
        let third = project_receive(ADB, 1, &t2, 720, at(base, 2000), &mut meter, false);
        assert_eq!(
            third.ops[0]
                .rows
                .iter()
                .map(|r| r.rate.as_str())
                .collect::<Vec<_>>(),
            vec!["0 KB/s", "384 KB/s", "64 KB/s", "0 KB/s"]
        );
        assert_eq!(
            third.ops[0]
                .rows
                .iter()
                .map(|r| r.percent)
                .collect::<Vec<_>>(),
            vec![50, 63, 81, 6]
        );
        // Amounts remain real byte snapshots, not rate-derived guesses.
        assert_eq!(third.ops[0].rows[1].amount, "640 KB / 1.0 MB");
        assert_eq!(third.ops[0].rows[2].amount, "832 KB / 1.0 MB");
    }

    /// Shape/range invariants for every emitted live receive-rate curve.
    fn assert_live_curve_valid(curve: &[(f32, f32)]) {
        assert!(curve.len() <= RECEIVE_CURVE_MAX_POINTS, "sample hard bound");
        let mut previous_x: Option<f32> = None;
        for &(x, y) in curve {
            assert!(x.is_finite() && y.is_finite(), "non-finite chart point");
            assert!(
                (0.0..=CURVE_VIEW_WIDTH).contains(&x),
                "x {x} outside viewbox"
            );
            assert!(
                (CHART_TOP_Y..=CHART_BASELINE_Y).contains(&y),
                "y {y} outside band"
            );
            if let Some(px) = previous_x {
                assert!(x >= px, "X must be monotone active time: {px} -> {x}");
            }
            previous_x = Some(x);
        }
    }

    /// Invariants of the retained causal samples and the per-frame Motion.
    fn assert_meter_invariants(meter: &SpeedMeter, motion: &Motion) {
        assert_live_curve_valid(&motion.curve);
        assert_eq!(motion.curve, meter.visible_curve());
        assert!(meter.curve_points.len() <= RECEIVE_CURVE_MAX_POINTS);
        assert!(meter.curve_clock.is_finite() && meter.curve_clock >= 0.0);
        let mut previous: Option<f32> = None;
        for point in &meter.curve_points {
            assert!(point.clock.is_finite() && point.y.is_finite());
            assert!(point.clock >= 0.0 && point.clock <= meter.curve_clock);
            if let Some(previous_clock) = previous {
                assert!(
                    point.clock > previous_clock,
                    "samples are strictly ordered causal time"
                );
            }
            previous = Some(point.clock);
            assert!((CHART_TOP_Y..=CHART_BASELINE_Y).contains(&point.y));
        }
        assert!(motion.overall_speed.is_finite() && motion.overall_speed >= 0.0);
        assert!(motion.curve_speed.is_finite() && motion.curve_speed >= 0.0);
        assert!((CHART_TOP_Y..=CHART_BASELINE_Y).contains(&motion.guide_y));
        assert_eq!(motion.guide_y, motion.guide_y.round());
    }

    #[test]
    fn live_receive_curve_is_a_bounded_causal_rolling_time_history() {
        let base = Instant::now();
        let total = 8 * 1024 * 1024 * 1024_u64;
        let rate = 8_000_000_u64;
        let mut meter = SpeedMeter::new(base, 0);
        let mut received = 0_u64;
        let mut last_count = 0_usize;
        let mut first_point_ms = None;
        let mut mid_points: Vec<RatePoint> = Vec::new();
        for t in (0..=40_000_u64).step_by(16) {
            if t > 0 {
                received += rate * 16 / 1000;
            }
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            assert_meter_invariants(&meter, &motion);
            assert_eq!(
                meter.last_received, received,
                "raw bytes are never rewritten"
            );
            assert_eq!(motion.overall_speed, meter.overall_speed);
            assert_eq!(motion.curve_speed, meter.overall_speed as f32);
            assert!(!motion.stalled);
            if meter.curve_points.len() > last_count {
                assert_eq!(
                    meter.curve_points.len(),
                    last_count + 1,
                    "one causal sample per publish"
                );
                let point = *meter.curve_points.back().unwrap();
                assert_eq!(point.clock, meter.curve_clock);
                assert_eq!(
                    point.y,
                    chart_rate_y(motion.curve_speed),
                    "a sample height is only the fixed-scale display rate of real bytes"
                );
                assert_eq!(
                    motion.curve.last().copied(),
                    Some((motion.curve.last().unwrap().0, point.y))
                );
                first_point_ms.get_or_insert(t);
                last_count = meter.curve_points.len();
            }
            if t == 0 || t <= 48 {
                assert_eq!(
                    meter.curve_points.len(),
                    0,
                    "no point before 50ms of real elapsed data"
                );
            }
            if t == 14_992 {
                mid_points = meter.curve_points.iter().copied().collect();
                assert!(mid_points.len() > 100);
                assert!(
                    motion.curve.first().unwrap().0 < 5.0,
                    "history starts at the left edge"
                );
                assert!(motion.curve.last().unwrap().0 > 480.0);
                assert!(
                    motion.curve.last().unwrap().0 < 500.0,
                    "~15s is halfway across a 30s window"
                );
            }
        }
        let first = first_point_ms.expect("real steady growth creates points");
        assert!(
            (64..=96).contains(&first),
            "first real 50ms+ sample at {first}ms"
        );
        assert!(
            last_count > 500,
            "a 30s rolling window holds real steady samples: {last_count}"
        );
        assert_eq!(last_count, RECEIVE_CURVE_MAX_POINTS.min(last_count));
        let motion = meter.visible_curve();
        assert_live_curve_valid(&motion);
        assert!(
            (meter.curve_clock - SPEED_CURVE_WINDOW.as_secs_f32()).abs() < 0.03
                || meter.curve_clock > 30.0,
            "clock is active elapsed time"
        );
        assert!((meter.curve_clock - 40.0).abs() < 0.03);
        assert!(
            motion.first().unwrap().0 < 5.0,
            "oldest retained point is at the left edge"
        );
        assert!(
            motion.last().unwrap().0 > 990.0,
            "live sample sits at the right edge"
        );
        let start = meter.curve_clock - SPEED_CURVE_WINDOW.as_secs_f32();
        let mut kept = 0_usize;
        let mut evicted = 0_usize;
        for point in &mid_points {
            if point.clock >= start {
                kept += 1;
                assert!(
                    meter.curve_points.contains(point),
                    "retained real sample keeps clock and height"
                );
            } else {
                evicted += 1;
                assert!(!meter.curve_points.contains(point));
            }
        }
        assert!(
            kept > 100 && evicted > 100,
            "the window scrolled: kept {kept}, evicted {evicted}"
        );
        for point in &meter.curve_points {
            let x = ((point.clock - start) / SPEED_CURVE_WINDOW.as_secs_f32() * CURVE_VIEW_WIDTH)
                .clamp(0.0, CURVE_VIEW_WIDTH);
            assert!(motion.iter().any(|&(px, py)| px == x && py == point.y));
        }
        assert!(
            meter.overall_speed > 7_500_000.0,
            "display rate tracks the real 8 MB/s byte growth"
        );
    }

    #[test]
    fn receive_curve_falls_visibly_from_an_early_fast_start_to_a_10mb_limit() {
        // Real byte growth for the user scenario: 3.25 GiB file, a fast early
        // phase at 300 MB/s (saturating the fixed scale at the top) and then a
        // 10 MB/s limit. The early peak must never lock a range that flattens
        // the limited rate onto the baseline.
        let base = Instant::now();
        let total = 3_489_660_928_u64;
        let high = 300_000_000.0_f64;
        let low = 10_000_000.0_f64;
        let limit_at = 2496_u64; // a 16ms frame boundary
        let duration = 18_000_u64;
        let rate_at = |t: u64| if t < limit_at { high } else { low };
        let mut meter = SpeedMeter::new(base, 0);
        let mut received_f = 0.0_f64;
        let mut peak_tip = 0.0_f32;
        let mut peak_guide = 0.0_f32;
        let mut peak_speed = 0.0_f64;
        let mut tail_after_2_5s: Option<(f32, f32)> = None;
        let mut final_tip = 0.0_f32;
        let mut final_guide = 0.0_f32;
        let mut final_speed = 0.0_f64;
        for t in (0..=duration).step_by(16) {
            if t > 0 {
                received_f += rate_at(t - 16) * 0.016;
            }
            let received = received_f.round() as u64;
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            assert_meter_invariants(&meter, &motion);
            assert!(motion.curve_speed.is_finite() && motion.curve_speed >= 0.0);
            if t == limit_at - 16 {
                peak_tip = motion.curve.last().unwrap().1;
                peak_guide = motion.guide_y;
                peak_speed = motion.overall_speed;
            }
            if t == limit_at + 2512 {
                tail_after_2_5s = Some((motion.curve.last().unwrap().1, motion.guide_y));
            }
            if t == duration {
                final_tip = motion.curve.last().unwrap().1;
                final_guide = motion.guide_y;
                final_speed = motion.overall_speed;
                assert_eq!(final_tip, chart_rate_y(motion.curve_speed));
                assert_eq!(final_guide, chart_rate_y(motion.curve_speed).round());
                let shown_fraction = received as f32 / total as f32;
                assert!(
                    shown_fraction > 0.25 && shown_fraction < 0.27,
                    "at 25% progress, got {shown_fraction}"
                );
            }
        }
        let expected_low_y = chart_rate_y(low as f32);
        assert!(
            peak_speed > 250_000_000.0,
            "early rate is real and fast: {peak_speed}"
        );
        assert!(
            peak_tip <= CHART_TOP_Y + 0.01,
            "fast start is at the top of the fixed scale: {peak_tip}"
        );
        assert!(peak_guide <= CHART_TOP_Y + 1.0);
        assert!(
            (final_speed - low).abs() / low < 0.03,
            "display rate settles at the real limit: {final_speed}"
        );
        assert!(
            (final_tip - expected_low_y).abs() < 0.05,
            "tip {final_tip} vs fixed-scale {expected_low_y}"
        );
        let drop = final_tip - peak_tip;
        assert!(
            drop > 25.0,
            "latest curve height must drop clearly, got only {drop}px"
        );
        assert!(
            final_tip < CHART_BASELINE_Y - 18.0,
            "10 MB/s stays visibly above the baseline: tip {final_tip}, baseline {CHART_BASELINE_Y}"
        );
        assert!(final_guide - peak_guide > 25.0, "guide also drops clearly");
        assert!(final_guide < CHART_BASELINE_Y as f32 - 18.0);
        let (tip_at_2_5s, guide_at_2_5s) =
            tail_after_2_5s.expect("sample 2.5 seconds after the limit");
        assert!(
            tip_at_2_5s > peak_tip + 15.0,
            "2.5s after the limit the live tip has dropped clearly: {tip_at_2_5s} vs peak {peak_tip}"
        );
        assert!(
            guide_at_2_5s > peak_guide + 15.0,
            "2.5s after the limit the guide has dropped clearly: {guide_at_2_5s} vs peak {peak_guide}"
        );
        assert!(
            tip_at_2_5s <= expected_low_y + 0.5,
            "and the live tip has reached the limited plateau, not just a small dip: {tip_at_2_5s} vs {expected_low_y}"
        );
        // Early high-speed samples remain at their measured top height; later
        // low-speed samples were appended lower, never overwriting history.
        assert!(
            meter
                .curve_points
                .iter()
                .filter(|p| p.y <= CHART_TOP_Y + 0.01)
                .count()
                > 20
        );
        assert!(
            meter
                .curve_points
                .iter()
                .filter(|p| (p.y - expected_low_y).abs() < 0.5)
                .count()
                > 50
        );
        // A meter that only ever saw the same real 10 MB/s rate maps to the
        // same height: no warm-up/later-peak adaptive rescale is involved.
        let mut control = SpeedMeter::new(base, 0);
        let mut control_received = 0_u64;
        let control_total = 8 * 1024 * 1024 * 1024_u64;
        for t in (0..=10_000_u64).step_by(16) {
            if t > 0 {
                control_received += (low * 0.016).round() as u64;
            }
            let fraction = control_received as f32 / control_total as f32;
            control.observe(
                at(base, t),
                control_received,
                fraction,
                fraction,
                false,
                false,
            );
        }
        let control_tip = control.visible_curve().last().unwrap().1;
        assert!(
            (control_tip - final_tip).abs() < 0.15,
            "same rate, same height: {control_tip} vs {final_tip}"
        );
    }

    #[test]
    fn low_real_rates_stay_visible_above_baseline_on_the_fixed_scale() {
        let base = Instant::now();
        let total = 8 * 1024 * 1024 * 1024_u64;
        let mut tips = Vec::new();
        for (rate, min_height) in [(1_000_000_u64, 6.0_f32), (500_000, 4.0), (250_000, 3.0)] {
            let mut meter = SpeedMeter::new(base, 0);
            let mut received = 0_u64;
            let mut motion = None;
            for t in (0..=3000_u64).step_by(16) {
                if t > 0 {
                    received += rate * 16 / 1000;
                }
                let fraction = received as f32 / total as f32;
                let next = meter.observe(at(base, t), received, fraction, fraction, false, false);
                assert_meter_invariants(&meter, &next);
                motion = Some(next);
            }
            let motion = motion.unwrap();
            let rate_f = rate as f64;
            assert!((motion.overall_speed - rate_f).abs() / rate_f < 0.03);
            let tip = motion.curve.last().expect("real low-rate samples exist").1;
            let height = CHART_BASELINE_Y - tip;
            assert!(
                height >= min_height,
                "{rate} B/s must stay visible, height {height}px, tip {tip}"
            );
            assert_eq!(tip, chart_rate_y(motion.curve_speed));
            assert_eq!(motion.guide_y, chart_rate_y(motion.curve_speed).round());
            assert!((CHART_BASELINE_Y - motion.guide_y) >= min_height - 0.5);
            assert!(meter.curve_points.len() > 30);
            tips.push(tip);
        }
        // Slower real rates sit lower on screen (larger y), not glued to top or bottom.
        assert!(tips[0] < tips[1] && tips[1] < tips[2]);
        assert!(tips[2] < CHART_BASELINE_Y - 3.0);
    }

    /// Deterministic variable throughput profile (bytes/s for that interval):
    /// 4 MB/s warm-up -> 1 MB/s -> ramp to 3 MB/s -> fall to 0.5 MB/s -> ramp
    /// to 2.5 MB/s -> steady.
    fn variable_regression_rate(elapsed_ms: u64) -> u64 {
        match elapsed_ms {
            0..=599 => 4_000_000,
            600..=1099 => 1_000_000,
            1100..=1599 => 1_000_000 + (elapsed_ms - 1100) * 4_000,
            1600..=2099 => 3_000_000 - (elapsed_ms - 1600) * 5_000,
            2100..=2599 => 500_000 + (elapsed_ms - 2100) * 4_000,
            _ => 2_500_000,
        }
    }

    #[test]
    fn real_rate_swings_sample_only_measured_rates_and_keep_scrolling_samples_immutable() {
        let base = Instant::now();
        let total = 8 * 1024 * 1024 * 1024_u64;
        let mut meter = SpeedMeter::new(base, 0);
        let mut received = 0_u64;
        let mut previous_count = 0_usize;
        let mut min_y = CHART_BASELINE_Y;
        let mut max_y = CHART_TOP_Y;
        let mut mid_points: Vec<RatePoint> = Vec::new();
        for t in (0..=40_000_u64).step_by(16) {
            if t > 0 {
                received += variable_regression_rate(t - 16) * 16 / 1000;
            }
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            assert_meter_invariants(&meter, &motion);
            assert_eq!(meter.last_received, received);
            assert_eq!(motion.overall_speed, meter.overall_speed);
            assert!(
                (meter.curve_clock - (t as f32 / 1000.0)).abs() < 0.01,
                "clock tracks active time at {t}ms: {} vs {}",
                meter.curve_clock,
                t as f32 / 1000.0
            );
            if meter.curve_points.len() > previous_count {
                assert_eq!(meter.curve_points.len(), previous_count + 1);
                let point = *meter.curve_points.back().unwrap();
                assert_eq!(point.y, chart_rate_y(motion.curve_speed));
                assert_eq!(point.clock, meter.curve_clock);
                min_y = min_y.min(point.y);
                max_y = max_y.max(point.y);
                previous_count = meter.curve_points.len();
            }
            if t == 12_000 {
                mid_points = meter.curve_points.iter().copied().collect();
            }
        }
        assert!(previous_count > 500);
        assert!(min_y < 64.0, "4 MB/s phase rises visibly, lowest y {min_y}");
        // The causal 1800ms window + EMA smooths the brief 0.5 MB/s trough
        // into a lower displayed rate (~1.7 MB/s), which still visibly lowers
        // the curve by several pixels relative to the fast 4 MB/s phase.
        assert!(
            max_y > 66.0,
            "slow-rate swing lowers the curve visibly, highest y {max_y}"
        );
        assert!(
            max_y - min_y > 3.5,
            "real swings are visible, span {}px",
            max_y - min_y
        );
        // Samples scrolled out only by age; retained samples keep their exact
        // clock and measured height. Rate changes never rescale old points.
        let start = meter.curve_clock - SPEED_CURVE_WINDOW.as_secs_f32();
        let mut kept = 0_usize;
        let mut evicted = 0_usize;
        for point in &mid_points {
            if point.clock >= start {
                kept += 1;
                assert!(meter.curve_points.contains(point));
            } else {
                evicted += 1;
                assert!(!meter.curve_points.contains(point));
            }
        }
        assert!(kept > 20 && evicted > 20, "kept {kept}, evicted {evicted}");
        let visible = meter.visible_curve();
        assert_live_curve_valid(&visible);
        for (point, &(_, y)) in meter.curve_points.iter().zip(visible.iter()) {
            assert_eq!(point.y, y);
        }
        assert!(meter.overall_speed > 2_000_000.0 && meter.overall_speed < 3_000_000.0);
    }

    #[test]
    fn blocky_low_rate_jitter_never_invents_frames_or_a_fake_range() {
        let base = Instant::now();
        let total = 64 * 1024 * 1024_u64;
        let block = 64 * 1024_u64;
        let jitter = [180_u64, 240, 210, 220, 190, 230, 205, 215];
        let mut meter = SpeedMeter::new(base, 0);
        let mut received = 0_u64;
        let mut next_block_at = 120_u64;
        let mut next_jitter = 0_usize;
        let mut previous_count = 0_usize;
        let mut completed_blocks = 0_u64;
        for t in (0..=12_000_u64).step_by(16) {
            if t >= next_block_at && received < total {
                received += block;
                completed_blocks += 1;
                next_block_at += jitter[next_jitter % jitter.len()];
                next_jitter += 1;
            }
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            assert_meter_invariants(&meter, &motion);
            assert_eq!(meter.last_received, received);
            assert_eq!(
                received,
                completed_blocks * block,
                "only real completed blocks are counted"
            );
            if meter.curve_points.len() > previous_count {
                assert_eq!(meter.curve_points.len(), previous_count + 1);
                let point = *meter.curve_points.back().unwrap();
                assert_eq!(point.y, chart_rate_y(motion.curve_speed));
                assert!(point.y >= CHART_TOP_Y && point.y <= CHART_BASELINE_Y);
                previous_count = meter.curve_points.len();
            }
        }
        assert!(previous_count > 20);
        let visible = meter.visible_curve();
        let tip = visible.last().unwrap().1;
        let average = completed_blocks * block;
        let average_rate = average as f32 / 12.0;
        assert!(average_rate > 200_000.0 && average_rate < 400_000.0);
        // Low real rate with whole-block jitter stays inside the fixed band,
        // finite, and visibly above the baseline rather than switching scale.
        assert!(
            tip < CHART_BASELINE_Y - 2.0,
            "low jittery rate visible, tip {tip}"
        );
        assert!(
            tip > chart_rate_y(2_000_000.0),
            "and not mapped as a fast rate"
        );
        assert!(visible.iter().all(|&(_, y)| y < CHART_BASELINE_Y));
        assert!(visible.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    }

    #[test]
    fn sub_threshold_real_rate_stays_idle_until_a_meaningful_real_rate_starts_the_curve() {
        // 500 B/s is real positive byte growth but below the 1024 B/s ready
        // floor. It must not paint a fake point or jump to the top of the band.
        let base = Instant::now();
        let total = 100_000_000_u64;
        let mut meter = SpeedMeter::new(base, 0);
        let mut received = 0_u64;
        let mut count_at_1s = 0_usize;
        let mut last = None;
        for t in (0..=2800_u64).step_by(16) {
            if t > 0 {
                // 500 B/s through 1s, then a real 2000 B/s phase.
                received += if t <= 1000 { 8 } else { 32 };
            }
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            if t <= 1000 {
                assert_meter_invariants(&meter, &motion);
                assert!(
                    motion.curve.is_empty(),
                    "sub-threshold rate invents no point at t={t}"
                );
                assert!(meter.curve_points.is_empty());
                assert!(!meter.curve_started);
                assert_eq!(motion.guide_y, CHART_BASELINE_Y);
                if t >= 64 {
                    assert!(meter.overall_speed > 0.0 && meter.overall_speed < 1024.0);
                }
            }
            if t == 1000 {
                count_at_1s = meter.curve_points.len();
            }
            last = Some(motion);
        }
        assert_eq!(count_at_1s, 0);
        let last = last.expect("final frame");
        assert_meter_invariants(&meter, &last);
        assert!(
            meter.curve_started && !meter.curve_points.is_empty(),
            "meaningful rate starts real sampling"
        );
        assert!(last.curve.len() <= RECEIVE_CURVE_MAX_POINTS);
        let tip = last.curve.last().unwrap().1;
        assert!(
            tip < CHART_BASELINE_Y,
            "2000 B/s is a tiny but real visible height: {tip}"
        );
        assert!(
            tip >= chart_rate_y(2000.0) - 0.01,
            "never mapped above its real fixed-scale height"
        );
        assert_eq!(tip, meter.curve_points.back().unwrap().y);
        assert!(
            (tip - chart_rate_y(last.curve_speed)).abs() < 0.01,
            "tip matches the current real smoothed rate within one cadence"
        );
        assert_eq!(last.guide_y, chart_rate_y(last.curve_speed).round());
        assert_eq!(meter.last_received, received, "raw bytes stay untouched");
    }

    #[test]
    fn raw_completion_freezes_the_measured_history_and_appends_no_final_point() {
        let base = Instant::now();
        for (rate, label) in [(4_000_000_u64, "high"), (500_000_u64, "low")] {
            let total = rate;
            let mut meter = SpeedMeter::new(base, 0);
            let mut frozen_curve: Option<Vec<(f32, f32)>> = None;
            let mut frozen_count = 0_usize;
            let mut frozen_clock = 0.0_f32;
            let mut saw_complete = false;
            let mut previous_clock = 0.0_f32;
            let mut last_live_speed = 0.0_f32;
            for t in (0..=3000_u64).step_by(16) {
                let received = (rate * t.min(1000) / 1000).min(total);
                let raw_complete = t >= 1000;
                let fraction = received as f32 / total as f32;
                let motion = meter.observe(
                    at(base, t),
                    received,
                    fraction,
                    fraction,
                    raw_complete,
                    false,
                );
                assert_meter_invariants(&meter, &motion);
                if raw_complete {
                    let curve = frozen_curve.get_or_insert_with(|| {
                        saw_complete = true;
                        frozen_count = meter.curve_points.len();
                        frozen_clock = meter.curve_clock;
                        assert!(
                            frozen_count > 5,
                            "{label}: real samples exist before completion"
                        );
                        let last = motion
                            .curve
                            .last()
                            .copied()
                            .expect("completed history kept");
                        assert_eq!(
                            last.1,
                            chart_rate_y(last_live_speed),
                            "{label}: frozen tip is the last real pre-completion measured height"
                        );
                        assert!(
                            last.1 < CHART_BASELINE_Y - 3.0,
                            "{label}: last real rate remains visible"
                        );
                        assert!(!motion.flow_on, "{label}: no glow over completed data");
                        motion.curve.clone()
                    });
                    assert_eq!(saw_complete, true);
                    // No synthetic final/zero point: the completed frames keep
                    // exactly the measured curve and active clock, no matter how
                    // long the verification phase stays open.
                    assert_eq!(
                        &motion.curve, curve,
                        "{label}: curve changed after raw completion at t={t}"
                    );
                    assert_eq!(meter.curve_points.len(), frozen_count);
                    assert_eq!(meter.curve_clock, frozen_clock);
                    assert!(
                        motion.curve.iter().all(|&(_, y)| y < CHART_BASELINE_Y),
                        "{label}: no fabricated zero tail"
                    );
                    if t == 3000 {
                        assert_eq!(
                            motion.guide_y, CHART_BASELINE_Y,
                            "{label}: current speed is zero after stall"
                        );
                        assert_eq!(motion.curve_speed, 0.0);
                        assert_eq!(meter.overall_speed, 0.0);
                    }
                } else {
                    last_live_speed = motion.curve_speed;
                    if t > 0 {
                        assert!(
                            (meter.curve_clock - (previous_clock + 0.016)).abs() < 0.0001,
                            "active clock advances when bytes remain at t={t}"
                        );
                    }
                    assert_eq!(meter.overall_speed, motion.overall_speed);
                }
                previous_clock = meter.curve_clock;
            }
            assert!(saw_complete, "{label}: reached raw completion");
            assert!(frozen_count > 5);
        }
    }

    #[test]
    fn short_and_long_pause_freeze_the_receive_curve_and_resume_only_on_new_bytes() {
        let base = Instant::now();
        let total = 32 * 1024 * 1024_u64;
        let rate = 4_000_000_u64;
        let pause_start = 900_u64;
        for resume_first in [1364_u64, 6020_u64] {
            let mut meter = SpeedMeter::new(base, 0);
            let mut received = 0_u64;
            let mut previous_rate = 0_u64;
            let mut pre_curve: Vec<(f32, f32)> = Vec::new();
            let mut pre_points: Vec<RatePoint> = Vec::new();
            let mut pre_clock = 0.0_f32;
            let mut pre_overall = 0.0_f64;
            let mut pre_height = 0.0_f32;
            let mut saw_paused = false;
            let mut paused_frames = 0_usize;
            let mut saw_resume = false;
            let mut saw_new_post_resume_point = false;
            for t in (100..=resume_first + 600).step_by(16) {
                if t > 100 {
                    received += previous_rate * 16 / 1000;
                }
                let paused = t >= pause_start && t < resume_first;
                previous_rate = if paused { 0 } else { rate };
                let fraction = received as f32 / total as f32;
                let motion =
                    meter.observe(at(base, t), received, fraction, fraction, false, paused);
                if t == pause_start - 16 {
                    pre_curve = motion.curve.clone();
                    pre_points = meter.curve_points.iter().copied().collect();
                    pre_clock = meter.curve_clock;
                    pre_overall = meter.overall_speed;
                    pre_height = pre_curve.last().expect("pre-pause measured frontier").1;
                    assert!(pre_points.len() > 10);
                    assert!(
                        pre_height < CHART_BASELINE_Y - 5.0,
                        "pre-pause height {pre_height}"
                    );
                    assert!(pre_overall > 3_000_000.0);
                }
                if paused {
                    saw_paused = true;
                    paused_frames += 1;
                    assert_meter_invariants(&meter, &motion);
                    // Complete freeze: speed, active clock, stored samples and
                    // visible curve all stay byte-for-byte identical. Only the
                    // current-rate guide and flow drop to idle for the pause.
                    assert_eq!(
                        meter.overall_speed, pre_overall,
                        "pause preserves real overall speed"
                    );
                    assert_eq!(
                        meter.curve_clock, pre_clock,
                        "paused wall time never advances the clock"
                    );
                    assert_eq!(
                        meter.curve_points.len(),
                        pre_points.len(),
                        "pause appends nothing"
                    );
                    assert!(meter
                        .curve_points
                        .iter()
                        .copied()
                        .eq(pre_points.iter().copied()));
                    assert_eq!(
                        motion.curve, pre_curve,
                        "visible paused curve is frozen at t={t}"
                    );
                    assert_eq!(motion.curve.last().unwrap().1, pre_height);
                    assert_eq!(motion.curve_speed, 0.0);
                    assert_eq!(motion.guide_y, CHART_BASELINE_Y);
                    assert!(!motion.stalled);
                    assert!(!motion.flow_on && motion.flow == 0.0);
                    assert_eq!(motion.curve.len() <= RECEIVE_CURVE_MAX_POINTS, true);
                } else if t == resume_first {
                    saw_resume = true;
                    assert_meter_invariants(&meter, &motion);
                    assert_eq!(
                        meter.overall_speed, pre_overall,
                        "resume holds the real pre-pause estimate"
                    );
                    assert_eq!(
                        meter.curve_clock, pre_clock,
                        "first resumed tick adds zero elapsed time"
                    );
                    assert_eq!(meter.curve_points.len(), pre_points.len());
                    assert!(meter
                        .curve_points
                        .iter()
                        .copied()
                        .eq(pre_points.iter().copied()));
                    assert_eq!(
                        motion.curve, pre_curve,
                        "no fake dip or catch-up spike on resume"
                    );
                    assert_eq!(motion.curve.last().unwrap().1, pre_height);
                    assert_eq!(
                        motion.guide_y, CHART_BASELINE_Y,
                        "not-yet-measurable resumed tick stays idle"
                    );
                    assert!(!motion.stalled);
                    assert!(
                        pre_height < CHART_BASELINE_Y - 5.0,
                        "recorded curve never pulled to baseline"
                    );
                } else if t > resume_first {
                    assert_meter_invariants(&meter, &motion);
                    assert!(meter.overall_speed > 3_000_000.0 && meter.overall_speed.is_finite());
                    assert!(meter.curve_clock >= pre_clock);
                    assert_eq!(
                        &meter
                            .curve_points
                            .iter()
                            .copied()
                            .take(pre_points.len())
                            .collect::<Vec<_>>(),
                        &pre_points,
                        "pre-pause samples are immutable after resume"
                    );
                    // The original history stays at its exact time positions:
                    // its window has not scrolled during this short round.
                    assert_eq!(&motion.curve[..pre_curve.len()], pre_curve.as_slice());
                    assert!(meter.curve_points.len() >= pre_points.len());
                    if meter.curve_points.len() > pre_points.len() {
                        saw_new_post_resume_point = true;
                        let added: Vec<RatePoint> = meter
                            .curve_points
                            .iter()
                            .copied()
                            .skip(pre_points.len())
                            .collect();
                        let last = *added.last().unwrap();
                        assert!(
                            last.clock > pre_clock,
                            "new samples use only post-resume active time"
                        );
                        let motion_last = *motion.curve.last().unwrap();
                        if meter.curve_points.len() == pre_points.len() + 1 {
                            assert_eq!(last.y, chart_rate_y(motion.curve_speed));
                            assert_eq!(motion_last.1, last.y);
                        }
                        for point in &added {
                            assert!(point.y.is_finite() && point.y < CHART_BASELINE_Y - 4.0);
                            assert!(point.clock <= meter.curve_clock);
                        }
                    }
                    if t == resume_first + 600 {
                        // Three 50ms+ measured intervals after the zero-dt tick.
                        let active = meter.curve_clock - pre_clock;
                        assert!(
                            (active - 0.600).abs() < 0.07,
                            "only post-resume active time counts: {active}"
                        );
                        assert_eq!(motion.guide_y, chart_rate_y(motion.curve_speed).round());
                        assert!(motion.guide_y < CHART_BASELINE_Y - 5.0);
                        assert!(!meter.curve_points.iter().any(|p| p.y >= CHART_BASELINE_Y));
                    }
                }
            }
            assert!(saw_paused && paused_frames > 10);
            assert!(saw_resume && saw_new_post_resume_point);
            if resume_first - pause_start > SPEED_STALL_ZERO_AFTER.as_millis() as u64 {
                assert!(
                    meter.overall_speed > 0.0,
                    "over-4s pause did not trigger a fake stall"
                );
            }
        }
    }

    /// Deterministic four-channel receive telemetry used by pause/rows tests.
    /// Channel 0 is already complete; channels 1..=3 grow by a constant real
    /// aggregate 1,310,720 B/s for elapsed_ms of transfer time (total 8 MiB).
    fn local_pause_growth_sample(elapsed_ms: u64) -> ReceiveSample {
        const TOTAL: u64 = 8 * 1024 * 1024;
        const SLICE: u64 = 2 * 1024 * 1024;
        const STARTS: [u64; 4] = [2_097_152, 262_144, 524_288, 131_072];
        const GROWTH: [u64; 4] = [0, 524_288, 524_288, 262_144];
        let mut done = 0_u64;
        let mut segments = Vec::with_capacity(4);
        for index in 0..4 {
            let grown = GROWTH[index].saturating_mul(elapsed_ms) / 1000;
            let bytes = (STARTS[index] + grown).min(SLICE);
            done += bytes;
            let filled = (bytes as f64 / SLICE as f64) as f32;
            segments.push(XferSeg {
                span: 1.0,
                filled,
                owner: index as u8,
            });
        }
        ReceiveSample {
            path: "/recv/local-paused.bin".to_owned(),
            done,
            total: TOTAL,
            session_bytes: done,
            received_bytes: done,
            files_started: 1,
            segments,
            owner_progress: None,
            channel_names: vec![
                Some("USB_ADB".to_owned()),
                Some("wlan0#1".to_owned()),
                Some("wlan0#2".to_owned()),
                Some("wlan0#3".to_owned()),
            ],
            paused: false,
        }
    }

    fn pre_overall_positive(overall: f64) -> bool {
        overall > 500_000.0 && overall.is_finite()
    }

    #[test]
    fn paused_projection_freezes_over_four_seconds_then_resumes_same_round_without_fake_peak_or_stall(
    ) {
        const RESUME_RATE_BPS: f64 = 1_310_720.0;
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        fake.insert(ADB.to_owned(), blank("", 0));
        let idle = feed_at(&mut monitor, &snapshot, &fake, base, 0);
        assert!(idle.active.is_empty());

        let mut last = None;
        for millis in (100..=1100_u64).step_by(50) {
            fake.insert(ADB.to_owned(), local_pause_growth_sample(millis - 100));
            last = Some(feed_at(&mut monitor, &snapshot, &fake, base, millis));
        }
        let last = last.expect("pre-pause frame");
        let pre_id = last.active[0].operation_id.clone();
        let pre_op = last.active[0].snapshot.ops[0].clone();
        let pre_curve = pre_op.curve.clone();
        assert_eq!(last.active[0].round, 1);
        assert_eq!(pre_op.state, OpState::Running);
        assert_eq!(pre_op.percent, 51);
        assert!(pre_op.flow_on, "real steady growth lights collapsed flow");
        assert_eq!(pre_op.rows.len(), 4);
        assert_eq!(pre_op.rows[0].rate, "已完成");
        for row in pre_op.rows.iter().skip(1) {
            assert_ne!(row.rate, "0 KB/s");
        }
        assert_live_curve_valid(&pre_curve);
        assert!(pre_curve.len() > 5, "real pre-pause rate history exists");
        let pre_height = pre_curve.last().unwrap().1;
        assert!(
            pre_height < CHART_BASELINE_Y - 5.0,
            "pre-pause live frontier visible: {pre_height}"
        );
        let (pre_overall, pre_clock, pre_points, pre_fill) = {
            let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert!(pre_overall_positive(meter.overall_speed));
            assert!(
                (meter.curve_clock - 1.0).abs() < 0.03,
                "pre-pause active clock {}",
                meter.curve_clock
            );
            assert_eq!(meter.curve_points.len(), pre_curve.len());
            (
                meter.overall_speed,
                meter.curve_clock,
                meter.curve_points.iter().copied().collect::<Vec<_>>(),
                pre_op.chart_fill,
            )
        };
        assert_eq!(pre_op.guide_y, chart_rate_y(pre_overall as f32).round());
        assert!(pre_op.guide_y < CHART_BASELINE_Y - 5.0);
        assert!((pre_fill - 0.515625).abs() < 0.001);

        let pause_begin = 1150_u64;
        let pause_end = 7000_u64;
        let mut previous_paused_curve: Option<Vec<(f32, f32)>> = None;
        for millis in (pause_begin..=pause_end).step_by(50) {
            fake.insert(ADB.to_owned(), local_pause_growth_sample(1000));
            let frame =
                monitor.sample_with_at_paused(&snapshot, at(base, millis), true, read_from(&fake));
            assert!(
                frame.retired.is_empty(),
                "pause never retires at {millis}ms"
            );
            assert_eq!(frame.active.len(), 1);
            let active = &frame.active[0];
            assert_eq!(active.session_key, ADB);
            assert_eq!(active.round, 1);
            assert_eq!(active.operation_id, pre_id);
            assert!(
                !active.snapshot.done
                    && !active.snapshot.failed
                    && !active.snapshot.ended_by_cancel
            );
            let op = &active.snapshot.ops[0];
            assert_eq!(op.id, pre_id);
            assert_eq!(op.state, OpState::Paused);
            assert!(!op.flow_on && op.flow == 0.0);
            assert_eq!(op.speed_text, "速度: 已暂停");
            assert!(op.detail_text.ends_with(" · 已暂停"));
            assert_eq!(op.eta_text, "正在计算...");
            assert_eq!(op.percent, 51);
            assert_eq!(op.remain_text, pre_op.remain_text);
            assert_eq!(op.action_text, pre_op.action_text);
            assert_eq!(op.rows.len(), 4);
            assert_eq!(op.rows[0].rate, "已完成");
            assert_eq!(op.rows[0].percent, 100);
            assert_eq!(op.rows[0].amount, pre_op.rows[0].amount);
            for (index, name) in ["2. wlan0#1", "3. wlan0#2", "4. wlan0#3"]
                .iter()
                .enumerate()
            {
                let row = &op.rows[index + 1];
                assert_eq!(row.name, *name);
                assert_eq!(row.rate, "0 KB/s");
                assert_eq!(row.percent, pre_op.rows[index + 1].percent);
                assert_eq!(row.amount, pre_op.rows[index + 1].amount);
            }
            assert_live_curve_valid(&op.curve);
            assert_eq!(
                op.curve, pre_curve,
                "paused chart is frozen at millis={millis}"
            );
            assert_eq!(
                op.guide_y, CHART_BASELINE_Y,
                "only the current-rate guide idles"
            );
            assert_eq!(
                op.chart_fill, pre_fill,
                "real progress stays a number for host parity only"
            );
            if let Some(previous) = &previous_paused_curve {
                assert_eq!(
                    &op.curve, previous,
                    "no closure columns or new points appear while paused"
                );
            }
            previous_paused_curve = Some(op.curve.clone());
            let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert_eq!(
                meter.overall_speed, pre_overall,
                "overall speed frozen during pause"
            );
            assert!(meter.overall_speed > 500_000.0);
            assert_eq!(
                meter.curve_clock, pre_clock,
                "paused wall time never advances the curve clock"
            );
            assert_eq!(meter.curve_points.len(), pre_points.len());
            assert!(meter
                .curve_points
                .iter()
                .copied()
                .eq(pre_points.iter().copied()));
        }
        assert!(
            at(base, pause_end).saturating_duration_since(at(base, pause_begin))
                > SPEED_STALL_ZERO_AFTER
        );

        // Sample-level paused flag through the legacy entry point behaves identically.
        let mut flagged = local_pause_growth_sample(1000);
        flagged.paused = true;
        fake.insert(ADB.to_owned(), flagged);
        let flagged_frame = monitor.sample_with_at(&snapshot, at(base, 7025), read_from(&fake));
        assert_eq!(flagged_frame.active[0].round, 1);
        assert_eq!(flagged_frame.active[0].operation_id, pre_id);
        let flagged_op = &flagged_frame.active[0].snapshot.ops[0];
        assert_eq!(flagged_op.state, OpState::Paused);
        assert!(flagged_frame.retired.is_empty());
        assert_eq!(
            flagged_op.curve, pre_curve,
            "still frozen, not even a closure point"
        );
        assert_eq!(flagged_op.guide_y, CHART_BASELINE_Y);
        {
            let flagged_meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert_eq!(flagged_meter.curve_clock, pre_clock);
            assert!(flagged_meter
                .curve_points
                .iter()
                .copied()
                .eq(pre_points.iter().copied()));
        }

        let mut resumed_first = false;
        let mut previous_points_len = pre_points.len();
        let mut previous_curve = pre_curve.clone();
        let mut appended_after_resume = 0_usize;
        for millis in (7050..=8000_u64).step_by(50) {
            let growth_elapsed = 1000 + (millis - 7050);
            fake.insert(ADB.to_owned(), local_pause_growth_sample(growth_elapsed));
            let frame = feed_at(&mut monitor, &snapshot, &fake, base, millis);
            assert!(frame.retired.is_empty());
            assert_eq!(frame.active.len(), 1);
            let active = &frame.active[0];
            assert_eq!(active.round, 1);
            assert_eq!(active.operation_id, pre_id);
            assert!(
                !active.snapshot.done
                    && !active.snapshot.failed
                    && !active.snapshot.ended_by_cancel
            );
            let op = &active.snapshot.ops[0];
            assert_eq!(op.state, OpState::Running);
            assert!(!op.speed_text.contains("已暂停"), "{}", op.speed_text);
            assert!(!op.detail_text.contains("已暂停"), "{}", op.detail_text);
            assert_live_curve_valid(&op.curve);
            let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert!(meter.overall_speed > 0.0 && meter.overall_speed.is_finite());
            let lower = pre_overall.min(RESUME_RATE_BPS) - 200.0;
            let upper = pre_overall.max(RESUME_RATE_BPS) + 200.0;
            assert!(
                meter.overall_speed >= lower && meter.overall_speed <= upper,
                "smooth overall {}",
                meter.overall_speed
            );
            assert!(meter.curve_clock >= pre_clock);
            assert_eq!(
                &op.curve[..pre_curve.len()],
                pre_curve.as_slice(),
                "pre-pause history stays byte-for-byte at its fixed positions"
            );
            assert!(meter.curve_points.len() >= previous_points_len);
            if meter.curve_points.len() > previous_points_len {
                assert_eq!(
                    meter.curve_points.len(),
                    previous_points_len + 1,
                    "at most one new real sample per tick"
                );
                let point = *meter.curve_points.back().unwrap();
                assert!(
                    point.clock > pre_clock,
                    "post-resume samples use only new active time"
                );
                assert_eq!(point.clock, meter.curve_clock);
                assert_eq!(point.y, chart_rate_y(meter.overall_speed as f32));
                assert_eq!(
                    op.curve.last().copied(),
                    Some((op.curve.last().unwrap().0, point.y))
                );
                assert!(
                    point.y < CHART_BASELINE_Y - 5.0,
                    "new real samples stay at real height, not baseline"
                );
                appended_after_resume += 1;
                previous_points_len = meter.curve_points.len();
            } else {
                assert_eq!(
                    meter.curve_points.len(),
                    previous_points_len,
                    "no points added at millis={millis}"
                );
            }
            assert_eq!(&op.curve[..previous_curve.len()], previous_curve.as_slice());
            previous_curve = op.curve.clone();
            if millis == 7050 {
                resumed_first = true;
                assert_eq!(meter.curve_clock, pre_clock, "zero-dt resumed tick");
                assert_eq!(
                    meter.overall_speed, pre_overall,
                    "preserved real estimate held"
                );
                assert_eq!(
                    op.curve, pre_curve,
                    "first resumed tick holds the frozen measured curve"
                );
                assert_eq!(
                    op.curve.last().unwrap().1,
                    pre_height,
                    "no fake baseline tip on resume"
                );
                assert_eq!(
                    op.guide_y, CHART_BASELINE_Y,
                    "not yet measurable, guide idle"
                );
                assert!(op.flow_on, "resumed real flow can light immediately");
                assert_eq!(op.percent, 51);
                assert_eq!(op.rows[0].rate, "已完成");
                for row in op.rows.iter().skip(1) {
                    assert_eq!(row.rate, "0 KB/s");
                }
                previous_points_len = meter.curve_points.len();
            }
            if millis >= 7200 {
                assert_eq!(op.guide_y, chart_rate_y(meter.overall_speed as f32).round());
                assert!(
                    op.guide_y < CHART_BASELINE_Y - 5.0,
                    "resumed guide is visibly live, not baseline"
                );
            }
            if millis == 8000 {
                assert!(op.flow_on);
                assert_ne!(op.eta_text, "正在计算...");
                assert!(op.eta_text.ends_with('秒'), "{}", op.eta_text);
                assert_eq!(op.rows[0].rate, "已完成");
                for row in op.rows.iter().skip(1) {
                    assert_ne!(
                        row.rate, "0 KB/s",
                        "post-resume real growth restores row rates"
                    );
                }
                assert!(
                    appended_after_resume > 5,
                    "new points come only from new real post-resume bytes"
                );
                let active = meter.curve_clock - pre_clock;
                assert!(
                    (active - 0.95).abs() < 0.03,
                    "only active post-resume time counts: {active}s"
                );
                assert!(meter.overall_speed > 1_000_000.0);
            }
        }
        assert!(resumed_first);
    }

    #[test]
    fn raw_complete_never_stays_paused_and_appends_no_curve_point_after_completion() {
        let base = Instant::now();
        let snapshot = running(1, &[ADB]);
        let mut fake = BTreeMap::new();
        let mut monitor = ReceiveMonitor::new();
        let steady = drive_steady_to_400(&mut monitor, &snapshot, &mut fake, base);
        let id = steady.active[0].operation_id.clone();
        let pre_pause_curve = steady.active[0].snapshot.ops[0].curve.clone();
        assert!(steady.active[0].snapshot.ops[0].flow_on);
        assert_live_curve_valid(&pre_pause_curve);
        assert!(pre_pause_curve.len() > 3);
        let last_y = pre_pause_curve.last().unwrap().1;
        assert!(last_y < CHART_BASELINE_Y - 5.0);

        let paused =
            monitor.sample_with_at_paused(&snapshot, at(base, 450), true, read_from(&fake));
        assert!(paused.retired.is_empty());
        assert_eq!(paused.active[0].operation_id, id);
        let paused_op = &paused.active[0].snapshot.ops[0];
        assert_eq!(paused_op.state, OpState::Paused);
        assert!(!paused_op.flow_on);
        assert_eq!(paused_op.speed_text, "速度: 已暂停");
        assert_eq!(
            paused_op.curve, pre_pause_curve,
            "paused curve identical, no new point"
        );
        assert_eq!(paused_op.guide_y, CHART_BASELINE_Y);
        let paused_meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        let paused_clock = paused_meter.curve_clock;
        let paused_points: Vec<RatePoint> = paused_meter.curve_points.iter().copied().collect();
        let paused_overall = paused_meter.overall_speed;
        assert_eq!(paused_points.len(), pre_pause_curve.len());
        assert!(paused_overall > 1_000_000.0);

        // All raw bytes arrive while the effective pause flag is still true.
        // Raw completion ends the paused presentation; it is still never Done.
        put_receive(&mut fake, TEST_PATH, TEST_TOTAL, TEST_TOTAL, TEST_TOTAL);
        let frame = monitor.sample_with_at_paused(&snapshot, at(base, 500), true, read_from(&fake));
        assert!(frame.retired.is_empty());
        assert_eq!(frame.active.len(), 1);
        assert_eq!(frame.active[0].round, 1);
        assert_eq!(frame.active[0].operation_id, id);
        let snap = &frame.active[0].snapshot;
        let op = &snap.ops[0];
        assert_ne!(op.state, OpState::Paused);
        assert_eq!(op.state, OpState::Running);
        assert!(!snap.done && !snap.failed && !snap.ended_by_cancel);
        assert_eq!(op.percent, 99);
        assert_eq!(
            op.chart_fill, 1.0,
            "completed progress stays a host-parity fraction only"
        );
        assert!(!op.flow_on && op.flow == 0.0);
        assert!(!op.speed_text.contains("已暂停"), "{}", op.speed_text);
        assert!(!op.detail_text.contains("已暂停"), "{}", op.detail_text);
        assert_eq!(op.eta_text, "正在计算...");
        assert_eq!(op.rows.len(), 2);
        assert_eq!(op.rows[0].rate, "已完成");
        assert_eq!(
            op.curve, pre_pause_curve,
            "completion adds no final point and rewrites nothing"
        );
        assert_eq!(op.guide_y, CHART_BASELINE_Y);
        let meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
        assert_eq!(
            meter.curve_clock, paused_clock,
            "completion freezes active chart time"
        );
        assert_eq!(meter.curve_points.len(), paused_points.len());
        assert!(meter
            .curve_points
            .iter()
            .copied()
            .eq(paused_points.iter().copied()));
        assert_eq!(
            meter.overall_speed, paused_overall,
            "first raw-complete tick holds measured rate"
        );

        // Verification continues and then stalls: the current guide decays to
        // idle, but the completed chart history never gains a synthetic zero,
        // final high or progress-scaled point.
        let mut saw_stalled_baseline = false;
        for (millis, paused_flag) in [
            (515_u64, true),
            (530, false),
            (550, true),
            (700, false),
            (1000, true),
            (1300, false),
            (1800, true),
            (2500, false),
        ] {
            let next = monitor.sample_with_at_paused(
                &snapshot,
                at(base, millis),
                paused_flag,
                read_from(&fake),
            );
            assert!(next.retired.is_empty());
            assert_eq!(next.active.len(), 1);
            assert_eq!(next.active[0].round, 1);
            assert_eq!(next.active[0].operation_id, id);
            let next_op = &next.active[0].snapshot.ops[0];
            assert_eq!(next_op.state, OpState::Running);
            assert!(!next.active[0].snapshot.done);
            assert!(!next_op.flow_on && next_op.flow == 0.0);
            assert!(!next_op.speed_text.contains("已暂停"));
            assert!(!next_op.detail_text.contains("已暂停"));
            assert_eq!(next_op.chart_fill, 1.0);
            assert_live_curve_valid(&next_op.curve);
            assert_eq!(
                next_op.curve, pre_pause_curve,
                "frozen history at millis={millis}"
            );
            assert!((CHART_TOP_Y..=CHART_BASELINE_Y).contains(&next_op.guide_y));
            let next_meter = &monitor.keys[ADB].active.as_ref().unwrap().meter;
            assert_eq!(next_meter.curve_points.len(), paused_points.len());
            assert!(next_meter
                .curve_points
                .iter()
                .copied()
                .eq(paused_points.iter().copied()));
            assert_eq!(next_meter.curve_clock, paused_clock);
            if millis == 1800 {
                assert_eq!(
                    next_op.guide_y, CHART_BASELINE_Y,
                    "current rate reached idle after stall"
                );
                assert_eq!(next_op.speed_text, "速度: 0 KB/秒");
                saw_stalled_baseline = true;
            }
        }
        assert!(saw_stalled_baseline);
    }

    #[test]
    fn r11_synchronized_whole_block_bursts_drive_one_stable_speed_and_consistent_rows() {
        // r10 real pattern: three active physical channels each complete one
        // whole 1 MiB block every ~0.91s; the fourth channel is idle. Because
        // receiver progress jumps only on whole blocks, the three completions
        // are modelled as one 3 MiB burst every 912ms. The old ~300ms raw
        // anchor aliased this into dense 0 <-> ~10 MB/s needles and the old
        // 200ms header EMA fell while the black 300ms label hit 0 KB/s.
        const MIB: u64 = 1024 * 1024;
        const PERIOD_MS: u64 = 912;
        const TOTAL: u64 = 400 * MIB;
        const OWNER_TOTAL_BLOCKS: u64 = 100;
        const OWNER_TOTAL_BYTES: u64 = 100 * MIB;
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let mut previous_curve: Vec<(f32, f32)> = Vec::new();
        let mut steady_rates: Vec<f64> = Vec::new();
        let mut steady_guides: Vec<f32> = Vec::new();
        let mut steady_fronts: Vec<f32> = Vec::new();
        let mut row_checks = 0_usize;
        for t in (0..=12000_u64).step_by(16) {
            let blocks = t / PERIOD_MS;
            let channel_bytes = blocks * MIB;
            let received = channel_bytes * 3;
            let mut owner_progress = Vec::new();
            for owner in 0..4_u8 {
                let done_blocks = if owner == 2 { 0 } else { blocks };
                owner_progress.push(OwnerBlockProgress {
                    owner,
                    total_blocks: OWNER_TOTAL_BLOCKS,
                    done_blocks,
                    total_bytes: OWNER_TOTAL_BYTES,
                    done_bytes: done_blocks * MIB,
                });
            }
            let sample = ReceiveSample {
                path: "/recv/r11-synced.bin".to_owned(),
                done: received,
                total: TOTAL,
                session_bytes: received,
                received_bytes: received,
                files_started: 1,
                segments: Vec::new(),
                owner_progress: Some(owner_progress),
                channel_names: vec![
                    Some("wlan0".to_owned()),
                    Some("wlan0#2".to_owned()),
                    Some("wlan0#3".to_owned()),
                    Some("wlan0#4".to_owned()),
                ],
                paused: false,
            };
            let now = at(base, t);
            let snap = project_receive(ADB, 1, &sample, 720, now, &mut meter, false);
            let op = &snap.ops[0];
            // Header overall speed and black label/curve share one display
            // value; they must not contradict each other.
            let detail_speed = op.detail_text.rsplit(" · ").next().unwrap();
            let label_speed = op
                .speed_text
                .trim_start_matches("速度: ")
                .replace("/秒", "/s");
            assert_eq!(
                detail_speed, label_speed,
                "header and curve label diverged at t={t}"
            );
            assert_eq!(label_speed, human_speed(meter.overall_speed as f32 as f64));
            assert_live_curve_valid(&op.curve);
            // Whole-block bursts never rewrite published rate samples; the
            // rolling window has not started evicting within 12s, so every
            // earlier sample is still an exact prefix of the visible history.
            assert!(op.curve.len() >= previous_curve.len());
            assert_eq!(
                &op.curve[..previous_curve.len()],
                previous_curve.as_slice(),
                "r11 burst rewrote an already published sample at t={t}"
            );
            previous_curve = op.curve.clone();
            if (3648..=11856).contains(&t) {
                steady_rates.push(meter.overall_speed);
                steady_guides.push(op.guide_y);
                steady_fronts.push(
                    meter
                        .curve_points
                        .back()
                        .map_or(CHART_BASELINE_Y, |point| point.y),
                );
                assert!(!op.flow_on || meter.overall_speed > FLOW_MIN_SPEED_BPS);
                if t % PERIOD_MS == 0 {
                    row_checks += 1;
                    assert_eq!(
                        op.rows
                            .iter()
                            .map(|row| row.name.as_str())
                            .collect::<Vec<_>>(),
                        vec!["1. wlan0", "2. wlan0#2", "3. wlan0#3", "4. wlan0#4"]
                    );
                    assert_eq!(
                        op.rows
                            .iter()
                            .map(|row| row.rate.as_str())
                            .collect::<Vec<_>>(),
                        vec!["1.1 MB/s", "1.1 MB/s", "0 KB/s", "1.1 MB/s"],
                        "r10 screenshot rows at t={t}"
                    );
                    let row_sum: f64 = meter.row_rates.values().map(|r| *r as f64).sum();
                    let actual_each = MIB as f64 * 1000.0 / PERIOD_MS as f64;
                    assert!((row_sum - actual_each * 3.0).abs() / (actual_each * 3.0) < 0.01);
                    assert!(
                        (meter.overall_speed - row_sum).abs() / row_sum < 0.05,
                        "header {} vs sum rows {} at t={t}",
                        meter.overall_speed,
                        row_sum
                    );
                }
            }
        }
        assert!(row_checks >= 8, "checked several 912ms row-rate windows");
        let expected = 3.0 * MIB as f64 * 1000.0 / PERIOD_MS as f64;
        let mean = steady_rates.iter().sum::<f64>() / steady_rates.len() as f64;
        let min = steady_rates.iter().copied().fold(f64::INFINITY, f64::min);
        let max = steady_rates.iter().copied().fold(0.0_f64, f64::max);
        assert!(
            (mean - expected).abs() / expected < 0.03,
            "mean display {mean} vs real delivered {expected}"
        );
        assert!(
            (max - min) / mean < 0.05,
            "burst needle returned: range {min}..{max} mean {mean}"
        );
        // Old raw300 varied by >~200% and old guide swung wildly; the smoothed
        // guide and live sampled tip stay tight around the fixed-scale height
        // of the real 3.45 MB/s delivery rate on 64 MiB/s full scale.
        let expected_y = chart_rate_y(expected as f32);
        let guide_min = steady_guides.iter().copied().fold(f32::INFINITY, f32::min);
        let guide_max = steady_guides.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            guide_min >= expected_y - 1.5 && guide_max <= expected_y + 1.5,
            "guide {guide_min}..{guide_max} vs fixed-scale {expected_y}"
        );
        assert!(guide_max - guide_min <= 2.0);
        let front_min = steady_fronts.iter().copied().fold(f32::INFINITY, f32::min);
        let front_max = steady_fronts.iter().copied().fold(0.0_f32, f32::max);
        assert!(front_min >= CHART_TOP_Y && front_max <= CHART_BASELINE_Y);
        assert!(
            (front_min - expected_y).abs() <= 1.5 && (front_max - expected_y).abs() <= 1.5,
            "live sampled tip spiked {front_min}..{front_max} vs {expected_y}"
        );
        assert!(
            front_max - front_min < 2.0,
            "live sampled tip spiked {front_min}..{front_max}"
        );
        assert!(meter.curve_points.len() > 100);
        assert!(meter.curve_points.len() <= RECEIVE_CURVE_MAX_POINTS);
    }

    fn run_block_model(
        period_ms: u64,
        phases_ms: &[u64],
        total_bytes: u64,
        end_ms: u64,
    ) -> (SpeedMeter, Vec<(u64, f64, f32, f32, bool)>) {
        const MIB: u64 = 1024 * 1024;
        let base = Instant::now();
        let mut meter = SpeedMeter::new(base, 0);
        let mut rows = Vec::new();
        for t in (0..=end_ms).step_by(16) {
            let mut blocks = 0_u64;
            for &offset in phases_ms {
                if t >= offset {
                    blocks += (t - offset) / period_ms + 1;
                }
            }
            let received = (blocks * MIB).min(total_bytes);
            let fraction = received as f32 / total_bytes as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            rows.push((
                t,
                meter.overall_speed,
                motion.guide_y,
                motion
                    .curve
                    .last()
                    .map_or(CHART_BASELINE_Y, |point| point.1),
                motion.stalled,
            ));
        }
        (meter, rows)
    }

    #[test]
    fn r11_staggered_and_two_active_whole_block_models_are_stable_and_not_invented() {
        const MIB: u64 = 1024 * 1024;
        let total = 600 * MIB;
        // Same three active channels but staggered: one real 1 MiB completion
        // every ~304ms. Expected delivered aggregate is identical 3 MiB/912ms.
        let (staggered_meter, staggered) = run_block_model(912, &[0, 304, 608], total, 16000);
        let late = || staggered.iter().filter(|row| row.0 >= 5000);
        let expected3 = 3.0 * MIB as f64 * 1000.0 / 912.0;
        let mean = late().map(|row| row.1).sum::<f64>() / late().count() as f64;
        let min = late().map(|row| row.1).fold(f64::INFINITY, f64::min);
        let max = late().map(|row| row.1).fold(0.0_f64, f64::max);
        assert!((mean - expected3).abs() / expected3 < 0.03);
        assert!(
            (max - min) / mean < 0.05,
            "staggered ripple {}..{}",
            min,
            max
        );
        assert!(
            late().all(|row| !row.4),
            "normal whole-block cadence must not be marked stalled"
        );
        let gmin = late().map(|row| row.2).fold(f32::INFINITY, f32::min);
        let gmax = late().map(|row| row.2).fold(0.0_f32, f32::max);
        let expected3_y = chart_rate_y(expected3 as f32);
        assert!(
            gmin >= expected3_y - 1.5 && gmax <= expected3_y + 1.5,
            "staggered guide {gmin}..{gmax} vs fixed-scale {expected3_y}"
        );
        let staggered_tail: Vec<_> = staggered.iter().filter(|row| row.0 >= 5000).collect();
        for row in &staggered_tail {
            assert!(
                (row.3 - expected3_y).abs() <= 1.5,
                "live tip {} vs fixed-scale {expected3_y}",
                row.3
            );
        }
        assert!(staggered_meter.curve_points.len() > 100);

        // Only two channels active (two others idle): real aggregate is two
        // channels = 2 MiB/912ms. Smoothing must neither keep the three-channel
        // value nor split idle credit into active rows; nothing is invented.
        let (two_meter, two) = run_block_model(912, &[0, 0], total, 16000);
        let expected2 = 2.0 * MIB as f64 * 1000.0 / 912.0;
        let mean2 = two
            .iter()
            .filter(|row| row.0 >= 5000)
            .map(|row| row.1)
            .sum::<f64>()
            / two.iter().filter(|row| row.0 >= 5000).count() as f64;
        let min2 = two
            .iter()
            .filter(|row| row.0 >= 5000)
            .map(|row| row.1)
            .fold(f64::INFINITY, f64::min);
        let max2 = two
            .iter()
            .filter(|row| row.0 >= 5000)
            .map(|row| row.1)
            .fold(0.0_f64, f64::max);
        assert!(
            (mean2 - expected2).abs() / expected2 < 0.03,
            "{mean2} vs {expected2}"
        );
        assert!(
            (max2 - min2) / mean2 < 0.05,
            "two-active ripple {}..{}",
            min2,
            max2
        );
        assert!(two.iter().filter(|row| row.0 >= 5000).all(|row| !row.4));
        assert!(two_meter.overall_speed < staggered_meter.overall_speed);
        let two_tail: Vec<_> = two.iter().filter(|row| row.0 >= 5000).collect();
        let expected2_y = chart_rate_y(expected2 as f32);
        let two_guide_mean = two_tail.iter().map(|row| row.2).sum::<f32>() / two_tail.len() as f32;
        let staggered_guide_mean =
            staggered_tail.iter().map(|row| row.2).sum::<f32>() / staggered_tail.len() as f32;
        assert!(
            (two_guide_mean - expected2_y).abs() <= 1.0,
            "two-channel guide {two_guide_mean} vs fixed-scale {expected2_y}"
        );
        assert!(
            two_guide_mean > staggered_guide_mean,
            "slower real rate sits lower on the fixed scale"
        );
        for row in &two_tail {
            assert!((row.3 - expected2_y).abs() <= 1.5);
        }
        assert!(two_meter.curve_points.len() > 100);
        assert!(two_meter.curve_points.len() <= RECEIVE_CURVE_MAX_POINTS);
    }

    #[test]
    fn r11_causal_display_speed_tracks_real_limit_steps_visibly_without_inventing_bytes() {
        // Smooth real byte growth at step changes of aggregate throughput:
        // 4 MB/s -> 8 MB/s -> 1 MB/s -> 6 MB/s. Display must visibly respond
        // within ~1-3s and settle near the new real rate, never jump on the
        // first frame or stay glued to an old plateau forever.
        fn rate_at(t: u64) -> u64 {
            if t < 3000 {
                4_000_000
            } else if t < 7000 {
                8_000_000
            } else if t < 11000 {
                1_000_000
            } else {
                6_000_000
            }
        }
        let base = Instant::now();
        let total = 1_000_000_000_u64;
        let mut meter = SpeedMeter::new(base, 0);
        let mut received = 0_u64;
        let mut samples: BTreeMap<u64, (f64, f32, f32)> = BTreeMap::new();
        for t in (0..=14000_u64).step_by(16) {
            if t > 0 {
                received += rate_at(t - 16) * 16 / 1000;
            }
            let fraction = received as f32 / total as f32;
            let motion = meter.observe(at(base, t), received, fraction, fraction, false, false);
            assert_eq!(motion.curve_speed, meter.overall_speed as f32);
            assert_eq!(
                meter.last_received, received,
                "smoothing never rewrites raw bytes"
            );
            assert_live_curve_valid(&motion.curve);
            assert!(motion.curve.len() <= RECEIVE_CURVE_MAX_POINTS);
            if t >= 100 {
                assert!(
                    !motion.curve.is_empty(),
                    "real measured samples exist by {t}ms"
                );
                let tip = motion.curve.last().unwrap().1;
                assert!((CHART_TOP_Y..=CHART_BASELINE_Y).contains(&tip));
            }
            if [
                2992_u64, 4000, 6000, 6992, 8000, 10000, 11008, 12000, 12608, 13984,
            ]
            .contains(&t)
            {
                samples.insert(
                    t,
                    (
                        meter.overall_speed,
                        motion.guide_y,
                        motion.curve.last().unwrap().1,
                    ),
                );
            }
        }
        let speed = |t: u64| samples[&t].0;
        let approx = |actual: f64, expected: f64, tolerance: f64, what: &str| {
            assert!(
                (actual - expected).abs() / expected <= tolerance,
                "{what}: {actual} vs {expected} ({:.1}%)",
                (actual - expected).abs() / expected * 100.0
            );
        };
        let y4 = chart_rate_y(4_000_000.0);
        let y8 = chart_rate_y(8_000_000.0);
        let y1 = chart_rate_y(1_000_000.0);
        let y6 = chart_rate_y(6_000_000.0);
        // Initial 4 MB/s plateau: stable, not needles. On the fixed 64 MiB/s
        // square-root scale it sits clearly above the baseline and below fast
        // rates; the rounded guide and exact live tip agree with that mapping.
        approx(speed(2992), 4_000_000.0, 0.02, "initial plateau");
        assert!(
            (samples[&2992].1 - y4).abs() <= 1.0,
            "guide {} vs fixed {y4}",
            samples[&2992].1
        );
        assert!(
            (samples[&2992].2 - y4).abs() <= 0.5,
            "live tip {} vs fixed {y4}",
            samples[&2992].2
        );
        // Upward step: visibly higher one second later, settled within ~3s.
        assert!(speed(4000) > 4_000_000.0 * 1.15 && speed(4000) < 8_000_000.0);
        approx(speed(6000), 8_000_000.0, 0.02, "after upward limit step");
        assert!(
            (samples[&6000].1 - y8).abs() <= 1.0,
            "guide {} vs fixed {y8}",
            samples[&6000].1
        );
        assert!(
            (samples[&6000].2 - y8).abs() <= 0.6,
            "live tip {} vs fixed {y8}",
            samples[&6000].2
        );
        assert!(
            samples[&6000].2 < samples[&2992].2 - 3.0,
            "doubling real speed raises the visible curve by several pixels"
        );
        // Downward step: clearly falling one second later, settles near 1 MB/s
        // within ~3s and never collapses to a false zero or dips below target.
        assert!(speed(8000) < speed(6992) * 0.80 && speed(8000) > 1_500_000.0);
        assert!(
            samples[&8000].2 > samples[&6992].2 + 2.5,
            "one second after the drop the live tip is already visibly lower: {} vs {}",
            samples[&8000].2,
            samples[&6992].2
        );
        approx(speed(10000), 1_000_000.0, 0.10, "after downward limit step");
        assert!(
            speed(10000) > 850_000.0,
            "no stall/zero glitch after real slowdown"
        );
        assert!(
            (samples[&10000].1 - y1).abs() <= 1.0,
            "guide {} vs fixed {y1}",
            samples[&10000].1
        );
        assert!(
            (samples[&10000].2 - y1).abs() <= 0.5,
            "live tip {} vs fixed {y1}",
            samples[&10000].2
        );
        assert!(
            samples[&10000].2 < CHART_BASELINE_Y - 5.0,
            "1 MB/s real rate is still visibly above the baseline: {}",
            samples[&10000].2
        );
        assert!(
            samples[&10000].2 > samples[&6992].2 + 8.0,
            "an 8 MB/s -> 1 MB/s limit lowers the curve dramatically"
        );
        // Second upward step is visible again and settles near 6 MB/s.
        assert!(speed(12000) > speed(11008) * 2.0);
        approx(speed(13984), 6_000_000.0, 0.03, "after second upward step");
        assert!(
            (samples[&13984].1 - y6).abs() <= 1.0,
            "guide {} vs fixed {y6}",
            samples[&13984].1
        );
        assert!(
            (samples[&13984].2 - y6).abs() <= 0.5,
            "live tip {} vs fixed {y6}",
            samples[&13984].2
        );
        assert!(
            samples[&13984].2 < samples[&10000].2 - 5.0,
            "recovering from 1 MB/s to 6 MB/s raises the visible curve"
        );
        // Back-to-back smoothing cannot change cumulative bytes/progress.
        assert_eq!(meter.last_received, received);
        assert!(received < total);
        assert!(!meter.curve_points.is_empty());
    }

    #[test]
    fn displayed_receive_curve_x_tracks_real_progress_not_elapsed_time() {
        // r31 user feedback: at 77% the receive chart looked 100% full because
        // its area/backdrop used elapsed-time x and extended past progress.
        // Displayed rate samples must be positioned at the real completed
        // fraction when measured: never beyond chart_fill, never full early.
        let base = Instant::now();
        let total: u64 = 1_000_000_000;
        let mut meter = SpeedMeter::new(base, 0);
        let mut last_fraction = 0.0_f32;
        for ms in (50..=5000).step_by(50) {
            let received = (ms as u64) * 100_000; // 100 MB/s steady
            let fraction = (received as f32 / total as f32).clamp(0.0, 1.0);
            last_fraction = fraction;
            meter.observe(
                base + Duration::from_millis(ms),
                received,
                fraction,
                fraction,
                false,
                false,
            );
            let curve = meter.visible_progress_curve();
            assert!(curve
                .iter()
                .all(|&(x, _)| x <= fraction * CURVE_VIEW_WIDTH + 0.01));
            assert!(meter.curve_progress.len() <= RECEIVE_PROGRESS_CURVE_MAX_POINTS);
        }
        let curve = meter.visible_progress_curve();
        assert!(curve.len() > 4, "real measured rate samples exist");
        assert!(curve.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        assert!((last_fraction - 0.5).abs() < 0.001);
        let last_x = curve.last().unwrap().0;
        assert!(
            (last_x - last_fraction * CURVE_VIEW_WIDTH).abs() <= 1.0,
            "5 seconds elapsed but only 50% done: displayed x must end at ~500, got {last_x}"
        );
        assert!(last_x < 510.0, "chart must not look full at 50% completion");
        // The separate rolling time history is still kept for speed diagnostics.
        assert!(meter.curve_points.len() > 10);
    }

    #[test]
    fn displayed_receive_curve_stays_frozen_while_paused_and_is_bounded() {
        let base = Instant::now();
        let total: u64 = 200_000_000;
        let mut meter = SpeedMeter::new(base, 0);
        for ms in (50..=1000).step_by(50) {
            let received = (ms as u64) * 100_000;
            let fraction = (received as f32 / total as f32).clamp(0.0, 1.0);
            meter.observe(
                base + Duration::from_millis(ms),
                received,
                fraction,
                fraction,
                false,
                false,
            );
        }
        let frozen = meter.visible_progress_curve();
        assert!(!frozen.is_empty());
        let last = *frozen.last().unwrap();
        assert!(last.0 <= 1000.0);
        let frozen_bytes = 100_000_000u64;
        let frozen_fraction = frozen_bytes as f32 / total as f32;
        assert!((last.0 - frozen_fraction * CURVE_VIEW_WIDTH).abs() < 0.01);
        for ms in (1050..=1300).step_by(50) {
            let fraction = frozen_fraction;
            meter.observe(
                base + Duration::from_millis(ms),
                frozen_bytes,
                fraction,
                fraction,
                false,
                true,
            );
        }
        assert_eq!(
            meter.visible_progress_curve(),
            frozen,
            "paused keeps frozen curve"
        );
        assert!(meter.curve_progress.len() <= RECEIVE_PROGRESS_CURVE_MAX_POINTS);
    }
}
