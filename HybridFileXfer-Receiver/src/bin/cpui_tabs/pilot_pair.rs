//! Controlled host adapter for the isolated trial's six-digit pairing window.
//!
//! This module is deliberately only the host-side bookkeeping around the
//! existing pure PairView and the existing public GUI controls of
//! hfx_receiver::pairing / pairing::wire. It does not implement, inspect or
//! change any pairing primitive, handshake, protocol frame, verification or
//! trust-store rule. It never starts or stops the receive engine, never reads
//! or writes Config / receiver.log / trusted.json and never runs ADB.
//!
//! Access control:
//! * A new round is created only by PairAdapter::open_round(true), which the
//!   host calls only after its own explicit-user-action validation of the
//!   isolated sample directory / readiness. open_round(false) returns Denied
//!   before installing a reporter or touching any backend flag.
//! * While the round is waiting, another open_round(true) is AlreadyActive and
//!   causes no backend calls. A finished window may be replaced by a fresh
//!   explicit allowed round.
//!
//! Allowed round start uses only the existing public GUI flags, in the safe
//! order reporter first (so no early code is missed):
//! set_sas_reporter(Some(..)), pairing::set_enabled(true),
//! wire::request_user_pairing(), wire::set_pairing_mode(true).
//! This adapter deliberately does NOT call wire::request_pairing(): that
//! one-shot request is consumed only by an actual control connection, so it
//! could not be retracted before a connection exists. set_pairing_mode(true)
//! already clears old stop state and allows new attempts for the lifetime of
//! this explicit window; every terminal path (success, failure, cancel,
//! lifecycle loss, native close/shutdown) calls set_pairing_mode(false) so
//! this GUI round leaves no pairing request behind when its window closes.
//! The protocol master switch (`pairing::set_enabled(true)`) and sticky
//! user-pairing intent are intentionally left enabled for the rest of the
//! process: paired devices must still authenticate/encrypt on later ordinary
//! sessions, and QR handshakes use their own secret path. Closing a round only
//! stops this round's pairing mode and detaches its reporter; it never turns
//! off the core pairing protection. Later QR/ordinary entry in the same
//! process is therefore allowed without restarting or disabling protections.
//! The SAS reporter runs on the engine/handshake thread; it only copies
//! (round id, device, code) into this adapter's channel and wakes CPUI through
//! its Waker. The UI thread drains that channel during observe(); no backend
//! callback ever touches CPUI state directly.
//!
//! Attribution is intentionally conservative and uses complete keys:
//! * A code is owned only by the round id captured in its reporter closure.
//!   Later codes from an old closure or a second code in the same round are
//!   ignored. Cancel/close detach this adapter's reporter and never let a late
//!   code write into a newer round.
//! * The reporter's device string is kept verbatim as the SAS owner. It is the
//!   existing wire key used for request_abort_for; it is never trimmed,
//!   normalized, replaced by a display name, or guessed from a session.
//! * A connection result requires exact Connected for that exact
//!   reporter device, observed after its code was accepted, in the lifecycle
//!   generation bound to this round. Connected on any other key is ignored.
//!   A key already Connected when the round bound, or already Connected before
//!   or in the same observation as the first code is not attributable and
//!   stays waiting. Connected is not an authoritative pairing receipt. Bytes,
//!   Waiting, Retrying, Blocked, other generations and stale codes never make
//!   success. If the real outcome cannot be attributed (for example an ADB
//!   serial session reported through a loopback endpoint), the window remains
//!   pending; it never fabricates "配对成功".
//! * A failure is shown only when the backend's existing read-only
//!   pairing_stopped_message(exact reporter device) has the real sentence.
//!   Entering Failed, Cancelled or a lifecycle-invalidated terminal state
//!   calls set_pairing_mode(false) for this round and detaches the reporter.
//!   Cancellation while waiting additionally aborts only that exact
//!   current-round device, and only if a code/device was actually reported in
//!   this round. Cancel before any code sends no abort and says so honestly.
//!   An attributable connection also calls set_pairing_mode(false) and
//!   detaches the reporter. A terminal window's Close only hides it.
//!   request_close()/shutdown() on a waiting round behaves like cancel + hide
//!   and therefore also turns this round's pairing mode off.
//!
//! Native window closing belongs to the host. It must call request_close()
//! (or shutdown()) when the CPUI window receives its close request, and call
//! view().show(ui) for the returned PairView only while view() is Some. It
//! closes/hides that native window when handle_intent / request_close reports
//! that it was dismissed (handle_intent returns true; request_close returns
//! with view() == None).

use std::collections::BTreeSet;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use cpui::{Color, Waker};
use hfx_receiver::pairing;
use hfx_receiver::pairing::wire;

use super::lifecycle::LifecycleSnapshot;
use super::pair_view::{PairIntent, PairPhase, PairView, PAIR_CODE_PLACEHOLDER};

/// Result of an explicit "配对手机" click being offered to the adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenResult {
    /// A fresh waiting round was created and its reporter is installed.
    Started,
    /// A waiting round is already open; nothing was changed or called again.
    AlreadyActive,
    /// Host validation did not pass (ready/allowed == false). No reporter was
    /// installed and no backend flag or function was called.
    Denied,
}

type SasReporter = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The narrow set of existing public GUI calls used by this adapter. The
/// production implementation is WireBackend; synthetic tests inject a fake.
trait PairBackend {
    fn set_enabled(&mut self, on: bool);
    fn request_user_pairing(&mut self);
    fn set_pairing_mode(&mut self, on: bool);
    fn set_sas_reporter(&mut self, reporter: Option<SasReporter>);
    fn request_abort_for(&mut self, device: &str);
    /// Read-only existing wire query; never mutates the stopped table.
    fn stopped_message(&self, device: &str) -> Option<String>;
}

struct WireBackend;

impl PairBackend for WireBackend {
    fn set_enabled(&mut self, on: bool) {
        pairing::set_enabled(on);
    }

    fn request_user_pairing(&mut self) {
        wire::request_user_pairing();
    }

    fn set_pairing_mode(&mut self, on: bool) {
        wire::set_pairing_mode(on);
    }

    fn set_sas_reporter(&mut self, reporter: Option<SasReporter>) {
        wire::set_sas_reporter(reporter);
    }

    fn request_abort_for(&mut self, device: &str) {
        wire::request_abort_for(device);
    }

    fn stopped_message(&self, device: &str) -> Option<String> {
        wire::pairing_stopped_message(device)
    }
}

/// A permanent engine refusal or protocol failure observed while this pairing
/// round is still waiting. The full reason is kept verbatim (never elided).
fn round_session_failure(
    snapshot: &LifecycleSnapshot,
    target_device: Option<&str>,
) -> Option<String> {
    fn failure_for(key: &str, state: &hfx_receiver::engine::EngineState) -> Option<String> {
        match state {
            hfx_receiver::engine::EngineState::Blocked(reason) => Some(format!("{key}：{reason}")),
            hfx_receiver::engine::EngineState::Retrying(reason)
                if looks_like_fatal_pairing_reason(reason) =>
            {
                Some(format!("{key}：{reason}"))
            }
            _ => None,
        }
    }
    if let Some(target) = target_device {
        if let Some(state) = snapshot.sessions.get(target) {
            return failure_for(target, state);
        }
        // The SAS reporter key and the engine session key can differ (for
        // example a serial vs. a LAN address). If this exact key is not in
        // the snapshot, fall back to an attributable fatal session state.
    }
    snapshot
        .sessions
        .iter()
        .find_map(|(key, state)| failure_for(key, state))
}

fn looks_like_fatal_pairing_reason(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    reason.contains("配对")
        || reason.contains("协议版本")
        || reason.contains("版本不一致")
        || lower.contains("protocol")
        || lower.contains("pairing")
        || lower.contains("version mismatch")
}

/// One synthetic six-digit code arrival. The code is display material only and
/// is never logged or included in Debug output.
struct ReporterEvent {
    round_id: u64,
    device: String,
    code: String,
}

/// Snapshot facts needed for attribution, captured each observe().
#[derive(Clone, Default)]
struct Observed {
    running: bool,
    generation: Option<u64>,
    connected: BTreeSet<String>,
}

impl Observed {
    fn from_snapshot(snapshot: &LifecycleSnapshot) -> Self {
        let connected = snapshot
            .sessions
            .iter()
            .filter(|(_, state)| matches!(state, hfx_receiver::engine::EngineState::Connected(_)))
            .map(|(key, _)| key.clone())
            .collect();
        Self {
            running: snapshot.is_running(),
            generation: snapshot.generation,
            connected,
        }
    }
}

struct Round {
    id: u64,
    phase: PairPhase,
    /// Placeholder before the first valid code, then the grouped display text.
    code_text: String,
    /// Finished-state sentence only; ignored by PairView while waiting.
    status_text: String,
    /// Exact reporter device string that owns this round's SAS, if reported.
    device: Option<String>,
    /// Engine generation this round was first observed Running in.
    bound_generation: Option<u64>,
    /// Complete session keys already Connected when the round bound. Those
    /// connections are older than this round and can never prove its success.
    preconnected: BTreeSet<String>,
    /// Connection was already present or co-observed with the first code.
    /// No order can be attributed from those independently sampled sources.
    unordered_connection: bool,
}

impl Round {
    fn new(id: u64, observed: Option<&Observed>) -> Self {
        let mut round = Self {
            id,
            phase: PairPhase::Waiting,
            code_text: PAIR_CODE_PLACEHOLDER.to_owned(),
            status_text: String::new(),
            device: None,
            bound_generation: None,
            preconnected: BTreeSet::new(),
            unordered_connection: false,
        };
        if let Some(observed) = observed {
            if observed.running {
                if let Some(generation) = observed.generation {
                    round.bound_generation = Some(generation);
                    round.preconnected.clone_from(&observed.connected);
                }
            }
        }
        round
    }
}

/// Baseline display grouping only; never inspects or stores a credential.
fn group_sas(code: &str) -> String {
    let code = code.trim();
    if code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// Controlled six-digit pairing window host adapter.
pub(super) struct PairAdapter {
    backend: Box<dyn PairBackend>,
    tx: Sender<ReporterEvent>,
    rx: Receiver<ReporterEvent>,
    waker: Waker,
    next_round_id: u64,
    round: Option<Round>,
    /// Latest lifecycle observation; also the baseline for a new round opened
    /// before the next observe() call.
    observed: Option<Observed>,
    /// True from installing this adapter's reporter until detaching it.
    reporter_live: bool,
}

impl PairAdapter {
    /// Production adapter bound only to the existing public wire GUI calls and
    /// the host-owned CPUI Waker. Constructing it performs no backend call.
    pub(super) fn new(waker: Waker) -> Self {
        Self::with_backend(Box::new(WireBackend), waker)
    }

    fn with_backend(backend: Box<dyn PairBackend>, waker: Waker) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            backend,
            tx,
            rx,
            waker,
            next_round_id: 0,
            round: None,
            observed: None,
            reporter_live: false,
        }
    }

    /// Explicit user action offered with the host's ready/allowed decision.
    /// Denied never touches any backend or reporter. An already waiting round
    /// is never restarted or duplicated. A finished visible window may be
    /// replaced by a fresh allowed round.
    pub(super) fn open_round(&mut self, ready_allowed: bool) -> OpenResult {
        if !ready_allowed {
            return OpenResult::Denied;
        }
        if matches!(
            self.round.as_ref().map(|round| round.phase),
            Some(PairPhase::Waiting)
        ) {
            return OpenResult::AlreadyActive;
        }
        // A terminal round has already detached its reporter. Be defensive in
        // case an unexpected backend left the bookkeeping out of sync.
        self.detach_reporter();

        self.next_round_id = self.next_round_id.wrapping_add(1);
        if self.next_round_id == 0 {
            self.next_round_id = 1;
        }
        let round_id = self.next_round_id;
        self.round = Some(Round::new(round_id, self.observed.as_ref()));

        // Install the callback before opening any global pairing gate. The
        // closure is Send+Sync and captures only this round id, a channel
        // sender and the CPUI Waker; it never touches UI state on that thread.
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        let reporter: SasReporter = Arc::new(move |device: &str, code: &str| {
            let event = ReporterEvent {
                round_id,
                device: device.to_owned(),
                code: code.to_owned(),
            };
            if tx.send(event).is_ok() {
                waker.wake();
            }
        });
        self.backend.set_sas_reporter(Some(reporter));
        self.reporter_live = true;

        // Existing public GUI flags, only after the host allowed them. No
        // one-shot wire::request_pairing(): set_pairing_mode(true) already
        // permits attempts for this window and false on every exit clears it.
        self.backend.set_enabled(true);
        self.backend.request_user_pairing();
        self.backend.set_pairing_mode(true);
        OpenResult::Started
    }

    /// Current view state, if a round window is still visible. The host draws
    /// it with PairView::show(ui). Display text is already grouped or a host
    /// sentence; the raw code is never stored in the finished display.
    pub(super) fn view(&self, dark: bool, accent: Color) -> Option<PairView> {
        let round = self.round.as_ref()?;
        if round.phase.is_waiting() {
            let mut view = PairView::waiting(dark, accent);
            view.code_text.clone_from(&round.code_text);
            if round.device.is_some() {
                view.status_text = round.status_text.clone();
            }
            Some(view)
        } else {
            Some(PairView {
                phase: round.phase,
                code_text: PAIR_CODE_PLACEHOLDER.to_owned(),
                status_text: round.status_text.clone(),
                dark,
                accent,
            })
        }
    }

    pub(super) fn phase(&self) -> Option<PairPhase> {
        self.round.as_ref().map(|round| round.phase)
    }

    pub(super) fn is_visible(&self) -> bool {
        self.round.is_some()
    }

    /// Bind the fresh engine the host just started, without draining events
    /// before the native window is confirmed. It may already have stopped on
    /// the first observation, which must terminate the waiting round.
    pub(super) fn bind_started_generation(&mut self, generation: u64) {
        if let Some(round) = &mut self.round {
            if round.phase.is_waiting() && round.bound_generation.is_none() {
                round.bound_generation = Some(generation);
            }
        }
    }

    /// Drains reporter events for this frame, then attributes the current
    /// lifecycle snapshot. A code arriving on another thread becomes visible
    /// only after this UI-thread call. Other devices' Connected states are
    /// never used for success. Calls only the existing public backend hooks
    /// described in the module docs, and only on a real state transition.
    pub(super) fn observe(&mut self, snapshot: &LifecycleSnapshot) {
        let current = Observed::from_snapshot(snapshot);
        self.drain_reporter_events(Some(&current.connected));

        let mut outcome = Observation::None;
        if let Some(round) = self.round.as_mut() {
            if round.phase.is_waiting() {
                if round.bound_generation.is_none() && current.running {
                    if let Some(generation) = current.generation {
                        round.bound_generation = Some(generation);
                        round.preconnected.clone_from(&current.connected);
                    }
                }
                if let Some(bound) = round.bound_generation {
                    if !current.running || current.generation != Some(bound) {
                        outcome = Observation::LifecycleLost;
                    } else if let Some(device) = round.device.as_deref() {
                        let exact_connected = current.connected.contains(device);
                        if exact_connected {
                            if !round.preconnected.contains(device) && !round.unordered_connection {
                                outcome = Observation::Connected;
                            }
                            // Otherwise this Connected predates the round/code:
                            // not attributable, stay honestly pending.
                        } else if let Some(message) = self.backend.stopped_message(device) {
                            round.status_text = message;
                            outcome = Observation::Failed;
                        } else if let Some(message) = round_session_failure(snapshot, Some(device))
                        {
                            round.status_text = message;
                            outcome = Observation::Failed;
                        }
                    } else if let Some(message) = round_session_failure(snapshot, None) {
                        // Before any SAS code is reported (for example the phone
                        // has not enabled pairing), the engine still records the
                        // full refusal in its session state. Surface that complete
                        // sentence instead of waiting forever for a code.
                        round.status_text = message;
                        outcome = Observation::Failed;
                    }
                }
            }
        }

        match outcome {
            Observation::None => {}
            Observation::Connected => {
                if let Some(round) = self.round.as_mut() {
                    round.phase = PairPhase::ConnectedUnverified;
                    round.status_text = "设备已连接，请在手机确认配对结果".to_owned();
                }
                // End the pairing round; no GUI receipt proves a trust write.
                self.backend.set_pairing_mode(false);
                self.detach_reporter();
            }
            Observation::Failed => {
                if let Some(round) = self.round.as_mut() {
                    round.phase = PairPhase::Failed;
                }
                // This round is over: do not leave its pairing mode enabled.
                self.backend.set_pairing_mode(false);
                self.detach_reporter();
            }
            Observation::LifecycleLost => {
                if let Some(round) = self.round.as_mut() {
                    round.phase = PairPhase::Failed;
                    round.status_text = "接收已停止，配对未完成".to_owned();
                }
                self.backend.set_pairing_mode(false);
                self.detach_reporter();
            }
        }
        self.observed = Some(current);
    }

    fn drain_reporter_events(&mut self, current_connected: Option<&BTreeSet<String>>) {
        while let Ok(event) = self.rx.try_recv() {
            let unordered_connection = current_connected
                .is_some_and(|keys| keys.contains(&event.device))
                || self
                    .observed
                    .as_ref()
                    .is_some_and(|observed| observed.connected.contains(&event.device));
            let Some(round) = self.round.as_mut() else {
                continue;
            };
            if event.round_id != round.id
                || round.phase != PairPhase::Waiting
                || round.device.is_some()
                || event.device.is_empty()
                || event.code.trim().is_empty()
            {
                // Late/old-round code, duplicate in the same round, terminal
                // round, or an event without an attributable device: ignore.
                continue;
            }
            round.unordered_connection = unordered_connection;
            round.device = Some(event.device);
            round.code_text = group_sas(&event.code);
            round.status_text.clear();
        }
    }

    /// Handles the single button / Escape intent reported by PairView::show.
    /// Returns true exactly when the host should close/hide the window.
    /// While waiting, both Cancel and a native close request withdraw only
    /// this round and the exact actual device it reported (if any). In a
    /// finished phase Cancel is ignored and Close only dismisses the window.
    pub(super) fn handle_intent(&mut self, intent: PairIntent) -> bool {
        match intent {
            PairIntent::Cancel => {
                if self
                    .round
                    .as_ref()
                    .is_some_and(|round| round.phase == PairPhase::Waiting)
                {
                    self.cancel_waiting();
                }
                false
            }
            PairIntent::Close => {
                if self
                    .round
                    .as_ref()
                    .is_some_and(|round| round.phase == PairPhase::Waiting)
                {
                    self.cancel_waiting();
                }
                self.round = None;
                self.detach_reporter();
                true
            }
        }
    }

    /// Native title-bar close requested by the host for this adapter's window.
    /// Same safety as the view's current intent: abort the actual current-round
    /// device if waiting, detach this round, hide the window. No-op if hidden.
    pub(super) fn request_close(&mut self) {
        if self.round.is_some() {
            let _ = self.handle_intent(PairIntent::Close);
        }
    }

    /// Host shutdown hook (application exit): treat a waiting round as
    /// cancel + hide so only its actual target is aborted, then detach any
    /// reporter. Safe to call repeatedly or after an already closed window.
    pub(super) fn shutdown(&mut self) {
        if self.round.is_some() {
            let _ = self.handle_intent(PairIntent::Close);
        } else {
            self.detach_reporter();
        }
    }

    fn cancel_waiting(&mut self) {
        if self.phase() != Some(PairPhase::Waiting) {
            return;
        }
        // Close this GUI round's pairing permission first. request_pairing()
        // was never called, so this leaves no one-shot request pending even
        // when no control connection exists yet.
        self.backend.set_pairing_mode(false);
        // A reporter can have sent an event after the last UI observation.
        // Use only an exact current-round owner already received; a callback
        // still in flight is covered by the host stopping this generation.
        self.drain_reporter_events(None);
        let Some(round) = self.round.as_mut() else {
            return;
        };
        let device = round.device.clone();
        if let Some(device) = device.as_deref() {
            // Only the actual device that supplied this round's SAS.
            self.backend.request_abort_for(device);
            round.phase = PairPhase::Cancelled;
            round.status_text = "已取消配对，已请求中止".to_owned();
        } else {
            // No code/device yet: there is nothing exact to abort. Never claim
            // the phone was notified and never guess a device from other rows.
            round.phase = PairPhase::Cancelled;
            round.status_text = "已取消配对（尚未收到配对码）".to_owned();
        }
        self.detach_reporter();
    }

    fn detach_reporter(&mut self) {
        if self.reporter_live {
            self.reporter_live = false;
            self.backend.set_sas_reporter(None);
        }
    }
}

impl Drop for PairAdapter {
    fn drop(&mut self) {
        // Never leave this adapter's callback or pairing mode enabled after it
        // is gone. Explicit window close/shutdown performs the full cancel
        // semantics; this is the last-resort cleanup for a live round.
        if self.reporter_live {
            self.reporter_live = false;
            self.backend.set_pairing_mode(false);
            self.backend.set_sas_reporter(None);
        }
    }
}

enum Observation {
    None,
    Connected,
    Failed,
    LifecycleLost,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use hfx_receiver::engine::EngineState;

    use super::super::lifecycle::LifecyclePhase;
    use super::*;

    const ACCENT: Color = Color::hex(0x005FB8);

    #[derive(Default)]
    struct FakeState {
        calls: Mutex<Vec<String>>,
        reporter: Mutex<Option<SasReporter>>,
        stopped: Mutex<BTreeMap<String, String>>,
    }

    #[derive(Clone)]
    struct FakeBackend {
        state: Arc<FakeState>,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                state: Arc::new(FakeState::default()),
            }
        }

        fn log(&self, event: impl Into<String>) {
            self.state
                .calls
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(event.into());
        }

        fn calls(&self) -> Vec<String> {
            self.state
                .calls
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn reporter(&self) -> Option<SasReporter> {
            self.state
                .reporter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn set_stopped(&self, device: &str, message: &str) {
            self.state
                .stopped
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(device.to_owned(), message.to_owned());
        }

        fn abort_requests(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter_map(|call| call.strip_prefix("request_abort_for:").map(str::to_owned))
                .collect()
        }
    }

    impl PairBackend for FakeBackend {
        fn set_enabled(&mut self, on: bool) {
            self.log(format!("set_enabled:{on}"));
        }

        fn request_user_pairing(&mut self) {
            self.log("request_user_pairing");
        }

        fn set_pairing_mode(&mut self, on: bool) {
            self.log(format!("set_pairing_mode:{on}"));
        }

        fn set_sas_reporter(&mut self, reporter: Option<SasReporter>) {
            let label = if reporter.is_some() {
                "set_sas_reporter:Some"
            } else {
                "set_sas_reporter:None"
            };
            self.log(label);
            *self
                .state
                .reporter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = reporter;
        }

        fn request_abort_for(&mut self, device: &str) {
            self.log(format!("request_abort_for:{device}"));
        }

        fn stopped_message(&self, device: &str) -> Option<String> {
            self.state
                .stopped
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(device)
                .cloned()
        }
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn start_calls() -> Vec<String> {
        strs(&[
            "set_sas_reporter:Some",
            "set_enabled:true",
            "request_user_pairing",
            "set_pairing_mode:true",
        ])
    }

    fn setup() -> (PairAdapter, FakeBackend, Arc<AtomicUsize>) {
        let fake = FakeBackend::new();
        let woken = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&woken);
        let waker = Waker::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let adapter = PairAdapter::with_backend(Box::new(fake.clone()), waker);
        (adapter, fake, woken)
    }

    fn connected(channels: &[&str]) -> EngineState {
        EngineState::Connected(channels.iter().map(|name| (*name).to_owned()).collect())
    }

    fn snap(
        phase: LifecyclePhase,
        generation: Option<u64>,
        sessions: &[(&str, EngineState)],
    ) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation,
            sessions: sessions
                .iter()
                .map(|(key, state)| ((*key).to_owned(), state.clone()))
                .collect(),
        }
    }

    fn running(generation: u64, sessions: &[(&str, EngineState)]) -> LifecycleSnapshot {
        snap(LifecyclePhase::Running, Some(generation), sessions)
    }

    fn waiting(reason: &str) -> EngineState {
        EngineState::Waiting(reason.to_owned())
    }

    fn view(pair: &PairAdapter) -> PairView {
        pair.view(false, ACCENT).expect("pair window is visible")
    }

    #[test]
    fn denied_explicit_action_installs_nothing_and_opens_no_window() {
        let (mut pair, fake, woken) = setup();
        assert_eq!(pair.open_round(false), OpenResult::Denied);
        assert!(
            fake.calls().is_empty(),
            "denied must make zero backend calls"
        );
        assert!(
            fake.reporter().is_none(),
            "denied must not install a reporter"
        );
        assert!(!pair.is_visible());
        assert_eq!(pair.phase(), None);
        assert!(pair.view(false, ACCENT).is_none(), "denied opens no window");
        assert_eq!(woken.load(Ordering::SeqCst), 0);

        pair.observe(&running(7, &[]));
        assert!(
            fake.calls().is_empty(),
            "subsequent frames stay denied/inert"
        );
        assert!(fake.reporter().is_none());
        assert_eq!(pair.phase(), None);
        assert_eq!(woken.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn allowed_explicit_round_installs_reporter_first_then_baseline_flags_once() {
        let (mut pair, fake, woken) = setup();
        assert_eq!(pair.open_round(true), OpenResult::Started);
        assert_eq!(
            fake.calls(),
            start_calls(),
            "reporter first, then baseline flags"
        );
        assert!(fake.reporter().is_some());
        assert_eq!(
            woken.load(Ordering::SeqCst),
            0,
            "opening itself reports nothing"
        );

        assert_eq!(
            pair.open_round(true),
            OpenResult::AlreadyActive,
            "a waiting round is never duplicated"
        );
        assert_eq!(fake.calls(), start_calls());

        let view = pair.view(true, Color::hex(0x4CC2FF)).unwrap();
        assert_eq!(view.phase, PairPhase::Waiting);
        assert_eq!(view.code_text, PAIR_CODE_PLACEHOLDER);
        assert!(view.status_text.is_empty());
        assert!(view.dark);
        assert_eq!(view.accent, Color::hex(0x4CC2FF));
        assert_eq!(view.button_intent(), PairIntent::Cancel);
        assert_eq!(
            view.button_label(),
            super::super::pair_view::PAIR_CANCEL_LABEL
        );
        assert_eq!(woken.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reporter_thread_only_sends_and_wakes_then_ui_drains_the_grouped_code() {
        let (mut pair, fake, woken) = setup();
        let frame = running(7, &[]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&frame);
        assert_eq!(
            pair.view(false, ACCENT).unwrap().code_text,
            PAIR_CODE_PLACEHOLDER
        );

        let reporter = fake.reporter().expect("allowed round installed reporter");
        let worker = std::thread::spawn(move || reporter("192.168.3.117:5740", "010559"));
        worker.join().expect("synthetic reporter thread");

        assert_eq!(woken.load(Ordering::SeqCst), 1, "callback wakes CPUI once");
        assert_eq!(
            pair.view(false, ACCENT).unwrap().code_text,
            PAIR_CODE_PLACEHOLDER,
            "the worker must not mutate UI state; only the UI-thread channel drain does"
        );

        pair.observe(&frame);
        let view = pair.view(true, ACCENT).unwrap();
        assert_eq!(view.phase, PairPhase::Waiting);
        assert_eq!(view.code_text, "010 559");
        assert!(view.status_text.is_empty());
        assert!(view.dark);
        assert_eq!(view.button_intent(), PairIntent::Cancel);
        assert_eq!(
            fake.calls(),
            start_calls(),
            "receiving a code performs no backend call"
        );
        assert!(fake.abort_requests().is_empty());
    }

    #[test]
    fn late_old_round_and_duplicate_codes_cannot_replace_the_current_owner() {
        let (mut pair, fake, _woken) = setup();
        let frame = running(7, &[]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&frame);
        let reporter1 = fake.reporter().expect("round 1 reporter");
        reporter1("dev-A", "111111");
        pair.observe(&frame);
        assert_eq!(view(&pair).code_text, "111 111");
        assert_eq!(fake.calls(), start_calls());

        assert!(!pair.handle_intent(PairIntent::Cancel));
        let mut expected = start_calls();
        expected.extend(strs(&[
            "set_pairing_mode:false",
            "request_abort_for:dev-A",
            "set_sas_reporter:None",
        ]));
        assert_eq!(fake.calls(), expected);
        assert_eq!(fake.abort_requests(), strs(&["dev-A"]));
        let cancelled = pair.view(false, ACCENT).unwrap();
        assert_eq!(cancelled.phase, PairPhase::Cancelled);
        assert_eq!(cancelled.status_text, "已取消配对，已请求中止");
        assert_eq!(cancelled.code_text, PAIR_CODE_PLACEHOLDER);
        assert_eq!(cancelled.button_intent(), PairIntent::Close);

        // Explicit new allowed round replaces the finished window.
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&frame);
        expected.extend(start_calls());
        assert_eq!(fake.calls(), expected);
        let reporter2 = fake.reporter().expect("round 2 reporter");

        // Old closure firing late (even inside its own spawned thread) belongs
        // to round 1 only and cannot display a code or abort round 2's device.
        let old = Arc::clone(&reporter1);
        std::thread::spawn(move || old("dev-B", "999999"))
            .join()
            .unwrap();
        pair.observe(&frame);
        let fresh = pair.view(false, ACCENT).unwrap();
        assert_eq!(fresh.phase, PairPhase::Waiting);
        assert_eq!(fresh.code_text, PAIR_CODE_PLACEHOLDER);
        assert!(fresh.status_text.is_empty());
        assert_eq!(fake.abort_requests(), strs(&["dev-A"]));

        // First valid code of round 2 owns it. A second code in the same round
        // is ignored instead of replacing the displayed/abortable device.
        reporter2("dev-C", "222333");
        pair.observe(&frame);
        assert_eq!(view(&pair).code_text, "222 333");
        reporter2("dev-D", "444555");
        pair.observe(&frame);
        assert_eq!(view(&pair).code_text, "222 333");
        assert_eq!(
            fake.calls(),
            expected,
            "late/duplicate events call no backend"
        );

        assert!(!pair.handle_intent(PairIntent::Cancel));
        expected.extend(strs(&[
            "set_pairing_mode:false",
            "request_abort_for:dev-C",
            "set_sas_reporter:None",
        ]));
        assert_eq!(fake.calls(), expected);
        assert_eq!(fake.abort_requests(), strs(&["dev-A", "dev-C"]));
        assert_eq!(view(&pair).status_text, "已取消配对，已请求中止");
    }

    #[test]
    fn other_devices_becoming_connected_never_make_this_round_succeed() {
        let target = "192.168.3.117:5740";
        let other1 = "OTHER-SERIAL-1";
        let other2 = "OTHER-SERIAL-2";
        let (mut pair, fake, _woken) = setup();
        let base = running(
            7,
            &[
                (other1, connected(&["USB_ADB"])),
                (target, waiting("连接中")),
            ],
        );
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let reporter = fake.reporter().unwrap();
        reporter(target, "222333");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "222 333");

        // Other devices connect/keep connecting; target is still Waiting.
        let others_up = running(
            7,
            &[
                (other1, connected(&["USB_ADB"])),
                (other2, connected(&["USB_ADB", "wlan0#1"])),
                (target, waiting("连接中")),
            ],
        );
        pair.observe(&others_up);
        pair.observe(&others_up);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert_eq!(
            fake.calls(),
            start_calls(),
            "other devices connecting are not terminal for this waiting round: mode stays on"
        );
        assert!(fake.abort_requests().is_empty());

        // Even Retrying on the exact target does not count as success.
        let target_retry = running(
            7,
            &[
                (other1, connected(&["USB_ADB"])),
                (other2, connected(&["USB_ADB"])),
                (target, EngineState::Retrying("超时".into())),
            ],
        );
        pair.observe(&target_retry);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert_eq!(fake.calls(), start_calls());

        // Exact full-key Connected for the reported target, new after binding.
        let target_up = running(
            7,
            &[
                (other1, connected(&["USB_ADB"])),
                (other2, connected(&["USB_ADB"])),
                (target, connected(&["USB_ADB", "wlan0#1"])),
            ],
        );
        pair.observe(&target_up);
        let mut expected = start_calls();
        expected.extend(strs(&["set_pairing_mode:false", "set_sas_reporter:None"]));
        assert_eq!(fake.calls(), expected);
        assert_eq!(pair.phase(), Some(PairPhase::ConnectedUnverified));
        let paired = pair.view(false, ACCENT).unwrap();
        assert_eq!(paired.phase, PairPhase::ConnectedUnverified);
        assert_eq!(paired.status_text, "设备已连接，请在手机确认配对结果");
        assert_eq!(paired.code_text, PAIR_CODE_PLACEHOLDER);
        assert_eq!(paired.button_intent(), PairIntent::Close);

        // Terminal success is stable; old code and later snapshots do not
        // re-trigger backend calls. Only an explicit Close hides the window.
        reporter(target, "999999");
        pair.observe(&target_up);
        pair.observe(&running(7, &[]));
        assert_eq!(pair.phase(), Some(PairPhase::ConnectedUnverified));
        assert_eq!(view(&pair).status_text, "设备已连接，请在手机确认配对结果");
        assert_eq!(fake.calls(), expected);
        assert_eq!(fake.abort_requests(), Vec::<String>::new());

        assert!(pair.handle_intent(PairIntent::Close));
        assert!(!pair.is_visible());
        assert!(pair.view(false, ACCENT).is_none());
        assert_eq!(
            fake.calls(),
            expected,
            "closing a finished window makes no backend call"
        );
        pair.observe(&target_up);
        assert_eq!(
            pair.phase(),
            None,
            "observation never reopens a closed window"
        );
        assert_eq!(fake.calls(), expected);
    }

    #[test]
    fn preexisting_connection_or_connection_before_code_is_not_attributable() {
        let target = "192.0.2.10:5740";
        let (mut pair, fake, _woken) = setup();

        // Case 1: target already Connected before the round starts.
        let already = running(8, &[(target, connected(&["USB_ADB"]))]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&already);
        let reporter1 = fake.reporter().unwrap();
        reporter1(target, "123456");
        pair.observe(&already);
        pair.observe(&already);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        let waiting_view = pair.view(false, ACCENT).unwrap();
        assert_eq!(waiting_view.code_text, "123 456");
        assert!(waiting_view.status_text.is_empty());
        assert_eq!(
            fake.calls(),
            start_calls(),
            "preexisting Connected is not success"
        );
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(fake.abort_requests(), strs(&[target]));
        assert!(pair.handle_intent(PairIntent::Close));

        // Case 2: target becomes Connected during the round, before any code.
        let clean = running(8, &[(target, waiting("连接中"))]);
        pair.observe(&clean);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&clean);
        let reporter2 = fake.reporter().unwrap();
        let became = running(8, &[(target, connected(&["USB_ADB"]))]);
        pair.observe(&became);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert_eq!(view(&pair).code_text, PAIR_CODE_PLACEHOLDER);

        reporter2(target, "654321");
        pair.observe(&became);
        assert_eq!(
            pair.phase(),
            Some(PairPhase::Waiting),
            "a late code cannot be credited to a connection observed before it"
        );
        assert_eq!(view(&pair).code_text, "654 321");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| c.as_str() == "set_pairing_mode:false")
                .count(),
            1,
            "only round 1's cancel turned mode off; round 2 is still waiting for code attribution"
        );
        assert_eq!(
            fake.abort_requests(),
            strs(&[target]),
            "only round 1 was aborted so far"
        );

        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(fake.abort_requests(), strs(&[target, target]));
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
    }

    #[test]
    fn engine_that_stops_before_first_visible_frame_retires_pairing() {
        let (mut pair, fake, _woken) = setup();
        let stopped = snap(LifecyclePhase::Stopped, None, &[]);
        pair.observe(&stopped);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.bind_started_generation(8);
        pair.observe(&stopped);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        assert!(fake.reporter().is_none());
    }

    #[test]
    fn same_observation_connection_and_code_are_not_ordered() {
        let target = "192.0.2.10:5740";
        let (mut pair, fake, _woken) = setup();
        let base = running(8, &[(target, waiting("连接中"))]);
        pair.observe(&base);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        fake.reporter().unwrap()(target, "123456");
        let online = running(8, &[(target, connected(&["USB_ADB"]))]);
        pair.observe(&online);
        pair.observe(&online);
        assert_eq!(view(&pair).code_text, "123 456");
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert_eq!(fake.calls(), start_calls());
    }

    #[test]
    fn cancel_can_use_the_exact_owner_already_queued_before_the_next_observation() {
        let target = "198.51.100.20:5740";
        let (mut pair, fake, _woken) = setup();
        assert_eq!(pair.open_round(true), OpenResult::Started);
        fake.reporter().unwrap()(target, "123456");
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
        assert_eq!(fake.abort_requests(), strs(&[target]));
    }

    #[test]
    fn unattributable_endpoint_stays_pending_and_cancel_uses_that_exact_reported_key() {
        let serial = "R5CT1234ABC";
        let endpoint = "127.0.0.1:54321";
        let (mut pair, fake, _woken) = setup();
        let base = running(9, &[(serial, waiting("连接中"))]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let reporter = fake.reporter().unwrap();
        reporter(endpoint, "654321");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "654 321");
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));

        // The ADB serial becomes Connected, but the SAS owner was the
        // loopback endpoint. Full keys differ, so this cannot be attributed.
        let serial_up = running(9, &[(serial, connected(&["USB_ADB", "wlan0#1"]))]);
        pair.observe(&serial_up);
        pair.observe(&serial_up);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert!(view(&pair).status_text.is_empty());
        assert_eq!(fake.calls(), start_calls());
        assert_eq!(fake.abort_requests(), Vec::<String>::new());

        // Cancel targets the actually reported SAS owner, not the visible
        // connected serial and not a prefix/display-name approximation.
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(fake.abort_requests(), strs(&[endpoint]));
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
        assert_eq!(view(&pair).status_text, "已取消配对，已请求中止");
    }

    #[test]
    fn cancel_and_close_only_withdraw_the_current_round_and_its_actual_device() {
        let target = "198.51.100.20:5740";
        let (mut pair, fake, _woken) = setup();
        let base = running(10, &[(target, waiting("连接中"))]);

        // Round 1: cancel before any code exists.
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let old1 = fake.reporter().unwrap();
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
        assert_eq!(view(&pair).status_text, "已取消配对（尚未收到配对码）");
        assert!(
            fake.abort_requests().is_empty(),
            "no known actual device, so no guessed abort"
        );
        assert!(fake.reporter().is_none());
        let calls_after_cancel = fake.calls();
        old1(target, "111222");
        pair.observe(&base);
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
        assert_eq!(view(&pair).status_text, "已取消配对（尚未收到配对码）");
        assert_eq!(
            fake.calls(),
            calls_after_cancel,
            "late code after cancel is ignored"
        );
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(
            fake.calls(),
            calls_after_cancel,
            "second Cancel is idempotent"
        );
        assert!(pair.handle_intent(PairIntent::Close));
        assert_eq!(fake.calls(), calls_after_cancel, "Close only hides");
        assert!(!pair.is_visible());

        // Round 2: cancel after code; only target is aborted, once.
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let old2 = fake.reporter().unwrap();
        old2(target, "333444");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "333 444");
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(pair.phase(), Some(PairPhase::Cancelled));
        assert_eq!(view(&pair).status_text, "已取消配对，已请求中止");
        assert_eq!(fake.abort_requests(), strs(&[target]));
        assert!(fake.reporter().is_none());
        let calls_after_cancel = fake.calls();
        old2(target, "555666");
        pair.observe(&base);
        assert!(!pair.handle_intent(PairIntent::Cancel));
        assert_eq!(fake.calls(), calls_after_cancel);
        assert_eq!(
            fake.abort_requests(),
            strs(&[target]),
            "still exactly one abort"
        );
        assert!(pair.handle_intent(PairIntent::Close));
        assert_eq!(fake.calls(), calls_after_cancel);

        // Round 3: native title-bar close while waiting behaves like cancel
        // of this actual current-round device, then hides.
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let old3 = fake.reporter().unwrap();
        old3(target, "777888");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "777 888");
        pair.request_close();
        assert!(!pair.is_visible());
        assert!(pair.view(false, ACCENT).is_none());
        assert_eq!(fake.abort_requests(), strs(&[target, target]));
        assert!(fake.reporter().is_none());
        let calls_after_close = fake.calls();
        old3(target, "999000");
        pair.observe(&base);
        assert_eq!(fake.calls(), calls_after_close);
        pair.shutdown();
        assert_eq!(
            fake.calls(),
            calls_after_close,
            "shutdown after hidden is a no-op"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.as_str() == "set_pairing_mode:false")
                .count(),
            3,
            "each of the three cancelled/closed rounds turned pairing mode off exactly once"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.as_str() == "set_pairing_mode:true")
                .count(),
            3,
            "each explicit allowed round opened pairing mode once"
        );
    }

    #[test]
    fn stopped_or_stopping_or_changed_generation_invalidates_the_pending_round() {
        let target = "203.0.113.30:5740";
        let (mut pair, fake, _woken) = setup();

        // Opening before the engine is Running stays honestly pending; it is
        // not failed merely because no generation exists yet.
        let stopped = snap(
            LifecyclePhase::Stopped,
            None,
            &[(target, connected(&["USB_ADB"]))],
        );
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&stopped);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert_eq!(view(&pair).code_text, PAIR_CODE_PLACEHOLDER);
        assert!(fake.reporter().is_some());

        let generation11 = running(11, &[(target, waiting("连接中"))]);
        pair.observe(&generation11);
        let reporter1 = fake.reporter().unwrap();
        reporter1(target, "121212");
        pair.observe(&generation11);
        assert_eq!(view(&pair).code_text, "121 212");

        // Stopping may still carry a late Connected callback in the snapshot.
        let stopping = snap(
            LifecyclePhase::Stopping,
            Some(11),
            &[(target, connected(&["USB_ADB"]))],
        );
        pair.observe(&stopping);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        assert_eq!(view(&pair).status_text, "接收已停止，配对未完成");
        assert!(fake.reporter().is_none());
        let mut expected = start_calls();
        expected.extend(strs(&["set_pairing_mode:false", "set_sas_reporter:None"]));
        assert_eq!(
            fake.calls(),
            expected,
            "stopping only turns mode off and detaches: no success or abort call"
        );
        pair.observe(&running(12, &[(target, connected(&["USB_ADB"]))]));
        assert_eq!(
            pair.phase(),
            Some(PairPhase::Failed),
            "terminal state is stable"
        );
        assert_eq!(fake.calls(), expected);
        assert!(pair.handle_intent(PairIntent::Close));
        assert_eq!(fake.calls(), expected);

        // Even a direct generation switch while still Running invalidates:
        // Connected in a different generation cannot belong to this round.
        let gen12_wait = running(12, &[(target, waiting("连接中"))]);
        pair.observe(&gen12_wait);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&gen12_wait);
        let reporter2 = fake.reporter().unwrap();
        reporter2(target, "343434");
        pair.observe(&gen12_wait);
        assert_eq!(view(&pair).code_text, "343 434");
        let gen13_up = running(13, &[(target, connected(&["USB_ADB"]))]);
        pair.observe(&gen13_up);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        assert_eq!(view(&pair).status_text, "接收已停止，配对未完成");
        assert!(fake.reporter().is_none());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| c.as_str() == "set_pairing_mode:false")
                .count(),
            2,
            "both invalidated rounds turned mode off, neither claimed success"
        );
        assert!(fake.abort_requests().is_empty());
    }

    #[test]
    fn real_backend_stop_message_fails_only_for_the_exact_current_sas_device() {
        let target = "device-exact";
        let other = "device-other";
        let (mut pair, fake, _woken) = setup();
        let base = running(7, &[(target, waiting("连接中"))]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let reporter = fake.reporter().unwrap();
        reporter(target, "112233");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "112 233");

        // A stopped entry for another device is irrelevant and not displayed.
        fake.set_stopped(other, "其它设备的失败");
        pair.observe(&base);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        assert!(view(&pair).status_text.is_empty());
        assert!(fake.reporter().is_some());
        assert_eq!(fake.calls(), start_calls());

        // The backend's real sentence for the exact SAS device is a failure,
        // never a fabricated success.
        fake.set_stopped(target, "配对失败：手机拒绝或已超时");
        pair.observe(&base);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        assert_eq!(view(&pair).status_text, "配对失败：手机拒绝或已超时");
        assert_eq!(view(&pair).button_intent(), PairIntent::Close);
        assert!(fake.reporter().is_none());
        let mut expected = start_calls();
        expected.extend(strs(&["set_pairing_mode:false", "set_sas_reporter:None"]));
        assert_eq!(fake.calls(), expected);
        assert!(fake.abort_requests().is_empty());
        assert!(pair.handle_intent(PairIntent::Close));
        assert_eq!(fake.calls(), expected, "failure Close only hides");
    }

    #[test]
    fn finished_pairing_round_keeps_core_pairing_protection_for_same_process() {
        let (mut pair, fake, _) = setup();
        let target = "192.168.3.117:5740";
        let base = running(7, &[(target, waiting("连接中"))]);
        assert_eq!(pair.open_round(true), OpenResult::Started);
        pair.observe(&base);
        let reporter = fake.reporter().expect("reporter installed");
        reporter(target, "123456");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "123 456");
        let connected = running(7, &[(target, connected(&["USB_ADB"]))]);
        pair.observe(&connected);
        assert_eq!(pair.phase(), Some(PairPhase::ConnectedUnverified));
        let calls = fake.calls();
        assert!(calls.iter().any(|call| call == "set_enabled:true"));
        assert!(
            !calls.iter().any(|call| call == "set_enabled:false"),
            "pairing round end must keep core pairing protection enabled"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.as_str() == "set_pairing_mode:false")
                .count(),
            1,
            "only the per-round pairing mode is cleared on success"
        );
        assert!(pair.handle_intent(PairIntent::Close));
        assert!(
            !fake.calls().iter().any(|call| call == "set_enabled:false"),
            "closing the finished pairing window never disables core protection"
        );
    }

    #[test]
    fn pairing_off_engine_blocked_fails_before_sas_code_with_full_reason() {
        let (mut pair, fake, _) = setup();
        assert_eq!(pair.open_round(true), OpenResult::Started);
        let base = running(7, &[("PJZ110", EngineState::Waiting("正在连接".into()))]);
        pair.observe(&base);
        assert_eq!(pair.phase(), Some(PairPhase::Waiting));
        let full = hfx_receiver::pairing::wire::pairing_off_message();
        let blocked = running(7, &[("PJZ110", EngineState::Blocked(full.clone()))]);
        pair.observe(&blocked);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        let failed = view(&pair);
        assert_eq!(failed.status_text, format!("PJZ110：{full}"));
        assert!(failed.status_text.contains("配对与加密"));
        assert!(fake.reporter().is_none());
        let mut expected = start_calls();
        expected.extend(strs(&["set_pairing_mode:false", "set_sas_reporter:None"]));
        assert_eq!(fake.calls(), expected);
    }

    #[test]
    fn protocol_version_retrying_on_reported_device_is_a_full_failure_sentence() {
        let (mut pair, fake, _) = setup();
        assert_eq!(pair.open_round(true), OpenResult::Started);
        let target = "SERIAL-PROTO-MISMATCH";
        let base = running(7, &[(target, EngineState::Waiting("正在连接".into()))]);
        pair.observe(&base);
        let reporter = fake.reporter().unwrap();
        reporter(target, "112233");
        pair.observe(&base);
        assert_eq!(view(&pair).code_text, "112 233");
        let full = "协议版本不一致：电脑端 319，手机端 309，请更新其中一端后再连接";
        let mismatch = running(7, &[(target, EngineState::Retrying(full.to_owned()))]);
        pair.observe(&mismatch);
        assert_eq!(pair.phase(), Some(PairPhase::Failed));
        let failed = view(&pair);
        assert_eq!(failed.status_text, format!("{target}：{full}"));
        assert!(failed.status_text.contains("电脑端 319"));
        assert!(failed.status_text.contains("手机端 309"));
        assert_eq!(failed.button_intent(), PairIntent::Close);
        assert!(fake.reporter().is_none());
    }
}
