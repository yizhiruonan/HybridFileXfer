//! Receive-only native child windows for the isolated trial.
//! Window identity is a full session key, never a title, display name, or row.
//!
//! Pause/continue drives the single process-wide `control::pause` flag shared
//! by every receive (and any send) in this process. The view only reports an
//! intent; `decide_pause` revalidates it against the live generation, the exact
//! operation id and the real guard flags before the host touches that flag.
//! Starting a pause is limited to the sole live receive panel. Once the
//! process is globally paused, resume stays available from the live panels so
//! no window can hide the only way back.
//!
//! Cancellation is two-step and equally guarded. The view only emits a
//! `RequestCancel` intent; `request_cancel` revalidates the exact window,
//! OperationId, direction, engine generation and real control flags, then
//! binds one one-shot confirmation target. The separate dialog (drawn by
//! `cancel::show`) can only yield `Keep`/`Discard` through `resolve_cancel_ask`,
//! which revalidates again and consumes the confirmation before the host may
//! call `control::cancel_receive`. Continue, Escape and closing never commit.
//! The CPUI host (`pilot_app`) also freezes the receive locally through
//! `control::begin_cancel_dialog_pause()` when a validated request opens this
//! dialog; that hold is not broadcast as a phone pause. On non-confirming
//! endings (Continue/Escape/title close/expiry/open failure) the host asks
//! `control::end_cancel_dialog_pause()` once to release only a pause that is
//! still dialog-owned and not a manual, remote or phone-confirmed pause.
//! Confirmed cancellation hands the state to `control::cancel_receive`, whose
//! cancellation/reset path clears the hold. This module still never writes
//! pause flags itself.

use std::collections::BTreeMap;

use cpui::{AppControl, Options, Ui, Window};
use hfx_receiver::control;

use super::cancel;
use super::cancel_intent;
use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::pilot_receive_close::{ReceiveCloseBackground, ReceiveCloseDecision};
use super::transfer::{
    OpState, OperationId, TransferAction, TransferControls, TransferOp, TransferSnapshot,
    TransferTheme, TransferView, TRANSFER_WINDOW_WIDTH,
};

struct Panel {
    window: Window,
    snapshot: TransferSnapshot,
    view: TransferView,
    height: f32,
}

#[derive(Default)]
pub(super) struct ReceiveWindows {
    panels: BTreeMap<String, Panel>,
    dismissed: BTreeMap<String, OperationId>,
    /// Worker generation of the last sample that reconciled these panels.
    generation: Option<u64>,
    /// Cancel confirmation bound to one exact receive round, plus the last
    /// cancellation the real core accepted for a round.
    cancel: CancelFlow,
    /// Title-bar close question of one live receive progress window. It never
    /// hides, pauses, resumes or cancels anything by itself.
    close_pending: Option<ReceiveClosePending>,
}

#[derive(Debug, PartialEq)]
enum Change {
    Open { window: Window, height: f32 },
    Close(Window),
}

/// A live intent from a receive panel that needs host-level routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReceiveIntent {
    /// Pause/resume chip of the exact operation in this window was activated.
    /// The host must revalidate it with `pause_target` before calling
    /// `control::pause`.
    TogglePause { window: Window, op: OperationId },
    /// Cancel chip of the exact receive operation in this window was activated.
    /// It is only a request to confirm: the host must revalidate it with
    /// `request_cancel`, then open the separate confirmation dialog. Nothing is
    /// cancelled until the user chooses KeepProgress/DiscardPartial there.
    RequestCancel {
        window: Window,
        op: OperationId,
        /// Direction reported by the view at click time; preserved so the host
        /// can refuse a stale or non-receive request instead of discarding it.
        sending: bool,
    },
    /// A terminal/failed-note chip already hid this exact panel. The host may
    /// dismiss only its matching receipt row locally; this never cancels.
    Dismissed { key: String, op: OperationId },
}

/// Process-wide pause inputs captured at one moment. Pure data so the guard
/// can be tested exhaustively without mutating real atomics or engine threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PauseFacts {
    pub phase_running: bool,
    pub engine_generation: Option<u64>,
    pub view_generation: Option<u64>,
    /// Receive guard active in this process (`control::receiving()`).
    pub receiving: bool,
    /// Any send active in this process (`control::sending()`); pause is shared.
    pub sending: bool,
    /// The real flag (`control::paused()`), set locally or by the phone.
    pub paused: bool,
    pub cancel_requested: bool,
    pub cancelled: bool,
    /// Live receive panels the host is currently showing.
    pub active_panels: usize,
}

impl PauseFacts {
    /// The host clears a pause flag that outlived its live receive or engine
    /// generation. While a receive is genuinely active, or a send owns the
    /// shared flag, the host leaves it alone.
    pub(super) fn needs_release(self) -> bool {
        self.paused && !self.sending && (!self.receiving || !self.phase_running)
    }
}

/// Why a pause/resume click was refused. Kept explicit so the host logs the
/// real reason and never burns a process-wide flag on an unattributable click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PauseRefusal {
    NotRunning,
    GenerationChanged,
    NotLiveOperation,
    NothingReceiving,
    SendingActive,
    Cancelling,
    AlreadyCancelled,
    NotSoleReceivePanel,
}

/// Returns the value the host should pass to `control::pause`.
/// `owned_live_op` is true only when the clicked chip belongs to a non-terminal
/// Running/Paused operation in the exact window that reported the intent.
pub(super) fn decide_pause(facts: PauseFacts, owned_live_op: bool) -> Result<bool, PauseRefusal> {
    if !facts.phase_running {
        return Err(PauseRefusal::NotRunning);
    }
    if facts.engine_generation.is_none() || facts.engine_generation != facts.view_generation {
        return Err(PauseRefusal::GenerationChanged);
    }
    if !owned_live_op {
        return Err(PauseRefusal::NotLiveOperation);
    }
    if !facts.receiving {
        return Err(PauseRefusal::NothingReceiving);
    }
    if facts.sending {
        return Err(PauseRefusal::SendingActive);
    }
    if facts.cancel_requested {
        return Err(PauseRefusal::Cancelling);
    }
    if facts.cancelled {
        return Err(PauseRefusal::AlreadyCancelled);
    }
    if facts.paused {
        // Globally paused: resume stays reachable from the live panels even
        // when several receives share this one process-wide flag.
        return Ok(false);
    }
    if facts.active_panels != 1 {
        // Never start a process-wide pause from a multi-window state where the
        // clicked window is not the sole live receive being paused.
        return Err(PauseRefusal::NotSoleReceivePanel);
    }
    Ok(true)
}

/// Window identity of the independent cancel-confirmation dialog opened over
/// one live receive panel. Only one confirmation can exist at a time.
pub(super) fn cancel_ask_window() -> Window {
    Window::named("cpui-live-receive-cancel-ask")
}

/// Fixed independent native window name for “关闭接收窗口？” confirmation.
/// Distinct from receive/send cancel dialogs and from every progress panel.
pub(super) fn receive_close_ask_window() -> Window {
    Window::named("cpui-live-receive-close-ask")
}

/// One-shot title-bar close question bound to the exact live receive round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReceiveClosePending {
    pub target: CancelTarget,
    pub origin: Window,
}

/// What a title-bar × on a mounted receive progress window should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReceiveTitleCloseOutcome {
    /// Bound one close question. The progress panel stays mounted until answered.
    Ask,
    /// A close or cancel confirmation is already pending; nothing changes.
    AlreadyPending,
    /// Terminal/notice/interrupting or no longer live: old local-only hide.
    DismissNow,
}

/// Facts the receive close confirmation view renders from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReceiveCloseAskView {
    pub background: ReceiveCloseBackground,
    pub cancel_available: bool,
}

/// Result of answering the receive close question once. Only
/// CancelConfirmationOpened binds the existing receive cancel pending (and
/// still never calls the core). DismissInBackground only names the panel to
/// hide after the host has applied the existing last-paused-window rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReceiveCloseResolution {
    DismissInBackground { origin: Window },
    CancelConfirmationOpened { target: CancelTarget },
    CancelUnavailable(CancelRefusal),
    Stale(CancelRefusal),
}

/// Process-wide cancellation inputs captured at one UI decision, mirroring
/// [`PauseFacts`]. Pure data so the guards can be tested exhaustively without
/// mutating real control atomics or engine threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CancelFacts {
    pub phase_running: bool,
    pub engine_generation: Option<u64>,
    pub view_generation: Option<u64>,
    /// Receive guard active in this process (`control::receiving()`).
    pub receiving: bool,
    /// Any send active in this process (`control::sending()`); a receiving
    /// cancel must never be committed while sending owns the control flags.
    pub sending: bool,
    /// A cancel was already accepted for the current receive
    /// (`control::cancel_requested()`): the idempotent gate is closed.
    pub cancel_requested: bool,
    /// A cancel is in effect (`control::cancelled()`).
    pub cancelled: bool,
}

/// Why a receive cancel request or confirmation was refused. Kept explicit so
/// the host logs the real reason and never submits a stale/foreign cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CancelRefusal {
    NotRunning,
    GenerationChanged,
    WrongDirection,
    NotLiveOperation,
    NothingReceiving,
    AlreadyCancelling,
    AlreadyCancelled,
    /// More than one live receive could be meant, or no unique cancellable op.
    AmbiguousTargets,
    /// A confirmation dialog is already bound to a target.
    ConfirmationPending,
    NoPendingConfirmation,
    /// The host already observed the core accept a cancel for this exact round.
    AlreadyAccepted,
    /// The receipt no longer matches the sole live receive.
    StaleConfirmation,
}

/// Exact identity bound into one cancel confirmation. The window, session key,
/// operation round and engine generation must all still be the live receive
/// when the user chooses Keep/Discard; anything else is stale and never commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CancelTarget {
    pub window: Window,
    pub session: String,
    pub op: OperationId,
    pub generation: u64,
}

impl CancelTarget {
    /// Identity handed to `cancel_intent::Confirmation`. Its numeric field binds
    /// the engine generation here; the exact OperationId round is additionally
    /// pinned by this outer `CancelTarget` on every check.
    fn receipt_target(&self) -> cancel_intent::Target {
        cancel_intent::Target {
            direction: cancel_intent::Direction::Receive,
            session: self.session.clone(),
            operation: self.generation,
        }
    }
}

/// Result of consuming one confirmation dialog choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CancelResolution {
    /// The user kept the transfer going (Continue/Escape/close). Never commits.
    Continue,
    /// The one-shot confirmation was consumed for this exact live target and
    /// the host may call `control::cancel_receive(choice)` exactly once.
    Commit {
        target: CancelTarget,
        choice: control::CancelChoice,
    },
    /// The ask was consumed without a commit because it no longer matched.
    Stale(CancelRefusal),
}

struct PendingCancel {
    target: CancelTarget,
    receipt: cancel_intent::Confirmation,
}

#[derive(Default)]
struct CancelFlow {
    pending: Option<PendingCancel>,
    /// The last cancel the real `control::cancel_receive` accepted. Bound to
    /// the exact round so its cancel chip stays withdrawn even after the core
    /// resets the one-shot global flag; a new round has a different id.
    accepted: Option<CancelTarget>,
}

impl CancelFlow {
    fn accepted_matches(&self, target: &CancelTarget) -> bool {
        self.accepted.as_ref().is_some_and(|accepted| {
            accepted.window == target.window
                && accepted.session == target.session
                && accepted.op == target.op
                && accepted.generation == target.generation
        })
    }
}

/// Guards a receive cancel request or confirmation. Order mirrors
/// [`decide_pause`]: live engine generation first, then direction, exact live
/// operation, real receive guard and finally the one-shot cancel gates.
/// `owned_live_op` is true only when the clicked/confirmed operation is the
/// sole non-terminal Running/Paused operation of the exact still-live panel.
pub(super) fn decide_cancel_request(
    facts: CancelFacts,
    owned_live_op: bool,
    sending: bool,
) -> Result<(), CancelRefusal> {
    if !facts.phase_running {
        return Err(CancelRefusal::NotRunning);
    }
    if facts.engine_generation.is_none() || facts.engine_generation != facts.view_generation {
        return Err(CancelRefusal::GenerationChanged);
    }
    if sending || facts.sending {
        return Err(CancelRefusal::WrongDirection);
    }
    if !owned_live_op {
        return Err(CancelRefusal::NotLiveOperation);
    }
    if !facts.receiving {
        return Err(CancelRefusal::NothingReceiving);
    }
    if facts.cancel_requested {
        return Err(CancelRefusal::AlreadyCancelling);
    }
    if facts.cancelled {
        return Err(CancelRefusal::AlreadyCancelled);
    }
    Ok(())
}

/// The sole Running/Paused operation of a one-operation receive snapshot.
fn single_live_op(snapshot: &TransferSnapshot) -> Option<&TransferOp> {
    let mut ops = snapshot.ops.iter();
    let only = ops.next()?;
    if ops.next().is_some() {
        return None;
    }
    matches!(only.state, OpState::Running | OpState::Paused).then_some(only)
}

fn has_live_op(snapshot: &TransferSnapshot) -> bool {
    snapshot
        .ops
        .iter()
        .any(|item| matches!(item.state, OpState::Running | OpState::Paused))
}

/// A snapshot is attributable to a live receive only while none of the host's
/// terminal/direction flags say the round is over or belongs to sending/cancel.
fn live_receive_snapshot(snapshot: &TransferSnapshot) -> bool {
    !snapshot.done
        && !snapshot.failed
        && !snapshot.ended_by_cancel
        && !snapshot.interrupted
        && !snapshot.unconfirmed
        && !snapshot.sending_now
        && !snapshot.cancelling
}

impl ReceiveWindows {
    fn reconcile(&mut self, mut active: BTreeMap<String, TransferSnapshot>) -> Vec<Change> {
        active.retain(|key, shot| !key.trim().is_empty() && !shot.ops.is_empty());
        self.dismissed.retain(|key, id| {
            active
                .get(key)
                .and_then(|shot| shot.ops.first())
                .is_some_and(|op| &op.id == id)
        });
        active.retain(|key, _| !self.dismissed.contains_key(key));
        let mut changes = Vec::new();
        self.panels.retain(|key, panel| {
            if active.contains_key(key) {
                true
            } else {
                changes.push(Change::Close(panel.window));
                false
            }
        });
        for (key, mut shot) in active {
            if let Some(panel) = self.panels.get_mut(&key) {
                shot.details = panel.snapshot.details;
                panel.snapshot = shot;
            } else {
                let window = Window::named(("cpui-live-receive", &key));
                let height = visible_height(&shot);
                changes.push(Change::Open { window, height });
                self.panels.insert(
                    key,
                    Panel {
                        window,
                        snapshot: shot,
                        view: TransferView::new(),
                        height,
                    },
                );
            }
        }
        self.prune_accepted_cancel();
        // A retired/replaced round or hidden origin cannot keep a close question.
        let stale_close = self.close_pending.as_ref().is_some_and(|pending| {
            !self
                .panels
                .get(&pending.target.session)
                .is_some_and(|panel| {
                    panel.window == pending.origin
                        && live_receive_snapshot(&panel.snapshot)
                        && single_live_op(&panel.snapshot)
                            .is_some_and(|only| only.id == pending.target.op)
                })
        });
        if stale_close {
            self.close_pending = None;
        }
        changes
    }

    /// Drops the accepted-cancel record once its exact window, round or engine
    /// generation is gone. A new round on the same session key must be able to
    /// cancel again; an old round must never reuse the record.
    fn prune_accepted_cancel(&mut self) {
        let generation = self.generation;
        let keep = match self.cancel.accepted.as_ref() {
            None => true,
            Some(accepted) => {
                generation == Some(accepted.generation)
                    && self.panels.get(&accepted.session).is_some_and(|panel| {
                        panel.window == accepted.window
                            && panel.snapshot.ops.len() == 1
                            && panel.snapshot.ops[0].id == accepted.op
                    })
            }
        };
        if !keep {
            self.cancel.accepted = None;
        }
    }

    /// Projects the host-owned `cancelling` flag from the real core state and
    /// the exact accepted round. It only withdraws the cancel/pause chips for
    /// that round; it never invents Done/Failed/ended_by_cancel or success.
    fn project_cancelling(&mut self, real_cancelling: bool) {
        let generation = self.generation;
        let accepted = self.cancel.accepted.as_ref();
        for (key, panel) in self.panels.iter_mut() {
            let host_accepted = accepted.is_some_and(|acc| {
                generation == Some(acc.generation)
                    && acc.session == key.as_str()
                    && acc.window == panel.window
                    && panel.snapshot.ops.len() == 1
                    && panel.snapshot.ops[0].id == acc.op
            });
            let still_live = !panel.snapshot.done
                && !panel.snapshot.failed
                && !panel.snapshot.ended_by_cancel
                && !panel.snapshot.interrupted
                && !panel.snapshot.unconfirmed
                && !panel.snapshot.sending_now;
            panel.snapshot.cancelling = still_live && (host_accepted || real_cancelling);
        }
    }

    /// Reconciles panels and projects cancellation from the real core state.
    /// `real_cancelling` must be `control::receiving() && control::cancel_requested()`.
    pub(super) fn update(
        &mut self,
        app: &mut AppControl<'_>,
        active: BTreeMap<String, TransferSnapshot>,
        generation: Option<u64>,
        real_cancelling: bool,
    ) {
        self.generation = generation;
        let changes = self.reconcile(active);
        self.project_cancelling(real_cancelling);
        for change in changes {
            match change {
                Change::Open { window, height } => {
                    app.open_window(
                        window,
                        Options::new(if cfg!(feature = "formal-release") {
                            "正在接收"
                        } else {
                            "正在接收 · CPUI 试用"
                        })
                        .size(TRANSFER_WINDOW_WIDTH, height)
                        .min_size(TRANSFER_WINDOW_WIDTH, 128.0)
                        .always_on_top(true),
                    );
                }
                Change::Close(window) => app.close_window(window),
            }
        }
    }

    /// True while at least one non-dismissed receive panel is mounted.
    pub(super) fn has_live_panels(&self) -> bool {
        !self.panels.is_empty()
    }

    /// True only for a mounted receive progress panel named by `window`.
    pub(super) fn contains_window(&self, window: Window) -> bool {
        self.panels.values().any(|panel| panel.window == window)
    }

    /// Why an open receive close question is no longer valid. `None` means its
    /// origin is still the exact live receive round and may be asked about.
    fn close_question_refusal(
        &self,
        target: &CancelTarget,
        facts: CancelFacts,
    ) -> Option<CancelRefusal> {
        if !facts.phase_running {
            return Some(CancelRefusal::NotRunning);
        }
        if facts.engine_generation.is_none()
            || facts.engine_generation != Some(target.generation)
            || facts.view_generation != Some(target.generation)
            || self.generation != Some(target.generation)
        {
            return Some(CancelRefusal::GenerationChanged);
        }
        if facts.sending {
            return Some(CancelRefusal::WrongDirection);
        }
        let Some(panel) = self.panels.get(&target.session) else {
            return Some(CancelRefusal::NotLiveOperation);
        };
        if panel.window != target.window
            || !live_receive_snapshot(&panel.snapshot)
            || panel.snapshot.cancelling
        {
            return Some(CancelRefusal::NotLiveOperation);
        }
        let Some(only) = single_live_op(&panel.snapshot) else {
            return Some(CancelRefusal::NotLiveOperation);
        };
        if only.id != target.op {
            return Some(CancelRefusal::NotLiveOperation);
        }
        if self.cancel.pending.is_some() {
            return Some(CancelRefusal::ConfirmationPending);
        }
        if facts.cancelled {
            return Some(CancelRefusal::AlreadyCancelled);
        }
        if facts.cancel_requested || self.cancel.accepted_matches(target) {
            return Some(CancelRefusal::AlreadyCancelling);
        }
        if !facts.receiving {
            return Some(CancelRefusal::NothingReceiving);
        }
        None
    }

    /// Title-bar × on a mounted receive progress panel. For an exact live
    /// receive it only binds one close question; nothing is hidden/paused/
    /// cancelled yet. Existing close or cancel confirmations make repeated ×
    /// a no-op; terminal, interrupting or non-live panels keep the old hide.
    pub(super) fn request_title_close(
        &mut self,
        window: Window,
        engine: &LifecycleSnapshot,
    ) -> ReceiveTitleCloseOutcome {
        let facts = self.cancel_facts(engine);
        self.request_title_close_with_facts(window, facts)
    }

    fn request_title_close_with_facts(
        &mut self,
        window: Window,
        facts: CancelFacts,
    ) -> ReceiveTitleCloseOutcome {
        let Some((key, op)) = self.panels.iter().find_map(|(key, panel)| {
            if panel.window != window {
                return None;
            }
            let only = single_live_op(&panel.snapshot)?;
            Some((key.clone(), only.id.clone()))
        }) else {
            return ReceiveTitleCloseOutcome::DismissNow;
        };
        if self.close_pending.is_some() || self.cancel.pending.is_some() {
            return ReceiveTitleCloseOutcome::AlreadyPending;
        }
        let Some(generation) = facts.engine_generation else {
            return ReceiveTitleCloseOutcome::DismissNow;
        };
        let target = CancelTarget {
            window,
            session: key,
            op,
            generation,
        };
        if self.close_question_refusal(&target, facts).is_some() {
            return ReceiveTitleCloseOutcome::DismissNow;
        }
        self.close_pending = Some(ReceiveClosePending {
            target,
            origin: window,
        });
        ReceiveTitleCloseOutcome::Ask
    }

    pub(super) fn pending_close(&self) -> Option<&ReceiveClosePending> {
        self.close_pending.as_ref()
    }

    /// Forget a pending receive close question without hiding anything.
    pub(super) fn abandon_close_ask(&mut self) -> bool {
        self.close_pending.take().is_some()
    }

    /// Revalidate the open receive close question against fresh lifecycle and
    /// real control facts. Consumed without action on any mismatch.
    pub(super) fn expire_close_ask(&mut self, engine: &LifecycleSnapshot) -> Option<CancelRefusal> {
        let facts = self.cancel_facts(engine);
        self.expire_close_ask_with_facts(facts)
    }

    fn expire_close_ask_with_facts(&mut self, facts: CancelFacts) -> Option<CancelRefusal> {
        let pending = self.close_pending.clone()?;
        let refusal = self.close_question_refusal(&pending.target, facts);
        if refusal.is_some() {
            self.close_pending = None;
        }
        refusal
    }

    /// Accurate facts for the close confirmation view: what the background
    /// side will do under the real process pause and panel set, and whether
    /// the existing receive cancel confirmation is available for this target.
    pub(super) fn close_ask_view(
        &self,
        engine: &LifecycleSnapshot,
        paused: bool,
    ) -> Option<ReceiveCloseAskView> {
        let facts = self.cancel_facts(engine);
        self.close_ask_view_with_facts(facts, paused)
    }

    fn close_ask_view_with_facts(
        &self,
        facts: CancelFacts,
        paused: bool,
    ) -> Option<ReceiveCloseAskView> {
        let pending = self.close_pending.as_ref()?;
        if self
            .close_question_refusal(&pending.target, facts)
            .is_some()
        {
            return None;
        }
        let background = if paused {
            if self.is_last_live_panel(pending.origin) {
                ReceiveCloseBackground::ResumeBeforeHide
            } else {
                ReceiveCloseBackground::KeepPaused
            }
        } else {
            ReceiveCloseBackground::ContinueRunning
        };
        let selected = pending.target.receipt_target();
        let active = self.live_cancel_receipt_targets(pending.target.generation);
        let cancel_available = !self.cancel.accepted_matches(&pending.target)
            && self.cancel.pending.is_none()
            && decide_cancel_request(facts, true, false).is_ok()
            && active == std::slice::from_ref(&selected);
        Some(ReceiveCloseAskView {
            background,
            cancel_available,
        })
    }

    /// Answer the receive close question once. Background only authorizes the
    /// host to hide the origin (old last-paused-window resume still applies).
    /// CancelReceive only binds the existing independent Keep/Discard receive
    /// confirmation through the same guarded request path as its × chip; this
    /// method never calls control::cancel_receive/pause and never deletes data.
    pub(super) fn resolve_close_ask(
        &mut self,
        decision: ReceiveCloseDecision,
        engine: &LifecycleSnapshot,
    ) -> ReceiveCloseResolution {
        let facts = self.cancel_facts(engine);
        self.resolve_close_ask_with_facts(decision, facts)
    }

    fn resolve_close_ask_with_facts(
        &mut self,
        decision: ReceiveCloseDecision,
        facts: CancelFacts,
    ) -> ReceiveCloseResolution {
        let Some(pending) = self.close_pending.take() else {
            return ReceiveCloseResolution::Stale(CancelRefusal::NoPendingConfirmation);
        };
        if let Some(reason) = self.close_question_refusal(&pending.target, facts) {
            return ReceiveCloseResolution::Stale(reason);
        }
        match decision {
            ReceiveCloseDecision::ContinueInBackground => {
                ReceiveCloseResolution::DismissInBackground {
                    origin: pending.origin,
                }
            }
            ReceiveCloseDecision::CancelReceive => match self.request_cancel_with_facts(
                pending.target.window,
                &pending.target.op,
                false,
                facts,
            ) {
                Ok(target) => ReceiveCloseResolution::CancelConfirmationOpened { target },
                Err(reason) => ReceiveCloseResolution::CancelUnavailable(reason),
            },
        }
    }

    /// True only for the single mounted panel named by `window`. Used before
    /// hiding a paused window so the last visible resume entry cannot vanish.
    pub(super) fn is_last_live_panel(&self, window: Window) -> bool {
        let mut live = self
            .panels
            .values()
            .filter(|panel| live_receive_snapshot(&panel.snapshot));
        let only = live.next();
        live.next().is_none() && only.is_some_and(|panel| panel.window == window)
    }

    fn owns_live_op(&self, window: Window, op: &OperationId) -> bool {
        self.panels.values().any(|panel| {
            panel.window == window
                && live_receive_snapshot(&panel.snapshot)
                && panel.snapshot.ops.iter().any(|item| {
                    &item.id == op && matches!(item.state, OpState::Running | OpState::Paused)
                })
        })
    }

    /// Session key of the sole non-terminal Running/Paused operation in the
    /// exact panel named by `window`, when its snapshot is still a live receive.
    fn live_cancel_target_for(&self, window: Window, op: &OperationId) -> Option<&str> {
        self.panels.iter().find_map(|(key, panel)| {
            if panel.window != window || !live_receive_snapshot(&panel.snapshot) {
                return None;
            }
            let only = single_live_op(&panel.snapshot)?;
            (&only.id == op).then_some(key.as_str())
        })
    }

    fn is_live_cancel_target(&self, target: &CancelTarget) -> bool {
        self.panels.get(&target.session).is_some_and(|panel| {
            panel.window == target.window
                && live_receive_snapshot(&panel.snapshot)
                && single_live_op(&panel.snapshot).is_some_and(|only| &only.id == &target.op)
        })
    }

    /// Every receive panel that a process-wide cancel could currently affect.
    /// Used with `cancel_intent::Confirmation` so only one unambiguous live
    /// receive can open or commit a confirmation.
    fn live_cancel_receipt_targets(&self, generation: u64) -> Vec<cancel_intent::Target> {
        self.panels
            .iter()
            .filter_map(|(key, panel)| {
                (live_receive_snapshot(&panel.snapshot) && has_live_op(&panel.snapshot)).then(
                    || cancel_intent::Target {
                        direction: cancel_intent::Direction::Receive,
                        session: key.clone(),
                        operation: generation,
                    },
                )
            })
            .collect()
    }

    /// Captures the real process-wide control flags for one cancel decision.
    pub(super) fn cancel_facts(&self, engine: &LifecycleSnapshot) -> CancelFacts {
        CancelFacts {
            phase_running: engine.phase == LifecyclePhase::Running,
            engine_generation: engine.generation,
            view_generation: self.generation,
            receiving: control::receiving(),
            sending: control::sending(),
            cancel_requested: control::cancel_requested(),
            cancelled: control::cancelled(),
        }
    }

    /// Visibility only: whether the CPUI receive host may draw a cancel chip
    /// on `window` this frame. Uses the same guards as `request_cancel`.
    pub(super) fn cancel_visible_for(&self, window: Window, facts: CancelFacts) -> bool {
        self.cancel_visible_with_facts(window, facts)
    }

    fn cancel_visible_with_facts(&self, window: Window, facts: CancelFacts) -> bool {
        // While this dialog is open its own chip is already being confirmed.
        if self.cancel.pending.is_some() {
            return false;
        }
        let Some((key, panel)) = self.panels.iter().find(|(_, panel)| panel.window == window)
        else {
            return false;
        };
        if !live_receive_snapshot(&panel.snapshot) {
            return false;
        }
        let Some(only) = single_live_op(&panel.snapshot) else {
            return false;
        };
        if decide_cancel_request(facts, true, false).is_err() {
            return false;
        }
        let Some(generation) = facts.engine_generation else {
            return false;
        };
        let target = CancelTarget {
            window,
            session: key.clone(),
            op: only.id.clone(),
            generation,
        };
        if self.cancel.accepted_matches(&target) {
            return false;
        }
        // Only the sole cancellable receive offers cancel; a second live
        // receive makes a process-wide cancel unattributable.
        let selected = target.receipt_target();
        let active = self.live_cancel_receipt_targets(generation);
        active == std::slice::from_ref(&selected)
    }

    fn request_cancel_with_facts(
        &mut self,
        window: Window,
        op: &OperationId,
        sending: bool,
        facts: CancelFacts,
    ) -> Result<CancelTarget, CancelRefusal> {
        if self.cancel.pending.is_some() {
            return Err(CancelRefusal::ConfirmationPending);
        }
        let owned = self.live_cancel_target_for(window, op).is_some();
        decide_cancel_request(facts, owned, sending)?;
        let Some(generation) = facts.engine_generation else {
            return Err(CancelRefusal::GenerationChanged);
        };
        let Some(session) = self.live_cancel_target_for(window, op).map(str::to_owned) else {
            return Err(CancelRefusal::NotLiveOperation);
        };
        let target = CancelTarget {
            window,
            session,
            op: op.clone(),
            generation,
        };
        let selected = target.receipt_target();
        let active = self.live_cancel_receipt_targets(generation);
        let mut receipt = cancel_intent::Confirmation::default();
        if !receipt.open(selected, &active) {
            return Err(CancelRefusal::AmbiguousTargets);
        }
        self.cancel.pending = Some(PendingCancel {
            target: target.clone(),
            receipt,
        });
        // Starting the real receive cancel confirmation supersedes any title-
        // bar close question: only one confirmation is ever pending.
        self.close_pending = None;
        Ok(target)
    }

    /// Revalidates a `RequestCancel` intent and, only if it passes, binds one
    /// one-shot confirmation target. This does not cancel anything and does not
    /// open a window; the host opens the dialog from `pending_cancel`.
    pub(super) fn request_cancel(
        &mut self,
        window: Window,
        op: &OperationId,
        sending: bool,
        engine: &LifecycleSnapshot,
    ) -> Result<CancelTarget, CancelRefusal> {
        let facts = self.cancel_facts(engine);
        self.request_cancel_with_facts(window, op, sending, facts)
    }

    /// Rechecks one bound target against the current panels and real flags.
    /// `None` means it is still the exact sole live receive and may commit.
    fn target_refusal(&self, target: &CancelTarget, facts: CancelFacts) -> Option<CancelRefusal> {
        if self.cancel.accepted_matches(target) {
            return Some(CancelRefusal::AlreadyAccepted);
        }
        let owned = self.is_live_cancel_target(target);
        if let Err(refusal) = decide_cancel_request(facts, owned, false) {
            return Some(refusal);
        }
        if facts.engine_generation != Some(target.generation)
            || facts.view_generation != Some(target.generation)
            || self.generation != Some(target.generation)
        {
            return Some(CancelRefusal::GenerationChanged);
        }
        let selected = target.receipt_target();
        let active = self.live_cancel_receipt_targets(target.generation);
        if active != std::slice::from_ref(&selected) {
            return Some(if active.len() > 1 {
                CancelRefusal::AmbiguousTargets
            } else {
                CancelRefusal::StaleConfirmation
            });
        }
        None
    }

    fn ask_refusal_with_facts(&self, facts: CancelFacts) -> Option<CancelRefusal> {
        let pending = self.cancel.pending.as_ref()?;
        self.target_refusal(&pending.target, facts)
    }

    /// Structural validity of the pending dialog before drawing another frame.
    pub(super) fn cancel_ask_refusal(&self, engine: &LifecycleSnapshot) -> Option<CancelRefusal> {
        let facts = self.cancel_facts(engine);
        self.ask_refusal_with_facts(facts)
    }

    /// The exact target the pending dialog is bound to, if any.
    pub(super) fn pending_cancel(&self) -> Option<&CancelTarget> {
        self.cancel.pending.as_ref().map(|pending| &pending.target)
    }

    /// Forgets a pending confirmation without committing anything (Continue,
    /// Escape, title-bar close, app quit or a stale target).
    pub(super) fn abandon_cancel_ask(&mut self) -> bool {
        self.cancel.pending.take().is_some()
    }

    /// Auto-closes a confirmation whose target no longer maps to the live
    /// receive (core left, cancel completed, engine stopped, generation/round
    /// changed or another target appeared). Returns the reason it was dropped.
    pub(super) fn expire_cancel_ask(
        &mut self,
        engine: &LifecycleSnapshot,
    ) -> Option<CancelRefusal> {
        let facts = self.cancel_facts(engine);
        self.expire_cancel_ask_with_facts(facts)
    }

    fn expire_cancel_ask_with_facts(&mut self, facts: CancelFacts) -> Option<CancelRefusal> {
        let refusal = self.ask_refusal_with_facts(facts)?;
        self.cancel.pending = None;
        Some(refusal)
    }

    fn resolve_cancel_ask_with_facts(
        &mut self,
        view_choice: cancel::Choice,
        facts: CancelFacts,
    ) -> CancelResolution {
        // Take first: every completed choice, stale or not, consumes the ask.
        let Some(pending) = self.cancel.pending.take() else {
            return CancelResolution::Stale(CancelRefusal::NoPendingConfirmation);
        };
        let PendingCancel {
            target,
            mut receipt,
        } = pending;
        let receipt_choice = match view_choice {
            cancel::Choice::Continue => return CancelResolution::Continue,
            cancel::Choice::KeepProgress => cancel_intent::Choice::Keep,
            cancel::Choice::DiscardPartial => cancel_intent::Choice::Discard,
        };
        // Revalidate the exact bound target against fresh state before using
        // the receipt. The pending ask was already taken above, so every
        // branch is one-shot even when this refuses.
        let refusal = self.target_refusal(&target, facts);
        let selected = target.receipt_target();
        let active = self.live_cancel_receipt_targets(target.generation);
        let commit = receipt.resolve(receipt_choice, &active);
        if let Some(reason) = refusal {
            return CancelResolution::Stale(reason);
        }
        let Some(commit) = commit else {
            return CancelResolution::Stale(CancelRefusal::StaleConfirmation);
        };
        if commit.target != selected {
            return CancelResolution::Stale(CancelRefusal::StaleConfirmation);
        }
        let choice = if commit.discard_partial {
            control::CancelChoice::Discard
        } else {
            control::CancelChoice::Keep
        };
        CancelResolution::Commit { target, choice }
    }

    /// Consumes one dialog choice. Only `Commit` may reach
    /// `control::cancel_receive`, and only once; Continue and every stale ask
    /// never produce a commit.
    pub(super) fn resolve_cancel_ask(
        &mut self,
        view_choice: cancel::Choice,
        engine: &LifecycleSnapshot,
    ) -> CancelResolution {
        let facts = self.cancel_facts(engine);
        self.resolve_cancel_ask_with_facts(view_choice, facts)
    }

    /// Records that the real `control::cancel_receive` accepted this target.
    /// Must only be called after it returned true.
    pub(super) fn note_cancel_accepted(&mut self, target: &CancelTarget) {
        self.cancel.accepted = Some(target.clone());
    }

    /// Captures the real process-wide control flags for one UI decision.
    /// Nothing here caches a host pause flag; `control::paused()` is the only
    /// pause source (set locally or by the phone's PAUSE_STATE).
    pub(super) fn pause_facts(&self, engine: &LifecycleSnapshot) -> PauseFacts {
        PauseFacts {
            phase_running: engine.phase == LifecyclePhase::Running,
            engine_generation: engine.generation,
            view_generation: self.generation,
            receiving: control::receiving(),
            sending: control::sending(),
            paused: control::paused(),
            cancel_requested: control::cancel_requested(),
            cancelled: control::cancelled(),
            active_panels: self
                .panels
                .values()
                .filter(|panel| live_receive_snapshot(&panel.snapshot))
                .count(),
        }
    }

    /// Visibility only: the same guards as a click, without a clicked op.
    /// A globally paused process keeps resume available from live panels even
    /// with several windows; an unpaused multi-panel state offers no pause.
    pub(super) fn pause_available(&self, engine: &LifecycleSnapshot) -> bool {
        decide_pause(self.pause_facts(engine), true).is_ok()
    }

    /// Revalidate a TogglePause intent against the engine alive right now and
    /// return the value the host should pass to `control::pause`.
    pub(super) fn pause_target(
        &self,
        window: Window,
        op: &OperationId,
        engine: &LifecycleSnapshot,
    ) -> Result<bool, PauseRefusal> {
        decide_pause(self.pause_facts(engine), self.owns_live_op(window, op))
    }

    /// Returns true when a mounted panel was hidden for this exact operation.
    pub(super) fn dismiss(&mut self, window: Window) -> bool {
        self.dismiss_with_identity(window).is_some()
    }

    /// Hide one mounted panel and return its exact session key and operation
    /// identity so the host can locally dismiss only a matching receipt row.
    /// Never sends cancellation, acknowledgement or deletion to the engine.
    pub(super) fn dismiss_with_identity(
        &mut self,
        window: Window,
    ) -> Option<(String, OperationId)> {
        let key = self
            .panels
            .iter()
            .find_map(|(key, panel)| (panel.window == window).then(|| key.clone()))?;
        let panel = self.panels.remove(&key)?;
        let op = panel.snapshot.ops.into_iter().next().map(|op| op.id);
        if let Some(op) = &op {
            self.dismissed.insert(key.clone(), op.clone());
        }
        if self
            .cancel
            .pending
            .as_ref()
            .is_some_and(|pending| pending.target.window == window)
        {
            self.cancel.pending = None;
        }
        if self
            .close_pending
            .as_ref()
            .is_some_and(|pending| pending.origin == window)
        {
            self.close_pending = None;
        }
        self.prune_accepted_cancel();
        Some((key, op.unwrap_or_else(|| OperationId::new(""))))
    }

    /// Draws one receive window and returns at most one host-routed control
    /// intent. Details and failed-dismiss are handled here. Pause/resume is
    /// surfaced only when `pause_available`; cancel is surfaced only when
    /// `cancel_available` (the host computed it for this exact window with
    /// `cancel_visible_for`). Both are typed intents only.
    pub(super) fn show(
        &mut self,
        ui: &mut Ui<'_>,
        dark: bool,
        pause_available: bool,
        cancel_available: bool,
    ) -> Option<ReceiveIntent> {
        let window = ui.window();
        let Some(panel) = self
            .panels
            .values_mut()
            .find(|panel| panel.window == window)
        else {
            return None;
        };
        let theme = TransferTheme::for_dark(dark);
        ui.set_title(panel.snapshot.title());
        let live = live_receive_snapshot(&panel.snapshot);
        let pause_visible = pause_available && live;
        let cancel_visible = cancel_available && live;
        let controls = TransferControls::Receive {
            pause: pause_visible,
            cancel: cancel_visible,
        };
        let action = panel
            .view
            .show_with_controls(ui, &panel.snapshot, &theme, controls);
        let mut intent = None;
        let mut close = false;
        match action {
            Some(TransferAction::ToggleDetails) => {
                panel.snapshot.details = !panel.snapshot.details;
                ui.request_repaint();
            }
            Some(TransferAction::Close) => close = true,
            Some(TransferAction::TogglePause { op }) if pause_visible => {
                intent = Some(ReceiveIntent::TogglePause { window, op });
            }
            Some(TransferAction::Cancel { op, sending }) if cancel_visible => {
                // Typed request only: the host revalidates it afresh and opens
                // the separate confirmation dialog. Nothing is cancelled here.
                intent = Some(ReceiveIntent::RequestCancel {
                    window,
                    op,
                    sending,
                });
            }
            // Controls the host did not report as wired stay inert.
            _ => {}
        }
        if close {
            ui.close_window();
            return self
                .dismiss_with_identity(window)
                .map(|(key, op)| ReceiveIntent::Dismissed { key, op });
        }
        let height = visible_height(&panel.snapshot);
        if (height - panel.height).abs() > 0.5 {
            panel.height = height;
            ui.set_window_size(ui.window_size().0.max(TRANSFER_WINDOW_WIDTH), height);
        }
        intent
    }
}

fn visible_height(snapshot: &TransferSnapshot) -> f32 {
    snapshot.window_height().max(128.0)
}

#[cfg(test)]
mod tests {
    use super::super::transfer::TransferOp;
    use super::*;

    fn shot(key: &str, round: u64, display: &str) -> TransferSnapshot {
        TransferSnapshot {
            title_suffix: format!(" · {display}"),
            ops: vec![TransferOp {
                id: OperationId::from_parts(key, round),
                state: OpState::Running,
                action_text: "正在接收…".to_owned(),
                percent: 25,
                detail_text: String::new(),
                file_name: "sample".to_owned(),
                eta_text: String::new(),
                remain_text: String::new(),
                speed_text: String::new(),
                fail_text: String::new(),
                chart_fill: 0.25,
                flow: 0.0,
                flow_on: false,
                segments: Vec::new(),
                curve: Vec::new(),
                guide_y: 0.0,
                rows: Vec::new(),
            }],
            ..TransferSnapshot::default()
        }
    }

    #[test]
    fn exact_session_keys_own_distinct_windows_even_when_display_names_match() {
        let mut book = ReceiveWindows::default();
        let a = "serial-with-same-prefix-a";
        let b = "serial-with-same-prefix-b";
        assert_eq!(
            book.reconcile(
                [
                    (a.to_owned(), shot(a, 1, "同名")),
                    (b.to_owned(), shot(b, 1, "同名"))
                ]
                .into()
            )
            .len(),
            2
        );
        let wa = book.panels[a].window;
        let wb = book.panels[b].window;
        assert_ne!(wa, wb);
        assert!(book
            .reconcile(
                [
                    (a.to_owned(), shot(a, 1, "改名")),
                    (b.to_owned(), shot(b, 1, "同名"))
                ]
                .into()
            )
            .is_empty());
        assert_eq!(book.panels[a].window, wa);
        assert_eq!(
            book.reconcile([(b.to_owned(), shot(b, 1, "同名"))].into()),
            vec![Change::Close(wa)]
        );
    }

    #[test]
    fn closing_only_dismisses_the_same_live_operation_and_does_not_reopen_on_a_tick() {
        let mut book = ReceiveWindows::default();
        let key = "device-full-key";
        book.reconcile([(key.to_owned(), shot(key, 1, "设备"))].into());
        book.dismiss(book.panels[key].window);
        assert!(book
            .reconcile([(key.to_owned(), shot(key, 1, "设备"))].into())
            .is_empty());
        assert!(book.panels.is_empty());
        assert_eq!(
            book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into())
                .len(),
            1
        );
    }

    #[test]
    fn expanded_details_survive_progress_ticks_and_round_change_same_key() {
        let mut book = ReceiveWindows::default();
        let key = "a6eb08a5";
        let first = shot(key, 1, "设备");
        assert!(
            !first.details,
            "the receive projection always arrives collapsed"
        );
        let opened = book.reconcile([(key.to_owned(), first)].into());
        let window = Window::named(("cpui-live-receive", key));
        assert_eq!(
            opened,
            vec![Change::Open {
                window,
                height: 156.0
            }]
        );
        assert_eq!(book.panels[key].window, window);
        assert_eq!(visible_height(&book.panels[key].snapshot), 156.0);

        // ReceiveWindows::show toggles only the panel's host-owned bool on
        // ToggleDetails, then resizes to the expanded content height. The
        // single-click edge behavior itself is covered offscreen in transfer.rs.
        {
            let panel = book.panels.get_mut(key).unwrap();
            panel.snapshot.details = true;
            let expanded = visible_height(&panel.snapshot);
            assert_eq!(expanded, 319.0);
            panel.height = expanded;
        }

        // Periodic samples always arrive with details=false from project_receive
        // and changing percent/chart data must neither close nor reset the panel.
        for percent in [9_u8, 15, 20, 37, 64] {
            let mut next = shot(key, 1, "设备");
            next.ops[0].percent = percent;
            next.ops[0].chart_fill = f32::from(percent) / 100.0;
            next.details = false;
            assert!(
                book.reconcile([(key.to_owned(), next)].into()).is_empty(),
                "tick at {percent}% must not close or reopen the window"
            );
            let panel = &book.panels[key];
            assert_eq!(panel.window, window);
            assert!(panel.snapshot.details, "user expanded choice is preserved");
            assert_eq!(panel.snapshot.ops[0].percent, percent);
            assert_eq!(visible_height(&panel.snapshot), 319.0);
            assert_eq!(
                panel.height, 319.0,
                "height stays at the expanded target, so show does not resize"
            );
        }

        // A new round on the same exact session key changes only OperationId;
        // like the locked Slint window reused per device, the panel and its
        // expanded state stay until the round actually finishes/retires.
        let mut round_two = shot(key, 2, "设备");
        round_two.details = false;
        assert!(book
            .reconcile([(key.to_owned(), round_two)].into())
            .is_empty());
        let panel = &book.panels[key];
        assert_eq!(panel.window, window);
        assert_eq!(panel.snapshot.ops[0].id, OperationId::from_parts(key, 2));
        assert!(panel.snapshot.details);
        assert_eq!(visible_height(&panel.snapshot), 319.0);
        assert_eq!(panel.height, 319.0);
    }

    #[test]
    fn expanded_choice_is_dropped_when_missing_key_forces_a_fresh_panel() {
        let mut book = ReceiveWindows::default();
        let key = "a6eb08a5";
        book.reconcile([(key.to_owned(), shot(key, 1, "设备"))].into());
        let window = book.panels[key].window;
        book.panels.get_mut(key).unwrap().snapshot.details = true;
        book.panels.get_mut(key).unwrap().height = 319.0;

        // Characterization of the recreation boundary: if a sample ever omits
        // this exact active key, reconcile closes the window; the same named
        // window/key opening later gets a fresh collapsed Panel.
        let closed = book.reconcile(BTreeMap::new());
        assert_eq!(closed, vec![Change::Close(window)]);
        assert!(book.panels.is_empty());
        let mut next = shot(key, 2, "设备");
        next.details = false;
        let reopened = book.reconcile([(key.to_owned(), next)].into());
        assert_eq!(
            reopened,
            vec![Change::Open {
                window,
                height: 156.0
            }]
        );
        assert_eq!(book.panels[key].window, window);
        assert!(!book.panels[key].snapshot.details);
        assert_eq!(book.panels[key].height, 156.0);
    }

    fn live_facts() -> PauseFacts {
        PauseFacts {
            phase_running: true,
            engine_generation: Some(7),
            view_generation: Some(7),
            receiving: true,
            sending: false,
            paused: false,
            cancel_requested: false,
            cancelled: false,
            active_panels: 1,
        }
    }

    #[test]
    fn sole_live_receive_may_start_pause_and_real_state_alone_decides_resume() {
        let running = live_facts();
        assert_eq!(
            decide_pause(running, true),
            Ok(true),
            "one live panel with the real receive guard starts the process pause"
        );
        let paused = PauseFacts {
            paused: true,
            ..running
        };
        assert_eq!(
            decide_pause(paused, true),
            Ok(false),
            "the same real paused flag asks control::pause(false) to resume"
        );

        // Engine generation / lifecycle failures never touch the flag.
        assert_eq!(
            decide_pause(
                PauseFacts {
                    phase_running: false,
                    ..running
                },
                true
            ),
            Err(PauseRefusal::NotRunning)
        );
        assert_eq!(
            decide_pause(
                PauseFacts {
                    phase_running: false,
                    paused: true,
                    ..running
                },
                true
            ),
            Err(PauseRefusal::NotRunning),
            "a paused flag cannot be resumed through a stopped generation"
        );
        for stale in [
            PauseFacts {
                engine_generation: None,
                ..running
            },
            PauseFacts {
                engine_generation: Some(8),
                ..running
            },
            PauseFacts {
                view_generation: None,
                ..running
            },
        ] {
            assert_eq!(
                decide_pause(stale, true),
                Err(PauseRefusal::GenerationChanged)
            );
        }
        assert_eq!(
            decide_pause(running, false),
            Err(PauseRefusal::NotLiveOperation)
        );
        assert_eq!(
            decide_pause(paused, false),
            Err(PauseRefusal::NotLiveOperation),
            "a stale or wrong operation id cannot resume either"
        );

        // Real receiving/sending/cancel guards.
        for paused in [false, true] {
            let facts = PauseFacts { paused, ..running };
            assert_eq!(
                decide_pause(
                    PauseFacts {
                        receiving: false,
                        ..facts
                    },
                    true
                ),
                Err(PauseRefusal::NothingReceiving)
            );
            assert_eq!(
                decide_pause(
                    PauseFacts {
                        sending: true,
                        ..facts
                    },
                    true
                ),
                Err(PauseRefusal::SendingActive)
            );
            assert_eq!(
                decide_pause(
                    PauseFacts {
                        cancel_requested: true,
                        ..facts
                    },
                    true
                ),
                Err(PauseRefusal::Cancelling)
            );
            assert_eq!(
                decide_pause(
                    PauseFacts {
                        cancelled: true,
                        ..facts
                    },
                    true
                ),
                Err(PauseRefusal::AlreadyCancelled)
            );
        }
    }

    #[test]
    fn multiple_live_panels_never_start_pause_but_globally_paused_stays_resumable() {
        let running = live_facts();
        for active_panels in [0, 2, 3] {
            let facts = PauseFacts {
                active_panels,
                ..running
            };
            assert_eq!(
                decide_pause(facts, true),
                Err(PauseRefusal::NotSoleReceivePanel),
                "shared process pause is never newly started with {active_panels} panels"
            );
        }
        for active_panels in [2, 3] {
            let paused = PauseFacts {
                active_panels,
                paused: true,
                ..running
            };
            assert_eq!(
                decide_pause(paused, true),
                Ok(false),
                "resume must stay reachable from a related live panel with {active_panels} panels"
            );
            assert_eq!(
                decide_pause(paused, false),
                Err(PauseRefusal::NotLiveOperation),
                "resume still needs the clicked op to belong to its live panel"
            );
        }
        // Resume is only a flag write while the real receive is still guarded;
        // an unpaused multi-panel state can never be turned into a new pause.
        let multi = PauseFacts {
            active_panels: 2,
            ..running
        };
        assert_eq!(
            decide_pause(
                PauseFacts {
                    paused: true,
                    receiving: false,
                    ..multi
                },
                true
            ),
            Err(PauseRefusal::NothingReceiving)
        );
        assert_eq!(
            decide_pause(
                PauseFacts {
                    cancel_requested: true,
                    paused: true,
                    ..multi
                },
                true
            ),
            Err(PauseRefusal::Cancelling)
        );
    }

    #[test]
    fn stale_pause_is_released_after_receive_or_engine_generation_ends() {
        let running = live_facts();
        assert!(
            !PauseFacts {
                paused: true,
                ..running
            }
            .needs_release(),
            "an active paused receive keeps its flag"
        );
        assert!(
            !PauseFacts {
                paused: true,
                active_panels: 2,
                ..running
            }
            .needs_release(),
            "still receiving: shared pause stays even with several panels"
        );
        assert!(
            PauseFacts {
                paused: true,
                receiving: false,
                ..running
            }
            .needs_release(),
            "the receive guard dropped but the flag is still set"
        );
        assert!(
            PauseFacts {
                paused: true,
                phase_running: false,
                ..running
            }
            .needs_release(),
            "the engine generation is no longer Running"
        );
        assert!(
            !PauseFacts {
                paused: false,
                receiving: false,
                phase_running: false,
                ..running
            }
            .needs_release(),
            "an already cleared flag is left alone"
        );
        assert!(
            !PauseFacts {
                paused: true,
                sending: true,
                receiving: false,
                ..running
            }
            .needs_release(),
            "a send that shares the process flag is not the receive host's to clear"
        );
    }

    #[test]
    fn pause_intent_belongs_only_to_the_current_live_operation_in_its_own_window() {
        let mut book = ReceiveWindows::default();
        let a = "serial-a";
        let b = "serial-b";
        book.reconcile(
            [
                (a.to_owned(), shot(a, 1, "A")),
                (b.to_owned(), shot(b, 1, "B")),
            ]
            .into(),
        );
        let wa = book.panels[a].window;
        let wb = book.panels[b].window;
        let op_a = book.panels[a].snapshot.ops[0].id.clone();
        let op_b = book.panels[b].snapshot.ops[0].id.clone();
        assert!(book.owns_live_op(wa, &op_a));
        assert!(book.owns_live_op(wb, &op_b));
        assert!(
            !book.owns_live_op(wb, &op_a),
            "window B cannot toggle an op that belongs to window A"
        );
        assert!(
            !book.owns_live_op(wa, &OperationId::from_parts(a, 2)),
            "a stale round id is not the current live operation"
        );
        book.panels.get_mut(a).unwrap().snapshot.ops[0].state = OpState::Paused;
        assert!(
            book.owns_live_op(wa, &op_a),
            "a paused block stays attributable so its 继续 chip can resume"
        );
        for state in [OpState::Waiting, OpState::Done, OpState::Failed] {
            book.panels.get_mut(a).unwrap().snapshot.ops[0].state = state;
            assert!(
                !book.owns_live_op(wa, &op_a),
                "{state:?} is not a live pausable operation"
            );
        }
        book.panels.get_mut(a).unwrap().snapshot.ops[0].state = OpState::Running;
        assert!(book.owns_live_op(wa, &op_a));

        book.panels.get_mut(a).unwrap().snapshot.done = true;
        assert!(!book.owns_live_op(wa, &op_a));
        book.panels.get_mut(a).unwrap().snapshot.done = false;
        book.panels.get_mut(a).unwrap().snapshot.failed = true;
        assert!(!book.owns_live_op(wa, &op_a));
        book.panels.get_mut(a).unwrap().snapshot.failed = false;
        book.panels.get_mut(a).unwrap().snapshot.ended_by_cancel = true;
        assert!(!book.owns_live_op(wa, &op_a));
        book.panels.get_mut(a).unwrap().snapshot.ended_by_cancel = false;
        book.panels.get_mut(a).unwrap().snapshot.sending_now = true;
        assert!(!book.owns_live_op(wa, &op_a));
        book.panels.get_mut(a).unwrap().snapshot.sending_now = false;
        book.panels.get_mut(a).unwrap().snapshot.cancelling = true;
        assert!(!book.owns_live_op(wa, &op_a));
        book.panels.get_mut(a).unwrap().snapshot.cancelling = false;
        assert!(book.owns_live_op(wa, &op_a));

        // Once A's window is dismissed its stale clicks are unattributable.
        book.dismiss(wa);
        assert!(!book.owns_live_op(wa, &op_a));
        assert!(book.owns_live_op(wb, &op_b));
    }

    #[test]
    fn mounted_panels_drive_cadence_and_last_resume_entry_is_known_before_dismiss() {
        let mut book = ReceiveWindows::default();
        assert!(!book.has_live_panels());
        let a = "serial-a";
        let b = "serial-b";
        book.reconcile(
            [
                (a.to_owned(), shot(a, 1, "A")),
                (b.to_owned(), shot(b, 1, "B")),
            ]
            .into(),
        );
        assert!(book.has_live_panels());
        let wa = book.panels[a].window;
        let wb = book.panels[b].window;
        assert!(
            !book.is_last_live_panel(wa) && !book.is_last_live_panel(wb),
            "two live windows: hiding one leaves the other resume entry"
        );
        assert!(
            !book.is_last_live_panel(Window::named("not-a-receive-window")),
            "an unknown window is never mistaken for the last receive panel"
        );
        assert!(book.dismiss(wa), "A is hidden");
        assert!(
            !book.dismiss(wa),
            "hiding A twice reports no second removal"
        );
        assert!(book.has_live_panels());
        assert!(
            book.is_last_live_panel(wb),
            "B is now the only visible resume entry, so dismissal must resume first"
        );
        assert!(book.dismiss(wb));
        assert!(!book.has_live_panels());
        assert!(!book.is_last_live_panel(wb));

        // Same key in a later round mounts a fresh panel again.
        book.reconcile([(b.to_owned(), shot(b, 2, "B"))].into());
        assert!(book.has_live_panels());
        let wb2 = book.panels[b].window;
        assert!(book.is_last_live_panel(wb2));
        // A sample without it closes the panel and returns the cadence to idle.
        assert_eq!(book.reconcile(BTreeMap::new()), vec![Change::Close(wb2)]);
        assert!(!book.has_live_panels());
    }

    fn cancel_live() -> CancelFacts {
        CancelFacts {
            phase_running: true,
            engine_generation: Some(7),
            view_generation: Some(7),
            receiving: true,
            sending: false,
            cancel_requested: false,
            cancelled: false,
        }
    }

    fn cancel_fixture(key: &str, round: u64) -> (ReceiveWindows, Window, OperationId) {
        let mut book = ReceiveWindows::default();
        book.generation = Some(7);
        book.reconcile([(key.to_owned(), shot(key, round, "设备"))].into());
        let window = book.panels[key].window;
        let op = book.panels[key].snapshot.ops[0].id.clone();
        (book, window, op)
    }

    fn requested_cancel(
        key: &str,
        round: u64,
    ) -> (ReceiveWindows, Window, OperationId, CancelTarget) {
        let (mut book, window, op) = cancel_fixture(key, round);
        let target = book
            .request_cancel_with_facts(window, &op, false, cancel_live())
            .expect("a sole live receive may request confirmation");
        (book, window, op, target)
    }

    #[test]
    fn decide_cancel_requires_running_generation_receive_guard_and_open_cancel_gates() {
        let live = cancel_live();
        assert_eq!(decide_cancel_request(live, true, false), Ok(()));
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    phase_running: false,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::NotRunning)
        );
        for stale in [
            CancelFacts {
                engine_generation: None,
                ..live
            },
            CancelFacts {
                engine_generation: Some(8),
                ..live
            },
            CancelFacts {
                view_generation: None,
                ..live
            },
        ] {
            assert_eq!(
                decide_cancel_request(stale, true, false),
                Err(CancelRefusal::GenerationChanged)
            );
        }
        // The preserved view direction and the real process direction both refuse.
        assert_eq!(
            decide_cancel_request(live, true, true),
            Err(CancelRefusal::WrongDirection)
        );
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    sending: true,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::WrongDirection)
        );
        assert_eq!(
            decide_cancel_request(live, false, false),
            Err(CancelRefusal::NotLiveOperation)
        );
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    receiving: false,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::NothingReceiving)
        );
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    cancel_requested: true,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::AlreadyCancelling)
        );
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    cancelled: true,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::AlreadyCancelled)
        );
        // request_cancel reports AlreadyCancelling before AlreadyCancelled when
        // both one-shot gates are already set, like decide_pause.
        assert_eq!(
            decide_cancel_request(
                CancelFacts {
                    cancel_requested: true,
                    cancelled: true,
                    ..live
                },
                true,
                false
            ),
            Err(CancelRefusal::AlreadyCancelling)
        );
    }

    #[test]
    fn cancel_request_binds_exact_window_round_and_generation_and_accepts_only_one() {
        let key = "device-full-key";
        let live = cancel_live();
        let (mut book, window, op) = cancel_fixture(key, 1);
        assert!(book.cancel_visible_with_facts(window, live));

        assert_eq!(
            book.request_cancel_with_facts(Window::named("other-receive-window"), &op, false, live),
            Err(CancelRefusal::NotLiveOperation),
            "a foreign window can never bind the real receive op"
        );
        assert_eq!(
            book.request_cancel_with_facts(window, &OperationId::from_parts(key, 2), false, live),
            Err(CancelRefusal::NotLiveOperation),
            "a stale/future round id can never bind the live op"
        );
        for (facts, sending, expected) in [
            (live, true, CancelRefusal::WrongDirection),
            (
                CancelFacts {
                    sending: true,
                    ..live
                },
                false,
                CancelRefusal::WrongDirection,
            ),
            (
                CancelFacts {
                    phase_running: false,
                    ..live
                },
                false,
                CancelRefusal::NotRunning,
            ),
            (
                CancelFacts {
                    engine_generation: None,
                    ..live
                },
                false,
                CancelRefusal::GenerationChanged,
            ),
            (
                CancelFacts {
                    engine_generation: Some(8),
                    ..live
                },
                false,
                CancelRefusal::GenerationChanged,
            ),
            (
                CancelFacts {
                    view_generation: None,
                    ..live
                },
                false,
                CancelRefusal::GenerationChanged,
            ),
            (
                CancelFacts {
                    receiving: false,
                    ..live
                },
                false,
                CancelRefusal::NothingReceiving,
            ),
            (
                CancelFacts {
                    cancel_requested: true,
                    ..live
                },
                false,
                CancelRefusal::AlreadyCancelling,
            ),
            (
                CancelFacts {
                    cancelled: true,
                    ..live
                },
                false,
                CancelRefusal::AlreadyCancelled,
            ),
        ] {
            assert_eq!(
                book.request_cancel_with_facts(window, &op, sending, facts),
                Err(expected)
            );
            assert!(
                book.pending_cancel().is_none(),
                "a refused request must never leave a bound confirmation"
            );
        }

        let target = book
            .request_cancel_with_facts(window, &op, false, live)
            .expect("the sole live receive binds one confirmation");
        assert_eq!(
            target,
            CancelTarget {
                window,
                session: key.to_owned(),
                op: op.clone(),
                generation: 7,
            }
        );
        assert_eq!(book.pending_cancel(), Some(&target));
        assert!(
            !book.cancel_visible_with_facts(window, live),
            "the chip is withdrawn while its own dialog is awaiting an answer"
        );
        assert_eq!(
            book.request_cancel_with_facts(window, &op, false, live),
            Err(CancelRefusal::ConfirmationPending),
            "a second click cannot replace or stack confirmations"
        );
        assert_eq!(book.pending_cancel(), Some(&target));
    }

    #[test]
    fn cancel_request_refuses_terminal_directional_and_finished_snapshots() {
        let key = "device-full-key";
        let live = cancel_live();
        for state in [OpState::Waiting, OpState::Done, OpState::Failed] {
            let (mut book, window, op) = cancel_fixture(key, 1);
            book.panels.get_mut(key).unwrap().snapshot.ops[0].state = state;
            assert!(
                !book.cancel_visible_with_facts(window, live),
                "{state:?} offers no cancel chip"
            );
            assert_eq!(
                book.request_cancel_with_facts(window, &op, false, live),
                Err(CancelRefusal::NotLiveOperation),
                "{state:?} is not a live cancellable op"
            );
        }
        for flag in [
            "done",
            "failed",
            "ended_by_cancel",
            "sending_now",
            "cancelling",
        ] {
            let (mut book, window, op) = cancel_fixture(key, 1);
            {
                let snapshot = &mut book.panels.get_mut(key).unwrap().snapshot;
                match flag {
                    "done" => snapshot.done = true,
                    "failed" => snapshot.failed = true,
                    "ended_by_cancel" => snapshot.ended_by_cancel = true,
                    "sending_now" => snapshot.sending_now = true,
                    "cancelling" => snapshot.cancelling = true,
                    other => panic!("unknown flag {other}"),
                }
            }
            assert!(
                !book.cancel_visible_with_facts(window, live),
                "snapshot.{flag} hides the cancel chip"
            );
            assert_eq!(
                book.request_cancel_with_facts(window, &op, false, live),
                Err(CancelRefusal::NotLiveOperation),
                "snapshot.{flag} is not a live receive target"
            );
        }
        // A later round on the same exact key is a different operation.
        let (mut book, window, old_op) = cancel_fixture(key, 1);
        book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert_eq!(
            book.request_cancel_with_facts(window, &old_op, false, live),
            Err(CancelRefusal::NotLiveOperation)
        );
        let new_op = book.panels[key].snapshot.ops[0].id.clone();
        let target = book
            .request_cancel_with_facts(window, &new_op, false, live)
            .expect("the new round has its own cancellable target");
        assert_eq!(target.op, new_op);
        assert_eq!(target.generation, 7);
    }

    #[test]
    fn multiple_live_receives_hide_cancel_and_refuse_ambiguous_requests() {
        let key = "device-full-key";
        let other = "second-device";
        let live = cancel_live();
        let (mut book, window, op) = cancel_fixture(key, 1);
        book.reconcile(
            [
                (key.to_owned(), shot(key, 1, "设备")),
                (other.to_owned(), shot(other, 1, "第二台")),
            ]
            .into(),
        );
        let other_window = book.panels[other].window;
        assert_ne!(window, other_window);
        assert!(!book.cancel_visible_with_facts(window, live));
        assert!(!book.cancel_visible_with_facts(other_window, live));
        assert_eq!(
            book.request_cancel_with_facts(window, &op, false, live),
            Err(CancelRefusal::AmbiguousTargets),
            "a process-wide cancel is refused while another live receive could be meant"
        );
        assert!(book.pending_cancel().is_none());
        // Once only one live receive remains, cancel is attributable again.
        book.reconcile([(key.to_owned(), shot(key, 1, "设备"))].into());
        assert!(book.cancel_visible_with_facts(window, live));
        assert!(book
            .request_cancel_with_facts(window, &op, false, live)
            .is_ok());
    }

    #[test]
    fn continue_or_closing_never_commits_and_keep_or_discard_commit_only_once() {
        let key = "device-full-key";
        let live = cancel_live();
        let (mut book, _, _, target) = requested_cancel(key, 1);
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::Continue, live),
            CancelResolution::Continue
        );
        assert!(book.pending_cancel().is_none());
        assert!(
            book.cancel.accepted.is_none(),
            "Continue never records a cancel"
        );
        assert!(
            book.cancel_visible_with_facts(target.window, live),
            "declining confirmation leaves the round untouched and cancellable"
        );
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::KeepProgress, live),
            CancelResolution::Stale(CancelRefusal::NoPendingConfirmation),
            "one dialog answer is consumed once"
        );

        for (view_choice, expected) in [
            (cancel::Choice::KeepProgress, control::CancelChoice::Keep),
            (
                cancel::Choice::DiscardPartial,
                control::CancelChoice::Discard,
            ),
        ] {
            let (mut book, _, _, target) = requested_cancel(key, 1);
            let resolution = book.resolve_cancel_ask_with_facts(view_choice, live);
            assert_eq!(
                resolution,
                CancelResolution::Commit {
                    target: target.clone(),
                    choice: expected
                }
            );
            assert!(book.pending_cancel().is_none());
            assert!(
                book.cancel.accepted.is_none(),
                "only the real control::cancel_receive return value may record acceptance"
            );
            assert_eq!(
                book.resolve_cancel_ask_with_facts(view_choice, live),
                CancelResolution::Stale(CancelRefusal::NoPendingConfirmation),
                "a duplicated Keep/Discard release cannot commit twice"
            );
        }
    }

    #[test]
    fn paused_receive_keeps_cancel_and_keep_or_discard_still_commits_once() {
        let key = "device-full-key";
        let live = cancel_live();
        for (view_choice, expected) in [
            (cancel::Choice::KeepProgress, control::CancelChoice::Keep),
            (
                cancel::Choice::DiscardPartial,
                control::CancelChoice::Discard,
            ),
        ] {
            let (mut book, window, op) = cancel_fixture(key, 1);
            book.panels.get_mut(key).unwrap().snapshot.ops[0].state = OpState::Paused;
            assert!(
                book.cancel_visible_with_facts(window, live),
                "a paused live receive still offers cancel"
            );
            let target = book
                .request_cancel_with_facts(window, &op, false, live)
                .expect("cancel confirmation opens during pause");
            assert_eq!(
                book.resolve_cancel_ask_with_facts(view_choice, live),
                CancelResolution::Commit {
                    target,
                    choice: expected
                },
                "the UI does not resume or pause on its own; the core applies the choice"
            );
        }
    }

    fn stale_reason(
        mut book: ReceiveWindows,
        facts: CancelFacts,
        choice: cancel::Choice,
    ) -> CancelRefusal {
        match book.resolve_cancel_ask_with_facts(choice, facts) {
            CancelResolution::Stale(reason) => {
                assert!(
                    book.pending_cancel().is_none(),
                    "a stale ask is consumed, leaving nothing to submit again"
                );
                if reason != CancelRefusal::AlreadyAccepted {
                    assert!(
                        book.cancel.accepted.is_none(),
                        "a stale ask never records an accepted cancel"
                    );
                }
                reason
            }
            other => panic!("stale confirmation must never commit: {other:?}"),
        }
    }

    #[test]
    fn stale_generation_stop_or_cancelled_state_never_commits_a_confirmation() {
        let key = "device-full-key";
        let live = cancel_live();
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    phase_running: false,
                    ..live
                },
                cancel::Choice::DiscardPartial
            ),
            CancelRefusal::NotRunning
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    engine_generation: Some(8),
                    ..live
                },
                cancel::Choice::KeepProgress
            ),
            CancelRefusal::GenerationChanged
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    engine_generation: Some(8),
                    view_generation: Some(8),
                    ..live
                },
                cancel::Choice::KeepProgress
            ),
            CancelRefusal::GenerationChanged,
            "a new generation that looks internally consistent is still not the bound one"
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    engine_generation: None,
                    ..live
                },
                cancel::Choice::DiscardPartial
            ),
            CancelRefusal::GenerationChanged
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    receiving: false,
                    ..live
                },
                cancel::Choice::DiscardPartial
            ),
            CancelRefusal::NothingReceiving,
            "the real receive guard left while the dialog was open"
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    sending: true,
                    ..live
                },
                cancel::Choice::KeepProgress
            ),
            CancelRefusal::WrongDirection
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    cancel_requested: true,
                    ..live
                },
                cancel::Choice::KeepProgress
            ),
            CancelRefusal::AlreadyCancelling
        );
        let (book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            stale_reason(
                book,
                CancelFacts {
                    cancelled: true,
                    ..live
                },
                cancel::Choice::DiscardPartial
            ),
            CancelRefusal::AlreadyCancelled
        );
        // The core already accepted this exact round (even if its one-shot
        // global flag has since been reset): never submit it again.
        let (mut book, _, _, target) = requested_cancel(key, 1);
        book.note_cancel_accepted(&target);
        assert_eq!(
            stale_reason(book, live, cancel::Choice::KeepProgress),
            CancelRefusal::AlreadyAccepted
        );
    }

    #[test]
    fn confirmation_dies_with_its_round_panel_or_uniqueness() {
        let key = "device-full-key";
        let live = cancel_live();

        for flag in [
            "done",
            "failed",
            "ended_by_cancel",
            "sending_now",
            "cancelling",
        ] {
            let (mut book, _, _, _) = requested_cancel(key, 1);
            {
                let snapshot = &mut book.panels.get_mut(key).unwrap().snapshot;
                match flag {
                    "done" => snapshot.done = true,
                    "failed" => snapshot.failed = true,
                    "ended_by_cancel" => snapshot.ended_by_cancel = true,
                    "sending_now" => snapshot.sending_now = true,
                    "cancelling" => snapshot.cancelling = true,
                    other => panic!("unknown flag {other}"),
                }
            }
            assert_eq!(
                stale_reason(book, live, cancel::Choice::KeepProgress),
                CancelRefusal::NotLiveOperation,
                "snapshot.{flag} must invalidate the bound dialog"
            );
        }
        for state in [OpState::Waiting, OpState::Done, OpState::Failed] {
            let (mut book, _, _, _) = requested_cancel(key, 1);
            book.panels.get_mut(key).unwrap().snapshot.ops[0].state = state;
            assert_eq!(
                stale_reason(book, live, cancel::Choice::DiscardPartial),
                CancelRefusal::NotLiveOperation,
                "op state {state:?} must invalidate the bound dialog"
            );
        }

        // The same key moved to a new round: the old OperationId is stale.
        let (mut book, _, _, _) = requested_cancel(key, 1);
        book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert_eq!(
            stale_reason(book, live, cancel::Choice::DiscardPartial),
            CancelRefusal::NotLiveOperation
        );

        // Another live receive appeared: a process-wide cancel is ambiguous.
        let (mut book, _, _, _) = requested_cancel(key, 1);
        book.reconcile(
            [
                (key.to_owned(), shot(key, 1, "设备")),
                (
                    "second-device".to_owned(),
                    shot("second-device", 1, "第二台"),
                ),
            ]
            .into(),
        );
        assert_eq!(
            stale_reason(book, live, cancel::Choice::DiscardPartial),
            CancelRefusal::AmbiguousTargets,
            "the confirmation is no longer the sole live receive"
        );

        // Dismissing the panel forgets the confirmation outright.
        let (mut book, window, _, _) = requested_cancel(key, 1);
        assert!(book.dismiss(window));
        assert!(book.pending_cancel().is_none());
        assert_eq!(
            stale_reason(book, live, cancel::Choice::KeepProgress),
            CancelRefusal::NoPendingConfirmation
        );
    }

    #[test]
    fn expire_closes_confirmation_when_target_leaves_or_core_resets_and_keeps_valid_ones() {
        let key = "device-full-key";
        let live = cancel_live();
        let (mut book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            book.expire_cancel_ask_with_facts(live),
            None,
            "a still-live confirmation stays open until the user answers"
        );
        assert!(book.pending_cancel().is_some());
        assert_eq!(
            book.expire_cancel_ask_with_facts(CancelFacts {
                receiving: false,
                ..live
            }),
            Some(CancelRefusal::NothingReceiving),
            "the real receive guard dropped (transfer finished or engine left)"
        );
        assert!(book.pending_cancel().is_none());
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::DiscardPartial, live),
            CancelResolution::Stale(CancelRefusal::NoPendingConfirmation),
            "an auto-closed dialog leaves no dangling committable target"
        );

        // Real cancel completed: the global flags reset and the guard may still
        // be held for a moment, but nothing may be submitted from the old ask.
        let (mut book, _, _, _) = requested_cancel(key, 1);
        let settled = CancelFacts {
            cancel_requested: false,
            cancelled: false,
            receiving: false,
            ..live
        };
        assert_eq!(
            book.expire_cancel_ask_with_facts(settled),
            Some(CancelRefusal::NothingReceiving)
        );
        assert!(book.pending_cancel().is_none());

        // Core started cancelling on its own or from another path.
        let (mut book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            book.expire_cancel_ask_with_facts(CancelFacts {
                cancel_requested: true,
                cancelled: true,
                ..live
            }),
            Some(CancelRefusal::AlreadyCancelling)
        );
        assert!(book.pending_cancel().is_none());

        // Engine generation changed or stopped while the dialog was open.
        let (mut book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            book.expire_cancel_ask_with_facts(CancelFacts {
                engine_generation: Some(8),
                ..live
            }),
            Some(CancelRefusal::GenerationChanged)
        );
        assert!(book.pending_cancel().is_none());
        let (mut book, _, _, _) = requested_cancel(key, 1);
        assert_eq!(
            book.expire_cancel_ask_with_facts(CancelFacts {
                phase_running: false,
                ..live
            }),
            Some(CancelRefusal::NotRunning)
        );
        assert!(book.pending_cancel().is_none());
    }

    #[test]
    fn accepted_cancel_projects_cancelling_only_for_its_exact_round_and_never_fakes_terminal() {
        let key = "device-full-key";
        let live = cancel_live();
        let (mut book, window, op, bound) = requested_cancel(key, 1);
        // The user confirms Keep; the host then calls control::cancel_receive and
        // records acceptance only after it returned true.
        let target = match book.resolve_cancel_ask_with_facts(cancel::Choice::KeepProgress, live) {
            CancelResolution::Commit { target, choice } => {
                assert_eq!(choice, control::CancelChoice::Keep);
                assert_eq!(target, bound);
                target
            }
            other => panic!("expected one Keep commit, got {other:?}"),
        };
        book.note_cancel_accepted(&target);
        // Immediately after acceptance the real core flags are set.
        book.project_cancelling(true);
        let snapshot = &book.panels[key].snapshot;
        assert!(snapshot.cancelling);
        assert!(!snapshot.done && !snapshot.failed && !snapshot.ended_by_cancel);
        assert_eq!(snapshot.ops[0].state, OpState::Running);
        assert_eq!(snapshot.ops[0].id, op);
        let accepted_facts = CancelFacts {
            cancel_requested: true,
            cancelled: true,
            ..live
        };
        assert!(!book.cancel_visible_with_facts(window, accepted_facts));

        // The core completes its cleanup and resets the process-wide one-shot
        // flag; the exact accepted round still projects cancelling so a stale
        // cancel chip cannot reappear, and never becomes a terminal state.
        book.project_cancelling(false);
        assert!(book.panels[key].snapshot.cancelling);
        assert!(!book.cancel_visible_with_facts(window, live));
        assert_eq!(book.panels[key].snapshot.cancelling, true);
        let snapshot = &book.panels[key].snapshot;
        assert!(!snapshot.done && !snapshot.failed && !snapshot.ended_by_cancel);
        assert_eq!(snapshot.ops[0].state, OpState::Running);

        // A different round on the same key is a different operation: the old
        // acceptance is dropped and the new round can be cancelled again.
        book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert!(book.cancel.accepted.is_none());
        book.project_cancelling(false);
        assert!(!book.panels[key].snapshot.cancelling);
        assert!(book.cancel_visible_with_facts(window, live));
        let new_op = book.panels[key].snapshot.ops[0].id.clone();
        assert_ne!(new_op, op);
        assert_eq!(
            book.request_cancel_with_facts(window, &new_op, false, live)
                .expect("new round binds its own target")
                .op,
            new_op
        );
    }

    #[test]
    fn accepted_cancel_is_pruned_when_engine_generation_changes_or_panel_is_dismissed() {
        let key = "device-full-key";
        let (_book, window, _op, target) = requested_cancel(key, 1);
        // Same round/panel, new engine generation: old acceptance no longer applies.
        let (mut book, _, _) = cancel_fixture(key, 1);
        book.note_cancel_accepted(&target);
        book.generation = Some(8);
        book.reconcile([(key.to_owned(), shot(key, 1, "设备"))].into());
        assert!(book.cancel.accepted.is_none());
        book.project_cancelling(false);
        assert!(!book.panels[key].snapshot.cancelling);
        // The old generation's acceptance no longer applies to the new one;
        // this fresh-generation panel may request its own confirmation.
        let new_generation = CancelFacts {
            engine_generation: Some(8),
            view_generation: Some(8),
            ..cancel_live()
        };
        assert!(book.cancel_visible_with_facts(window, new_generation));
        assert_eq!(
            book.request_cancel_with_facts(window, &target.op, false, new_generation)
                .expect("the new generation binds its own target")
                .generation,
            8
        );
        // Dismissing the panel drops its acceptance.
        let (mut book, _, _) = cancel_fixture(key, 1);
        book.note_cancel_accepted(&target);
        assert!(book.dismiss(window));
        assert!(book.cancel.accepted.is_none());
    }

    #[test]
    fn accepted_cancel_is_not_reused_after_its_round_changes() {
        let key = "device-full-key";
        let (_book, window, _op, target) = requested_cancel(key, 1);
        let (mut book, _, _) = cancel_fixture(key, 1);
        book.note_cancel_accepted(&target);
        // A new panel for the same key starts a new round with a new OperationId.
        book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert!(book.cancel.accepted.is_none());
        book.project_cancelling(false);
        assert!(!book.panels[key].snapshot.cancelling);
        assert!(book.cancel_visible_with_facts(window, cancel_live()));
        // The old pending dialog target must never commit against the new round.
        let (mut old, _, _, old_target) = requested_cancel(key, 1);
        old.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert_eq!(
            old.target_refusal(&old_target, cancel_live()),
            Some(CancelRefusal::NotLiveOperation)
        );
    }

    #[test]
    fn duplicate_commit_for_old_round_is_refused_even_after_core_reset() {
        let key = "device-full-key";
        let live = cancel_live();
        let (mut book, _, _, bound) = requested_cancel(key, 1);
        let target = match book.resolve_cancel_ask_with_facts(cancel::Choice::DiscardPartial, live)
        {
            CancelResolution::Commit { target, choice } => {
                assert_eq!(choice, control::CancelChoice::Discard);
                assert_eq!(target, bound);
                target
            }
            other => panic!("expected one Discard commit, got {other:?}"),
        };
        book.note_cancel_accepted(&target);
        // The real core accepts once, then later resets its one-shot global
        // flags. Neither the old dialog nor a duplicated release can resubmit.
        book.reconcile([(key.to_owned(), shot(key, 2, "设备"))].into());
        assert!(book.cancel.accepted.is_none());
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::KeepProgress, live),
            CancelResolution::Stale(CancelRefusal::NoPendingConfirmation)
        );
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::DiscardPartial, live),
            CancelResolution::Stale(CancelRefusal::NoPendingConfirmation)
        );
        // Even if a duplicate were attempted while the old round record is
        // still projected, target_refusal rejects the already accepted target.
        let (mut book, _, _, target) = requested_cancel(key, 1);
        book.note_cancel_accepted(&target);
        assert_eq!(
            book.target_refusal(&target, live),
            Some(CancelRefusal::AlreadyAccepted)
        );
    }

    #[test]
    fn real_cancel_flag_only_marks_live_receive_panels_not_terminal_ones() {
        let a = "serial-a";
        let b = "serial-b";
        let mut book = ReceiveWindows::default();
        book.generation = Some(7);
        book.reconcile(
            [
                (a.to_owned(), shot(a, 1, "A")),
                (b.to_owned(), shot(b, 1, "B")),
            ]
            .into(),
        );
        {
            let failed = &mut book.panels.get_mut(b).unwrap().snapshot;
            failed.failed = true;
            failed.ops[0].state = OpState::Failed;
        }
        book.project_cancelling(true);
        assert!(
            book.panels[a].snapshot.cancelling,
            "a process-wide accepted cancel hides the live receive chips"
        );
        assert!(
            !book.panels[b].snapshot.cancelling,
            "a terminal block keeps its own state and failed-dismiss chip"
        );
        assert!(
            !book.cancel_visible_with_facts(book.panels[a].window, cancel_live()),
            "cancelling snapshot withdraws the chip"
        );
        book.project_cancelling(false);
        assert!(!book.panels[a].snapshot.cancelling);
        assert!(!book.panels[b].snapshot.cancelling);
        // No terminal or success flags were invented by the projection.
        assert!(!book.panels[a].snapshot.done);
        assert!(!book.panels[a].snapshot.ended_by_cancel);
    }

    #[test]
    fn authoritative_terminal_panels_are_not_live_and_dismissal_names_exact_identity() {
        let key = "receipt-device-key";
        let engine = LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(7),
            sessions: Default::default(),
        };
        for (flag, state) in [
            ("done", OpState::Done),
            ("failed", OpState::Failed),
            ("interrupted", OpState::Interrupted),
            ("uncertain", OpState::Uncertain),
        ] {
            let mut book = ReceiveWindows::default();
            book.generation = Some(7);
            book.reconcile([(key.to_owned(), shot(key, 1, "设备"))].into());
            let window = book.panels[key].window;
            let op = book.panels[key].snapshot.ops[0].id.clone();
            {
                let snapshot = &mut book.panels.get_mut(key).unwrap().snapshot;
                snapshot.ops[0].state = state;
                match flag {
                    "done" => snapshot.done = true,
                    "failed" => snapshot.failed = true,
                    "interrupted" => snapshot.interrupted = true,
                    _ => snapshot.unconfirmed = true,
                }
            }
            assert!(!live_receive_snapshot(&book.panels[key].snapshot), "{flag}");
            assert!(
                book.pause_target(window, &op, &engine).is_err(),
                "{flag} must never pause"
            );
            assert_eq!(
                book.pause_facts(&engine).active_panels,
                0,
                "{flag} terminal panel is not counted as a live pause target"
            );
            assert!(
                !book.cancel_visible_with_facts(window, cancel_live()),
                "{flag} must never cancel"
            );
            book.project_cancelling(true);
            assert!(
                !book.panels[key].snapshot.cancelling,
                "{flag} terminal stays own state"
            );
            if flag == "done" {
                // Done has no failed-note Close chip, so title-bar/panel close is
                // the only local dismissal path and returns exact identity.
                let closed = book.dismiss_with_identity(window);
                assert_eq!(closed, Some((key.to_owned(), op.clone())));
                assert_eq!(book.dismiss_with_identity(window), None);
                assert!(book.dismiss(window) == false);
            }
        }
    }

    fn receive_title_close_ask(book: &mut ReceiveWindows, window: Window) -> ReceiveClosePending {
        assert_eq!(
            book.request_title_close_with_facts(window, cancel_live()),
            ReceiveTitleCloseOutcome::Ask
        );
        book.pending_close()
            .cloned()
            .expect("one receive close question")
    }

    #[test]
    fn r26_receive_title_close_asks_first_and_background_only_hides_after_resolution() {
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 1);
        let facts = cancel_live();
        let pending = receive_title_close_ask(&mut book, win);
        assert_eq!(pending.origin, win);
        assert_eq!(pending.target.window, win);
        assert_eq!(pending.target.session, "R5CTRECV");
        assert_eq!(pending.target.op, OperationId::from_parts("R5CTRECV", 1));
        assert_eq!(pending.target.generation, 7);
        assert!(book.contains_window(win) && book.dismissed.is_empty());
        assert!(
            book.pending_cancel().is_none()
                && book.cancel.pending.is_none()
                && book.cancel.accepted.is_none()
        );
        let view = book.close_ask_view_with_facts(facts, false).expect("view");
        assert_eq!(view.background, ReceiveCloseBackground::ContinueRunning);
        assert!(view.cancel_available);
        assert_eq!(
            book.request_title_close_with_facts(win, facts),
            ReceiveTitleCloseOutcome::AlreadyPending
        );
        assert_eq!(book.pending_close(), Some(&pending));
        assert!(book.contains_window(win));
        assert!(book.abandon_close_ask());
        assert!(!book.abandon_close_ask());
        assert!(
            book.pending_close().is_none()
                && book.contains_window(win)
                && book.dismissed.is_empty()
        );
        let _ = receive_title_close_ask(&mut book, win);
        assert_eq!(
            book.resolve_close_ask_with_facts(ReceiveCloseDecision::ContinueInBackground, facts),
            ReceiveCloseResolution::DismissInBackground { origin: win }
        );
        assert!(
            book.contains_window(win),
            "host performs the local hide after resolution"
        );
        assert!(book.dismiss_with_identity(win).is_some());
        assert!(!book.contains_window(win));
        assert!(
            book.pending_close().is_none()
                && book.pending_cancel().is_none()
                && book.cancel.accepted.is_none()
        );
        assert_eq!(
            book.resolve_close_ask_with_facts(ReceiveCloseDecision::ContinueInBackground, facts),
            ReceiveCloseResolution::Stale(CancelRefusal::NoPendingConfirmation)
        );
    }

    #[test]
    fn r26_receive_close_cancel_answer_only_opens_existing_keep_discard_confirmation() {
        for (choice, expected) in [
            (cancel::Choice::KeepProgress, control::CancelChoice::Keep),
            (
                cancel::Choice::DiscardPartial,
                control::CancelChoice::Discard,
            ),
        ] {
            let (mut book, win, _op) = cancel_fixture("R5CTRECV", 2);
            let facts = cancel_live();
            let _ = receive_title_close_ask(&mut book, win);
            let resolved =
                book.resolve_close_ask_with_facts(ReceiveCloseDecision::CancelReceive, facts);
            let ReceiveCloseResolution::CancelConfirmationOpened { target } = resolved else {
                panic!("must bind existing cancel confirm: {resolved:?}");
            };
            assert_eq!(target.window, win);
            assert_eq!(target.op, OperationId::from_parts("R5CTRECV", 2));
            assert!(
                book.pending_close().is_none()
                    && book.contains_window(win)
                    && book.cancel.accepted.is_none()
            );
            assert_eq!(book.pending_cancel(), Some(&target));
            assert_eq!(
                book.request_title_close_with_facts(win, facts),
                ReceiveTitleCloseOutcome::AlreadyPending
            );
            assert_eq!(book.pending_cancel(), Some(&target));
            assert!(book.pending_close().is_none());
            match book.resolve_cancel_ask_with_facts(choice, facts) {
                CancelResolution::Commit {
                    target: committed,
                    choice: actual,
                } => {
                    assert_eq!(committed, target);
                    assert_eq!(actual, expected);
                }
                other => panic!("expected existing Commit intent, got {other:?}"),
            }
            assert!(book.pending_cancel().is_none() && book.pending_close().is_none());
            assert!(
                book.cancel.accepted.is_none(),
                "host notes acceptance only after core returns true"
            );
            assert!(book.contains_window(win));
        }
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 3);
        let _ = receive_title_close_ask(&mut book, win);
        assert!(matches!(
            book.resolve_close_ask_with_facts(ReceiveCloseDecision::CancelReceive, cancel_live()),
            ReceiveCloseResolution::CancelConfirmationOpened { .. }
        ));
        assert_eq!(
            book.resolve_cancel_ask_with_facts(cancel::Choice::Continue, cancel_live()),
            CancelResolution::Continue
        );
        assert!(book.pending_cancel().is_none() && book.contains_window(win));
    }

    #[test]
    fn r26_receive_background_modes_reflect_pause_and_last_live_panel_without_auto_resume_elsewhere(
    ) {
        let (mut one, win, _op) = cancel_fixture("sole", 1);
        let _ = receive_title_close_ask(&mut one, win);
        assert!(one.is_last_live_panel(win));
        let view = one
            .close_ask_view_with_facts(cancel_live(), true)
            .expect("view");
        assert_eq!(view.background, ReceiveCloseBackground::ResumeBeforeHide);
        assert!(view.cancel_available);
        assert!(
            one.is_last_live_panel(win),
            "old rule resumes first only for the last live panel while paused"
        );
        assert_eq!(
            one.resolve_close_ask_with_facts(
                ReceiveCloseDecision::ContinueInBackground,
                cancel_live()
            ),
            ReceiveCloseResolution::DismissInBackground { origin: win }
        );
        assert!(one.contains_window(win));
        let mut book = ReceiveWindows::default();
        book.generation = Some(7);
        book.reconcile(
            [
                ("phone-a".to_owned(), shot("phone-a", 1, "A")),
                ("phone-b".to_owned(), shot("phone-b", 1, "B")),
            ]
            .into(),
        );
        let win_a = book.panels["phone-a"].window;
        let win_b = book.panels["phone-b"].window;
        let _ = receive_title_close_ask(&mut book, win_a);
        assert!(!book.is_last_live_panel(win_a));
        let view = book
            .close_ask_view_with_facts(cancel_live(), true)
            .expect("view");
        assert_eq!(view.background, ReceiveCloseBackground::KeepPaused);
        assert!(
            !view.cancel_available,
            "two live receives make process-wide cancel ambiguous"
        );
        let running = book
            .close_ask_view_with_facts(cancel_live(), false)
            .expect("view");
        assert_eq!(running.background, ReceiveCloseBackground::ContinueRunning);
        assert!(!running.cancel_available);
        let prior = book.pending_close().cloned().unwrap();
        let refused =
            book.resolve_close_ask_with_facts(ReceiveCloseDecision::CancelReceive, cancel_live());
        assert!(matches!(
            refused,
            ReceiveCloseResolution::CancelUnavailable(_)
        ));
        assert_eq!(book.panels.len(), 2);
        assert!(book.pending_cancel().is_none() && book.pending_close().is_none());
        assert_eq!(prior.origin, win_a);
        let _ = receive_title_close_ask(&mut book, win_a);
        assert!(
            !book.is_last_live_panel(win_a),
            "another live window remains, so hiding A keeps paused"
        );
        assert_eq!(
            book.resolve_close_ask_with_facts(
                ReceiveCloseDecision::ContinueInBackground,
                cancel_live()
            ),
            ReceiveCloseResolution::DismissInBackground { origin: win_a }
        );
        assert!(book.dismiss_with_identity(win_a).is_some());
        assert!(!book.contains_window(win_a) && book.contains_window(win_b));
        assert!(book.is_last_live_panel(win_b));
        let _ = receive_title_close_ask(&mut book, win_b);
        let view_b = book
            .close_ask_view_with_facts(cancel_live(), true)
            .expect("view B");
        assert_eq!(view_b.background, ReceiveCloseBackground::ResumeBeforeHide);
    }

    #[test]
    fn r26_receive_close_ask_expires_on_real_state_changes_and_never_traps_or_hides() {
        let facts = cancel_live();
        for (label, stale, expected) in [
            (
                "stopped",
                CancelFacts {
                    phase_running: false,
                    ..facts
                },
                CancelRefusal::NotRunning,
            ),
            (
                "generation",
                CancelFacts {
                    engine_generation: Some(8),
                    ..facts
                },
                CancelRefusal::GenerationChanged,
            ),
            (
                "view generation",
                CancelFacts {
                    view_generation: None,
                    ..facts
                },
                CancelRefusal::GenerationChanged,
            ),
            (
                "sending",
                CancelFacts {
                    sending: true,
                    ..facts
                },
                CancelRefusal::WrongDirection,
            ),
            (
                "no receive guard",
                CancelFacts {
                    receiving: false,
                    ..facts
                },
                CancelRefusal::NothingReceiving,
            ),
            (
                "cancel requested",
                CancelFacts {
                    cancel_requested: true,
                    ..facts
                },
                CancelRefusal::AlreadyCancelling,
            ),
            (
                "cancelled",
                CancelFacts {
                    cancelled: true,
                    ..facts
                },
                CancelRefusal::AlreadyCancelled,
            ),
        ] {
            let (mut book, win, _op) = cancel_fixture("R5CTRECV", 4);
            let pending = receive_title_close_ask(&mut book, win);
            assert_eq!(
                book.expire_close_ask_with_facts(stale),
                Some(expected),
                "{label}"
            );
            assert!(book.pending_close().is_none(), "{label}");
            assert!(
                book.contains_window(win),
                "{label}: only question withdrawn"
            );
            assert_eq!(
                book.resolve_close_ask_with_facts(
                    ReceiveCloseDecision::ContinueInBackground,
                    facts
                ),
                ReceiveCloseResolution::Stale(CancelRefusal::NoPendingConfirmation),
                "{label}"
            );
            assert_eq!(pending.origin, win);
        }
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 5);
        let pending = receive_title_close_ask(&mut book, win);
        book.note_cancel_accepted(&pending.target);
        assert_eq!(
            book.expire_close_ask_with_facts(facts),
            Some(CancelRefusal::AlreadyCancelling)
        );
        assert!(book.pending_close().is_none());
        assert_eq!(
            book.request_title_close_with_facts(win, facts),
            ReceiveTitleCloseOutcome::DismissNow
        );
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 6);
        let _ = receive_title_close_ask(&mut book, win);
        book.project_cancelling(true);
        assert!(book.expire_close_ask_with_facts(facts).is_some());
        assert_eq!(
            book.request_title_close_with_facts(win, facts),
            ReceiveTitleCloseOutcome::DismissNow
        );
        for flag in ["done", "failed", "cancelled"] {
            let (mut book, win, _op) = cancel_fixture("R5CTRECV", 7);
            match flag {
                "done" => book.panels.get_mut("R5CTRECV").unwrap().snapshot.done = true,
                "failed" => book.panels.get_mut("R5CTRECV").unwrap().snapshot.failed = true,
                _ => {
                    book.panels
                        .get_mut("R5CTRECV")
                        .unwrap()
                        .snapshot
                        .ended_by_cancel = true
                }
            }
            assert_eq!(
                book.request_title_close_with_facts(win, facts),
                ReceiveTitleCloseOutcome::DismissNow,
                "{flag}"
            );
            assert!(book.pending_close().is_none());
        }
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 8);
        let _ = receive_title_close_ask(&mut book, win);
        assert!(book.dismiss(win));
        assert!(book.pending_close().is_none());
        let (mut book, win, _op) = cancel_fixture("R5CTRECV", 9);
        let _ = receive_title_close_ask(&mut book, win);
        assert_eq!(book.reconcile(BTreeMap::new()), vec![Change::Close(win)]);
        assert!(book.pending_close().is_none() && !book.has_live_panels());
        let (mut book, win, op) = cancel_fixture("R5CTRECV", 10);
        let _ = receive_title_close_ask(&mut book, win);
        let target = book
            .request_cancel_with_facts(win, &op, false, facts)
            .expect("chip cancel");
        assert!(book.pending_close().is_none());
        assert_eq!(book.pending_cancel(), Some(&target));
        assert_eq!(
            book.request_title_close_with_facts(win, facts),
            ReceiveTitleCloseOutcome::AlreadyPending
        );
        assert_eq!(book.pending_cancel(), Some(&target));
        assert!(book.contains_window(win) && book.cancel.accepted.is_none());
    }
}
